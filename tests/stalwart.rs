//! Both bridges against a real, throwaway Stalwart (see `common/stalwart.rs`). The inbound bridge delivers into it
//! by LMTP; it relays to the outbound bridge by SMTP.

mod common;

use std::net::TcpStream;
use std::time::Duration;

use common::provider::{Act, Providers};
use common::smtp::Client;
use common::stalwart::Stalwart;
use common::{Program, Which, implementations, port, wait_for};

#[test]
fn the_inbound_bridge_delivers_into_stalwart() {
    let Some(stalwart) = Stalwart::start("inbound", port()) else {
        return;
    };
    let lmtp = stalwart.lmtp.to_string();
    let mut outcomes = Vec::new();
    for which in implementations() {
        let listen = port();
        let env: Vec<(String, String)> = [
            ("INBOUND_BRIDGE_HOST", "127.0.0.1"),
            ("INBOUND_BRIDGE_PORT", &listen.to_string()),
            ("INBOUND_BRIDGE_SECRET", "test-secret"),
            ("LMTP_HOST", "127.0.0.1"),
            ("LMTP_PORT", &lmtp),
            ("LMTP_LHLO_NAME", "bridge.example.test"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        let mut bridge = Program::start(which, "inbound", &env);
        bridge.ready(listen, |_| true);
        let post = |to: &str, subject: &str| {
            let body = format!(
                "From: a@example.org\r\nTo: <{to}>\r\nSubject: {subject}\r\n\r\nline\r\n.dot\r\n..two\r\n"
            );
            let request = format!(
                "POST / HTTP/1.1\r\nHost: b\r\nAuthorization: Bearer test-secret\r\nX-Mail-From: a@example.org\r\n\
X-Rcpt-To: {to}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut stream = TcpStream::connect(("127.0.0.1", listen)).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(70)))
                .expect("timeout");
            common::write_all(&mut stream, request.as_bytes());
            let (first, _, body) = common::read_http(&mut stream).expect("answer");
            (first, String::from_utf8_lossy(&body).into_owned())
        };
        let subject = format!("stored-by-{which:?}");
        let answers = [
            post("new@example.test", &subject),
            post("ghost@example.test", "nobody"),
            post(
                "new@example.test,ghost@example.test",
                &format!("shared-by-{which:?}"),
            ),
        ];
        assert!(answers[0].0.contains(" 200 "), "{which:?}: {answers:?}");
        assert!(answers[1].0.contains(" 550"), "{which:?}: {answers:?}");
        // Named difference: the Rust program takes one recipient for each request, and delivers none of several.
        let last = if which == Which::Rust {
            assert!(answers[2].0.contains(" 400 "), "{which:?}: {answers:?}");
            subject.clone()
        } else {
            assert!(answers[2].0.contains(" 200 "), "{which:?}: {answers:?}");
            format!("shared-by-{which:?}")
        };
        wait_for("the message in the mailbox", || {
            stalwart.mail().contains(&last)
        });
        let mail = stalwart.mail();
        assert_eq!(mail.matches(&subject).count(), 1, "{which:?}");
        assert!(
            mail.contains("\r\nline\r\n.dot\r\n..two\r\n"),
            "{which:?}: {mail}"
        );
        assert_eq!(bridge.stop(), 0);
        // Named difference: Python repeats the server's words, the Rust program names the step and the code.
        let [(_, stored), (_, refused), _] = &answers;
        if which == Which::Rust {
            assert_eq!(stored, "delivered: DATA 250 2.0.0\n");
            assert_eq!(refused, "refused: RCPT 550 5.1.1\n");
        } else {
            assert!(stored.contains("DATA 250"), "{stored}");
            assert!(refused.contains("RCPT 550"), "{refused}");
        }
        outcomes.push(answers.map(|(status, _)| status));
    }
    if outcomes.len() == 2 {
        assert_eq!(outcomes[0][..2], outcomes[1][..2], "Python and Rust differ");
    }
}

#[test]
fn stalwart_relays_to_the_outbound_bridge() {
    let listen = port();
    let Some(stalwart) = Stalwart::start("outbound", listen) else {
        return;
    };
    let providers = Providers::start();
    let mut outcomes = Vec::new();
    for which in implementations() {
        providers.reset();
        let env: Vec<(String, String)> = [
            ("BRIDGE_HOST", "127.0.0.1"),
            ("BRIDGE_PORT", &listen.to_string()),
            ("BRIDGE_RELAY_CHAIN", "brevo"),
            ("BREVO_API_KEY", "key"),
            ("HTTPS_PROXY", &providers.proxy),
            ("SSL_CERT_FILE", &providers.ca_file.display().to_string()),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        let mut bridge = Program::start(which, "outbound", &env);
        bridge.ready(listen, |_| true);
        let submit = |subject: &str| {
            let mut client = Client::connect(stalwart.smtp);
            let message = format!(
                "From: a@example.test\r\nTo: <b@example.org>\r\nSubject: {subject}\r\n\
Message-ID: <{subject}@example.test>\r\n\r\nline\r\n..dot\r\n"
            );
            let replies =
                client.transaction("a@example.test", &["b@example.org"], message.as_bytes());
            assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
        };
        submit("relayed");
        wait_for("the provider's request", || {
            !providers.received().is_empty()
        });
        let body = providers.received()[0].body.clone();
        assert_eq!(body["subject"], "relayed", "{which:?}: {body}");
        let text = body["textContent"].as_str().unwrap_or_default();
        assert!(text.contains("line\r\n.dot\r\n"), "{which:?}: {text:?}");
        // Refused for now: the message stays in the mail server's queue.
        providers.script("brevo", &[Act::Answer(503, "down")]);
        let queued = || stalwart.cli(&["query", "QueuedMessage"]);
        submit(&format!("deferred-{which:?}"));
        wait_for("the second request", || providers.received().len() == 2);
        wait_for("the deferred message in the queue", || {
            queued().contains("b@example.org") || queued().contains("a@example.test")
        });
        assert_eq!(bridge.stop(), 0);
        outcomes.push((body["textContent"].clone(), body["sender"].clone()));
    }
    if outcomes.len() == 2 {
        assert_eq!(outcomes[0], outcomes[1], "Python and Rust differ");
    }
}

/// What the recipients of a request are shown: all of it but the hidden list.
fn shown(body: &serde_json::Value) -> String {
    let mut body = body.clone();
    let fields = body.as_object_mut().expect("body");
    fields.remove("bcc");
    fields.remove("Bcc");
    body.to_string()
}

/// The mail server hands over all recipients of one domain together, hidden ones among them. None is shown another.
#[test]
fn no_recipient_is_shown_a_hidden_one() {
    let listen = port();
    let Some(stalwart) = Stalwart::start("hidden", listen) else {
        return;
    };
    stalwart.unthrottle();
    let providers = Providers::start();
    let env: Vec<(String, String)> = [
        ("BRIDGE_HOST", "127.0.0.1"),
        ("BRIDGE_PORT", &listen.to_string()),
        ("BRIDGE_RELAY_CHAIN", "brevo"),
        ("BREVO_API_KEY", "key"),
        ("HTTPS_PROXY", &providers.proxy),
        ("SSL_CERT_FILE", &providers.ca_file.display().to_string()),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec();
    let mut bridge = Program::start(Which::Rust, "outbound", &env);
    bridge.ready(listen, |_| true);
    // Name, To, envelope, hidden.
    let cases: [(&str, &str, &[&str], &[&str]); 4] = [
        (
            "two-hidden",
            "v@example.net",
            &["v@example.net", "h1@example.org", "h2@example.org"],
            &["h1@", "h2@"],
        ),
        (
            "mixed",
            "v@example.org",
            &["v@example.org", "h1@example.org"],
            &["h1@"],
        ),
        (
            "only-hidden",
            "",
            &["h1@example.org", "h2@example.org"],
            &["h1@", "h2@"],
        ),
        // As a filter forwards: the recipient stands in no header.
        ("forward", "new@example.test", &["h1@example.org"], &[]),
    ];
    for (name, to, envelope, _) in cases {
        let mut client = Client::connect(stalwart.smtp);
        let to = if to.is_empty() {
            "undisclosed-recipients:;".into()
        } else {
            format!("<{to}>")
        };
        let message = format!(
            "From: a@example.test\r\nTo: {to}\r\nSubject: {name}\r\nMessage-ID: <{name}@example.test>\r\n\r\nx\r\n"
        );
        let replies = client.transaction("a@example.test", envelope, message.as_bytes());
        assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
    }
    // Stalwart makes one delivery for each domain, and each hidden recipient has a request of their own.
    wait_for("the providers' requests", || {
        let requests = providers.received();
        cases.iter().all(|(name, _, envelope, _)| {
            let all: String = requests
                .iter()
                .filter(|r| r.body["subject"] == *name)
                .map(|r| r.body.to_string())
                .collect();
            envelope.iter().all(|rcpt| all.contains(rcpt))
        })
    });
    let requests = providers.received();
    for (name, _, envelope, hidden) in cases {
        let ours: Vec<_> = requests
            .iter()
            .filter(|r| r.body["subject"] == name)
            .collect();
        assert!(!ours.is_empty(), "{name}: no request");
        let all: String = ours.iter().map(|r| r.body.to_string()).collect();
        for rcpt in envelope {
            assert!(all.contains(rcpt), "{name}: {rcpt} gets nothing: {all}");
        }
        for request in ours {
            let shown = shown(&request.body);
            for address in hidden {
                // Alone in its request a recipient is the `to`, and sees only itself.
                let alone = request.body["to"].as_array().map(Vec::len) == Some(1)
                    && request.body["to"][0]["email"]
                        .as_str()
                        .is_some_and(|to| to.starts_with(address))
                    && request.body["bcc"].is_null()
                    && request.body["cc"].is_null();
                assert!(
                    alone || !shown.contains(address),
                    "{name}: {address} in {shown}"
                );
            }
        }
    }
    assert_eq!(bridge.stop(), 0);
}

/// More recipients than a provider takes in one request: the bridge puts the rest off, and the mail server sends them
/// in another.
#[test]
fn many_recipients_are_split_and_none_is_lost() {
    let listen = port();
    let Some(stalwart) = Stalwart::start("split", listen) else {
        return;
    };
    stalwart.unthrottle();
    let providers = Providers::start();
    let env: Vec<(String, String)> = [
        ("BRIDGE_HOST", "127.0.0.1"),
        ("BRIDGE_PORT", &listen.to_string()),
        ("BRIDGE_RELAY_CHAIN", "brevo"),
        ("BREVO_API_KEY", "key"),
        ("HTTPS_PROXY", &providers.proxy),
        ("SSL_CERT_FILE", &providers.ca_file.display().to_string()),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec();
    let mut bridge = Program::start(Which::Rust, "outbound", &env);
    bridge.ready(listen, |_| true);
    let rcpts: Vec<String> = (0..80).map(|i| format!("r{i}@example.org")).collect();
    let envelope: Vec<&str> = rcpts.iter().map(String::as_str).collect();
    let mut client = Client::connect(stalwart.smtp);
    let replies = client.transaction(
        "a@example.test",
        &envelope,
        b"From: a@example.test\r\nSubject: many\r\n\r\nx\r\n",
    );
    assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
    let got = || -> Vec<String> {
        let mut got: Vec<String> = providers
            .received()
            .iter()
            // All hidden: each is the one `to` of a request.
            .flat_map(|r| {
                assert!(
                    r.body["cc"].is_null() && r.body["bcc"].is_null(),
                    "{}",
                    r.body
                );
                let to = r.body["to"].as_array().cloned().unwrap_or_default();
                assert_eq!(to.len(), 1, "{}", r.body);
                to
            })
            .map(|r| r["email"].as_str().unwrap_or_default().to_string())
            .collect();
        got.sort();
        got
    };
    // The rest comes after the mail server's retry interval.
    let deadline = std::time::Instant::now() + Duration::from_secs(400);
    while got().len() < rcpts.len() {
        assert!(std::time::Instant::now() < deadline, "only {:?}", got());
        std::thread::sleep(Duration::from_secs(1));
    }
    let mut expected = rcpts.clone();
    expected.sort();
    assert_eq!(got(), expected);
    assert!(providers.received().len() > 1);
    assert_eq!(bridge.stop(), 0);
}
