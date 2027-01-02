//! The mail server's LMTP listener, faked: a script of what it says at each step, and a record of what it heard.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum Say {
    /// The usual answer of that step.
    Usual,
    Reply(&'static str),
    /// Exactly these bytes, and the connection ends.
    Raw(&'static str),
    /// Lines of a reply that never ends.
    Endless,
    Close,
    /// Nothing, until the other side gives up.
    Silent,
}

/// The steps of one transaction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Greeting,
    Lhlo,
    Mail,
    Rcpt,
    Data,
    End,
    Quit,
}

#[derive(Default)]
struct State {
    scripts: Vec<(Step, VecDeque<Say>)>,
    commands: Vec<String>,
    messages: Vec<Vec<u8>>,
    connections: usize,
}

#[derive(Clone)]
pub struct Lmtp {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

impl Lmtp {
    pub fn start() -> Lmtp {
        let listener = super::listen();
        let port = listener.local_addr().expect("address").port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                state.lock().unwrap().connections += 1;
                std::thread::spawn(move || serve(stream, &state));
            }
        });
        Lmtp { port, state }
    }

    /// The answers of a step, one per connection; after them the usual one.
    pub fn script(&self, step: Step, says: &[Say]) {
        self.state
            .lock()
            .unwrap()
            .scripts
            .push((step, says.iter().cloned().collect()));
    }

    pub fn reset(&self) {
        *self.state.lock().unwrap() = State::default();
    }

    pub fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }

    pub fn messages(&self) -> Vec<Vec<u8>> {
        self.state.lock().unwrap().messages.clone()
    }

    pub fn connections(&self) -> usize {
        self.state.lock().unwrap().connections
    }
}

fn next(state: &Mutex<State>, step: Step) -> Say {
    state
        .lock()
        .unwrap()
        .scripts
        .iter_mut()
        .find(|s| s.0 == step)
        .and_then(|s| s.1.pop_front())
        .unwrap_or(Say::Usual)
}

/// Says the step's line; false when the connection is to end.
fn say(stream: &mut TcpStream, state: &Mutex<State>, step: Step, usual: &str) -> Option<bool> {
    let line = match next(state, step) {
        Say::Usual => usual.to_string(),
        Say::Reply(line) => line.to_string(),
        Say::Close => return None,
        Say::Raw(bytes) => {
            super::write_all(stream, bytes.as_bytes());
            return None;
        }
        Say::Endless => {
            while std::io::Write::write_all(stream, b"250-more\r\n").is_ok() {}
            return None;
        }
        Say::Silent => {
            let mut byte = [0];
            let _ = stream.read(&mut byte);
            return None;
        }
    };
    super::write_all(stream, format!("{line}\r\n").as_bytes());
    Some(line.starts_with('2') || line.starts_with('3'))
}

fn serve(mut stream: TcpStream, state: &Mutex<State>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    if say(
        &mut stream,
        state,
        Step::Greeting,
        "220 mail.example.test LMTP",
    )
    .is_none()
    {
        return;
    }
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
            return;
        }
        let command = String::from_utf8_lossy(&line).trim_end().to_string();
        state.lock().unwrap().commands.push(command.clone());
        let verb = command.split(' ').next().unwrap_or("").to_ascii_uppercase();
        let said = match verb.as_str() {
            "LHLO" => say(
                &mut stream,
                state,
                Step::Lhlo,
                "250-mail.example.test\r\n250 PIPELINING",
            ),
            "MAIL" => say(&mut stream, state, Step::Mail, "250 2.1.0 OK"),
            "RCPT" => say(&mut stream, state, Step::Rcpt, "250 2.1.5 OK"),
            "DATA" => match say(&mut stream, state, Step::Data, "354 go") {
                Some(true) => {
                    let mut message = Vec::new();
                    loop {
                        let mut line = Vec::new();
                        if reader.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if line == b".\r\n" {
                            break;
                        }
                        message.extend_from_slice(&line);
                    }
                    state.lock().unwrap().messages.push(message);
                    say(&mut stream, state, Step::End, "250 2.0.0 OK")
                }
                other => other,
            },
            "QUIT" => {
                say(&mut stream, state, Step::Quit, "221 bye");
                return;
            }
            _ => Some(false),
        };
        if said.is_none() {
            return;
        }
    }
}
