//! How many bytes of messages are in work at once, so that the memory in use stays bounded whatever arrives.
//!
//! A message at work needs up to about three times its size. Large and small ones have a share each: the large ones
//! together at most one message at the size limit, served in the order they came, and the small ones beside them,
//! so that they never wait behind a large one.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

/// Well below the minutes a mail server waits for the answer to DATA.
const WAIT: Duration = Duration::from_secs(30);
/// Up to this a message is small.
const SMALL: usize = 1 << 20;
/// What the small messages have together.
const SMALL_SHARE: usize = 8 << 20;
/// The least a message counts for: its connection to the provider costs that much however short it is.
const LEAST: usize = 256 << 10;
/// The large share when no size limit is set.
const UNLIMITED_SHARE: usize = 25 << 20;
/// How far a message may run past what it announced.
const SLACK: usize = 64 << 10;

pub const BUSY: &str = "451 4.3.2 busy, try again later";

pub struct Budget {
    large: Arc<Semaphore>,
    small: Arc<Semaphore>,
    /// The large share, in KiB like the permits.
    whole: u32,
}

/// One message's part, given back when dropped.
pub struct Hold {
    permit: Option<OwnedSemaphorePermit>,
    /// The bytes it covers.
    pub room: usize,
}

fn kib(bytes: usize) -> u32 {
    u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX)
}

async fn acquire(share: &Arc<Semaphore>, amount: u32) -> Option<OwnedSemaphorePermit> {
    timeout(WAIT, share.clone().acquire_many_owned(amount))
        .await
        .ok()?
        .ok()
}

impl Budget {
    pub fn new(max_size: usize) -> Self {
        let whole = kib(if max_size > 0 {
            max_size
        } else {
            UNLIMITED_SHARE
        });
        // More than a semaphore holds is no limit anyway.
        let whole = whole.min(u32::MAX >> 3);
        Budget {
            large: Arc::new(Semaphore::new(whole as usize)),
            small: Arc::new(Semaphore::new(kib(SMALL_SHARE) as usize)),
            whole,
        }
    }

    /// Room for a message that announced this size, if it did; None when none came free in time.
    pub async fn take(&self, announced: Option<usize>) -> Option<Hold> {
        let size = announced.unwrap_or(SMALL).max(LEAST);
        let permit = if size <= SMALL {
            acquire(&self.small, kib(size)).await?
        } else {
            acquire(&self.large, kib(size).min(self.whole)).await?
        };
        Some(Hold {
            permit: Some(permit),
            room: size.saturating_add(SLACK),
        })
    }

    /// For a message that turns out longer than its room: how long it gets is not known, so it takes the whole
    /// large share. It gives back what it has first, so no two wait for each other.
    pub async fn take_whole(&self, hold: &mut Hold) -> bool {
        hold.permit = None;
        hold.permit = acquire(&self.large, self.whole).await;
        hold.room = usize::MAX;
        hold.permit.is_some()
    }
}
