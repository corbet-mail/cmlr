//! Log lines in the format of the Python programs: `%(asctime)s %(levelname)s %(name)s %(message)s` on stdout.

use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

pub const DEBUG: u8 = 10;
pub const INFO: u8 = 20;
pub const WARNING: u8 = 30;
pub const ERROR: u8 = 40;

static LEVEL: AtomicU8 = AtomicU8::new(INFO);
static NAME: OnceLock<&'static str> = OnceLock::new();

/// Sets the logger name and the level from the environment. Returns false on a level Python would refuse.
pub fn init(name: &'static str, level: Option<String>) -> bool {
    let _ = NAME.set(name);
    let level = match level.as_deref().unwrap_or("INFO") {
        "DEBUG" => DEBUG,
        "INFO" => INFO,
        "WARNING" | "WARN" => WARNING,
        "ERROR" => ERROR,
        "CRITICAL" | "FATAL" => 50,
        "NOTSET" => 0,
        _ => return false,
    };
    LEVEL.store(level, Ordering::Relaxed);
    true
}

/// Lines waiting to be written; one more than that is dropped.
const WAITING: usize = 1024;

enum Entry {
    Line(String),
    /// Told when everything before it is written.
    Written(SyncSender<()>),
}

/// A thread of its own writes, so that a stdout nobody reads holds up neither a delivery nor a stop.
static QUEUE: LazyLock<Option<SyncSender<Entry>>> = LazyLock::new(|| {
    let (queue, entries) = sync_channel(WAITING);
    let writer = std::thread::Builder::new()
        .name("log".into())
        .spawn(move || {
            let mut out = std::io::stdout();
            for entry in entries {
                match entry {
                    // A closed stdout drops the line.
                    Entry::Line(line) => {
                        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
                    }
                    Entry::Written(told) => {
                        let _ = told.send(());
                    }
                }
            }
        });
    writer.is_ok().then_some(queue)
});

pub fn line(level: u8, message: &str) {
    if level < LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let label = match level {
        DEBUG => "DEBUG",
        INFO => "INFO",
        WARNING => "WARNING",
        _ => "ERROR",
    };
    let name = NAME.get().copied().unwrap_or("cmlr");
    let line = format!("{} {label} {name} {message}", timestamp());
    if let Some(queue) = QUEUE.as_ref() {
        let _ = queue.try_send(Entry::Line(line));
    }
}

/// Before the program ends: gives the lines that wait a moment to be written.
pub fn flush() {
    let (told, written) = sync_channel(1);
    if let Some(queue) = QUEUE.as_ref()
        && queue.try_send(Entry::Written(told)).is_ok()
    {
        let _ = written.recv_timeout(Duration::from_millis(500));
    }
}

/// Local time, as the Python programs write it.
fn timestamp() -> impl std::fmt::Display {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f")
}
