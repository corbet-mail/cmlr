//! One LMTP transaction, with the outcomes of Python's `smtplib.LMTP`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;

use cmlr::mime::header::addresses;
use cmlr::pyrepr::bytes_repr;

use crate::Config;
use crate::spool::Spool;

const LINE_LIMIT: u64 = 8192;

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// What Python raised: its message.
type Failure = String;

struct Client {
    stream: BufReader<Box<dyn Stream>>,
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

fn open(config: &Config) -> io::Result<Box<dyn Stream>> {
    let timeout = Some(config.lmtp_timeout).filter(|t| !t.is_zero());
    if config.lmtp_host.starts_with('/') {
        let stream = UnixStream::connect(&config.lmtp_host)?;
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        return Ok(Box::new(stream));
    }
    let mut last = io::Error::other("getaddrinfo returns an empty list");
    for address in (config.lmtp_host.as_str(), config.lmtp_port).to_socket_addrs()? {
        let connected = match timeout {
            Some(timeout) => TcpStream::connect_timeout(&address, timeout),
            None => TcpStream::connect(address),
        };
        match connected {
            Ok(stream) => {
                stream.set_read_timeout(timeout)?;
                stream.set_write_timeout(timeout)?;
                return Ok(Box::new(stream));
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

impl Client {
    fn connect(config: &Config) -> Result<Self, Failure> {
        let stream = open(config).map_err(|e| connect_error(&e))?;
        let mut client = Client {
            stream: BufReader::new(stream),
        };
        let (code, message) = client.reply()?;
        if code != 220 {
            return Err(format!("({code}, {})", bytes_repr(&message)));
        }
        Ok(client)
    }

    /// The code and text of a reply; -1 for a line that starts with no number.
    fn reply(&mut self) -> Result<(i32, Vec<u8>), Failure> {
        let mut text: Vec<Vec<u8>> = Vec::new();
        loop {
            let mut line = Vec::new();
            (&mut self.stream)
                .take(LINE_LIMIT + 1)
                .read_until(b'\n', &mut line)
                .map_err(|e| disconnected(&e))?;
            if line.is_empty() {
                return Err("Connection unexpectedly closed".into());
            }
            if line.len() as u64 > LINE_LIMIT {
                return Err("(500, 'Line too long.')".into());
            }
            let rest = line.get(4..).unwrap_or_default();
            let rest: &[u8] = rest.trim_ascii();
            text.push(rest.to_vec());
            let code = std::str::from_utf8(&line[..line.len().min(3)])
                .ok()
                .and_then(|c| c.trim().parse::<i32>().ok());
            match code {
                None => return Ok((-1, text.join(&b"\n"[..]))),
                Some(code) if line.get(3) != Some(&b'-') => {
                    return Ok((code, text.join(&b"\n"[..])));
                }
                Some(_) => {}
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

    fn command(&mut self, command: &str) -> Result<(i32, Vec<u8>), Failure> {
        if command.contains(['\r', '\n']) {
            return Err("command and arguments contain prohibited newline characters".into());
        }
        if let Some((position, c)) = command.chars().enumerate().find(|(_, c)| !c.is_ascii()) {
            return Err(format!(
                "'ascii' codec can't encode character '\\x{:02x}' in position {position}: ordinal not in range(128)",
                c as u32
            ));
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
    pub detail: String,
}

fn refusal(stage: &str, code: i32, message: &[u8], tempfail: bool) -> Outcome {
    Outcome {
        ok: false,
        tempfail,
        detail: format!("{stage} {code} {}", bytes_repr(message)),
    }
}

fn transaction(
    client: &mut Client,
    config: &Config,
    mail_from: &str,
    rcpt: &str,
    message: &Spool,
) -> Result<Outcome, Failure> {
    let (code, text) = client.command(&format!("LHLO {}", config.lhlo_name))?;
    if code >= 400 {
        // A greeting says nothing about the message: always worth another try.
        return Ok(refusal("LHLO", code, &text, true));
    }
    let (code, text) = client.command(&format!("mail from:{}", quoted(mail_from)))?;
    if code >= 400 {
        return Ok(refusal("MAIL", code, &text, code < 500));
    }
    let (code, text) = client.command(&format!("rcpt to:{}", quoted(rcpt)))?;
    if code >= 400 {
        return Ok(refusal("RCPT", code, &text, code < 500));
    }
    // A refusal of DATA itself, a 5xx too, ends in "try again": the server has not seen the message yet, so it says
    // nothing about it, and giving the message up would bounce mail over the state of the server.
    let (code, text) = client.command("data")?;
    if code != 354 {
        return Err(format!("({code}, {})", bytes_repr(&text)));
    }
    client.body(message)?;
    let (code, text) = client.reply()?;
    // Only a 2xx says it is stored. Anything but a clear refusal, a line without a number among it, is tried again.
    let ok = (200..300).contains(&code);
    Ok(Outcome {
        ok,
        tempfail: !ok && !(500..600).contains(&code),
        detail: format!("DATA {code} {}", bytes_repr(&text)),
    })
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
    // The answer is in hand; how the connection ends changes nothing.
    let _ = client.command("quit");
    outcome
}
