//! Turning a body's bytes into text the way the reference does: `raw.decode(charset,
//! errors="replace")`, with the charset from the Content-Type header and UTF-8 when there is
//! none or the name is unknown to Python's codecs.
//!
//! Python's names are resolved through its own alias table (`codec_aliases.rs`), so `latin1`,
//! `cp-1252` and `Windows_1252` mean what they mean to `codecs.lookup`. Each codec is decoded
//! by Python's rules where those differ from the WHATWG encodings `encoding_rs` implements:
//! `latin-1` and `ascii` map every byte, `cp1252` leaves five bytes undefined, and `utf-8`
//! keeps a byte-order mark where WHATWG would strip it. Codecs that have no WHATWG counterpart
//! fall back to UTF-8, as the reference does for names it cannot resolve; that is a difference
//! and is listed in the port's notes.

use super::codec_aliases::ALIASES;
use encoding_rs::Encoding;

/// How one Python codec decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Utf8,
    Utf8Sig,
    Ascii,
    Latin1,
    Cp1252,
    /// `utf-16`, `utf-16-le`, `utf-16-be`: `None` sniffs a byte-order mark, as Python does.
    Utf16(Option<Endian>),
    Utf32(Option<Endian>),
    /// A codec with a WHATWG counterpart, decoded with its replacement rules.
    Whatwg(&'static Encoding),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

/// `encodings.normalize_encoding` applied after `codecs.lookup`'s lower-casing: runs of
/// anything that is not a letter, digit or dot become one underscore, and so do spaces.
fn normalize(name: &str) -> String {
    let mut out = String::new();
    let mut punct = false;
    for c in name.chars() {
        if c.is_alphanumeric() || c == '.' {
            if punct && !out.is_empty() {
                out.push('_');
            }
            if c.is_ascii() {
                out.push(c.to_ascii_lowercase());
            }
            punct = false;
        } else {
            punct = true;
        }
    }
    out
}

/// The canonical codec name `codecs.lookup(name)` returns, or `None` when Python has no such
/// codec.
fn canonical(name: &str) -> Option<&'static str> {
    let key = normalize(name);
    let find = |k: &str| ALIASES.iter().find(|(a, _)| *a == k).map(|(_, c)| *c);
    find(&key).or_else(|| {
        if key.contains('.') {
            find(&key.replace('.', "_"))
        } else {
            None
        }
    })
}

/// What the canonical codec does. Codecs without a text decoder here, and the non-text ones
/// (`base64`, `zlib`, ...), are `None`: the reference's `bytes.decode` refuses them, so the
/// body falls back to UTF-8 just as an unknown name does.
fn codec_for(canon: &str) -> Option<Codec> {
    let whatwg = |label: &str| Encoding::for_label(label.as_bytes()).map(Codec::Whatwg);
    match canon {
        "utf-8" => Some(Codec::Utf8),
        "utf-8-sig" => Some(Codec::Utf8Sig),
        "ascii" => Some(Codec::Ascii),
        "latin-1" | "iso8859-1" => Some(Codec::Latin1),
        "cp1252" => Some(Codec::Cp1252),
        "utf-16" => Some(Codec::Utf16(None)),
        "utf-16-le" => Some(Codec::Utf16(Some(Endian::Little))),
        "utf-16-be" => Some(Codec::Utf16(Some(Endian::Big))),
        "utf-32" => Some(Codec::Utf32(None)),
        "utf-32-le" => Some(Codec::Utf32(Some(Endian::Little))),
        "utf-32-be" => Some(Codec::Utf32(Some(Endian::Big))),
        // Same shapes, different WHATWG names. The approximations are the ones the port's
        // notes list: the Microsoft and JIS-2004 variants decode as their nearest WHATWG
        // encoding.
        "big5" | "cp950" => whatwg("big5"),
        "big5hkscs" => whatwg("big5-hkscs"),
        "cp932" | "shift_jis" | "shift_jis_2004" | "shift_jisx0213" => whatwg("shift_jis"),
        "cp949" => whatwg("windows-949"),
        "euc_jp" | "euc_jis_2004" | "euc_jisx0213" => whatwg("euc-jp"),
        "euc_kr" => whatwg("euc-kr"),
        "gb2312" | "gbk" => whatwg("gbk"),
        "gb18030" => whatwg("gb18030"),
        "iso2022_jp" | "iso2022_jp_1" | "iso2022_jp_2" | "iso2022_jp_2004" | "iso2022_jp_3"
        | "iso2022_jp_ext" => whatwg("iso-2022-jp"),
        "koi8-r" => whatwg("koi8-r"),
        "koi8-u" => whatwg("koi8-u"),
        "cp866" => whatwg("ibm866"),
        "cp874" | "tis-620" => whatwg("windows-874"),
        "mac-roman" => whatwg("macintosh"),
        "mac-cyrillic" => whatwg("x-mac-cyrillic"),
        "cp1250" | "cp1251" | "cp1253" | "cp1254" | "cp1255" | "cp1256" | "cp1257" | "cp1258" => {
            whatwg(&format!("windows-{}", &canon[2..]))
        }
        c if c.starts_with("iso8859-") => whatwg(&c.replace("iso8859-", "iso-8859-")),
        _ => None,
    }
}

/// The codec a charset name selects, or `None` where the reference would fall back to UTF-8.
fn lookup(name: &str) -> Option<Codec> {
    canonical(name).and_then(codec_for)
}

/// The charset of a Content-Type header, read as aiohttp reads it: parameter names are
/// case-insensitive, the first `charset` wins, quoted values keep their spaces, and an
/// unquoted value ends at a space or a comment. `None` when there is no usable charset.
pub fn charset_of(content_type: &str) -> Option<String> {
    for param in split_params(content_type).into_iter().skip(1) {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or("").to_string(),
            None => value
                .split(|c: char| c.is_whitespace() || c == '(' || c == ';')
                .next()
                .unwrap_or("")
                .to_string(),
        };
        // RFC 2231: `charset*=utf-8''name`.
        let value = match name.as_str() {
            "charset*" => value.rsplit("''").next().unwrap_or("").to_string(),
            "charset" => value,
            _ => continue,
        };
        if name == "charset" || name == "charset*" {
            return (!value.is_empty()).then_some(value);
        }
    }
    None
}

/// Split a header value on `;`, keeping quoted strings whole. The first piece is the media type.
fn split_params(value: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (i, c) in value.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                pieces.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    pieces.push(&value[start..]);
    pieces
}

/// `raw.decode(charset, errors="replace")`, falling back to UTF-8 for an unknown charset.
pub fn decode(bytes: &[u8], charset: &str) -> String {
    match lookup(charset) {
        Some(codec) => decode_with(codec, bytes),
        None => decode_utf8(bytes),
    }
}

fn decode_utf8(bytes: &[u8]) -> String {
    // `decode_without_bom_handling`: a byte-order mark is text in Python's utf-8 codec.
    encoding_rs::UTF_8
        .decode_without_bom_handling(bytes)
        .0
        .into_owned()
}

fn decode_with(codec: Codec, bytes: &[u8]) -> String {
    match codec {
        Codec::Utf8 => decode_utf8(bytes),
        Codec::Utf8Sig => {
            let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
            decode_utf8(bytes)
        }
        Codec::Ascii => bytes
            .iter()
            .map(|&b| if b < 0x80 { b as char } else { '\u{fffd}' })
            .collect(),
        Codec::Latin1 => bytes.iter().map(|&b| b as char).collect(),
        Codec::Cp1252 => bytes.iter().map(|&b| cp1252(b)).collect(),
        Codec::Utf16(None) => {
            let (endian, bytes) = match bytes {
                [0xff, 0xfe, rest @ ..] => (Endian::Little, rest),
                [0xfe, 0xff, rest @ ..] => (Endian::Big, rest),
                // No mark: Python decodes in native order, which is little-endian here.
                _ => (Endian::Little, bytes),
            };
            decode_utf16(bytes, endian)
        }
        Codec::Utf16(Some(endian)) => decode_utf16(bytes, endian),
        Codec::Utf32(None) => {
            let (endian, bytes) = match bytes {
                [0, 0, 0xfe, 0xff, rest @ ..] => (Endian::Big, rest),
                [0xff, 0xfe, 0, 0, rest @ ..] => (Endian::Little, rest),
                _ => (Endian::Little, bytes),
            };
            decode_utf32(bytes, endian)
        }
        Codec::Utf32(Some(endian)) => decode_utf32(bytes, endian),
        Codec::Whatwg(enc) => enc.decode_without_bom_handling(bytes).0.into_owned(),
    }
}

/// Windows-1252 as Python's `cp1252` codec reads it: the five bytes Microsoft left undefined
/// are errors, which `errors="replace"` turns into U+FFFD.
fn cp1252(b: u8) -> char {
    const HIGH: [u32; 32] = [
        0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD, 0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022,
        0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
    ];
    if (0x80..0xa0).contains(&b) {
        char::from_u32(HIGH[(b - 0x80) as usize]).unwrap_or('\u{fffd}')
    } else {
        b as char
    }
}

/// UTF-16 with `errors="replace"`: a lone surrogate or a dangling byte is one U+FFFD.
fn decode_utf16(bytes: &[u8], endian: Endian) -> String {
    let units = bytes.chunks_exact(2).map(|pair| match endian {
        Endian::Little => u16::from_le_bytes([pair[0], pair[1]]),
        Endian::Big => u16::from_be_bytes([pair[0], pair[1]]),
    });
    let mut out: String = char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{fffd}'))
        .collect();
    if bytes.len() % 2 == 1 {
        out.push('\u{fffd}');
    }
    out
}

/// UTF-32 with `errors="replace"`: a code point past U+10FFFF or a surrogate is one U+FFFD.
fn decode_utf32(bytes: &[u8], endian: Endian) -> String {
    let mut out = String::new();
    for quad in bytes.chunks(4) {
        if quad.len() < 4 {
            out.push('\u{fffd}');
            break;
        }
        let word = [quad[0], quad[1], quad[2], quad[3]];
        let value = match endian {
            Endian::Little => u32::from_le_bytes(word),
            Endian::Big => u32::from_be_bytes(word),
        };
        out.push(char::from_u32(value).unwrap_or('\u{fffd}'));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_resolve_as_python_resolves_them() {
        assert_eq!(canonical("UTF8"), Some("utf-8"));
        assert_eq!(canonical("utf-8"), Some("utf-8"));
        assert_eq!(canonical(" Latin-1 "), Some("iso8859-1"));
        assert_eq!(canonical("windows-1252"), Some("cp1252"));
        assert_eq!(canonical("iso-8859-1"), Some("iso8859-1"));
        assert_eq!(canonical("no-such-codec"), None);
        assert_eq!(canonical("base64"), Some("base64"));
        assert!(
            lookup("base64").is_none(),
            "a non-text codec falls back to UTF-8"
        );
    }

    #[test]
    fn charset_comes_from_the_parameters() {
        assert_eq!(
            charset_of("text/html; charset=utf-8").as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            charset_of("text/html;charset=\"UTF-8\"").as_deref(),
            Some("UTF-8")
        );
        assert_eq!(
            charset_of("text/html; CHARSET=latin1").as_deref(),
            Some("latin1")
        );
        assert_eq!(
            charset_of("text/html; charset=utf-8; charset=latin1").as_deref(),
            Some("utf-8")
        );
        assert_eq!(charset_of("text/html; charset="), None);
        assert_eq!(charset_of("text/html"), None);
        assert_eq!(
            charset_of("text/html; charset=\"a;b\"").as_deref(),
            Some("a;b")
        );
        assert_eq!(
            charset_of("text/html; charset=utf-8 (note)").as_deref(),
            Some("utf-8")
        );
    }

    #[test]
    fn decoding_follows_python_rules() {
        assert_eq!(decode(b"\xe9", "latin-1"), "\u{e9}");
        assert_eq!(decode(b"\x80", "latin-1"), "\u{80}");
        assert_eq!(decode(b"\x80", "cp1252"), "\u{20ac}");
        assert_eq!(decode(b"\x81", "cp1252"), "\u{fffd}");
        assert_eq!(decode(b"a\xffb", "ascii"), "a\u{fffd}b");
        assert_eq!(decode(b"\xef\xbb\xbfx", "utf-8"), "\u{feff}x");
        assert_eq!(decode(b"\xef\xbb\xbfx", "utf-8-sig"), "x");
        assert_eq!(decode(b"\xff\xfeh\x00i\x00", "utf-16"), "hi");
        assert_eq!(decode(b"h\x00i\x00", "utf-16"), "hi");
        assert_eq!(decode(b"\x00h\x00i", "utf-16-be"), "hi");
        assert_eq!(decode(b"\xe2\x82", "utf-8"), "\u{fffd}");
        assert_eq!(decode(b"\xe9", "no-such-codec"), "\u{fffd}");
        assert_eq!(decode(b"\xc1", "koi8-r"), "\u{430}");
    }
}
