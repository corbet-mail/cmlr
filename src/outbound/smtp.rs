//! The SMTP server, answering as `aiosmtpd` answers for the Python bridge.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use cmlr::log;
use cmlr::mime::parse_message;
use cmlr::redact::{redact, redact_list, redact_text};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};

use crate::budget::{BUSY, Budget, Hold};
use crate::config::Config;
use crate::relay::{self, Sent};
use crate::stop::Stop;

/// One less than the fewest a provider takes in one request (Postmark and Resend: 50), for the sender in `to`.
const MAX_RECIPIENTS: usize = 49;
const LINE_LIMIT: usize = 1001;
const COMMAND_LIMIT: usize = 512;
/// MAIL may be longer after EHLO: SIZE and SMTPUTF8.
const MAIL_LIMIT: usize = COMMAND_LIMIT + 36;
/// Counted from the last command; it also covers the transfer and the delivery.
const SESSION_TIMEOUT: Duration = Duration::from_secs(300);
const STOPPING: &str = "421 4.3.2 shutting down, try again later";

/// The connection is over: closed, lost or timed out.
struct Gone;

struct Connection {
    stream: TcpStream,
    buffer: Vec<u8>,
    deadline: Instant,
    stop: Stop,
    /// A whole message is in and not yet answered. A stop waits for this connection, and cuts every other one.
    delivering: bool,
}

impl Connection {
    async fn fill(&mut self) -> Result<(), Gone> {
        let mut chunk = [0; 16 * 1024];
        let read = tokio::select! {
            biased;
            () = self.stop.wait() => return Err(Gone),
            read = timeout_at(self.deadline, self.stream.read(&mut chunk)) => read,
        };
        match read {
            Ok(Ok(n)) if n > 0 => {
                self.buffer.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            _ => Err(Gone),
        }
    }

    async fn push(&mut self, reply: &str) -> Result<(), Gone> {
        let line = format!("{reply}\r\n");
        let written = tokio::select! {
            biased;
            written = timeout_at(self.deadline, self.stream.write_all(line.as_bytes())) => written,
            // A client that does not read is not waited for, unless this answers its message.
            () = self.stop.wait(), if !self.delivering => return Err(Gone),
        };
        match written {
            Ok(Ok(())) => Ok(()),
            _ => Err(Gone),
        }
    }

    /// A command line without its ending, or None for one that is too long (and discarded).
    async fn command(&mut self) -> Result<Option<Vec<u8>>, Gone> {
        let mut too_long = false;
        loop {
            if let Some(end) = self.buffer.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=end).collect();
                if too_long || end > LINE_LIMIT {
                    return Ok(None);
                }
                while matches!(line.last(), Some(b'\r' | b'\n')) {
                    line.pop();
                }
                return Ok(Some(line));
            }
            if self.buffer.len() > LINE_LIMIT {
                too_long = true;
                self.buffer.clear();
            }
            self.fill().await?;
        }
    }

    /// The message after DATA, dot-stuffing removed; Err(reply) when it is refused.
    async fn data(
        &mut self,
        limit: usize,
        budget: &Budget,
        hold: &mut Hold,
        announced: Option<usize>,
    ) -> Result<Result<Vec<u8>, &'static str>, Gone> {
        const TOO_LONG: &str = "500 Line too long (see RFC5321 4.5.3.1.6)";
        const TOO_MUCH: &str = "552 Error: Too much mail data";
        // Allocated once: a growing buffer is copied, and leaves up to as much again unused.
        let mut content = Vec::with_capacity(announced.map_or(0, |size| size.min(hold.room)));
        let mut refused: Option<&'static str> = None;
        let mut size = 0;
        // Bytes of the current line that were already dropped for being too long.
        let mut dropped = 0;
        let mut at = 0;
        loop {
            let found = self.buffer[at..]
                .windows(2)
                .position(|w| w == b"\r\n")
                .map(|p| at + p + 2);
            let Some(end) = found else {
                if self.buffer.len() - at > LINE_LIMIT + 1 {
                    refused.get_or_insert(TOO_LONG);
                    let keep = self.buffer.len() - 1;
                    dropped += keep - at;
                    self.buffer.drain(..keep);
                    at = 0;
                } else {
                    self.buffer.drain(..at);
                    at = 0;
                    self.fill().await?;
                }
                continue;
            };
            let line = &self.buffer[at..end];
            if dropped == 0 && line == b".\r\n" {
                self.buffer.drain(..end);
                return Ok(match refused {
                    Some(reply) => Err(reply),
                    None => Ok(content),
                });
            }
            size += dropped + line.len();
            if line.len() - 2 > LINE_LIMIT {
                refused.get_or_insert(TOO_LONG);
            }
            if limit > 0 && size > limit {
                refused.get_or_insert(TOO_MUCH);
            }
            if line.len() > LINE_LIMIT {
                refused.get_or_insert(TOO_LONG);
            }
            if refused.is_none() && content.len() + line.len() > hold.room {
                // Not reading meanwhile holds the client back.
                let room = tokio::select! {
                    biased;
                    () = self.stop.wait() => return Err(Gone),
                    room = budget.take_whole(hold) => room,
                };
                if !room {
                    log::line(log::WARNING, "busy: message deferred");
                    refused = Some(BUSY);
                }
            }
            let line = &self.buffer[at..end];
            if refused.is_none() {
                content.extend_from_slice(line.strip_prefix(b".").unwrap_or(line));
            } else {
                content = Vec::new();
            }
            dropped = 0;
            at = end;
        }
    }

    /// Runs the delivery while watching the connection: a mail server that hangs up stops it, so that no further
    /// provider is tried for a message it will offer again.
    async fn while_connected<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Gone> {
        tokio::pin!(work);
        let mut chunk = [0; 1024];
        loop {
            tokio::select! {
                done = &mut work => return Ok(done),
                read = self.stream.read(&mut chunk) => match read {
                    Ok(n) if n > 0 => {
                        self.buffer.extend_from_slice(&chunk[..n]);
                        // A client that floods while waiting is not worth listening to.
                        if self.buffer.len() > 64 * 1024 {
                            return Err(Gone);
                        }
                    }
                    _ => return Err(Gone),
                },
                _ = tokio::time::sleep_until(self.deadline) => return Err(Gone),
                () = self.stop.wait(), if !self.delivering => return Err(Gone),
            }
        }
    }
}

/// The address at the start of `text`: `<a@b>`, `a@b` or `<>`; returns it and what follows.
fn address(text: &str) -> Option<(String, &str)> {
    if text.is_empty() {
        return Some((String::new(), ""));
    }
    let trimmed = text.trim_start();
    let (angle, mut rest) = match trimmed.strip_prefix('<') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, trimmed),
    };
    if angle {
        if let Some(after) = rest.strip_prefix('>') {
            return Some(("<>".into(), after.trim_start()));
        }
        // An obsolete source route.
        if rest.starts_with('@') {
            rest = rest.split_once(':')?.1;
        }
    }
    // Where the address ends: ">" or, outside angle brackets, the parameters.
    let mut local = String::new();
    let mut domain: Option<String> = None;
    let mut chars = rest.char_indices().peekable();
    let mut end = rest.len();
    let mut space = false;
    while let Some(&(i, c)) = chars.peek() {
        match c {
            ' ' | '\t' => {
                space = true;
                chars.next();
                continue;
            }
            '(' => {
                let mut depth = 0;
                for (_, c) in chars.by_ref() {
                    depth += i32::from(c == '(') - i32::from(c == ')');
                    if depth == 0 {
                        break;
                    }
                }
                space = true;
                continue;
            }
            '>' | ',' | ';' | ':' | ')' | '<' => {
                end = i;
                break;
            }
            '@' => {
                if domain.is_some() {
                    return None;
                }
                domain = Some(String::new());
                chars.next();
                space = false;
                continue;
            }
            _ => {}
        }
        // Words separated by white space: in the local part they are one quoted word, after the domain they are
        // the parameters.
        let in_domain = domain.is_some();
        let target = domain.as_mut().unwrap_or(&mut local);
        if space && !target.is_empty() && !target.ends_with('.') && c != '.' {
            if in_domain {
                end = i;
                break;
            }
            if angle {
                return None;
            }
            target.push(' ');
        }
        space = false;
        chars.next();
        if c == '"' {
            loop {
                match chars.next()?.1 {
                    '"' => break,
                    '\\' => target.push(chars.next()?.1),
                    c => target.push(c),
                }
            }
        } else if c == '[' {
            target.push('[');
            loop {
                let c = chars.next()?.1;
                target.push(c);
                if c == ']' {
                    break;
                }
            }
        } else {
            target.push(c);
        }
    }
    let mut rest = &rest[end..];
    if angle && let Some(after) = rest.strip_prefix('>') {
        rest = after;
    }
    if local.is_empty()
        || domain
            .as_ref()
            .is_some_and(|d| d.is_empty() || d.ends_with('.'))
    {
        return None;
    }
    let local = if local
        .chars()
        .any(|c| c.is_whitespace() || "()<>@,:;\\\"[]".contains(c))
    {
        format!("\"{}\"", local.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        local
    };
    let address = match domain {
        Some(domain) => format!("{local}@{domain}"),
        None => local,
    };
    Some((address, rest.trim_start()))
}

/// `KEY` or `KEY=VALUE` words, keys alphanumeric.
fn parameters(words: &str) -> Option<Vec<(String, Option<String>)>> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for word in words.split_whitespace() {
        let (key, value) = match word.split_once('=') {
            Some((key, value)) if !value.is_empty() => (key, Some(value.to_string())),
            Some(_) => return None,
            None => (word, None),
        };
        if key.is_empty() || !key.chars().all(char::is_alphanumeric) {
            return None;
        }
        out.retain(|(k, _)| k != key);
        out.push((key.to_string(), value));
    }
    Some(out)
}

fn keyword<'a>(arg: &'a str, word: &str) -> Option<&'a str> {
    let head = arg.get(..word.len())?;
    head.eq_ignore_ascii_case(word)
        .then(|| arg[word.len()..].trim())
}

#[derive(Default)]
struct Session {
    greeted: bool,
    extended: bool,
    mail_from: Option<String>,
    rcpts: Vec<String>,
    /// What MAIL announced with SIZE.
    size: Option<usize>,
}

impl Session {
    fn reset(&mut self) {
        self.size = None;
        self.mail_from = None;
        self.rcpts.clear();
    }

    fn syntax(&self, base: &str) -> String {
        if self.extended {
            format!("{base} [SP <mail-parameters>]")
        } else {
            base.to_string()
        }
    }

    fn mail(&mut self, arg: Option<&str>, client: IpAddr, config: &Config) -> String {
        if !self.greeted {
            return "503 Error: send HELO first".into();
        }
        let syntax = self.syntax("501 Syntax: MAIL FROM: <address>");
        let Some(arg) = arg.and_then(|a| keyword(a, "FROM:")) else {
            return syntax;
        };
        let Some((address, rest)) = address(arg) else {
            return "553 5.1.3 Error: malformed address".into();
        };
        if address.is_empty() || (!self.extended && !rest.is_empty()) {
            return syntax;
        }
        if self.mail_from.is_some() {
            return "503 Error: nested MAIL command".into();
        }
        let Some(mut params) = parameters(&rest.to_uppercase()) else {
            return syntax;
        };
        let mut take = |name: &str| {
            let at = params.iter().position(|(k, _)| k == name)?;
            Some(params.remove(at).1)
        };
        if let Some(body) = take("BODY")
            && !matches!(body.as_deref(), Some("7BIT" | "8BITMIME"))
        {
            return "501 Error: BODY can only be one of 7BIT, 8BITMIME".into();
        }
        if let Some(Some(_)) = take("SMTPUTF8") {
            return "501 Error: SMTPUTF8 takes no arguments".into();
        }
        let mut announced = None;
        match take("SIZE") {
            None => {}
            Some(Some(size)) if size.bytes().all(|b| b.is_ascii_digit()) => {
                let too_big = size.parse::<usize>().map_or(true, |s| s > config.max_size);
                if config.max_size > 0 && too_big {
                    return "552 Error: message size exceeds fixed maximum message size".into();
                }
                announced = size.parse().ok();
            }
            Some(_) => return syntax,
        }
        if !params.is_empty() {
            return "555 MAIL FROM parameters not recognized or not implemented".into();
        }
        if !config.client_allowed(client) {
            log::line(
                log::WARNING,
                &format!("rejecting MAIL FROM from disallowed client {client}"),
            );
            return "550 5.7.1 relaying denied".into();
        }
        self.mail_from = Some(address);
        self.size = announced;
        "250 OK".into()
    }

    fn rcpt(&mut self, arg: Option<&str>) -> String {
        if !self.greeted {
            return "503 Error: send HELO first".into();
        }
        if self.mail_from.is_none() {
            return "503 Error: need MAIL command".into();
        }
        let syntax = self.syntax("501 Syntax: RCPT TO: <address>");
        let Some(arg) = arg.and_then(|a| keyword(a, "TO:")) else {
            return syntax;
        };
        let Some((address, rest)) = address(arg) else {
            return "553 5.1.3 Error: malformed address".into();
        };
        if address.is_empty() || (!self.extended && !rest.is_empty()) {
            return syntax;
        }
        match parameters(&rest.to_uppercase()) {
            None => syntax,
            Some(params) if !params.is_empty() => {
                "555 RCPT TO parameters not recognized or not implemented".into()
            }
            // Answered as "later", the rest comes in another transaction: no request is over a provider's limit.
            Some(_) if self.rcpts.len() >= MAX_RECIPIENTS => {
                "452 4.5.3 Error: too many recipients".into()
            }
            Some(_) => {
                self.rcpts.push(address);
                "250 OK".into()
            }
        }
    }
}

/// The answer to a message that no provider is to be asked for any more.
fn stopping() -> String {
    log::line(log::INFO, "stopping; deferring delivery");
    STOPPING.into()
}

/// What the message gets once it has arrived: parse it, then the chain until one provider accepts.
async fn deliver(
    config: &Config,
    content: Vec<u8>,
    mail_from: &str,
    rcpts: &[String],
    stop: &Stop,
) -> String {
    let m = match parse_message(&content, mail_from, rcpts) {
        Ok(m) => m,
        Err(error) => {
            log::line(log::ERROR, "parse failure");
            return format!("451 4.3.0 bridge parse error: {error}");
        }
    };
    drop(content);
    if m.from_email.is_empty() || m.rcpts.is_empty() {
        return "550 5.1.0 missing sender or recipient".into();
    }
    if stop.requested() {
        return stopping();
    }
    let mut chain = config.chain.clone();
    if config.ms_enabled && relay::any_recipient_microsoft(&m.rcpts) {
        chain.retain(|r| *r != config.ms_relay);
        chain.insert(0, config.ms_relay);
    }
    let mut last = "no relay configured".to_string();
    // Returning at the first success is what makes it one provider per message: keep it.
    for one in chain {
        if stop.requested() {
            return stopping();
        }
        let name = one.name();
        let (ok, detail) = match relay::send(config, one, &m, stop).await {
            Ok(Sent::Answer { accepted, detail }) => (accepted, detail),
            Ok(Sent::Stopped) => return stopping(),
            Err(error) => (false, format!("{name} exception: {error}")),
        };
        if ok {
            log::line(
                log::INFO,
                &format!(
                    "delivered via {name}: {} -> {}",
                    redact(&m.from_email),
                    redact_list(&m.rcpts)
                ),
            );
            return format!("250 2.0.0 accepted via {name}");
        }
        log::line(
            log::WARNING,
            &format!("relay {name} failed: {}", redact_text(&detail)),
        );
        last = detail;
    }
    log::line(
        log::ERROR,
        &format!("all relays failed; deferring. last={}", redact_text(&last)),
    );
    "451 4.4.0 all relays failed, will retry".into()
}

pub async fn session(
    stream: TcpStream,
    client: IpAddr,
    config: Arc<Config>,
    budget: Arc<Budget>,
    name: Arc<String>,
    stop: Stop,
) {
    // Accepted just before the listener closed.
    if stop.requested() {
        return;
    }
    let connection = Connection {
        stream,
        buffer: Vec::new(),
        deadline: Instant::now() + SESSION_TIMEOUT,
        stop,
        delivering: false,
    };
    // A lost connection needs nothing: nothing was accepted.
    let _ = talk(connection, client, &config, &budget, &name).await;
}

async fn talk(
    mut connection: Connection,
    client: IpAddr,
    config: &Config,
    budget: &Budget,
    name: &str,
) -> Result<(), Gone> {
    let mut session = Session::default();
    let mut unknown_left = 5;
    connection.push(&format!("220 {name} cmlr ESMTP")).await?;
    loop {
        // Commands already read are not worked off either.
        if connection.stop.requested() {
            return Ok(());
        }
        let Some(line) = connection.command().await? else {
            connection.push("500 Command line too long").await?;
            continue;
        };
        if line.is_empty() {
            connection.push("500 Error: bad syntax").await?;
            continue;
        }
        let (command, arg) = match line.iter().position(|&b| b == b' ') {
            Some(at) => (&line[..at], line[at + 1..].trim_ascii()),
            None => (&line[..], &[][..]),
        };
        if !command.is_ascii() {
            connection.push("500 Error: bad syntax").await?;
            continue;
        }
        let command = String::from_utf8_lossy(command).to_ascii_uppercase();
        let arg = (line.len() > command.len() + 1).then(|| String::from_utf8_lossy(arg));
        let arg = arg.as_deref();
        let limit = if command == "MAIL" && session.extended {
            MAIL_LIMIT
        } else {
            COMMAND_LIMIT
        };
        if line.len() > limit {
            connection.push("500 Command line too long").await?;
            continue;
        }
        let known = [
            "AUTH", "DATA", "EHLO", "EXPN", "HELO", "HELP", "MAIL", "NOOP", "QUIT", "RCPT", "RSET",
            "STARTTLS", "VRFY",
        ];
        if !known.contains(&command.as_str()) {
            unknown_left -= 1;
            if unknown_left < 1 {
                connection
                    .push("502 5.5.1 Too many unrecognized commands, goodbye.")
                    .await?;
                return Ok(());
            }
            connection
                .push(&format!("500 Error: command \"{command}\" not recognized"))
                .await?;
            continue;
        }
        connection.deadline = Instant::now() + SESSION_TIMEOUT;
        let text = arg.filter(|a| !a.is_empty());
        let reply: String = match command.as_str() {
            "HELO" => match text {
                None => "501 Syntax: HELO hostname".into(),
                Some(_) => {
                    session.reset();
                    session.greeted = true;
                    session.extended = false;
                    format!("250 {name}")
                }
            },
            "EHLO" => match text {
                None => "501 Syntax: EHLO hostname".into(),
                Some(_) => {
                    session.reset();
                    session.greeted = true;
                    session.extended = true;
                    let mut lines = vec![format!("250-{name}")];
                    if config.max_size > 0 {
                        lines.push(format!("250-SIZE {}", config.max_size));
                    }
                    lines.extend(["250-8BITMIME", "250-SMTPUTF8", "250 HELP"].map(String::from));
                    lines.join("\r\n")
                }
            },
            "NOOP" => "250 OK".into(),
            "QUIT" => match text {
                Some(_) => "501 Syntax: QUIT".into(),
                None => {
                    connection.push("221 Bye").await?;
                    return Ok(());
                }
            },
            "RSET" => match text {
                Some(_) => "501 Syntax: RSET".into(),
                None => {
                    session.reset();
                    "250 OK".into()
                }
            },
            "MAIL" => session.mail(arg, client, config),
            "RCPT" => session.rcpt(arg),
            "DATA" => {
                if !session.greeted {
                    "503 Error: send HELO first".into()
                } else if session.rcpts.is_empty() {
                    "503 Error: need RCPT command".into()
                } else if text.is_some() {
                    "501 Syntax: DATA".into()
                } else if let Some(mut hold) = connection
                    .while_connected(budget.take(session.size))
                    .await?
                {
                    connection
                        .push("354 End data with <CR><LF>.<CR><LF>")
                        .await?;
                    let data = connection
                        .data(config.max_size, budget, &mut hold, session.size)
                        .await?;
                    // From here to the answer a stop waits.
                    connection.delivering = data.is_ok();
                    let reply = match data {
                        Err(refused) => refused.to_string(),
                        Ok(_) if !config.client_allowed(client) => {
                            log::line(
                                log::WARNING,
                                &format!("rejecting DATA from disallowed client {client}"),
                            );
                            "550 5.7.1 relaying denied".into()
                        }
                        Ok(_) if connection.stop.requested() => STOPPING.into(),
                        Ok(content) => {
                            let mail_from = session.mail_from.clone().unwrap_or_default();
                            let stop = connection.stop.clone();
                            connection
                                .while_connected(deliver(
                                    config,
                                    content,
                                    &mail_from,
                                    &session.rcpts,
                                    &stop,
                                ))
                                .await?
                        }
                    };
                    session.reset();
                    reply
                } else {
                    log::line(log::WARNING, "busy: message deferred");
                    session.reset();
                    BUSY.into()
                }
            }
            "VRFY" => match text {
                None => "501 Syntax: VRFY <address>".into(),
                Some(arg) => match address(arg) {
                    None => format!("502 Could not VRFY {arg}"),
                    Some(_) => {
                        "252 Cannot VRFY user, but will accept message and attempt delivery".into()
                    }
                },
            },
            "HELP" => {
                let syntax = match text.map(str::to_uppercase).as_deref() {
                    Some("EHLO") => Some("EHLO hostname"),
                    Some("HELO") => Some("HELO hostname"),
                    Some("HELP") => Some("HELP [command]"),
                    Some("NOOP") => Some("NOOP [ignored]"),
                    Some("QUIT") => Some("QUIT"),
                    Some("RSET") => Some("RSET"),
                    Some("VRFY") => Some("VRFY <address>"),
                    Some("AUTH") => Some("AUTH <mechanism>"),
                    _ => None,
                };
                match syntax {
                    Some(syntax) => format!("250 Syntax: {syntax}"),
                    None => format!(
                        "{} Supported commands: AUTH EHLO HELO HELP MAIL NOOP QUIT RCPT RSET VRFY",
                        if text.is_some() { 501 } else { 250 }
                    ),
                }
            }
            "STARTTLS" => match text {
                Some(_) => "501 Syntax: STARTTLS".into(),
                None => "454 TLS not available".into(),
            },
            "AUTH" => {
                if !session.greeted {
                    "503 Error: send EHLO first".into()
                } else if !session.extended {
                    "500 Error: command 'AUTH' not recognized".into()
                } else {
                    "538 5.7.11 Encryption required for requested authentication mechanism".into()
                }
            }
            _ => "502 EXPN not implemented".into(),
        };
        connection.push(&reply).await?;
        connection.delivering = false;
    }
}
