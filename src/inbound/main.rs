//! HTTP in, LMTP to the local mail server.
//!
//! One POST per message: the envelope in `X-Mail-From` and `X-Rcpt-To`, the message as the body. Each recipient gets
//! its own LMTP transaction. 200 means the mail server took it, 421 that the caller should offer it again, 550 that
//! it should not. The caller must present the shared secret as a bearer token.

mod back;
mod http;
mod lmtp;
mod pause;
mod spool;
mod tag;

use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cmlr::signals::Signals;
use cmlr::{log, probe};

pub struct Config {
    host: String,
    port: u16,
    pub lmtp_host: String,
    pub lmtp_port: u16,
    pub lhlo_name: String,
    pub secret: String,
    pub max_size: i64,
    pub lmtp_timeout: Duration,
    pub allowed_clients: Vec<String>,
    pub pause_file: String,
    pub back_url: String,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn trimmed(name: &str) -> String {
    var(name).unwrap_or_default().trim().to_string()
}

fn number<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match var(name) {
        Some(value) => value
            .trim()
            .parse()
            .map_err(|_| format!("{name} is not a number")),
        None => Ok(default),
    }
}

impl Config {
    fn from_env() -> Result<Self, String> {
        let lhlo_name = trimmed("LMTP_LHLO_NAME");
        Ok(Config {
            host: var("INBOUND_BRIDGE_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            port: number("INBOUND_BRIDGE_PORT", 2526)?,
            lmtp_host: var("LMTP_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            lmtp_port: number("LMTP_PORT", 24)?,
            // A spam score input on every message: a qualified name when unset.
            lhlo_name: if lhlo_name.is_empty() {
                cmlr::host::fqdn()
            } else {
                lhlo_name
            },
            secret: trimmed("INBOUND_BRIDGE_SECRET"),
            max_size: number("INBOUND_BRIDGE_MAX_SIZE", 64 * 1024 * 1024)?,
            // It bounds the mail server's work after DATA; too low and a delivery is offered again for ever.
            lmtp_timeout: Duration::from_secs(number("INBOUND_BRIDGE_LMTP_TIMEOUT", 60)?),
            allowed_clients: trimmed("INBOUND_BRIDGE_ALLOWED_CLIENTS")
                .split(',')
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect(),
            pause_file: trimmed("INBOUND_BRIDGE_PAUSE_FILE"),
            back_url: trimmed("INBOUND_BRIDGE_BACK_URL"),
        })
    }
}

/// SIGTERM and SIGINT end the program with exit 0. A delivery in hand is cut: the caller has no answer for it and
/// offers the message again.
fn stop_on_signals(signals: Signals) -> std::io::Result<()> {
    std::thread::Builder::new().spawn(move || {
        if signals.wait(None).is_err() {
            std::process::exit(1);
        }
        log::line(log::INFO, "stopping");
        std::process::exit(0);
    })?;
    Ok(())
}

/// The IPv4 address to listen on, as the Python server does.
fn listen_address(host: &str, port: u16) -> std::io::Result<SocketAddr> {
    let host = if host.is_empty() { "0.0.0.0" } else { host };
    (host, port)
        .to_socket_addrs()?
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| std::io::Error::other("no IPv4 address"))
}

fn main() -> ExitCode {
    if probe::requested() {
        let host = var("INBOUND_BRIDGE_HOST").unwrap_or_else(|| "127.0.0.1".into());
        return probe::run(
            &host,
            probe::port("INBOUND_BRIDGE_PORT", 2526),
            probe::Question::Http,
        );
    }
    // Before any thread, so that every one leaves the stop signals to the thread that waits for them.
    let Ok(signals) = Signals::block() else {
        eprintln!("cmlr-inbound-bridge: cannot take over the stop signals");
        return ExitCode::FAILURE;
    };
    // The only error is that one is installed already. Deprecated in rustls for lacking post-quantum key exchange;
    // aws-lc, which has it, does not link into the static release.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    if !log::init("inbound-bridge", var("INBOUND_BRIDGE_LOG_LEVEL")) {
        eprintln!("cmlr-inbound-bridge: unknown INBOUND_BRIDGE_LOG_LEVEL");
        return ExitCode::FAILURE;
    }
    let config = match Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(message) => {
            eprintln!("cmlr-inbound-bridge: {message}");
            return ExitCode::FAILURE;
        }
    };
    let open = matches!(
        trimmed("INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED")
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    // An open endpoint puts anyone's mail into a real mailbox: refusing to start is the better failure.
    if config.secret.is_empty() && !open {
        log::line(
            log::ERROR,
            "no INBOUND_BRIDGE_SECRET configured and INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED is not set -- refusing to start unauthenticated",
        );
        return ExitCode::FAILURE;
    }
    if config.secret.is_empty() {
        log::line(
            log::WARNING,
            &format!(
                "running UNAUTHENTICATED (INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED is set) -- only safe if nothing untrusted can reach {}:{}",
                config.host, config.port
            ),
        );
    }
    log::line(
        log::INFO,
        &format!(
            "inbound-bridge on {}:{} -> LMTP {}:{} (max {} bytes)",
            config.host, config.port, config.lmtp_host, config.lmtp_port, config.max_size
        ),
    );
    // Without that thread nobody would hear a stop.
    if stop_on_signals(signals).is_err() {
        return ExitCode::FAILURE;
    }
    let listener = match listen_address(&config.host, config.port).and_then(TcpListener::bind) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("cmlr-inbound-bridge: cannot listen: {error}");
            return ExitCode::FAILURE;
        }
    };
    if !config.back_url.is_empty() {
        // Already listening: what the caller sends at once waits in the accept queue.
        let switched = config.clone();
        pause::watch(&config.pause_file, move || {
            back::announce_async(switched.clone(), "pause switch off");
        });
        if pause::state(&config.pause_file).is_none() {
            back::announce_async(config.clone(), "start");
        }
    }
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let config = config.clone();
                let spawned =
                    std::thread::Builder::new().spawn(move || http::connection(stream, &config));
                if let Err(error) = spawned {
                    log::line(log::ERROR, &format!("cannot start a thread: {error}"));
                }
            }
            Err(error) => {
                log::line(log::ERROR, &format!("accept failed: {error}"));
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    ExitCode::SUCCESS
}
