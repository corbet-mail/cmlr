//! A throwaway Stalwart: its own directory, loopback only, no mail leaves the machine. CMLR_STALWART names the
//! server, CMLR_STALWART_CLI the command line tool that sets it up.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::{port, wait_for};

const ADMIN_PASSWORD: &str = "throwaway-admin-pw";
const PASSWORD: &str = "new-pw-0123456";

pub struct Stalwart {
    server: Child,
    directory: PathBuf,
    cli: PathBuf,
    http: u16,
    pub lmtp: u16,
    pub smtp: u16,
    imap: u16,
}

impl Drop for Stalwart {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn spawn(program: &Path, directory: &Path, extra: &[(&str, String)]) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("server.log"))
        .expect("log");
    let mut command = Command::new(program);
    command
        .arg(format!(
            "--config={}",
            directory.join("config.json").display()
        ))
        .env("STALWART_RECOVERY_ADMIN", format!("admin:{ADMIN_PASSWORD}"))
        .stdin(Stdio::null())
        .stdout(log.try_clone().expect("log"))
        .stderr(log);
    for (key, value) in extra {
        command.env(key, value);
    }
    command.spawn().expect("start Stalwart")
}

/// Waits until the listener on the port says what that kind of listener says.
fn answers(port: u16, ask: &str, expect: &str) {
    wait_for("Stalwart", || {
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
            return false;
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let _ = stream.write_all(ask.as_bytes());
        let mut first = String::new();
        let _ = BufReader::new(stream).read_line(&mut first);
        first.starts_with(expect)
    });
}

impl Stalwart {
    /// None, after saying so, when the programs are not named. `relay` is where mail for other domains goes.
    pub fn start(test: &str, relay: u16) -> Option<Stalwart> {
        let named = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_file())
        };
        let (Some(program), Some(cli)) = (named("CMLR_STALWART"), named("CMLR_STALWART_CLI"))
        else {
            eprintln!("{test}: SKIPPED (set CMLR_STALWART and CMLR_STALWART_CLI to run it)");
            return None;
        };
        let (recovery, http, lmtp, smtp, imap) = (port(), port(), port(), port(), port());
        let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("cmlr-stalwart-{}-{http}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(
            directory.join("config.json"),
            format!(
                r#"{{"@type":"Sqlite","path":"{}"}}"#,
                directory.join("db.sqlite").display()
            ),
        )
        .expect("config");

        let listener = |key: &str, protocol: &str, port: u16| {
            format!(
                r##"{{"@type":"create","object":"NetworkListener","value":{{"{key}":{{"name":"{key}","protocol":"{protocol}","bind":{{"127.0.0.1:{port}":true}},"implicitTls":false}}}}}}"##
            )
        };
        let plan = [
            r#"{"@type":"create","object":"Domain","value":{"dom":{"name":"example.test"}}}"#.into(),
            listener("http", "http", http),
            listener("lmtp", "lmtp", lmtp),
            listener("smtp", "smtp", smtp),
            listener("imap", "imap", imap),
            format!(
                r##"{{"@type":"create","object":"Account","value":{{"new":{{"@type":"User","name":"new","domainId":"#dom","credentials":{{"0":{{"@type":"Password","secret":"{PASSWORD}"}}}}}}}}}}"##
            ),
            format!(
                r#"{{"@type":"create","object":"MtaRoute","value":{{"bridge":{{"@type":"Relay","name":"bridge","host":"127.0.0.1","port":{relay},"protocol":"smtp","implicitTls":false}}}}}}"#
            ),
            r#"{"@type":"update","object":"MtaOutboundStrategy","value":{"route":{"match":{"0":{"if":"is_local_domain(rcpt_domain)","then":"'local'"}},"else":"'bridge'"}}}"#.into(),
            r#"{"@type":"update","object":"Imap","value":{"allowPlainTextAuth":true}}"#.into(),
            r#"{"@type":"update","object":"MtaStageAuth","value":{"require":{"else":"false","match":{}}}}"#.into(),
            r#"{"@type":"update","object":"MtaStageRcpt","value":{"allowRelaying":{"else":"true","match":{}}}}"#.into(),
        ]
        .join("\n");
        std::fs::write(directory.join("plan.ndjson"), plan + "\n").expect("plan");

        let setup = spawn(
            &program,
            &directory,
            &[
                ("STALWART_RECOVERY_MODE", "true".into()),
                ("STALWART_RECOVERY_MODE_PORT", recovery.to_string()),
            ],
        );
        let mut server = Stalwart {
            server: setup,
            directory,
            cli,
            http: recovery,
            lmtp,
            smtp,
            imap,
        };
        let request = "GET /.well-known/jmap HTTP/1.0\r\nHost: localhost\r\n\r\n";
        answers(recovery, request, "HTTP/");
        let plan = server.directory.join("plan.ndjson").display().to_string();
        server.cli(&["apply", "--file", &plan]);
        server.server.kill().expect("stop the setup server");
        server.server.wait().expect("stopped");
        server.http = http;
        server.server = spawn(
            &program,
            &server.directory,
            &[("STALWART_PUBLIC_URL", format!("http://127.0.0.1:{http}"))],
        );
        answers(http, request, "HTTP/");
        answers(lmtp, "", "220");
        answers(smtp, "", "220");
        answers(imap, "", "* OK");
        Some(server)
    }

    /// Lifts its limits on how often one address may send, for a test that sends many messages from one.
    pub fn unthrottle(&self) {
        let listed = self.cli(&["query", "MtaInboundThrottle"]);
        let ids: Vec<&str> = listed
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        self.cli(&["delete", "MtaInboundThrottle", "--ids", &ids.join(",")]);
        self.cli(&[
            "create",
            "Action",
            "--json",
            r#"{"@type":"ReloadSettings"}"#,
        ]);
    }

    pub fn cli(&self, arguments: &[&str]) -> String {
        let out = Command::new(&self.cli)
            .args(arguments)
            .env("STALWART_URL", format!("http://127.0.0.1:{}", self.http))
            .env("STALWART_USER", "admin")
            .env("STALWART_PASSWORD", ADMIN_PASSWORD)
            .output()
            .expect("the command line tool");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{arguments:?}:\n{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    /// Everything in the account's inbox and junk folder (its spam filter decides which), as IMAP gives it.
    pub fn mail(&self) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.imap)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let script = format!(
            "a LOGIN new@example.test {PASSWORD}\r\nb SELECT INBOX\r\nc FETCH 1:* BODY[]\r\n\
d SELECT \"Junk Mail\"\r\ne FETCH 1:* BODY[]\r\nf LOGOUT\r\n"
        );
        stream.write_all(script.as_bytes()).expect("send");
        let mut all = Vec::new();
        let _ = stream.read_to_end(&mut all);
        String::from_utf8_lossy(&all).into_owned()
    }
}
