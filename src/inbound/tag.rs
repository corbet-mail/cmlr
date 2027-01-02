//! The edge's sender verdict. The edge mail service prepends one `Authentication-Results: mx.cloudflare.net;` header;
//! anything the sender supplied under the same names is untrusted. Every Authentication-Results and X-CF-Auth is
//! removed, and one `X-CF-Auth` built from the edge's own header is put on top. Only a header above the second
//! Received, behind a first Received that says `by cloudflare-email.net`, counts.

use std::sync::LazyLock;

use regex::Regex;

static METHOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(dkim|dmarc|spf)=(pass|fail|softfail|none|neutral|temperror|permerror)\b")
        .expect("pattern")
});
static POLICY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)policy\.dmarc=(none|quarantine|reject)\b").expect("pattern"));
static EDGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^authentication-results:\s*mx\.cloudflare\.net\b").expect("pattern")
});

const EDGE_HOP: &[u8] = b"by cloudflare-email.net";

/// The header section rewritten; `nl` is the message's line ending.
pub fn tag(head: &[u8], nl: &[u8]) -> Vec<u8> {
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i + nl.len() <= head.len() {
        if &head[i..i + nl.len()] == nl {
            lines.push(&head[start..i]);
            i += nl.len();
            start = i;
        } else {
            i += 1;
        }
    }
    lines.push(&head[start..]);

    let mut blocks: Vec<Vec<&[u8]>> = Vec::new();
    for line in lines {
        match blocks.last_mut() {
            Some(block) if matches!(line.first(), Some(b' ' | b'\t')) => block.push(line),
            _ => blocks.push(vec![line]),
        }
    }

    let mut verdict: Option<String> = None;
    let mut kept: Vec<&[u8]> = Vec::new();
    let (mut edge_hop, mut received) = (false, 0);
    for block in &blocks {
        let name = block[0]
            .split(|&b| b == b':')
            .next()
            .unwrap_or_default()
            .trim_ascii()
            .to_ascii_lowercase();
        if name == b"received" {
            received += 1;
            edge_hop = edge_hop
                || (received == 1
                    && block
                        .join(&b" "[..])
                        .windows(EDGE_HOP.len())
                        .any(|w| w == EDGE_HOP));
        }
        if name == b"authentication-results" {
            let joined: Vec<&[u8]> = block.iter().map(|x| x.trim_ascii()).collect();
            let text: String = joined.join(&b" "[..]).iter().map(|&b| b as char).collect();
            if verdict.is_none() && edge_hop && received == 1 && EDGE.is_match(&text) {
                verdict = Some(text);
            }
            continue;
        }
        // The mail server ends a line at a bare CR or LF too, so such a header may not hide behind one.
        let hidden = block.iter().any(|line| {
            line.split(|b| matches!(b, b'\r' | b'\n')).any(|piece| {
                let name = piece.split(|&b| b == b':').next().unwrap_or_default();
                // White space first is a continuation of the header above, not a header.
                !matches!(piece.first(), Some(b' ' | b'\t'))
                    && name.trim_ascii_end().eq_ignore_ascii_case(b"x-cf-auth")
            })
        });
        if hidden {
            continue;
        }
        kept.extend(block.iter().copied());
    }

    let mut out: Vec<&[u8]> = Vec::new();
    let mut header = String::new();
    if let Some(verdict) = &verdict {
        let mut seen: Vec<(String, String)> = Vec::new();
        for found in METHOD.captures_iter(verdict) {
            let method = found[1].to_lowercase();
            if !seen.iter().any(|(m, _)| *m == method) {
                seen.push((method, found[2].to_lowercase()));
            }
        }
        let value = |m: &str| seen.iter().find(|(k, _)| k == m).map(|(_, v)| v.as_str());
        let mut parts: Vec<String> = ["dkim", "dmarc", "spf"]
            .iter()
            .filter_map(|m| value(m).map(|v| format!("{m}={v}")))
            .collect();
        if let Some(policy) = POLICY.captures(verdict)
            && value("dmarc") == Some("fail")
        {
            parts.push(format!("policy={}", policy[1].to_lowercase()));
        }
        if !parts.is_empty() {
            header = format!("X-CF-Auth: {}", parts.join("; "));
        }
    }
    if !header.is_empty() {
        out.push(header.as_bytes());
    }
    out.extend(kept);
    out.join(nl)
}
