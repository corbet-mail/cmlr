//! HTTP in, LMTP to the local mail server.
//!
//! One POST per message and recipient: the envelope in `X-Mail-From` and `X-Rcpt-To`, the message as the body. 200 means the mail server took it, 421 that the caller should offer it again, 550 that
//! it should not. The caller must present the shared secret as a bearer token.

mod back;
mod http;
mod lmtp;
mod pause;
mod spool;
mod tag;

use std::io::Write;
use std::net::{IpAddr, SocketAddr, TcpListener, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cmlr::signals::Signals;
use cmlr::{log, probe, setting};

pub struct Config {
    host: String,
    port: u16,
    pub lmtp_host: String,
    pub lmtp_port: u16,
    pub lhlo_name: String,
    pub secret: String,
    pub max_size: u64,
    pub lmtp_timeout: Duration,
    pub allowed_clients: Vec<IpAddr>,
    pub pause_file: String,
    pub back_url: String,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn trimmed(name: &str) -> String {
    var(name).unwrap_or_default().trim().to_string()
}

impl Config {
    fn from_env() -> Result<Self, String> {
        let lhlo_name = trimmed("LMTP_LHLO_NAME");
        let secret = trimmed("INBOUND_BRIDGE_SECRET");
        let back_url = trimmed("INBOUND_BRIDGE_BACK_URL");
        let scheme = back_url.to_lowercase();
        if !back_url.is_empty()
            && (secret.is_empty()
                || !(scheme.starts_with("http://") || scheme.starts_with("https://")))
        {
            return Err(
                "INBOUND_BRIDGE_BACK_URL needs an http(s) URL and INBOUND_BRIDGE_SECRET".into(),
            );
        }
        let allowed_clients = trimmed("INBOUND_BRIDGE_ALLOWED_CLIENTS")
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.parse()
                    .map_err(|_| "INBOUND_BRIDGE_ALLOWED_CLIENTS: not an address".to_string())
            })
            .collect::<Result<_, _>>()?;
        // It bounds the mail server's work after DATA; too low and a delivery is offered again for ever.
        let lmtp_timeout = setting::number("INBOUND_BRIDGE_LMTP_TIMEOUT", 60, 1..=3600)?;
        Ok(Config {
            host: var("INBOUND_BRIDGE_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            port: setting::number("INBOUND_BRIDGE_PORT", 2526, 1..=65535)? as u16,
            lmtp_host: var("LMTP_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            lmtp_port: setting::number("LMTP_PORT", 24, 1..=65535)? as u16,
            // A spam score input on every message: a qualified name when unset.
            lhlo_name: if lhlo_name.is_empty() {
                cmlr::host::fqdn()
            } else {
                lhlo_name
            },
            secret,
            max_size: setting::number("INBOUND_BRIDGE_MAX_SIZE", 64 << 20, 1..=1 << 30)?,
            lmtp_timeout: Duration::from_secs(lmtp_timeout),
            allowed_clients,
            pause_file: trimmed("INBOUND_BRIDGE_PAUSE_FILE"),
            back_url,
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
        // A log that cannot be written does not keep the program.
        log::flush();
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

/// The most requests in hand at once; our entrance sends a few.
const MAX_CONNECTIONS: usize = 64;

fn main() -> ExitCode {
    let code = start();
    log::flush();
    code
}

fn start() -> ExitCode {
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
    // Without that thread nobody would hear a stop; before the first line that could have to wait.
    if stop_on_signals(signals).is_err() {
        return ExitCode::FAILURE;
    }
    let open = match setting::switch("INBOUND_BRIDGE_ALLOW_UNAUTHENTICATED", false) {
        Ok(open) => open,
        Err(message) => {
            eprintln!("cmlr-inbound-bridge: {message}");
            return ExitCode::FAILURE;
        }
    };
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
    // Each connection holds a clone: the count of them is the count of connections.
    let places = Arc::new(());
    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                if Arc::strong_count(&places) > MAX_CONNECTIONS {
                    // A new socket takes this at once.
                    let _ = stream.write_all(
                        b"HTTP/1.1 421 Misdirected Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    );
                    continue;
                }
                let (config, place) = (config.clone(), places.clone());
                let spawned = std::thread::Builder::new().spawn(move || {
                    http::connection(stream, &config);
                    drop(place);
                });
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
