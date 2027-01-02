//! Every character set Python knows is known here too, under every name Python has for it, and its letters stay letters.

mod common;

use cmlr::mime::decode::charset;
use cmlr::mime::{Text, parse_message};

/// The names and texts below are what Python's codecs give for the same bytes.
const SAMPLES: &[(&str, &[u8], &str)] = &[
    ("cp852", b"\x81\x88ber", "\u{fc}\u{142}ber"),
    ("cp857", b"\x8d\x81", "\u{131}\u{fc}"),
    ("CP858", b"\x81\xd5", "\u{fc}\u{20ac}"),
    ("cp862", b"\x80\x81", "\u{5d0}\u{5d1}"),
    ("cp874", b"\xa1\xa2", "\u{e01}\u{e02}"),
    ("mac_roman", b"\x9f\x8a", "\u{fc}\u{e4}"),
    ("mac roman", b"\x9f", "\u{fc}"),
    ("latin9", b"\xa4\xbd", "\u{20ac}\u{153}"),
    (
        "iso-2022-kr",
        b"\x1b$)C\x0eGQ1[\x0f ok",
        "\u{d55c}\u{ae00} ok",
    ),
    ("koi8_t", b"\x80", "\u{49b}"),
    ("cp037", b"\x88\x89", "hi"),
    ("ibm819", b"\xfc", "\u{fc}"),
    ("x_mac_korean", b"\xc7\xd1", "\u{d55c}"),
];

#[test]
fn the_sets_a_mail_program_may_name_are_read_in_body_and_encoded_words() {
    for (name, bytes, text) in SAMPLES {
        let word = format!("=?{name}?B?{}?=", cmlr::mime::decode::encode_base64(bytes));
        // An encoded word has no room for a space in the name of its set.
        let subject = if name.contains(' ') { "none" } else { &word };
        let mut raw = format!(
            "From: a@example.org\r\nSubject: {subject}\r\n\
Content-Type: text/plain; charset=\"{name}\"\r\n\r\n"
        )
        .into_bytes();
        raw.extend_from_slice(bytes);
        let m = parse_message(&raw, "env@example.org", &["r@example.net".into()]).expect("parsed");
        assert!(m.attachments.is_empty(), "{name}");
        match m.text {
            Some(Text::Str(body)) => assert_eq!(body.as_str(), *text, "{name}"),
            _ => panic!("{name}: no body text"),
        }
        if !name.contains(' ') {
            assert_eq!(m.subject, *text, "{name}");
        }
    }
}

/// What Python knows under each name of `encodings.aliases`. Left out, and named in `docs/differences.md`: the rare
/// Japanese and Korean sets of several bytes, and what is no character set of mail.
const ASK_PYTHON: &str = r#"
import codecs, json
from encodings.aliases import aliases
tables = """cp037 cp1006 cp1026 cp1125 cp1140 cp273 cp424 cp500 cp720 cp737 cp775 cp852 cp855 cp856 cp857 cp858 cp860
cp861 cp862 cp863 cp864 cp865 cp869 cp874 cp875 hp_roman8 koi8_t kz1048 mac_arabic mac_croatian mac_cyrillic mac_farsi
mac_greek mac_iceland mac_latin2 mac_roman mac_romanian mac_turkish palmos ptcp154""".split()
left = """euc_jis_2004 euc_jisx0213 iso2022_jp_1 iso2022_jp_2 iso2022_jp_2004 iso2022_jp_3 iso2022_jp_ext johab
shift_jis_2004 shift_jisx0213 idna punycode raw_unicode_escape unicode_escape charmap undefined""".split()
def text(name):
    try:
        return codecs.lookup(name)._is_text_encoding
    except LookupError:
        return False
out = {"tables": {}, "others": []}
for table in tables:
    names = [table] + sorted(a for a, module in aliases.items() if module == table and text(a))
    out["tables"][table] = {"names": names, "text": bytes(range(256)).decode(table, "replace")}
rest = set(aliases) | set(aliases.values())
out["others"] = sorted(n for n in rest if aliases.get(n, n) not in tables + left and text(n))
print(json.dumps(out))
"#;

#[test]
fn every_name_python_has_for_a_set_is_known_here() {
    let path = common::root().join("tests/data/charsets.json");
    // With the Python programs still beside us, the recorded answers are checked against Python itself.
    let asked = common::python().map(|python| {
        let out = std::process::Command::new(python)
            .args(["-I", "-c", ASK_PYTHON])
            .output()
            .expect("python");
        assert!(out.status.success());
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("json")
    });
    if let (Some(asked), Some(_)) = (&asked, std::env::var_os("CMLR_RECORD")) {
        std::fs::write(&path, format!("{asked:#}\n")).expect("record");
    }
    let known: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("recorded")).expect("json");
    if let Some(asked) = asked {
        assert_eq!(asked, known, "Python says otherwise than what is recorded");
    }
    let all: Vec<u8> = (0..=255).collect();
    let tables = known["tables"].as_object().expect("tables");
    assert_eq!(tables.len(), 40);
    for (table, set) in tables {
        for name in set["names"].as_array().expect("names") {
            let name = name.as_str().expect("name");
            let got = charset(name, &all).expect(name);
            let wanted = set["text"].as_str().expect("text");
            assert_eq!(
                got.chars().count(),
                wanted.chars().count(),
                "{table} as {name}"
            );
            // Where Python has no character for a byte, the web's reading of the same name may have a control.
            for (byte, (got, wanted)) in got.chars().zip(wanted.chars()).enumerate() {
                assert!(
                    got == wanted || wanted == '\u{fffd}',
                    "{table} as {name}: byte {byte} is {got:?}, not {wanted:?}"
                );
            }
        }
    }
    let others = known["others"].as_array().expect("others");
    assert!(others.len() > 200, "{}", others.len());
    for name in others {
        let name = name.as_str().expect("name");
        assert!(charset(name, b"a ").is_some(), "{name}");
    }
}
