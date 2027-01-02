//! What the outbound bridge asks a provider, and what it logs: the cases of the former `ThreadingTest`,
//! `VisibilityTest`, `CalendarTest`, `ChainTest`, `DeliveryTest` and `LogRedactionTest` of the Python program that
//! need a running bridge. Each runs against the Rust program, and against the Python one when CMLR_PYTHON names one.

mod common;

use common::messages::{MESSAGE, REPLY, addressed, calendar_mail};
use common::outbound::{Bridge, start};
use common::provider::{Act, Providers};
use common::smtp::Client;
use common::{Which, implementations};
use serde_json::{Value, json};

const RELAYS: [&str; 5] = ["brevo", "resend", "mailersend", "smtp2go", "postmark"];
const REFS: &str = "<msg-0@example.net> <msg-1@example.net>";

/// A bridge whose chain is one provider.
struct One {
    which: Which,
    providers: Providers,
    bridge: Bridge,
}

impl One {
    fn new(which: Which, relay: &str) -> One {
        let providers = Providers::start();
        let bridge = start(which, &providers, &[("BRIDGE_RELAY_CHAIN", relay)]);
        One {
            which,
            providers,
            bridge,
        }
    }

    /// The reply to the message and what the provider was asked.
    fn send(&self, raw: &[u8], rcpts: &[&str]) -> (String, Value) {
        let before = self.providers.received().len();
        let reply = Client::connect(self.bridge.port)
            .transaction("alice@example.org", rcpts, raw)
            .pop()
            .expect("a reply");
        let received = self.providers.received();
        assert_eq!(received.len(), before + 1, "one request per message");
        (reply, received[before].body.clone())
    }

    fn body(&self, raw: &[u8]) -> Value {
        let (reply, body) = self.send(raw, &["bob@example.net"]);
        assert!(reply.starts_with("250 "), "{reply}");
        body
    }

    fn stop(mut self) {
        assert_eq!(
            self.bridge.program.stop(),
            0,
            "{}",
            self.bridge.program.text()
        );
    }
}

fn each(relay: &str, check: impl Fn(&One)) {
    for which in implementations() {
        let one = One::new(which, relay);
        check(&one);
        one.stop();
    }
}

#[test]
fn a_new_message_has_no_threading() {
    for relay in RELAYS {
        each(relay, |one| {
            let body = one.body(MESSAGE).to_string();
            for field in ["In-Reply-To", "in_reply_to", "References"] {
                assert!(!body.contains(field), "{relay}: {body}");
            }
        });
    }
}

#[test]
fn resend_passes_headers() {
    each("resend", |one| {
        assert_eq!(
            one.body(REPLY)["headers"],
            json!({"In-Reply-To": "<msg-1@example.net>", "References": REFS})
        );
    });
}

#[test]
fn mailersend_uses_its_dedicated_fields() {
    each("mailersend", |one| {
        let body = one.body(REPLY);
        assert_eq!(body["in_reply_to"], "<msg-1@example.net>");
        assert_eq!(
            body["references"],
            json!(["<msg-0@example.net>", "<msg-1@example.net>"])
        );
        // Custom headers are a paid feature there.
        assert_eq!(body.get("headers"), None);
    });
}

#[test]
fn mailersend_leaves_out_ids_outside_its_character_set() {
    let raw = String::from_utf8_lossy(REPLY).replace("<msg-0@example.net>", "<a/b@example.net>");
    each("mailersend", |one| {
        assert_eq!(
            one.body(raw.as_bytes())["references"],
            json!(["<msg-1@example.net>"])
        );
    });
}

#[test]
fn smtp2go_passes_custom_headers_next_to_reply_to() {
    let raw = String::from_utf8_lossy(REPLY)
        .replace("Subject:", "Reply-To: team@example.org\r\nSubject:");
    each("smtp2go", |one| {
        assert_eq!(
            one.body(raw.as_bytes())["custom_headers"],
            json!([
                {"header": "Reply-To", "value": "team@example.org"},
                {"header": "In-Reply-To", "value": "<msg-1@example.net>"},
                {"header": "References", "value": REFS},
            ])
        );
    });
}

/// SMTP2GO is asked to answer only once it knows; a 200 that names no success is not one.
#[test]
fn smtp2go_asks_for_a_definite_answer() {
    each("smtp2go", |one| {
        assert_eq!(one.body(MESSAGE)["fastaccept"], json!(false));
        one.providers.script(
            "smtp2go",
            &[Act::Answer(200, r#"{"data":{"email_id":"x"}}"#)],
        );
        let (reply, _) = one.send(MESSAGE, &["bob@example.net"]);
        assert!(reply.starts_with("451 "), "{reply}");
    });
}

#[test]
fn postmark_passes_headers_and_keeps_our_message_id() {
    each("postmark", |one| {
        assert_eq!(
            one.body(REPLY)["Headers"],
            json!([
                {"Name": "Message-ID", "Value": "<reply-2@example.org>"},
                {"Name": "In-Reply-To", "Value": "<msg-1@example.net>"},
                {"Name": "References", "Value": REFS},
            ])
        );
    });
}

#[test]
fn brevo_sends_no_standard_headers() {
    each("brevo", |one| {
        assert_eq!(one.body(REPLY).get("headers"), None);
    });
}

#[test]
fn every_provider_gets_its_own_field_names() {
    let raw = addressed(&["To: bob@example.net", "Cc: carol@example.net"]);
    let rcpts = [
        "bob@example.net",
        "carol@example.net",
        "eve@example.net",
        "mallory@example.net",
    ];
    let (to, cc, bcc) = (&rcpts[..1], &rcpts[1..2], &rcpts[2..]);
    let objects =
        |list: &[&str]| json!(list.iter().map(|a| json!({"email": a})).collect::<Vec<_>>());
    for (relay, expected) in [
        (
            "brevo",
            json!({"to": objects(to), "cc": objects(cc), "bcc": objects(bcc)}),
        ),
        (
            "mailersend",
            json!({"to": objects(to), "cc": objects(cc), "bcc": objects(bcc)}),
        ),
        ("resend", json!({"to": to, "cc": cc, "bcc": bcc})),
        ("smtp2go", json!({"to": to, "cc": cc, "bcc": bcc})),
        (
            "postmark",
            json!({"To": to.join(","), "Cc": cc.join(","), "Bcc": bcc.join(",")}),
        ),
    ] {
        let named = |body: &Value| -> serde_json::Map<String, Value> {
            body.as_object()
                .expect("an object")
                .iter()
                .filter(|(k, _)| ["to", "cc", "bcc"].contains(&k.to_lowercase().as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        each(relay, |one| {
            let before = one.providers.received().len();
            let reply =
                Client::connect(one.bridge.port).transaction("alice@example.org", &rcpts, &raw);
            assert!(reply.last().unwrap().starts_with("250 "), "{reply:?}");
            let asked: Vec<Value> = one.providers.received()[before..]
                .iter()
                .map(|r| Value::from(named(&r.body)))
                .collect();
            match one.which {
                Which::Python => assert_eq!(asked, std::slice::from_ref(&expected), "{relay}"),
                // Better than Python: no request carries a bcc; each hidden recipient has one of their own.
                Which::Rust => {
                    let mut visible = expected.as_object().expect("an object").clone();
                    visible.retain(|k, _| !k.eq_ignore_ascii_case("bcc"));
                    let alone = |address: &str| {
                        let mut call = serde_json::Map::new();
                        let (key, value) = match relay {
                            "brevo" | "mailersend" => ("to", objects(&[address])),
                            "postmark" => ("To", json!(address)),
                            _ => ("to", json!([address])),
                        };
                        call.insert(key.into(), value);
                        Value::from(call)
                    };
                    let all = [Value::from(visible), alone(bcc[0]), alone(bcc[1])];
                    assert_eq!(asked, all, "{relay}");
                }
            }
            let plain = named(&one.body(&raw));
            assert_eq!(plain.len(), 1, "{relay}: no cc or bcc: {plain:?}");
        });
    }
}

fn of_type<'a>(list: &'a Value, field: &str, start: &str) -> Vec<&'a Value> {
    list.as_array()
        .expect("a list")
        .iter()
        .filter(|a| a[field].as_str().is_some_and(|t| t.starts_with(start)))
        .collect()
}

fn base64(bytes: &[u8]) -> String {
    cmlr::mime::decode::encode_base64(bytes)
}

const PNG: &str = "iVBORw0KGgo=";

#[test]
fn resend_sends_the_calendar_part_with_its_content_type() {
    let (raw, ics) = calendar_mail("REPLY", true);
    each("resend", |one| {
        let body = one.body(&raw);
        let files = &body["attachments"];
        let calendar = of_type(files, "content_type", "text/calendar");
        assert_eq!(calendar.len(), 1, "{body}");
        assert_eq!(
            calendar[0]["content_type"],
            "text/calendar; charset=utf-8; method=REPLY"
        );
        assert_eq!(calendar[0]["content"], base64(&ics));
        let inline: Vec<_> = files
            .as_array()
            .expect("a list")
            .iter()
            .filter(|a| a.get("content_id").is_some())
            .map(|a| (a["content_id"].clone(), a["content_type"].clone()))
            .collect();
        assert_eq!(inline, [(json!("logo@example.org"), json!("image/png"))]);
        assert!(
            files
                .as_array()
                .expect("a list")
                .contains(&json!({"filename": "event.ics", "content": base64(&ics)})),
            "{body}"
        );
    });
}

#[test]
fn smtp2go_sends_the_calendar_mimetype_and_cid_inlines() {
    let (raw, _) = calendar_mail("REPLY", true);
    each("smtp2go", |one| {
        let body = one.body(&raw);
        let files = &body["attachments"];
        assert_eq!(
            of_type(
                files,
                "mimetype",
                "text/calendar; charset=utf-8; method=REPLY"
            )
            .len(),
            1,
            "{body}"
        );
        assert_eq!(
            of_type(files, "mimetype", "application/ics").len(),
            1,
            "{body}"
        );
        // SMTP2GO resolves cid:<filename>, so the file name is the Content-ID.
        assert_eq!(
            body["inlines"],
            json!([{"filename": "logo@example.org", "fileblob": PNG, "mimetype": "image/png"}])
        );
    });
}

#[test]
fn postmark_sends_the_calendar_part_inline() {
    let (raw, _) = calendar_mail("REQUEST", true);
    each("postmark", |one| {
        let body = one.body(&raw);
        let files = &body["Attachments"];
        let calendar = of_type(files, "ContentType", "text/calendar");
        assert_eq!(calendar.len(), 1, "{body}");
        assert_eq!(
            calendar[0]["ContentType"],
            "text/calendar; charset=utf-8; method=REQUEST"
        );
        assert_eq!(calendar[0]["Disposition"], "inline");
        let ids: Vec<&Value> = files
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|a| a.get("ContentID"))
            .collect();
        assert_eq!(ids, [&json!("cid:logo@example.org")]);
    });
}

#[test]
fn mailersend_sends_inline_images_but_cannot_carry_the_method() {
    let (raw, _) = calendar_mail("REPLY", true);
    each("mailersend", |one| {
        let body = one.body(&raw);
        let files = body["attachments"].as_array().expect("a list");
        assert!(
            files.contains(&json!({
                "content": PNG,
                "filename": "logo@example.org",
                "disposition": "inline",
                "id": "logo@example.org",
            })),
            "{body}"
        );
        let attached: Vec<&Value> = files
            .iter()
            .filter(|a| a["disposition"] == "attachment")
            .map(|a| &a["filename"])
            .collect();
        match one.which {
            Which::Python => assert_eq!(attached, [&json!("event.ics")]),
            // Better than Python: the invitation it cannot carry as one goes as a file, with the chain of one.
            Which::Rust => assert_eq!(attached, [&json!("event.ics"), &json!("invite.ics")]),
        }
    });
}

#[test]
fn brevo_keeps_only_the_ics_attachment() {
    let (raw, _) = calendar_mail("REPLY", true);
    each("brevo", |one| {
        let body = one.body(&raw);
        let names: Vec<&Value> = body["attachment"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|a| &a["name"])
            .collect();
        match one.which {
            Which::Python => assert_eq!(names, [&json!("event.ics")]),
            // Better than Python, which drops both: they go as files.
            Which::Rust => assert_eq!(
                names,
                [
                    &json!("event.ics"),
                    &json!("invite.ics"),
                    &json!("logo@example.org")
                ]
            ),
        }
    });
}

/// The providers asked, in order, and the bridge's log.
fn asked(
    which: Which,
    extra: &[(&str, &str)],
    refusals: &[(&str, &str)],
) -> (String, Vec<String>, String) {
    let providers = Providers::start();
    for (relay, answer) in refusals {
        let answer: &'static str = answer.to_string().leak();
        providers.script(relay, &[Act::Answer(550, answer)]);
    }
    let mut bridge = start(which, &providers, extra);
    let reply = Client::connect(bridge.port)
        .transaction(
            "secret.person@example.org",
            &["secret.person@example.net"],
            b"From: Secret Person <secret.person@example.org>\r\nTo: <secret.person@example.net>\r\n\
Subject: test\r\n\r\nbody\r\n",
        )
        .pop()
        .expect("a reply");
    assert_eq!(bridge.program.stop(), 0);
    let asked = providers.received().into_iter().map(|r| r.relay).collect();
    // Of the Python program only the bridge's own lines, as its tests did: its SMTP library logs every command, with
    // the addresses, to the same place. Of the Rust program everything it wrote.
    let log = match which {
        Which::Python => bridge.program.log("mail-bridge").join("\n"),
        Which::Rust => bridge.program.text(),
    };
    (reply, asked, log)
}

#[test]
fn chain_includes_only_relays_with_a_key() {
    let extra = [
        ("BRIDGE_RELAY_CHAIN", ""),
        ("BREVO_API_KEY", ""),
        ("MAILERSEND_API_KEY", ""),
        ("SMTP2GO_API_KEY", ""),
        ("POSTMARK_API_KEY", ""),
    ];
    for which in implementations() {
        let (_, _, log) = asked(which, &extra, &[]);
        assert!(log.contains("relay chain: resend; "), "{which:?}: {log}");
    }
}

#[test]
fn explicit_order_is_honoured() {
    for which in implementations() {
        let (reply, asked, log) = asked(
            which,
            &[("BRIDGE_RELAY_CHAIN", "resend,brevo")],
            &[("resend", "no")],
        );
        assert!(
            log.contains("relay chain: resend, brevo; "),
            "{which:?}: {log}"
        );
        assert_eq!(asked, ["resend", "brevo"], "{which:?}");
        assert!(reply.starts_with("250 "), "{which:?}: {reply}");
    }
}

#[test]
fn delivered_log_hides_the_local_part_shows_the_domains() {
    for which in implementations() {
        let (reply, _, log) = asked(which, &[], &[]);
        assert!(reply.starts_with("250 "), "{which:?}: {reply}");
        assert!(!log.contains("secret.person"), "{which:?}: {log}");
        assert!(
            log.contains("example.org") && log.contains("example.net"),
            "{which:?}: {log}"
        );
    }
}

const ECHOES: &str = "550 rejected for secret.person@example.org";

#[test]
fn relay_failure_log_hides_the_local_part_shows_the_domain() {
    for which in implementations() {
        let (reply, _, log) = asked(which, &[], &[("resend", ECHOES)]);
        assert!(reply.starts_with("250 "), "{which:?}: {reply}");
        assert!(!log.contains("secret.person"), "{which:?}: {log}");
        what_was_said(which, &log);
    }
}

/// Python logs the start of a provider's answer with addresses cut out; better, the Rust program logs its status only.
fn what_was_said(which: Which, log: &str) {
    match which {
        Which::Python => assert!(log.contains("rejected for example.org"), "{log}"),
        Which::Rust => {
            assert!(log.contains("status 550"), "{log}");
            assert!(!log.contains("rejected for"), "{log}");
        }
    }
}

#[test]
fn all_relays_failed_log_hides_the_local_part_shows_the_domain() {
    for which in implementations() {
        let (reply, _, log) = asked(
            which,
            &[("BRIDGE_RELAY_CHAIN", "resend")],
            &[("resend", ECHOES)],
        );
        assert!(reply.starts_with("451 "), "{which:?}: {reply}");
        assert!(!log.contains("secret.person"), "{which:?}: {log}");
        assert!(log.contains("all relays failed"), "{which:?}: {log}");
        what_was_said(which, &log);
    }
}
