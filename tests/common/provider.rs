//! The providers, faked: a CONNECT proxy that answers TLS itself under a throwaway authority. Both bridges are
//! pointed at it with HTTPS_PROXY and SSL_CERT_FILE, so both run unmodified.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::Value;

pub const HOSTS: [(&str, &str); 5] = [
    ("brevo", "api.brevo.com"),
    ("resend", "api.resend.com"),
    ("mailersend", "api.mailersend.com"),
    ("smtp2go", "api.smtp2go.com"),
    ("postmark", "api.postmarkapp.com"),
];

/// What a provider does with one request.
#[derive(Clone, Debug)]
pub enum Act {
    /// Accepts, as that provider says so.
    Accept,
    Answer(u16, &'static str),
    /// This status and body, with these header lines, each ended by CR LF.
    With(u16, &'static str, &'static str),
    Redirect(u16),
    /// Reads the request and closes.
    CloseAfterRequest,
    HalfStatus,
    HalfBody,
    /// Accepts, after this long.
    Late(Duration),
    /// Stops reading this long before the request and again before the answer.
    SlowUpload(Duration),
    /// The proxy will not connect.
    Unreachable,
    /// A certificate from another authority.
    UntrustedCertificate,
    /// Never answers.
    Silent,
    /// Accepts the connection only after this long.
    SlowConnect(Duration),
    /// This answer, after this long.
    LateAnswer(Duration, u16),
    /// Accepts; the headers of the answer and each half of its body come after this long.
    SlowBody(Duration),
    /// Accepts; the answer comes in ten pieces, each after this long.
    Trickle(Duration),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    pub relay: String,
    pub line: String,
    pub key: String,
    pub body: Value,
}

#[derive(Default)]
struct State {
    scripts: HashMap<String, VecDeque<Act>>,
    received: Vec<Received>,
    /// The Idempotency-Key of each request read, kept apart: only one of the two programs sends it.
    once: Vec<Option<String>>,
    /// Requests that were read, whether or not an answer could be given.
    unanswered: usize,
}

#[derive(Clone)]
pub struct Providers {
    pub proxy: String,
    pub ca_file: PathBuf,
    state: Arc<Mutex<State>>,
}

#[allow(deprecated)]
fn tls(names: &[String], authority: &str) -> (Arc<ServerConfig>, String) {
    let ca_key = KeyPair::generate().expect("key");
    let mut ca = CertificateParams::new(Vec::new()).expect("params");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(rcgen::DnType::CommonName, authority);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca.self_signed(&ca_key).expect("ca");
    let issuer = Issuer::new(ca, ca_key);
    let key = KeyPair::generate().expect("key");
    let mut leaf = CertificateParams::new(names.to_vec()).expect("params");
    leaf.use_authority_key_identifier_extension = true;
    let leaf = leaf.signed_by(&key, &issuer).expect("leaf");
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .expect("config");
    (Arc::new(config), ca_cert.pem())
}

/// Status, body and extra header lines as each provider documents an accepted message.
fn success(relay: &str) -> (u16, &'static str, &'static str) {
    match relay {
        "brevo" => (201, r#"{"messageId": "<1@relay.test>"}"#, ""),
        "resend" => (200, r#"{"id": "1"}"#, ""),
        "mailersend" => (202, "", "x-message-id: 1\r\n"),
        "smtp2go" => (
            200,
            r#"{"data": {"succeeded": 1, "failed": 0, "failures": [], "email_id": "1"}}"#,
            "",
        ),
        _ => (
            200,
            r#"{"ErrorCode": 0, "Message": "OK", "MessageID": "1"}"#,
            "",
        ),
    }
}

impl Providers {
    pub fn start() -> Providers {
        let names: Vec<String> = HOSTS.iter().map(|h| h.1.to_string()).collect();
        let (trusted, ca_pem) = tls(&names, "test authority");
        let (untrusted, _) = tls(&names, "another authority");
        let listener = super::listen();
        let proxy = format!("http://{}", listener.local_addr().expect("address"));
        let ca_file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "cmlr-ca-{}-{}.pem",
            std::process::id(),
            listener.local_addr().expect("address").port()
        ));
        std::fs::write(&ca_file, ca_pem).expect("ca file");
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (state, trusted, untrusted) =
                    (shared.clone(), trusted.clone(), untrusted.clone());
                std::thread::spawn(move || serve(stream, &state, trusted, untrusted));
            }
        });
        Providers {
            proxy,
            ca_file,
            state,
        }
    }

    /// The next requests to a provider get these; after them it accepts.
    pub fn script(&self, relay: &str, acts: &[Act]) {
        self.state
            .lock()
            .unwrap()
            .scripts
            .insert(relay.into(), acts.iter().cloned().collect());
    }

    pub fn received(&self) -> Vec<Received> {
        self.state.lock().unwrap().received.clone()
    }

    pub fn keys(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().once.clone()
    }

    pub fn reset(&self) {
        *self.state.lock().unwrap() = State::default();
    }
}

fn serve(
    stream: TcpStream,
    state: &Mutex<State>,
    trusted: Arc<ServerConfig>,
    untrusted: Arc<ServerConfig>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line.trim().is_empty() {
            break;
        }
    }
    let target = first.split_whitespace().nth(1).unwrap_or("");
    let host = target.split(':').next().unwrap_or("");
    let Some((relay, _)) = HOSTS.iter().find(|h| h.1 == host) else {
        return;
    };
    let act = state
        .lock()
        .unwrap()
        .scripts
        .get_mut(*relay)
        .and_then(VecDeque::pop_front)
        .unwrap_or(Act::Accept);
    let mut stream = reader.into_inner();
    let record = |key: String, line: String, body: Value| {
        state.lock().unwrap().received.push(Received {
            relay: relay.to_string(),
            line,
            key,
            body,
        });
    };
    if matches!(act, Act::Unreachable) {
        record(String::new(), "CONNECT refused".into(), Value::Null);
        super::write_all(
            &mut stream,
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
        );
        return;
    }
    if let Act::SlowConnect(pause) = act {
        std::thread::sleep(pause);
    }
    super::write_all(&mut stream, b"HTTP/1.1 200 Connection established\r\n\r\n");
    let config = if matches!(act, Act::UntrustedCertificate) {
        record(String::new(), "TLS not trusted".into(), Value::Null);
        untrusted
    } else {
        trusted
    };
    let Ok(connection) = ServerConnection::new(config) else {
        return;
    };
    let mut tls = StreamOwned::new(connection, stream);
    if let Act::SlowUpload(pause) = act {
        while tls.conn.is_handshaking() {
            if tls.conn.complete_io(&mut tls.sock).is_err() {
                return;
            }
        }
        std::thread::sleep(pause);
    }
    let Some((line, headers, body)) = super::read_http(&mut tls) else {
        return;
    };
    let key = [
        "api-key",
        "authorization",
        "x-smtp2go-api-key",
        "x-postmark-server-token",
    ]
    .iter()
    .find_map(|name| headers.iter().find(|h| h.0 == *name))
    .map(|h| format!("{}: {}", h.0, h.1))
    .unwrap_or_default();
    let host = headers
        .iter()
        .find(|h| h.0 == "host")
        .map(|h| h.1.clone())
        .unwrap_or_default();
    let content_type = headers
        .iter()
        .find(|h| h.0 == "content-type")
        .map(|h| h.1.clone())
        .unwrap_or_default();
    state.lock().unwrap().once.push(
        headers
            .iter()
            .find(|h| h.0 == "idempotency-key")
            .map(|h| h.1.clone()),
    );
    record(
        key,
        format!("{line} host={host} type={content_type}"),
        serde_json::from_slice(&body).unwrap_or(Value::Null),
    );
    let answer = |status: u16, body: &str, extra: &str| {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
            body.len()
        )
    };
    if let Act::SlowBody(pause) = act {
        let (status, body, extra) = success(relay);
        let reply = answer(status, body, extra);
        let (head, body) = reply.split_at(reply.len() - body.len());
        let (first, second) = body.split_at(body.len() / 2);
        for part in [head, first, second] {
            std::thread::sleep(pause);
            let _ = tls.write_all(part.as_bytes());
            let _ = tls.flush();
        }
        tls.conn.send_close_notify();
        let _ = tls.flush();
        return;
    }
    if let Act::Trickle(pause) = act {
        let (status, body, extra) = success(relay);
        let reply = answer(status, body, extra);
        let (head, body) = reply.split_at(reply.len() - body.len());
        let _ = tls.write_all(head.as_bytes());
        for part in body.as_bytes().chunks(body.len().div_ceil(10)) {
            std::thread::sleep(pause);
            let _ = tls.write_all(part);
            let _ = tls.flush();
        }
        return;
    }
    let reply = match act {
        Act::Accept | Act::SlowConnect(_) => {
            let (status, body, extra) = success(relay);
            answer(status, body, extra)
        }
        Act::Late(after) | Act::SlowUpload(after) => {
            std::thread::sleep(after);
            let (status, body, extra) = success(relay);
            answer(status, body, extra)
        }
        Act::Answer(status, body) => answer(status, body, ""),
        Act::With(status, body, extra) => answer(status, body, extra),
        Act::LateAnswer(after, status) => {
            std::thread::sleep(after);
            answer(status, "", "")
        }
        Act::Redirect(status) => {
            answer(status, "", "Location: https://api.brevo.com/elsewhere\r\n")
        }
        Act::CloseAfterRequest => return,
        Act::HalfStatus => "HTTP/1.".into(),
        Act::HalfBody => {
            "HTTP/1.1 200 X\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"id\"".into()
        }
        Act::Silent => {
            state.lock().unwrap().unanswered += 1;
            // Until the bridge gives up.
            let mut byte = [0];
            let _ = tls.read(&mut byte);
            return;
        }
        Act::Unreachable | Act::UntrustedCertificate | Act::SlowBody(_) | Act::Trickle(_) => return,
    };
    let _ = tls.write_all(reply.as_bytes());
    tls.conn.send_close_notify();
    let _ = tls.flush();
}
