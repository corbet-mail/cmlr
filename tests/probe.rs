//! `--probe` on both programs.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::{Program, Which, port};

fn probe(binary: &str, env: &[(&str, String)]) -> i32 {
    let asked = Instant::now();
    let status = Command::new(binary)
        .arg("--probe")
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .status()
        .expect("run");
    // The program gives up after 1.8 s; a loaded machine needs a while to start it.
    assert!(asked.elapsed() < Duration::from_secs(10), "{env:?}");
    status.code().expect("exit code")
}

#[test]
fn a_probe_asks_the_listener() {
    for (bridge, binary, host_name, port_name, secret) in [
        (
            "outbound",
            env!("CARGO_BIN_EXE_cmlr-outbound-bridge"),
            "BRIDGE_HOST",
            "BRIDGE_PORT",
            ("BREVO_API_KEY", "key"),
        ),
        (
            "inbound",
            env!("CARGO_BIN_EXE_cmlr-inbound-bridge"),
            "INBOUND_BRIDGE_HOST",
            "INBOUND_BRIDGE_PORT",
            ("INBOUND_BRIDGE_SECRET", "secret"),
        ),
    ] {
        let number = port();
        let at = |host: &str| {
            [
                (host_name, host.to_string()),
                (port_name, number.to_string()),
            ]
        };
        assert_eq!(
            probe(binary, &at("127.0.0.1")),
            1,
            "{bridge}: nothing listens"
        );
        let env: Vec<(String, String)> = [
            (host_name, "0.0.0.0"),
            (port_name, &number.to_string()),
            secret,
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        let mut program = Program::start(Which::Rust, bridge, &env);
        program.ready(number, |_| true);
        for host in ["127.0.0.1", "0.0.0.0", "", "localhost"] {
            assert_eq!(probe(binary, &at(host)), 0, "{bridge} {host}");
        }
        // Frozen, its socket still takes connections.
        program.signal(nix::sys::signal::Signal::SIGSTOP);
        assert_eq!(probe(binary, &at("127.0.0.1")), 1, "{bridge}: frozen");
        program.signal(nix::sys::signal::Signal::SIGCONT);
        assert_eq!(probe(binary, &at("127.0.0.1")), 0, "{bridge}: thawed");
        assert!(!program.text().contains("probe"), "{}", program.text());
        assert_eq!(program.stop(), 0);
        // An address that answers nothing is given up in time.
        assert_eq!(probe(binary, &at("192.0.2.1")), 1, "{bridge}");
        assert_eq!(
            probe(binary, &[(port_name, "none".to_string())]),
            1,
            "{bridge}"
        );
    }
}
