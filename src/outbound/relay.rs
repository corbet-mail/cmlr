//! The providers: what each is sent and what counts as accepted.

use crate::stop::Stop;
use crate::upload::{Cut, Piece, upload};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::SocketAddr;

use bytes::Bytes;
use cmlr::mime::{Message, Text};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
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

const NOT_SERIALISABLE: &str = "Object of type bytes is not JSON serializable";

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

fn text_of(body: &Option<Text>, slots: &mut Slots) -> Result<Option<Value>, String> {
    match body {
        None => Ok(None),
        Some(Text::Str(s)) => Ok(Some(slots.put(Piece::Escaped(s.clone())))),
        Some(Text::Bytes(_)) => Err(NOT_SERIALISABLE.into()),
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

fn sender(m: &Message) -> String {
    if m.from_name.is_empty() {
        m.from_email.clone()
    } else {
        format!("{} <{}>", m.from_name, m.from_email)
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

/// MailerSend takes no more in `cc` and in `bcc`.
const MAILERSEND_HIDDEN: usize = 10;

fn mailersend_id_ok(id: &str) -> bool {
    (1..=998).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@=<>(~!#$%^&*+)-[]".contains(&b))
}

/// The request body for one provider. Each of them is told what its API can carry and no more.
pub fn body(relay: Relay, m: &Message) -> Result<Vec<Piece>, String> {
    let mut slots = Slots::new();
    let text = text_of(&m.text, &mut slots)?;
    let html = text_of(&m.html, &mut slots)?;
    let mut body = Map::new();
    let objects =
        |list: &[String]| -> Vec<Value> { list.iter().map(|r| json!({"email": r})).collect() };
    match relay {
        // No Threading headers (the API refuses standard headers) and no calendar or inline parts (no content
        // type field, no cid).
        Relay::Brevo => {
            body.insert("sender".into(), from_object(m));
            body.insert("to".into(), objects(&m.to).into());
            put_list(&mut body, "cc", objects(&m.cc));
            put_list(&mut body, "bcc", objects(&m.bcc));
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
            body.insert("to".into(), objects(&m.to).into());
            put_list(&mut body, "cc", objects(&m.cc));
            put_list(&mut body, "bcc", objects(&m.bcc));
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
            body.insert("to".into(), m.to.clone().into());
            put_list(&mut body, "cc", strings(&m.cc));
            put_list(&mut body, "bcc", strings(&m.bcc));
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
            body.insert("to".into(), m.to.clone().into());
            put_list(&mut body, "cc", strings(&m.cc));
            put_list(&mut body, "bcc", strings(&m.bcc));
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
            body.insert("To".into(), m.to.join(",").into());
            for (key, list) in [("Cc", &m.cc), ("Bcc", &m.bcc)] {
                put(&mut body, key, (!list.is_empty()).then(|| list.join(",")));
            }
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

/// Whether the answer means "accepted".
fn accepted(relay: Relay, status: u16, answer: &[u8]) -> bool {
    let field = |path: &[&str]| -> Option<f64> {
        let mut value: Value = serde_json::from_slice(answer).ok()?;
        for key in path {
            value = value.get_mut(key)?.take();
        }
        value
            .as_f64()
            .or_else(|| value.as_bool().map(|b| f64::from(u8::from(b))))
    };
    match relay {
        Relay::Brevo | Relay::Resend => matches!(status, 200 | 201),
        // 202 with this warning: every recipient is on the provider's block list and nothing is sent.
        Relay::Mailersend => {
            matches!(status, 200 | 202) && !answer.windows(16).any(|w| w == b"\"ALL_SUPPRESSED\"")
        }
        Relay::Smtp2go => status == 200 && field(&["data", "succeeded"]).is_some_and(|n| n >= 1.0),
        Relay::Postmark => status == 200 && field(&["ErrorCode"]) == Some(0.0),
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

/// What came of asking one provider.
pub enum Sent {
    Answer {
        accepted: bool,
        detail: String,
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

/// One send; Err for what the Python program raised.
pub async fn send(config: &Config, relay: Relay, m: &Message, stop: &Stop) -> Result<Sent, String> {
    if relay == Relay::Mailersend && m.cc.len().max(m.bcc.len()) > MAILERSEND_HIDDEN {
        return Ok(Sent::Answer {
            accepted: false,
            detail: "mailersend: too many cc or bcc recipients".into(),
        });
    }
    let host = relay.host();
    // Two APIs are IPv4 only; an IPv6-only host reaches them through NAT64.
    let synthesized = match relay {
        Relay::Smtp2go | Relay::Postmark => crate::nat64::resolve(&config.nat64, host).await?,
        _ => None,
    };
    let body = body(relay, m)?;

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
    let mut answer = Vec::new();
    loop {
        match tokio::time::timeout(config.timeout, response.chunk()).await {
            Err(_) => return Err("timed out".into()),
            Ok(Err(error)) => return Err(causes(&error)),
            Ok(Ok(Some(chunk))) => answer.extend_from_slice(&chunk),
            Ok(Ok(None)) => break,
        }
    }
    let start: String = String::from_utf8_lossy(&answer).chars().take(200).collect();
    Ok(Sent::Answer {
        accepted: accepted(relay, status, &answer),
        detail: format!("{} {status}: {start}", relay.name()),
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
