//! A mail server's side of an SMTP conversation.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

pub struct Client {
    pub stream: BufReader<TcpStream>,
}

impl Client {
    pub fn connect(port: u16) -> Client {
        Client::try_connect(port).expect("no greeting")
    }

    /// None when the server closes instead of greeting, as one does that limits how often an address connects.
    pub fn try_connect(port: u16) -> Option<Client> {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let mut client = Client {
            stream: BufReader::new(stream),
        };
        client.reply().starts_with("220 ").then_some(client)
    }

    /// The reply, its lines joined by "|"; "" when the connection is closed.
    pub fn reply(&mut self) -> String {
        let mut lines: Vec<String> = Vec::new();
        loop {
            let mut line = String::new();
            if self.stream.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let line = line.trim_end().to_string();
            let more = line.as_bytes().get(3) == Some(&b'-');
            lines.push(line);
            if !more {
                break;
            }
        }
        lines.join("|")
    }

    pub fn send(&mut self, data: &[u8]) {
        let _ = self.stream.get_mut().write_all(data);
    }

    pub fn command(&mut self, command: &str) -> String {
        self.send(format!("{command}\r\n").as_bytes());
        self.reply()
    }

    /// A whole transaction; returns the reply to each step, stopping at the first refusal.
    pub fn transaction(&mut self, from: &str, to: &[&str], message: &[u8]) -> Vec<String> {
        let mut replies = vec![self.command("EHLO mx.example.org")];
        replies.push(self.command(&format!("MAIL FROM:<{from}>")));
        for to in to {
            replies.push(self.command(&format!("RCPT TO:<{to}>")));
        }
        replies.push(self.command("DATA"));
        if !replies.last().is_some_and(|r| r.starts_with("354")) {
            return replies;
        }
        self.send(message);
        self.send(b".\r\n");
        replies.push(self.reply());
        replies
    }
}
