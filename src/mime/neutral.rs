//! A message as the providers need it: the port of `parse_message`.
//!
//! A little over 600 lines because one rule runs through all of it: which part of a message ends up where, so that
//! none is left out.

use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;

use super::header;
use super::tree::{Part, head_only, parse};
use crate::address::sendable;

#[derive(Debug, PartialEq)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    /// Decoded; encoded only as it is sent.
    pub data: Bytes,
}

#[derive(Debug, PartialEq)]
pub struct Calendar {
    pub filename: String,
    pub content_type: String,
    pub method: String,
    /// Decoded; encoded only as it is sent.
    pub data: Bytes,
}

#[derive(Debug, PartialEq)]
pub struct Inline {
    pub filename: String,
    pub content_type: String,
    pub content_id: String,
    /// Decoded; encoded only as it is sent.
    pub data: Bytes,
}

macro_rules! encoded {
    ($($part:ty),*) => {$(
        impl $part {
            pub fn content_b64(&self) -> String {
                super::decode::encode_base64(&self.data)
            }
        }
    )*};
}
encoded!(Attachment, Calendar, Inline);

#[derive(Debug)]
pub struct Message {
    pub from_email: String,
    pub from_name: String,
    pub rcpts: Vec<String>,
    /// The same recipients as a provider is to show them; only `bcc` is hidden from the others.
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    /// None only when there is an `html`.
    pub text: Option<Arc<String>>,
    pub html: Option<Arc<String>>,
    pub attachments: Vec<Attachment>,
    pub calendar: Vec<Calendar>,
    pub inlines: Vec<Inline>,
    pub message_id: String,
    pub in_reply_to: String,
    pub references: Vec<String>,
}

/// The parts already placed, by where they are in the tree.
type Taken = HashSet<usize>;

fn id(part: &Part) -> usize {
    std::ptr::from_ref(part).addr()
}

enum Content {
    Text(String),
    Bytes(Vec<u8>),
}

/// `part.get_content()`: the errors are the ones Python raises.
fn content(part: &Part) -> Result<Content, String> {
    let ctype = part.content_type();
    match part.maintype().as_str() {
        "text" => {
            let charset = part
                .param("content-type", "charset")
                .map_or_else(|| "ASCII".to_string(), |p| p.collapse());
            super::decode::charset(&charset, &part.payload())
                .map(Content::Text)
                .ok_or_else(|| format!("unknown encoding: {charset}"))
        }
        "audio" | "image" | "video" | "application" => {
            Ok(Content::Bytes(part.payload().into_owned()))
        }
        "message" if ctype == "message/rfc822" || ctype == "message/external-body" => {
            Err("a bytes-like object is required, not 'EmailMessage'".into())
        }
        // A delivery report has a block of fields per recipient; all of them go along, as they were written.
        "message" => Ok(Content::Bytes(part.source().into_owned())),
        _ => Err(format!("'{ctype}'")),
    }
}

/// Adds a part to the attachments. A part that cannot be read as what it says it is still goes along, as it was
/// written: an enclosed message as a message, a group of parts one by one, anything else as its bytes.
fn keep(part: &Part, taken: &mut Taken, out: &mut Vec<Attachment>) {
    if !taken.insert(id(part)) {
        return;
    }
    let (name, payload) = match content(part) {
        Ok(Content::Text(text)) => ("attachment", text.into_bytes().into()),
        Ok(Content::Bytes(bytes)) => ("attachment", bytes.into()),
        Err(_) if part.maintype() == "message" => ("message.eml", part.source()),
        Err(_) if part.is_multipart() => {
            for child in part.parts() {
                keep(child, taken, out);
            }
            return;
        }
        Err(_) => ("attachment", part.payload()),
    };
    attach(part, name, payload.into_owned(), out);
}

/// The parts no rule has placed, wherever they are nested: a file inside rich text, a second text, a picture without a
/// Content-ID. Only another form of a text that is sent, and a nameless part with nothing in it, stay behind.
fn keep_rest(part: &Part, taken: &mut Taken, out: &mut Vec<Attachment>) {
    if taken.contains(&id(part)) {
        return;
    }
    if part.maintype() != "multipart" || !part.is_multipart() {
        // A file someone named or attached is one, however empty.
        if !part.payload().trim_ascii().is_empty()
            || part.maintype() == "message"
            || part.is_attachment()
            || part.filename().is_some_and(|name| !name.is_empty())
        {
            keep(part, taken, out);
        }
        return;
    }
    let forms = part.content_type() == "multipart/alternative"
        && part.parts().iter().any(|p| {
            let mut inside = Vec::new();
            p.walk(&mut inside);
            inside
                .iter()
                .any(|i| i.maintype() == "text" && taken.contains(&id(i)))
        });
    for child in part.parts() {
        // A form that cannot be read is not the same text over again.
        if !(forms && child.maintype() == "text" && !child.is_attachment() && !unreadable(child)) {
            keep_rest(child, taken, out);
        }
    }
}

fn attach(part: &Part, name: &str, payload: Vec<u8>, out: &mut Vec<Attachment>) {
    out.push(Attachment {
        filename: part
            .filename()
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| name.into()),
        content_type: part.content_type(),
        data: payload.into(),
    });
}

fn find_body<'a, 'r>(part: &'a Part<'r>, wanted: &str, out: &mut Option<&'a Part<'r>>) {
    if out.is_some() || part.is_attachment() {
        return;
    }
    let ctype = part.content_type();
    let (maintype, subtype) = ctype.split_once('/').unwrap_or((&ctype, ""));
    if maintype == "text" {
        if subtype == wanted {
            *out = Some(part);
        }
        return;
    }
    if maintype != "multipart" || !part.is_multipart() {
        return;
    }
    if subtype != "related" {
        for sub in part.parts() {
            find_body(sub, wanted, out);
        }
        return;
    }
    let start = part.param("content-type", "start").map(|p| p.collapse());
    let candidate = start
        .filter(|s| !s.is_empty())
        .and_then(|start| {
            part.parts().iter().find(|p| {
                p.header("content-id").as_deref().map(header::unstructured) == Some(start.clone())
            })
        })
        .or_else(|| part.parts().first());
    if let Some(candidate) = candidate {
        find_body(candidate, wanted, out);
    }
}

fn attachments_of<'a, 'r>(msg: &'a Part<'r>) -> Vec<&'a Part<'r>> {
    let ctype = msg.content_type();
    let (maintype, subtype) = ctype.split_once('/').unwrap_or((&ctype, ""));
    if maintype != "multipart" || subtype == "alternative" || !msg.is_multipart() {
        return Vec::new();
    }
    let parts = msg.parts();
    if subtype == "related" {
        let start = msg.param("content-type", "start").map(|p| p.collapse());
        if let Some(start) = start.filter(|s| !s.is_empty()) {
            let is_start = |p: &Part| {
                p.header("content-id").as_deref().map(header::unstructured) == Some(start.clone())
            };
            if parts.iter().any(is_start) {
                return parts.iter().filter(|p| !is_start(p)).collect();
            }
        }
        return parts.iter().skip(1).collect();
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for part in parts {
        let ctype = part.content_type();
        let body_type = matches!(
            ctype.as_str(),
            "text/plain" | "text/html" | "multipart/related" | "multipart/alternative"
        );
        let subtype = ctype.split_once('/').map_or("", |s| s.1).to_string();
        if body_type && !part.is_attachment() && !seen.contains(&subtype) {
            seen.push(subtype);
            continue;
        }
        out.push(part);
    }
    out
}

/// A provider refuses an empty body: what a message without any text gets.
const NO_TEXT: &str = "(no text body)";
/// What a message whose text is empty gets: every provider's documentation wants something in the body, and a mail with
/// a subject alone must not bounce.
const EMPTY_TEXT: &str = "\r\n";
/// Said in the body whenever a part goes along as a file because it could not be read.
const PART_UNREAD: &str = "(part of this message could not be read and is attached as a file)";
/// Said when nothing could be taken apart and the message goes along whole.
const ALL_UNREAD: &str = "(this message could not be read and is attached as it arrived)";

/// The message as it came in, for what cannot be taken apart: nothing is lost that way.
fn original(raw: &[u8]) -> Attachment {
    Attachment {
        filename: "original-message.eml".into(),
        content_type: "message/rfc822".into(),
        data: without_hidden(raw).into(),
    }
}

/// The message without the header lines that name hidden recipients: everybody who gets it reads an attached original.
/// A line ends at any CR or LF, as the reader of the file may take it; the header section ends only at an empty line
/// that every program takes for one, so that a stray CR does not end the search early.
fn without_hidden(raw: &[u8]) -> Vec<u8> {
    let has_lf = raw.contains(&b'\n');
    let empty_first = raw.starts_with(b"\n") || raw.starts_with(b"\r\n");
    let end = (!empty_first)
        .then(|| {
            (0..raw.len()).find(|&at| match &raw[at..] {
                [b'\n', b'\n', ..] | [b'\n', b'\r', b'\n', ..] => true,
                [b'\r', b'\r', ..] => !has_lf,
                _ => false,
            })
        })
        .map_or(0, |found| found.map_or(raw.len(), |at| at + 1));
    let (head, body) = raw.split_at(end);
    let mut out = Vec::with_capacity(raw.len());
    let mut hidden = false;
    for line in head.split_inclusive(|b| matches!(b, b'\r' | b'\n')) {
        // Only a line that is a header of its own ends a hidden one: not a folded line, not the LF of a CRLF, and not
        // what a stray CR cuts off an address list.
        if !matches!(line.first(), Some(b' ' | b'\t'))
            && let Some(colon) = line.iter().position(|&b| b == b':')
        {
            let name = line[..colon].trim_ascii_end();
            hidden = name.eq_ignore_ascii_case(b"bcc") || name.eq_ignore_ascii_case(b"resent-bcc");
        }
        if !hidden {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(body);
    out
}

/// A multipart that was not split: without a boundary, or with one that never comes.
fn unsplit(part: &Part) -> bool {
    part.maintype() == "multipart"
        && !part.is_multipart()
        && !part.payload().trim_ascii().is_empty()
}

/// The parts of this message, without those inside a forwarded one.
fn own_parts<'b, 'a>(part: &'b Part<'a>, out: &mut Vec<&'b Part<'a>>) {
    out.push(part);
    if part.maintype() == "multipart" && part.is_multipart() {
        for child in part.parts() {
            own_parts(child, out);
        }
    }
}

/// A text in a character set that is not known.
fn unreadable(part: &Part) -> bool {
    part.maintype() == "text"
        && part.content_type() != "text/calendar"
        && !part.is_attachment()
        && part
            .param("content-type", "charset")
            .is_some_and(|p| super::decode::charset(&p.collapse(), b"a").is_none())
}

/// Puts the line under the text, or under the HTML when there is no text.
fn say(text: &mut Option<Arc<String>>, html: &mut Option<Arc<String>>, line: &str) {
    match (text.as_mut(), html.as_mut()) {
        (Some(body), _) if !body.is_empty() => {
            let body = Arc::make_mut(body);
            body.push_str("\r\n\r\n");
            body.push_str(line);
        }
        (_, Some(body)) if !body.is_empty() => {
            let body = Arc::make_mut(body);
            body.push_str("<p>");
            body.push_str(line);
            body.push_str("</p>");
        }
        _ => *text = Some(Arc::new(line.into())),
    }
}

/// A header value goes into another header: no line break or other control character may go with it.
fn one_line(text: String) -> String {
    let bad = |c: char| c.is_control() && c != '\t';
    if text.contains(bad) {
        text.replace(bad, " ")
    } else {
        text
    }
}

fn ical_method(payload: &[u8]) -> Option<String> {
    payload.split(|&b| b == b'\n').find_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let method = line.strip_prefix(b"METHOD:")?;
        (!method.is_empty() && method.iter().all(|b| b.is_ascii_alphabetic() || *b == b'-'))
            .then(|| String::from_utf8_lossy(method).into_owned())
    })
}

fn calendar_and_inline<'a, 'r>(
    msg: &'a Part<'r>,
    bodies: &[&Part],
    taken: &mut Taken,
) -> (Vec<Calendar>, Vec<Inline>) {
    let (mut calendar, mut inlines) = (Vec::new(), Vec::new());
    let mut all = Vec::new();
    msg.walk(&mut all);
    for part in all {
        if part.is_multipart() || bodies.iter().any(|b| std::ptr::eq(*b, part)) {
            continue;
        }
        if part.is_attachment() {
            continue;
        }
        let mut payload = part.payload().into_owned();
        let ctype = part.content_type();
        if ctype == "text/calendar" {
            let mut method = part
                .param("content-type", "method")
                .map_or_else(String::new, |p| p.collapse().trim().to_string());
            if method.is_empty() {
                method = ical_method(&payload).unwrap_or_default();
            }
            // The line break before a boundary belongs to the boundary; iCalendar needs its last CRLF.
            if !payload.is_empty() && !payload.ends_with(b"\n") {
                payload.extend_from_slice(b"\r\n");
            }
            let charset = part.charset().filter(|c| !c.is_empty());
            let mut full = format!(
                "text/calendar; charset={}",
                charset.as_deref().unwrap_or("utf-8")
            );
            if !method.is_empty() {
                full.push_str("; method=");
                full.push_str(&method.to_uppercase());
            }
            calendar.push(Calendar {
                filename: part
                    .filename()
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| "invite.ics".into()),
                content_type: full,
                method: method.to_uppercase(),
                data: payload.into(),
            });
            taken.insert(id(part));
            continue;
        }
        let cid = part
            .header("content-id")
            .map(|v| header::unstructured(&v))
            .unwrap_or_default();
        let cid = cid.trim().trim_matches(['<', '>']).trim().to_string();
        if !cid.is_empty() {
            inlines.push(Inline {
                filename: part
                    .filename()
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| cid.clone()),
                content_type: ctype,
                content_id: cid,
                data: payload.into(),
            });
            taken.insert(id(part));
        }
    }
    (calendar, inlines)
}

/// The msg-ids in a header value, in order, without duplicates.
fn msg_ids(value: Option<String>) -> Vec<String> {
    let value = header::unstructured(&value.unwrap_or_default());
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = value.as_str();
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let end = after.find(|c: char| c == '<' || c == '>' || c.is_whitespace());
        match end {
            Some(end) if end > 0 && after[end..].starts_with('>') => {
                let id = format!("<{}>", &after[..end]);
                if seen.insert(id.clone()) {
                    out.push(id);
                }
                rest = &after[end + 1..];
            }
            // A last id that lost its ">" is completed.
            None if after
                .split_once('@')
                .is_some_and(|(_, domain)| !domain.is_empty()) =>
            {
                let id = format!("<{after}>");
                if seen.insert(id.clone()) {
                    out.push(id);
                }
                break;
            }
            _ => rest = after,
        }
    }
    out
}

/// The addresses written in every field of that name, in lower case. A field that cannot be read names nobody, so
/// its recipients stay hidden; so does an address that is only somebody's name (`"a@b.test", c@d.test`).
fn named(msg: &Part, field: &str) -> HashSet<String> {
    msg.header_all(field)
        .filter_map(|value| header::addresses(&value))
        .flatten()
        .filter(|a| a.spec)
        .map(|a| a.addr.to_lowercase())
        .collect()
}

/// Splits the envelope recipients into to, cc and bcc: only an address the message itself shows in To or Cc may be
/// shown, every other one is hidden. No address is ever added that the envelope does not have; `to` and `cc` are both
/// empty when all are hidden.
fn visibility(msg: &Part, rcpts: &[String]) -> [Vec<String>; 3] {
    let (in_to, in_cc) = (named(msg, "to"), named(msg, "cc"));
    let (mut to, mut cc, mut bcc) = (Vec::new(), Vec::new(), Vec::new());
    for rcpt in rcpts {
        let key = rcpt.to_lowercase();
        if in_to.contains(&key) {
            to.push(rcpt.clone());
        } else if in_cc.contains(&key) {
            cc.push(rcpt.clone());
        } else {
            bcc.push(rcpt.clone());
        }
    }
    // Every provider wants a to.
    if to.is_empty() {
        to = std::mem::take(&mut cc);
    }
    [to, cc, bcc]
}

/// Recipients come from the SMTP envelope (it includes Bcc), everything else from the message. A message that cannot
/// be taken apart keeps its headers and goes along whole, as a file.
pub fn parse_message(raw: &[u8], mail_from: &str, rcpt_tos: &[String]) -> Message {
    let (msg, mut whole) = match parse(raw) {
        Ok(msg) => (msg, false),
        // Nested too deeply, or more parts or header lines than are worked through.
        Err(_) => (head_only(raw), true),
    };
    whole |= unsplit(&msg);

    let from = msg
        .header("from")
        .filter(|v| !header::says_nothing(v) && !header::unstructured(v).is_empty());
    let from = from.unwrap_or_else(|| mail_from.to_string());
    // One mailbox, written as an address: anything else leaves no sender, and the message is refused.
    let (from_name, from_email) = match header::addresses(&from) {
        Some(mut list) if list.len() == 1 => {
            let a = list.remove(0);
            let address = if a.spec && sendable(&a.addr) {
                a.addr
            } else {
                String::new()
            };
            (one_line(a.name), address)
        }
        _ => (String::new(), String::new()),
    };
    let reply_to = msg
        .header("reply-to")
        .and_then(|v| header::addresses(&v))
        .and_then(|list| list.into_iter().find(|a| a.spec && sendable(&a.addr)))
        .map(|a| a.addr);

    let mut all = Vec::new();
    msg.walk(&mut all);
    // A multipart inside that was not split, a text in a character set that is not known: it goes along as a file, and
    // the body says so. An empty one has nothing to attach, and what is inside a forwarded message goes along with it.
    let mut own = Vec::new();
    own_parts(&msg, &mut own);
    let part_unread = own
        .iter()
        .any(|part| unsplit(part) || (unreadable(part) && !part.payload().trim_ascii().is_empty()));

    let mut taken = Taken::new();
    let (mut text, mut html, mut calendar, mut inlines) = (None, None, Vec::new(), Vec::new());
    let mut attachments = Vec::new();
    if !whole {
        // A body that cannot be decoded is no body, and stays where the walk below finds it.
        let mut bodies: Vec<&Part> = Vec::new();
        let mut body = |wanted: &str| {
            let mut found = None;
            find_body(&msg, wanted, &mut found);
            let part = found?;
            match content(part) {
                Ok(Content::Text(text)) => {
                    bodies.push(part);
                    Some(Arc::new(text))
                }
                _ => None,
            }
        };
        text = body("plain");
        html = body("html");

        (calendar, inlines) = calendar_and_inline(&msg, &bodies, &mut taken);
        taken.extend(bodies.iter().map(|&b| id(b)));
        for part in attachments_of(&msg) {
            if !taken.contains(&id(part)) {
                keep(part, &mut taken, &mut attachments);
            }
        }
        if msg.is_multipart() && msg.maintype() == "multipart" {
            keep_rest(&msg, &mut taken, &mut attachments);
        }
    }

    let empty = |t: &Option<Arc<String>>| t.as_ref().is_none_or(|s| s.is_empty());
    // A message of one text may be an empty one, and is sent so.
    let mut as_written = false;
    // A message that is not text at all goes along as a file, and the body says there is none.
    if !whole && empty(&text) && empty(&html) && msg.maintype() != "multipart" {
        match content(&msg) {
            _ if msg.maintype() == "message" => {
                let source = msg.source().into_owned();
                attach(&msg, "message.eml", source, &mut attachments);
            }
            Ok(Content::Text(decoded)) => {
                as_written = true;
                text = Some(Arc::new(decoded));
            }
            _ => {
                if !taken.contains(&id(&msg)) {
                    keep(&msg, &mut taken, &mut attachments);
                }
            }
        }
    }
    // Never a sentence standing alone for content: when nothing at all was placed but something is there, all of it
    // goes along.
    let nothing = empty(&text)
        && empty(&html)
        && attachments.is_empty()
        && calendar.is_empty()
        && inlines.is_empty();
    whole |= nothing && all.iter().any(|p| !p.payload().trim_ascii().is_empty());
    if whole {
        // The parts already placed are in it too: once is enough for the provider's size limit.
        attachments = vec![original(raw)];
        calendar.clear();
        inlines.clear();
        say(&mut text, &mut html, ALL_UNREAD);
    } else if part_unread {
        say(&mut text, &mut html, PART_UNREAD);
    } else if empty(&text) && empty(&html) {
        let stands_for_it = if as_written { EMPTY_TEXT } else { NO_TEXT };
        text = Some(Arc::new(stands_for_it.into()));
    }

    let mut seen = HashSet::new();
    let rcpts: Vec<String> = rcpt_tos
        .iter()
        .filter(|r| seen.insert(r.as_str()))
        .cloned()
        .collect();
    let [to, cc, bcc] = visibility(&msg, &rcpts);
    let first = |name: &str| {
        msg_ids(msg.header(name))
            .into_iter()
            .next()
            .unwrap_or_default()
    };
    Message {
        from_email,
        from_name,
        rcpts,
        to,
        cc,
        bcc,
        reply_to,
        subject: msg
            .header("subject")
            .map(|v| one_line(header::unstructured(&v)))
            .unwrap_or_default(),
        text: text.filter(|t| !t.is_empty()),
        html: html.filter(|t| !t.is_empty()),
        attachments,
        calendar,
        inlines,
        message_id: first("message-id"),
        in_reply_to: first("in-reply-to"),
        references: msg_ids(msg.header("references")),
    }
}
