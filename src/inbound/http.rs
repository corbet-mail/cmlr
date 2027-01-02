//! The HTTP side: the requests Python's `BaseHTTPRequestHandler` accepts, and the bridge's answers to them.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use cmlr::log;
use cmlr::pyrepr::str_repr;
use cmlr::redact::{redact, redact_list, redact_text};

use crate::spool::Spool;
use crate::{Config, lmtp, pause, tag};

const LINE_LIMIT: u64 = 65536;
const MAX_HEADERS: usize = 100;
/// All header lines of a request together; they are read before the caller is known.
const MAX_HEADER_BYTES: usize = 256 * 1024;
/// How far the header section is looked at to tell the line ending.
const SNIFF: usize = 65536;
/// A message whose header section is longer is refused: the section is held in memory to rewrite it.
const MAX_SECTION: usize = 2 * 1024 * 1024;

struct Request {
    method: String,
    headers: Vec<(String, String)>,
    keep_alive: bool,
    expects_continue: bool,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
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
        let text = text.trim_end_matches(['\r', '\n']);
        if text.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push_str("\r\n");
                value.push_str(text);
            }
        } else if let Some((name, value)) = text.split_once(':') {
            headers.push((
                name.to_string(),
                value.trim_start_matches([' ', '\t']).to_string(),
            ));
        }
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

/// `int()` as far as a Content-Length needs it.
fn integer(text: &str) -> Option<i64> {
    let text = text.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let ok = !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if !ok {
        return None;
    }
    let value: i64 = digits.replace('_', "").parse().unwrap_or(i64::MAX);
    Some(if text.starts_with('-') { -value } else { value })
}

fn envelope(value: &str) -> &str {
    value.trim().trim_matches(['<', '>'])
}

/// The sender posts one recipient per request (its mail event has one). Several are taken all the same, one
/// transaction each, and share one answer.
fn recipients(request: &Request) -> Vec<String> {
    request
        .header("x-rcpt-to")
        .unwrap_or("")
        .split(',')
        .filter(|r| !r.trim().is_empty())
        .map(|r| envelope(r).to_string())
        .collect()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

enum Received {
    Whole(Spool),
    CutShort,
    LongHeader,
}

/// The body of `length` bytes with the sender verdict applied to its header section, spooled.
fn receive(reader: &mut impl Read, length: u64) -> io::Result<Received> {
    let mut body = reader.take(length);
    let mut chunk = [0; 64 * 1024];
    let mut start = Vec::new();
    let mut more = true;
    let mut fill = |start: &mut Vec<u8>, more: &mut bool| -> io::Result<()> {
        let n = body.read(&mut chunk)?;
        *more = n > 0;
        start.extend_from_slice(&chunk[..n]);
        Ok(())
    };
    while more && start.len() < SNIFF {
        fill(&mut start, &mut more)?;
    }
    let sep: &[u8] = if find(&start[..start.len().min(SNIFF)], b"\r\n\r\n").is_some() {
        b"\r\n\r\n"
    } else {
        b"\n\n"
    };
    let mut searched = 0;
    let end = loop {
        if let Some(at) = find(&start[searched..], sep) {
            break searched + at;
        }
        searched = start.len().saturating_sub(sep.len() - 1);
        if !more {
            break start.len();
        }
        if start.len() > MAX_SECTION {
            return Ok(Received::LongHeader);
        }
        fill(&mut start, &mut more)?;
    };
    let nl: &[u8] = if sep[0] == b'\r' { b"\r\n" } else { b"\n" };
    let mut spool = Spool::new();
    spool.write(&tag::tag(&start[..end], nl))?;
    spool.write(&start[end..])?;
    drop(start);
    while more {
        let n = body.read(&mut chunk)?;
        more = n > 0;
        spool.write(&chunk[..n])?;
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
    if !config.allowed_clients.is_empty()
        && !config.allowed_clients.contains(&peer.ip().to_string())
    {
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
    let rcpts = recipients(request);
    if let Some(why) = pause::state(&config.pause_file) {
        // Before the body is read and before LMTP. The connection closes, so the unread body is not taken for a
        // further request.
        log::line(
            log::WARNING,
            &format!(
                "paused: refused delivery from={} {} ({why})",
                redact(request.header("x-mail-from").unwrap_or("").trim()),
                redact_list(&rcpts)
            ),
        );
        return unread(421, "paused");
    }
    if rcpts.is_empty() {
        return unread(400, "missing X-Rcpt-To");
    }
    let length = integer(request.header("content-length").unwrap_or("0")).unwrap_or(0);
    if length <= 0 || length > config.max_size {
        return unread(400, format!("bad content length {length}"));
    }
    let message = match receive(reader, length as u64) {
        Ok(Received::Whole(message)) => message,
        Ok(Received::LongHeader) => {
            log::line(log::WARNING, "refused: header section too long");
            return unread(550, "refused {'message': 'header section too long'}");
        }
        Ok(Received::CutShort) => {
            log::line(log::WARNING, "request body cut short; not delivered");
            return Some(Reply {
                code: 421,
                message: "temp failure: incomplete body".into(),
                close: true,
            });
        }
        Err(error) => {
            log::line(log::WARNING, &format!("request body not received: {error}"));
            return None;
        }
    };

    let mut results: Vec<(String, String)> = Vec::new();
    let (mut ok_any, mut tempfail_any, mut refused) = (false, false, 0);
    for rcpt in &rcpts {
        let outcome = lmtp::deliver(config, &mail_from, rcpt, &message).unwrap_or_else(|error| {
            lmtp::Outcome {
                ok: false,
                tempfail: true,
                detail: format!("exc {error}"),
            }
        });
        ok_any |= outcome.ok;
        tempfail_any |= outcome.tempfail && !outcome.ok;
        refused += usize::from(!outcome.ok && !outcome.tempfail);
        match results.iter_mut().find(|(r, _)| r == rcpt) {
            Some(entry) => entry.1 = outcome.detail,
            None => results.push((rcpt.clone(), outcome.detail)),
        }
    }
    let results: Vec<String> = results
        .iter()
        .map(|(r, d)| format!("{}: {}", str_repr(r), str_repr(d)))
        .collect();
    let results = format!("{{{}}}", results.join(", "));
    let summary = format!(
        "from={} {} {}",
        redact(&mail_from),
        redact_list(&rcpts),
        redact_text(&results)
    );
    // One deferred recipient keeps the message with the sender: a 200 would lose that copy. Those already stored
    // get it again.
    if tempfail_any {
        log::line(log::WARNING, &format!("tempfail {summary}"));
        reply(421, format!("temp failure {results}"))
    } else if ok_any {
        if refused > 0 {
            log::line(
                log::WARNING,
                &format!("refused {refused} of {} recipients {summary}", rcpts.len()),
            );
        }
        log::line(log::INFO, &format!("delivered {summary}"));
        reply(200, format!("delivered {results}"))
    } else {
        log::line(log::WARNING, &format!("refused {summary}"));
        reply(550, format!("refused {results}"))
    }
}

/// Reads on for a moment after an answer that left the body unread: closing at once resets the connection, and the
/// caller may lose the answer.
fn linger(reader: &mut impl Read, out: &TcpStream, max_size: i64) {
    let _ = out.shutdown(Shutdown::Write);
    let end = Instant::now() + Duration::from_secs(10);
    let mut left = max_size.unsigned_abs().saturating_mul(2);
    let mut chunk = [0; 64 * 1024];
    while left > 0 && Instant::now() < end {
        let _ = out.set_read_timeout(Some(Duration::from_secs(2)));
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
    let mut reader = BufReader::new(stream);
    loop {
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
