//! Who gets a message, by what answer of a provider, and what the outbound bridge refuses to take.

mod common;

use std::process::Stdio;
use std::time::{Duration, Instant};

use common::outbound::{Bridge, environment, rust};
use common::provider::{Act, Providers, Received};
use common::smtp::Client;
use common::{Program, Which, port};

const PLAIN: &[u8] = b"From: a@example.org\r\nTo: b@example.net\r\nSubject: s\r\n\r\ntext\r\n";

/// Every address of a field of one request, whatever the provider calls it.
fn field(request: &Received, names: &[&str]) -> Vec<String> {
    fn addresses(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.extend(s.split(',').map(String::from)),
            serde_json::Value::Array(list) => list.iter().for_each(|v| addresses(v, out)),
            serde_json::Value::Object(object) => {
                object
                    .get("email")
                    .into_iter()
                    .for_each(|v| addresses(v, out));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for name in names {
        addresses(&request.body[*name], &mut out);
    }
    out
}

fn to(request: &Received) -> Vec<String> {
    field(request, &["to", "To"])
}

/// One message to a bridge with this chain and these answers; the reply to DATA and what the providers got.
fn once(
    chain: &str,
    script: &[(&str, &[Act])],
    rcpts: &[&str],
    message: &[u8],
) -> (String, Vec<Received>) {
    let providers = Providers::start();
    for (relay, acts) in script {
        providers.script(relay, acts);
    }
    let mut bridge = rust(&providers, &[("BRIDGE_RELAY_CHAIN", chain)]);
    let replies = Client::connect(bridge.port).transaction("a@example.org", rcpts, message);
    assert_eq!(bridge.program.stop(), 0);
    let output = bridge.program.text();
    assert!(!output.contains("secret"), "a name in the log:\n{output}");
    (
        replies.last().cloned().unwrap_or_default(),
        providers.received(),
    )
}

fn asked(requests: &[Received]) -> Vec<(String, Vec<String>)> {
    requests.iter().map(|r| (r.relay.clone(), to(r))).collect()
}

fn call(relay: &str, to: &[&str]) -> (String, Vec<String>) {
    (relay.into(), to.iter().map(|s| s.to_string()).collect())
}

/// 1: a warning that names a recipient sends that one alone to the next provider.
#[test]
fn a_suppressed_recipient_alone_goes_to_the_next_provider() {
    const SOME: &str = r#"{"warnings": [{"type": "SOME_SUPPRESSED", "recipients": [{"email": "c@example.net"}]}]}"#;
    let message = b"From: a@example.org\r\nTo: b@example.net, c@example.net\r\n\r\ntext\r\n";
    let (reply, requests) = once(
        "mailersend,resend",
        &[("mailersend", &[Act::With(202, SOME, "x-message-id: 1\r\n")])],
        &["b@example.net", "c@example.net"],
        message,
    );
    assert!(reply.starts_with("250"), "{reply}");
    assert_eq!(
        asked(&requests),
        [
            call("mailersend", &["b@example.net", "c@example.net"]),
            call("resend", &["c@example.net"])
        ]
    );
}

/// 1: Postmark names who it will not deliver to in its message.
#[test]
fn a_recipient_postmark_will_not_deliver_to_goes_on() {
    const SOME: &str = r#"{"ErrorCode": 0, "MessageID": "1", "Message": "Message OK, but will not deliver to these inactive addresses: c@example.net."}"#;
    let message = b"From: a@example.org\r\nTo: b@example.net, c@example.net\r\n\r\ntext\r\n";
    let (reply, requests) = once(
        "postmark,resend",
        &[("postmark", &[Act::Answer(200, SOME)])],
        &["b@example.net", "c@example.net"],
        message,
    );
    assert!(reply.starts_with("250"), "{reply}");
    assert_eq!(asked(&requests)[1..], [call("resend", &["c@example.net"])]);
}

/// 1: this answer has no ErrorCode and means the message is taken: nobody else is asked for it.
#[test]
fn a_message_postmark_will_deliver_late_is_accepted() {
    const LATE: &str =
        r#"{"MessageID": "1", "Message": "Message accepted, but delivery may be delayed."}"#;
    let message = b"From: a@example.org\r\nTo: b@example.net\r\n\r\ntext\r\n";
    let (reply, requests) = once(
        "postmark,resend",
        &[("postmark", &[Act::Answer(200, LATE)])],
        &["b@example.net"],
        message,
    );
    assert!(reply.starts_with("250"), "{reply}");
    assert_eq!(asked(&requests), [call("postmark", &["b@example.net"])]);
}

/// 1: a failure that does not say who failed means nobody counts: the visible ones stay together.
#[test]
fn a_failure_that_names_nobody_counts_for_nobody() {
    const ONE: &str =
        r#"{"data": {"succeeded": 1, "failed": 1, "failures": ["x"], "email_id": "1"}}"#;
    let message = b"From: a@example.org\r\nTo: b@example.net\r\nCc: c@example.net\r\n\r\ntext\r\n";
    let (reply, requests) = once(
        "smtp2go,resend",
        &[("smtp2go", &[Act::Answer(200, ONE)])],
        &["b@example.net", "c@example.net"],
        message,
    );
    assert!(reply.starts_with("250"), "{reply}");
    assert_eq!(requests.len(), 2);
    assert_eq!(to(&requests[1]), ["b@example.net"]);
    assert_eq!(field(&requests[1], &["cc"]), ["c@example.net"]);
}

/// 1: a retry of the mail server asks only for those not yet accepted; once answered 250 nothing is remembered.
#[test]
fn a_retry_asks_only_for_the_rest() {
    let providers = Providers::start();
    providers.script("resend", &[Act::Accept, Act::Answer(422, "{}")]);
    let mut bridge = rust(&providers, &[("BRIDGE_RELAY_CHAIN", "resend")]);
    let rcpts = ["b@example.net", "c@example.net"];
    let message = b"From: a@example.org\r\n\r\ntext\r\n";
    let send = || {
        let replies = Client::connect(bridge.port).transaction("a@example.org", &rcpts, message);
        replies.last().cloned().unwrap_or_default()
    };
    assert!(send().starts_with("451"));
    assert!(send().starts_with("250"));
    assert!(send().starts_with("250"));
    assert_eq!(bridge.program.stop(), 0);
    let (b, c) = (call("resend", &rcpts[..1]), call("resend", &rcpts[1..]));
    assert_eq!(
        asked(&providers.received()),
        [b.clone(), c.clone(), c.clone(), b, c]
    );
}

/// 2: only the answer a provider documents for success counts; anything else goes to the next one.
#[test]
fn only_a_documented_success_counts() {
    let id = "x-message-id: 1\r\n";
    let paused = "x-message-id: 1\r\nx-send-paused: true\r\n";
    let rows: &[(&str, u16, &str, &str)] = &[
        ("brevo", 200, "", ""),
        ("brevo", 201, r#"{"code": "unauthorized"}"#, ""),
        ("brevo", 200, "<html>sign in</html>", ""),
        ("brevo", 201, r#"{"messageId": 7}"#, ""),
        ("resend", 200, "{}", ""),
        ("resend", 200, r#"{"id": ""}"#, ""),
        ("mailersend", 202, "", ""),
        ("mailersend", 200, "", id),
        ("mailersend", 202, "", paused),
        ("mailersend", 202, "<html></html>", id),
        (
            "mailersend",
            202,
            r#"{"warnings": [{"type": "OTHER"}]}"#,
            id,
        ),
        (
            "mailersend",
            202,
            r#"{"warnings": [{"type": "SOME_SUPPRESSED", "recipients": []}]}"#,
            id,
        ),
        (
            "mailersend",
            202,
            r#"{"warnings": [{"type": "ALL_SUPPRESSED"}]}"#,
            "",
        ),
        (
            "smtp2go",
            200,
            r#"{"data": {"succeeded": true, "failed": 0, "email_id": "1"}}"#,
            "",
        ),
        (
            "smtp2go",
            200,
            r#"{"data": {"succeeded": 1, "failed": 0}}"#,
            "",
        ),
        (
            "postmark",
            200,
            r#"{"ErrorCode": false, "Message": "OK", "MessageID": "1"}"#,
            "",
        ),
        ("postmark", 200, r#"{"ErrorCode": 0, "Message": "OK"}"#, ""),
        (
            "postmark",
            200,
            r#"{"Message": "Message accepted, but delivery may be delayed."}"#,
            "",
        ),
        (
            "postmark",
            200,
            r#"{"ErrorCode": 406, "Message": "Message accepted, but delivery may be delayed.", "MessageID": "1"}"#,
            "",
        ),
        (
            "postmark",
            200,
            r#"{"Message": "OK", "MessageID": "1"}"#,
            "",
        ),
        (
            "postmark",
            200,
            r#"{"ErrorCode": 0, "Message": "held back", "MessageID": "1"}"#,
            "",
        ),
    ];
    for &(relay, status, body, extra) in rows {
        let (body, extra): (&'static str, &'static str) =
            (String::from(body).leak(), String::from(extra).leak());
        let second = if relay == "resend" { "brevo" } else { "resend" };
        let (reply, requests) = once(
            &format!("{relay},{second}"),
            &[(relay, &[Act::With(status, body, extra)])],
            &["b@example.net"],
            PLAIN,
        );
        assert_eq!(
            reply,
            format!("250 2.0.0 accepted via {second}"),
            "{relay} {status} {body} {extra}"
        );
        assert_eq!(requests.len(), 2);
    }
}

/// 4: a hidden recipient has a request of their own, with no other address in it, and none is made up.
#[test]
fn a_hidden_recipient_is_alone_in_their_request() {
    let message = b"From: a@example.org\r\nTo: b@example.net\r\n\r\ntext\r\n";
    let rcpts = ["b@example.net", "c@example.net", "d@example.net"];
    let (reply, requests) = once("resend", &[], &rcpts, message);
    assert!(reply.starts_with("250"), "{reply}");
    assert_eq!(
        asked(&requests),
        rcpts.map(|r| call("resend", &[r])).to_vec()
    );
    for request in &requests {
        assert!(field(request, &["cc", "bcc"]).is_empty());
        let body = request.body.to_string();
        let others = rcpts.iter().filter(|r| body.contains(**r)).count();
        assert_eq!(others, 1, "{body}");
    }
    let (_, requests) = once("resend", &[], &["c@example.net"], message);
    assert_eq!(asked(&requests), [call("resend", &["c@example.net"])]);
}

/// 6: a display name cannot become an address of its own.
#[test]
fn a_display_name_is_quoted() {
    let message = b"From: \"x@example.net, Doe\" <a@example.org>\r\n\r\ntext\r\n";
    let (_, requests) = once("resend", &[], &["b@example.net"], message);
    assert_eq!(
        requests[0].body["from"],
        "\"x@example.net, Doe\" <a@example.org>"
    );
}

/// 7: what is not one mailbox is refused at RCPT.
#[test]
fn rcpt_takes_one_mailbox_only() {
    let providers = Providers::start();
    let mut bridge = rust(&providers, &[]);
    let mut client = Client::connect(bridge.port);
    client.command("EHLO mx.example.org");
    client.command("MAIL FROM:<a@example.org>");
    for bad in [
        "<b@\"example.net,evil\">",
        "<b@\"example.net\">",
        "<b@example..net>",
        "<b@.example.net>",
        "<b>",
        "<b@example.net",
        "<\"b,c\"@example.net>",
        "<b@[192.0.2.1]>",
    ] {
        let reply = client.command(&format!("RCPT TO:{bad}"));
        assert!(reply.starts_with("553"), "{bad}: {reply}");
    }
    assert_eq!(client.command("RCPT TO:<\"b c\"@example.net>"), "250 OK");
    assert_eq!(bridge.program.stop(), 0);
}

/// 12: a provider named twice is asked once; the key of a request is the same when it is the same request.
#[test]
fn each_provider_once_and_one_key_per_request() {
    let providers = Providers::start();
    providers.script("resend", &[Act::Answer(422, "{}"), Act::Answer(422, "{}")]);
    let mut bridge = rust(&providers, &[("BRIDGE_RELAY_CHAIN", "resend,Resend")]);
    let message = b"From: a@example.org\r\nMessage-ID: <1@example.org>\r\n\r\ntext\r\n";
    for _ in 0..3 {
        Client::connect(bridge.port).transaction("a@example.org", &["b@example.net"], message);
    }
    Client::connect(bridge.port).transaction("a@example.org", &["c@example.net"], message);
    Client::connect(bridge.port).transaction("a@example.org", &["b@example.net"], PLAIN);
    assert_eq!(bridge.program.stop(), 0);
    let keys = providers.keys();
    assert_eq!(keys.len(), 5, "{keys:?}");
    assert!(keys[0].is_some());
    assert_eq!([&keys[1], &keys[2]], [&keys[0], &keys[0]]);
    assert_ne!(keys[3], keys[0]);
    // Without a Message-ID the same bytes may be meant a second time.
    assert_eq!(keys[4], None);
}

const CALENDAR: &[u8] = b"From: a@example.org\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\n\
--z\r\nContent-Type: text/plain\r\n\r\ntext\r\n\
--z\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--z--\r\n";

/// 16: a provider that cannot carry an invitation is passed over; when none of the chain can, it goes as a file.
#[test]
fn an_invitation_goes_where_it_is_carried() {
    let (reply, requests) = once("brevo,mailersend,resend", &[], &["b@example.net"], CALENDAR);
    assert_eq!(reply, "250 2.0.0 accepted via resend");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["attachments"][0]["filename"], "invite.ics");
    let (reply, requests) = once("brevo", &[], &["b@example.net"], CALENDAR);
    assert_eq!(reply, "250 2.0.0 accepted via brevo");
    assert_eq!(requests[0].body["attachment"][0]["name"], "invite.ics");
}

/// 19: the dot added in transit does not count against the size limit.
#[test]
fn the_size_limit_counts_the_message() {
    let mut message = b"From: a@example.org\r\n\r\n".to_vec();
    for _ in 0..100 {
        message.extend_from_slice(b"..\r\n");
    }
    let size = message.len() - 100;
    let providers = Providers::start();
    let limit = size.to_string();
    let mut bridge = rust(&providers, &[("BRIDGE_MAX_MESSAGE_SIZE", &limit)]);
    let mut client = Client::connect(bridge.port);
    let replies = client.transaction("a@example.org", &["b@example.net"], &message);
    assert!(replies.last().unwrap().starts_with("250"), "{replies:?}");
    assert_eq!(bridge.program.stop(), 0);
}

/// 20: an announced size is not set aside before the message is there, whatever it says.
#[test]
fn an_absurd_announced_size_costs_nothing() {
    let providers = Providers::start();
    let mut bridge = rust(&providers, &[("BRIDGE_MAX_MESSAGE_SIZE", "0")]);
    let mut client = Client::connect(bridge.port);
    client.command("EHLO mx.example.org");
    client.command("MAIL FROM:<a@example.org> SIZE=1000000000000000");
    client.command("RCPT TO:<b@example.net>");
    assert!(client.command("DATA").starts_with("354"));
    client.send(PLAIN);
    client.send(b".\r\n");
    assert!(client.reply().starts_with("250"));
    assert_eq!(bridge.program.stop(), 0);
}

/// 20: connections are counted, and one too many is told to come back.
#[test]
fn there_is_a_most_of_connections() {
    let providers = Providers::start();
    let mut bridge = rust(&providers, &[]);
    let held: Vec<Client> = (0..64).map(|_| Client::connect(bridge.port)).collect();
    assert!(Client::try_connect(bridge.port).is_none());
    drop(held);
    common::wait_for("a place to come free", || {
        Client::try_connect(bridge.port).is_some()
    });
    assert_eq!(bridge.program.stop(), 0);
}

/// 21: an answer has a size and a time, however it comes in.
#[test]
fn an_answer_is_bounded_in_size_and_time() {
    let long: &'static str = format!(r#"{{"id": "1", "x": "{}"}}"#, "x".repeat(300_000)).leak();
    let (reply, _) = once(
        "resend,brevo",
        &[("resend", &[Act::Answer(200, long)])],
        &["b@example.net"],
        PLAIN,
    );
    assert_eq!(reply, "250 2.0.0 accepted via brevo");

    // Each piece within the timeout of one second, all of them beyond three.
    let providers = Providers::start();
    providers.script("resend", &[Act::Trickle(Duration::from_millis(600))]);
    let env = [
        ("BRIDGE_RELAY_CHAIN", "resend,brevo"),
        ("BRIDGE_HTTP_TIMEOUT", "1"),
    ];
    let mut bridge = rust(&providers, &env);
    let replies =
        Client::connect(bridge.port).transaction("a@example.org", &["b@example.net"], PLAIN);
    assert_eq!(replies.last().unwrap(), "250 2.0.0 accepted via brevo");
    assert_eq!(bridge.program.stop(), 0);
}

/// 24: a log that nobody reads holds up neither the answers nor the stop.
#[test]
fn a_full_log_is_not_waited_for() {
    let providers = Providers::start();
    let port = port();
    // Every MAIL from here is refused with a line in the log.
    let env = environment(
        &providers,
        port,
        &[("BRIDGE_ALLOWED_CLIENTS", "192.0.2.0/24")],
    );
    let mut command = Program::command(Which::Rust, "outbound");
    command.env_clear().envs(env).stdout(Stdio::piped());
    let mut child = command.spawn().expect("the bridge");
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "never listened");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut client = Client::connect(port);
    client.command("EHLO mx.example.org");
    for _ in 0..3000 {
        assert!(
            client
                .command("MAIL FROM:<a@example.org>")
                .starts_with("550")
        );
    }
    common::stop_unread(&mut child);
}

/// 25: what a provider says is not logged.
#[test]
fn the_words_of_a_provider_stay_out_of_the_log() {
    const ECHO: &str =
        r#"{"message": "\"john secret\"@[192.0.2.1] and secret@xn--fiqs8s refused"}"#;
    let (reply, _) = once(
        "resend",
        &[("resend", &[Act::Answer(422, ECHO)])],
        &["b@example.net"],
        PLAIN,
    );
    assert!(reply.starts_with("451"), "{reply}");
}

/// 26: a setting that is not what it says stops the start.
#[test]
fn odd_settings_are_refused_at_the_start() {
    let providers = Providers::start();
    let rows: &[(&str, &str)] = &[
        ("BRIDGE_PORT", "0"),
        ("BRIDGE_PORT", "2_525"),
        ("BRIDGE_PORT", "70000"),
        ("BRIDGE_HTTP_TIMEOUT", "0"),
        ("BRIDGE_HTTP_TIMEOUT", "-1"),
        ("BRIDGE_HTTP_TIMEOUT", "1e9"),
        ("BRIDGE_SHUTDOWN_TIMEOUT", "0"),
        ("BRIDGE_MAX_MESSAGE_SIZE", "-1"),
        ("BRIDGE_MAX_MESSAGE_SIZE", "+5"),
        ("BRIDGE_MS_ROUTING_ENABLE", "nein"),
        ("BRIDGE_NAT64_RESOLVERS", "garbage"),
    ];
    for &(name, value) in rows {
        let env = environment(&providers, port(), &[(name, value)]);
        let mut bridge = Program::start(Which::Rust, "outbound", &env);
        let code = bridge.wait(Duration::from_secs(10));
        assert_eq!(code, Some(1), "{name}={value}");
    }
    // Resolvers nobody would ask are not read.
    let env = [
        ("BRIDGE_NAT64_RESOLVERS", "garbage"),
        ("BRIDGE_RELAY_CHAIN", "resend"),
        ("POSTMARK_API_KEY", ""),
    ];
    let mut bridge: Bridge = rust(&providers, &env);
    assert_eq!(bridge.program.stop(), 0);
}

/// 26: a stop during the last provider's failing call is answered as a stop.
#[test]
fn a_stop_during_the_last_call_is_said_to_be_one() {
    let providers = Providers::start();
    providers.script("resend", &[Act::LateAnswer(Duration::from_secs(1), 500)]);
    let bridge = rust(&providers, &[("BRIDGE_RELAY_CHAIN", "resend")]);
    let mut client = Client::connect(bridge.port);
    let reply = std::thread::scope(|scope| {
        let sending =
            scope.spawn(move || client.transaction("a@example.org", &["b@example.net"], PLAIN));
        common::wait_for("the request", || !providers.received().is_empty());
        bridge.program.signal(nix::sys::signal::Signal::SIGTERM);
        sending.join().expect("sent")
    });
    assert_eq!(
        reply.last().unwrap(),
        "421 4.3.2 shutting down, try again later"
    );
}

/// 26: HELP says the syntax of MAIL and RCPT.
#[test]
fn help_knows_the_commands() {
    let providers = Providers::start();
    let mut bridge = rust(&providers, &[]);
    let mut client = Client::connect(bridge.port);
    client.command("EHLO mx.example.org");
    assert_eq!(
        client.command("HELP MAIL"),
        "250 Syntax: MAIL FROM: <address> [SP <mail-parameters>]"
    );
    assert_eq!(
        client.command("HELP RCPT"),
        "250 Syntax: RCPT TO: <address> [SP <mail-parameters>]"
    );
    assert_eq!(bridge.program.stop(), 0);
}

/// 26: the certificates of `SSL_CERT_FILE` and of `SSL_CERT_DIR` are read together: either one may hold the authority.
#[test]
fn both_places_for_certificates_are_read() {
    let own = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("cmlr-certs-{}", std::process::id()));
    let (empty, holds) = (own.join("empty"), own.join("holds"));
    for directory in [&empty, &holds] {
        std::fs::create_dir_all(directory).expect("directory");
    }
    let providers = Providers::start();
    std::fs::copy(&providers.ca_file, holds.join("authority.pem")).expect("copy");
    let ca = providers.ca_file.display().to_string();
    let gone = own.join("gone").display().to_string();
    for (file, directory) in [(&ca, &empty), (&gone, &holds)] {
        providers.reset();
        let directory = directory.display().to_string();
        let mut bridge = rust(
            &providers,
            &[("SSL_CERT_FILE", file), ("SSL_CERT_DIR", &directory)],
        );
        let reply =
            Client::connect(bridge.port).transaction("a@example.org", &["b@example.net"], PLAIN);
        assert!(
            reply.last().unwrap().starts_with("250"),
            "{file}: {reply:?}"
        );
        assert_eq!(providers.received().len(), 1, "{file}");
        assert_eq!(bridge.program.stop(), 0);
    }
    std::fs::remove_dir_all(&own).expect("clean up");
}
