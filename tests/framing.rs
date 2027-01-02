//! What the inbound bridge takes for a request and for an answer of the mail server, and what it does not wait for.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::lmtp::{Lmtp, Say, Step};
use common::{Program, Which, port};

const MESSAGE: &[u8] = b"Subject: t\r\n\r\nbody\r\n";
const AUTH: &str = "Authorization: Bearer test-secret\r\n";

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

fn start(lmtp: u16, extra: &[(&str, &str)]) -> Bridge {
    let port = port();
    let mut program = Program::start(Which::Rust, "inbound", &environment(lmtp, port, extra));
    program.ready(port, |stream| {
        common::write_all(stream, b"PING / HTTP/1.1\r\n\r\n");
        let mut answer = [0; 12];
        stream.read_exact(&mut answer).is_ok() && answer.ends_with(b"501")
    });
    Bridge { program, port }
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(90)))
        .expect("timeout");
    stream
}

/// A POST with these header lines and this body; the status and the body of the answer.
fn post(port: u16, headers: &str, body: &[u8]) -> (u16, String) {
    let mut stream = connect(port);
    let mut request = format!("POST / HTTP/1.1\r\n{AUTH}{headers}\r\n").into_bytes();
    request.extend_from_slice(body);
    common::write_all(&mut stream, &request);
    let (first, _, body) = common::read_http(&mut stream).expect("an answer");
    let status = first.split(' ').nth(1).and_then(|s| s.parse().ok());
    (
        status.expect("a status"),
        String::from_utf8_lossy(&body).into_owned(),
    )
}

fn message(port: u16, rcpt: &str, body: &[u8]) -> (u16, String) {
    let headers = format!(
        "X-Mail-From: secret.sender@example.org\r\nX-Rcpt-To: {rcpt}\r\nContent-Length: {}\r\n",
        body.len()
    );
    post(port, &headers, body)
}

const TO: &str = "secret.rcpt@example.net";

/// 8 and 9: one recipient, said once.
#[test]
fn one_recipient_per_request() {
    let lmtp = Lmtp::start();
    let mut bridge = start(lmtp.port, &[]);
    let length = format!("Content-Length: {}\r\n", MESSAGE.len());
    for headers in [
        "X-Rcpt-To: a@example.net, b@example.net\r\n",
        "X-Rcpt-To: a@example.net\r\nX-Rcpt-To: b@example.net\r\n",
        "X-Rcpt-To: a@example.net\r\nX-Mail-From: a@example.org\r\nX-Mail-From: b@example.org\r\n",
        "X-Rcpt-To: Name <a@example.net>\r\n",
        "",
    ] {
        let (status, _) = post(bridge.port, &format!("{headers}{length}"), MESSAGE);
        assert_eq!(status, 400, "{headers}");
    }
    assert_eq!(lmtp.connections(), 0);
    let quoted = "\"a,b\"@example.net";
    assert_eq!(message(bridge.port, quoted, MESSAGE).0, 200);
    assert!(lmtp.commands().contains(&format!("rcpt to:<{quoted}>")));
    assert_eq!(bridge.program.stop(), 0);
}

/// 10: only a whole reply, with one code, that fits the command, says anything.
#[test]
fn only_a_whole_reply_counts() {
    let rows = [
        (Step::End, Say::Raw("250"), 421),
        (Step::End, Say::Raw("250 stored"), 421),
        (Step::End, Say::Reply("250stored"), 421),
        (Step::End, Say::Reply("250-a\r\n550 b"), 421),
        (Step::End, Say::Reply("2500 stored"), 421),
        (Step::Mail, Say::Reply("354 go on"), 421),
        (Step::Rcpt, Say::Reply("150 wait"), 421),
        (Step::Lhlo, Say::Reply("354 go on"), 421),
        (Step::End, Say::Reply("250"), 200),
    ];
    for (step, say, status) in rows {
        let lmtp = Lmtp::start();
        lmtp.script(step, std::slice::from_ref(&say));
        let mut bridge = start(lmtp.port, &[]);
        assert_eq!(
            message(bridge.port, TO, MESSAGE).0,
            status,
            "{step:?} {say:?}"
        );
        assert_eq!(bridge.program.stop(), 0);
    }
}

/// 11: the length is said once, in digits, and nothing else frames the body.
#[test]
fn a_request_with_another_framing_is_refused() {
    let lmtp = Lmtp::start();
    let mut bridge = start(lmtp.port, &[]);
    let n = MESSAGE.len();
    for framing in [
        format!("Content-Length: {n}\r\nContent-Length: 3\r\n"),
        format!("Content-Length: {n}\r\nContent-Length: {n}\r\n"),
        format!("Content-Length: {n}\r\nTransfer-Encoding: chunked\r\n"),
        format!("Content-Length: {n}\r\nTransfer-Encoding : chunked\r\n"),
        format!("Content-Length : {n}\r\n"),
        format!("Content-Length: +{n}\r\n"),
        format!("Content-Length: {n}\r\n 0\r\n"),
        format!("Content-Length: {n}\r\nno colon\r\n"),
    ] {
        let headers = format!("X-Rcpt-To: {TO}\r\n{framing}");
        assert_eq!(post(bridge.port, &headers, MESSAGE).0, 400, "{framing}");
    }
    assert_eq!(lmtp.connections(), 0);
    assert_eq!(bridge.program.stop(), 0);
}

/// 13: the goodbye of the mail server is not waited for.
#[test]
fn the_goodbye_is_not_waited_for() {
    let lmtp = Lmtp::start();
    lmtp.script(Step::Quit, &[Say::Silent]);
    let mut bridge = start(lmtp.port, &[]);
    let begun = Instant::now();
    assert_eq!(message(bridge.port, TO, MESSAGE).0, 200);
    assert!(
        begun.elapsed() < Duration::from_secs(5),
        "{:?}",
        begun.elapsed()
    );
    assert_eq!(bridge.program.stop(), 0);
}

/// 15: the header section ends at the first empty line, however far that is.
#[test]
fn the_first_empty_line_ends_the_headers() {
    let lmtp = Lmtp::start();
    let mut bridge = start(lmtp.port, &[]);
    let mut body = b"X-Long: ".to_vec();
    body.extend(std::iter::repeat_n(b'x', 70_000));
    body.extend_from_slice(b"\r\nSubject: t\r\n\r\nX-CF-Auth: in the text\r\n\n\ntext\r\n");
    assert_eq!(message(bridge.port, TO, &body).0, 200);
    let sent = lmtp.messages().pop().expect("a message");
    assert_eq!(sent, body);
    assert_eq!(bridge.program.stop(), 0);
}

/// 22: a mail server whose reply never ends does not keep the request.
#[test]
fn an_endless_reply_ends() {
    let lmtp = Lmtp::start();
    lmtp.script(Step::Mail, &[Say::Endless]);
    let mut bridge = start(lmtp.port, &[]);
    assert_eq!(message(bridge.port, TO, MESSAGE).0, 421);
    assert_eq!(bridge.program.stop(), 0);
}

/// 22: a connection that stops speaking is closed, and there is a most of them.
#[test]
fn idle_connections_end_and_are_counted() {
    let lmtp = Lmtp::start();
    let mut bridge = start(lmtp.port, &[]);
    // The probe of the start may still be counted.
    std::thread::sleep(Duration::from_millis(200));
    let mut held: Vec<TcpStream> = (0..64).map(|_| connect(bridge.port)).collect();
    for stream in &mut held {
        common::write_all(stream, b"POST / HTTP/1.1\r\n");
    }
    let (status, _) = post(bridge.port, "", b"");
    assert_eq!(status, 421);
    let begun = Instant::now();
    let mut byte = [0];
    assert_eq!(held[0].read(&mut byte).expect("closed"), 0);
    assert!(
        begun.elapsed() < Duration::from_secs(75),
        "{:?}",
        begun.elapsed()
    );
    common::wait_for("a place to come free", || {
        message(bridge.port, TO, MESSAGE).0 == 200
    });
    assert_eq!(bridge.program.stop(), 0);
}

/// 23: a message that cannot be put away is refused for now.
#[test]
fn no_room_is_said_and_nothing_is_delivered() {
    let lmtp = Lmtp::start();
    let nowhere = format!("{}/no-such-folder", env!("CARGO_TARGET_TMPDIR"));
    let mut bridge = start(lmtp.port, &[("TMPDIR", &nowhere)]);
    let mut body = b"Subject: large\r\n\r\n".to_vec();
    body.extend(std::iter::repeat_n(b'x', 2 << 20));
    assert_eq!(message(bridge.port, TO, &body).0, 421);
    assert_eq!(lmtp.connections(), 0);
    assert_eq!(bridge.program.stop(), 0);
}

/// 24: a log that nobody reads holds up neither the answers nor the stop.
#[test]
fn a_full_log_is_not_waited_for() {
    let lmtp = Lmtp::start();
    let port = port();
    let mut command = Program::command(Which::Rust, "inbound");
    command
        .env_clear()
        .envs(environment(lmtp.port, port, &[]))
        .stdout(Stdio::piped());
    let mut child = command.spawn().expect("the bridge");
    let begun = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(begun.elapsed() < Duration::from_secs(10), "never listened");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Each is refused with a line in the log.
    for _ in 0..2000 {
        let mut stream = connect(port);
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        stream
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
            .expect("sent");
        let mut answer = [0; 12];
        stream.read_exact(&mut answer).expect("an answer");
    }
    common::stop_unread(&mut child);
}

/// 25: neither the words of the mail server nor the content of the switch go into the log or the answer.
#[test]
fn the_words_of_others_stay_out_of_the_log() {
    let lmtp = Lmtp::start();
    lmtp.script(
        Step::Rcpt,
        &[Say::Reply("550 5.1.1 \"john secret\"@[192.0.2.1] unknown")],
    );
    let switch = format!("{}/switch-{}", env!("CARGO_TARGET_TMPDIR"), port());
    std::fs::write(&switch, "false").expect("switch");
    let mut bridge = start(lmtp.port, &[("INBOUND_BRIDGE_PAUSE_FILE", &switch)]);
    let (status, body) = message(bridge.port, TO, MESSAGE);
    assert_eq!((status, body.as_str()), (550, "refused: RCPT 550 5.1.1\n"));
    std::fs::write(&switch, "secret-of-someone").expect("switch");
    assert_eq!(message(bridge.port, TO, MESSAGE).0, 421);
    assert_eq!(bridge.program.stop(), 0);
    let text = bridge.program.text();
    assert!(!text.contains("secret"), "{text}");
}

/// 26: a setting that is not what it says stops the start.
#[test]
fn odd_settings_are_refused_at_the_start() {
    let rows: &[(&str, &str)] = &[
        ("INBOUND_BRIDGE_LMTP_TIMEOUT", "0"),
        ("INBOUND_BRIDGE_LMTP_TIMEOUT", "1_0"),
        ("INBOUND_BRIDGE_PORT", "0"),
        ("LMTP_PORT", "0"),
        ("INBOUND_BRIDGE_MAX_SIZE", "-1"),
        ("INBOUND_BRIDGE_MAX_SIZE", "0"),
        ("INBOUND_BRIDGE_ALLOWED_CLIENTS", "localhost"),
        ("INBOUND_BRIDGE_BACK_URL", "ftp://example.test/"),
        ("INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED", "maybe"),
    ];
    for &(name, value) in rows {
        let env = environment(port(), port(), &[(name, value)]);
        let mut bridge = Program::start(Which::Rust, "inbound", &env);
        let code = bridge.wait(Duration::from_secs(10));
        assert_eq!(code, Some(1), "{name}={value}");
    }
}
