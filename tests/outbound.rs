//! The outbound bridge's failure table (rows O01 to O26; the stop rows are in stop.rs): each row against the Rust program, and against the
//! Python program when CMLR_PYTHON names a Python, with the same requests, replies and log lines from both.

mod common;

use std::time::{Duration, Instant};

use common::outbound::environment;
use common::outbound::{Bridge, start};
use common::provider::{Act, Providers, Received};
use common::smtp::Client;
use common::{Program, Which, implementations, port, wait_for};

const MESSAGE: &[u8] = b"From: Sender <secret.sender@example.org>\r\n\
To: <secret.rcpt@example.net>\r\n\
Subject: test\r\n\
Message-ID: <m1@example.org>\r\n\
\r\n\
body\r\n\
..a line with a leading dot\r\n";

/// The parts of a log line both languages share. Named difference: of a failed request Python logs the start of the
/// provider's answer with addresses cut out, the Rust program the status alone. An exception's wording is each one's
/// own.
fn comparable(log: Vec<String>) -> Vec<String> {
    log.into_iter()
        .filter(|line| !line.starts_with("INFO mail-bridge listening"))
        .map(|line| {
            let cut = [(" failed: ", "failed"), (" last=", "last=")]
                .iter()
                .find_map(|(mark, keep)| {
                    line.find(mark)
                        .map(|at| at + line[at..].find(keep).unwrap_or(0) + keep.len())
                });
            match cut {
                Some(end) => line[..end].to_string(),
                None => line,
            }
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct Outcome {
    replies: Vec<String>,
    requests: Vec<Received>,
    log: Vec<String>,
}

/// Runs `drive` against each implementation, requires the same outcome, and returns it.
fn both(
    row: &str,
    extra: &[(&str, &str)],
    scripts: &[(&str, &[Act])],
    drive: impl Fn(&mut Client) -> Vec<String>,
) -> Outcome {
    let providers = Providers::start();
    let mut outcomes = Vec::new();
    for which in implementations() {
        providers.reset();
        for (relay, acts) in scripts {
            providers.script(relay, acts);
        }
        let mut bridge = start(which, &providers, extra);
        let mut client = Client::connect(bridge.port);
        let replies = drive(&mut client)
            .into_iter()
            // The greeting names the host and the capabilities are listed; only the rest is compared.
            .map(|r| {
                if r.starts_with("250-") {
                    let mut words: Vec<&str> = r.split('|').skip(1).collect();
                    words.sort_unstable();
                    words.join("|")
                } else {
                    r
                }
            })
            .collect();
        drop(client);
        assert_eq!(
            bridge.program.stop(),
            0,
            "{row} {which:?}: {}",
            bridge.program.text()
        );
        let log = bridge.program.log("mail-bridge");
        if std::env::var("CMLR_DEBUG").is_ok() {
            eprintln!("{which:?}:\n{}", bridge.program.text());
        }
        if which == Which::Rust {
            let text = bridge.program.text();
            assert!(
                !text.contains("secret."),
                "{row}: an address in the output:\n{text}"
            );
        }
        outcomes.push((
            which,
            Outcome {
                replies,
                requests: providers.received(),
                log: comparable(log),
            },
        ));
    }
    let (_, rust) = outcomes.pop().expect("rust");
    if let Some((_, python)) = outcomes.pop() {
        assert_eq!(python, rust, "{row}: Python (left) and Rust (right) differ");
    }
    rust
}

fn send(client: &mut Client) -> Vec<String> {
    client.transaction(
        "secret.sender@example.org",
        &["secret.rcpt@example.net"],
        MESSAGE,
    )
}

fn last(outcome: &Outcome) -> &str {
    outcome.replies.last().expect("a reply")
}

fn called(outcome: &Outcome) -> Vec<&str> {
    outcome.requests.iter().map(|r| r.relay.as_str()).collect()
}

/// One row about the first provider: what it did, and that the second was asked or not.
fn first_provider(row: &str, act: Act, reply: &str, asked: &[&str]) -> Outcome {
    // Only the rows about lateness have a short limit: a loaded machine is late by itself.
    let short: &[(&str, &str)] = &[("BRIDGE_HTTP_TIMEOUT", "2")];
    let timed = matches!(act, Act::Late(_) | Act::Silent);
    let outcome = both(
        row,
        if timed { short } else { &[] },
        &[("resend", &[act])],
        send,
    );
    assert_eq!(last(&outcome), reply, "{row}");
    assert_eq!(called(&outcome), asked, "{row}");
    outcome
}

const VIA_SECOND: &str = "250 2.0.0 accepted via brevo";

#[test]
fn o08_to_o11_answers_of_the_first_provider() {
    let accepted = first_provider(
        "O08",
        Act::Accept,
        "250 2.0.0 accepted via resend",
        &["resend"],
    );
    assert_eq!(accepted.requests[0].key, "authorization: Bearer key-resend");
    assert_eq!(
        accepted.requests[0].body["text"],
        "body\r\n.a line with a leading dot\r\n"
    );
    first_provider(
        "O09",
        Act::Answer(422, r#"{"message":"no"}"#),
        VIA_SECOND,
        &["resend", "brevo"],
    );
    first_provider(
        "O09 quota",
        Act::Answer(429, "slow down"),
        VIA_SECOND,
        &["resend", "brevo"],
    );
    first_provider(
        "O10",
        Act::Answer(500, "oops secret.rcpt@example.net"),
        VIA_SECOND,
        &["resend", "brevo"],
    );
    for status in [301, 302, 307, 308] {
        first_provider(
            "O11",
            Act::Redirect(status),
            VIA_SECOND,
            &["resend", "brevo"],
        );
    }
    first_provider(
        "O11 202",
        Act::Answer(202, "{}"),
        VIA_SECOND,
        &["resend", "brevo"],
    );
}

/// MailerSend takes a message it then sends to nobody: every recipient is on its block list. The Python program counts
/// that as sent.
#[test]
fn o13_mailersend_suppressed_all_recipients() {
    // Better than Python, which takes a warning that some are suppressed for success: one that does not name them
    // counts for nobody.
    for (warning, asked) in [
        ("ALL_SUPPRESSED", &["mailersend", "brevo"][..]),
        ("SOME_SUPPRESSED", &["mailersend", "brevo"][..]),
    ] {
        let providers = Providers::start();
        let answer: &'static str = match warning {
            "ALL_SUPPRESSED" => r#"{"warnings":[{"type":"ALL_SUPPRESSED"}]}"#,
            _ => r#"{"warnings":[{"type":"SOME_SUPPRESSED"}]}"#,
        };
        providers.script("mailersend", &[Act::Answer(202, answer)]);
        let mut bridge = start(
            Which::Rust,
            &providers,
            &[("BRIDGE_RELAY_CHAIN", "mailersend,brevo")],
        );
        let replies = send(&mut Client::connect(bridge.port));
        assert!(
            replies.last().unwrap().starts_with("250"),
            "{warning}: {replies:?}"
        );
        let called: Vec<String> = providers.received().into_iter().map(|r| r.relay).collect();
        assert_eq!(called, asked, "{warning}");
        assert_eq!(bridge.program.stop(), 0);
    }
}

/// MailerSend takes ten in `cc`; with more the next provider is asked, without a request to it.
#[test]
fn more_copies_than_mailersend_takes() {
    for (count, asked) in [(10, "mailersend"), (11, "brevo")] {
        let providers = Providers::start();
        let mut bridge = start(
            Which::Rust,
            &providers,
            &[("BRIDGE_RELAY_CHAIN", "mailersend,brevo")],
        );
        let rcpts: Vec<String> = (0..=count).map(|i| format!("h{i}@example.net")).collect();
        let rcpts: Vec<&str> = rcpts.iter().map(String::as_str).collect();
        let message = format!(
            "From: a@example.org\r\nTo: {}\r\nCc: {}\r\n\r\nx\r\n",
            rcpts[0],
            rcpts[1..].join(",\r\n ")
        );
        let replies =
            Client::connect(bridge.port).transaction("a@example.org", &rcpts, message.as_bytes());
        assert!(
            replies.last().unwrap().starts_with("250"),
            "{count}: {replies:?}"
        );
        let called: Vec<String> = providers.received().into_iter().map(|r| r.relay).collect();
        assert_eq!(called, [asked], "{count}");
        assert_eq!(bridge.program.stop(), 0);
    }
}

/// No request is over what a provider takes: the fiftieth recipient is put off.
#[test]
fn the_fiftieth_recipient_is_put_off() {
    let providers = Providers::start();
    let mut bridge = start(Which::Rust, &providers, &[]);
    let mut client = Client::connect(bridge.port);
    client.command("EHLO mx.example.org");
    client.command("MAIL FROM:<a@example.org>");
    for i in 0..49 {
        assert_eq!(
            client.command(&format!("RCPT TO:<h{i}@example.net>")),
            "250 OK"
        );
    }
    assert_eq!(
        client.command("RCPT TO:<last@example.net>"),
        "452 4.5.3 Error: too many recipients"
    );
    assert!(client.command("DATA").starts_with("354"));
    client.send(MESSAGE);
    client.send(b".\r\n");
    assert!(client.reply().starts_with("250"));
    // All hidden: one request for each.
    assert_eq!(providers.received().len(), 49);
    assert_eq!(bridge.program.stop(), 0);
}

#[test]
fn o12_o13_a_200_that_does_not_mean_sent() {
    for (relay, bodies) in [
        (
            "smtp2go",
            [
                r#"{"data": {"succeeded": 0, "failed": 1}}"#,
                r#"{"data": {}}"#,
                r#"{"data": {"succeeded": "1"}}"#,
                r#"{"data": []}"#,
                "not json",
                "",
            ],
        ),
        (
            "postmark",
            [
                r#"{"ErrorCode": 406}"#,
                r#"{}"#,
                r#"{"ErrorCode": "0"}"#,
                r#"[0]"#,
                "not json",
                "",
            ],
        ),
    ] {
        for body in bodies {
            let chain = format!("{relay},brevo");
            let outcome = both(
                "O12/O13",
                &[("BRIDGE_RELAY_CHAIN", &chain)],
                &[(relay, &[Act::Answer(200, body)])],
                send,
            );
            assert_eq!(last(&outcome), VIA_SECOND, "O12 {relay} {body}");
            assert_eq!(called(&outcome), [relay, "brevo"], "O12 {relay} {body}");
        }
    }
}

#[test]
fn o14_to_o19_the_connection_fails() {
    let both_asked = ["resend", "brevo"];
    first_provider("O14", Act::Unreachable, VIA_SECOND, &both_asked);
    first_provider("O15", Act::UntrustedCertificate, VIA_SECOND, &both_asked);
    // O16 to O19: the first provider had the whole request, the second is asked all the same.
    first_provider("O16", Act::CloseAfterRequest, VIA_SECOND, &both_asked);
    first_provider("O17", Act::HalfStatus, VIA_SECOND, &both_asked);
    first_provider("O18", Act::HalfBody, VIA_SECOND, &both_asked);
    first_provider(
        "O19",
        Act::Late(Duration::from_millis(3000)),
        VIA_SECOND,
        &both_asked,
    );
    first_provider("O19 never", Act::Silent, VIA_SECOND, &both_asked);
}

/// Sending a large request and waiting for the answer are each given the whole timeout.
#[test]
fn o19_a_slow_upload_is_not_counted_against_the_answer() {
    let mut message = b"From: a@example.org\r\n\r\n".to_vec();
    message.extend(format!("{}\r\n", "x".repeat(990)).repeat(20_000).bytes());
    let outcome = both(
        "O19 upload",
        &[("BRIDGE_HTTP_TIMEOUT", "10")],
        &[("resend", &[Act::SlowUpload(Duration::from_millis(7000))])],
        |client| client.transaction("a@example.org", &["b@example.net"], &message),
    );
    assert_eq!(last(&outcome), "250 2.0.0 accepted via resend");
}

#[test]
fn o20_every_provider_fails() {
    let down: &[Act] = &[Act::Answer(503, "down for secret.rcpt@example.net")];
    let outcome = both(
        "O20",
        &[],
        &[
            ("resend", down),
            ("brevo", down),
            ("mailersend", down),
            ("smtp2go", down),
        ],
        send,
    );
    assert_eq!(last(&outcome), "451 4.4.0 all relays failed, will retry");
    assert_eq!(
        called(&outcome),
        ["resend", "brevo", "mailersend", "smtp2go"]
    );
}

/// Each provider's request for one message with everything a message can carry.
#[test]
fn every_provider_gets_the_same_request() {
    let message = b"From: =?utf-8?q?J=C3=BCrgen?= <secret.sender@example.org>\r\n\
To: <secret.rcpt@example.net>\r\nCc: other@example.net\r\nReply-To: team@example.org\r\nSubject: =?utf-8?q?Gr=C3=BC=C3=9Fe?=\r\n\
Message-ID: <m2@example.org>\r\nIn-Reply-To: <m1@example.org>\r\nReferences: <m0@example.org> <a/b@example.org>\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n\
--x\r\nContent-Type: multipart/alternative; boundary=y\r\n\r\n\
--y\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nplain\r\n\
--y\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<img src=cid:logo>\r\n\
--y\r\nContent-Type: text/calendar; method=request\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n\
--y--\r\n\
--x\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
--x\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename*=utf-8''%C3%A9.pdf\r\n\r\npdf\r\n\
--x--\r\n";
    // Named difference: a part these two cannot carry goes along as a file, where Python leaves it out. They are
    // compared without such parts.
    let text = String::from_utf8_lossy(message).into_owned();
    let calendar = "--y\r\nContent-Type: text/calendar; method=request\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n";
    let image = "--x\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n";
    assert!(text.contains(calendar) && text.contains(image));
    for relay in ["brevo", "resend", "mailersend", "smtp2go", "postmark"] {
        let message = match relay {
            "brevo" => text.replace(calendar, "").replace(image, ""),
            "mailersend" => text.replace(calendar, ""),
            _ => text.clone(),
        };
        let outcome = both(relay, &[("BRIDGE_RELAY_CHAIN", relay)], &[], |client| {
            client.transaction(
                "secret.sender@example.org",
                &[
                    "secret.rcpt@example.net",
                    "other@example.net",
                    "secret.rcpt@example.net",
                ],
                message.as_bytes(),
            )
        });
        assert_eq!(last(&outcome), format!("250 2.0.0 accepted via {relay}"));
        assert_eq!(called(&outcome), [relay]);
    }
}

#[test]
fn o23_microsoft_recipients_take_the_routing_relay_first() {
    // Both recipients visible: hidden ones the two programs send differently.
    let text = String::from_utf8_lossy(MESSAGE)
        .replace("<secret.rcpt@example.net>", "x@example.net, y@Outlook.com");
    let to = |client: &mut Client| {
        client.transaction(
            "secret.sender@example.org",
            &["x@example.net", "y@Outlook.com"],
            text.as_bytes(),
        )
    };
    let routed = both(
        "O23",
        &[],
        &[("postmark", &[Act::Answer(429, "limit")])],
        to,
    );
    assert_eq!(called(&routed), ["postmark", "resend"]);
    let off = both("O23 off", &[("BRIDGE_MS_ROUTING_ENABLE", "off")], &[], to);
    assert_eq!(called(&off), ["resend"]);
    let moved = both(
        "O23 moved",
        &[("BRIDGE_MS_ROUTING_RELAY", "brevo")],
        &[("brevo", &[Act::Answer(500, "")])],
        to,
    );
    assert_eq!(called(&moved), ["brevo", "resend"]);
    let no_key = both("O23 no key", &[("POSTMARK_API_KEY", "")], &[], to);
    assert_eq!(called(&no_key), ["resend"]);
}

#[test]
fn o01_a_client_that_is_not_allowed() {
    let outcome = both(
        "O01",
        &[("BRIDGE_ALLOWED_CLIENTS", "192.0.2.0/24")],
        &[],
        send,
    );
    assert_eq!(outcome.replies[1], "550 5.7.1 relaying denied");
    assert!(outcome.requests.is_empty());
    assert!(last(&outcome).starts_with("503"));
}

#[test]
fn o02_commands() {
    let outcome = both("O02", &[], &[], |client| {
        let long = ["X".repeat(600), "NOOP ".repeat(300)];
        [
            "MAIL FROM:<a@example.org>",
            "RCPT TO:<a@example.org>",
            "DATA",
            "HELO",
            "EHLO",
            "HELO mx.example.org",
            "RCPT TO:<a@example.org>",
            "DATA",
            "MAIL FROM:<a@example.org> SIZE=1",
            "MAIL",
            "MAIL FROM:",
            "MAIL TO:<a@example.org>",
            "MAIL FROM:<a@b@c>",
            "MAIL FROM:<a@example.org>",
            "MAIL FROM:<a@example.org>",
            "RCPT",
            "RCPT TO:<>x",
            "RCPT TO:<a@example.net> NOTIFY=NEVER",
            "DATA",
            "RSET x",
            "RSET",
            "EHLO mx.example.org",
            "MAIL FROM:<> BODY=8BITMIME SIZE=10 SMTPUTF8",
            "RSET",
            "MAIL FROM:<a@example.org> BODY=BINARY",
            "MAIL FROM:<a@example.org> SIZE=999999999",
            "MAIL FROM:<a@example.org> SIZE=x",
            "MAIL FROM:<a@example.org> AUTH=<>",
            "MAIL FROM:<a@example.org> SMTPUTF8=1",
            "mail from: <a@example.org>",
            "rcpt to:a@example.net",
            "DATA now",
            "NOOP",
            "VRFY a@example.org",
            "VRFY",
            "EXPN x",
            "STARTTLS",
            "AUTH PLAIN x",
            "HELP MAILX",
            "HELP DATA",
            "",
            "QUIT now",
            "BOGUS",
            "GET / HTTP/1.1",
        ]
        .into_iter()
        .chain(long.iter().map(String::as_str))
        .chain(["BOGUS"; 4])
        .map(|c| client.command(c))
        .collect()
    });
    assert!(outcome.requests.is_empty());
}

#[test]
fn o03_o04_too_large_and_too_long_a_line() {
    let big = format!("{}\r\n", "x".repeat(70)).repeat(40);
    let outcome = both(
        "O03",
        &[("BRIDGE_MAX_MESSAGE_SIZE", "1000")],
        &[],
        |client| {
            let mut replies =
                client.transaction("a@example.org", &["b@example.net"], big.as_bytes());
            replies.push(client.command("MAIL FROM:<a@example.org> SIZE=1001"));
            replies.push(client.command("MAIL FROM:<a@example.org> SIZE=1000"));
            replies
        },
    );
    assert_eq!(outcome.replies[4], "552 Error: Too much mail data");
    assert!(outcome.requests.is_empty());
    for (length, reply) in [
        (999, "250 2.0.0 accepted via resend"),
        (1000, "500 Line too long (see RFC5321 4.5.3.1.6)"),
        (5000, "500 Line too long (see RFC5321 4.5.3.1.6)"),
        (200_000, "500 Line too long (see RFC5321 4.5.3.1.6)"),
    ] {
        let message = format!(
            "From: a@example.org\r\n\r\n{}\r\nend\r\n",
            "x".repeat(length)
        );
        let outcome = both("O04", &[], &[], |client| {
            client.transaction("a@example.org", &["b@example.net"], message.as_bytes())
        });
        assert_eq!(last(&outcome), reply, "O04 {length}");
        assert_eq!(
            outcome.requests.len(),
            usize::from(reply.starts_with("250"))
        );
    }
}

#[test]
fn o05_the_connection_closes_before_the_final_dot() {
    let outcome = both("O05", &[], &[], |client| {
        let mut replies = vec![client.command("EHLO mx.example.org")];
        replies.push(client.command("MAIL FROM:<a@example.org>"));
        replies.push(client.command("RCPT TO:<b@example.net>"));
        replies.push(client.command("DATA"));
        client.send(MESSAGE);
        let _ = client.stream.get_ref().shutdown(std::net::Shutdown::Write);
        replies.push(client.reply());
        replies
    });
    assert_eq!(last(&outcome), "");
    assert!(outcome.requests.is_empty());
}

#[test]
fn o07_a_message_without_one_sender() {
    let outcome = both("O07", &[], &[], |client| {
        client.transaction(
            "a@example.org",
            &["b@example.net"],
            b"From: a@example.org, c@example.org\r\n\r\nx\r\n",
        )
    });
    assert_eq!(last(&outcome), "550 5.1.0 missing sender or recipient");
    assert!(outcome.requests.is_empty());
}

/// The fault: a mail whose only part cannot be a text body is deferred by the Python program until the mail server
/// gives it up. The Rust program sends the part as a file.
#[test]
fn o06_a_single_part_that_is_not_readable_text() {
    let providers = Providers::start();
    for (header, says) in [
        ("application/pdf", "(no text body)"),
        (
            "text/plain; charset=nonsense",
            "(part of this message could not be read and is attached as a file)",
        ),
    ] {
        let message = format!("From: a@example.org\r\nContent-Type: {header}\r\n\r\nx\r\n");
        for which in implementations() {
            providers.reset();
            let mut bridge = start(which, &providers, &[]);
            let mut client = Client::connect(bridge.port);
            let replies =
                client.transaction("a@example.org", &["b@example.net"], message.as_bytes());
            let reply = replies.last().expect("a reply");
            if which == Which::Python {
                assert!(reply.starts_with("451 "), "{header}: {reply}");
                assert!(providers.received().is_empty());
            } else {
                assert_eq!(reply, "250 2.0.0 accepted via resend", "{header}");
                let body = providers.received()[0].body.clone();
                assert_eq!(body["text"], says);
                assert_eq!(body["attachments"][0]["content"], "eA0K", "{body}");
            }
            assert_eq!(bridge.program.stop(), 0);
        }
    }
}

#[test]
fn o21_o22_a_chain_that_cannot_work_does_not_start() {
    let providers = Providers::start();
    let none: &[(&str, &str)] = &[
        ("BREVO_API_KEY", ""),
        ("RESEND_API_KEY", ""),
        ("MAILERSEND_API_KEY", ""),
        ("SMTP2GO_API_KEY", ""),
        ("POSTMARK_API_KEY", ""),
    ];
    for extra in [
        none,
        &[("BRIDGE_RELAY_CHAIN", "brevo,typo")],
        &[("BRIDGE_MS_ROUTING_RELAY", "typo")],
        &[("BRIDGE_ALLOWED_CLIENTS", "nonsense")],
        &[("BRIDGE_PORT", "")],
    ] {
        for which in implementations() {
            let mut program =
                Program::start(which, "outbound", &environment(&providers, port(), extra));
            assert_eq!(
                program.wait(Duration::from_secs(20)),
                Some(1),
                "{which:?} {extra:?}"
            );
        }
    }
}

/// Without the certificate authorities no provider can be asked: the start says so, not every mail.
#[test]
fn without_certificate_authorities_it_does_not_start() {
    let providers = Providers::start();
    // A place beside the test's own certificate where there is nothing.
    let gone = providers.ca_file.with_extension("gone");
    let gone = gone.to_str().expect("path");
    let extra = [("SSL_CERT_FILE", gone), ("SSL_CERT_DIR", gone)];
    let env = environment(&providers, port(), &extra);
    let mut program = Program::start(Which::Rust, "outbound", &env);
    assert_eq!(program.wait(Duration::from_secs(20)), Some(1));
    let text = program.text();
    assert!(text.contains("certificate authorities"), "{text}");
    assert!(!text.contains("listening"), "{text}");
}

/// Python's socket for `::` takes IPv6 only; ours takes IPv4 too, and must judge it by its IPv4 address.
#[test]
fn an_ipv4_client_of_a_listener_on_all_addresses() {
    let providers = Providers::start();
    for (allowed, reply) in [("", "250"), ("192.0.2.0/24", "550 5.7.1")] {
        let extra = [("BRIDGE_HOST", "::"), ("BRIDGE_ALLOWED_CLIENTS", allowed)];
        let mut bridge = start(Which::Rust, &providers, &extra);
        let mut client = Client::connect(bridge.port);
        client.command("EHLO mx.example.org");
        let answer = client.command("MAIL FROM:<a@example.org>");
        assert!(answer.starts_with(reply), "{allowed:?}: {answer}");
        assert_eq!(bridge.program.stop(), 0);
    }
}

/// Starts a transaction whose first provider does not answer, and waits until it has the request.
fn while_calling(which: Which, providers: &Providers) -> (Bridge, Client) {
    providers.reset();
    providers.script("resend", &[Act::Silent]);
    let bridge = start(which, providers, &[("BRIDGE_HTTP_TIMEOUT", "3")]);
    let mut client = Client::connect(bridge.port);
    client.command("EHLO mx.example.org");
    client.command("MAIL FROM:<a@example.org>");
    client.command("RCPT TO:<b@example.net>");
    client.command("DATA");
    client.send(MESSAGE);
    client.send(b".\r\n");
    wait_for("the request", || providers.received().len() == 1);
    (bridge, client)
}

#[test]
fn o24_the_mail_server_hangs_up_during_the_call() {
    let providers = Providers::start();
    for which in implementations() {
        let (mut bridge, client) = while_calling(which, &providers);
        drop(client);
        // Well past the timeout of the first call, also on a loaded machine: no second provider may follow.
        std::thread::sleep(Duration::from_millis(9000));
        assert_eq!(
            providers.received().len(),
            1,
            "{which:?}: {}",
            bridge.program.text()
        );
        assert_eq!(bridge.program.stop(), 0);
    }
}

#[test]
#[ignore = "takes five minutes; run with --ignored"]
fn o25_the_session_ends_five_minutes_after_the_last_command() {
    let providers = Providers::start();
    let results: Vec<_> = implementations()
        .into_iter()
        .map(|which| {
            let mut bridge = start(which, &providers, &[]);
            std::thread::spawn(move || {
                let mut client = Client::connect(bridge.port);
                client
                    .stream
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(320)))
                    .expect("timeout");
                client.command("EHLO mx.example.org");
                let since = Instant::now();
                assert_eq!(client.reply(), "", "{which:?}: closed without a reply");
                let after = since.elapsed().as_secs();
                assert!((299..=302).contains(&after), "{which:?}: after {after} s");
                assert_eq!(bridge.program.stop(), 0);
            })
        })
        .collect();
    for one in results {
        one.join().expect("session");
    }
}

/// Runs `message` through the Rust bridge and returns the replies and what the providers were asked.
fn alone(
    extra: &[(&str, &str)],
    script: &[(&str, &[Act])],
    to: &[&str],
    message: &[u8],
) -> (Vec<String>, Vec<Received>) {
    let providers = Providers::start();
    for (relay, acts) in script {
        providers.script(relay, acts);
    }
    let mut bridge = start(Which::Rust, &providers, extra);
    let replies = Client::connect(bridge.port).transaction("a@example.org", to, message);
    assert_eq!(bridge.program.stop(), 0);
    (replies, providers.received())
}

/// Only CR LF "." CR LF ends a message: with a bare LF it is part of the text, and what follows is no command.
#[test]
fn a_bare_line_feed_does_not_end_the_message() {
    let message =
        b"From: a@example.org\r\n\r\none\n.\r\nMAIL FROM:<x@example.org>\r\ntwo\n.\nthree\r\n";
    let providers = Providers::start();
    let mut bridge = start(Which::Rust, &providers, &[]);
    let mut client = Client::connect(bridge.port);
    let replies = client.transaction("a@example.org", &["b@example.net"], message);
    assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
    // The next reply is to this, so nothing inside the message was answered.
    assert_eq!(client.command("NOOP"), "250 OK");
    assert_eq!(client.command("QUIT"), "221 Bye");
    let requests = providers.received();
    assert_eq!(requests.len(), 1);
    let text = requests[0].body["text"].as_str().unwrap_or_default();
    assert!(text.contains("MAIL FROM:<x@example.org>"), "{text:?}");
    assert!(text.ends_with("three\r\n"), "{text:?}");
    assert_eq!(bridge.program.stop(), 0);
}

/// The limit counts the message as sent, its last CR LF included.
#[test]
fn the_size_limit_to_the_byte() {
    let head = "From: a@example.org\r\n\r\n";
    let limit = [("BRIDGE_MAX_MESSAGE_SIZE", "100")];
    for (size, reply) in [(100, "250"), (101, "552")] {
        let message = format!("{head}{}\r\n", "x".repeat(size - head.len() - 2));
        assert_eq!(message.len(), size);
        let (replies, asked) = alone(&limit, &[], &["b@example.net"], message.as_bytes());
        assert!(
            replies.last().unwrap().starts_with(reply),
            "{size}: {replies:?}"
        );
        assert_eq!(asked.len(), usize::from(size == 100), "{size}");
    }
}

/// Every visible recipient, the invitation with its method, and an inline picture under its Content-ID.
#[test]
fn recipients_calendar_and_inline_parts_all_go_along() {
    let message = b"From: a@example.org\r\nTo: <b@example.net>, <c@example.net>\r\n\
Content-Type: multipart/related; boundary=r\r\n\r\n\
--r\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\nContent-Type: text/html\r\n\r\n<img src=cid:pic@x>\r\n\
--a\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--a--\r\n\
--r\r\nContent-Type: image/png; name=p.png\r\nContent-ID: <pic@x>\r\n\r\npng\r\n--r--\r\n";
    let to = ["b@example.net", "c@example.net"];
    let ask = |relay: &str| {
        let chain = [("BRIDGE_RELAY_CHAIN", relay)];
        let (replies, asked) = alone(&chain, &[], &to, message);
        assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
        asked[0].body.clone()
    };
    let resend = ask("resend");
    assert_eq!(resend["to"], serde_json::json!(to));
    let calendar = &resend["attachments"][0];
    assert!(
        calendar["content_type"]
            .as_str()
            .is_some_and(|t| t.contains("method=REQUEST")),
        "{resend}"
    );
    assert_eq!(resend["attachments"][1]["content_id"], "pic@x");
    // SMTP2GO refers to an inline part by its file name.
    let smtp2go = ask("smtp2go");
    assert_eq!(smtp2go["inlines"][0]["filename"], "pic@x", "{smtp2go}");
}

/// MailerSend says 200 or 202; nothing else counts.
#[test]
fn a_201_from_mailersend_is_not_accepted() {
    let chain = [("BRIDGE_RELAY_CHAIN", "mailersend,brevo")];
    let (replies, asked) = alone(
        &chain,
        &[("mailersend", &[Act::Answer(201, "{}")])],
        &["b@example.net"],
        MESSAGE,
    );
    assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
    let asked: Vec<_> = asked.iter().map(|r| r.relay.as_str()).collect();
    assert_eq!(asked, ["mailersend", "brevo"]);
}

/// A message the reader gives up on goes along as it came: better than Python, which cannot deliver it ever.
#[test]
fn a_message_that_cannot_be_read_goes_along_whole() {
    let mut message = b"From: a@example.org\r\n".to_vec();
    message.extend("Content-Type: message/rfc822\r\n\r\n".repeat(200).bytes());
    let (replies, asked) = alone(&[], &[], &["b@example.net"], &message);
    assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
    let attached = &asked[0].body["attachments"][0];
    assert_eq!(attached["filename"], "original-message.eml");
}

/// Each part and each header line costs many times what it takes in the message: up to the limit it is taken apart,
/// beyond it goes along whole, and quickly, before the memory is taken.
#[test]
fn very_many_parts_and_header_lines() {
    let head = "From: ada@example.org\r\nSubject: many\r\nMIME-Version: 1.0\r\n";
    let parts = |n: usize| {
        format!(
            "{head}Content-Type: multipart/mixed; boundary=b\r\n\r\n{}--b--\r\n",
            "--b\r\n\r\nx\r\n".repeat(n)
        )
    };
    let headers = |n: usize| format!("{head}{}\r\nhi\r\n", "A: b\r\n".repeat(n));
    for (row, message, whole) in [
        ("9,000 parts", parts(9_000), false),
        ("10,000 parts", parts(10_000), true),
        ("25 MB of parts", parts(2_500_000), true),
        ("90,000 header lines", headers(90_000), false),
        ("25 MB of header lines", headers(4_000_000), true),
    ] {
        let begun = Instant::now();
        let (replies, asked) = alone(&[], &[], &["b@example.net"], message.as_bytes());
        let reply = replies.last().unwrap();
        assert!(reply.starts_with("250"), "{row}: {reply}");
        assert_eq!(asked.len(), 1, "{row}");
        let first = &asked[0].body["attachments"][0]["filename"];
        assert_eq!(first == "original-message.eml", whole, "{row}: {first}");
        assert!(begun.elapsed() < Duration::from_secs(20), "{row}");
    }
}
