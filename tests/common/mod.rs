//! What the comparison tests share.

#![allow(dead_code)]

use std::path::PathBuf;

pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The Python that runs the Python programs, when CMLR_PYTHON names one and they are still in the tree.
pub fn python() -> Option<String> {
    let python = std::env::var("CMLR_PYTHON").ok().filter(|p| !p.is_empty());
    let present = root().join("outbound-bridge/bridge.py").exists();
    match python {
        Some(python) if present => Some(python),
        _ => {
            eprintln!(
                "SKIPPED the comparison with Python: CMLR_PYTHON is not set or the Python programs are gone"
            );
            None
        }
    }
}

use std::io::{BufRead, BufReader, Read, Write};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The two implementations of one bridge.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Which {
    Python,
    Rust,
}

/// Python when there is one to compare with, then Rust.
pub fn implementations() -> Vec<Which> {
    let mut out = Vec::new();
    if python().is_some() {
        out.push(Which::Python);
    }
    out.push(Which::Rust);
    out
}

/// A free port below the ephemeral range, never handed out twice by this test process.
pub fn port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let base = 12000 + (std::process::id() % 150) as u16 * 120;
    loop {
        let port = base + NEXT.fetch_add(1, Ordering::SeqCst);
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// A listener on a port of its own.
pub fn listen() -> TcpListener {
    loop {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port())) {
            return listener;
        }
    }
}

pub struct Program {
    child: Child,
    output: Arc<Mutex<Vec<String>>>,
    readers: Vec<std::thread::JoinHandle<()>>,
}

impl Program {
    pub fn start(which: Which, bridge: &str, env: &[(String, String)]) -> Program {
        Program::spawn(Program::command(which, bridge), env, Stdio::piped())
    }

    /// The program of one bridge, without settings.
    pub fn command(which: Which, bridge: &str) -> Command {
        match which {
            Which::Python => {
                let mut command = Command::new(python().expect("python"));
                command
                    .args(["-B", "-u"])
                    .arg(root().join(format!("{bridge}-bridge/bridge.py")));
                command
            }
            Which::Rust => Command::new(match bridge {
                "outbound" => env!("CARGO_BIN_EXE_cmlr-outbound-bridge"),
                _ => env!("CARGO_BIN_EXE_cmlr-inbound-bridge"),
            }),
        }
    }

    /// Runs `command` with these settings only; what it writes is kept, unless `stdout` goes elsewhere.
    pub fn spawn(mut command: Command, env: &[(String, String)], stdout: Stdio) -> Program {
        command.env_clear().env("PATH", "/usr/bin:/bin");
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the bridge");
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut streams: Vec<Box<dyn Read + Send>> =
            vec![Box::new(child.stderr.take().expect("stderr"))];
        if let Some(stdout) = child.stdout.take() {
            streams.push(Box::new(stdout));
        }
        let readers = streams
            .into_iter()
            .map(|stream| {
                let output = output.clone();
                std::thread::spawn(move || {
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { break };
                        output.lock().unwrap().push(line);
                    }
                })
            })
            .collect();
        Program {
            child,
            output,
            readers,
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Waits until the port answers as `probe` expects.
    pub fn ready(&mut self, port: u16, probe: impl Fn(&mut TcpStream) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                if probe(&mut stream) {
                    return;
                }
            }
            if let Some(status) = self.child.try_wait().expect("wait") {
                panic!(
                    "the bridge ended before it listened: {status}\n{}",
                    self.text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the bridge never listened\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn text(&self) -> String {
        self.output.lock().unwrap().join("\n")
    }

    /// The lines of the program's own logger, without the time stamp.
    pub fn log(&self, logger: &str) -> Vec<String> {
        self.output
            .lock()
            .unwrap()
            .iter()
            .filter_map(|line| {
                let mut words = line.splitn(5, ' ');
                let (_date, _time) = (words.next()?, words.next()?);
                let (level, name, message) = (words.next()?, words.next()?, words.next()?);
                (name == logger).then(|| format!("{level} {message}"))
            })
            .collect()
    }

    pub fn signal(&self, signal: Signal) {
        let child = Pid::from_raw(i32::try_from(self.child.id()).expect("process id"));
        kill(child, signal).expect("signal");
    }

    /// The exit code, within the given time.
    pub fn wait(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                for reader in self.readers.drain(..) {
                    reader.join().ok();
                }
                return Some(status.code().unwrap_or(-1));
            }
            assert!(
                Instant::now() < deadline,
                "the bridge did not end\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops it with SIGTERM and returns the exit code.
    pub fn stop(&mut self) -> i32 {
        self.signal(Signal::SIGTERM);
        self.wait(Duration::from_secs(10)).expect("exit")
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits for something another thread records.
pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Reads an HTTP request: the request line, the headers and as much body as announced.
pub type Http = (String, Vec<(String, String)>, Vec<u8>);

pub fn read_http(stream: &mut impl Read) -> Option<Http> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let length = headers
        .iter()
        .find(|(n, _)| n == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((first.trim_end().to_string(), headers, body))
}

pub fn write_all(stream: &mut impl Write, data: &[u8]) {
    let _ = stream.write_all(data);
    let _ = stream.flush();
}

pub mod lmtp;
pub mod messages;
pub mod outbound;
pub mod provider;
pub mod smtp;
pub mod stalwart;

/// SIGTERM to a program whose output nobody reads; it must end.
pub fn stop_unread(child: &mut Child) {
    let id = Pid::from_raw(i32::try_from(child.id()).expect("process id"));
    kill(id, Signal::SIGTERM).expect("signal");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("wait") {
            assert_eq!(status.code(), Some(0));
            return;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the bridge did not end");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
