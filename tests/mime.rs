//! The message reader against Python's: the same messages through `parse_message` of both. Needs CMLR_PYTHON
//! (a Python with httpx and aiosmtpd) and the Python program in the tree; skipped with a line otherwise.

mod common;

use std::io::Write;
use std::process::{Command, Stdio};

use cmlr::mime::{Message, parse_message};
use serde_json::{Value, json};

fn shown(m: Message) -> Value {
    let body =
        |t: Option<std::sync::Arc<String>>| t.map_or(Value::Null, |s| Value::from(s.as_str()));
    json!({
        "from_email": m.from_email, "to": m.to, "cc": m.cc, "bcc": m.bcc,
        "from_name": m.from_name,
        "rcpts": m.rcpts,
        "reply_to": m.reply_to,
        "subject": m.subject,
        "text": body(m.text),
        "html": body(m.html),
        "attachments": m.attachments.iter().map(|a| json!({
            "filename": a.filename, "content_type": a.content_type, "content_b64": a.content_b64(),
        })).collect::<Vec<_>>(),
        "calendar": m.calendar.iter().map(|c| json!({
            "filename": c.filename, "content_type": c.content_type, "method": c.method,
            "content_b64": c.content_b64(),
        })).collect::<Vec<_>>(),
        "inlines": m.inlines.iter().map(|i| json!({
            "filename": i.filename, "content_type": i.content_type, "content_id": i.content_id,
            "content_b64": i.content_b64(),
        })).collect::<Vec<_>>(),
        "message_id": m.message_id,
        "in_reply_to": m.in_reply_to,
        "references": m.references,
    })
}

fn rust(raw: &[u8]) -> Value {
    let rcpts = ["r@example.net", "s@example.net", "r@example.net"].map(String::from);
    shown(parse_message(raw, "env@example.org", &rcpts))
}

/// The Python program sends a delivery report cut down to its first block of fields, still transfer encoded; the
/// Rust one sends it whole and decoded. Puts the Rust part in place of the Python one it covers.
fn whole_reports(python: &mut Value, rust: &Value) {
    let report = |v: &Value| v["content_type"] == "message/delivery-status";
    let decoded = |v: &Value| {
        let encoded = v["content_b64"].as_str().unwrap_or_default().as_bytes();
        cmlr::mime::decode::transfer("base64", encoded).into_owned()
    };
    let (Some(parts), Some(found)) = (
        python["attachments"].as_array_mut(),
        rust["attachments"].as_array(),
    ) else {
        return;
    };
    let mut used = vec![false; found.len()];
    for part in parts.iter_mut().filter(|p| report(p)) {
        let cut = decoded(part);
        let cut = cut.trim_ascii();
        let plain = cmlr::mime::decode::transfer("base64", cut).into_owned();
        let covers = |r: &Value| {
            let whole = decoded(r);
            report(r)
                && r["filename"] == part["filename"]
                && (whole.starts_with(cut) || whole == plain)
        };
        if let Some(at) = (0..found.len()).find(|&i| !used[i] && covers(&found[i])) {
            used[at] = true;
            *part = found[at].clone();
        }
    }
}

/// Named difference: what is not written as `local@domain` is no sender and no Reply-To. Python takes any word for
/// either.
fn no_address_is_no_sender(python: &mut Value, rust: &Value) {
    let lacking = |v: &Value| {
        v.as_str()
            .is_some_and(|s| !s.is_empty() && !cmlr::address::sendable(s))
    };
    if rust["error"] == true || python["error"] == true {
        return;
    }
    if lacking(&python["from_email"]) && rust["from_email"] == "" {
        let was = python["from_email"].take();
        python["from_email"] = json!("");
        // Python's `to` for several hidden recipients is the sender.
        if python["to"] == json!([was]) {
            python["to"] = json!([""]);
        }
    }
    if lacking(&python["reply_to"]) {
        python["reply_to"] = rust["reply_to"].clone();
    }
}

/// Named difference: what cannot be taken apart goes along as a file, and a line says so, where Python sends a
/// placeholder or leaves it behind. The line is taken off again, after requiring that a file goes with it; where all of
/// the message is attached, Python must have placed nothing, and the contents are not compared.
fn the_line_about_what_is_attached(python: &mut Value, rust: &mut Value) {
    const ALL: &str = "(this message could not be read and is attached as it arrived)";
    const PART: &str = "(part of this message could not be read and is attached as a file)";
    if rust["error"] == true || python["error"] == true {
        return;
    }
    let in_html = |line: &str| format!("<p>{line}</p>");
    if rust["text"] == ALL || rust["html"] == in_html(ALL) {
        assert_eq!(
            rust["attachments"][0]["filename"], "original-message.eml",
            "{rust}"
        );
        assert!(
            python["html"].is_null()
                && (python["text"].is_null() || python["text"] == "(no text body)"),
            "Python reads this one: {python}"
        );
        for side in [python, rust] {
            let side = side.as_object_mut().expect("message");
            for key in ["text", "html", "attachments", "calendar", "inlines"] {
                side.remove(key);
            }
        }
        return;
    }
    for key in ["text", "html"] {
        let (line, gap) = match key {
            "text" => (PART.to_string(), "\r\n\r\n"),
            _ => (in_html(PART), ""),
        };
        let Some(body) = rust[key].as_str().filter(|b| b.ends_with(&line)) else {
            continue;
        };
        let none = json!([]);
        assert!(
            ["attachments", "calendar", "inlines"]
                .iter()
                .any(|k| rust[*k] != none),
            "a file is said to be attached and none goes with it: {rust}"
        );
        let before = body
            .strip_suffix(&line)
            .and_then(|b| b.strip_suffix(gap))
            .filter(|b| !b.is_empty());
        match before.map(str::to_string) {
            Some(before) => rust[key] = json!(before),
            // The line stands where there was no other text.
            None => {
                for side in [&mut *python, &mut *rust] {
                    side.as_object_mut().expect("message").remove(key);
                }
            }
        }
    }
}

/// Named difference: when every recipient is hidden, the Rust program shows nobody. Python makes a single one the `to`,
/// and puts the sender there for several. The Rust answer is brought to that form.
fn as_python_shows_the_hidden(got: &mut Value) {
    if got["error"] == true || got["to"] != json!([]) {
        return;
    }
    if got["bcc"].as_array().is_some_and(|bcc| bcc.len() == 1) {
        got["to"] = got["bcc"].take();
        got["bcc"] = json!([]);
    } else if got["bcc"] != json!([]) {
        got["to"] = json!([got["from_email"]]);
    }
}

/// Named difference: a message whose text is empty goes with a line break for a text, since a provider refuses one
/// without; Python sends it no body at all.
fn an_empty_text_is_a_line_break(python: &Value, rust: &mut Value) {
    if python["error"] != true
        && python["text"].is_null()
        && python["html"].is_null()
        && rust["text"] == "\r\n"
    {
        rust["text"] = Value::Null;
    }
}

fn compare(python: &str, messages: &[Vec<u8>]) {
    let mut child = Command::new(python)
        .arg("-B")
        .arg(common::root().join("tests/py/oracle.py"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("python");
    let mut input = Vec::new();
    for m in messages {
        input.extend_from_slice(&(m.len() as u32).to_be_bytes());
        input.extend_from_slice(m);
    }
    let mut stdin = child.stdin.take().expect("stdin");
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().expect("python output");
    writer.join().expect("writer").expect("write");
    assert!(output.status.success(), "the oracle failed");
    let lines: Vec<&str> = std::str::from_utf8(&output.stdout)
        .expect("utf-8")
        .lines()
        .collect();
    assert_eq!(lines.len(), messages.len());
    let mut different = Vec::new();
    let mut repaired = 0;
    let mut more = 0;
    for (message, line) in messages.iter().zip(lines) {
        let mut expected: Value = serde_json::from_str(line).expect("json");
        let mut got = rust(message);
        whole_reports(&mut expected, &got);
        no_address_is_no_sender(&mut expected, &got);
        as_python_shows_the_hidden(&mut got);
        an_empty_text_is_a_line_break(&expected, &mut got);
        the_line_about_what_is_attached(&mut expected, &mut got);
        // Where the Python program loses content, the Rust program sends it: not the same answer on purpose.
        let lost = expected
            .as_object_mut()
            .and_then(|o| o.remove("lost"))
            .is_some_and(|l| l == true);
        if lost {
            assert_ne!(got["error"], true, "{got}");
            repaired += 1;
            if expected["error"] == true {
                continue;
            }
        }
        // The Rust program also sends parts the Python program leaves behind without saying so. Every part Python
        // keeps is kept, and everything else reads the same.
        // Where all of the message is attached, its contents were compared above and taken out.
        if expected["error"] != true && got["error"] != true && !got["attachments"].is_null() {
            let mut kept = got["attachments"].as_array().expect("list").clone();
            for part in expected["attachments"].as_array().expect("list") {
                let at = kept.iter().position(|k| k == part);
                assert!(at.is_some(), "a part Python keeps is gone: {part}\n{got}");
                kept.remove(at.unwrap_or_default());
            }
            more += usize::from(!lost && !kept.is_empty());
            // A body Python has as bytes.
            let other_body = lost && !expected["text"].is_string();
            for side in [&mut expected, &mut got] {
                let side = side.as_object_mut().expect("message");
                side.remove("attachments");
                if other_body {
                    side.remove("text");
                }
            }
        }
        let both_fail = expected["error"] == true && got["error"] == true;
        if !both_fail && expected != got {
            different.push((message, expected, got));
        }
    }
    let total = different.len();
    different.sort_by_key(|d| d.0.len());
    for (message, expected, got) in different.iter().take(8) {
        eprintln!(
            "--- message ---\n{}",
            String::from_utf8_lossy(message).escape_debug()
        );
        eprintln!("python {} rust {}", expected["why"], got["why"]);
        if let (Some(a), Some(b)) = (expected.as_object(), got.as_object()) {
            for key in a.keys().chain(b.keys()) {
                if a.get(key) != b.get(key) && expected["error"] != true && got["error"] != true {
                    eprintln!(
                        "{key}\n  python {:?}\n  rust   {:?}",
                        a.get(key),
                        b.get(key)
                    );
                }
            }
        }
    }
    eprintln!(
        "{} messages compared, {repaired} of them where the Python program loses content, {more} more where it \
leaves a part behind without saying so",
        messages.len()
    );
    assert_eq!(total, 0, "{total} of {} messages differ", messages.len());
}

/// Header values that mail programs write, and a few they should not.
const HEADERS: &[(&str, &[&str])] = &[
    (
        "To",
        &[
            "r@example.net",
            "R@Example.NET",
            "Someone <r@example.net>, s@example.net",
            "\"s@example.net\" <r@example.net>",
            "=?utf-8?q?s=40example.net?= <r@example.net>",
            "team: r@example.net, x@example.org;",
            "undisclosed-recipients:;",
            "r@example.net,, ,s@example.net",
            "",
            "s@example.net (comment), <r@example.net>",
        ],
    ),
    (
        "Cc",
        &[
            "s@example.net",
            "S <S@EXAMPLE.NET>",
            "r@example.net, other@example.org",
            "other@example.org",
            "",
        ],
    ),
    ("cc", &["r@example.net", "nobody"]),
    (
        "From",
        &[
            "a@example.org",
            "<a@example.org>",
            "Name Here <a@example.org>",
            "\"Doe, John\" <j@example.org>",
            "=?utf-8?q?J=C3=BCrgen?= <j@example.org>",
            "=?utf-8?q?Doe=2C_J?= <j@example.org>",
            "=?UTF-8?B?SsO8cmdlbg==?= <j@example.org>",
            "a@example.org (John Doe)",
            "(c) John (d) <j@example.org> (e)",
            "a@example.org, b@example.org",
            "Team: a@example.org, c@example.org;",
            "Name <>",
            "not an address",
            "a@example.org <b@example.org>",
            "John Q. Public <j@example.org>",
            "Jürgen <j@example.org>",
            "\"a\\\"b\" <j@example.org>",
            "<j@example.org>;",
            "J <j@example.org>,",
            "\"john doe\"@example.org",
            "j @ example . org",
            "Foo [bar] <j@example.org>",
            "=?utf-8?q?a?= =?utf-8?q?b?= <j@example.org>",
            "abc=?utf-8?q?a?= <j@example.org>",
            "\"=?utf-8?q?J=C3=BC?=\" <j@example.org>",
            "",
            "undisclosed-recipients:;",
            "j@example.org.",
            "@example.org",
            "j@",
            "a   b <j@example.org>",
            "Name\t<j@example.org>",
            "\"  Bob  \" <b@example.org>",
            "Long Name\r\n <j@example.org>",
            "no-reply@sub.example.org",
            "O'Brien <o'brien@example.org>",
            "x+tag@example.org",
            "j..d@example.org",
            ".j@example.org",
            "j.@example.org",
            "\"j..d\"@example.org",
            "\"\"@example.org",
            "J <j..d@example.org>",
            "john doe@example.org",
            "john smith doe@example.org",
            "a b.c@example.org",
            "j@example org",
            "J <j@example.org> (c",
            "J <j@example.org> (c (d",
            "j@example.org (c",
            "(c j@example.org",
            "J <j@example.org> \"c",
            "(a comment)",
        ],
    ),
    (
        "Reply-To",
        &[
            "b@example.org",
            "B <b@example.org>, c@example.org",
            "Team: a@example.org, c@example.org;",
            "junk, b@example.org",
            "Name <>, b@example.org",
            "",
            "a@example.org <b@example.org>",
        ],
    ),
    (
        "Subject",
        &[
            "plain",
            "=?utf-8?q?Hello?= world",
            "=?utf-8?q?a?= =?utf-8?q?b?=",
            "  lead and trail   ",
            "a\r\n b\r\n\tc",
            "x=?utf-8?q?a?=y",
            "héllo",
            "=?bogus?q?a?=",
            "=?utf-8?b?w6k?=",
            "=?utf-8?q?=FF?=",
            "=?iso-8859-1?q?=E9?=",
            "=?utf-8?q?a b?=",
            "(comment) x",
            "=?us-ascii?q?_x_?=",
            "=?utf-8?x?a?=",
            "a =?utf-8?q?b?= c",
            "=?utf-8?q?a?=  =?utf-8?q?b?= d",
            "",
            "=?windows-1252?q?=80?=",
            "Re: [x] =?",
            "=?utf-8*en?q?lang?=",
        ],
    ),
    (
        "Message-ID",
        &[
            "<a@example.org>",
            " junk <a@example.org> <c@example.org>",
            "a@example.org",
            "",
            "<a b@example.org>",
        ],
    ),
    (
        "In-Reply-To",
        &[
            "<a@example.net> (x)",
            "=?utf-8?q?<a@example.net>?=",
            "<a@x><b@x>",
            "<<a@x>>",
        ],
    ),
    (
        "References",
        &["<a@x>\r\n <c@x> <a@x>", "<a@x>,<b@x>", "words <> <ok@x>"],
    ),
];

const TYPES: &[&str] = &[
    "text/plain",
    "text/plain; charset=utf-8",
    "text/plain; charset=iso-8859-1",
    "text/plain; charset=us-ascii",
    "text/plain; charset=windows-1252",
    "text/plain; charset=nonsense",
    "Text/HTML; CharSet=\"UTF-8\"",
    "text/html",
    "text/calendar; method=request",
    "text/calendar",
    "text/calendar; charset=utf-8; method=REPLY",
    "text/enriched",
    "application/pdf",
    "application/octet-stream; name=a b.txt",
    "image/png",
    "application/ics; name=\"event.ics\"",
    "message/rfc822",
    "message/delivery-status",
    "text",
    "a/b/c",
    "font/woff",
    "application/json; name*=utf-8''%C3%A9.json",
    "text/csv; name=\"=?utf-8?q?=C3=A9?=.csv\"",
];

const DISPOSITIONS: &[&str] = &[
    "",
    "inline",
    "attachment",
    "attachment; filename=\"a.txt\"",
    "Attachment ; filename*0=\"ab\"; filename*1=cd",
    "attachment; filename*=utf-8''%C3%A9.txt",
    "attachment; filename=\"a;b\\\"c\"",
    "inline; filename=x.png",
    "attachment; filename=\"\"",
    "attachment;\r\n filename=\"folded.pdf\"",
];

const ENCODINGS: &[(&str, &[u8])] = &[
    ("", b"plain body\r\nsecond line\r\n"),
    ("7bit", b".dot\r\nMETHOD:PUBLISH\r\n"),
    ("8bit", "gr\u{fc}\u{df}e\r\n".as_bytes()),
    ("8bit", b"latin \xfc\r\n"),
    (
        "quoted-printable",
        b"a=C3=BC soft=\r\nbreak ==3D =zz trail=\r\n",
    ),
    ("base64", b"aGVsbG8gd29ybGQ=\r\n"),
    ("BASE64 ", b"aGVs\r\nbG8\r\n"),
    ("base64", b"not base64 at all!\r\n"),
    ("base64", b"aGVsbG8=junk\r\n"),
    ("base64", b"a\r\n"),
    ("x-uuencode", b"begin 644 a\r\n#86)C\r\n`\r\nend\r\n"),
    ("binary", b"\x00\x01\x02\r\n"),
    ("", b""),
    ("", b"\r\n"),
];

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, list: &'a [T]) -> &'a T {
        &list[self.below(list.len())]
    }
}

fn entity(r: &mut Random, depth: usize, out: &mut Vec<u8>) {
    if depth < 3 && r.below(if depth == 0 { 2 } else { 4 }) == 0 {
        let subtype = *r.pick(&[
            "mixed",
            "alternative",
            "related",
            "report",
            "signed",
            "digest",
        ]);
        let boundary = format!("b{depth}{}", r.below(10));
        let start = if subtype == "related" && r.below(3) == 0 {
            "; start=\"<root@x>\""
        } else {
            ""
        };
        out.extend_from_slice(
            format!("Content-Type: multipart/{subtype}; boundary=\"{boundary}\"{start}\r\n")
                .as_bytes(),
        );
        if r.below(8) == 0 {
            out.extend_from_slice(b"Content-Disposition: attachment\r\n");
        }
        out.extend_from_slice(b"\r\n");
        if r.below(3) == 0 {
            out.extend_from_slice(b"preamble\r\n");
        }
        for _ in 0..r.below(4) {
            out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            entity(r, depth + 1, out);
            out.extend_from_slice(b"\r\n");
        }
        if r.below(6) != 0 {
            out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
            if r.below(3) == 0 {
                out.extend_from_slice(b"epilogue\r\n");
            }
        }
        return;
    }
    let ctype = *r.pick(TYPES);
    if r.below(6) != 0 {
        out.extend_from_slice(format!("Content-Type: {ctype}\r\n").as_bytes());
    }
    let disposition = *r.pick(DISPOSITIONS);
    if !disposition.is_empty() && r.below(2) == 0 {
        out.extend_from_slice(format!("Content-Disposition: {disposition}\r\n").as_bytes());
    }
    if r.below(5) == 0 {
        let id = *r.pick(&["<logo@x>", "<root@x>", "plain-id", "  <spaced@x>  ", ""]);
        out.extend_from_slice(format!("Content-ID: {id}\r\n").as_bytes());
    }
    let (encoding, payload) = *r.pick(ENCODINGS);
    if ctype.starts_with("message/rfc822") && depth < 3 {
        out.extend_from_slice(b"\r\nSubject: inner\r\nFrom: i@example.org\r\n");
        entity(r, depth + 1, out);
        return;
    }
    if ctype == "message/delivery-status" {
        out.extend_from_slice(
            b"\r\nReporting-MTA: dns; mx.example.org\r\n\r\nAction: failed\r\nStatus: 5.0.0\r\n",
        );
        return;
    }
    if !encoding.is_empty() {
        out.extend_from_slice(format!("Content-Transfer-Encoding: {encoding}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(payload);
}

fn generated(count: usize) -> Vec<Vec<u8>> {
    let mut r = Random(0x2545_f491_4f6c_dd1d);
    let mut messages = Vec::new();
    for _ in 0..count {
        let mut m = Vec::new();
        for (name, values) in HEADERS {
            let often = if *name == "From" { 9 } else { 4 };
            if r.below(10) < often {
                m.extend_from_slice(format!("{name}: {}\r\n", r.pick(values)).as_bytes());
            }
        }
        entity(&mut r, 0, &mut m);
        // Now and then another line ending, or a message cut short.
        match r.below(20) {
            0 => {
                m = String::from_utf8_lossy(&m)
                    .replace("\r\n", "\n")
                    .into_bytes()
            }
            // Cut at a line end, which is all that SMTP can deliver.
            1 => {
                let cut = r.below(m.len() + 1);
                let end = m[cut..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(m.len(), |p| cut + p + 1);
                m.truncate(end);
            }
            _ => {}
        }
        messages.push(m);
    }
    messages
}

#[test]
fn every_header_form_reads_as_in_python() {
    let Some(python) = common::python() else {
        return;
    };
    let mut messages = Vec::new();
    for (name, values) in HEADERS {
        for value in *values {
            messages.push(format!("{name}: {value}\r\n\r\nbody\r\n").into_bytes());
        }
    }
    for ctype in TYPES {
        for disposition in DISPOSITIONS {
            messages.push(
                format!(
                    "From: a@example.org\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nhi\r\n--b\r\nContent-Type: {ctype}\r\nContent-Disposition: {disposition}\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--b--\r\n"
                )
                .into_bytes(),
            );
        }
        for (encoding, payload) in ENCODINGS {
            let mut m = format!(
                "From: a@example.org\r\nContent-Type: {ctype}\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n"
            )
            .into_bytes();
            m.extend_from_slice(payload);
            messages.push(m);
        }
    }
    compare(&python, &messages);
}

#[test]
fn generated_messages_read_as_in_python() {
    let Some(python) = common::python() else {
        return;
    };
    compare(&python, &generated(20_000));
}

/// The fault of the Python program: these parts vanish, or the message is deferred until the mail server gives up.
#[test]
fn no_part_is_left_behind() {
    let parse =
        |raw: &str| parse_message(raw.as_bytes(), "env@example.org", &["r@example.net".into()]);
    let content = |m: &Message| {
        m.attachments
            .iter()
            .map(|a| {
                let bytes = &a.data;
                (
                    a.filename.clone(),
                    a.content_type.clone(),
                    String::from_utf8_lossy(bytes).into_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let inner = "Subject: inner\r\n\r\nthe forwarded text";
    let mixed = |part: &str| {
        format!(
            "From: a@example.org\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n\
--x\r\n\r\nsee attached\r\n--x\r\n{part}\r\n--x--\r\n"
        )
    };
    let one = |name: &str, kind: &str, text: &str| vec![(name.into(), kind.into(), text.into())];

    let m = parse(&mixed(&format!(
        "Content-Type: message/rfc822\r\nContent-Disposition: attachment\r\n\r\n{inner}"
    )));
    assert_eq!(content(&m), one("message.eml", "message/rfc822", inner));

    let m = parse(&mixed(
        "Content-Type: font/woff\r\nContent-Disposition: attachment; filename=f.woff\r\n\r\nfont",
    ));
    assert_eq!(content(&m), one("f.woff", "font/woff", "font"));

    let m = parse(&mixed(
        "Content-Type: text/plain; charset=nonsense\r\nContent-Disposition: attachment\r\n\r\nraw",
    ));
    assert_eq!(content(&m), one("attachment", "text/plain", "raw"));

    let m = parse(&mixed(
        "Content-Type: multipart/mixed; boundary=y\r\nContent-Disposition: attachment\r\n\r\n\
--y\r\nContent-Type: application/pdf\r\n\r\npdf\r\n--y--",
    ));
    assert_eq!(content(&m), one("attachment", "application/pdf", "pdf"));

    for (header, name, kind, body) in [
        (
            "Content-Type: application/pdf",
            "attachment",
            "application/pdf",
            "pdf",
        ),
        (
            "Content-Type: text/plain; charset=nonsense",
            "attachment",
            "text/plain",
            "words",
        ),
        (
            "Content-Type: message/rfc822",
            "message.eml",
            "message/rfc822",
            inner,
        ),
    ] {
        let m = parse(&format!("From: a@example.org\r\n{header}\r\n\r\n{body}"));
        assert_eq!(content(&m), one(name, kind, body), "{header}");
        let says = if header.contains("nonsense") {
            "(part of this message could not be read and is attached as a file)"
        } else {
            "(no text body)"
        };
        assert!(matches!(&m.text, Some(s) if s.as_str() == says), "{header}");
    }
}

fn attached(message: &Value) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    message["attachments"]
        .as_array()
        .expect("list")
        .iter()
        .map(|a| (text(&a["content_type"]), text(&a["content_b64"])))
        .collect()
}

#[test]
fn a_file_inside_rich_text_is_sent() {
    // Apple Mail: the rich form of the text holds a file between two pieces of HTML.
    let raw = b"From: a@example.org\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
--a\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\nContent-Type: text/html\r\n\r\n<p>one</p>\r\n\
--m\r\nContent-Type: application/pdf; name=x.pdf\r\nContent-Disposition: inline; filename=x.pdf\r\n\
Content-Transfer-Encoding: base64\r\n\r\ncGRm\r\n\
--m\r\nContent-Type: text/html\r\n\r\n<p>two</p>\r\n--m--\r\n--a--\r\n";
    let m = rust(raw);
    assert_eq!(m["text"], "plain");
    assert_eq!(m["html"], "<p>one</p>");
    let kinds: Vec<String> = attached(&m).into_iter().map(|a| a.0).collect();
    assert_eq!(kinds, ["application/pdf", "text/html"]);
}

#[test]
fn another_form_of_the_same_text_is_not_a_file() {
    let raw = b"From: a@example.org\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
--a\r\nContent-Type: text/x-amp-html\r\n\r\n<html amp4email>\r\n\
--a\r\nContent-Type: text/html\r\n\r\n<p>one</p>\r\n--a--\r\n";
    assert_eq!(attached(&rust(raw)), []);
}

#[test]
fn a_delivery_report_keeps_every_recipient() {
    let status = "Reporting-MTA: dns; mx.example.org\r\n\r\nFinal-Recipient: rfc822; b@example.test\r\nStatus: 5.1.1\r\n";
    let raw = format!(
        "From: a@example.org\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=r\r\n\r\n\
--r\r\nContent-Type: text/plain\r\n\r\nfailed\r\n\
--r\r\nContent-Type: message/delivery-status\r\n\r\n{status}\r\n--r--\r\n"
    );
    let found = attached(&rust(raw.as_bytes()));
    let expected = cmlr::mime::decode::encode_base64(status.as_bytes());
    assert_eq!(found, [("message/delivery-status".to_string(), expected)]);
}

#[test]
fn neighbouring_encoded_words_may_split_a_character() {
    let raw = b"From: =?UTF-8?Q?J=C3?= =?UTF-8?Q?=B6rg?= Example <a@example.org>\r\n\
Subject: =?UTF-8?Q?Gr=C3?=\r\n =?UTF-8?Q?=BC=C3?=\r\n =?UTF-8?Q?=9Fe?= there =?ISO-8859-1?Q?=FC?=\r\n\r\nx\r\n";
    let m = rust(raw);
    assert_eq!(m["subject"], "Gr\u{fc}\u{df}e there \u{fc}");
    assert_eq!(m["from_name"], "J\u{f6}rg Example");
}

#[test]
fn charsets_under_the_names_mail_programs_write() {
    for (name, bytes, text) in [
        ("ks_c_5601-1987", &b"\xc7\xd1"[..], "\u{d55c}"),
        ("CP949", b"\xc7\xd1", "\u{d55c}"),
        ("cp932", b"\x82\xa0", "\u{3042}"),
        ("cp936", b"\xc4\xe3", "\u{4f60}"),
        ("cp950", b"\xa7\x41", "\u{4f60}"),
        ("iso_8859-2", b"\xb1", "\u{105}"),
    ] {
        let mut raw =
            format!("From: a@example.org\r\nContent-Type: text/plain; charset=\"{name}\"\r\n\r\n")
                .into_bytes();
        raw.extend_from_slice(bytes);
        assert_eq!(rust(&raw)["text"], text, "{name}");
    }
}

/// The expected texts are what Python's codecs give for the same bytes.
#[test]
fn charsets_that_need_a_table_of_their_own() {
    for (name, bytes, text) in [
        ("cp437", &b"a\x81\x9b\xe1"[..], "a\u{fc}\u{a2}\u{df}"),
        ("CP850", b"a\x81\x9b\xe1", "a\u{fc}\u{f8}\u{df}"),
        ("utf-7", b"Gr+APwA3w-e +- 1", "Gr\u{fc}\u{df}e + 1"),
        ("utf-7", b"+2D3eAA-!", "\u{1f600}!"),
        ("utf-32", b"\xff\xfe\0\0\xfc\0\0\0", "\u{fc}"),
        ("utf-32", b"\0\0\xfe\xff\0\0\0\xfc", "\u{fc}"),
        ("utf-32be", b"\0\0\0\xfc", "\u{fc}"),
        ("hz-gb-2312", b"a ~{Dc:C~} ~~ b", "a \u{4f60}\u{597d} ~ b"),
    ] {
        let mut raw =
            format!("From: a@example.org\r\nContent-Type: text/plain; charset=\"{name}\"\r\n\r\n")
                .into_bytes();
        raw.extend_from_slice(bytes);
        let message = rust(&raw);
        assert_eq!(message["text"], text, "{name}");
        assert_eq!(attached(&message), [], "{name}");
    }
}

/// A charset nothing here knows: the text goes along as a file, and the body does not say there was none.
#[test]
fn an_unknown_charset_is_sent_as_a_file() {
    let raw =
        b"From: a@example.org\r\nContent-Type: text/plain; charset=x-none-such\r\n\r\nwords\r\n";
    let message = rust(raw);
    assert_eq!(attached(&message).len(), 1);
    assert_eq!(
        message["text"],
        "(part of this message could not be read and is attached as a file)"
    );
}

/// A sender written oddly is still a sender where Python reads one, and none where it does not.
#[test]
fn an_oddly_written_sender_is_read_as_python_reads_it() {
    for (value, name, addr) in [
        ("j..d@example.org", "", "j..d@example.org"),
        ("J <j.@example.org>", "J", "j.@example.org"),
        ("john doe@example.org", "", "\"john doe\"@example.org"),
        ("J <j@example.org> (c", "J", "j@example.org"),
        ("j@example.org (c (d", "", "j@example.org"),
        // Only a comment says nothing: the envelope sender stands in, as without the header.
        ("(c j@example.org", "", "env@example.org"),
        ("J <j@example.org> \"c", "", ""),
        ("j@example org", "", ""),
        ("j@example..org", "", ""),
    ] {
        let raw = format!("From: {value}\r\n\r\nbody\r\n");
        let m = parse_message(raw.as_bytes(), "env@example.org", &["r@example.net".into()]);
        assert_eq!((&*m.from_name, &*m.from_email), (name, addr), "{value}");
    }
}

/// Every To and Cc field is read, the case of an address does not count, and what cannot be read hides its
/// recipients without losing them.
#[test]
fn hidden_recipients_are_not_shown() {
    let shown_to = |headers: &str, rcpts: &[&str]| {
        let raw = format!("From: a@example.org\r\n{headers}\r\nbody\r\n");
        let rcpts: Vec<String> = rcpts.iter().map(|r| r.to_string()).collect();
        let m = parse_message(raw.as_bytes(), "env@example.org", &rcpts);
        [m.to, m.cc, m.bcc].map(|list| list.join(" "))
    };
    let (r, s, t) = ("r@example.net", "s@example.net", "t@example.net");
    for (headers, rcpts, expected) in [
        ("To: r@example.net\r\n", &[r, s][..], [r, "", s]),
        (
            "To: x@example.org\r\nCc: R@Example.net\r\n",
            &[r, s],
            [r, "", s],
        ),
        (
            "To: r@example.net\r\nTo: s@example.net\r\n",
            &[r, s, t],
            ["r@example.net s@example.net", "", t],
        ),
        (
            "To: r@example.net\r\nCc: s@example.net\r\ncc: t@example.net\r\n",
            &[r, s, t],
            [r, "s@example.net t@example.net", ""],
        ),
        // With every recipient hidden Python shows one of them, or the sender; better, nobody is shown.
        ("", &[r], ["", "", r]),
        ("", &[r, s], ["", "", "r@example.net s@example.net"]),
        (
            "",
            &["A@example.org", r],
            ["", "", "A@example.org r@example.net"],
        ),
        (
            "To: <<<\r\n",
            &[r, s],
            ["", "", "r@example.net s@example.net"],
        ),
    ] {
        assert_eq!(
            shown_to(headers, rcpts),
            expected.map(String::from),
            "{headers:?} {rcpts:?}"
        );
    }
}

/// The processor time of the calling thread, which a loaded machine does not stretch.
fn processor_time() -> std::time::Duration {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
        .expect("a clock every Linux has")
        .into()
}

/// A header is read in time that grows with its length, not with the square of it.
#[test]
fn a_long_header_costs_its_length() {
    const SIZE: usize = 1 << 20;
    for piece in [
        ",",
        "<",
        "(",
        "\"a\",",
        "a@b,",
        "=?",
        "=?a?q?x ",
        "=?aaaaaaa ",
        "a=?x?q?y?=",
        "<a@b> ",
        " ",
        ";a=b",
    ] {
        let long = piece.repeat(SIZE / piece.len());
        let raw = format!(
            "From: a@example.org\r\nTo: {long}\r\nCc: {long}\r\nReply-To: {long}\r\nSubject: {long}\r\n\
References: {long}\r\nContent-Type: text/plain; {long}\r\n\r\nbody\r\n"
        );
        let started = processor_time();
        let _ = parse_message(raw.as_bytes(), "env@example.org", &["r@example.net".into()]);
        // Seven megabytes of header, in a build without optimization.
        let took = processor_time() - started;
        assert!(took.as_secs() < 8, "{piece:?}: {took:?}");
    }
}

#[test]
fn a_megabyte_of_commas_takes_under_a_second() {
    let raw = format!(
        "From: a@example.org\r\nTo: {}\r\n\r\nbody\r\n",
        ",".repeat(1 << 20)
    );
    let started = processor_time();
    let message = parse_message(raw.as_bytes(), "env@example.org", &["r@example.net".into()]);
    let took = processor_time() - started;
    assert_eq!(message.bcc, ["r@example.net"]);
    assert!(took.as_millis() < 1000, "{took:?}");
}

/// An attached original does not tell the recipients who else got the message.
#[test]
fn an_attached_original_names_no_hidden_recipient() {
    // Not split by the boundary it names, so it goes along whole.
    let head = "From: a@example.org\r\nTo: b@example.net\r\nCc: c@example.net\r\n";
    let rest = "X-Bcc: kept\r\nContent-Type: multipart/mixed; boundary=gone\r\n";
    let body = "\r\nBcc: in the text\r\nwords\r\n";
    let hidden = "Bcc: h1@example.net,\r\n h2@example.net\r\nresent-BCC : h3@example.net\r\n\th4@example.net\r\n";
    let stray = "BCC: h5@example.net,\rh6@example.net\r\n";
    // Behind Content-Type: a line the parser takes for no header ends the headers for it, not for the file.
    for (before, end) in [
        (format!("{head}{rest}{hidden}{stray}"), "\r\n"),
        (format!("{head}{rest}{stray}{hidden}"), "\n"),
        // A stray CR that looks like an empty line ends nothing.
        (format!("{head}{rest}X-Note: x\r\r\n{hidden}"), "\r\n"),
    ] {
        let message = format!("{before}{body}").replace("\r\n", end);
        let m = parse_message(
            message.as_bytes(),
            "a@example.org",
            &["b@example.net".into()],
        );
        let [whole] = &m.attachments[..] else {
            panic!("{:?}", m.text);
        };
        let stored = String::from_utf8_lossy(&whole.data).into_owned();
        let expected = message
            .replace(&hidden.replace("\r\n", end), "")
            .replace(&stray.replace("\r\n", end), "");
        assert_eq!(stored, expected);
        assert!(!stored.contains("@example.net,"), "{stored:?}");
    }
    // Lines that end at a bare CR throughout.
    let message = format!("{head}{rest}{hidden}{body}").replace("\r\n", "\r");
    let m = parse_message(
        message.as_bytes(),
        "a@example.org",
        &["b@example.net".into()],
    );
    let stored = String::from_utf8_lossy(&m.attachments[0].data).into_owned();
    assert_eq!(stored, message.replace(&hidden.replace("\r\n", "\r"), ""));
}

/// A mail with a subject and nothing else is an ordinary one and has to be taken by a provider.
#[test]
fn an_empty_body_is_sent_as_a_line_break() {
    for header in ["", "Content-Type: text/html\r\n"] {
        let message = format!("From: a@example.org\r\nSubject: only this\r\n{header}\r\n");
        let m = parse_message(
            message.as_bytes(),
            "a@example.org",
            &["b@example.net".into()],
        );
        let text = m.text.as_ref().map(|t| t.as_str());
        assert_eq!((text, &m.html), (Some("\r\n"), &None), "{header}");
        assert!(m.attachments.is_empty());
    }
}
