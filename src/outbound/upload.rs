//! A request body that tells how far it has gone, so that sending it and waiting for the answer are each given the
//! whole timeout.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use cmlr::mime::decode::encode_base64;
use http_body::{Frame, SizeHint};
use tokio::sync::oneshot;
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
    started: Option<oneshot::Sender<()>>,
    finished: Option<oneshot::Sender<()>>,
}

pub struct Progress {
    started: oneshot::Receiver<()>,
    finished: oneshot::Receiver<()>,
}

/// Why a call was given up.
pub enum Cut {
    TimedOut,
    /// A stop came before anything of the body went out: the provider cannot have the message.
    Stopped,
}

pub fn upload(pieces: Vec<Piece>) -> (Upload, Progress) {
    let (started, on_started) = oneshot::channel();
    let (finished, on_finished) = oneshot::channel();
    (
        Upload {
            left: pieces.iter().map(|p| p.len() as u64).sum(),
            pieces: pieces.into(),
            at: 0,
            started: Some(started),
            finished: Some(finished),
        },
        Progress {
            started: on_started,
            finished: on_finished,
        },
    )
}

impl http_body::Body for Upload {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if let Some(started) = self.started.take() {
            let _ = started.send(());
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
        if this.left == 0
            && let Some(finished) = this.finished.take()
        {
            let _ = finished.send(());
        }
        Poll::Ready(chunk.map(|c| Ok(Frame::data(c))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

impl Progress {
    /// Runs `send`, giving up when connecting and sending the first of the body, sending the rest, or the wait for
    /// the answer takes longer than `timeout`, or when a stop comes while nothing is sent yet. A call that has
    /// started is left to end: giving it up would send the message a second time.
    pub async fn bound<F: Future>(
        self,
        send: F,
        timeout: Duration,
        stop: &Stop,
    ) -> Result<F::Output, Cut> {
        let mut send = std::pin::pin!(send);
        let Progress {
            mut started,
            mut finished,
        } = self;
        // Connecting has its own limit of one timeout.
        let mut deadline = Instant::now() + timeout * 2;
        let (mut wait_start, mut wait_end) = (true, true);
        loop {
            tokio::select! {
                biased;
                output = &mut send => return Ok(output),
                result = &mut started, if wait_start => {
                    wait_start = false;
                    if result.is_ok() {
                        deadline = Instant::now() + timeout;
                    }
                }
                result = &mut finished, if wait_end && !wait_start => {
                    wait_end = false;
                    if result.is_ok() {
                        deadline = Instant::now() + timeout;
                    }
                }
                // After `started`, so that a body that just began to go out counts as started.
                () = stop.wait(), if wait_start => return Err(Cut::Stopped),
                () = sleep_until(deadline) => return Err(Cut::TimedOut),
            }
        }
    }
}
