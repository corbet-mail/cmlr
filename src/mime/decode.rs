//! Transfer encodings and character sets, with the leniency of Python's `email` package.

use std::borrow::Cow;

use base64::Engine;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};

pub fn encode_base64(data: &[u8]) -> String {
    STANDARD.encode(data)
}

pub fn hex_pair(pair: &[u8]) -> Option<u8> {
    let digit = |b: u8| (b as char).to_digit(16);
    Some((digit(*pair.first()?)? * 16 + digit(*pair.get(1)?)?) as u8)
}

const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Lenient base64 as `email` has it: everything outside the alphabet is skipped, padding included. Data whose length
/// cannot be base64 at all is returned as it came, its line breaks removed.
pub fn base64(data: &[u8]) -> Vec<u8> {
    let kept = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/');
    let count = data.iter().filter(|b| kept(b)).count();
    if count % 4 == 1 {
        return data
            .iter()
            .copied()
            .filter(|b| !matches!(b, b'\r' | b'\n'))
            .collect();
    }
    // In blocks, so that the input is never copied whole.
    let mut out = Vec::with_capacity(count / 4 * 3 + 2);
    let mut block = [0; 4096];
    let mut filled = 0;
    let mut decode = |block: &[u8]| {
        // Cannot fail: only letters of the alphabet, and no single one left over.
        let _ = LENIENT.decode_vec(block, &mut out);
    };
    for &b in data.iter().filter(|b| kept(b)) {
        block[filled] = b;
        filled += 1;
        if filled == block.len() {
            decode(&block);
            filled = 0;
        }
    }
    decode(&block[..filled]);
    out
}

/// `binascii.a2b_qp`.
fn quoted_printable(data: &[u8], header: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'=' => {
                i += 1;
                match data.get(i) {
                    None => break,
                    Some(b'\n' | b'\r') => {
                        while i < data.len() && data[i] != b'\n' {
                            i += 1;
                        }
                        i += 1;
                    }
                    Some(b'=') => {
                        out.push(b'=');
                        i += 1;
                    }
                    Some(_) => match data.get(i..i + 2).and_then(hex_pair) {
                        Some(v) => {
                            out.push(v);
                            i += 2;
                        }
                        None => out.push(b'='),
                    },
                }
            }
            b'_' if header => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

pub fn q_word(data: &[u8]) -> Vec<u8> {
    quoted_printable(data, true)
}

fn uudecode(data: &[u8]) -> Option<Vec<u8>> {
    let mut lines = data
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    lines.by_ref().find(|l| {
        l.strip_prefix(b"begin ")
            .and_then(|r| r.split(|&b| b == b' ').next())
            .and_then(|mode| std::str::from_utf8(mode).ok())
            .is_some_and(|mode| u32::from_str_radix(mode, 8).is_ok())
    })?;
    let mut out = Vec::new();
    for line in lines {
        // A line may say more than it carries and is then filled with zeros, up to sixty times its length. A real
        // file is shorter than its encoding; what is far longer stays as it is, encoded.
        if out.len() > 2 * data.len() {
            return None;
        }
        if line.trim_ascii().is_empty() || line.trim_ascii() == b"end" {
            break;
        }
        let value = |b: u8| (b.wrapping_sub(32)) & 63;
        let mut left = usize::from(value(line[0]));
        let mut bits = 0u32;
        let mut count = 0;
        // A line shorter than it says reads as if padded with zeros.
        let mut rest = line[1..].iter();
        while left > 0 {
            bits = bits << 6 | rest.next().map_or(0, |&b| u32::from(value(b)));
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
                left -= 1;
            }
        }
    }
    Some(out)
}

/// The payload of a part, decoded per its Content-Transfer-Encoding.
pub fn transfer<'a>(cte: &str, raw: &'a [u8]) -> Cow<'a, [u8]> {
    match cte {
        "quoted-printable" => quoted_printable(raw, false).into(),
        "base64" => base64(raw).into(),
        "x-uuencode" | "uuencode" | "uue" | "x-uue" => {
            uudecode(raw).map_or(Cow::Borrowed(raw), Cow::Owned)
        }
        _ => raw.into(),
    }
}

/// Decodes a body in the named charset, bad bytes replaced; None for a charset that is not known.
pub fn charset(name: &str, data: &[u8]) -> Option<String> {
    // Python decodes nothing without looking the codec up.
    if data.is_empty() {
        return Some(String::new());
    }
    by_name(name, data).or_else(|| by_name(&as_python_calls_it(name), data))
}

/// The name as Python looks it up (runs of anything but letters, digits and full stops are one `_`), and for the
/// other names it has for a set, the one known here.
fn as_python_calls_it(name: &str) -> String {
    let words = name
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .filter(|word| !word.is_empty());
    let name = words.collect::<Vec<_>>().join("_").to_ascii_lowercase();
    let plain = name.replace('.', "_");
    super::tables::ALIASES
        .iter()
        .find(|(alias, _)| *alias == name || *alias == plain)
        .map_or_else(|| name.replace('_', "-"), |(_, known)| (*known).to_string())
}

fn by_name(name: &str, data: &[u8]) -> Option<String> {
    let written = name.trim().to_ascii_lowercase();
    let name = written.replace('_', "-");
    // Names mail programs write that the table of web labels lacks, or knows only with their underscore.
    let label = match name.as_str() {
        "cp949" | "ms949" | "uhc" | "949" => "euc-kr",
        "cp932" | "ms932" | "932" | "mskanji" => "shift_jis",
        "cp936" | "ms936" | "936" => "gbk",
        "cp950" | "ms950" | "950" => "big5",
        _ => written.as_str(),
    };
    Some(match name.as_str() {
        "ascii" | "us-ascii" | "ansi-x3.4-1968" | "646" => data
            .iter()
            .map(|&b| if b < 128 { b as char } else { '\u{fffd}' })
            .collect(),
        "latin-1" | "latin1" | "iso-8859-1" | "iso8859-1" | "8859" | "cp819" | "l1" => {
            data.iter().map(|&b| b as char).collect()
        }
        "utf-8" | "utf8" | "u8" | "cp65001" => String::from_utf8_lossy(data).into_owned(),
        "utf-8-sig" => {
            String::from_utf8_lossy(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)).into_owned()
        }
        other => {
            if let Some(text) = super::charsets::decode(other, data) {
                return Some(text);
            }
            let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
                .or_else(|| encoding_rs::Encoding::for_label(other.as_bytes()))?;
            if encoding == encoding_rs::REPLACEMENT {
                return None;
            }
            if name == "utf-16" || name == "utf16" {
                // A byte order mark decides (encoding_rs `decode` reads it); without one, little endian.
                encoding_rs::UTF_16LE.decode(data).0.into_owned()
            } else {
                encoding.decode_without_bom_handling(data).0.into_owned()
            }
        }
    })
}

/// Text in a header: an unknown charset or plain ASCII is read as UTF-8, which is what Python's escaping comes to.
pub fn header_charset(name: &str, data: &[u8]) -> String {
    match name.to_ascii_lowercase().as_str() {
        "" | "ascii" | "us-ascii" => String::from_utf8_lossy(data).into_owned(),
        _ => charset(name, data).unwrap_or_else(|| String::from_utf8_lossy(data).into_owned()),
    }
}
