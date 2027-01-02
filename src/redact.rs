//! Addresses are personal data and logs leave the machine: a log line carries at most the domain of an address, and
//! never text that somebody else wrote.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

static DOMAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9.-]+").expect("pattern"));

/// The domain of one envelope address, lowercased, or "?" if it has none.
pub fn redact(addr: &str) -> String {
    let mut text = addr.trim();
    if text.contains('>')
        && let Some(open) = text.find('<')
    {
        // As Python's text[i + 1 : text.index(">", i)]; a ">" only before the "<" raises there, and gives "?" here.
        text = match text[open..].find('>') {
            Some(close) => text[open + 1..open + close].trim(),
            None => return "?".into(),
        };
    }
    let Some((_, domain)) = text.rsplit_once('@') else {
        return "?".into();
    };
    let domain = domain.trim().to_lowercase();
    let domain = DOMAIN
        .find(&domain)
        .map(|m| m.as_str().trim_end_matches('.'))
        .unwrap_or("");
    if domain.is_empty() {
        "?".into()
    } else {
        domain.to_string()
    }
}

/// `n=<count> domains=<sorted unique domains>` for a list of addresses.
pub fn redact_list<S: AsRef<str>>(addrs: &[S]) -> String {
    let domains: BTreeSet<String> = addrs.iter().map(|a| redact(a.as_ref())).collect();
    let domains: Vec<String> = domains.into_iter().collect();
    format!("n={} domains={}", addrs.len(), domains.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_is_lowercased_and_the_local_part_dropped() {
        assert_eq!(redact("Secret.Person@Example.ORG"), "example.org");
        assert_eq!(redact("Alice <secret.person@example.org>"), "example.org");
        assert_eq!(redact("a@b@Example.com"), "example.com");
    }

    #[test]
    fn no_at_sign_is_question_mark() {
        for address in ["", "not-an-address", "  "] {
            assert_eq!(redact(address), "?", "{address:?}");
        }
    }

    #[test]
    fn list_is_a_count_and_sorted_unique_domains() {
        let list = ["a@Example.org", "b@example.net", "c@EXAMPLE.org"];
        assert_eq!(redact_list(&list), "n=3 domains=example.net,example.org");
        assert_eq!(redact_list::<&str>(&[]), "n=0 domains=");
    }
}
