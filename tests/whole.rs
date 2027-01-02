//! What the message reader does with what it cannot take apart, and whom it shows.

use cmlr::mime::{Message, parse_message};

fn read(raw: &[u8], rcpts: &[&str]) -> Message {
    let rcpts: Vec<String> = rcpts.iter().map(|r| r.to_string()).collect();
    parse_message(raw, "env@example.org", &rcpts)
}

fn one(raw: &str) -> Message {
    read(raw.as_bytes(), &["r@example.net"])
}

fn text(m: &Message) -> &str {
    m.text.as_deref().map_or("", |t| t.as_str())
}

fn names(m: &Message) -> Vec<&str> {
    m.attachments.iter().map(|a| a.filename.as_str()).collect()
}

const PARTS: &str = "--z\r\nContent-Type: text/plain\r\n\r\nhello\r\n\
--z\r\nContent-Type: application/pdf; name=a.pdf\r\n\r\nPDF\r\n--z--\r\n";

/// 3: a comment after the boundary is not part of it.
#[test]
fn a_comment_after_the_boundary() {
    for kind in ["boundary=z(c)", "boundary=z (c)", "boundary=(c)z"] {
        let m = one(&format!(
            "Content-Type: multipart/mixed; {kind}\r\n\r\n{PARTS}"
        ));
        assert_eq!((text(&m), names(&m)), ("hello", vec!["a.pdf"]), "{kind}");
    }
}

/// 3: a multipart that cannot be split goes along whole, and the body says so.
#[test]
fn what_cannot_be_split_goes_along_as_it_came() {
    for kind in ["multipart/mixed", "multipart/mixed; boundary=other"] {
        let raw = format!("Subject: s\r\nContent-Type: {kind}\r\n\r\n{PARTS}");
        let m = one(&raw);
        assert_eq!(names(&m), ["original-message.eml"], "{kind}");
        assert_eq!(m.attachments[0].data, raw.as_bytes(), "{kind}");
        assert_eq!(
            text(&m),
            "(this message could not be read and is attached as it arrived)"
        );
        assert_eq!(m.subject, "s");
    }
}

/// 3: nor does a part inside that cannot be split leave only a sentence behind.
#[test]
fn a_part_that_cannot_be_split_is_attached() {
    let raw = "Content-Type: multipart/mixed; boundary=o\r\n\r\n\
--o\r\nContent-Type: text/plain\r\n\r\nhi\r\n\
--o\r\nContent-Type: multipart/related\r\n\r\nINSIDE\r\n--o--\r\n";
    let m = one(raw);
    assert!(text(&m).starts_with("hi"), "{m:?}");
    assert!(text(&m).contains("could not be read"), "{m:?}");
    assert!(
        m.attachments
            .iter()
            .any(|a| a.data.windows(6).any(|w| w == b"INSIDE")),
        "{m:?}"
    );
}

/// 17: a plain text in an unknown character set is attached though there is HTML beside it.
#[test]
fn an_unreadable_alternative_is_kept() {
    let raw = "Content-Type: multipart/alternative; boundary=z\r\n\r\n\
--z\r\nContent-Type: text/plain; charset=martian\r\n\r\nPLAIN\r\n\
--z\r\nContent-Type: text/html\r\n\r\n<p>h</p>\r\n--z--\r\n";
    let m = one(raw);
    assert_eq!(m.attachments.len(), 1, "{m:?}");
    assert_eq!(&m.attachments[0].data[..], b"PLAIN");
    assert!(m.html.unwrap().contains("could not be read"));
}

/// 17: a file someone attached is sent however empty it is.
#[test]
fn an_empty_file_is_still_a_file() {
    let raw = "Content-Type: multipart/mixed; boundary=z\r\n\r\n\
--z\r\nContent-Type: text/plain\r\n\r\nhi\r\n\
--z\r\nContent-Type: text/plain; name=empty.txt\r\n\r\n\r\n\
--z\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=blank\r\n\r\n   \r\n--z--\r\n";
    assert_eq!(names(&one(raw)), ["empty.txt", "blank"]);
}

/// 5: a recipient is shown only when the header shows that address; a name that looks like one does not.
#[test]
fn a_name_that_looks_like_an_address_shows_nobody() {
    let raw = b"From: a@example.org\r\nTo: \"s@example.net\", v@example.net\r\n\
Cc: =?utf-8?q?c=40example.net?=\r\n\r\nx\r\n";
    let m = read(raw, &["s@example.net", "v@example.net", "c@example.net"]);
    assert_eq!(m.to, ["v@example.net"]);
    assert!(m.cc.is_empty());
    assert_eq!(m.bcc, ["s@example.net", "c@example.net"]);
}

/// 4: with every recipient hidden, no address is put in their place.
#[test]
fn nobody_is_shown_who_is_not_named() {
    let m = read(
        b"From: a@example.org\r\n\r\nx\r\n",
        &["r@example.net", "s@example.net"],
    );
    assert!(m.to.is_empty() && m.cc.is_empty(), "{m:?}");
    assert_eq!(m.bcc, ["r@example.net", "s@example.net"]);
}

/// 26: the one rule for "the same address" is lower case.
#[test]
fn visibility_goes_by_lower_case() {
    let raw = "From: a@example.org\r\nTo: Ä@Example.NET, straße@example.net\r\n\r\nx\r\n";
    let m = read(raw.as_bytes(), &["ä@example.net", "strasse@example.net"]);
    assert_eq!(m.to, ["ä@example.net"]);
    assert_eq!(m.bcc, ["strasse@example.net"]);
}

/// 6: one mailbox, or no sender at all.
#[test]
fn the_sender_is_one_mailbox() {
    for from in [
        "a@example.org: b@example.org;",
        "Group: b@example.org",
        "a@example.org, b@example.org",
        "\"x,y\"@example.org",
        "x@\"example.org,z\"",
    ] {
        let m = one(&format!("From: {from}\r\n\r\nx\r\n"));
        assert_eq!(m.from_email, "", "{from}");
    }
    let m = one("From: Team A.B: b@example.org;\r\n\r\nx\r\n");
    assert_eq!(m.from_email, "b@example.org");
}

/// 18: of `filename` and `filename*` the first counts; a "From " line at the end of the headers stays in the body.
#[test]
fn parameter_order_and_the_last_line() {
    for (params, name) in [
        ("filename=x.txt; filename*=utf-8''y.txt", "x.txt"),
        ("filename*=utf-8''y.txt; filename=x.txt", "y.txt"),
        ("filename*0=a; filename*1=b; filename=z", "ab"),
    ] {
        let m = one(&format!(
            "Content-Type: application/pdf\r\nContent-Disposition: attachment; {params}\r\n\r\nP"
        ));
        assert_eq!(names(&m), [name], "{params}");
    }
    let m = one("Subject: s\r\nFrom here on\r\nthe text\r\n");
    assert_eq!(text(&m), "From here on\r\nthe text\r\n");
}

/// 3 and 26: nesting beyond what is worked through goes along whole.
#[test]
fn a_message_nested_too_deeply_goes_along_whole() {
    let mut raw = String::from("Subject: deep\r\nFrom: a@example.org\r\n");
    for level in 0..400 {
        raw.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=b{level}\r\n\r\n--b{level}\r\n"
        ));
    }
    raw.push_str("\r\nx\r\n");
    let m = one(&raw);
    assert_eq!(names(&m), ["original-message.eml"]);
    assert_eq!(m.attachments[0].data, raw.as_bytes());
    assert_eq!(
        (m.subject.as_str(), m.from_email.as_str()),
        ("deep", "a@example.org")
    );
}

/// 21: a header of nothing but punctuation and short uuencoded lines do not grow into memory.
#[test]
fn what_would_expand_is_bounded() {
    let m = one(&format!(
        "From: {}a@example.org\r\n\r\nx\r\n",
        ",".repeat(150_000)
    ));
    assert_eq!(m.from_email, "");
    let mut raw = String::from(
        "Content-Type: application/octet-stream; name=f\r\nContent-Transfer-Encoding: uuencode\r\n\r\nbegin 644 f\r\n",
    );
    // Each says 63 bytes and carries none.
    raw.push_str(&"_\r\n".repeat(20_000));
    let m = one(&raw);
    assert!(
        m.attachments[0].data.len() <= raw.len(),
        "{}",
        m.attachments[0].data.len()
    );
}

/// Nothing is said to be attached where nothing is: an empty text in a character set nobody knows.
#[test]
fn an_empty_text_in_an_unknown_charset_claims_no_file() {
    let m = one("Content-Type: text/plain; charset=x-none-such\r\n\r\n");
    // Sent as empty as a provider takes it.
    assert_eq!(text(&m), "\r\n");
    assert!(m.attachments.is_empty());
    let m = one(
        "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\nhi\r\n--b\r\nContent-Type: text/plain; charset=x-none-such\r\n\r\n--b--\r\n",
    );
    assert_eq!(text(&m), "hi");
}

/// What is odd inside a forwarded message goes along with it: nothing is said of it in the message around it.
#[test]
fn a_forwarded_message_is_not_looked_into() {
    let m = one(
        "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\nsee below\r\n--b\r\n\
Content-Type: message/rfc822\r\n\r\nContent-Type: text/plain; charset=x-none-such\r\n\r\nodd\r\n--b--\r\n",
    );
    assert_eq!(text(&m), "see below");
    assert_eq!(m.attachments.len(), 1, "{m:?}");
}
