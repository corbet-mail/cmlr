//! One LMTP transaction, with the outcomes of Python's `smtplib.LMTP`, bounded in time and in what is read.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cmlr::mime::header::addresses;

use crate::Config;
use crate::spool::Spool;

const LINE_LIMIT: u64 = 8192;
/// Everything the server says in one transaction.
const MAX_SAID: usize = 64 * 1024;
/// A transaction, from the name lookup to the last answer, takes no more than this many times the timeout.
const TIMEOUTS: u32 = 3;

trait Socket: Read + Write + Send {
    /// Each single read and write waits no longer than this.
    fn limit(&self, wait: Duration) -> io::Result<()>;
}

macro_rules! socket {
    ($($stream:ty),*) => {$(
        impl Socket for $stream {
            fn limit(&self, wait: Duration) -> io::Result<()> {
                self.set_read_timeout(Some(wait))?;
                self.set_write_timeout(Some(wait))
            }
        }
    )*};
}
socket!(TcpStream, UnixStream);

/// A stream whose every read and write ends with the transaction's time.
struct Bounded {
    socket: Box<dyn Socket>,
    each: Duration,
    end: Instant,
}

impl Bounded {
    fn arm(&self) -> io::Result<()> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.socket.limit(left.min(self.each))
    }
}

impl Read for Bounded {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.arm()?;
        self.socket.read(buffer)
    }
}

impl Write for Bounded {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.arm()?;
        self.socket.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// Why no answer was had: never any text of the server's.
type Failure = String;

struct Client {
    stream: BufReader<Bounded>,
    /// How much more the server may say.
    left: usize,
}

fn disconnected(error: &io::Error) -> Failure {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            "Connection unexpectedly closed: timed out".into()
        }
        _ => format!("Connection unexpectedly closed: {error}"),
    }
}

fn connect_error(error: &io::Error) -> Failure {
    match (error.raw_os_error(), error.kind()) {
        (_, io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => "timed out".into(),
        (Some(code), _) => {
            let text = error.to_string();
            let text = text.split(" (os error").next().unwrap_or("");
            format!("[Errno {code}] {text}")
        }
        _ => error.to_string(),
    }
}

fn open(host: &str, port: u16, wait: Duration) -> io::Result<Box<dyn Socket>> {
    if host.starts_with('/') {
        return Ok(Box::new(UnixStream::connect(host)?));
    }
    let mut last = io::Error::other("getaddrinfo returns an empty list");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, wait) {
            Ok(stream) => return Ok(Box::new(stream)),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// A reply is taken only whole: lines that end, with one code of three digits, "-" before a line that follows.
struct Reply {
    code: u16,
    /// The first line's text.
    text: Vec<u8>,
}

impl Client {
    fn connect(config: &Config) -> Result<Self, Failure> {
        let wait = config.lmtp_timeout;
        let end = Instant::now() + wait * TIMEOUTS;
        // A thread of its own: looking the name up, and connecting to a socket file, have no limit of their own.
        let (done, opened) = mpsc::channel();
        let (host, port) = (config.lmtp_host.clone(), config.lmtp_port);
        std::thread::Builder::new()
            .spawn(move || done.send(open(&host, port, wait)))
            .map_err(|e| connect_error(&e))?;
        let socket = opened
            .recv_timeout(wait)
            .map_err(|_| "timed out".to_string())?
            .map_err(|e| connect_error(&e))?;
        let stream = Bounded {
            socket,
            each: wait,
            end,
        };
        let mut client = Client {
            stream: BufReader::new(stream),
            left: MAX_SAID,
        };
        let greeting = client.reply()?;
        if greeting.code != 220 {
            return Err(format!("greeting {}", greeting.code));
        }
        Ok(client)
    }

    fn reply(&mut self) -> Result<Reply, Failure> {
        let mut first: Option<Reply> = None;
        loop {
            let mut line = Vec::new();
            (&mut self.stream)
                .take(LINE_LIMIT + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| disconnected(&e))?;
            if line.len() as u64 > LINE_LIMIT || line.len() > self.left {
                return Err("reply too long".into());
            }
            self.left -= line.len();
            // A line that does not end was cut off: it says nothing.
            let Some(line) = line.strip_suffix(b"\n") else {
                return Err("Connection unexpectedly closed".into());
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let bad = || "not an LMTP reply".to_string();
            let (digits, rest) = line.split_at_checked(3).ok_or_else(bad)?;
            let code = (digits.iter().all(u8::is_ascii_digit) && matches!(digits[0], b'2'..=b'5'))
                .then(|| digits.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0')))
                .ok_or_else(bad)?;
            let more = match rest.first() {
                None | Some(b' ') => false,
                Some(b'-') => true,
                Some(_) => return Err(bad()),
            };
            match &first {
                Some(first) if first.code != code => return Err(bad()),
                Some(_) => {}
                None => {
                    let text = rest.get(1..).unwrap_or_default().to_vec();
                    first = Some(Reply { code, text });
                }
            }
            if !more {
                return first.ok_or_else(bad);
            }
        }
    }

    fn send(&mut self, data: &[u8]) -> Result<(), Failure> {
        let stream = self.stream.get_mut();
        stream
            .write_all(data)
            .and_then(|()| stream.flush())
            .map_err(|_| "Server not connected".to_string())
    }

    fn command(&mut self, command: &str) -> Result<Reply, Failure> {
        if command.contains(['\r', '\n']) {
            return Err("command and arguments contain prohibited newline characters".into());
        }
        if !command.is_ascii() {
            return Err("a non-ASCII address".into());
        }
        self.send(format!("{command}\r\n").as_bytes())?;
        self.reply()
    }

    /// The message with leading dots doubled and the terminating line.
    fn body(&mut self, message: &Spool) -> Result<(), Failure> {
        let mut reader = message.read().map_err(|e| e.to_string())?;
        let mut chunk = [0; 32 * 1024];
        let mut out = Vec::with_capacity(48 * 1024);
        let mut line_start = true;
        let mut tail = [0u8; 2];
        loop {
            let n = reader.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            out.clear();
            for &b in &chunk[..n] {
                if line_start && b == b'.' {
                    out.push(b'.');
                }
                out.push(b);
                line_start = b == b'\n';
                tail = [tail[1], b];
            }
            self.send(&out)?;
        }
        if tail != *b"\r\n" {
            self.send(b"\r\n")?;
        }
        self.send(b".\r\n")
    }
}

/// `<address>` as smtplib writes it.
fn quoted(address: &str) -> String {
    match addresses(address).as_deref() {
        Some([one]) if !(one.name.is_empty() && one.addr.is_empty()) => format!("<{}>", one.addr),
        _ if address.trim().starts_with('<') => address.to_string(),
        _ => format!("<{address}>"),
    }
}

pub struct Outcome {
    pub ok: bool,
    pub tempfail: bool,
    /// The stage and the code, with the server's enhanced status code; its words are not passed on, as they may name
    /// people.
    pub detail: String,
}

/// "5.1.1" at the start of a reply's text, if it is there.
fn enhanced(text: &[u8]) -> Option<&str> {
    let word = text.split(|&b| b == b' ').next()?;
    let parts: Vec<&[u8]> = word.split(|&b| b == b'.').collect();
    let digits = |p: &&[u8]| (1..=3).contains(&p.len()) && p.iter().all(u8::is_ascii_digit);
    (parts.len() == 3 && parts.iter().all(digits))
        .then(|| std::str::from_utf8(word).ok())
        .flatten()
}

fn outcome(stage: &str, reply: &Reply, ok: bool, tempfail: bool) -> Outcome {
    let code = reply.code;
    let detail = match enhanced(&reply.text) {
        Some(status) => format!("{stage} {code} {status}"),
        None => format!("{stage} {code}"),
    };
    Outcome {
        ok,
        tempfail,
        detail,
    }
}

/// Only a 2xx carries on, only a 5xx refuses for good, a 4xx is "later"; anything else is no answer to the command.
fn refused(stage: &str, reply: Reply) -> Result<Option<Outcome>, Failure> {
    match reply.code {
        200..300 => Ok(None),
        400.. => Ok(Some(outcome(stage, &reply, false, reply.code < 500))),
        code => Err(format!("{stage} {code}")),
    }
}

fn transaction(
    client: &mut Client,
    config: &Config,
    mail_from: &str,
    rcpt: &str,
    message: &Spool,
) -> Result<Outcome, Failure> {
    let hello = client.command(&format!("LHLO {}", config.lhlo_name))?;
    if let Some(mut no) = refused("LHLO", hello)? {
        // A greeting says nothing about the message: always worth another try.
        no.tempfail = true;
        return Ok(no);
    }
    let from = client.command(&format!("mail from:{}", quoted(mail_from)))?;
    if let Some(no) = refused("MAIL", from)? {
        return Ok(no);
    }
    let to = client.command(&format!("rcpt to:{}", quoted(rcpt)))?;
    if let Some(no) = refused("RCPT", to)? {
        return Ok(no);
    }
    // A refusal of DATA itself, a 5xx too, ends in "try again": the server has not seen the message yet, so it says
    // nothing about it, and giving the message up would bounce mail over the state of the server.
    let data = client.command("data")?;
    if data.code != 354 {
        return Err(format!("data {}", data.code));
    }
    client.body(message)?;
    let stored = client.reply()?;
    // Only a 2xx says it is stored. Anything but a clear refusal is tried again.
    let ok = (200..300).contains(&stored.code);
    let tempfail = !ok && !(500..600).contains(&stored.code);
    Ok(outcome("DATA", &stored, ok, tempfail))
}

/// One transaction for one recipient: LMTP answers each recipient for itself.
pub fn deliver(
    config: &Config,
    mail_from: &str,
    rcpt: &str,
    message: &Spool,
) -> Result<Outcome, Failure> {
    let mut client = Client::connect(config)?;
    let outcome = transaction(&mut client, config, mail_from, rcpt, message);
    // The answer is in hand; the goodbye is not waited for.
    let _ = client.send(b"quit\r\n");
    outcome
}
