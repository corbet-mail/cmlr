//! The character sets mail programs still write and `encoding_rs` does not have: the ones worked out from the bytes
//! here, the single-byte ones as tables here and in `tables.rs`.

use super::tables::TABLES;

const CP437: &str = "\
\u{c7}\u{fc}\u{e9}\u{e2}\u{e4}\u{e0}\u{e5}\u{e7}\u{ea}\u{eb}\u{e8}\u{ef}\u{ee}\u{ec}\u{c4}\u{c5}\
\u{c9}\u{e6}\u{c6}\u{f4}\u{f6}\u{f2}\u{fb}\u{f9}\u{ff}\u{d6}\u{dc}\u{a2}\u{a3}\u{a5}\u{20a7}\u{192}\
\u{e1}\u{ed}\u{f3}\u{fa}\u{f1}\u{d1}\u{aa}\u{ba}\u{bf}\u{2310}\u{ac}\u{bd}\u{bc}\u{a1}\u{ab}\u{bb}\
\u{2591}\u{2592}\u{2593}\u{2502}\u{2524}\u{2561}\u{2562}\u{2556}\u{2555}\u{2563}\u{2551}\u{2557}\u{255d}\u{255c}\u{255b}\u{2510}\
\u{2514}\u{2534}\u{252c}\u{251c}\u{2500}\u{253c}\u{255e}\u{255f}\u{255a}\u{2554}\u{2569}\u{2566}\u{2560}\u{2550}\u{256c}\u{2567}\
\u{2568}\u{2564}\u{2565}\u{2559}\u{2558}\u{2552}\u{2553}\u{256b}\u{256a}\u{2518}\u{250c}\u{2588}\u{2584}\u{258c}\u{2590}\u{2580}\
\u{3b1}\u{df}\u{393}\u{3c0}\u{3a3}\u{3c3}\u{b5}\u{3c4}\u{3a6}\u{398}\u{3a9}\u{3b4}\u{221e}\u{3c6}\u{3b5}\u{2229}\
\u{2261}\u{b1}\u{2265}\u{2264}\u{2320}\u{2321}\u{f7}\u{2248}\u{b0}\u{2219}\u{b7}\u{221a}\u{207f}\u{b2}\u{25a0}\u{a0}";

const CP850: &str = "\
\u{c7}\u{fc}\u{e9}\u{e2}\u{e4}\u{e0}\u{e5}\u{e7}\u{ea}\u{eb}\u{e8}\u{ef}\u{ee}\u{ec}\u{c4}\u{c5}\
\u{c9}\u{e6}\u{c6}\u{f4}\u{f6}\u{f2}\u{fb}\u{f9}\u{ff}\u{d6}\u{dc}\u{f8}\u{a3}\u{d8}\u{d7}\u{192}\
\u{e1}\u{ed}\u{f3}\u{fa}\u{f1}\u{d1}\u{aa}\u{ba}\u{bf}\u{ae}\u{ac}\u{bd}\u{bc}\u{a1}\u{ab}\u{bb}\
\u{2591}\u{2592}\u{2593}\u{2502}\u{2524}\u{c1}\u{c2}\u{c0}\u{a9}\u{2563}\u{2551}\u{2557}\u{255d}\u{a2}\u{a5}\u{2510}\
\u{2514}\u{2534}\u{252c}\u{251c}\u{2500}\u{253c}\u{e3}\u{c3}\u{255a}\u{2554}\u{2569}\u{2566}\u{2560}\u{2550}\u{256c}\u{a4}\
\u{f0}\u{d0}\u{ca}\u{cb}\u{c8}\u{131}\u{cd}\u{ce}\u{cf}\u{2518}\u{250c}\u{2588}\u{2584}\u{a6}\u{cc}\u{2580}\
\u{d3}\u{df}\u{d4}\u{d2}\u{f5}\u{d5}\u{b5}\u{fe}\u{de}\u{da}\u{db}\u{d9}\u{fd}\u{dd}\u{af}\u{b4}\
\u{ad}\u{b1}\u{2017}\u{be}\u{b6}\u{a7}\u{f7}\u{b8}\u{b0}\u{a8}\u{b7}\u{b9}\u{b3}\u{b2}\u{25a0}\u{a0}";

/// A table of 128 characters is the upper half of a set that is ASCII below it; one of 256 is the whole set.
fn single_byte(table: &str, data: &[u8]) -> String {
    let table: Vec<char> = table.chars().collect();
    let first = 256 - table.len();
    data.iter()
        .map(|&b| match usize::from(b).checked_sub(first) {
            Some(at) => table[at],
            None => char::from(b),
        })
        .collect()
}

/// RFC 1557: ASCII, with KS X 1001 in seven bits between shift out and shift in. WHATWG refuses the set whole, so
/// `encoding_rs` would not read it.
fn iso_2022_kr(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    let mut korean = false;
    let mut pairs = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let (b, next) = (data[i], data.get(i + 1).copied());
        i += 1;
        if korean && let (0x21..=0x7e, Some(second @ 0x21..=0x7e)) = (b, next) {
            pairs.extend([b | 0x80, second | 0x80]);
            i += 1;
            continue;
        }
        out.push_str(&encoding_rs::EUC_KR.decode_without_bom_handling(&pairs).0);
        pairs.clear();
        match b {
            0x0e => korean = true,
            0x0f => korean = false,
            // The line that announces the set says nothing by itself.
            0x1b if data[i..].starts_with(b"$)C") => i += 3,
            _ => out.push(if b < 128 { char::from(b) } else { '\u{fffd}' }),
        }
    }
    out.push_str(&encoding_rs::EUC_KR.decode_without_bom_handling(&pairs).0);
    out
}

fn utf32(data: &[u8], big: Option<bool>) -> String {
    // A byte order mark decides where the name does not; without one, little endian.
    let (big, data) = match (big, data) {
        (None, [0, 0, 0xfe, 0xff, rest @ ..]) => (true, rest),
        (None, [0xff, 0xfe, 0, 0, rest @ ..]) => (false, rest),
        _ => (big == Some(true), data),
    };
    data.chunks(4)
        .map(|c| {
            <[u8; 4]>::try_from(c)
                .ok()
                .map(|c| {
                    if big {
                        u32::from_be_bytes(c)
                    } else {
                        u32::from_le_bytes(c)
                    }
                })
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}')
        })
        .collect()
}

/// RFC 2152: ASCII, with stretches of base64 of UTF-16 between `+` and `-`.
fn utf7(data: &[u8]) -> String {
    let value = |b: u8| match b {
        b'A'..=b'Z' => Some(u32::from(b - b'A')),
        b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = String::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b != b'+' {
            out.push(if b < 128 { char::from(b) } else { '\u{fffd}' });
            continue;
        }
        if data.get(i) == Some(&b'-') {
            out.push('+');
            i += 1;
            continue;
        }
        let (mut bits, mut count) = (0u32, 0);
        let mut units = Vec::new();
        while let Some(v) = data.get(i).copied().and_then(value) {
            bits = (bits << 6 | v) & 0x3f_ffff;
            count += 6;
            if count >= 16 {
                count -= 16;
                units.push((bits >> count) as u16);
            }
            i += 1;
        }
        out.extend(char::decode_utf16(units).map(|c| c.unwrap_or('\u{fffd}')));
        // The `-` that closes a stretch is part of it.
        if data.get(i) == Some(&b'-') {
            i += 1;
        }
    }
    out
}

/// RFC 1843: ASCII, with GB 2312 in seven bits between `~{` and `~}`.
fn hz(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    let mut chinese = false;
    let mut pairs = Vec::new();
    let close = |out: &mut String, pairs: &mut Vec<u8>| {
        out.push_str(&encoding_rs::GBK.decode_without_bom_handling(pairs).0);
        pairs.clear();
    };
    let mut i = 0;
    while i < data.len() {
        let (b, next) = (data[i], data.get(i + 1).copied());
        i += 2;
        match (chinese, b, next) {
            (false, b'~', Some(b'~')) => out.push('~'),
            (false, b'~', Some(b'{')) => chinese = true,
            (false, b'~', Some(b'\n')) => {}
            (true, b'~', Some(b'}')) => {
                close(&mut out, &mut pairs);
                chinese = false;
            }
            (true, 0x21..=0x7e, Some(second @ 0x21..=0x7e)) => {
                pairs.extend([b | 0x80, second | 0x80]);
            }
            _ => {
                close(&mut out, &mut pairs);
                out.push(if b < 128 { char::from(b) } else { '\u{fffd}' });
                i -= 1;
            }
        }
    }
    close(&mut out, &mut pairs);
    out
}

/// `name` in lower case with `-` for `_`; None when it is none of these.
pub fn decode(name: &str, data: &[u8]) -> Option<String> {
    Some(match name {
        "cp437" | "ibm437" | "437" => single_byte(CP437, data),
        "cp850" | "ibm850" | "850" => single_byte(CP850, data),
        "utf-32" | "utf32" => utf32(data, None),
        "utf-32le" | "utf-32-le" => utf32(data, Some(false)),
        "utf-32be" | "utf-32-be" => utf32(data, Some(true)),
        "utf-7" | "utf7" | "unicode-1-1-utf-7" => utf7(data),
        "hz" | "hz-gb" | "hz-gb-2312" => hz(data),
        "iso-2022-kr" => iso_2022_kr(data),
        _ => {
            return TABLES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, table)| single_byte(table, data));
        }
    })
}
