//! A message as the providers need it: the port of `parse_message`.

use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;

use super::header;
use super::tree::{Part, parse};

/// A body as Python holds it: text, or the bytes of a part that is not text (which no provider request can carry).
#[derive(Debug, PartialEq)]
pub enum Text {
    Str(Arc<String>),
    Bytes(Vec<u8>),
}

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
    pub text: Option<Text>,
    pub html: Option<Text>,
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
/// Content-ID. Only another form of a text that is sent, and a part with nothing in it, stay behind.
fn keep_rest(part: &Part, taken: &mut Taken, out: &mut Vec<Attachment>) {
    if taken.contains(&id(part)) {
        return;
    }
    if part.maintype() != "multipart" || !part.is_multipart() {
        if !part.payload().trim_ascii().is_empty() || part.maintype() == "message" {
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
        if !(forms && child.maintype() == "text" && !child.is_attachment()) {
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

fn no_body() -> Text {
    Text::Str(Arc::new("(no text body)".into()))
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
/// its recipients stay hidden.
fn named(msg: &Part, field: &str) -> HashSet<String> {
    msg.header_all(field)
        .filter_map(|value| header::addresses(&value))
        .flatten()
        .map(|a| a.addr.to_lowercase())
        .collect()
}

/// Splits the envelope recipients into to, cc and bcc: only an address the message itself shows in To or Cc may be
/// shown, every other one is hidden.
fn visibility(msg: &Part, rcpts: &[String], sender: &str) -> [Vec<String>; 3] {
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
    if to.is_empty() {
        // Every provider wants a to.
        if !cc.is_empty() {
            to = std::mem::take(&mut cc);
        } else if bcc.len() == 1 {
            to = std::mem::take(&mut bcc);
        } else if !bcc.is_empty() {
            // Several hidden recipients must not see each other: the mail is addressed to its sender.
            to = vec![sender.to_string()];
            let sender = sender.to_lowercase();
            bcc.retain(|r| r.to_lowercase() != sender);
        }
    }
    [to, cc, bcc]
}

/// Recipients come from the SMTP envelope (it includes Bcc), everything else from the message. The error is what
/// makes the bridge defer the message.
pub fn parse_message(raw: &[u8], mail_from: &str, rcpt_tos: &[String]) -> Result<Message, String> {
    let msg = parse(raw)?;

    let from = msg
        .header("from")
        .filter(|v| !header::says_nothing(v) && !header::unstructured(v).is_empty());
    let from = from.unwrap_or_else(|| mail_from.to_string());
    let (from_name, from_email) = match header::addresses(&from) {
        Some(mut list) if list.len() == 1 => {
            let a = list.remove(0);
            (a.name, a.addr)
        }
        _ => (String::new(), String::new()),
    };
    let reply_to = msg
        .header("reply-to")
        .and_then(|v| header::addresses(&v))
        .and_then(|list| list.into_iter().map(|a| a.addr).find(|a| !a.is_empty()));

    // A body that cannot be decoded is no body, and stays where the walk below finds it.
    let mut bodies: Vec<&Part> = Vec::new();
    let mut undecoded = false;
    let mut body = |wanted: &str| {
        let mut found = None;
        find_body(&msg, wanted, &mut found);
        let part = found?;
        match content(part) {
            Ok(Content::Text(text)) => {
                bodies.push(part);
                Some(Text::Str(text.into()))
            }
            // A character set that is not known: the part goes along as a file.
            Err(_) => {
                undecoded = true;
                None
            }
            _ => None,
        }
    };
    let mut text = body("plain");
    let html = body("html");

    let mut taken = Taken::new();
    let (calendar, inlines) = calendar_and_inline(&msg, &bodies, &mut taken);
    taken.extend(bodies.iter().map(|&b| id(b)));

    let mut attachments = Vec::new();
    for part in attachments_of(&msg) {
        if taken.contains(&id(part)) {
            continue;
        }
        keep(part, &mut taken, &mut attachments);
    }
    if msg.is_multipart() && msg.maintype() == "multipart" {
        keep_rest(&msg, &mut taken, &mut attachments);
    }

    let empty = |t: &Option<Text>| t.is_none() || matches!(t, Some(Text::Str(s)) if s.is_empty());
    if empty(&text) && empty(&html) {
        // A provider refuses an empty body.
        let carried = taken.contains(&id(&msg));
        let none = if undecoded {
            || Text::Str(Arc::new("(the text is attached as a file)".into()))
        } else {
            no_body
        };
        text = Some(match (msg.maintype().as_str(), content(&msg)) {
            ("multipart", _) => none(),
            ("message", _) => {
                let source = msg.source().into_owned();
                attach(&msg, "message.eml", source, &mut attachments);
                none()
            }
            (_, Ok(Content::Text(text))) => Text::Str(text.into()),
            // Not text: it goes along as a file, and the body says there is none.
            _ => {
                if !carried {
                    keep(&msg, &mut taken, &mut attachments);
                }
                none()
            }
        });
    }

    let mut seen = HashSet::new();
    let rcpts: Vec<String> = rcpt_tos
        .iter()
        .filter(|r| seen.insert(r.as_str()))
        .cloned()
        .collect();
    let [to, cc, bcc] = visibility(&msg, &rcpts, &from_email);
    let first = |name: &str| {
        msg_ids(msg.header(name))
            .into_iter()
            .next()
            .unwrap_or_default()
    };
    let present = |t: Option<Text>| match t {
        Some(Text::Str(s)) if s.is_empty() => None,
        Some(Text::Bytes(b)) if b.is_empty() => None,
        other => other,
    };
    Ok(Message {
        from_email,
        from_name,
        rcpts,
        to,
        cc,
        bcc,
        reply_to,
        subject: msg
            .header("subject")
            .map(|v| header::unstructured(&v))
            .unwrap_or_default(),
        text: present(text),
        html: present(html),
        attachments,
        calendar,
        inlines,
        message_id: first("message-id"),
        in_reply_to: first("in-reply-to"),
        references: msg_ids(msg.header("references")),
    })
}
