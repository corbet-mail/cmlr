//! The outbound bridge's memory, whatever arrives at once: it stays under its limit, and every message still goes
//! out exactly once.

mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use common::provider::{Act, Providers};
use common::smtp::Client;
use common::stalwart::Stalwart;
use common::{Program, Which, port};

const LIMIT_KIB: usize = 150 * 1024;
/// Just under the size limit, with room for the headers a mail server adds.
const LARGE: usize = 25 * 1024 * 1024 - 64 * 1024;
const SMALL_ONES: usize = 50;

fn bridge(providers: &Providers, listen: u16) -> Program {
    let env: Vec<(String, String)> = [
        ("BRIDGE_HOST", "127.0.0.1"),
        ("BRIDGE_PORT", &listen.to_string()),
        ("BRIDGE_RELAY_CHAIN", "brevo"),
        ("BREVO_API_KEY", "key"),
        // Longer than the providers here take.
        ("BRIDGE_HTTP_TIMEOUT", "120"),
        ("HTTPS_PROXY", &providers.proxy),
        ("SSL_CERT_FILE", &providers.ca_file.display().to_string()),
        // For a test build with glibc, which otherwise keeps freed message buffers in each thread's arena. The
        // release is static musl, which hands them back by itself and does not read this.
        ("MALLOC_MMAP_THRESHOLD_", "131072"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec();
    let mut bridge = Program::start(Which::Rust, "outbound", &env);
    bridge.ready(listen, |_| true);
    bridge
}

fn peak_kib(bridge: &Program) -> usize {
    let status = std::fs::read_to_string(format!("/proc/{}/status", bridge.id())).expect("status");
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .expect("VmHWM");
    line.trim().trim_end_matches(" kB").parse().expect("number")
}

/// A message of about `size` bytes: plain text, or a short text and a file.
fn message(subject: &str, size: usize, file: bool) -> Vec<u8> {
    let head = format!(
        "From: a@example.test\r\nTo: <b@example.org>\r\nSubject: {subject}\r\n\
Message-ID: <{subject}@example.test>\r\nMIME-Version: 1.0\r\n"
    );
    let line = if file {
        "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVowMTIzNDU2Nzg5QUJDREVGR0hJSktMTU5PUFFS\r\n"
    } else {
        "the quick brown fox jumps over the \"lazy\" dog and then does it once again\r\n"
    };
    let body = line.repeat(size.saturating_sub(512) / line.len() + 1);
    if file {
        format!(
            "{head}Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n\r\nsee attached\r\n--x\r\n\
Content-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=f.bin\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{body}--x--\r\n"
        )
    } else {
        format!("{head}\r\n{body}")
    }
    .into_bytes()
}

/// How often each subject reached the provider.
fn subjects(providers: &Providers) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for request in providers.received() {
        let subject = request.body["subject"].as_str().unwrap_or_default();
        *out.entry(subject.to_string()).or_insert(0) += 1;
    }
    out
}

fn names(large: usize) -> Vec<(String, usize, bool)> {
    let large = (0..large).map(|i| (format!("large-{i}"), LARGE, i % 2 == 0));
    let small = (0..SMALL_ONES).map(|i| (format!("small-{i}"), 2000, i % 5 == 0));
    large.chain(small).collect()
}

/// Sends one message as a mail server does: offered again for as long as it is deferred. Returns how often it was.
fn send(listen: u16, data: &[u8], announce: bool) -> usize {
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut deferred = 0;
    loop {
        let mut client = Client::connect(listen);
        client
            .stream
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(200)))
            .expect("timeout");
        client.command("EHLO mx.example.org");
        let size = if announce {
            format!(" SIZE={}", data.len())
        } else {
            String::new()
        };
        client.command(&format!("MAIL FROM:<a@example.test>{size}"));
        client.command("RCPT TO:<b@example.org>");
        let mut reply = client.command("DATA");
        if reply.starts_with("354") {
            client.send(data);
            client.send(b".\r\n");
            reply = client.reply();
        }
        if reply.starts_with("250") {
            return deferred;
        }
        assert!(reply.starts_with("451 4.3.2"), "{reply:?}");
        assert!(Instant::now() < deadline, "never accepted");
        deferred += 1;
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn at_once(large: usize, announce: bool) {
    let providers = Providers::start();
    providers.script(
        "brevo",
        &vec![Act::Late(Duration::from_millis(500)); large + SMALL_ONES],
    );
    let listen = port();
    let mut bridge = bridge(&providers, listen);
    let all = names(large);
    let deferred: usize = std::thread::scope(|scope| {
        let threads: Vec<_> = all
            .iter()
            .map(|(name, size, file)| {
                scope.spawn(move || send(listen, &message(name, *size, *file), announce))
            })
            .collect();
        threads.into_iter().map(|t| t.join().expect("sent")).sum()
    });
    let peak = peak_kib(&bridge);
    eprintln!(
        "{large} large and {SMALL_ONES} small, SIZE announced: {announce}: peak {} MiB, {deferred} deferrals",
        peak / 1024
    );
    assert!(peak < LIMIT_KIB, "peak {peak} KiB");
    let got = subjects(&providers);
    assert_eq!(got.len(), all.len(), "{got:?}");
    assert!(got.values().all(|&n| n == 1), "{got:?}");
    assert_eq!(bridge.stop(), 0);
}

#[test]
fn many_large_messages_at_once() {
    at_once(4, true);
    at_once(10, true);
    // A client that announces no size.
    at_once(4, false);
}

/// The costliest shape for a reader that keeps a note of every line.
#[test]
fn a_large_message_of_two_byte_lines() {
    let providers = Providers::start();
    let listen = port();
    let mut bridge = bridge(&providers, listen);
    let mut data = b"From: a@example.test\r\nSubject: lines\r\n\r\n".to_vec();
    data.extend("\r\n".repeat((LARGE - data.len()) / 2).bytes());
    assert_eq!(send(listen, &data, true), 0);
    let peak = peak_kib(&bridge);
    eprintln!("one message of two-byte lines: peak {} MiB", peak / 1024);
    assert!(peak < LIMIT_KIB, "peak {peak} KiB");
    assert_eq!(subjects(&providers)["lines"], 1);
    assert_eq!(bridge.stop(), 0);
}

/// One large message stuck at the provider: the next one is deferred before it is sent, small ones pass.
#[test]
fn a_large_message_that_does_not_fit_is_deferred() {
    let providers = Providers::start();
    providers.script("brevo", &[Act::Late(Duration::from_secs(45))]);
    let listen = port();
    let mut bridge = bridge(&providers, listen);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| send(listen, &message("first", LARGE, false), true));
        common::wait_for("the first request", || providers.received().len() == 1);
        let second = message("second", LARGE, true);
        let mut client = Client::connect(listen);
        client
            .stream
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(200)))
            .expect("timeout");
        client.command("EHLO mx.example.org");
        client.command(&format!("MAIL FROM:<a@example.test> SIZE={}", second.len()));
        client.command("RCPT TO:<b@example.org>");
        let started = Instant::now();
        assert_eq!(send(listen, &message("small", 2000, false), true), 0);
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(client.command("DATA"), "451 4.3.2 busy, try again later");
        // The session goes on.
        assert_eq!(client.command("NOOP"), "250 OK");
        assert_eq!(first.join().expect("first"), 0);
        send(listen, &second, true);
    });
    let got = subjects(&providers);
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got.values().all(|&n| n == 1), "{got:?}");
    assert_eq!(bridge.stop(), 0);
}

/// Hands the messages to the mail server, one after the other. It limits how often an address connects.
fn submit(smtp: u16, all: &[(String, usize, bool)]) {
    for (name, size, file) in all {
        let data = message(name, *size, *file);
        let mut client = None;
        common::wait_for("the mail server to take a connection", || {
            client = Client::try_connect(smtp);
            if client.is_none() {
                std::thread::sleep(Duration::from_millis(500));
            }
            client.is_some()
        });
        let mut client = client.expect("connected");
        client
            .stream
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(300)))
            .expect("timeout");
        let replies = client.transaction("a@example.test", &["b@example.org"], &data);
        assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
        client.command("QUIT");
    }
}

/// The same from a real mail server, which keeps what is deferred and offers it again.
#[test]
fn stalwart_sends_many_large_messages() {
    for large in [4, 10] {
        let listen = port();
        let Some(stalwart) = Stalwart::start("memory", listen) else {
            return;
        };
        stalwart.unthrottle();
        let providers = Providers::start();
        providers.script(
            "brevo",
            &vec![Act::Late(Duration::from_millis(500)); large + SMALL_ONES],
        );
        let mut bridge = bridge(&providers, listen);
        let all = names(large);
        // Held still while the mail server takes the messages in, so that it then offers them all at once.
        bridge.signal(nix::sys::signal::Signal::SIGSTOP);
        submit(stalwart.smtp, &all);
        bridge.signal(nix::sys::signal::Signal::SIGCONT);
        // A deferred message comes again only after the mail server's retry interval.
        let deadline = Instant::now() + Duration::from_secs(900);
        while providers.received().len() < all.len() {
            assert!(
                Instant::now() < deadline,
                "only {:?}\n{}",
                subjects(&providers),
                bridge.text()
            );
            std::thread::sleep(Duration::from_secs(1));
        }
        // Time for a message sent twice to show.
        std::thread::sleep(Duration::from_secs(10));
        let peak = peak_kib(&bridge);
        let deferred = bridge.text().matches("busy: message deferred").count();
        eprintln!(
            "Stalwart, {large} large and {SMALL_ONES} small: peak {} MiB, {deferred} deferrals",
            peak / 1024
        );
        assert!(peak < LIMIT_KIB, "peak {peak} KiB");
        let got = subjects(&providers);
        assert_eq!(got.len(), all.len(), "{got:?}");
        assert!(got.values().all(|&n| n == 1), "{got:?}");
        assert_eq!(bridge.stop(), 0);
    }
}
