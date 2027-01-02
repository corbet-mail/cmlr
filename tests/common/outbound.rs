//! The outbound bridge in front of the faked providers.

use std::io::Read;

use super::provider::Providers;
use super::{Program, Which, port};

const KEYS: [(&str, &str); 5] = [
    ("BREVO_API_KEY", "key-brevo"),
    ("RESEND_API_KEY", "key-resend"),
    ("MAILERSEND_API_KEY", "key-mailersend"),
    ("SMTP2GO_API_KEY", "key-smtp2go"),
    ("POSTMARK_API_KEY", "key-postmark"),
];

pub struct Bridge {
    pub program: Program,
    pub port: u16,
}

pub fn environment(
    providers: &Providers,
    port: u16,
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut env: Vec<(&str, String)> = vec![
        ("BRIDGE_HOST", "127.0.0.1".into()),
        ("BRIDGE_PORT", port.to_string()),
        ("BRIDGE_HTTP_TIMEOUT", "10".into()),
        ("BRIDGE_NAT64_RESOLVERS", String::new()),
        (
            "BRIDGE_RELAY_CHAIN",
            "resend,brevo,mailersend,smtp2go".into(),
        ),
        ("HTTPS_PROXY", providers.proxy.clone()),
        ("SSL_CERT_FILE", providers.ca_file.display().to_string()),
    ];
    env.extend(KEYS.iter().map(|&(k, v)| (k, v.to_string())));
    for &(key, value) in extra {
        env.retain(|(k, _)| *k != key);
        env.push((key, value.to_string()));
    }
    env.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// Started and greeting.
pub fn start(which: Which, providers: &Providers, extra: &[(&str, &str)]) -> Bridge {
    let port = port();
    let mut program = Program::start(which, "outbound", &environment(providers, port, extra));
    program.ready(port, |stream| {
        let mut banner = [0; 4];
        stream.read_exact(&mut banner).is_ok() && &banner == b"220 "
    });
    Bridge { program, port }
}

/// The Rust program, for the rules that are its own.
pub fn rust(providers: &Providers, extra: &[(&str, &str)]) -> Bridge {
    start(Which::Rust, providers, extra)
}
