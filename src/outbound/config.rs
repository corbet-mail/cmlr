//! The environment, read once at start.

use std::net::IpAddr;
use std::time::Duration;

use crate::relay::Relay;

pub struct Config {
    pub host: String,
    pub port: u16,
    pub timeout: Duration,
    /// How long a stop may take. More than `timeout`, so that a call in hand can end and be answered.
    pub shutdown_timeout: Duration,
    pub max_size: usize,
    pub allowed: Vec<(IpAddr, u8)>,
    pub nat64: Vec<IpAddr>,
    pub chain: Vec<Relay>,
    pub ms_relay: Relay,
    pub ms_enabled: bool,
    keys: [String; 5],
}

const DEFAULT_CHAIN: [Relay; 4] = [
    Relay::Brevo,
    Relay::Resend,
    Relay::Mailersend,
    Relay::Smtp2go,
];
const KNOWN: &str = "brevo, resend, mailersend, smtp2go, postmark";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn trimmed(name: &str) -> String {
    var(name).unwrap_or_default().trim().to_string()
}

fn number<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match var(name) {
        Some(value) => value
            .trim()
            .parse()
            .map_err(|_| format!("{name} is not a number")),
        None => Ok(default),
    }
}

fn seconds(name: &str, default: f64) -> Result<Duration, String> {
    Duration::try_from_secs_f64(number(name, default)?)
        .map_err(|_| format!("{name} is not a duration"))
}

/// An address, `address/prefix` or `address/netmask`.
fn network(part: &str) -> Option<(IpAddr, u8)> {
    let (address, mask) = match part.split_once('/') {
        Some((address, mask)) => (address, Some(mask)),
        None => (part, None),
    };
    let address: IpAddr = address.parse().ok()?;
    let width: u8 = if address.is_ipv4() { 32 } else { 128 };
    let prefix = match mask {
        None => width,
        Some(mask) => match mask.parse::<u8>() {
            Ok(prefix) => (prefix <= width).then_some(prefix)?,
            Err(_) => {
                let IpAddr::V4(mask) = mask.parse().ok()? else {
                    return None;
                };
                let bits = u32::from(mask);
                // A netmask (ones first) or a host mask (ones last).
                if bits.leading_ones() == bits.count_ones() {
                    bits.count_ones() as u8
                } else if bits.trailing_ones() == bits.count_ones() {
                    32 - bits.count_ones() as u8
                } else {
                    return None;
                }
            }
        },
    };
    Some((mask_address(address, prefix), prefix))
}

fn mask_address(address: IpAddr, prefix: u8) -> IpAddr {
    match address {
        IpAddr::V4(a) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4((u32::from(a) & mask).into())
        }
        IpAddr::V6(a) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6((u128::from(a) & mask).into())
        }
    }
}

/// Empty or unset means loopback only, never everyone.
fn allowed_clients(raw: &str) -> Result<Vec<(IpAddr, u8)>, String> {
    let raw = raw.trim();
    let raw = if raw.is_empty() {
        "127.0.0.1/32,::1/128"
    } else {
        raw
    };
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            network(part).ok_or_else(|| "BRIDGE_ALLOWED_CLIENTS: not a network".to_string())
        })
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let keys = [
            "BREVO_API_KEY",
            "RESEND_API_KEY",
            "MAILERSEND_API_KEY",
            "SMTP2GO_API_KEY",
            "POSTMARK_API_KEY",
        ]
        .map(trimmed);
        let timeout = seconds("BRIDGE_HTTP_TIMEOUT", 30.0)?;
        let shutdown_timeout = seconds("BRIDGE_SHUTDOWN_TIMEOUT", 35.0)?;
        let resolvers = var("BRIDGE_NAT64_RESOLVERS")
            .unwrap_or_else(|| "2a00:1098:2c::1,2a00:1098:2b::1,2a01:4f8:c2c:123f::1".into());
        let nat64 = resolvers
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(|r| {
                r.parse()
                    .map_err(|_| "BRIDGE_NAT64_RESOLVERS: not an address".to_string())
            })
            .collect::<Result<_, _>>()?;

        let raw_chain = trimmed("BRIDGE_RELAY_CHAIN");
        let order: Vec<Relay> = if raw_chain.is_empty() {
            DEFAULT_CHAIN.to_vec()
        } else {
            let names: Vec<String> = raw_chain
                .split(',')
                .map(|p| p.trim().to_lowercase())
                .filter(|p| !p.is_empty())
                .collect();
            let unknown: Vec<&str> = names
                .iter()
                .filter(|n| Relay::from_name(n).is_none())
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                return Err(format!(
                    "BRIDGE_RELAY_CHAIN names unknown relay(s): {} (known: {KNOWN})",
                    unknown.join(", ")
                ));
            }
            names.iter().filter_map(|n| Relay::from_name(n)).collect()
        };
        let chain = order
            .into_iter()
            .filter(|r| !keys[*r as usize].is_empty())
            .collect();

        let ms_name = var("BRIDGE_MS_ROUTING_RELAY")
            .unwrap_or_else(|| "postmark".into())
            .trim()
            .to_lowercase();
        let ms_relay = Relay::from_name(&ms_name).ok_or_else(|| {
            format!("BRIDGE_MS_ROUTING_RELAY names an unknown relay: {ms_name} (known: {KNOWN})")
        })?;
        let ms_switch = var("BRIDGE_MS_ROUTING_ENABLE")
            .unwrap_or_else(|| "true".into())
            .trim()
            .to_lowercase();
        let ms_enabled = !matches!(ms_switch.as_str(), "0" | "false" | "no" | "off")
            && !keys[ms_relay as usize].is_empty();

        Ok(Config {
            host: var("BRIDGE_HOST").unwrap_or_else(|| "127.0.0.1".into()),
            port: number("BRIDGE_PORT", 2525)?,
            timeout,
            shutdown_timeout,
            max_size: number("BRIDGE_MAX_MESSAGE_SIZE", 25 * 1024 * 1024)?,
            allowed: allowed_clients(&var("BRIDGE_ALLOWED_CLIENTS").unwrap_or_default())?,
            nat64,
            chain,
            ms_relay,
            ms_enabled,
            keys,
        })
    }

    pub fn key(&self, relay: Relay) -> &str {
        &self.keys[relay as usize]
    }

    pub fn client_allowed(&self, client: IpAddr) -> bool {
        // A listener on `::` takes IPv4 too, as `::ffff:a.b.c.d`: that is the IPv4 client the list speaks of.
        let client = client.to_canonical();
        self.allowed.iter().any(|&(network, prefix)| {
            network.is_ipv4() == client.is_ipv4() && mask_address(client, prefix) == network
        })
    }

    pub fn summary(&self) -> String {
        let nets: Vec<String> = self
            .allowed
            .iter()
            .map(|(a, p)| format!("{a}/{p}"))
            .collect();
        let chain: Vec<&str> = self.chain.iter().map(|r| r.name()).collect();
        format!(
            "mail-bridge listening on {}:{} (allowed clients: {}); relay chain: {}; MS-routing={} (relay={})",
            self.host,
            self.port,
            nets.join(", "),
            chain.join(", "),
            if self.ms_enabled { "on" } else { "off" },
            self.ms_relay.name(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nets(raw: &str) -> Vec<String> {
        allowed_clients(raw)
            .expect("networks")
            .iter()
            .map(|(a, p)| format!("{a}/{p}"))
            .collect()
    }

    fn allows(raw: &str, client: &str) -> bool {
        let config = Config {
            allowed: allowed_clients(raw).expect("networks"),
            ..defaults()
        };
        config.client_allowed(client.parse().expect("address"))
    }

    fn defaults() -> Config {
        // No variable of ours is set in a test run.
        Config::from_env().expect("the defaults")
    }

    #[test]
    fn empty_allow_list_means_loopback_only() {
        assert_eq!(nets(""), ["127.0.0.1/32", "::1/128"]);
    }

    #[test]
    fn whitespace_only_allow_list_also_means_loopback() {
        assert_eq!(nets("   "), nets(""));
    }

    #[test]
    fn bare_address_becomes_a_host_route() {
        assert_eq!(nets("192.0.2.5"), ["192.0.2.5/32"]);
    }

    #[test]
    fn cidr_and_mixed_families_parse() {
        assert_eq!(
            nets("10.0.0.0/24, 192.0.2.5, 2001:db8::/32"),
            ["10.0.0.0/24", "192.0.2.5/32", "2001:db8::/32"]
        );
    }

    #[test]
    fn default_nets_admit_loopback_and_refuse_the_internet() {
        assert!(allows("", "127.0.0.1"));
        assert!(allows("", "::1"));
        assert!(!allows("", "203.0.113.5"));
        assert!(!allows("", "10.0.0.1"));
    }

    #[test]
    fn an_ipv4_client_of_an_ipv6_socket_is_judged_as_ipv4() {
        assert!(allows("", "::ffff:127.0.0.1"));
        assert!(allows("192.0.2.0/24", "::ffff:192.0.2.5"));
        assert!(!allows("", "::ffff:203.0.113.5"));
        assert!(!allows("::1", "::ffff:127.0.0.1"));
    }

    /// The address of a connection is always an address here; what can be unreadable is the list, and then nothing
    /// starts.
    #[test]
    fn unparseable_or_absent_address_is_refused() {
        for raw in ["not-an-ip", "127.0.0.1extra", "10.0.0.0/33"] {
            assert!(allowed_clients(raw).is_err(), "{raw}");
        }
        assert!(allowed_clients(",").expect("empty").is_empty());
    }

    #[test]
    fn listen_host_defaults_to_loopback() {
        assert_eq!(defaults().host, "127.0.0.1");
    }

    #[test]
    fn shutdown_timeout_exceeds_http_timeout() {
        let config = defaults();
        assert!(config.shutdown_timeout > config.timeout);
        assert_eq!(config.shutdown_timeout, Duration::from_secs(35));
    }
}
