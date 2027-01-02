//! `--probe`: whether the running program answers on its own listener, for a readiness check where the listener is on
//! loopback and nothing outside can ask. The kernel takes connections for a program that is stuck, so an answer is
//! asked for.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

/// Under the two seconds a check is given.
const LIMIT: Duration = Duration::from_millis(1800);

pub fn requested() -> bool {
    std::env::args_os().nth(1).is_some_and(|a| a == "--probe")
}

/// What the listener is asked.
#[derive(Clone, Copy)]
pub enum Question {
    /// An SMTP server greets whoever connects.
    Smtp,
    /// An HTTP server answers a request; GET is refused without being logged.
    Http,
}

fn answers(mut stream: TcpStream, question: Question) -> std::io::Result<bool> {
    stream.set_read_timeout(Some(LIMIT))?;
    stream.set_write_timeout(Some(LIMIT))?;
    let (ask, expected, goodbye): (&[u8], &[u8], &[u8]) = match question {
        Question::Smtp => (b"", b"220 ", b"QUIT\r\n"),
        Question::Http => (
            b"GET / HTTP/1.1\r\nHost: probe\r\nConnection: close\r\n\r\n",
            b"HTTP/",
            b"",
        ),
    };
    stream.write_all(ask)?;
    let mut start = vec![0; expected.len()];
    stream.read_exact(&mut start)?;
    let _ = stream.write_all(goodbye);
    Ok(start == expected)
}

/// Exit 0 when the listener at the address the program listens on answers, else 1. The port is None when the variable
/// that names it cannot be read.
pub fn run(host: &str, port: Option<u16>, question: Question) -> ExitCode {
    let Some(port) = port else {
        return ExitCode::FAILURE;
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host }.to_string();
    let (answer, answered) = mpsc::channel();
    // A thread, so that a name that resolves slowly is inside the limit too.
    std::thread::spawn(move || {
        let open = (host.as_str(), port)
            .to_socket_addrs()
            .is_ok_and(|mut found| {
                found.any(|mut address| {
                    // Listening on every address: ask on loopback.
                    if address.ip().is_unspecified() {
                        address.set_ip(match address.ip() {
                            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
                        });
                    }
                    TcpStream::connect_timeout(&address, LIMIT)
                        .and_then(|stream| answers(stream, question))
                        .unwrap_or(false)
                })
            });
        let _ = answer.send(open);
    });
    match answered.recv_timeout(LIMIT) {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

/// The port as the programs read it: the variable, or the default.
pub fn port(name: &str, default: u16) -> Option<u16> {
    match std::env::var(name) {
        Ok(value) => value.trim().parse().ok(),
        Err(_) => Some(default),
    }
}
