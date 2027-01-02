//! The NAT64 address of an IPv4-only host: an AAAA query to the configured DNS64 resolvers.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout_at};

const LIFETIME: Duration = Duration::from_secs(8);
const PER_TRY: Duration = Duration::from_secs(2);
const AAAA: u16 = 28;

/// None when no resolvers are configured: the host connects to the real name.
pub async fn resolve(resolvers: &[IpAddr], host: &str) -> Result<Option<Ipv6Addr>, String> {
    if resolvers.is_empty() {
        return Ok(None);
    }
    let servers: Vec<SocketAddr> = resolvers.iter().map(|&a| (a, 53).into()).collect();
    query(&servers, host).await.map(Some)
}

async fn query(servers: &[SocketAddr], host: &str) -> Result<Ipv6Addr, String> {
    let deadline = Instant::now() + LIFETIME;
    let id = std::process::id() as u16 ^ Instant::now().elapsed().subsec_nanos() as u16;
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    // Recursion desired, one question.
    packet.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.split('.') {
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&AAAA.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());

    let mut last = "no resolver answered".to_string();
    // Those still worth asking. One that answers without an address, or cannot be asked, is done with and the next
    // one is asked; only those that stayed silent get another round.
    let mut waiting = servers.to_vec();
    while !waiting.is_empty() && Instant::now() < deadline {
        let mut silent = Vec::new();
        for server in waiting {
            let until = deadline.min(Instant::now() + PER_TRY);
            match timeout_at(until, ask(server, &packet)).await {
                Ok(Ok(answer)) => match first_aaaa(&answer) {
                    Ok(address) => return Ok(address),
                    Err(error) => last = error,
                },
                Ok(Err(error)) => last = error.to_string(),
                Err(_) => {
                    last = "the resolver did not answer in time".into();
                    silent.push(server);
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        waiting = silent;
    }
    Err(format!("DNS lookup failed: {last}"))
}

async fn ask(server: SocketAddr, packet: &[u8]) -> std::io::Result<Vec<u8>> {
    let local: SocketAddr = if server.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(server).await?;
    socket.send(packet).await?;
    let mut answer = vec![0; 4096];
    loop {
        let n = socket.recv(&mut answer).await?;
        // The same id, and a response.
        if n >= 12 && answer[..2] == packet[..2] && answer[2] & 0x80 != 0 {
            answer.truncate(n);
            return Ok(answer);
        }
    }
}

fn skip_name(data: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = *data.get(at)?;
        match length {
            0 => return Some(at + 1),
            l if l & 0xc0 == 0xc0 => return Some(at + 2),
            l => at += 1 + usize::from(l),
        }
    }
}

fn first_aaaa(data: &[u8]) -> Result<Ipv6Addr, String> {
    let parse = || -> Option<Ipv6Addr> {
        let count = |at: usize| Some(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]));
        let mut at = 12;
        for _ in 0..count(4)? {
            at = skip_name(data, at)? + 4;
        }
        for _ in 0..count(6)? {
            at = skip_name(data, at)?;
            let kind = count(at)?;
            let length = usize::from(count(at + 8)?);
            let value = data.get(at + 10..at + 10 + length)?;
            if kind == AAAA
                && let Ok(octets) = <[u8; 16]>::try_from(value)
            {
                return Some(octets.into());
            }
            at += 10 + length;
        }
        None
    };
    parse().ok_or_else(|| "the DNS answer has no AAAA record".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn asks_the_resolver_and_reads_the_address() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0; 512];
            let (n, from) = server.recv_from(&mut buffer).await.unwrap();
            let mut answer = buffer[..n].to_vec();
            answer[2] = 0x81;
            answer[7] = 1;
            answer.extend_from_slice(&[0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
            answer.extend_from_slice(&"64:ff9b::c000:201".parse::<Ipv6Addr>().unwrap().octets());
            server.send_to(&answer, from).await.unwrap();
        });
        let found = query(&[address], "api.example.test").await.unwrap();
        assert_eq!(found, "64:ff9b::c000:201".parse::<Ipv6Addr>().unwrap());
    }

    /// A resolver on a port of its own that answers every query with this response code and, when given, an address.
    async fn resolver(code: u8, address: Option<&str>) -> SocketAddr {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        let address = address.map(|a| a.parse::<Ipv6Addr>().unwrap());
        tokio::spawn(async move {
            let mut buffer = [0; 512];
            loop {
                let (n, from) = server.recv_from(&mut buffer).await.unwrap();
                let mut answer = buffer[..n].to_vec();
                answer[2] = 0x81;
                answer[3] = code;
                if let Some(address) = address {
                    answer[7] = 1;
                    answer.extend_from_slice(&[0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
                    answer.extend_from_slice(&address.octets());
                }
                server.send_to(&answer, from).await.unwrap();
            }
        });
        at
    }

    #[tokio::test]
    async fn a_resolver_that_fails_or_has_no_answer_passes_the_question_on() {
        let (servfail, refused) = (resolver(2, None).await, resolver(5, None).await);
        let empty = resolver(0, None).await;
        let good = resolver(0, Some("64:ff9b::c000:201")).await;
        // Nothing listens there.
        let closed: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let found = query(
            &[servfail, closed, refused, empty, good],
            "api.example.test",
        )
        .await;
        assert_eq!(found, Ok("64:ff9b::c000:201".parse().unwrap()));
        // All have answered: that is the end of it, without waiting out the time or asking again.
        let begun = Instant::now();
        let none = query(&[servfail, closed, empty], "api.example.test").await;
        assert!(none.is_err(), "{none:?}");
        assert!(begun.elapsed() < PER_TRY, "{:?}", begun.elapsed());
    }

    #[tokio::test]
    async fn no_resolvers_means_no_lookup() {
        assert_eq!(resolve(&[], "api.example.test").await, Ok(None));
    }
}
