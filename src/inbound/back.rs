//! "The destination is back": a POST to the caller, so that it offers its held mail now. Best effort.

use std::sync::Arc;
use std::time::Duration;

use cmlr::log;

use crate::Config;

/// Seconds before the second and third attempt of one signal.
const RETRY_DELAYS: [u64; 2] = [2, 10];
const TIMEOUT: Duration = Duration::from_secs(10);

async fn post(url: &str, secret: &str) -> Result<u16, String> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        // The front of the caller refuses some default client names.
        .user_agent("cmlr-inbound-bridge")
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::CONTENT_LENGTH, "0")
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = response.status();
    if status.is_success() {
        Ok(status.as_u16())
    } else {
        Err(format!("HTTP Error {}", status.as_u16()))
    }
}

fn announce(config: &Config, reason: &str) {
    let url = config.back_url.to_lowercase();
    if config.secret.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
        log::line(
            log::WARNING,
            &format!(
                "back signal ({reason}) not sent: needs INBOUND_BRIDGE_SECRET and an http(s) INBOUND_BRIDGE_BACK_URL"
            ),
        );
        return;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log::line(
                log::WARNING,
                &format!("back signal failed ({reason}): {error}"),
            );
            return;
        }
    };
    for attempt in 0..=RETRY_DELAYS.len() {
        match runtime.block_on(post(&config.back_url, &config.secret)) {
            Ok(status) => {
                log::line(
                    log::INFO,
                    &format!("back signal sent ({reason}): HTTP {status}"),
                );
                return;
            }
            Err(error) => log::line(
                log::WARNING,
                &format!(
                    "back signal failed ({reason}, attempt {}): {error}",
                    attempt + 1
                ),
            ),
        }
        if let Some(&delay) = RETRY_DELAYS.get(attempt) {
            std::thread::sleep(Duration::from_secs(delay));
        }
    }
}

/// On its own thread: neither the listener nor the watcher waits for the network.
pub fn announce_async(config: Arc<Config>, reason: &'static str) {
    std::thread::spawn(move || announce(&config, reason));
}
