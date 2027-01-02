//! The pause switch: a file holding "false" (running) or "true" (paused). Anything else, or no readable file, pauses:
//! a typo must not hide a wanted pause, and a refused delivery is only a delay.

use std::io::Read;
use std::path::Path;

use cmlr::log;
use cmlr::pyrepr::str_repr;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

fn error_name(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind as E;
    match kind {
        E::NotFound => "FileNotFoundError",
        E::IsADirectory => "IsADirectoryError",
        E::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

/// None when deliveries may proceed, else the reason. An empty path means there is no switch.
pub fn state(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut content = Vec::new();
    // 64 characters of at most four bytes each.
    let read = std::fs::File::open(path).and_then(|f| f.take(256).read_to_end(&mut content));
    if let Err(error) = read {
        return Some(format!("switch unreadable ({})", error_name(error.kind())));
    }
    let text: String = String::from_utf8_lossy(&content).chars().take(64).collect();
    match text.trim().to_lowercase().as_str() {
        "false" => None,
        "true" => Some("paused".into()),
        other => {
            let start: String = other.chars().take(20).collect();
            Some(format!("switch garbled ({})", str_repr(&start)))
        }
    }
}

/// A change of any kind in the directory of the switch: written, replaced, linked anew, its rights changed.
fn inotify(directory: &Path) -> nix::Result<Inotify> {
    let events = AddWatchFlags::IN_MODIFY
        | AddWatchFlags::IN_ATTRIB
        | AddWatchFlags::IN_CLOSE_WRITE
        | AddWatchFlags::IN_MOVED_TO
        | AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_DELETE;
    let watching = Inotify::init(InitFlags::IN_CLOEXEC)?;
    watching.add_watch(directory, events)?;
    Ok(watching)
}

/// Calls `on_running` each time the switch turns from paused to running. The directory is watched: a ConfigMap
/// volume swaps a link in it, an edited file changes in it. Without a watch the caller's own retries find the bridge.
pub fn watch(path: &str, on_running: impl Fn() + Send + 'static) {
    if path.is_empty() {
        return;
    }
    let directory = std::path::absolute(path)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| ".".into());
    let watching = match inotify(&directory) {
        Ok(watching) => watching,
        Err(error) => {
            log::line(
                log::WARNING,
                &format!(
                    "pause switch not watched ({error}): the Worker's own backoff will find the bridge running again"
                ),
            );
            return;
        }
    };
    let path = path.to_string();
    let mut paused = state(&path).is_some();
    std::thread::spawn(move || {
        while watching.read_events().is_ok() {
            let now = state(&path).is_some();
            if paused && !now {
                log::line(log::INFO, "pause switch turned off");
                on_running();
            }
            paused = now;
        }
    });
}
