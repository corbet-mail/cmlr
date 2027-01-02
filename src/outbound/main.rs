//! SMTP in, HTTP provider API out, with an ordered fail-over chain.
//!
//! The listener has no authentication: the only access control is BRIDGE_ALLOWED_CLIENTS (default: loopback) and
//! the address it binds. A message is answered 250 only when a provider accepted it; when all fail it is answered
//! 451, so the mail server keeps it. On SIGTERM or SIGINT see `stop`.

mod budget;
mod config;
mod deliver;
mod nat64;
mod relay;
mod smtp;
mod stop;
mod upload;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use cmlr::signals::Signals;
use cmlr::{log, probe};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc};

use crate::stop::Stop;

fn main() -> ExitCode {
    let code = start();
    log::flush();
    code
}

fn start() -> ExitCode {
    if probe::requested() {
        let host = std::env::var("BRIDGE_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        return probe::run(
            &host,
            probe::port("BRIDGE_PORT", 2525),
            probe::Question::Smtp,
        );
    }
    // Before any thread, so that every one leaves the stop signals to the thread that waits for them.
    let Ok(signals) = Signals::block() else {
        eprintln!("cmlr-outbound-bridge: cannot take over the stop signals");
        return ExitCode::FAILURE;
    };
    // The only error is that one is installed already. Deprecated in rustls for lacking post-quantum key exchange;
    // aws-lc, which has it, does not link into the static release.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let level = std::env::var("BRIDGE_LOG_LEVEL").ok();
    if !log::init("mail-bridge", level) {
        eprintln!("cmlr-outbound-bridge: unknown BRIDGE_LOG_LEVEL");
        return ExitCode::FAILURE;
    }
    let config = match config::Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    // Stopped while starting: nothing listens yet, so no mail is touched.
    if matches!(signals.wait(Some(Duration::ZERO)), Ok(Some(_))) {
        return ExitCode::SUCCESS;
    }
    // Without that thread nobody would hear a stop. Leave without a word (stderr may be full).
    let Ok(stop) = stop::watch(signals, config.shutdown_timeout) else {
        return ExitCode::FAILURE;
    };
    if config.chain.is_empty() {
        log::line(
            log::ERROR,
            "no relay API keys configured — refusing to start",
        );
        return ExitCode::FAILURE;
    }
    if let Err(why) = relay::check_client() {
        let line = format!("no usable certificate authorities — refusing to start: {why}");
        log::line(log::ERROR, &line);
        return ExitCode::FAILURE;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cmlr-outbound-bridge: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run(config, stop));
    // Not waiting for a name lookup that hangs: no session is left by now.
    runtime.shutdown_background();
    code
}

async fn run(config: Arc<config::Config>, stop: Stop) -> ExitCode {
    let listeners = match bind(&config.host, config.port).await {
        Ok(listeners) => listeners,
        Err(error) => {
            eprintln!("cmlr-outbound-bridge: cannot listen: {error}");
            return ExitCode::FAILURE;
        }
    };
    let name = Arc::new(cmlr::host::fqdn());
    let budget = Arc::new(budget::Budget::new(config.max_size));
    let delivered = Arc::new(deliver::Delivered::default());
    let places = Arc::new(Semaphore::new(MAX_SESSIONS));
    // Each session holds a sender: the channel closes when the last one has ended.
    let (open, mut sessions) = mpsc::channel::<()>(1);
    for listener in listeners {
        tokio::spawn(accept(
            listener,
            Shared {
                config: config.clone(),
                budget: budget.clone(),
                name: name.clone(),
                delivered: delivered.clone(),
                places: places.clone(),
                stop: stop.clone(),
            },
            open.clone(),
        ));
    }
    drop(open);
    log::line(log::INFO, &config.summary());
    stop.wait().await;
    log::line(log::INFO, "stopping");
    let _ = sessions.recv().await;
    ExitCode::SUCCESS
}

/// Every address the host name stands for, as the Python program listens.
async fn bind(host: &str, port: u16) -> std::io::Result<Vec<TcpListener>> {
    let mut listeners = Vec::new();
    for address in tokio::net::lookup_host((host, port)).await? {
        listeners.push(TcpListener::bind(address).await?);
    }
    if listeners.is_empty() {
        return Err(std::io::Error::other("the host name has no address"));
    }
    Ok(listeners)
}

/// The most connections at once: the mail server uses a few.
const MAX_SESSIONS: usize = 64;

/// What every connection works with.
struct Shared {
    config: Arc<config::Config>,
    budget: Arc<budget::Budget>,
    name: Arc<String>,
    delivered: Arc<deliver::Delivered>,
    places: Arc<Semaphore>,
    stop: Stop,
}

async fn accept(listener: TcpListener, shared: Shared, open: mpsc::Sender<()>) {
    loop {
        let accepted = tokio::select! {
            // The listener closes with this task: further connections are refused.
            () = shared.stop.wait() => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((mut stream, peer)) => {
                let Ok(place) = shared.places.clone().try_acquire_owned() else {
                    // A new socket takes a line at once.
                    let _ = stream
                        .write_all(b"421 4.3.2 too many connections, try again later\r\n")
                        .await;
                    continue;
                };
                let session = smtp::session(
                    stream,
                    peer.ip(),
                    shared.config.clone(),
                    shared.budget.clone(),
                    shared.name.clone(),
                    shared.delivered.clone(),
                    shared.stop.clone(),
                );
                let open = open.clone();
                tokio::spawn(async move {
                    session.await;
                    drop((open, place));
                });
            }
            Err(error) => {
                log::line(log::ERROR, &format!("accept failed: {error}"));
                // Out of file descriptors, for one: wait instead of spinning.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}
