//! What the outbound bridge reads out of a message: the cases of the former `ParseTest`, `ThreadingTest`,
//! `VisibilityTest` and `CalendarTest` of the Python program that need no provider.

mod common;

use cmlr::mime::decode::transfer;
use cmlr::mime::header::addresses;
use cmlr::mime::{Message, parse_message};
use common::messages::{MESSAGE, REPLY, addressed, calendar_mail};

fn parsed(raw: &[u8], rcpts: &[&str]) -> Message {
    let rcpts: Vec<String> = rcpts.iter().map(ToString::to_string).collect();
    parse_message(raw, "s@example.com", &rcpts)
}

fn one(raw: &[u8]) -> Message {
    parsed(raw, &["r@example.net"])
}

fn text(body: &Option<std::sync::Arc<String>>) -> &str {
    match body {
        Some(text) => text,
        _ => panic!("no text body"),
    }
}

fn decoded(base64: &str) -> Vec<u8> {
    transfer("base64", base64.as_bytes()).into_owned()
}

#[test]
fn addresses_are_extracted_with_names() {
    let found = addresses("Alice <a@example.com>, b@example.net").expect("addresses");
    let found: Vec<(&str, &str)> = found
        .iter()
        .map(|a| (a.name.as_str(), a.addr.as_str()))
        .collect();
    assert_eq!(found, [("Alice", "a@example.com"), ("", "b@example.net")]);
}

#[test]
fn empty_header_yields_no_addresses() {
    assert!(addresses("").unwrap_or_default().is_empty());
    let m = one(b"From: a@example.org\r\nReply-To: \r\n\r\nx\r\n");
    assert_eq!(m.reply_to, None);
}

#[test]
fn message_parses_into_sender_and_recipients() {
    let m = one(MESSAGE);
    assert_eq!(m.from_email, "s@example.com");
    assert_eq!(m.rcpts, ["r@example.net"]);
    assert_eq!(m.subject, "test");
}

/// A Bcc recipient exists only in the envelope, and a recipient of the header that is not in it gets no copy.
#[test]
fn envelope_recipients_win_over_header_recipients() {
    let m = parsed(MESSAGE, &["bcc@example.org"]);
    assert_eq!(m.rcpts, ["bcc@example.org"]);
    // Better than Python, which makes a hidden recipient the visible `to`: hidden stays hidden.
    assert_eq!(m.bcc, ["bcc@example.org"]);
    assert!(m.to.is_empty() && m.cc.is_empty());
}

#[test]
fn duplicate_envelope_recipients_are_collapsed() {
    let m = parsed(
        MESSAGE,
        &["a@example.net", "a@example.net", "b@example.net"],
    );
    assert_eq!(m.rcpts, ["a@example.net", "b@example.net"]);
}

#[test]
fn parse_keeps_the_threading_headers() {
    let m = one(REPLY);
    assert_eq!(m.message_id, "<reply-2@example.org>");
    assert_eq!(m.in_reply_to, "<msg-1@example.net>");
    assert_eq!(m.references, ["<msg-0@example.net>", "<msg-1@example.net>"]);
}

#[test]
fn a_new_message_has_no_threading() {
    let m = one(MESSAGE);
    assert_eq!(m.in_reply_to, "");
    assert!(m.references.is_empty());
}

/// To, Cc and Bcc as a provider is to show them; the envelope stays as it was.
fn shown(raw: &[u8], rcpts: &[&str]) -> [Vec<String>; 3] {
    let m = parsed(raw, rcpts);
    assert_eq!(m.rcpts, rcpts);
    [m.to, m.cc, m.bcc]
}

fn check(headers: &[&str], rcpts: &[&str], [to, cc, bcc]: [&[&str]; 3]) {
    assert_eq!(
        shown(&addressed(headers), rcpts),
        [to, cc, bcc].map(|list| list.iter().map(ToString::to_string).collect::<Vec<_>>())
    );
}

#[test]
fn two_hidden_at_one_domain() {
    check(
        &["To: someone@example.com"],
        &["one@example.net", "two@example.net"],
        // Python puts the sender in `to`, an address the envelope does not have.
        [&[], &[], &["one@example.net", "two@example.net"]],
    );
}

#[test]
fn mixed_and_without_regard_to_case() {
    check(
        &["To: Bob <Bob@Example.net>", "Cc: carol@example.net"],
        &["bob@example.net", "CAROL@example.net", "eve@example.net"],
        [
            &["bob@example.net"],
            &["CAROL@example.net"],
            &["eve@example.net"],
        ],
    );
}

#[test]
fn only_cc_in_this_envelope_is_the_to() {
    check(
        &["To: bob@example.com", "Cc: carol@example.net"],
        &["carol@example.net", "eve@example.net"],
        [&["carol@example.net"], &[], &["eve@example.net"]],
    );
}

#[test]
fn only_one_hidden_stays_hidden() {
    check(
        &["To: someone@example.com"],
        &["eve@example.net"],
        [&[], &[], &["eve@example.net"]],
    );
}

#[test]
fn a_forward_has_its_recipient_in_no_header() {
    check(
        &["To: alias@example.com", "Cc: other@example.com"],
        &["home@example.net"],
        [&[], &[], &["home@example.net"]],
    );
}

#[test]
fn the_sender_among_the_hidden_is_hidden() {
    // The envelope sender of these cases is the one of the From header.
    let m = parse_message(
        &addressed(&[]),
        "alice@example.org",
        &["Alice@example.org".into(), "eve@example.net".into()],
    );
    assert!(m.to.is_empty() && m.cc.is_empty());
    assert_eq!(m.bcc, ["Alice@example.org", "eve@example.net"]);
}

#[test]
fn a_display_name_containing_an_address_shows_nobody() {
    check(
        &[r#"To: "eve@example.net" <bob@example.net>"#],
        &["bob@example.net", "eve@example.net"],
        [&["bob@example.net"], &[], &["eve@example.net"]],
    );
}

#[test]
fn a_folded_header() {
    check(
        &["To: Bob <bob@example.net>,\r\n Carol\r\n <carol@example.net>"],
        &["bob@example.net", "carol@example.net"],
        [&["bob@example.net", "carol@example.net"], &[], &[]],
    );
}

#[test]
fn several_to_headers() {
    check(
        &["To: bob@example.net", "To: carol@example.net"],
        &["bob@example.net", "carol@example.net", "eve@example.net"],
        [
            &["bob@example.net", "carol@example.net"],
            &[],
            &["eve@example.net"],
        ],
    );
}

#[test]
fn parse_finds_the_calendar_part_with_its_method() {
    let (raw, ics) = calendar_mail("REPLY", true);
    let m = one(&raw);
    assert_eq!(text(&m.text).trim(), "Alice has accepted.");
    assert!(text(&m.html).contains("cid:logo@example.org"));
    assert_eq!(m.calendar.len(), 1);
    assert_eq!(
        m.calendar[0].content_type,
        "text/calendar; charset=utf-8; method=REPLY"
    );
    assert_eq!(m.calendar[0].method, "REPLY");
    // The bytes as sent, CRLF included: iCalendar requires CRLF lines.
    assert_eq!(decoded(&m.calendar[0].content_b64()), ics);
}

#[test]
fn parse_keeps_the_ics_attachment_and_the_inline_image_apart() {
    let m = one(&calendar_mail("REPLY", true).0);
    let attachments: Vec<(&str, &str)> = m
        .attachments
        .iter()
        .map(|a| (a.filename.as_str(), a.content_type.as_str()))
        .collect();
    assert_eq!(attachments, [("event.ics", "application/ics")]);
    assert_eq!(m.inlines.len(), 1);
    assert_eq!(m.inlines[0].filename, "logo@example.org");
    assert_eq!(m.inlines[0].content_type, "image/png");
    assert_eq!(m.inlines[0].content_id, "logo@example.org");
    assert_eq!(decoded(&m.inlines[0].content_b64()), b"\x89PNG\r\n\x1a\n");
}

#[test]
fn method_falls_back_to_the_icalendar_property() {
    let m = one(&calendar_mail("CANCEL", false).0);
    assert_eq!(
        m.calendar[0].content_type,
        "text/calendar; charset=utf-8; method=CANCEL"
    );
}

#[test]
fn invitations_keep_their_method_too() {
    for method in ["REQUEST", "CANCEL", "COUNTER"] {
        let m = one(&calendar_mail(method, true).0);
        assert!(
            m.calendar[0]
                .content_type
                .ends_with(&format!("method={method}")),
            "{method}"
        );
    }
}

/// Some programs put the calendar part beside the body instead of in the alternative.
#[test]
fn a_top_level_inline_calendar_part_is_not_an_attachment() {
    let m = one(
        b"From: alice@example.org\r\nTo: bob@example.net\r\nSubject: invite\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
--b\r\nContent-Type: text/plain\r\n\r\nJoin us.\r\n\
--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n\
BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n--b--\r\n",
    );
    assert!(m.attachments.is_empty());
    assert_eq!(
        m.calendar[0].content_type,
        "text/calendar; charset=utf-8; method=REQUEST"
    );
}

#[test]
fn plain_mail_has_no_calendar_or_inline_parts() {
    let m = one(MESSAGE);
    assert!(m.calendar.is_empty() && m.inlines.is_empty());
}
