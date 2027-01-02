//! `socket.getfqdn()`: the name of this host as both programs announce it.

use std::net::ToSocketAddrs;

pub fn fqdn() -> String {
    let Ok(name) = nix::unistd::gethostname() else {
        return "localhost".into();
    };
    let name = name.to_string_lossy().into_owned();
    match reverse(&name) {
        Some(full) if full.contains('.') => full,
        _ => name,
    }
}

/// The name the host's first address resolves back to.
fn reverse(name: &str) -> Option<String> {
    let address = (name, 0).to_socket_addrs().ok()?.next()?.ip();
    // An address without a name comes back as itself, which has dots and is not one.
    dns_lookup::lookup_addr(&address)
        .ok()
        .filter(|found| found.parse::<std::net::IpAddr>().is_err())
}
