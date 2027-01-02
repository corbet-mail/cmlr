//! One mailbox as it may be handed to a provider. A provider's API takes it inside a string, some as one of a comma
//! separated list, so nothing in it may read as a second address or as a name.

/// Written as `local@domain`, with quotes around the local part at most, and no character that would end or join
/// addresses. Address literals (`[192.0.2.1]`) are refused: no provider sends to one.
pub fn sendable(address: &str) -> bool {
    let Some((local, domain)) = address.rsplit_once('@') else {
        return false;
    };
    if address.contains(char::is_control) {
        return false;
    }
    let domain_ok = domain.split('.').all(|label| {
        !label.is_empty()
            && !label.contains(|c: char| c.is_whitespace() || "()<>[]@,;:\\\"".contains(c))
    });
    let local_ok = match local.strip_prefix('"').and_then(|l| l.strip_suffix('"')) {
        // Even quoted, these are refused: a provider that joins or splits on them would reach somebody else.
        Some(inner) => {
            let mut escaped = false;
            let closed = inner.chars().all(|c| {
                let bare_quote = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                !bare_quote && !",;<>".contains(c)
            });
            closed && !escaped
        }
        None => {
            !local.is_empty()
                && !local.contains(|c: char| c.is_whitespace() || "()<>[]@,;:\\\"".contains(c))
        }
    };
    domain_ok && local_ok
}

#[cfg(test)]
mod tests {
    use super::sendable;

    #[test]
    fn one_mailbox_with_quotes_around_the_local_part_only() {
        for good in [
            "a@example.org",
            "a.b+c@sub.example.org",
            "a.@example.org",
            "\"a b\"@example.org",
            "\"a\\\"b\"@example.org",
            "jörg@bücher.example",
            "root@localhost",
        ] {
            assert!(sendable(good), "{good}");
        }
        for bad in [
            "",
            "a",
            "@example.org",
            "a@",
            "a@example..org",
            "a@.example.org",
            "a@example.org.",
            "a@exa,mple.org",
            "a@\"example.org\"",
            "a@[192.0.2.1]",
            "a b@example.org",
            "a,b@example.org",
            "\"a,b\"@example.org",
            "\"a\"b\"@example.org",
            "\"a\\\"@example.org",
            "a@b@example.org",
            "a@example.org\r\n",
        ] {
            assert!(!sendable(bad), "{bad:?}");
        }
    }
}
