//! The providers: what each is sent and what counts as accepted.
//!
//! A little over 600 lines because for each provider the request and the reading of its answer belong side by side.

use crate::stop::Stop;
use crate::upload::{Cut, Piece, upload};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::SocketAddr;

use bytes::Bytes;
use cmlr::mime::Message;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap};
use serde_json::{Map, Value, json};

use crate::config::Config;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Relay {
    Brevo,
    Resend,
    Mailersend,
    Smtp2go,
    Postmark,
}

impl Relay {
    pub fn name(self) -> &'static str {
        match self {
            Relay::Brevo => "brevo",
            Relay::Resend => "resend",
            Relay::Mailersend => "mailersend",
            Relay::Smtp2go => "smtp2go",
            Relay::Postmark => "postmark",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [
            Relay::Brevo,
            Relay::Resend,
            Relay::Mailersend,
            Relay::Smtp2go,
            Relay::Postmark,
        ]
        .into_iter()
        .find(|r| r.name() == name)
    }

    fn host(self) -> &'static str {
        match self {
            Relay::Brevo => "api.brevo.com",
            Relay::Resend => "api.resend.com",
            Relay::Mailersend => "api.mailersend.com",
            Relay::Smtp2go => "api.smtp2go.com",
            Relay::Postmark => "api.postmarkapp.com",
        }
    }

    /// Its API has no content type for a part, and so no calendar invitation.
    pub fn takes_calendar(self) -> bool {
        !matches!(self, Relay::Brevo | Relay::Mailersend)
    }

    /// A picture in the text, named by its Content-ID.
    pub fn takes_inlines(self) -> bool {
        self != Relay::Brevo
    }

    /// Whether its API takes every kind of part the message has.
    pub fn carries(self, m: &Message) -> bool {
        (m.calendar.is_empty() || self.takes_calendar())
            && (m.inlines.is_empty() || self.takes_inlines())
    }

    fn path(self) -> &'static str {
        match self {
            Relay::Brevo => "/v3/smtp/email",
            Relay::Resend => "/emails",
            Relay::Mailersend => "/v1/email",
            Relay::Smtp2go => "/v3/email/send",
            Relay::Postmark => "/email",
        }
    }
}

/// The large contents of a request. The JSON is written with a marker where each belongs and cut there.
struct Slots {
    /// Not to be guessed, so that no message can spell a marker.
    nonce: u64,
    pieces: Vec<Option<Piece>>,
}

impl Slots {
    fn new() -> Self {
        Slots {
            nonce: RandomState::new().build_hasher().finish(),
            pieces: Vec::new(),
        }
    }

    fn put(&mut self, piece: Piece) -> Value {
        self.pieces.push(Some(piece));
        format!("\u{1}{}.{}\u{1}", self.nonce, self.pieces.len() - 1).into()
    }

    fn base64(&mut self, data: &Bytes) -> Value {
        self.put(Piece::Base64(data.clone()))
    }

    /// The body in pieces, found in one pass; None when a marker is not there exactly once.
    fn cut(mut self, json: Vec<u8>) -> Option<Vec<Piece>> {
        let json = Bytes::from(json);
        let text = std::str::from_utf8(&json).ok()?;
        let begin = format!("\\u0001{}.", self.nonce);
        let end = "\\u0001";
        let mut pieces = Vec::with_capacity(2 * self.pieces.len() + 1);
        let mut from = 0;
        let mut found = 0;
        while let Some(at) = text[from..].find(&begin).map(|at| from + at) {
            let number = at + begin.len();
            let length = text[number..].find(end)?;
            let slot: usize = text[number..number + length].parse().ok()?;
            pieces.push(Piece::Plain(json.slice(from..at)));
            pieces.push(self.pieces.get_mut(slot)?.take()?);
            found += 1;
            from = number + length + end.len();
        }
        pieces.push(Piece::Plain(json.slice(from..)));
        (found == self.pieces.len()).then_some(pieces)
    }
}

fn threading(m: &Message) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if !m.in_reply_to.is_empty() {
        out.push(("In-Reply-To", m.in_reply_to.clone()));
    }
    if !m.references.is_empty() {
        out.push(("References", m.references.join(" ")));
    }
    out
}

/// `Name <address>`. A name with a character that means something in an address list is quoted, so that it cannot
/// become an address of its own.
fn sender(m: &Message) -> String {
    let name = &m.from_name;
    if name.is_empty() {
        m.from_email.clone()
    } else if name.contains(|c| "()<>[]:;@\\,.\"".contains(c)) {
        let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{quoted}\" <{}>", m.from_email)
    } else {
        format!("{name} <{}>", m.from_email)
    }
}

fn from_object(m: &Message) -> Value {
    let name = if m.from_name.is_empty() {
        &m.from_email
    } else {
        &m.from_name
    };
    json!({"email": m.from_email, "name": name})
}

fn put(body: &mut Map<String, Value>, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        body.insert(key.into(), value.into());
    }
}

fn put_list(body: &mut Map<String, Value>, key: &str, list: Vec<Value>) {
    if !list.is_empty() {
        body.insert(key.into(), list.into());
    }
}

fn strings(list: &[String]) -> Vec<Value> {
    list.iter().map(|r| r.as_str().into()).collect()
}

/// MailerSend takes no more in `cc`.
const MAILERSEND_CC: usize = 10;

fn mailersend_id_ok(id: &str) -> bool {
    (1..=998).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@=<>(~!#$%^&*+)-[]".contains(&b))
}

/// The request body for one provider. Each of them is told what its API can carry and no more. Whom it goes to is
/// `to` and `cc` alone: a hidden recipient has a request of their own, as its one `to`.
pub fn body(relay: Relay, m: &Message, to: &[String], cc: &[String]) -> Result<Vec<Piece>, String> {
    let mut slots = Slots::new();
    let text = (m.text.as_ref()).map(|t| slots.put(Piece::Escaped(t.clone())));
    let html = (m.html.as_ref()).map(|t| slots.put(Piece::Escaped(t.clone())));
    let mut body = Map::new();
    let objects =
        |list: &[String]| -> Vec<Value> { list.iter().map(|r| json!({"email": r})).collect() };
    match relay {
        // No Threading headers (the API refuses standard headers) and no calendar or inline parts (no content
        // type field, no cid).
        Relay::Brevo => {
            body.insert("sender".into(), from_object(m));
            body.insert("to".into(), objects(to).into());
            put_list(&mut body, "cc", objects(cc));
            body.insert("subject".into(), m.subject.clone().into());
            put(&mut body, "htmlContent", html);
            put(&mut body, "textContent", text);
            put(
                &mut body,
                "replyTo",
                m.reply_to.as_ref().map(|r| json!({"email": r})),
            );
            let attachments = m
                .attachments
                .iter()
                .map(|a| json!({"name": a.filename, "content": slots.base64(&a.data)}))
                .collect();
            put_list(&mut body, "attachment", attachments);
        }
        // Its id fields take a narrower character set than RFC 5322; other ids are left out. No calendar parts.
        Relay::Mailersend => {
            body.insert("from".into(), from_object(m));
            body.insert("to".into(), objects(to).into());
            put_list(&mut body, "cc", objects(cc));
            body.insert("subject".into(), m.subject.clone().into());
            put(&mut body, "text", text);
            put(&mut body, "html", html);
            put(
                &mut body,
                "reply_to",
                m.reply_to.as_ref().map(|r| json!({"email": r})),
            );
            put(
                &mut body,
                "in_reply_to",
                mailersend_id_ok(&m.in_reply_to).then(|| m.in_reply_to.clone()),
            );
            let references = m
                .references
                .iter()
                .filter(|r| mailersend_id_ok(r))
                .map(|r| r.clone().into())
                .collect();
            put_list(&mut body, "references", references);
            let mut attachments: Vec<Value> = m
                .attachments
                .iter()
                .map(|a| json!({"content": slots.base64(&a.data), "filename": a.filename, "disposition": "attachment"}))
                .collect();
            attachments.extend(
                m.inlines.iter().map(|i| {
                    json!({"content": slots.base64(&i.data), "filename": i.filename, "disposition": "inline", "id": i.content_id})
                })
            );
            put_list(&mut body, "attachments", attachments);
        }
        Relay::Resend => {
            body.insert("from".into(), sender(m).into());
            body.insert("to".into(), strings(to).into());
            put_list(&mut body, "cc", strings(cc));
            body.insert("subject".into(), m.subject.clone().into());
            put(&mut body, "text", text);
            put(&mut body, "html", html);
            put(&mut body, "reply_to", m.reply_to.clone());
            let headers: Map<String, Value> = threading(m)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.into()))
                .collect();
            put(
                &mut body,
                "headers",
                (!headers.is_empty()).then_some(headers),
            );
            let mut attachments: Vec<Value> = m
                .attachments
                .iter()
                .map(|a| json!({"filename": a.filename, "content": slots.base64(&a.data)}))
                .collect();
            attachments.extend(
                m.calendar.iter().map(|c| {
                    json!({"filename": c.filename, "content": slots.base64(&c.data), "content_type": c.content_type})
                })
            );
            attachments.extend(m.inlines.iter().map(|i| {
                json!({"filename": i.filename, "content": slots.base64(&i.data),
                           "content_type": i.content_type, "content_id": i.content_id})
            }));
            put_list(&mut body, "attachments", attachments);
        }
        // Inline parts are referenced by file name, so the Content-ID is the file name.
        Relay::Smtp2go => {
            body.insert("sender".into(), sender(m).into());
            // Otherwise the answer does not say whether the message was sent; the provider has announced to change
            // the default.
            body.insert("fastaccept".into(), false.into());
            body.insert("to".into(), strings(to).into());
            put_list(&mut body, "cc", strings(cc));
            body.insert("subject".into(), m.subject.clone().into());
            put(&mut body, "text_body", text);
            put(&mut body, "html_body", html);
            let custom = m
                .reply_to
                .iter()
                .map(|r| ("Reply-To", r.clone()))
                .chain(threading(m))
                .map(|(k, v)| json!({"header": k, "value": v}))
                .collect();
            put_list(&mut body, "custom_headers", custom);
            let mut attachments: Vec<Value> = m
                .attachments
                .iter()
                .map(|a| json!({"filename": a.filename, "fileblob": slots.base64(&a.data), "mimetype": a.content_type}))
                .collect();
            attachments.extend(
                m.calendar.iter().map(|c| {
                    json!({"filename": c.filename, "fileblob": slots.base64(&c.data), "mimetype": c.content_type})
                })
            );
            put_list(&mut body, "attachments", attachments);
            let inlines = m
                .inlines
                .iter()
                .map(|i| json!({"filename": i.content_id, "fileblob": slots.base64(&i.data), "mimetype": i.content_type}))
                .collect();
            put_list(&mut body, "inlines", inlines);
        }
        // The one provider that keeps our Message-ID.
        Relay::Postmark => {
            body.insert("From".into(), sender(m).into());
            body.insert("To".into(), to.join(",").into());
            put(&mut body, "Cc", (!cc.is_empty()).then(|| cc.join(",")));
            body.insert("Subject".into(), m.subject.clone().into());
            body.insert("MessageStream".into(), "outbound".into());
            put(&mut body, "TextBody", text);
            put(&mut body, "HtmlBody", html);
            put(&mut body, "ReplyTo", m.reply_to.clone());
            let headers = (!m.message_id.is_empty())
                .then(|| ("Message-ID", m.message_id.clone()))
                .into_iter()
                .chain(threading(m))
                .map(|(k, v)| json!({"Name": k, "Value": v}))
                .collect();
            put_list(&mut body, "Headers", headers);
            let mut attachments: Vec<Value> = m
                .attachments
                .iter()
                .map(|a| json!({"Name": a.filename, "Content": slots.base64(&a.data), "ContentType": a.content_type}))
                .collect();
            attachments.extend(m.calendar.iter().map(|c| {
                json!({"Name": c.filename, "Content": slots.base64(&c.data),
                           "ContentType": c.content_type, "Disposition": "inline"})
            }));
            attachments.extend(
                m.inlines.iter().map(|i| {
                    json!({"Name": i.filename, "Content": slots.base64(&i.data), "ContentType": i.content_type,
                           "ContentID": format!("cid:{}", i.content_id)})
                })
            );
            put_list(&mut body, "Attachments", attachments);
        }
    }
    let json = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    drop(body);
    slots.cut(json).ok_or_else(|| "a marker is lost".into())
}

/// Who of `rcpts` an answer does not accept. None when it accepts nobody, or does not say who it leaves out: then
/// everybody is still to be sent to, since a mail twice is better than a mail never. Only the answer the provider
/// documents for success counts, with the id of what it took.
fn refused(
    relay: Relay,
    status: u16,
    headers: &HeaderMap,
    answer: &[u8],
    rcpts: &[&str],
) -> Option<Vec<String>> {
    let json: Value = serde_json::from_slice(answer).unwrap_or_default();
    let text = |value: &Value| value.as_str().is_some_and(|s| !s.is_empty());
    let listed = |name: &str| {
        let mine = |r: &&&str| r.eq_ignore_ascii_case(name);
        rcpts.iter().find(mine).map(|r| (*r).to_string())
    };
    match relay {
        Relay::Brevo => (matches!(status, 200 | 201)
            && (text(&json["messageId"])
                || json["messageIds"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty() && ids.iter().all(text))))
        .then(Vec::new),
        Relay::Resend => (matches!(status, 200 | 201) && text(&json["id"])).then(Vec::new),
        // 202 and the id of the message. Warnings name the recipients it leaves out; without an id nothing is sent,
        // and with sending paused nothing is sent either.
        Relay::Mailersend => {
            let id = headers.get("x-message-id").is_some_and(|v| !v.is_empty());
            if status != 202 || !id || headers.contains_key("x-send-paused") {
                return None;
            }
            if answer.trim_ascii().is_empty() {
                return Some(Vec::new());
            }
            let mut left_out = Vec::new();
            for warning in json["warnings"].as_array()? {
                if warning["type"] != "SOME_SUPPRESSED" {
                    return None;
                }
                let named = warning["recipients"].as_array()?;
                if named.is_empty() {
                    return None;
                }
                for one in named {
                    left_out.push(listed(one["email"].as_str()?)?);
                }
            }
            Some(left_out)
        }
        // Its count is of messages, not of recipients, and its failures are sentences: any failure means nobody.
        Relay::Smtp2go => {
            let data = &json["data"];
            (status == 200
                && data["succeeded"].as_u64().is_some_and(|n| n >= 1)
                && data["failed"].as_u64() == Some(0)
                && text(&data["email_id"]))
            .then(Vec::new)
        }
        // "OK", or a sentence that names who it will not deliver to. One sentence comes without an ErrorCode: the
        // message is taken, and asking another provider would send it twice.
        Relay::Postmark => {
            let delayed = json["ErrorCode"].is_null()
                && json["Message"] == "Message accepted, but delivery may be delayed.";
            let code = json["ErrorCode"].as_i64() == Some(0);
            if status != 200 || !(code || delayed) || !text(&json["MessageID"]) {
                return None;
            }
            if delayed {
                return Some(Vec::new());
            }
            let message = match &json["Message"] {
                Value::Null => return Some(Vec::new()),
                message => message.as_str()?.to_ascii_lowercase(),
            };
            if message == "ok" {
                return Some(Vec::new());
            }
            let named: Vec<String> = rcpts
                .iter()
                .filter(|r| message.contains(&r.to_ascii_lowercase()))
                .map(|r| (*r).to_string())
                .collect();
            (!named.is_empty()).then_some(named)
        }
    }
}

fn causes(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out
}

/// No provider's answer is near this; one that is, is not read to its end.
const MAX_ANSWER: usize = 256 * 1024;

/// What came of asking one provider.
pub enum Sent {
    /// `refused` as the function of that name says; the text of the answer is not kept, as it may name people.
    Answer {
        status: u16,
        refused: Option<Vec<String>>,
    },
    /// Not asked, because the program is stopping.
    Stopped,
}

/// Err when no client can be built, which is so without the system's certificate authorities: then no provider could
/// ever be asked, and every mail would be put off. Said at the start instead.
pub fn check_client() -> Result<(), String> {
    reqwest::Client::builder()
        .build()
        .map(drop)
        .map_err(|e| causes(&e))
}

/// One request to one provider, for `to` and `cc`; Err when no answer came. `once` is the key under which the same
/// request counts once at a provider that knows such a key.
pub async fn send(
    config: &Config,
    relay: Relay,
    m: &Message,
    to: &[String],
    cc: &[String],
    once: Option<&str>,
    stop: &Stop,
) -> Result<Sent, String> {
    if relay == Relay::Mailersend && cc.len() > MAILERSEND_CC {
        return Ok(Sent::Answer {
            status: 422,
            refused: None,
        });
    }
    let host = relay.host();
    // Two APIs are IPv4 only; an IPv6-only host reaches them through NAT64.
    let synthesized = match relay {
        Relay::Smtp2go | Relay::Postmark => crate::nat64::resolve(&config.nat64, host).await?,
        _ => None,
    };
    let body = body(relay, m, to, cc)?;

    let mut builder = reqwest::Client::builder()
        .connect_timeout(config.timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("cmlr-outbound-bridge/", env!("CARGO_PKG_VERSION")));
    if let Some(address) = synthesized {
        // Connect to the synthesized address; the name stays in SNI and Host.
        builder = builder
            .no_proxy()
            .resolve(host, SocketAddr::from((address, 443)));
    }
    let client = builder.build().map_err(|e| causes(&e))?;

    let key = config.key(relay);
    let request = client
        .post(format!("https://{host}{}", relay.path()))
        .header(CONTENT_TYPE, "application/json");
    let request = match relay {
        Relay::Brevo => request
            .header("api-key", key)
            .header(ACCEPT, "application/json"),
        Relay::Mailersend | Relay::Resend => request.header(AUTHORIZATION, format!("Bearer {key}")),
        Relay::Smtp2go => request
            .header("X-Smtp2go-Api-Key", key)
            .header(ACCEPT, "application/json"),
        Relay::Postmark => request
            .header("X-Postmark-Server-Token", key)
            .header(ACCEPT, "application/json"),
    };
    let request = match once {
        Some(once) if relay == Relay::Resend => request.header("Idempotency-Key", once),
        _ => request,
    };
    let (body, progress) = upload(body);
    // The NAT64 lookup above may have taken seconds.
    if stop.requested() {
        return Ok(Sent::Stopped);
    }
    let sending = request.body(reqwest::Body::wrap(body)).send();
    let mut response = match progress.bound(sending, config.timeout, stop).await {
        Ok(response) => response.map_err(|e| causes(&e))?,
        Err(Cut::Stopped) => return Ok(Sent::Stopped),
        Err(Cut::TimedOut) => return Err("timed out".into()),
    };
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    // The whole answer within a few timeouts, however it trickles: each piece has one, as an answer that is merely
    // slow stands for a mail that was sent, and giving it up would send it again.
    let read = async {
        let mut answer = Vec::new();
        loop {
            let piece = tokio::time::timeout(config.timeout, response.chunk())
                .await
                .map_err(|_| "timed out".to_string())?;
            let Some(chunk) = piece.map_err(|e| causes(&e))? else {
                break;
            };
            if answer.len() + chunk.len() > MAX_ANSWER {
                return Err("the answer is too long".to_string());
            }
            answer.extend_from_slice(&chunk);
        }
        Ok(answer)
    };
    let answer = tokio::time::timeout(config.timeout * 3, read)
        .await
        .map_err(|_| "timed out".to_string())??;
    let rcpts: Vec<&str> = to.iter().chain(cc).map(String::as_str).collect();
    Ok(Sent::Answer {
        status,
        refused: refused(relay, status, &headers, &answer, &rcpts),
    })
}

/// Mail to Microsoft's consumer domains goes to the routing relay first.
const MS_DOMAINS: [&str; 17] = [
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "passport.com",
    "windowslive.com",
    "outlook.co.uk",
    "hotmail.co.uk",
    "live.co.uk",
    "hotmail.fr",
    "outlook.fr",
    "live.fr",
    "hotmail.de",
    "outlook.de",
    "live.de",
    "hotmail.it",
    "hotmail.es",
];

pub fn any_recipient_microsoft(rcpts: &[String]) -> bool {
    rcpts.iter().any(|r| {
        let Some((_, domain)) = r.rsplit_once('@') else {
            return false;
        };
        let domain = domain.to_lowercase();
        let domain = domain.trim_end_matches('.');
        MS_DOMAINS.contains(&domain)
    })
}
