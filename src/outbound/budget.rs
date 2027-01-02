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
    /// Whether `permit` is of the large share.
    large: bool,
    /// What was taken on top, for a message longer than its room.
    more: Option<OwnedSemaphorePermit>,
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
        let large = size > SMALL;
        let permit = if large {
            acquire(&self.large, kib(size).min(self.whole)).await?
        } else {
            acquire(&self.small, kib(size)).await?
        };
        Some(Hold {
            permit: Some(permit),
            large,
            more: None,
            room: size.saturating_add(SLACK),
        })
    }

    /// For a message that turns out longer than its room: how long it gets is not known, so it takes the whole
    /// large share. What it has stays taken, as the bytes are still held. Two that grow at once may wait for each
    /// other: the wait ends, and one of them is answered "later".
    pub async fn take_whole(&self, hold: &mut Hold) -> bool {
        let held = match &hold.permit {
            Some(permit) if hold.large => u32::try_from(permit.num_permits()).unwrap_or(u32::MAX),
            _ => 0,
        };
        hold.more = acquire(&self.large, self.whole.saturating_sub(held)).await;
        hold.room = usize::MAX;
        hold.more.is_some()
    }

    /// The most to set aside for a message before any of it is there, whatever it announces.
    pub fn most_ahead(&self) -> usize {
        self.whole as usize * 1024 + SLACK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is held stays counted while more is asked for, and when none comes.
    #[test]
    fn held_bytes_stay_counted() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a runtime");
        runtime.block_on(async {
            let budget = Budget::new(4 << 20);
            let mut one = budget.take(Some(2 << 20)).await.expect("room");
            let two = budget.take(Some(3 << 19)).await.expect("room");
            let free = budget.large.available_permits();
            assert!(!budget.take_whole(&mut one).await);
            assert_eq!(budget.large.available_permits(), free);
            drop(two);
            assert!(budget.take_whole(&mut one).await);
            assert_eq!(budget.large.available_permits(), 0);
            drop(one);
            assert_eq!(budget.large.available_permits(), 4 << 10);
        });
    }
}
