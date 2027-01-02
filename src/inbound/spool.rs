//! The message between the HTTP request and the LMTP transactions: a small one in memory, a larger one in a file
//! that is unlinked at once. Where that file cannot be made or written, the message is refused for now.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

const IN_MEMORY: usize = 1024 * 1024;

pub enum Spool {
    Memory(Vec<u8>),
    File(File),
}

fn temporary() -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "cmlr-inbound.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

impl Spool {
    pub fn new() -> Self {
        Spool::Memory(Vec::new())
    }

    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Spool::File(file) => file.write_all(data),
            Spool::Memory(held) => {
                if held.len() + data.len() > IN_MEMORY {
                    let mut file = temporary()?;
                    file.write_all(held)?;
                    file.write_all(data)?;
                    *self = Spool::File(file);
                } else {
                    held.extend_from_slice(data);
                }
                Ok(())
            }
        }
    }

    /// The whole message from its start.
    pub fn read(&self) -> io::Result<Box<dyn Read + '_>> {
        Ok(match self {
            Spool::Memory(held) => Box::new(&held[..]),
            Spool::File(file) => {
                let mut file = file;
                file.seek(SeekFrom::Start(0))?;
                Box::new(file)
            }
        })
    }
}
