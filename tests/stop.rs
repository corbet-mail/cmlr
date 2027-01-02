//! Stopping the outbound bridge: the mail in hand is finished and answered, no provider is newly asked, and it ends
//! within a bound. A mail not answered 250 stays with the mail server; a provider asked after a stop, or a call cut
//! after it began, would lose or double one.

mod common;

use std::io::Write;
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::outbound::{Bridge, environment, start};
use common::provider::{Act, Providers};
use common::smtp::Client;
use common::{Program, Which, implementations, listen, port, wait_for};
use nix::fcntl::{FcntlArg, fcntl};
use nix::sys::signal::Signal;

const MESSAGE: &[u8] = b"From: a@example.org\r\nTo: <b@example.net>\r\nSubject: s\r\n\r\nbody\r\n";
const LATER: &str = "421 4.3.2 shutting down, try again later";

/// A client that has sent its whole message.
fn submitted(port: u16) -> Client {
    let mut client = Client::connect(port);
    for command in [
        "EHLO mx.example.org",
        "MAIL FROM:<a@example.org>",
        "RCPT TO:<b@example.net>",
        "DATA",
    ] {
        client.command(command);
    }
    client.send(MESSAGE);
    client.send(b".\r\n");
    client
}

/// A bridge with a message at the first provider, which does `act`.
fn calling(which: Which, act: Act, extra: &[(&str, &str)]) -> (Providers, Bridge, Client) {
    let providers = Providers::start();
    providers.script("resend", &[act]);
    let bridge = start(which, &providers, extra);
    let client = submitted(bridge.port);
    wait_for("the request", || providers.received().len() == 1);
    (providers, bridge, client)
}

fn refused(port: u16) {
    wait_for("the listener to close", || {
        TcpStream::connect(("127.0.0.1", port)).is_err()
    });
}

fn exit(bridge: &mut Bridge) -> i32 {
    bridge
        .program
        .wait(Duration::from_secs(20))
        .expect("an exit code")
}

#[test]
fn an_idle_bridge_ends_with_0_on_either_signal() {
    for which in implementations() {
        for signal in [Signal::SIGTERM, Signal::SIGINT] {
            let providers = Providers::start();
            let mut bridge = start(which, &providers, &[]);
            bridge.program.signal(signal);
            assert_eq!(exit(&mut bridge), 0, "{which:?}: {}", bridge.program.text());
        }
    }
}

/// `env` blocks the signal and the shell raises it: it is pending when the program starts, as one that arrives in the
/// middle of starting is.
#[test]
fn a_signal_that_is_there_at_the_start_ends_it_before_it_listens() {
    for which in implementations() {
        let providers = Providers::start();
        let program = Program::command(which, "outbound");
        let mut command = Command::new("/usr/bin/env");
        command
            .args(["--block-signal=TERM", "/bin/sh", "-c"])
            .args([r#"kill -TERM $$; exec "$@""#, "sh"])
            .arg(program.get_program())
            .args(program.get_args());
        let listen = port();
        let mut started = Program::spawn(
            command,
            &environment(&providers, listen, &[]),
            Stdio::piped(),
        );
        assert_eq!(
            started.wait(Duration::from_secs(20)),
            Some(0),
            "{which:?}: {}",
            started.text()
        );
        assert!(
            !started.text().contains("listening"),
            "{which:?}: {}",
            started.text()
        );
    }
}

#[test]
fn a_taken_port_ends_it_without_saying_it_listens() {
    for which in implementations() {
        let providers = Providers::start();
        let taken = listen();
        let listen = taken.local_addr().expect("address").port();
        let mut program = Program::start(which, "outbound", &environment(&providers, listen, &[]));
        let code = program.wait(Duration::from_secs(20));
        assert!(code.is_some_and(|c| c != 0), "{which:?}: {code:?}");
        assert!(
            !program.text().contains("listening"),
            "{which:?}: {}",
            program.text()
        );
    }
}

/// Connections that hold no whole message are cut: silent ones, and one in the middle of its data.
#[test]
fn connections_without_a_whole_message_are_cut() {
    for which in implementations() {
        let providers = Providers::start();
        let mut bridge = start(which, &providers, &[]);
        let _unread = TcpStream::connect(("127.0.0.1", bridge.port)).expect("connect");
        let mut greeted = Client::connect(bridge.port);
        let mut half = Client::connect(bridge.port);
        for command in [
            "EHLO mx.example.org",
            "MAIL FROM:<a@example.org>",
            "RCPT TO:<b@example.net>",
            "DATA",
        ] {
            half.command(command);
        }
        half.send(&MESSAGE[..20]);
        std::thread::sleep(Duration::from_millis(200));
        let asked = Instant::now();
        assert_eq!(
            bridge.program.stop(),
            0,
            "{which:?}: {}",
            bridge.program.text()
        );
        assert!(asked.elapsed() < Duration::from_secs(5), "{which:?}");
        assert_eq!(greeted.reply(), "", "{which:?}");
        assert_eq!(
            half.reply(),
            "",
            "{which:?}: no reply, so the mail server keeps it"
        );
        assert!(providers.received().is_empty(), "{which:?}");
    }
}

#[test]
fn the_mail_in_hand_is_delivered_and_answered() {
    for which in implementations() {
        let (providers, mut bridge, mut client) =
            calling(which, Act::Late(Duration::from_secs(2)), &[]);
        bridge.program.signal(Signal::SIGTERM);
        refused(bridge.port);
        assert_eq!(client.reply(), "250 2.0.0 accepted via resend", "{which:?}");
        assert_eq!(client.reply(), "", "{which:?}: then the connection closes");
        assert_eq!(exit(&mut bridge), 0, "{which:?}: {}", bridge.program.text());
        assert_eq!(providers.received().len(), 1, "{which:?}");
    }
}

#[test]
fn an_answer_that_comes_slowly_does_not_send_the_mail_again() {
    for which in implementations() {
        for stopped in [false, true] {
            // Headers and each half of the body within the timeout, all of it beyond.
            let (providers, mut bridge, mut client) = calling(
                which,
                Act::SlowBody(Duration::from_millis(1200)),
                &[("BRIDGE_HTTP_TIMEOUT", "2")],
            );
            if stopped {
                bridge.program.signal(Signal::SIGTERM);
            }
            assert_eq!(
                client.reply(),
                "250 2.0.0 accepted via resend",
                "{which:?} {stopped}: {}",
                bridge.program.text()
            );
            assert_eq!(providers.received().len(), 1, "{which:?} {stopped}");
            drop(client);
            if !stopped {
                bridge.program.signal(Signal::SIGTERM);
            }
            assert_eq!(exit(&mut bridge), 0, "{which:?}: {}", bridge.program.text());
        }
    }
}

#[test]
fn a_failure_after_the_stop_asks_no_further_provider() {
    for which in implementations() {
        let (providers, mut bridge, mut client) =
            calling(which, Act::LateAnswer(Duration::from_secs(2), 500), &[]);
        bridge.program.signal(Signal::SIGTERM);
        refused(bridge.port);
        assert_eq!(
            client.reply(),
            LATER,
            "{which:?}: {}",
            bridge.program.text()
        );
        assert_eq!(exit(&mut bridge), 0, "{which:?}: {}", bridge.program.text());
        assert_eq!(providers.received().len(), 1, "{which:?}");
    }
}

/// The name lookup, the connection and its handshake come before anything is sent: a stop there starts no call.
#[test]
fn a_stop_while_still_connecting_sends_nothing() {
    for which in implementations() {
        let providers = Providers::start();
        providers.script("resend", &[Act::SlowConnect(Duration::from_secs(2))]);
        let mut bridge = start(which, &providers, &[]);
        let mut client = submitted(bridge.port);
        std::thread::sleep(Duration::from_millis(700));
        bridge.program.signal(Signal::SIGTERM);
        assert_eq!(
            client.reply(),
            LATER,
            "{which:?}: {}",
            bridge.program.text()
        );
        assert_eq!(exit(&mut bridge), 0, "{which:?}: {}", bridge.program.text());
        assert!(providers.received().is_empty(), "{which:?}");
    }
}

#[test]
fn a_call_longer_than_the_limit_is_cut_without_an_answer() {
    for which in implementations() {
        let (_providers, mut bridge, mut client) = calling(
            which,
            Act::Silent,
            &[
                ("BRIDGE_HTTP_TIMEOUT", "30"),
                ("BRIDGE_SHUTDOWN_TIMEOUT", "1.5"),
            ],
        );
        let asked = Instant::now();
        bridge.program.signal(Signal::SIGTERM);
        assert_eq!(exit(&mut bridge), 1, "{which:?}: {}", bridge.program.text());
        let took = asked.elapsed();
        assert!(took >= Duration::from_millis(1400), "{which:?}: {took:?}");
        assert!(took < Duration::from_secs(5), "{which:?}: {took:?}");
        assert_eq!(
            client.reply(),
            "",
            "{which:?}: no reply, so the mail server keeps it"
        );
    }
}

#[test]
fn a_second_signal_ends_it_at_once() {
    for which in implementations() {
        for (second, code) in [(Signal::SIGTERM, 143), (Signal::SIGINT, 130)] {
            let (_providers, mut bridge, mut client) =
                calling(which, Act::Silent, &[("BRIDGE_HTTP_TIMEOUT", "30")]);
            bridge.program.signal(Signal::SIGTERM);
            refused(bridge.port);
            let asked = Instant::now();
            bridge.program.signal(second);
            assert_eq!(
                exit(&mut bridge),
                code,
                "{which:?}: {}",
                bridge.program.text()
            );
            assert!(asked.elapsed() < Duration::from_secs(3), "{which:?}");
            assert_eq!(client.reply(), "", "{which:?}");
        }
    }
}

/// A log nobody reads fills its pipe and the line that says "listening" hangs. The bridge still stops; the Rust one,
/// which waits for no log, as after any other stop.
#[test]
fn a_full_log_pipe_holds_up_no_stop() {
    for which in implementations() {
        for (second, code) in [(None, 1), (Some(Signal::SIGTERM), 143)] {
            let (reader, mut writer) = std::io::pipe().expect("pipe");
            let room = fcntl(&writer, FcntlArg::F_GETPIPE_SZ).expect("size");
            writer
                .write_all(&vec![b'x'; usize::try_from(room).expect("size")])
                .expect("fill");
            let providers = Providers::start();
            let listen = port();
            let limit = if second.is_some() { "30" } else { "1" };
            let mut program = Program::spawn(
                Program::command(which, "outbound"),
                &environment(&providers, listen, &[("BRIDGE_SHUTDOWN_TIMEOUT", limit)]),
                Stdio::from(writer),
            );
            // Connecting only: the Python program cannot greet while its log hangs.
            program.ready(listen, |_| true);
            std::thread::sleep(Duration::from_millis(300));
            program.signal(Signal::SIGTERM);
            if let Some(second) = second {
                std::thread::sleep(Duration::from_millis(300));
                program.signal(second);
            }
            assert_eq!(
                program.wait(Duration::from_secs(10)),
                Some(if which == Which::Rust { 0 } else { code }),
                "{which:?}: {}",
                program.text()
            );
            drop(reader);
        }
    }
}
