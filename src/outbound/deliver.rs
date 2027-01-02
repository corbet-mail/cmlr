//! What a message gets once it has arrived: it is parsed and handed to the providers of the chain until every
//! recipient has been accepted by one. A recipient who was accepted is not sent to again; who was not, goes to the
//! next provider. A mail twice is better than a mail never: only a full answer of a provider counts as accepted.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use cmlr::log;
use cmlr::mime::{Attachment, Message, parse_message};
use cmlr::redact::{redact, redact_list};
use ring::digest::{Context, SHA256};
use tokio::time::Instant;

use crate::config::Config;
use crate::relay::{self, Relay, Sent};
use crate::stop::Stop;

pub const STOPPING: &str = "421 4.3.2 shutting down, try again later";

/// SHA-256 of the envelope sender and the message: what a mail server offers again is the same bytes.
pub type Id = [u8; 32];

fn id(mail_from: &str, content: &[u8]) -> Id {
    let mut context = Context::new(&SHA256);
    context.update(mail_from.as_bytes());
    context.update(&[0]);
    context.update(content);
    let mut id = [0; 32];
    id.copy_from_slice(context.finish().as_ref());
    id
}

/// How long a recipient accepted is remembered after the message was last offered, if it is not answered 250.
const KEEP: Duration = Duration::from_secs(2 * 24 * 3600);
/// Past this many messages nothing more is noted: they would be sent whole again.
const MESSAGES: usize = 10_000;

/// Who has been accepted, for messages the mail server will offer again. In memory only: after a restart they are
/// sent to everybody once more.
#[derive(Default)]
pub struct Delivered(Mutex<HashMap<Id, (Instant, HashSet<String>)>>);

impl Delivered {
    fn held(&self) -> MutexGuard<'_, HashMap<Id, (Instant, HashSet<String>)>> {
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        held.retain(|_, (since, _)| now.duration_since(*since) < KEEP);
        held
    }

    /// Asked each time the message is offered: the server offers it for longer than `KEEP`, and what is counted from
    /// the first offer would run out under its retries and send to everybody again.
    fn accepted(&self, id: &Id) -> HashSet<String> {
        self.held()
            .get_mut(id)
            .map(|(since, rcpts)| {
                *since = Instant::now();
                rcpts.clone()
            })
            .unwrap_or_default()
    }

    fn add(&self, id: &Id, rcpts: &[String]) {
        let mut held = self.held();
        if rcpts.is_empty() || (held.len() >= MESSAGES && !held.contains_key(id)) {
            return;
        }
        let entry = held
            .entry(*id)
            .or_insert_with(|| (Instant::now(), HashSet::new()));
        entry.1.extend(rcpts.iter().cloned());
    }

    /// Once the 250 is written the server does not offer the message again, and the same bytes later are a new one.
    pub fn forget(&self, id: &Id) {
        self.held().remove(id);
    }
}

/// One request: the visible recipients together, so that an answer to all reaches all; a hidden one alone, with
/// nobody else's address anywhere in it.
struct Call {
    to: Vec<String>,
    cc: Vec<String>,
}

fn calls(m: &Message, done: &HashSet<String>) -> Vec<Call> {
    let left = |list: &[String]| -> Vec<String> {
        list.iter()
            .filter(|r| !done.contains(*r))
            .cloned()
            .collect()
    };
    let mut visible = Call {
        to: left(&m.to),
        cc: left(&m.cc),
    };
    // Every provider wants a to.
    if visible.to.is_empty() {
        visible.to = std::mem::take(&mut visible.cc);
    }
    let hidden = left(&m.bcc).into_iter().map(|r| Call {
        to: vec![r],
        cc: Vec::new(),
    });
    Some(visible)
        .into_iter()
        .chain(hidden)
        .filter(|c| !c.to.is_empty())
        .collect()
}

/// A kind of part that no provider of the chain takes as it is goes as plain attachments.
fn as_files(m: &mut Message, chain: &[Relay]) {
    if !chain.iter().any(|r| r.takes_calendar()) {
        let parts = m.calendar.drain(..).map(|c| Attachment {
            filename: c.filename,
            content_type: c.content_type,
            data: c.data,
        });
        m.attachments.extend(parts);
    }
    if !chain.iter().any(|r| r.takes_inlines()) {
        let parts = m.inlines.drain(..).map(|i| Attachment {
            filename: i.filename,
            content_type: i.content_type,
            data: i.data,
        });
        m.attachments.extend(parts);
    }
}

/// The same request, the same key; none for a message without a Message-ID, which may be meant a second time.
fn once(m: &Message, id: &Id, call: &Call) -> Option<String> {
    if m.message_id.is_empty() {
        return None;
    }
    let mut context = Context::new(&SHA256);
    context.update(id);
    for r in call.to.iter().chain([&String::new()]).chain(&call.cc) {
        context.update(r.as_bytes());
        context.update(&[0]);
    }
    let digest = context.finish();
    Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

fn stopping() -> String {
    log::line(log::INFO, "stopping; deferring delivery");
    STOPPING.into()
}

/// A failure that the next request to the same provider would meet too: no answer, a key it refuses, too many
/// requests, or its own fault. Anything else may be about this one request.
fn provider_is_out(status: u16) -> bool {
    matches!(status, 401 | 403 | 429 | 500..)
}

/// The reply to the message, and what to forget once a 250 is written.
pub async fn deliver(
    config: &Config,
    delivered: &Delivered,
    content: Vec<u8>,
    mail_from: &str,
    rcpts: &[String],
    stop: &Stop,
) -> (String, Option<Id>) {
    let id = id(mail_from, &content);
    let mut m = parse_message(&content, mail_from, rcpts);
    drop(content);
    if m.from_email.is_empty() || m.rcpts.is_empty() {
        return ("550 5.1.0 missing sender or recipient".into(), None);
    }
    if stop.requested() {
        return (stopping(), None);
    }
    let mut calls = calls(&m, &delivered.accepted(&id));
    let mut chain = config.chain.clone();
    let left: Vec<String> = calls
        .iter()
        .flat_map(|c| c.to.iter().chain(&c.cc))
        .cloned()
        .collect();
    if config.ms_enabled && relay::any_recipient_microsoft(&left) {
        chain.retain(|r| *r != config.ms_relay);
        chain.insert(0, config.ms_relay);
    }
    // A provider that cannot carry a part that is there is passed over.
    as_files(&mut m, &chain);
    chain.retain(|r| r.carries(&m));
    let mut by: Option<Relay> = None;
    let mut last = "no relay configured".to_string();
    for one in chain {
        let name = one.name();
        for call in &mut calls {
            if call.to.is_empty() {
                continue;
            }
            if stop.requested() {
                return (stopping(), None);
            }
            let asked: Vec<String> = call.to.iter().chain(&call.cc).cloned().collect();
            let key = once(&m, &id, call);
            let answer =
                relay::send(config, one, &m, &call.to, &call.cc, key.as_deref(), stop).await;
            let (why, out) = match answer {
                Ok(Sent::Stopped) => return (stopping(), None),
                Ok(Sent::Answer {
                    refused: Some(refused),
                    ..
                }) => {
                    let (kept, taken): (Vec<String>, Vec<String>) =
                        asked.into_iter().partition(|r| refused.contains(r));
                    delivered.add(&id, &taken);
                    call.to.retain(|r| kept.contains(r));
                    call.cc.retain(|r| kept.contains(r));
                    if call.to.is_empty() {
                        call.to = std::mem::take(&mut call.cc);
                    }
                    if !taken.is_empty() {
                        by = Some(one);
                        log::line(
                            log::INFO,
                            &format!(
                                "delivered via {name}: {} -> {}",
                                redact(&m.from_email),
                                redact_list(&taken)
                            ),
                        );
                    }
                    if kept.is_empty() {
                        continue;
                    }
                    (format!("refuses {}", redact_list(&kept)), false)
                }
                Ok(Sent::Answer { status, .. }) => {
                    (format!("status {status}"), provider_is_out(status))
                }
                Err(error) => (format!("exception: {error}"), true),
            };
            last = format!("{name} {why}");
            log::line(log::WARNING, &format!("relay {name} failed: {why}"));
            if out {
                break;
            }
        }
        if calls.iter().all(|c| c.to.is_empty()) {
            let reply = match by {
                Some(one) => format!("250 2.0.0 accepted via {}", one.name()),
                None => "250 2.0.0 accepted".into(),
            };
            return (reply, Some(id));
        }
    }
    // A stop that came during the last call is answered as one.
    if stop.requested() {
        return (stopping(), None);
    }
    // Everybody may have been accepted before this message was offered again.
    if calls.iter().all(|c| c.to.is_empty()) {
        return ("250 2.0.0 accepted".into(), Some(id));
    }
    log::line(
        log::ERROR,
        &format!("all relays failed; deferring. last={last}"),
    );
    ("451 4.4.0 all relays failed, will retry".into(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn accepted_is_remembered_from_the_last_offer() {
        let delivered = Delivered::default();
        let one = HashSet::from(["b@example.net".to_string()]);
        delivered.add(&[1; 32], &["b@example.net".to_string()]);
        // Offered every day and a half, for far longer than it is kept.
        for _ in 0..4 {
            tokio::time::advance(KEEP * 3 / 4).await;
            assert_eq!(delivered.accepted(&[1; 32]), one);
        }
        // Another message's offer does not keep this one.
        tokio::time::advance(KEEP * 3 / 4).await;
        assert!(delivered.accepted(&[2; 32]).is_empty());
        tokio::time::advance(KEEP / 4).await;
        assert!(delivered.accepted(&[1; 32]).is_empty());
    }
}
