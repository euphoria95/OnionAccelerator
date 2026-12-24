//! The slice of Python's `argparse.ArgumentParser.parse_known_args` this program uses.
//!
//! A port rather than clap because the reference's command line has behaviour a user can
//! lean on: unique prefixes are accepted (`--mod tree`), an ambiguous one is refused with
//! every candidate named in declaration order, unknown tokens are collected for rvtree
//! instead of rejected, and `nargs='?'` options take a value only when the next token is
//! not an option. The error strings are argparse's, since they are what a user sees.
//!
//! Not covered, because no option here needs it: positionals, short options other than
//! `-h`, `nargs` other than one or `?`, and options that look like negative numbers.

use super::{Action, Opt, Ty};
use std::collections::HashMap;

/// A parsed option value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
}

/// What stops a parse before it finishes.
#[derive(Debug, PartialEq)]
pub enum Stop {
    /// A usage error: argparse prints the usage line and `PROG: error: MSG`, exit 2.
    Usage(String),
    /// `-h`: print the help, exit 0.
    Help,
    /// `--full-help [TOPIC]`: print the reference, exit 0.
    FullHelp(Option<String>),
}

pub use pycompat::{py_float, py_int, py_repr};

/// `parse_url`: one --url, stripped, with a scheme required.
pub fn parse_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if !value.contains("://") {
        return Err(format!(
            "not a URL, no scheme: {} (try 'http://{value}')",
            py_repr(value)
        ));
    }
    Ok(value.to_string())
}

/// `parse_socks_list`: --socks 'host:port,host:port'.
pub fn parse_socks_list(value: &str) -> Result<Vec<String>, String> {
    let mut endpoints = Vec::new();
    for item in value.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (host, port) = match item.rsplit_once(':') {
            Some((h, p)) => (h, p),
            None => ("", item),
        };
        if host.is_empty() || port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("not a host:port SOCKS endpoint: {}", py_repr(item)));
        }
        endpoints.push(item.to_string());
    }
    if endpoints.is_empty() {
        return Err("--socks needs at least one host:port".into());
    }
    Ok(endpoints)
}

/// `--piece-size`: bytes, or a number with a K, M or G suffix (powers of 1024).
///
/// Bounded because a lane holds one whole piece in memory while it fetches it: below 64 KiB
/// the journal and the request overhead dominate, above 256 MiB eight lanes would be holding
/// two gigabytes.
pub fn parse_piece_size(value: &str) -> Result<i64, String> {
    static SIZE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\s*(\d+(?:\.\d+)?)\s*([KMG]?)(?:I?B)?\s*$")
            .expect("a valid pattern")
    });
    let not_a_size = || {
        format!(
            "not a size: {} (use bytes, or 512K, 4M, 64M)",
            py_repr(value)
        )
    };
    let m = SIZE.captures(value).ok_or_else(not_a_size)?;
    let number: f64 = m[1].parse().map_err(|_| not_a_size())?;
    let shift = match m[2].to_ascii_uppercase().as_str() {
        "K" => 10,
        "M" => 20,
        "G" => 30,
        _ => 0,
    };
    let size = number * (1u64 << shift) as f64;
    if !(65536.0..268435457.0).contains(&size) {
        return Err(format!(
            "--piece-size must be between 64K and 256M, got {value}"
        ));
    }
    Ok(size as i64)
}

fn name(opt: &Opt) -> String {
    opt.flags.join("/")
}

/// How argparse classifies one token, before anything is consumed.
enum Token {
    /// A value ('A').
    Arg,
    /// The '--' separator; everything after it is 'A'.
    Separator,
    /// A known option, possibly with an `=value`.
    Known(&'static Opt, Option<String>),
    /// Something shaped like an option that is not one of ours ('O', goes to extras).
    Unknown,
}

fn looks_negative_number(s: &str) -> bool {
    let rest = &s[1..];
    !rest.is_empty()
        && (rest.bytes().all(|b| b.is_ascii_digit())
            || rest.split_once('.').is_some_and(|(a, b)| {
                a.bytes().all(|c| c.is_ascii_digit())
                    && !b.is_empty()
                    && b.bytes().all(|c| c.is_ascii_digit())
            }))
}

fn find(options: &'static [Opt], flag: &str) -> Option<&'static Opt> {
    options.iter().find(|o| o.flags.contains(&flag))
}

/// `_parse_optional`
fn classify(options: &'static [Opt], arg: &str) -> Result<Token, Stop> {
    if arg.is_empty() || !arg.starts_with('-') {
        return Ok(Token::Arg);
    }
    if let Some(opt) = find(options, arg) {
        return Ok(Token::Known(opt, None));
    }
    if arg.len() == 1 {
        return Ok(Token::Arg);
    }
    if let Some((flag, value)) = arg.split_once('=') {
        if let Some(opt) = find(options, flag) {
            return Ok(Token::Known(opt, Some(value.to_string())));
        }
    }
    // Unique prefixes of the long options. Only '--' options abbreviate here: the one
    // short option, -h, is exact or nothing.
    if arg.starts_with("--") {
        let (prefix, explicit) = match arg.split_once('=') {
            Some((p, v)) => (p, Some(v.to_string())),
            None => (arg, None),
        };
        let matches: Vec<(&'static Opt, &str)> = options
            .iter()
            .flat_map(|o| o.flags.iter().map(move |f| (o, *f)))
            .filter(|(_, f)| f.starts_with(prefix))
            .collect();
        if matches.len() > 1 {
            let names: Vec<&str> = matches.iter().map(|(_, f)| *f).collect();
            return Err(Stop::Usage(format!(
                "ambiguous option: {arg} could match {}",
                names.join(", ")
            )));
        }
        if let Some((opt, _)) = matches.first() {
            return Ok(Token::Known(opt, explicit));
        }
    }
    if looks_negative_number(arg) {
        return Ok(Token::Arg);
    }
    if arg.contains(' ') {
        return Ok(Token::Arg);
    }
    Ok(Token::Unknown)
}

fn convert(opt: &Opt, raw: &str) -> Result<Value, Stop> {
    let invalid = |what: &str| {
        Stop::Usage(format!(
            "argument {}: invalid {what} value: {}",
            name(opt),
            py_repr(raw)
        ))
    };
    let value = match opt.ty {
        Ty::Str => Value::Str(raw.to_string()),
        Ty::Int => Value::Int(py_int(raw).ok_or_else(|| invalid("int"))?),
        Ty::Float => Value::Float(py_float(raw).ok_or_else(|| invalid("float"))?),
        Ty::Url => Value::Str(
            parse_url(raw).map_err(|m| Stop::Usage(format!("argument {}: {m}", name(opt))))?,
        ),
        Ty::PieceSize => Value::Int(
            parse_piece_size(raw)
                .map_err(|m| Stop::Usage(format!("argument {}: {m}", name(opt))))?,
        ),
        Ty::SocksList => Value::List(
            parse_socks_list(raw)
                .map_err(|m| Stop::Usage(format!("argument {}: {m}", name(opt))))?,
        ),
    };
    if !opt.choices.is_empty() {
        if let Value::Str(s) = &value {
            if !opt.choices.contains(&s.as_str()) {
                return Err(Stop::Usage(format!(
                    "argument {}: invalid choice: {} (choose from {})",
                    name(opt),
                    py_repr(s),
                    opt.choices
                        .iter()
                        .map(|c| py_repr(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
    }
    Ok(value)
}

/// `parse_known_args(argv)`: the values given (absent options are not in the map; the
/// caller applies defaults) and the leftover tokens, in order.
pub fn parse_known_args(
    options: &'static [Opt],
    argv: &[String],
) -> Result<(HashMap<&'static str, Value>, Vec<String>), Stop> {
    // Classify everything first, as argparse does: an ambiguous prefix anywhere before
    // '--' is an error even if an earlier token would have stopped the parse.
    let mut tokens = Vec::with_capacity(argv.len());
    let mut after_separator = false;
    for arg in argv {
        let t = if after_separator {
            Token::Arg
        } else if arg == "--" {
            after_separator = true;
            Token::Separator
        } else {
            classify(options, arg)?
        };
        tokens.push(t);
    }

    let mut values: HashMap<&'static str, Value> = HashMap::new();
    let mut extras = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        match &tokens[i] {
            Token::Arg | Token::Unknown | Token::Separator => {
                extras.push(argv[i].clone());
                i += 1;
            }
            Token::Known(opt, explicit) => {
                let opt: &Opt = opt;
                i += 1;
                match opt.action {
                    Action::Help => {
                        if let Some(v) = explicit {
                            return Err(Stop::Usage(format!(
                                "argument {}: ignored explicit argument {}",
                                name(opt),
                                py_repr(v)
                            )));
                        }
                        return Err(Stop::Help);
                    }
                    Action::StoreTrue => {
                        if let Some(v) = explicit {
                            return Err(Stop::Usage(format!(
                                "argument {}: ignored explicit argument {}",
                                name(opt),
                                py_repr(v)
                            )));
                        }
                        values.insert(opt.dest, Value::Bool(true));
                    }
                    Action::Store | Action::Append | Action::FullHelp => {
                        let raw: Option<String> = if let Some(v) = explicit {
                            Some(v.clone())
                        } else if i < argv.len() && matches!(tokens[i], Token::Arg) {
                            i += 1;
                            Some(argv[i - 1].clone())
                        } else if opt.optional_value {
                            None
                        } else {
                            return Err(Stop::Usage(format!(
                                "argument {}: expected one argument",
                                name(opt)
                            )));
                        };
                        let value = match &raw {
                            Some(r) => Some(convert(opt, r)?),
                            None => opt.konst.map(|k| Value::Str(k.to_string())),
                        };
                        match opt.action {
                            Action::FullHelp => {
                                return Err(Stop::FullHelp(match value {
                                    Some(Value::Str(s)) => Some(s),
                                    _ => None,
                                }))
                            }
                            Action::Append => {
                                let item = match value {
                                    Some(Value::Str(s)) => s,
                                    _ => unreachable!("append options take strings"),
                                };
                                match values
                                    .entry(opt.dest)
                                    .or_insert_with(|| Value::List(Vec::new()))
                                {
                                    Value::List(l) => l.push(item),
                                    _ => unreachable!(),
                                }
                            }
                            _ => {
                                if let Some(v) = value {
                                    values.insert(opt.dest, v);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok((values, extras))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr_picks_its_quote_like_python() {
        assert_eq!(py_repr("abc"), "'abc'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("x\ny"), "'x\\ny'");
    }

    #[test]
    fn int_accepts_what_python_accepts() {
        assert_eq!(py_int(" 42 "), Some(42));
        assert_eq!(py_int("-3"), Some(-3));
        assert_eq!(py_int("1_000"), Some(1000));
        assert_eq!(py_int("2.5"), None);
        assert_eq!(py_int("1__0"), None);
        assert_eq!(py_int(""), None);
    }
}
