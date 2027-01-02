//! The part tree, after `email.feedparser`.

use std::borrow::Cow;

use super::header;

/// Payloads are slices of the message they were parsed from, so that the tree holds no second copy of it.
pub enum Body<'a> {
    Leaf(&'a [u8]),
    Multi(Vec<Part<'a>>),
}

pub struct Part<'a> {
    headers: Headers,
    digest_child: bool,
    /// The enclosed message of a `message/*` part, as it was written.
    source: &'a [u8],
    pub body: Body<'a>,
}

impl<'a> Part<'a> {
    /// The first header of that name, unfolded as Python unfolds it, or None.
    pub fn header(&self, name: &str) -> Option<String> {
        self.header_all(name).next()
    }

    /// Every header of that name, in order, unfolded.
    pub fn header_all(&self, name: &str) -> impl Iterator<Item = String> {
        self.headers
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
            .map(|(_, value)| {
                let unfolded: Vec<u8> = value
                    .iter()
                    .copied()
                    .filter(|b| !matches!(b, b'\r' | b'\n'))
                    .collect();
                String::from_utf8_lossy(&unfolded).into_owned()
            })
    }

    pub fn headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.headers
            .iter()
            .map(|(n, v)| (n.as_slice(), v.as_slice()))
    }

    pub fn content_type(&self) -> String {
        let Some(value) = self.header("content-type") else {
            return if self.digest_child {
                "message/rfc822".into()
            } else {
                "text/plain".into()
            };
        };
        let ctype = header::main_value(&value);
        if ctype.matches('/').count() != 1 {
            "text/plain".into()
        } else {
            ctype
        }
    }

    pub fn maintype(&self) -> String {
        let ctype = self.content_type();
        ctype.split('/').next().unwrap_or("").to_string()
    }

    pub fn disposition(&self) -> Option<String> {
        self.header("content-disposition")
            .map(|v| header::main_value(&v))
    }

    pub fn is_attachment(&self) -> bool {
        self.disposition().as_deref() == Some("attachment")
    }

    pub fn is_multipart(&self) -> bool {
        matches!(self.body, Body::Multi(_))
    }

    pub fn parts(&self) -> &[Part<'a>] {
        match &self.body {
            Body::Multi(parts) => parts,
            Body::Leaf(_) => &[],
        }
    }

    pub fn param(&self, header_name: &str, param: &str) -> Option<header::Param> {
        header::param(&self.header(header_name)?, param)
    }

    pub fn filename(&self) -> Option<String> {
        let found = self
            .param("content-disposition", "filename")
            .or_else(|| self.param("content-type", "name"))?;
        Some(found.collapse().trim().to_string())
    }

    pub fn charset(&self) -> Option<String> {
        let value = self.param("content-type", "charset")?.collapse();
        value.is_ascii().then(|| value.to_ascii_lowercase())
    }

    /// The part and everything below it, depth first.
    pub fn walk<'b>(&'b self, out: &mut Vec<&'b Part<'a>>) {
        out.push(self);
        for part in self.parts() {
            part.walk(out);
        }
    }

    fn transfer_encoding(&self) -> String {
        self.header("content-transfer-encoding")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    }

    /// The enclosed message of a `message/*` part, decoded.
    pub fn source(&self) -> Cow<'a, [u8]> {
        super::decode::transfer(&self.transfer_encoding(), self.source)
    }

    /// The decoded payload of a leaf.
    pub fn payload(&self) -> Cow<'a, [u8]> {
        let Body::Leaf(raw) = self.body else {
            return Cow::Borrowed(&[]);
        };
        super::decode::transfer(&self.transfer_encoding(), raw)
    }
}

enum Matcher {
    Boundary(Vec<u8>),
    Blank,
}

fn eol_len(line: &[u8]) -> usize {
    if line.ends_with(b"\r\n") {
        2
    } else {
        usize::from(line.ends_with(b"\n") || line.ends_with(b"\r"))
    }
}

/// `--boundary` lines: Some(true) for the closing one, Some(false) for a separator.
fn boundary_match(line: &[u8], separator: &[u8]) -> Option<bool> {
    let mut rest = line.strip_prefix(separator)?;
    let end = rest.starts_with(b"--");
    if end {
        rest = &rest[2..];
    }
    while let [b' ' | b'\t', tail @ ..] = rest {
        rest = tail;
    }
    matches!(rest, b"" | b"\n" | b"\r\n" | b"\r").then_some(end)
}

/// Lines are found as they are read: a list of them would cost many times a message of short lines.
struct Lines<'a> {
    data: &'a [u8],
    pos: usize,
    /// Where the line read last begins.
    last: usize,
    stops: Vec<Matcher>,
    /// Read so far, in the whole message.
    parts: usize,
    header_lines: usize,
}

impl<'a> Lines<'a> {
    fn new(data: &'a [u8]) -> Self {
        Lines {
            data,
            pos: 0,
            last: 0,
            stops: Vec::new(),
            parts: 0,
            header_lines: 0,
        }
    }

    /// The next line, or None at the end of the input or of the current part.
    fn read(&mut self) -> Option<&'a [u8]> {
        let data = self.data;
        let rest = &data[self.pos..];
        if rest.is_empty() {
            return None;
        }
        let length = match rest.iter().position(|&b| matches!(b, b'\r' | b'\n')) {
            Some(at) if rest[at..].starts_with(b"\r\n") => at + 2,
            Some(at) => at + 1,
            None => rest.len(),
        };
        let line = &rest[..length];
        let stop = self.stops.iter().rev().any(|m| match m {
            Matcher::Boundary(separator) => boundary_match(line, separator).is_some(),
            Matcher::Blank => matches!(line.first(), Some(b'\r' | b'\n')),
        });
        if stop {
            return None;
        }
        self.last = self.pos;
        self.pos += length;
        Some(line)
    }

    /// Gives back the line read last; only one.
    fn unread(&mut self) {
        self.pos = self.last;
    }

    fn rest(&mut self) -> &'a [u8] {
        let from = self.pos;
        while self.read().is_some() {}
        &self.data[from..self.pos]
    }
}

/// `^(From |[\041-\071\073-\176]*:|[\t ])`
fn is_header_line(line: &[u8]) -> bool {
    if line.starts_with(b"From ") || matches!(line.first(), Some(b' ' | b'\t')) {
        return true;
    }
    let name = line
        .iter()
        .take_while(|&&b| (0x21..=0x7e).contains(&b) && b != b':')
        .count();
    line.get(name) == Some(&b':')
}

type Headers = Vec<(Vec<u8>, Vec<u8>)>;

fn headers_of(lines: &mut Lines) -> Result<Headers, String> {
    let mut block: Vec<&[u8]> = Vec::new();
    while let Some(line) = lines.read() {
        if !is_header_line(line) {
            if !matches!(line.first(), Some(b'\r' | b'\n')) {
                lines.unread();
            }
            break;
        }
        lines.header_lines += 1;
        if lines.header_lines > MAX_HEADER_LINES {
            return Err("too many header lines".into());
        }
        block.push(line);
    }
    let mut headers = Headers::new();
    let mut current: Option<(Vec<u8>, Vec<u8>)> = None;
    let finish = |current: &mut Option<(Vec<u8>, Vec<u8>)>, headers: &mut Vec<_>| {
        if let Some((name, value)) = current.take() {
            let start = value
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .unwrap_or(value.len());
            let mut value = value[start..].to_vec();
            while matches!(value.last(), Some(b'\r' | b'\n')) {
                value.pop();
            }
            headers.push((name, value));
        }
    };
    for (number, line) in block.iter().enumerate() {
        if matches!(line.first(), Some(b' ' | b'\t')) {
            if let Some((_, value)) = current.as_mut() {
                value.extend_from_slice(line);
            }
            continue;
        }
        finish(&mut current, &mut headers);
        if line.starts_with(b"From ") {
            // Lines like this one at the end of the block are the start of the body, not headers.
            if number != 0 && block[number..].iter().all(|l| l.starts_with(b"From ")) {
                lines.pos = line.as_ptr().addr() - lines.data.as_ptr().addr();
                return Ok(headers);
            }
            continue;
        }
        match line.iter().position(|&b| b == b':') {
            Some(0) | None => {}
            Some(colon) => current = Some((line[..colon].to_vec(), line[colon + 1..].to_vec())),
        }
    }
    finish(&mut current, &mut headers);
    Ok(headers)
}

/// Deeper nesting than this is refused, as Python's recursion limit refuses it.
const MAX_DEPTH: usize = 150;
/// No mail has as many parts or header lines, and each costs many times what it takes in the message.
const MAX_PARTS: usize = 10_000;
const MAX_HEADER_LINES: usize = 100_000;

fn parse_part<'a>(
    lines: &mut Lines<'a>,
    digest_child: bool,
    depth: usize,
) -> Result<Part<'a>, String> {
    if depth > MAX_DEPTH {
        return Err("maximum recursion depth exceeded".into());
    }
    lines.parts += 1;
    if lines.parts > MAX_PARTS {
        return Err("too many parts".into());
    }
    let mut part = Part {
        headers: headers_of(lines)?,
        digest_child,
        source: &[],
        body: Body::Leaf(&[]),
    };
    let ctype = part.content_type();
    let enclosed_from = lines.pos;
    if ctype == "message/delivery-status" {
        let mut blocks = Vec::new();
        loop {
            lines.stops.push(Matcher::Blank);
            let block = parse_part(lines, false, depth + 1);
            lines.stops.pop();
            blocks.push(block?);
            lines.read();
            if lines.read().is_none() {
                break;
            }
            lines.unread();
        }
        part.body = Body::Multi(blocks);
    } else if ctype.starts_with("message/") {
        part.body = Body::Multi(vec![parse_part(lines, false, depth + 1)?]);
    } else if ctype.starts_with("multipart/") {
        multipart(lines, &mut part, &ctype, depth)?;
    } else {
        part.body = Body::Leaf(lines.rest());
    }
    if ctype.starts_with("message/") {
        part.source = &lines.data[enclosed_from..lines.pos];
    }
    Ok(part)
}

/// Removes the line ending that belongs to the following boundary, from the part `feedparser` calls `_last`: the
/// one parsed last, which inside a `message/*` child is the innermost message.
fn strip_boundary_eol(part: &mut Part) {
    match part.maintype().as_str() {
        // A multipart loses it from its epilogue, which nothing reads.
        "multipart" => {}
        "message" => {
            let eol = eol_len(part.source);
            part.source = &part.source[..part.source.len() - eol];
            if let Body::Multi(inner) = &mut part.body
                && let Some(last) = inner.last_mut()
            {
                strip_boundary_eol(last);
            }
        }
        _ => {
            if let Body::Leaf(payload) = &mut part.body {
                let eol = eol_len(payload);
                *payload = &payload[..payload.len() - eol];
            }
        }
    }
}

fn multipart<'a>(
    lines: &mut Lines<'a>,
    part: &mut Part<'a>,
    ctype: &str,
    depth: usize,
) -> Result<(), String> {
    let Some(boundary) = part.param("content-type", "boundary") else {
        part.body = Body::Leaf(lines.rest());
        return Ok(());
    };
    let separator = format!("--{}", boundary.collapse().trim_end()).into_bytes();
    let digest = ctype == "multipart/digest";
    let mut children: Vec<Part> = Vec::new();
    let preamble_from = lines.pos;
    let mut preamble_to = lines.pos;
    let mut in_preamble = true;
    while let Some(line) = lines.read() {
        match boundary_match(line, &separator) {
            Some(true) => {
                if in_preamble {
                    break;
                }
                // The epilogue.
                lines.rest();
                part.body = Body::Multi(children);
                return Ok(());
            }
            Some(false) => {
                if in_preamble {
                    in_preamble = false;
                    lines.unread();
                    continue;
                }
                while let Some(line) = lines.read() {
                    if boundary_match(line, &separator).is_none() {
                        lines.unread();
                        break;
                    }
                }
                lines.stops.push(Matcher::Boundary(separator.clone()));
                let child = parse_part(lines, digest, depth + 1);
                lines.stops.pop();
                let mut child = child?;
                strip_boundary_eol(&mut child);
                children.push(child);
            }
            None if in_preamble => preamble_to = lines.pos,
            None => {}
        }
    }
    if in_preamble {
        // No start boundary: the text before the end is the payload.
        lines.rest();
        part.body = Body::Leaf(&lines.data[preamble_from..preamble_to]);
    } else {
        part.body = Body::Multi(children);
    }
    Ok(())
}

/// The header block alone, as far as header lines are read, for a message whose body cannot be worked through.
pub fn head_only(raw: &[u8]) -> Part<'_> {
    let mut lines = Lines::new(raw);
    let mut end = 0;
    let mut count = 0;
    while let Some(line) = lines.read() {
        if !is_header_line(line) || count == MAX_HEADER_LINES {
            break;
        }
        count += 1;
        end = lines.pos;
    }
    let mut head = Lines::new(&raw[..end]);
    Part {
        headers: headers_of(&mut head).unwrap_or_default(),
        digest_child: false,
        source: &[],
        body: Body::Leaf(&[]),
    }
}

pub fn parse(raw: &[u8]) -> Result<Part<'_>, String> {
    let mut lines = Lines::new(raw);
    parse_part(&mut lines, false, 0)
}
