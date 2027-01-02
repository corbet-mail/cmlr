//! Log lines in the format of the Python programs: `%(asctime)s %(levelname)s %(name)s %(message)s` on stdout.

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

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
    // A closed stdout must never stop a delivery.
    let out = std::io::stdout();
    let mut out = out.lock();
    let _ = writeln!(out, "{} {label} {name} {message}", timestamp());
    let _ = out.flush();
}

/// Local time, as the Python programs write it.
fn timestamp() -> impl std::fmt::Display {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f")
}
