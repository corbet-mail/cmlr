//! The HTTP side: the requests Python's `BaseHTTPRequestHandler` accepts, and the bridge's answers to them.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use cmlr::log;
use cmlr::mime::header::addresses;
use cmlr::redact::{redact, redact_list};

use crate::spool::Spool;
use crate::{Config, lmtp, pause, tag};

const LINE_LIMIT: u64 = 65536;
const MAX_HEADERS: usize = 100;
/// All header lines of a request together; they are read before the caller is known.
const MAX_HEADER_BYTES: usize = 256 * 1024;
/// A message whose header section is longer is refused: the section is held in memory to rewrite it.
const MAX_SECTION: usize = 2 * 1024 * 1024;
/// A connection that says nothing for this long, between requests or within one, is closed; so is one that does not
/// take its answer.
const IDLE: Duration = Duration::from_secs(60);
/// The request line and the headers, which anyone may send, are in within this.
const HEADERS_WITHIN: Duration = Duration::from_secs(60);
/// And the message: 64 MiB at a hundred KiB a second.
const BODY_WITHIN: Duration = Duration::from_secs(660);

/// A stream that is read no longer than until `end`.
struct Timed {
    stream: TcpStream,
    end: Instant,
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left.min(IDLE)))?;
        self.stream.read(buffer)
    }
}

struct Request {
    method: String,
    headers: Vec<(String, String)>,
    keep_alive: bool,
    expects_continue: bool,
}

impl Request {
    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn header<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        self.all(name).next()
    }

    /// The length of the body, said once and in digits only; any other framing is not read.
    fn length(&self) -> Result<u64, &'static str> {
        if self.header("transfer-encoding").is_some() {
            return Err("transfer encodings are not taken");
        }
        let mut said = self.all("content-length");
        match (said.next(), said.next()) {
            (Some(length), None)
                if !length.is_empty() && length.bytes().all(|b| b.is_ascii_digit()) =>
            {
                Ok(length.parse().unwrap_or(u64::MAX))
            }
            (None, _) => Ok(0),
            _ => Err("bad content length"),
        }
    }
}

enum Bad {
    Closed,
    Status(u16, &'static str),
}

/// Header bytes are read as Latin-1, as Python reads them.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn line(reader: &mut impl BufRead, too_long: Bad) -> Result<Vec<u8>, Bad> {
    let mut line = Vec::new();
    reader
        .take(LINE_LIMIT + 1)
        .read_until(b'\n', &mut line)
        .map_err(|_| Bad::Closed)?;
    if line.len() as u64 > LINE_LIMIT {
        return Err(too_long);
    }
    if line.is_empty() {
        return Err(Bad::Closed);
    }
    Ok(line)
}

fn read_request(reader: &mut impl BufRead) -> Result<Request, Bad> {
    let first = latin1(&line(reader, Bad::Status(414, "URI Too Long"))?);
    let words: Vec<&str> = first.split_whitespace().collect();
    let &[method, _, version] = words.as_slice() else {
        return Err(if words.is_empty() {
            Bad::Closed
        } else {
            Bad::Status(400, "Bad Request")
        });
    };
    let version = version
        .strip_prefix("HTTP/")
        .and_then(|v| v.split_once('.'))
        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
        .ok_or(Bad::Status(400, "Bad Request"))?;
    if version >= (2, 0) {
        return Err(Bad::Status(505, "HTTP Version Not Supported"));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    let (mut lines, mut bytes) = (0, 0);
    loop {
        let raw = line(reader, Bad::Status(431, "Request Header Fields Too Large"))?;
        if raw == b"\r\n" || raw == b"\n" {
            break;
        }
        lines += 1;
        bytes += raw.len();
        if lines > MAX_HEADERS || bytes > MAX_HEADER_BYTES {
            return Err(Bad::Status(431, "Request Header Fields Too Large"));
        }
        let text = latin1(&raw);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        let header = text.split_once(':').filter(|(name, value)| {
            !name.is_empty()
                && !name.contains(|c: char| c.is_ascii_whitespace() || c.is_control())
                && !value.contains(['\r', '\0'])
        });
        // A folded line, a name with a space, a line without a colon: whoever reads it another way would see other
        // headers, and with them another length of the request.
        let Some((name, value)) = header else {
            return Err(Bad::Status(400, "Bad Request"));
        };
        headers.push((
            name.to_string(),
            value.trim_matches([' ', '\t']).to_string(),
        ));
    }
    let mut request = Request {
        method: method.to_string(),
        headers,
        keep_alive: version >= (1, 1),
        expects_continue: false,
    };
    let connection = request.header("connection").unwrap_or("").to_lowercase();
    if connection == "close" {
        request.keep_alive = false;
    } else if connection == "keep-alive" {
        request.keep_alive = true;
    }
    request.expects_continue = version >= (1, 1)
        && request
            .header("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"));
    Ok(request)
}

struct Reply {
    code: u16,
    message: String,
    close: bool,
}

fn reply(code: u16, message: impl Into<String>) -> Option<Reply> {
    Some(Reply {
        code,
        message: message.into(),
        close: false,
    })
}

/// An answer given without reading the body: the connection closes, or what the caller sends as a body would be read
/// as further requests, and the next answers would go to the wrong ones.
fn unread(code: u16, message: impl Into<String>) -> Option<Reply> {
    Some(Reply {
        code,
        message: message.into(),
        close: true,
    })
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        421 => "Misdirected Request",
        550 => "",
        _ => "",
    }
}

fn write_reply(stream: &mut TcpStream, reply: &Reply) -> io::Result<()> {
    let body = format!("{}\n", reply.message);
    let close = if reply.close {
        "Connection: close\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nServer: cmlr\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{close}\r\n",
        reply.code,
        reason(reply.code),
        body.len()
    );
    stream.write_all(format!("{head}{body}").as_bytes())?;
    stream.flush()
}

fn envelope(value: &str) -> &str {
    value.trim().trim_matches(['<', '>'])
}

/// One request is one recipient, as our entrance sends them: with several, one answer could not say who got it.
/// Several fields, a list, or anything that is not one mailbox is refused before anything is delivered.
fn recipient(request: &Request) -> Result<String, &'static str> {
    let mut said = request.all("x-rcpt-to");
    let (first, second) = (said.next(), said.next());
    if second.is_some() || request.all("x-mail-from").nth(1).is_some() {
        return Err("an envelope header twice");
    }
    let address = envelope(first.unwrap_or(""));
    // Nothing, or only separators, is nobody.
    if address.chars().all(|c| c == ',' || c.is_whitespace()) {
        return Err("missing X-Rcpt-To");
    }
    match addresses(address).as_deref() {
        Some([one]) if one.name.is_empty() && !address.contains(char::is_control) => {
            Ok(address.to_string())
        }
        _ => Err("X-Rcpt-To is not one address"),
    }
}

/// Where the header section ends and with which line ending: the first empty line, of either kind, from `from` on.
fn empty_line(start: &[u8], from: usize) -> Option<(usize, &'static [u8])> {
    (from..start.len()).find_map(|at| match &start[at..] {
        [b'\r', b'\n', b'\r', b'\n', ..] => Some((at, &b"\r\n"[..])),
        [b'\n', b'\n', ..] => Some((at, &b"\n"[..])),
        _ => None,
    })
}

enum Received {
    Whole(Spool),
    CutShort,
    LongHeader,
    /// The message could not be put away.
    NoRoom(io::Error),
}

/// The body of `length` bytes with the sender verdict applied to its header section, spooled.
fn receive(reader: &mut impl Read, length: u64) -> io::Result<Received> {
    let mut body = reader.take(length);
    let mut chunk = [0; 64 * 1024];
    let mut start = Vec::new();
    let mut more = true;
    let mut searched = 0;
    let (end, nl) = loop {
        if let Some(found) = empty_line(&start, searched) {
            break found;
        }
        // The last three bytes may be the start of an empty line that is not all there yet.
        searched = start.len().saturating_sub(3);
        if !more {
            // Headers alone.
            let crlf = start.windows(2).any(|w| w == b"\r\n");
            break (start.len(), if crlf { &b"\r\n"[..] } else { &b"\n"[..] });
        }
        if searched > MAX_SECTION {
            return Ok(Received::LongHeader);
        }
        let n = body.read(&mut chunk)?;
        more = n > 0;
        start.extend_from_slice(&chunk[..n]);
    };
    if end > MAX_SECTION {
        return Ok(Received::LongHeader);
    }
    let mut spool = Spool::new();
    let written = spool
        .write(&tag::tag(&start[..end], nl))
        .and_then(|()| spool.write(&start[end..]));
    if let Err(error) = written {
        return Ok(Received::NoRoom(error));
    }
    drop(start);
    while more {
        let n = body.read(&mut chunk)?;
        more = n > 0;
        if let Err(error) = spool.write(&chunk[..n]) {
            return Ok(Received::NoRoom(error));
        }
    }
    // The sender stopped before the announced length: what arrived is not the message.
    if body.limit() > 0 {
        return Ok(Received::CutShort);
    }
    Ok(Received::Whole(spool))
}

/// The answer to one POST, or None when the request cannot be read to its end.
fn post(
    config: &Config,
    request: &Request,
    peer: SocketAddr,
    reader: &mut impl BufRead,
) -> Option<Reply> {
    // The caller as Python writes its address pair.
    let client = format!("('{}', {})", peer.ip(), peer.port());
    if !config.allowed_clients.is_empty() && !config.allowed_clients.contains(&peer.ip()) {
        // Only which local processes may talk; the bearer is what guards the mail.
        log::line(log::WARNING, &format!("client {client} not in allow-list"));
        return unread(403, "forbidden");
    }
    if !config.secret.is_empty() {
        let expected: String = latin1(format!("Bearer {}", config.secret).as_bytes());
        if request.header("authorization").unwrap_or("") != expected {
            log::line(log::WARNING, &format!("auth fail from {client}"));
            return unread(401, "unauthorized");
        }
    }
    let mail_from = envelope(request.header("x-mail-from").unwrap_or("")).to_string();
    let rcpt = recipient(request);
    let named: Vec<&str> = request.all("x-rcpt-to").map(envelope).collect();
    if let Some(why) = pause::state(&config.pause_file) {
        // Before the body is read and before LMTP. The connection closes, so the unread body is not taken for a
        // further request.
        log::line(
            log::WARNING,
            &format!(
                "paused: refused delivery from={} {} ({why})",
                redact(&mail_from),
                redact_list(&named)
            ),
        );
        return unread(421, "paused");
    }
    let rcpt = match rcpt {
        Ok(rcpt) => rcpt,
        Err(why) => {
            log::line(log::WARNING, &format!("refused a request: {why}"));
            return unread(400, why);
        }
    };
    let length = match request.length() {
        Ok(length) => length,
        Err(why) => {
            log::line(log::WARNING, &format!("refused a request: {why}"));
            return unread(400, why);
        }
    };
    if length == 0 || length > config.max_size {
        return unread(400, format!("bad content length {length}"));
    }
    let message = match receive(reader, length) {
        Ok(Received::Whole(message)) => message,
        Ok(Received::LongHeader) => {
            log::line(log::WARNING, "refused: header section too long");
            return unread(550, "refused: header section too long");
        }
        Ok(Received::CutShort) => {
            log::line(log::WARNING, "request body cut short; not delivered");
            return unread(421, "temp failure: incomplete body");
        }
        Ok(Received::NoRoom(error)) => {
            log::line(log::ERROR, &format!("message not stored: {error}"));
            return unread(421, "temp failure: cannot store the message");
        }
        Err(error) => {
            log::line(log::WARNING, &format!("request body not received: {error}"));
            return None;
        }
    };

    let outcome =
        lmtp::deliver(config, &mail_from, &rcpt, &message).unwrap_or_else(|error| lmtp::Outcome {
            ok: false,
            tempfail: true,
            detail: error,
        });
    let detail = &outcome.detail;
    let summary = format!(
        "from={} {} {detail}",
        redact(&mail_from),
        redact_list(&[&rcpt])
    );
    if outcome.ok {
        log::line(log::INFO, &format!("delivered {summary}"));
        reply(200, format!("delivered: {detail}"))
    } else if outcome.tempfail {
        log::line(log::WARNING, &format!("tempfail {summary}"));
        reply(421, format!("temp failure: {detail}"))
    } else {
        log::line(log::WARNING, &format!("refused {summary}"));
        reply(550, format!("refused: {detail}"))
    }
}

/// Reads on for a moment after an answer that left the body unread: closing at once resets the connection, and the
/// caller may lose the answer.
fn linger(reader: &mut BufReader<Timed>, out: &TcpStream, max_size: u64) {
    let _ = out.shutdown(Shutdown::Write);
    reader.get_mut().end = Instant::now() + Duration::from_secs(10);
    let mut left = max_size.saturating_mul(2);
    let mut chunk = [0; 64 * 1024];
    while left > 0 {
        match reader.read(&mut chunk) {
            Ok(n) if n > 0 => left = left.saturating_sub(n as u64),
            _ => return,
        }
    }
}

pub fn connection(stream: TcpStream, config: &Config) {
    let (Ok(peer), Ok(mut out)) = (stream.peer_addr(), stream.try_clone()) else {
        return;
    };
    if out.set_write_timeout(Some(IDLE)).is_err() {
        return;
    }
    let end = Instant::now() + HEADERS_WITHIN;
    let mut reader = BufReader::new(Timed { stream, end });
    loop {
        reader.get_mut().end = Instant::now() + HEADERS_WITHIN;
        let request = match read_request(&mut reader) {
            Ok(request) => request,
            Err(Bad::Closed) => return,
            Err(Bad::Status(code, text)) => {
                let _ = write!(
                    out,
                    "HTTP/1.1 {code} {text}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                );
                return;
            }
        };
        if request.expects_continue && out.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
            return;
        }
        if request.method != "POST" {
            let _ = out.write_all(
                b"HTTP/1.1 501 Not Implemented\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }
        reader.get_mut().end = Instant::now() + BODY_WITHIN;
        let Some(answer) = post(config, &request, peer, &mut reader) else {
            return;
        };
        if let Err(error) = write_reply(&mut out, &answer) {
            // The caller is gone. The delivery stands either way; only the log shows it.
            log::line(
                log::WARNING,
                &format!(
                    "reply write failed (caller disconnected, code={}): {error}",
                    answer.code
                ),
            );
            return;
        }
        if answer.close {
            linger(&mut reader, &out, config.max_size);
        }
        if answer.close || !request.keep_alive {
            return;
        }
    }
}
