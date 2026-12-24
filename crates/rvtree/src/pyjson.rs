//! JSON exactly as Python's `json.dumps` writes it.
//!
//! Two differences from serde_json's defaults matter for byte-identical output: Python
//! escapes every non-ASCII character as `\uXXXX` (`ensure_ascii=True`), and its
//! `indent=2` layout is serde's pretty layout. Key order is insertion order, which is why
//! the workspace enables serde_json's `preserve_order`.

use serde::Serialize;
use serde_json::ser::{CompactFormatter, Formatter, PrettyFormatter};
use std::io::{self, Write};

struct Ascii<F>(F);

fn write_ascii<W: ?Sized + Write>(w: &mut W, fragment: &str) -> io::Result<()> {
    let mut start = 0;
    for (i, ch) in fragment.char_indices() {
        // DEL is ASCII, but not in the " " to "~" that Python leaves alone.
        if ch.is_ascii() && ch != '\x7f' {
            continue;
        }
        w.write_all(&fragment.as_bytes()[start..i])?;
        let mut units = [0u16; 2];
        for unit in ch.encode_utf16(&mut units) {
            write!(w, "\\u{unit:04x}")?;
        }
        start = i + ch.len_utf8();
    }
    w.write_all(&fragment.as_bytes()[start..])
}

macro_rules! delegate {
    ($($name:ident($($arg:ident: $ty:ty),*)),* $(,)?) => {
        $(
            #[inline]
            fn $name<W: ?Sized + Write>(&mut self, w: &mut W $(, $arg: $ty)*) -> io::Result<()> {
                self.0.$name(w $(, $arg)*)
            }
        )*
    };
}

impl<F: Formatter> Formatter for Ascii<F> {
    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        w: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        write_ascii(w, fragment)
    }

    fn write_f64<W: ?Sized + Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
        w.write_all(py_float(value).as_bytes())
    }

    delegate!(
        begin_array(),
        end_array(),
        begin_array_value(first: bool),
        end_array_value(),
        begin_object(),
        end_object(),
        begin_object_key(first: bool),
        end_object_key(),
        begin_object_value(),
        end_object_value(),
    );
}

/// `repr(float)`: shortest round-trip digits, with Python's exponent spelling.
pub fn py_float(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if v == v.trunc() && v.abs() < 1e16 {
        return format!("{v:.1}");
    }
    let abs = v.abs();
    if (1e-4..1e16).contains(&abs) {
        return format!("{v}");
    }
    // Rust spells 1e-5 as "1e-5"; Python as "1e-05".
    let s = format!("{v:e}");
    match s.split_once('e') {
        Some((mant, exp)) => {
            let (sign, digits) = match exp.strip_prefix('-') {
                Some(d) => ('-', d),
                None => ('+', exp),
            };
            format!("{mant}e{sign}{digits:0>2}")
        }
        None => s,
    }
}

/// `json.dumps(value, separators=(",", ":"))`.
pub fn compact<T: Serialize + ?Sized>(value: &T) -> String {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, Ascii(CompactFormatter));
    value.serialize(&mut ser).expect("serialising to memory");
    String::from_utf8(out).expect("ASCII output")
}

/// `json.dumps(value, indent=2)`.
pub fn pretty<T: Serialize + ?Sized>(value: &T) -> String {
    let mut out = Vec::new();
    let fmt = Ascii(PrettyFormatter::with_indent(b"  "));
    let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
    value.serialize(&mut ser).expect("serialising to memory");
    String::from_utf8(out).expect("ASCII output")
}

/// Python's float spelling over another formatter, leaving strings as UTF-8
/// (`ensure_ascii=False`).
struct Unicode<F>(F);

impl<F: Formatter> Formatter for Unicode<F> {
    fn write_f64<W: ?Sized + Write>(&mut self, w: &mut W, value: f64) -> io::Result<()> {
        w.write_all(py_float(value).as_bytes())
    }

    delegate!(
        begin_array(),
        end_array(),
        begin_array_value(first: bool),
        end_array_value(),
        begin_object(),
        end_object(),
        begin_object_key(first: bool),
        end_object_key(),
        begin_object_value(),
        end_object_value(),
    );
}

/// `json.dumps`'s default separators, `(", ", ": ")`, on one line.
struct Spaced;

impl Formatter for Spaced {
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            w.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.begin_array_value(w, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

fn render<T: Serialize + ?Sized, F: Formatter>(value: &T, fmt: F) -> String {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
    value.serialize(&mut ser).expect("serialising to memory");
    String::from_utf8(out).expect("UTF-8 output")
}

/// `json.dumps(value)`: the default separators, `ensure_ascii=True`.
pub fn dumps<T: Serialize + ?Sized>(value: &T) -> String {
    render(value, Ascii(Spaced))
}

/// `json.dumps(value, ensure_ascii=False)`: what crawler/report.py writes to its JSONL.
pub fn dumps_unicode<T: Serialize + ?Sized>(value: &T) -> String {
    render(value, Unicode(Spaced))
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`: an event line.
pub fn compact_unicode<T: Serialize + ?Sized>(value: &T) -> String {
    render(value, Unicode(CompactFormatter))
}

/// `json.dumps(value, indent=2, ensure_ascii=False)`.
pub fn pretty_unicode<T: Serialize + ?Sized>(value: &T) -> String {
    render(value, Unicode(PrettyFormatter::with_indent(b"  ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_other_three_spellings() {
        let v = json!({"u": "\u{e9}", "n": [1, 2.5], "o": {}});
        assert_eq!(dumps(&v), r#"{"u": "\u00e9", "n": [1, 2.5], "o": {}}"#);
        assert_eq!(
            dumps_unicode(&v),
            "{\"u\": \"\u{e9}\", \"n\": [1, 2.5], \"o\": {}}"
        );
        assert_eq!(
            compact_unicode(&v),
            "{\"u\":\"\u{e9}\",\"n\":[1,2.5],\"o\":{}}"
        );
        assert_eq!(compact_unicode(&json!(3.0)), "3.0");
    }

    #[test]
    fn escapes_like_ensure_ascii() {
        assert_eq!(compact(&json!({"p": "\u{e9}"})), "{\"p\":\"\\u00e9\"}");
        assert_eq!(compact(&json!("\u{1f600}")), "\"\\ud83d\\ude00\"");
        assert_eq!(compact(&json!("a\u{7f}~")), "\"a\\u007f~\"");
        assert_eq!(
            compact(&json!({"a": 1, "b": [1, 2]})),
            r#"{"a":1,"b":[1,2]}"#
        );
    }

    #[test]
    fn floats_like_repr() {
        assert_eq!(py_float(1_700_000_000.0), "1700000000.0");
        assert_eq!(py_float(0.5), "0.5");
        assert_eq!(py_float(1e-5), "1e-05");
        assert_eq!(py_float(1e16), "1e+16");
        assert_eq!(py_float(1723456789.25), "1723456789.25");
    }

    #[test]
    fn pretty_matches_indent_2() {
        let v = json!({"entries": [], "meta": {"n": 1}});
        assert_eq!(
            pretty(&v),
            "{\n  \"entries\": [],\n  \"meta\": {\n    \"n\": 1\n  }\n}"
        );
    }
}
