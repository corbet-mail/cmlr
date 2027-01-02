//! A request body that tells how far it has gone, so that sending it and waiting for the answer are each given the
//! whole timeout.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use cmlr::mime::decode::encode_base64;
use http_body::{Frame, SizeHint};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};

use crate::stop::Stop;

const CHUNK: usize = 64 * 1024;
/// Base64 takes three bytes at a time.
const PLAIN_CHUNK: usize = CHUNK / 4 * 3;

/// A stretch of the body, encoded only as it goes out, so that no encoded copy of a message is ever held.
pub enum Piece {
    Plain(Bytes),
    /// The inside of a JSON string.
    Escaped(Arc<String>),
    Base64(Bytes),
}

/// How a byte stands in a JSON string, when not as itself.
fn escape(b: u8) -> Option<&'static str> {
    const CONTROL: [&str; 32] = [
        "\\u0000", "\\u0001", "\\u0002", "\\u0003", "\\u0004", "\\u0005", "\\u0006", "\\u0007",
        "\\b", "\\t", "\\n", "\\u000b", "\\f", "\\r", "\\u000e", "\\u000f", "\\u0010", "\\u0011",
        "\\u0012", "\\u0013", "\\u0014", "\\u0015", "\\u0016", "\\u0017", "\\u0018", "\\u0019",
        "\\u001a", "\\u001b", "\\u001c", "\\u001d", "\\u001e", "\\u001f",
    ];
    match b {
        b'"' => Some("\\\""),
        b'\\' => Some("\\\\"),
        _ => CONTROL.get(usize::from(b)).copied(),
    }
}

impl Piece {
    fn len(&self) -> usize {
        match self {
            Piece::Plain(bytes) => bytes.len(),
            Piece::Escaped(text) => text.bytes().map(|b| escape(b).map_or(1, str::len)).sum(),
            Piece::Base64(bytes) => bytes.len().div_ceil(3) * 4,
        }
    }

    /// The next chunk, from `at` in the source.
    fn chunk(&self, at: &mut usize) -> Option<Bytes> {
        match self {
            Piece::Plain(bytes) | Piece::Base64(bytes) if *at >= bytes.len() => None,
            Piece::Escaped(text) if *at >= text.len() => None,
            Piece::Plain(bytes) => {
                let end = bytes.len().min(*at + CHUNK);
                let chunk = bytes.slice(*at..end);
                *at = end;
                Some(chunk)
            }
            Piece::Base64(bytes) => {
                let end = bytes.len().min(*at + PLAIN_CHUNK);
                let chunk = encode_base64(&bytes[*at..end]).into();
                *at = end;
                Some(chunk)
            }
            Piece::Escaped(text) => {
                let mut out = Vec::with_capacity(CHUNK + CHUNK / 4);
                let source = &text.as_bytes()[*at..text.len().min(*at + CHUNK)];
                // Copied in runs between the bytes that need escaping.
                let mut from = 0;
                for (i, escaped) in source
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &b)| escape(b).map(|e| (i, e)))
                {
                    out.extend_from_slice(&source[from..i]);
                    out.extend_from_slice(escaped.as_bytes());
                    from = i + 1;
                }
                out.extend_from_slice(&source[from..]);
                *at += source.len();
                Some(out.into())
            }
        }
    }
}

pub struct Upload {
    pieces: VecDeque<Piece>,
    /// How far into the first piece.
    at: usize,
    /// Bytes still to go out.
    left: u64,
    state: Arc<State>,
}

/// What the call and the connection that sends its body, on a thread of its own, agree on.
#[derive(Default)]
struct State {
    /// IDLE until either a first piece is handed out or the call is given up: one of the two, never both.
    begun: AtomicU8,
    /// Told each time a piece is handed out.
    progress: Notify,
}

const IDLE: u8 = 0;
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

impl State {
    /// True when the call is now, or was already, what `wanted` says.
    fn claim(&self, wanted: u8) -> bool {
        match self.begun.compare_exchange(IDLE, wanted, SeqCst, SeqCst) {
            Ok(_) => true,
            Err(found) => found == wanted,
        }
    }
}

pub struct Progress {
    state: Arc<State>,
}

/// Why a call was given up.
pub enum Cut {
    TimedOut,
    /// A stop came before anything of the body went out: the provider cannot have the message.
    Stopped,
}

pub fn upload(pieces: Vec<Piece>) -> (Upload, Progress) {
    let state = Arc::new(State::default());
    (
        Upload {
            left: pieces.iter().map(|p| p.len() as u64).sum(),
            pieces: pieces.into(),
            at: 0,
            state: state.clone(),
        },
        Progress { state },
    )
}

impl http_body::Body for Upload {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if !self.state.claim(STARTED) {
            return Poll::Ready(Some(Err(std::io::Error::other("given up"))));
        }
        let this = &mut *self;
        let chunk = loop {
            let Some(piece) = this.pieces.front() else {
                break None;
            };
            if let Some(chunk) = piece.chunk(&mut this.at) {
                break Some(chunk);
            }
            this.pieces.pop_front();
            this.at = 0;
        };
        this.left -= chunk.as_ref().map_or(0, |c| c.len() as u64);
        this.state.progress.notify_one();
        Poll::Ready(chunk.map(|c| Ok(Frame::data(c))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

impl Progress {
    /// Runs `send`, giving up when `timeout` passes without the next piece of the body being taken, or without the
    /// answer after the last one, or when a stop comes while nothing is sent yet. A call that has started is left to
    /// end: giving it up would send the message a second time.
    pub async fn bound<F: Future>(
        self,
        send: F,
        timeout: Duration,
        stop: &Stop,
    ) -> Result<F::Output, Cut> {
        let mut send = std::pin::pin!(send);
        // Connecting has its own limit of one timeout.
        let mut deadline = Instant::now() + timeout * 2;
        let mut stopping = false;
        loop {
            tokio::select! {
                biased;
                output = &mut send => return Ok(output),
                () = self.state.progress.notified() => deadline = Instant::now() + timeout,
                () = stop.wait(), if !stopping => {
                    if self.state.claim(CANCELLED) {
                        return Err(Cut::Stopped);
                    }
                    stopping = true;
                }
                () = sleep_until(deadline) => return Err(Cut::TimedOut),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use http_body::Body;

    use super::*;

    fn next(body: &mut Upload) -> Option<bool> {
        let mut context = Context::from_waker(Waker::noop());
        match Pin::new(body).poll_frame(&mut context) {
            Poll::Ready(frame) => frame.map(|f| f.is_ok()),
            Poll::Pending => None,
        }
    }

    /// The connection sends the body from another thread: once the call was given up for a stop, it gets nothing.
    #[test]
    fn nothing_goes_out_after_a_stop_gave_the_call_up() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
        let (mut body, progress) = upload(vec![Piece::Plain("message".into())]);
        let stop = crate::stop::Stop::already();
        let never = std::future::pending::<()>();
        let cut = runtime.block_on(progress.bound(never, Duration::from_secs(5), &stop));
        assert!(matches!(cut, Err(Cut::Stopped)));
        assert_eq!(next(&mut body), Some(false));
    }

    /// And a call whose body has begun is not given up.
    #[test]
    fn a_call_that_has_begun_is_left_to_end() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
        let (mut body, progress) = upload(vec![Piece::Plain("message".into())]);
        assert_eq!(next(&mut body), Some(true));
        let stop = crate::stop::Stop::already();
        let answer = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let end = runtime.block_on(progress.bound(answer, Duration::from_secs(5), &stop));
        assert!(end.is_ok());
    }
}
