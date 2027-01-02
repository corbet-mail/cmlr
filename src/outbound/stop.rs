//! Stopping the outbound bridge. The mail in hand is finished and answered, no provider is newly asked, and all of it
//! ends within a bound: a mail that was not answered 250 stays with the mail server.

use std::time::Duration;

use cmlr::signals::Signals;
use tokio::sync::watch;

#[derive(Clone)]
pub struct Stop(watch::Receiver<bool>);

impl Stop {
    pub fn requested(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn wait(&self) {
        // The sender lives until the process ends.
        let _ = self.0.clone().wait_for(|stopping| *stopping).await;
    }
}

#[cfg(test)]
impl Stop {
    /// A stop that has been asked for.
    pub fn already() -> Self {
        let (sender, receiver) = watch::channel(true);
        std::mem::forget(sender);
        Stop(receiver)
    }
}

/// A thread of its own hears the signals and is the deadline too: no thread has to be made at a stop, and a line
/// hanging in a full pipe holds up neither. After `limit` it ends the program with 1, at a second signal with 128
/// and its number.
pub fn watch(signals: Signals, limit: Duration) -> std::io::Result<Stop> {
    let (stop, stopping) = watch::channel(false);
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if signals.wait(None).is_err() {
                std::process::exit(1);
            }
            let _ = stop.send(true);
            let code = match signals.wait(Some(limit)) {
                Ok(Some(number)) => 128 + number,
                _ => 1,
            };
            cmlr::log::flush();
            std::process::exit(code);
        })?;
    Ok(Stop(stopping))
}
