//! SIGTERM and SIGINT, read from a descriptor by whoever waits for them, so that a stop is heard whatever the rest of
//! the program is doing.

use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};

pub struct Signals(SignalFd);

impl Signals {
    /// Call before any thread is started: a thread inherits the block, so only this descriptor gets the signals. It
    /// also works for PID 1, which the kernel spares from a signal nobody blocks or handles.
    pub fn block() -> nix::Result<Signals> {
        let mut set = SigSet::empty();
        set.add(Signal::SIGTERM);
        set.add(Signal::SIGINT);
        set.thread_block()?;
        let flags = SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK;
        Ok(Signals(SignalFd::with_flags(&set, flags)?))
    }

    /// The number of a signal that is there or arrives within `limit` (None: whenever); None when the time is up.
    pub fn wait(&self, limit: Option<Duration>) -> nix::Result<Option<i32>> {
        let end = limit.and_then(|limit| Instant::now().checked_add(limit));
        loop {
            if let Some(signal) = self.0.read_signal()? {
                return Ok(i32::try_from(signal.ssi_signo).ok());
            }
            let timeout = match end {
                None => PollTimeout::NONE,
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    // Rounded up, so that the last millisecond is not spun through.
                    PollTimeout::try_from(left.saturating_add(Duration::from_millis(1)))
                        .unwrap_or(PollTimeout::MAX)
                }
            };
            match poll(
                &mut [PollFd::new(self.0.as_fd(), PollFlags::POLLIN)],
                timeout,
            ) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => return Err(error),
            }
        }
    }
}
