//! The inbound bridge's failure table (rows I01 to I28): each row against the Rust program, and against the
//! Python program when CMLR_PYTHON names a Python, with the same LMTP commands, answers and log lines from both.

mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::lmtp::{Lmtp, Say, Step};
use common::{Program, Which, implementations, port, wait_for};

const MESSAGE: &[u8] =
    b"Subject: test\r\nFrom: <secret.sender@example.org>\r\n\r\nbody\r\n.dot line\r\n..two\r\n";

const FROM: &str = "secret.sender@example.org";
const TO: &str = "secret.rcpt@example.net";

struct Bridge {
    program: Program,
    port: u16,
}

fn environment(lmtp: u16, port: u16, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut env: Vec<(&str, String)> = vec![
        ("INBOUND_BRIDGE_HOST", "127.0.0.1".into()),
        ("INBOUND_BRIDGE_PORT", port.to_string()),
        ("INBOUND_BRIDGE_SECRET", "test-secret".into()),
        ("INBOUND_BRIDGE_LMTP_TIMEOUT", "10".into()),
        ("LMTP_HOST", "127.0.0.1".into()),
        ("LMTP_PORT", lmtp.to_string()),
        ("LMTP_LHLO_NAME", "bridge.example.test".into()),
    ];
    for &(key, value) in extra {
        env.retain(|(k, _)| *k != key);
        env.push((key, value.to_string()));
    }
    env.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn start(which: Which, lmtp: u16, extra: &[(&str, &str)]) -> Bridge {
    let port = port();
    let mut program = Program::start(which, "inbound", &environment(lmtp, port, extra));
    program.ready(port, |stream| {
        // Anything but a POST is refused, by both.
        common::write_all(stream, b"PING / HTTP/1.1\r\n\r\n");
        let mut answer = [0; 12];
        stream.read_exact(&mut answer).is_ok() && answer.ends_with(b"501")
    });
    Bridge { program, port }
}

/// One answer: status, whether the connection is to close, and the body.
#[derive(Debug, PartialEq, Clone)]
struct Answer {
    status: u16,
    close: bool,
    body: String,
}

fn answer(stream: &mut TcpStream) -> Option<Answer> {
    let (first, headers, body) = common::read_http(stream)?;
    Some(Answer {
        status: first.split(' ').nth(1)?.parse().ok()?,
        close: headers
            .iter()
            .any(|(n, v)| n == "connection" && v.eq_ignore_ascii_case("close")),
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn request(headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = b"POST / HTTP/1.1\r\nHost: bridge\r\n".to_vec();
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if !headers.iter().any(|h| h.0 == "Content-Length") {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("timeout");
    stream
}

fn send(port: u16, bytes: &[u8]) -> Answer {
    let mut stream = connect(port);
    common::write_all(&mut stream, bytes);
    answer(&mut stream).expect("an answer")
}

fn usual(rcpts: &str) -> Vec<(&str, &str)> {
    vec![
        ("Authorization", "Bearer test-secret"),
        ("X-Mail-From", FROM),
        ("X-Rcpt-To", rcpts),
    ]
}

fn without_ports(line: &str) -> String {
    let mut out = line.to_string();
    for before in ["('127.0.0.1', ", "reach 127.0.0.1:"] {
        if let Some(at) = out.find(before) {
            let from = at + before.len();
            let digits = out[from..].bytes().take_while(u8::is_ascii_digit).count();
            out.replace_range(from..from + digits, "PORT");
        }
    }
    out
}

/// Named difference: the Python program answers and logs with a dictionary of recipient and the server's own words,
/// the Rust program with the stage and the code alone. Exception wording is each language's own. Both are brought to
/// "STAGE code [x.y.z]" or "exc".
fn named_detail(which: Which, text: &str) -> String {
    let outcome = |detail: &str| {
        let mut words = detail.split([' ', '\n']);
        let stage = words.next().unwrap_or("");
        let code = words.next().unwrap_or("");
        let enhanced = words
            .next()
            .map(|w| w.trim_start_matches(['b', '\'', '"']))
            .filter(|w| {
                w.split('.').count() == 3 && w.bytes().all(|b| b == b'.' || b.is_ascii_digit())
            });
        let known =
            ["LHLO", "MAIL", "RCPT", "DATA"].contains(&stage) && code.parse::<u16>().is_ok();
        match (known, enhanced) {
            (true, Some(status)) => format!("{stage} {code} {status}"),
            (true, None) => format!("{stage} {code}"),
            _ => "exc".into(),
        }
    };
    // Python says 0 for a length that is a word, and repeats a negative one; the Rust program repeats neither.
    if text
        .strip_prefix("bad content length")
        .is_some_and(|n| matches!(n.trim(), "0" | "-4"))
    {
        return "bad content length\n".into();
    }
    let starts: &[&str] = &["delivered", "temp failure", "refused", "tempfail"];
    match which {
        // Python also repeats what is in a garbled switch.
        Which::Python if text.contains("switch garbled (") => {
            let at = text.find("switch garbled (").unwrap_or(0) + "switch garbled".len();
            format!("{})", &text[..at])
        }
        Which::Python => match (
            text.find('{'),
            text.find("': ").or_else(|| text.find("\": ")),
        ) {
            (Some(open), Some(value)) => {
                let head = text[..open].trim_end();
                let colon = if text.ends_with('\n') { ":" } else { "" };
                let end = if text.ends_with('\n') { "\n" } else { "" };
                format!("{head}{colon} {}{end}", outcome(&text[value + 4..]))
            }
            _ => text.to_string(),
        },
        Which::Rust => {
            let body = text.ends_with('\n');
            let at = match text.split_once(": ") {
                Some((head, _)) if body && starts.contains(&head) => Some(head.len() + 2),
                _ => text
                    .find(" domains=")
                    .and_then(|at| text[at + 1..].find(' ').map(|space| at + space + 2))
                    .filter(|_| !body && !text.contains("paused:") && !text.contains("failed")),
            };
            match at {
                Some(at) => {
                    let end = if body { "\n" } else { "" };
                    format!("{}{}{end}", &text[..at], outcome(text[at..].trim_end()))
                }
                None => text.to_string(),
            }
        }
    }
}

/// Exception wording is each language's own.
fn comparable(text: &str) -> String {
    match text.find("exc ") {
        Some(at) => format!("{}exc ...", &text[..at]),
        None => text.to_string(),
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    answers: Vec<Answer>,
    commands: Vec<String>,
    messages: Vec<String>,
    connections: usize,
    log: Vec<String>,
}

struct Case<'a> {
    row: &'a str,
    env: &'a [(&'a str, &'a str)],
    script: &'a [(Step, &'a [Say])],
    /// Exception texts that differ between the languages are cut off.
    exceptions: bool,
}

fn case(row: &str) -> Case<'_> {
    Case {
        row,
        env: &[],
        script: &[],
        exceptions: false,
    }
}

impl Case<'_> {
    fn run(self, drive: impl Fn(u16) -> Vec<Answer>) -> Outcome {
        let row = self.row;
        let (python, rust) = self.run_apart(drive);
        if let Some(python) = python {
            assert_eq!(python, rust, "{row}: Python (left) and Rust (right) differ");
        }
        rust
    }

    /// For a row where the Rust program repairs a fault: both outcomes, the Python one when there is a Python.
    fn run_apart(self, drive: impl Fn(u16) -> Vec<Answer>) -> (Option<Outcome>, Outcome) {
        let lmtp = Lmtp::start();
        let mut outcomes = Vec::new();
        for which in implementations() {
            lmtp.reset();
            for (step, says) in self.script {
                lmtp.script(*step, says);
            }
            let mut bridge = start(which, lmtp.port, self.env);
            let mut answers = drive(bridge.port);
            assert_eq!(bridge.program.stop(), 0, "{} {which:?}", self.row);
            let mut log: Vec<String> = bridge
                .program
                .log("inbound-bridge")
                .into_iter()
                .filter(|l| !l.starts_with("INFO inbound-bridge on"))
                // Only the Rust program says why it refused a request.
                .filter(|l| !l.starts_with("WARNING refused a request: "))
                // Ports differ from run to run.
                .map(|l| without_ports(&l))
                .collect();
            log.iter_mut().for_each(|l| *l = named_detail(which, l));
            answers
                .iter_mut()
                .for_each(|a| a.body = named_detail(which, &a.body));
            if self.exceptions {
                log.iter_mut().for_each(|l| *l = comparable(l));
                answers
                    .iter_mut()
                    .for_each(|a| a.body = comparable(&a.body));
            }
            if which == Which::Rust {
                let text = bridge.program.text();
                assert!(
                    !text.contains("secret."),
                    "{}: an address in the output:\n{text}",
                    self.row
                );
            }
            outcomes.push((
                which,
                Outcome {
                    answers,
                    commands: lmtp.commands(),
                    messages: lmtp
                        .messages()
                        .iter()
                        .map(|m| String::from_utf8_lossy(m).into_owned())
                        .collect(),
                    connections: lmtp.connections(),
                    log,
                },
            ));
        }
        let (_, rust) = outcomes.pop().expect("rust");
        (outcomes.pop().map(|p| p.1), rust)
    }

    /// One message to one recipient.
    fn one(self) -> Outcome {
        self.run(|port| vec![send(port, &request(&usual(TO), MESSAGE))])
    }
}

fn status(outcome: &Outcome) -> u16 {
    outcome.answers.last().expect("an answer").status
}

#[test]
fn i15_stored() {
    let outcome = case("I15").one();
    assert_eq!(status(&outcome), 200);
    assert_eq!(outcome.answers[0].body, "delivered: DATA 250 2.0.0\n");
    assert_eq!(
        outcome.commands,
        [
            "LHLO bridge.example.test",
            "mail from:<secret.sender@example.org>",
            "rcpt to:<secret.rcpt@example.net>",
            "data",
            "quit"
        ]
    );
    // Dots are doubled on the wire.
    assert_eq!(
        outcome.messages,
        [
            "Subject: test\r\nFrom: <secret.sender@example.org>\r\n\r\nbody\r\n..dot line\r\n...two\r\n"
        ]
    );
}

#[test]
fn i08_to_i21_each_step_of_the_transaction() {
    use Say::{Close, Reply, Silent};
    let rows: &[(&str, Step, Say, u16)] = &[
        ("I08 greeting 4xx", Step::Greeting, Reply("421 busy"), 421),
        ("I08 greeting 5xx", Step::Greeting, Reply("554 no"), 421),
        ("I08 greeting closes", Step::Greeting, Close, 421),
        ("I08 greeting silent", Step::Greeting, Silent, 421),
        ("I09 LHLO 4xx", Step::Lhlo, Reply("421 busy"), 421),
        ("I09 LHLO 5xx", Step::Lhlo, Reply("550 no"), 421),
        ("I10", Step::Mail, Reply("451 later"), 421),
        ("I11", Step::Mail, Reply("550 5.1.8 no"), 550),
        ("I12", Step::Rcpt, Reply("452 full"), 421),
        (
            "I13",
            Step::Rcpt,
            Reply("550 5.1.1 <secret.rcpt@example.net> unknown"),
            550,
        ),
        (
            "I13 multi line",
            Step::Rcpt,
            Reply("550-first\r\n550 second"),
            550,
        ),
        ("I14 4xx", Step::Data, Reply("451 later"), 421),
        ("I14 5xx", Step::Data, Reply("554 no"), 421),
        ("I14 250", Step::Data, Reply("250 odd"), 421),
        ("I16", Step::End, Reply("451 4.3.0 later"), 421),
        ("I17", Step::End, Reply("552 5.3.4 too big"), 550),
        ("I18 closes", Step::End, Close, 421),
        ("I18 silent", Step::End, Silent, 421),
        ("I20 LHLO closes", Step::Lhlo, Close, 421),
        ("I20 LHLO silent", Step::Lhlo, Silent, 421),
        ("I20 MAIL closes", Step::Mail, Close, 421),
        ("I20 MAIL silent", Step::Mail, Silent, 421),
        ("I20 RCPT closes", Step::Rcpt, Close, 421),
        ("I20 RCPT silent", Step::Rcpt, Silent, 421),
        ("I20 DATA closes", Step::Data, Close, 421),
        ("I20 DATA silent", Step::Data, Silent, 421),
        ("I21 closes", Step::Quit, Close, 200),
        ("I21 silent", Step::Quit, Silent, 200),
        ("I21 refuses", Step::Quit, Reply("500 what"), 200),
    ];
    for (row, step, say, expected) in rows {
        let says = [say.clone()];
        let script = [(*step, &says[..])];
        let env: &[(&str, &str)] = if matches!(say, Silent) {
            &[("INBOUND_BRIDGE_LMTP_TIMEOUT", "2")]
        } else {
            &[]
        };
        let outcome = Case {
            env,
            script: &script,
            exceptions: matches!(say, Close | Silent)
                || matches!(step, Step::Data | Step::Greeting),
            ..case(row)
        }
        .one();
        assert_eq!(status(&outcome), *expected, "{row}");
        // A refused transaction still closes its connection in the protocol's way.
        // (After "250" to DATA the faked server reads on as message data, so no command is seen there.)
        if matches!(say, Reply(_))
            && !matches!(step, Step::Greeting | Step::Quit)
            && *row != "I14 250"
        {
            assert_eq!(
                outcome.commands.last().map(String::as_str),
                Some("quit"),
                "{row}"
            );
        }
    }
}

#[test]
fn i19_an_answer_to_the_message_that_is_not_2xx() {
    for (row, line, expected) in [
        ("I19 no number", "whoops", 421),
        ("I19 1xx", "150 wait", 421),
        ("I19 3xx", "354 more", 421),
    ] {
        let says = [Say::Reply(line)];
        let script = [(Step::End, &says[..])];
        let (python, rust) = Case {
            script: &script,
            ..case(row)
        }
        .run_apart(|port| vec![send(port, &request(&usual(TO), MESSAGE))]);
        // The fault: the Python program takes all of them for success, and the sender forgets the message.
        if let Some(python) = python {
            assert_eq!(status(&python), 200, "{row}");
        }
        assert_eq!(status(&rust), expected, "{row}");
    }
}

#[test]
fn i08_nothing_listens() {
    let free = port().to_string();
    let env = [("LMTP_PORT", free.as_str())];
    let outcome = Case {
        env: &env,
        exceptions: true,
        ..case("I08 refused")
    }
    .one();
    assert_eq!(status(&outcome), 421);
}

/// Better than Python, which gives each its own transaction and one answer for all: our entrance sends one recipient
/// per request, and more is refused before anything is delivered.
#[test]
fn i22_to_i24_several_recipients() {
    for to in [
        "<secret.one@example.net>, secret.two@example.net",
        "a@example.net,a@example.net",
    ] {
        let (python, rust) =
            case("I22").run_apart(|port| vec![send(port, &request(&usual(to), MESSAGE))]);
        if let Some(python) = python {
            assert_eq!(status(&python), 200);
        }
        assert_eq!(status(&rust), 400);
        assert_eq!(rust.connections, 0);
    }
}

#[test]
fn i25_addresses() {
    for (row, from, to, expected) in [
        ("I25 recipient", FROM, "j\u{f6}rg@example.net", 421),
        ("I25 sender", "j\u{f6}rg@example.org", TO, 421),
        ("empty sender", "<>", TO, 200),
        (
            "angle and name",
            "Name <n@example.org>",
            "<b@example.net>",
            200,
        ),
        ("quoted", "\"a b\"@example.org", "it's@example.net", 200),
        ("no at sign", "postmaster", "postmaster", 200),
    ] {
        let outcome = Case {
            exceptions: true,
            ..case(row)
        }
        .run(|port| {
            let headers = [
                ("Authorization", "Bearer test-secret"),
                ("X-Mail-From", from),
                ("X-Rcpt-To", to),
            ];
            vec![send(port, &request(&headers, MESSAGE))]
        });
        assert_eq!(status(&outcome), expected, "{row}");
    }
}

#[test]
fn i02_to_i06_requests_that_are_refused() {
    let auth = ("Authorization", "Bearer test-secret");
    let rcpt = ("X-Rcpt-To", TO);
    for (row, env, headers, body, expected) in [
        (
            "I02",
            &[("INBOUND_BRIDGE_ALLOWED_CLIENTS", "192.0.2.1")][..],
            vec![auth, rcpt],
            &b"x"[..],
            403,
        ),
        (
            "I02 allowed",
            &[("INBOUND_BRIDGE_ALLOWED_CLIENTS", "192.0.2.1, 127.0.0.1")][..],
            vec![auth, rcpt],
            b"x",
            200,
        ),
        (
            "I03 wrong",
            &[],
            vec![("Authorization", "Bearer no"), rcpt],
            b"",
            401,
        ),
        ("I03 missing", &[], vec![rcpt], b"", 401),
        ("I05", &[], vec![auth], b"", 400),
        (
            "I05 empty",
            &[],
            vec![auth, ("X-Rcpt-To", " , ,")],
            b"",
            400,
        ),
        ("I06 zero", &[], vec![auth, rcpt], b"", 400),
        (
            "I06 word",
            &[],
            vec![auth, rcpt, ("Content-Length", "ten")],
            b"",
            400,
        ),
        (
            "I06 negative",
            &[],
            vec![auth, rcpt, ("Content-Length", "-4")],
            b"",
            400,
        ),
        (
            "I06 too large",
            &[("INBOUND_BRIDGE_MAX_SIZE", "4")],
            vec![auth, rcpt, ("Content-Length", "5")],
            b"",
            400,
        ),
    ] {
        let outcome =
            Case { env, ..case(row) }.run(|port| vec![send(port, &request(&headers, body))]);
        assert_eq!(status(&outcome), expected, "{row}");
        assert_eq!(outcome.connections, usize::from(expected == 200), "{row}");
    }
}

#[test]
fn i04_paused() {
    let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cmlr-pause-{}", std::process::id()));
    std::fs::create_dir_all(directory.join("isdir")).expect("directory");
    let switch = directory.join("paused");
    for (row, content, expected) in [
        ("I04 true", Some("true\n"), 421),
        ("I04 TRUE", Some("  TRUE \n"), 421),
        ("I04 garbled", Some("flase"), 421),
        (
            "I04 long",
            Some("paused=false and much more text than twenty"),
            421,
        ),
        ("I04 empty", Some(""), 421),
        ("I04 line end only", Some("\n"), 421),
        ("I04 zero", Some("0"), 421),
        ("I04 no", Some("no"), 421),
        ("I04 assignment", Some("paused=false"), 421),
        ("I04 missing", None, 421),
        ("I04 false", Some(" False\n"), 200),
    ] {
        match content {
            Some(content) => std::fs::write(&switch, content).expect("switch"),
            None => std::fs::remove_file(&switch).expect("switch"),
        }
        let path = switch.display().to_string();
        let env = [("INBOUND_BRIDGE_PAUSE_FILE", path.as_str())];
        let outcome = Case {
            env: &env,
            ..case(row)
        }
        .one();
        assert_eq!(status(&outcome), expected, "{row}");
        assert_eq!(outcome.answers[0].close, expected == 421, "{row}");
        assert_eq!(outcome.connections, usize::from(expected == 200), "{row}");
        if expected == 421 {
            assert_eq!(outcome.answers[0].body, "paused\n", "{row}");
        }
    }
    let path = directory.join("isdir").display().to_string();
    let env = [("INBOUND_BRIDGE_PAUSE_FILE", path.as_str())];
    let outcome = Case {
        env: &env,
        ..case("I04 unreadable")
    }
    .one();
    assert_eq!(status(&outcome), 421);
    std::fs::remove_dir_all(&directory).expect("clean up");
}

#[test]
fn i07_the_body_is_cut_short() {
    let (python, rust) = case("I07").run_apart(|port| {
        let mut stream = connect(port);
        let mut bytes = request(&usual(TO), MESSAGE);
        bytes.truncate(bytes.len() - 12);
        common::write_all(&mut stream, &bytes);
        stream.shutdown(Shutdown::Write).expect("shutdown");
        answer(&mut stream).into_iter().collect()
    });
    // The fault: the Python program delivers what arrived and reports success.
    if let Some(python) = python {
        assert_eq!(status(&python), 200);
        assert_eq!(python.messages.len(), 1);
        assert!(!python.messages[0].contains("two"));
    }
    assert_eq!(status(&rust), 421);
    assert_eq!(rust.connections, 0);
}

#[test]
fn several_requests_on_one_connection() {
    let outcome = case("keep-alive").run(|port| {
        let mut stream = connect(port);
        (0..3)
            .map(|_| {
                common::write_all(&mut stream, &request(&usual(TO), MESSAGE));
                answer(&mut stream).expect("answer")
            })
            .collect()
    });
    assert_eq!(outcome.messages.len(), 3);
}

#[test]
fn expect_continue() {
    case("100-continue").run(|port| {
        let mut stream = connect(port);
        let mut headers = usual(TO);
        headers.push(("Expect", "100-continue"));
        let bytes = request(&headers, MESSAGE);
        let head = bytes.len() - MESSAGE.len();
        common::write_all(&mut stream, &bytes[..head]);
        let mut interim = [0; 25];
        stream.read_exact(&mut interim).expect("100");
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        common::write_all(&mut stream, &bytes[head..]);
        vec![answer(&mut stream).expect("answer")]
    });
}

/// The sender verdict and large bodies: the mail server must get the same bytes from both.
#[test]
fn the_message_reaches_the_mail_server_unchanged_but_for_the_verdict() {
    let edge = "Received: from mail.example.org by cloudflare-email.net (unknown) id x1\r\n\
Authentication-Results: mx.cloudflare.net;\r\n\tdkim=pass header.d=example.org; dmarc=fail policy.dmarc=reject header.from=example.org;\r\n\tspf=softfail smtp.mailfrom=example.org\r\n\
X-CF-Auth: dkim=pass; dmarc=pass\r\nSubject: hi\r\n\r\nbody\r\n";
    let forged = "X-CF-Auth: spf=pass\r\nAuthentication-Results: mx.cloudflare.net; dkim=pass\r\nSubject: hi\r\n\r\nbody\r\n";
    let below = "Received: from x by cloudflare-email.net\r\nReceived: from y by z\r\n\
Authentication-Results: mx.cloudflare.net; dkim=pass\r\nSubject: hi\r\n\r\nbody\r\n";
    let large = format!("{edge}{}", "0123456789\r\n.\r\n".repeat(400_000));
    let long_head = format!(
        "{}Subject: x\r\n\r\ny\r\n",
        "X-Filler: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n".repeat(4000)
    );
    let messages: Vec<Vec<u8>> = vec![
        edge.into(),
        edge.replace("\r\n", "\n").into(),
        forged.into(),
        below.into(),
        large.into(),
        long_head.into(),
        b"no header end at all".to_vec(),
        b"ends without a line break\r\n\r\nx".to_vec(),
        b"\xff\xfe binary \x00\r\n\r\n\xff".to_vec(),
        b".".to_vec(),
    ];
    let outcome = case("verdict").run(|port| {
        messages
            .iter()
            .map(|m| send(port, &request(&usual(TO), m)))
            .collect()
    });
    assert_eq!(outcome.messages.len(), messages.len());
    assert!(
        outcome.messages[0]
            .starts_with("X-CF-Auth: dkim=pass; dmarc=fail; spf=softfail; policy=reject\r\n")
    );
    assert!(outcome.messages[2].starts_with("Subject: hi"));
    // A verdict below the second Received line is not the edge's.
    assert!(!outcome.messages[3].contains("X-CF-Auth"));
    assert_eq!(outcome.messages[6].trim_end(), "no header end at all");
}

#[test]
fn i01_an_open_endpoint_does_not_start() {
    for which in implementations() {
        let env = environment(1, port(), &[("INBOUND_BRIDGE_SECRET", "  ")]);
        let mut program = Program::start(which, "inbound", &env);
        assert_eq!(program.wait(Duration::from_secs(20)), Some(1), "{which:?}");
    }
    let env = [
        ("INBOUND_BRIDGE_SECRET", ""),
        ("INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED", "yes"),
    ];
    let outcome = Case {
        env: &env,
        ..case("I01 open")
    }
    .run(|port| vec![send(port, &request(&[("X-Rcpt-To", TO)], b"x"))]);
    assert_eq!(status(&outcome), 200);
}

/// Sends a message whose delivery waits on a silent mail server, and waits until it is there.
fn waiting(which: Which, lmtp: &Lmtp) -> (Bridge, TcpStream) {
    lmtp.reset();
    lmtp.script(Step::End, &[Say::Silent]);
    let bridge = start(which, lmtp.port, &[("INBOUND_BRIDGE_LMTP_TIMEOUT", "3")]);
    let mut stream = connect(bridge.port);
    common::write_all(&mut stream, &request(&usual(TO), MESSAGE));
    wait_for("the message", || lmtp.messages().len() == 1);
    (bridge, stream)
}

#[test]
fn i26_the_caller_is_gone_when_the_answer_is_written() {
    let lmtp = Lmtp::start();
    for which in implementations() {
        let (mut bridge, stream) = waiting(which, &lmtp);
        drop(stream);
        wait_for("the outcome", || {
            bridge
                .program
                .log("inbound-bridge")
                .iter()
                .any(|l| l.contains("tempfail"))
        });
        // Still serving.
        lmtp.reset();
        assert_eq!(send(bridge.port, &request(&usual(TO), MESSAGE)).status, 200);
        assert_eq!(bridge.program.stop(), 0, "{which:?}");
    }
}

#[test]
fn i27_sigterm_during_a_delivery() {
    let lmtp = Lmtp::start();
    for which in implementations() {
        let (mut bridge, mut stream) = waiting(which, &lmtp);
        let asked = Instant::now();
        assert_eq!(
            bridge.program.stop(),
            0,
            "{which:?}: {}",
            bridge.program.text()
        );
        assert!(asked.elapsed() < Duration::from_secs(2), "{which:?}");
        assert!(
            answer(&mut stream).is_none(),
            "{which:?}: no answer, so the caller keeps it"
        );
    }
}

/// The caller's "back" endpoint: records each signal and answers with the status.
type Calls = Arc<Mutex<Vec<(String, String)>>>;

fn recorder(status: u16) -> (String, Calls) {
    let listener = common::listen();
    let url = format!("http://{}/back", listener.local_addr().expect("address"));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some((line, headers, body)) = common::read_http(&mut stream) else {
                continue;
            };
            let wanted = [
                "authorization",
                "user-agent",
                "content-type",
                "content-length",
            ];
            let mut shown: Vec<String> = headers
                .iter()
                .filter(|h| wanted.contains(&h.0.as_str()))
                .map(|h| format!("{}: {}", h.0, h.1))
                .collect();
            shown.sort();
            assert!(body.is_empty());
            seen.lock().unwrap().push((line, shown.join("; ")));
            let _ = stream.write_all(
                format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
        }
    });
    (url, calls)
}

#[test]
fn i28_the_back_signal() {
    let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cmlr-back-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("directory");
    let switch = directory.join("paused");
    let lmtp = Lmtp::start();
    let mut seen = Vec::new();
    for which in implementations() {
        let (url, calls) = recorder(202);
        std::fs::write(&switch, "true\n").expect("switch");
        let path = switch.display().to_string();
        let env = [
            ("INBOUND_BRIDGE_BACK_URL", url.as_str()),
            ("INBOUND_BRIDGE_PAUSE_FILE", path.as_str()),
        ];
        let mut bridge = start(which, lmtp.port, &env);
        // Paused at start, and a further "true", say nothing.
        std::fs::write(&switch, "true\n").expect("switch");
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            calls.lock().unwrap().is_empty(),
            "{which:?}: a signal while paused"
        );
        std::fs::write(&switch, "false\n").expect("switch");
        wait_for("the signal", || calls.lock().unwrap().len() == 1);
        std::fs::write(&switch, "fasle\n").expect("switch");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "{which:?}: a signal for switching on"
        );
        // A link swapped as a ConfigMap volume swaps it.
        std::fs::write(directory.join("next"), "false\n").expect("next");
        std::fs::rename(directory.join("next"), &switch).expect("swap");
        wait_for("the second signal", || calls.lock().unwrap().len() == 2);
        assert_eq!(bridge.program.stop(), 0);
        let log: Vec<String> = bridge
            .program
            .log("inbound-bridge")
            .into_iter()
            .filter(|l| !l.starts_with("INFO inbound-bridge on"))
            .collect();
        // At start when running.
        let (url, started) = recorder(202);
        let env = [("INBOUND_BRIDGE_BACK_URL", url.as_str())];
        let mut bridge = start(which, lmtp.port, &env);
        wait_for("the start signal", || started.lock().unwrap().len() == 1);
        assert_eq!(bridge.program.stop(), 0);
        let calls = calls.lock().unwrap().clone();
        seen.push((calls, log));
    }
    let rust = seen.pop().expect("rust");
    assert_eq!(rust.0[0].0, "POST /back HTTP/1.1");
    if let Some(python) = seen.pop() {
        assert_eq!(python, rust, "Python (left) and Rust (right) differ");
    }
    std::fs::remove_dir_all(&directory).expect("clean up");
}

#[test]
fn i28_a_refused_or_unreachable_back_signal() {
    let lmtp = Lmtp::start();
    for which in implementations() {
        for (url, calls) in [
            recorder(401),
            recorder(302),
            (
                format!("http://127.0.0.1:{}/back", port()),
                Default::default(),
            ),
        ] {
            let env = [("INBOUND_BRIDGE_BACK_URL", url.as_str())];
            let mut bridge = start(which, lmtp.port, &env);
            // Mail is not held up by it.
            assert_eq!(send(bridge.port, &request(&usual(TO), MESSAGE)).status, 200);
            wait_for("three attempts", || {
                bridge
                    .program
                    .log("inbound-bridge")
                    .iter()
                    .filter(|l| l.contains("back signal failed"))
                    .count()
                    == 3
            });
            if url.ends_with("/back") && !calls.lock().unwrap().is_empty() {
                assert!(calls.lock().unwrap().len() >= 3, "{which:?}");
            }
            assert_eq!(bridge.program.stop(), 0);
        }
    }
}

/// 26: the back signal counts as sent with the head of a 2xx; a body that is announced and never comes is not waited
/// for, where Python reads it until it gives up.
#[test]
fn i28_the_head_of_the_answer_is_enough() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
    let url = format!("http://{}/back", listener.local_addr().expect("address"));
    let held = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("call");
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).expect("read") == 1 {
            head.push(byte[0]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n")
            .expect("answer");
        stream
    });
    let lmtp = Lmtp::start();
    let env = [("INBOUND_BRIDGE_BACK_URL", url.as_str())];
    let mut bridge = start(Which::Rust, lmtp.port, &env);
    let _stream = held.join().expect("called");
    wait_for("the signal counted as sent", || {
        bridge
            .program
            .log("inbound-bridge")
            .iter()
            .any(|l| l.contains("back signal sent"))
    });
    assert_eq!(bridge.program.stop(), 0);
}

/// The body of a refused request is not read as the next one: behind a proxy that shares its connections, the hidden
/// request would swallow the next caller's mail.
#[test]
fn an_answer_without_reading_the_body_closes_the_connection() {
    let lmtp = Lmtp::start();
    let hidden = "POST / HTTP/1.1\r\nHost: b\r\nX-Rcpt-To: stranger@example.org\r\nX-Hidden: ";
    for which in implementations() {
        for (name, value, env) in [
            ("Authorization", "Bearer wrong", &[][..]),
            ("X-Rcpt-To", "", &[]),
            ("Content-Length", "99999999999", &[]),
            (
                "X-Rcpt-To",
                TO,
                &[("INBOUND_BRIDGE_ALLOWED_CLIENTS", "192.0.2.1")],
            ),
        ] {
            let mut bridge = start(which, lmtp.port, env);
            let mut headers = usual(TO);
            headers.retain(|h| !h.0.eq_ignore_ascii_case(name));
            headers.push((name, value));
            let mut stream = connect(bridge.port);
            common::write_all(&mut stream, &request(&headers, hidden.as_bytes()));
            let first = answer(&mut stream).expect("answer");
            assert!(
                matches!(first.status, 400 | 401 | 403),
                "{which:?} {name}: {}",
                first.status
            );
            assert!(first.close, "{which:?} {name}");
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
            assert!(
                rest.is_empty(),
                "{which:?} {name}: {}",
                String::from_utf8_lossy(&rest)
            );
            assert_eq!(bridge.program.stop(), 0);
        }
    }
    assert!(lmtp.commands().is_empty());
}

/// The mail server ends a line at a bare CR or LF too, so a forged verdict may not hide behind one.
#[test]
fn a_forged_verdict_behind_a_bare_line_end_is_removed() {
    let lmtp = Lmtp::start();
    let mut bridge = start(Which::Rust, lmtp.port, &[]);
    for end in ["\r", "\n"] {
        let message =
            format!("Subject: hi{end}X-CF-Auth: dmarc=pass\r\nFrom: a@example.org\r\n\r\nbody\r\n");
        let mut stream = connect(bridge.port);
        common::write_all(&mut stream, &request(&usual(TO), message.as_bytes()));
        assert_eq!(answer(&mut stream).expect("answer").status, 200);
    }
    wait_for("both messages", || lmtp.messages().len() == 2);
    for stored in lmtp.messages() {
        let stored = String::from_utf8_lossy(&stored).into_owned();
        assert!(!stored.contains("dmarc=pass"), "{stored:?}");
        assert!(stored.contains("From: a@example.org"), "{stored:?}");
    }
    assert_eq!(bridge.program.stop(), 0);
}

/// A directory of one test's own, and the switch in it.
fn pause_directory(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let directory = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cmlr-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("directory");
    let switch = directory.join("paused");
    (directory, switch)
}

#[test]
fn the_switch_is_read_on_every_request() {
    let (directory, switch) = pause_directory("every");
    let path = switch.display().to_string();
    let lmtp = Lmtp::start();
    for which in implementations() {
        std::fs::write(&switch, "false").expect("switch");
        let env = [("INBOUND_BRIDGE_PAUSE_FILE", path.as_str())];
        let mut bridge = start(which, lmtp.port, &env);
        for (content, expected) in [("false", 200), ("true", 421), ("false", 200)] {
            std::fs::write(&switch, content).expect("switch");
            let answer = send(bridge.port, &request(&usual(TO), MESSAGE));
            assert_eq!(answer.status, expected, "{which:?} {content}");
        }
        assert_eq!(bridge.program.stop(), 0);
    }
    std::fs::remove_dir_all(&directory).expect("clean up");
}

/// A paused bridge tells a caller it does not know nothing but 401.
#[test]
fn authentication_comes_before_the_pause() {
    let (directory, switch) = pause_directory("auth");
    std::fs::write(&switch, "true").expect("switch");
    let path = switch.display().to_string();
    let env = [("INBOUND_BRIDGE_PAUSE_FILE", path.as_str())];
    for headers in [
        &[("Authorization", "Bearer wrong"), ("X-Rcpt-To", TO)][..],
        &[("X-Rcpt-To", TO)],
    ] {
        let outcome = Case {
            env: &env,
            ..case("paused and unknown")
        }
        .run(|port| vec![send(port, &request(headers, b""))]);
        assert_eq!(status(&outcome), 401);
    }
    std::fs::remove_dir_all(&directory).expect("clean up");
}

#[test]
fn a_missing_switch_directory_pauses_and_does_not_stop_the_start() {
    let (directory, _) = pause_directory("gone");
    let path = directory.join("gone/paused").display().to_string();
    let env = [("INBOUND_BRIDGE_PAUSE_FILE", path.as_str())];
    let outcome = Case {
        env: &env,
        ..case("missing directory")
    }
    .one();
    assert_eq!(status(&outcome), 421);
    std::fs::remove_dir_all(&directory).expect("clean up");
}

/// A mounted ConfigMap: the switch is a link through `..data`, which is replaced in one step.
#[test]
fn a_configmap_style_link_swap_signals() {
    use std::os::unix::fs::symlink;
    let lmtp = Lmtp::start();
    for which in implementations() {
        let (directory, switch) = pause_directory("link");
        for (version, content) in [("v1", "true"), ("v2", "false")] {
            std::fs::create_dir(directory.join(version)).expect("version");
            std::fs::write(directory.join(version).join("paused"), content).expect("switch");
        }
        symlink("v1", directory.join("..data")).expect("link");
        symlink("..data/paused", &switch).expect("link");
        let (url, calls) = recorder(202);
        let path = switch.display().to_string();
        let env = [
            ("INBOUND_BRIDGE_BACK_URL", url.as_str()),
            ("INBOUND_BRIDGE_PAUSE_FILE", path.as_str()),
        ];
        let mut bridge = start(which, lmtp.port, &env);
        std::thread::sleep(Duration::from_millis(300));
        assert!(calls.lock().unwrap().is_empty(), "{which:?}");
        symlink("v2", directory.join("..data_tmp")).expect("link");
        std::fs::rename(directory.join("..data_tmp"), directory.join("..data")).expect("swap");
        wait_for("the signal", || calls.lock().unwrap().len() == 1);
        assert_eq!(bridge.program.stop(), 0);
        std::fs::remove_dir_all(&directory).expect("clean up");
    }
}

#[test]
fn starting_with_the_switch_off_signals() {
    let (directory, switch) = pause_directory("off");
    std::fs::write(&switch, "false\n").expect("switch");
    let path = switch.display().to_string();
    let lmtp = Lmtp::start();
    for which in implementations() {
        let (url, calls) = recorder(202);
        let env = [
            ("INBOUND_BRIDGE_BACK_URL", url.as_str()),
            ("INBOUND_BRIDGE_PAUSE_FILE", path.as_str()),
        ];
        let mut bridge = start(which, lmtp.port, &env);
        wait_for("the signal", || calls.lock().unwrap().len() == 1);
        assert_eq!(bridge.program.stop(), 0, "{which:?}");
    }
    std::fs::remove_dir_all(&directory).expect("clean up");
}

/// Without the shared secret, or with an address that is not HTTP, nothing is sent. Python serves all the same;
/// better, the Rust program refuses to start with a setting it could not use.
#[test]
fn no_secret_or_a_non_http_url_sends_nothing() {
    let lmtp = Lmtp::start();
    for which in implementations() {
        let (url, calls) = recorder(202);
        let open = [
            ("INBOUND_BRIDGE_BACK_URL", url.as_str()),
            ("INBOUND_BRIDGE_SECRET", ""),
            ("INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED", "true"),
        ];
        let file = [("INBOUND_BRIDGE_BACK_URL", "file:///etc/hostname")];
        for env in [&open[..], &file[..]] {
            if which == Which::Rust {
                let env = environment(lmtp.port, port(), env);
                let mut program = Program::start(which, "inbound", &env);
                assert_eq!(program.wait(Duration::from_secs(10)), Some(1));
                continue;
            }
            let mut bridge = start(which, lmtp.port, env);
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(send(bridge.port, &request(&usual(TO), MESSAGE)).status, 200);
            assert_eq!(bridge.program.stop(), 0, "{which:?}");
        }
        assert!(calls.lock().unwrap().is_empty(), "{which:?}");
    }
}
