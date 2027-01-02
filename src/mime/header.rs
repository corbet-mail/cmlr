//! Header values as Python's `email.policy.default` presents them: unstructured text (RFC 2047), parameter lists
//! (RFC 2045/2231) and address lists (RFC 5322).

use super::decode;

fn is_wsp(c: char) -> bool {
    c == ' ' || c == '\t'
}

const CHARSET_NAME: usize = 100;

/// Where "?=" stands in a value, found once.
struct Ends<'a> {
    value: &'a str,
    found: Vec<usize>,
}

impl<'a> Ends<'a> {
    fn new(value: &'a str) -> Self {
        Ends {
            value,
            found: value.match_indices("?=").map(|m| m.0).collect(),
        }
    }

    /// The first one in `tail`, which is the end of the value.
    fn next(&self, tail: &str) -> Option<usize> {
        let from = self.value.len() - tail.len();
        let at = self.found.partition_point(|&end| end < from);
        self.found.get(at).map(|end| end - from)
    }
}

/// Reads one `=?charset?q?text?=` at the start of `text`: its charset, its bytes and the length used.
fn encoded_word<'a>(text: &'a str, ends: &Ends) -> Option<(&'a str, Vec<u8>, usize)> {
    let rest = text.strip_prefix("=?")?;
    // No charset name is longer; searching on would cost the square of a long value's length.
    let mark = rest.bytes().take(CHARSET_NAME).position(|b| b == b'?')?;
    let (charset, rest_after) = (&rest[..mark], &rest[mark + 1..]);
    // "q" or "b".
    if rest_after.as_bytes().get(1) != Some(&b'?') {
        return None;
    }
    let (encoding, payload_on) = (&rest_after[..1], &rest_after[2..]);
    // The closing "?=" after the payload; for "q" the payload may itself begin with "=XX".
    let end = ends.next(payload_on)?;
    let payload = &payload_on[..end];
    let used = text.len() - (payload_on.len() - end) + 2;
    let bytes = match encoding {
        "q" | "Q" => decode::q_word(payload.as_bytes()),
        "b" | "B" => decode::base64(payload.as_bytes()),
        _ => return None,
    };
    let charset = charset.split('*').next().unwrap_or("");
    Some((charset, bytes, used))
}

/// Unstructured text (Subject and its like): leading white space is dropped, encoded words are decoded, and white
/// space between two encoded words goes.
pub fn unstructured(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value.trim_start_matches(is_wsp);
    let ends = Ends::new(value);
    // How much is left where the plain word being read ends: found once, however often the word is cut.
    let mut after_plain = usize::MAX;
    // Neighbouring words of one charset are decoded together: some programs split a character between two of them.
    let mut open: Option<(String, Vec<u8>)> = None;
    let close = |out: &mut String, open: &mut Option<(String, Vec<u8>)>| {
        if let Some((charset, bytes)) = open.take() {
            out.push_str(&decode::header_charset(&charset, &bytes));
        }
    };
    // The white space since an encoded word, held back until it is known what follows.
    let mut held: Option<(String, bool)> = None;
    while !rest.is_empty() {
        let wsp_len = rest.len() - rest.trim_start_matches(is_wsp).len();
        if wsp_len > 0 {
            let after_word = held
                .as_ref()
                .is_some_and(|(w, is_word)| w.is_empty() && *is_word);
            held = Some((rest[..wsp_len].to_string(), after_word));
            rest = &rest[wsp_len..];
            continue;
        }
        if rest.starts_with("=?")
            && let Some((charset, bytes, used)) = encoded_word(rest, &ends)
        {
            if let Some((space, after_word)) = held.take()
                && !after_word
            {
                close(&mut out, &mut open);
                out.push_str(&space);
            }
            match &mut open {
                Some((name, all)) if name.eq_ignore_ascii_case(charset) => all.extend(bytes),
                _ => {
                    close(&mut out, &mut open);
                    open = Some((charset.to_string(), bytes));
                }
            }
            held = Some((String::new(), true));
            rest = &rest[used..];
            continue;
        }
        if rest.len() <= after_plain {
            after_plain = rest.len() - rest.find(is_wsp).unwrap_or(rest.len());
        }
        let mut end = rest.len() - after_plain;
        // An encoded word glued to the end of a plain word is decoded too.
        if let Some(inner) = rest[..end].find("=?")
            && inner > 0
            && encoded_word(&rest[inner..], &ends).is_some()
        {
            end = inner;
        }
        close(&mut out, &mut open);
        if let Some((space, _)) = held.take() {
            out.push_str(&space);
        }
        out.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    close(&mut out, &mut open);
    if let Some((space, _)) = held {
        out.push_str(&space);
    }
    out
}

/// The value before the first ";", lowercased: a content type or a disposition.
pub fn main_value(value: &str) -> String {
    let main = value.split(';').next().unwrap_or("");
    strip_comments(main).trim().to_ascii_lowercase()
}

fn strip_comments(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// A parameter value: plain, or RFC 2231 encoded with its charset.
pub enum Param {
    Plain(String),
    Charset(String, Vec<u8>),
}

impl Param {
    pub fn collapse(&self) -> String {
        match self {
            Param::Plain(value) => value.clone(),
            Param::Charset(charset, bytes) => decode::header_charset(charset, bytes),
        }
    }
}

struct RawParam {
    name: String,
    value: String,
    quoted: bool,
}

fn raw_params(value: &str) -> Vec<RawParam> {
    let mut out = Vec::new();
    let Some((_, mut rest)) = value.split_once(';') else {
        return out;
    };
    loop {
        rest = rest.trim_start_matches([' ', '\t', ';']);
        if rest.is_empty() {
            return out;
        }
        let name_end = rest.find(['=', ';']).unwrap_or(rest.len());
        let name = rest[..name_end].trim().to_ascii_lowercase();
        rest = &rest[name_end..];
        let Some(after) = rest.strip_prefix('=') else {
            out.push(RawParam {
                name,
                value: String::new(),
                quoted: false,
            });
            continue;
        };
        rest = after.trim_start_matches(is_wsp);
        // Only for these two is a parenthesis sure to be a comment: a file name without quotes may well have one.
        let commented = matches!(name.as_str(), "boundary" | "charset");
        while commented && rest.starts_with('(') {
            rest = rest.split_once(')').map_or("", |(_, after)| after);
            rest = rest.trim_start_matches(is_wsp);
        }
        let (value, quoted) = if let Some(body) = rest.strip_prefix('"') {
            let mut value = String::new();
            let mut chars = body.char_indices();
            let mut end = body.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next().map(|(_, c)| c)),
                    '"' => {
                        end = i + 1;
                        break;
                    }
                    c => value.push(c),
                }
            }
            rest = &body[end..];
            (value, true)
        } else {
            let ends = |c: char| matches!(c, ' ' | '\t' | ';') || (commented && c == '(');
            let end = rest.find(ends).unwrap_or(rest.len());
            let value = rest[..end].to_string();
            rest = &rest[end..];
            (value, false)
        };
        out.push(RawParam {
            name,
            value,
            quoted,
        });
        rest = &rest[rest.find(';').unwrap_or(rest.len())..];
    }
}

fn percent(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(v) = bytes.get(i + 1..i + 3).and_then(decode::hex_pair)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

pub fn param(value: &str, wanted: &str) -> Option<Param> {
    let params = raw_params(value);
    // The first that names it decides between the plain form and the extended one.
    let extended = |name: &str| {
        name.strip_prefix(wanted)
            .is_some_and(|t| t.starts_with('*'))
    };
    let first = params
        .iter()
        .find(|p| p.name == wanted || extended(&p.name))?;
    // Continuations: name*0, name*1*, ...; or one extended value name*.
    let mut pieces: Vec<(u32, bool, &str)> = Vec::new();
    for p in params.iter().filter(|_| first.name != wanted) {
        let Some(tail) = p
            .name
            .strip_prefix(wanted)
            .and_then(|t| t.strip_prefix('*'))
        else {
            continue;
        };
        if tail.is_empty() {
            pieces.push((0, true, &p.value));
        } else {
            let (number, extended) = match tail.strip_suffix('*') {
                Some(number) => (number, true),
                None => (tail, false),
            };
            if let Ok(number) = number.parse() {
                pieces.push((number, extended, &p.value));
            }
        }
    }
    if pieces.is_empty() {
        let found = first;
        if found.name != wanted {
            return None;
        }
        let value = if found.quoted && found.value.contains("=?") {
            unstructured(&found.value)
        } else {
            found.value.clone()
        };
        return Some(Param::Plain(value));
    }
    pieces.sort_by_key(|p| p.0);
    let mut charset = None;
    let mut bytes = Vec::new();
    for (index, (_, extended, text)) in pieces.iter().enumerate() {
        let mut text = *text;
        if *extended {
            if index == 0 {
                let mut split = text.splitn(3, '\'');
                if let (Some(cs), Some(_), Some(rest)) = (split.next(), split.next(), split.next())
                {
                    charset = Some(cs.to_string());
                    text = rest;
                }
            }
            bytes.extend(percent(text));
        } else {
            bytes.extend_from_slice(text.as_bytes());
        }
    }
    Some(match charset {
        Some(cs) if !cs.is_empty() => Param::Charset(cs, bytes),
        _ => Param::Plain(String::from_utf8_lossy(&bytes).into_owned()),
    })
}

#[derive(Debug, PartialEq)]
enum Token {
    Atom(String),
    Quoted(String),
    Special(char),
}

const MAX_TOKENS: usize = 100_000;

/// Tokens with a flag "white space or a comment came before"; None for an unterminated quote. A comment that is not
/// closed ends the value, as Python reads it.
fn tokens(value: &str) -> Option<Vec<(Token, bool)>> {
    const SPECIALS: &str = "<>@,;:.[]\\)";
    let mut out = Vec::new();
    let mut chars = value.chars().peekable();
    let mut space = false;
    while let Some(c) = chars.next() {
        // Each token costs many times the byte it may be; no address list is this long.
        if out.len() >= MAX_TOKENS {
            return None;
        }
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                space = true;
                continue;
            }
            '(' => {
                let mut depth = 1;
                while depth > 0 {
                    match chars.next() {
                        Some('(') => depth += 1,
                        Some(')') => depth -= 1,
                        Some('\\') => {
                            chars.next();
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
                space = true;
                continue;
            }
            '"' => {
                let mut text = String::new();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => text.push(chars.next()?),
                        c => text.push(c),
                    }
                }
                out.push((Token::Quoted(text), space));
            }
            c if SPECIALS.contains(c) => out.push((Token::Special(c), space)),
            c => {
                let mut atom = String::from(c);
                while let Some(&n) = chars.peek() {
                    if " \t\r\n(\"".contains(n) || SPECIALS.contains(n) {
                        // Dots and specials inside an encoded word belong to it.
                        if !(atom.starts_with("=?")
                            && !atom.ends_with("?=")
                            && !" \t\r\n".contains(n))
                        {
                            break;
                        }
                    }
                    atom.push(n);
                    chars.next();
                }
                out.push((Token::Atom(atom), space));
            }
        }
        space = false;
    }
    Some(out)
}

pub struct Address {
    pub name: String,
    pub addr: String,
    /// Written as an address, with an "@". Without one the words are only taken for an address.
    pub spec: bool,
}

fn is_atext(c: char) -> bool {
    !c.is_control() && !c.is_whitespace() && !"()<>@,:;.\\\"[]".contains(c)
}

fn word(token: &Token) -> Option<&str> {
    match token {
        Token::Atom(text) | Token::Quoted(text) => Some(text),
        Token::Special(_) => None,
    }
}

/// A display name: words and dots, encoded words decoded, one space where there was white space.
fn phrase(tokens: &[(Token, bool)]) -> Option<String> {
    let mut out = String::new();
    let mut last_encoded = false;
    // Encoded words that follow each other, still to be decoded together.
    let mut run = String::new();
    for (i, (token, space)) in tokens.iter().enumerate() {
        let (text, encoded) = match token {
            Token::Special('.') => (".".to_string(), false),
            Token::Special(_) => return None,
            Token::Atom(text) | Token::Quoted(text) => {
                if text.starts_with("=?") && encoded_word(text, &Ends::new(text)).is_some() {
                    (text.clone(), true)
                } else {
                    (text.clone(), false)
                }
            }
        };
        if !encoded {
            out.push_str(&unstructured(&std::mem::take(&mut run)));
        }
        if i > 0 && *space && !(last_encoded && encoded) {
            out.push(' ');
        }
        if encoded {
            if !run.is_empty() {
                run.push(' ');
            }
            run.push_str(&text);
        } else {
            out.push_str(&text);
        }
        last_encoded = encoded;
    }
    out.push_str(&unstructured(&run));
    Some(out)
}

/// `local@domain`; None if the tokens are anything else. The domain is dot-separated words. The local part is read as
/// leniently as Python reads it, which sends `j..d@` and `john doe@`: words and dots in any order, quoted in the result
/// only for a character other than a dot that needs it.
fn addr_spec(tokens: &[(Token, bool)]) -> Option<String> {
    let at = tokens.iter().position(|t| t.0 == Token::Special('@'))?;
    let mut local = String::new();
    let (mut words, mut after_word) = (false, false);
    for (token, space) in &tokens[..at] {
        if *token == Token::Special('.') {
            local.push('.');
            after_word = false;
            continue;
        }
        if after_word {
            // Two words that touch are no address.
            if !*space {
                return None;
            }
            local.push(' ');
        }
        local.push_str(word(token)?);
        (words, after_word) = (true, true);
    }
    let domain = &tokens[at + 1..];
    let mut labels = Vec::new();
    for (i, (token, _)) in domain.iter().enumerate() {
        if i % 2 == 0 {
            labels.push(word(token)?);
        } else if *token != Token::Special('.') {
            return None;
        }
    }
    if !words || domain.len().is_multiple_of(2) {
        return None;
    }
    let plain = local.chars().all(|c| c == '.' || is_atext(c));
    let local = if plain {
        local
    } else {
        format!("\"{}\"", local.replace('\\', "\\\\").replace('"', "\\\""))
    };
    Some(format!("{local}@{}", labels.join(".")))
}

fn mailbox(tokens: &[(Token, bool)]) -> Option<Vec<Address>> {
    // "a@b <c@d>" is read by Python as that first address followed by an empty one.
    if let Some(open) = tokens.iter().position(|t| t.0 == Token::Special('<'))
        && tokens[..open].iter().any(|t| t.0 == Token::Special('@'))
    {
        let first = Address {
            name: String::new(),
            addr: addr_spec(&tokens[..open])?,
            spec: true,
        };
        let empty = Address {
            name: String::new(),
            addr: String::new(),
            spec: false,
        };
        return Some(vec![first, empty]);
    }
    single(tokens).map(|a| vec![a])
}

fn single(tokens: &[(Token, bool)]) -> Option<Address> {
    if let Some(open) = tokens.iter().position(|t| t.0 == Token::Special('<')) {
        // A missing ">" at the end is forgiven.
        let close = match tokens.last()?.0 {
            Token::Special('>') => tokens.len() - 1,
            _ if tokens.iter().any(|t| t.0 == Token::Special('>')) => return None,
            _ => tokens.len(),
        };
        let name = phrase(&tokens[..open])?.trim().to_string();
        let mut inner = &tokens[open + 1..close];
        // An obsolete source route "@a,@b:" is skipped.
        if inner.first().is_some_and(|t| t.0 == Token::Special('@'))
            && let Some(colon) = inner.iter().position(|t| t.0 == Token::Special(':'))
        {
            inner = &inner[colon + 1..];
        }
        let addr = if inner.is_empty() {
            String::new()
        } else {
            addr_spec(inner)?
        };
        let spec = !addr.is_empty();
        return Some(Address { name, addr, spec });
    }
    if tokens.iter().any(|t| t.0 == Token::Special('@')) {
        return Some(Address {
            name: String::new(),
            addr: addr_spec(tokens)?,
            spec: true,
        });
    }
    // Words with no "@" are taken for an address, as Python's lenient reader does.
    Some(Address {
        name: String::new(),
        addr: phrase(tokens)?,
        spec: false,
    })
}

/// Nothing but white space and comments: Python takes such a header for an empty one.
pub fn says_nothing(value: &str) -> bool {
    tokens(value).is_some_and(|tokens| tokens.is_empty())
}

/// The mailboxes of an address header, groups opened; None when any of it cannot be read.
pub fn addresses(value: &str) -> Option<Vec<Address>> {
    let tokens = tokens(value)?;
    let mut out = Vec::new();
    let mut start = 0;
    let mut angle = false;
    let mut group = false;
    for i in 0..=tokens.len() {
        let token = tokens.get(i).map(|t| &t.0);
        match token {
            Some(Token::Special('<')) => angle = true,
            Some(Token::Special('>')) => angle = false,
            Some(Token::Special(':')) if !angle && !group => {
                // A group has a name of words and dots: an address before the colon is not one.
                let name = &tokens[start..i];
                let words = |t: &(Token, bool)| !matches!(t.0, Token::Special(c) if c != '.');
                if name.is_empty() || !name.iter().all(words) {
                    return None;
                }
                group = true;
                start = i + 1;
            }
            Some(Token::Special(';')) if !angle && !group => return None,
            Some(Token::Special(c)) if !angle && (*c == ',' || (*c == ';' && group)) => {
                if i > start {
                    out.extend(mailbox(&tokens[start..i])?);
                }
                start = i + 1;
                if *c == ';' {
                    group = false;
                }
            }
            None if i > start => out.extend(mailbox(&tokens[start..i])?),
            _ => {}
        }
    }
    // A group that is not closed is not one.
    (!group).then_some(out)
}
