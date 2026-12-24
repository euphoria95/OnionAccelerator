//! The template: what a target looks like, how to read it, and how to walk it.
//! crawler/listing/profile.py.
//!
//! Validation is strict and loud: an unknown key is an error naming the file, because a
//! silently-ignored typo in a template is a rule that quietly stopped applying. The error
//! texts are the reference's, since they are what a template author reads.

use crate::pyval::{py_int_of, py_repr_value, py_str, truthy, type_name};
use fancy_regex::Regex;
use pycompat::py_repr;
use serde_json::{Map, Value};
use std::fmt;

pub const STATUS_VERIFIED: &str = "verified";
pub const STATUS_UNVERIFIED: &str = "unverified";
const STATUSES: &[&str] = &[STATUS_VERIFIED, STATUS_UNVERIFIED];

pub const NAV_HREF: &str = "href";
pub const NAV_QUERY: &str = "query";
pub const NAV_ENCODED: &str = "encoded";
pub const NAV_API: &str = "api";
const NAV_KINDS: &[&str] = &[NAV_HREF, NAV_QUERY, NAV_ENCODED, NAV_API];

pub const PAGE_NONE: &str = "none";
pub const PAGE_QUERY: &str = "query";
pub const PAGE_CURSOR: &str = "cursor";
const PAGE_KINDS: &[&str] = &[PAGE_NONE, PAGE_QUERY, PAGE_CURSOR];

const TOP_KEYS: &[&str] = &[
    "name", "title", "priority", "status", "notes", "match", "probe", "extract", "navigate",
    "paginate", "download",
];

/// A template that cannot be loaded. Always names the file it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateError(pub String);

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TemplateError {}

type R<T> = Result<T, TemplateError>;

fn err<T>(msg: String) -> R<T> {
    Err(TemplateError(msg))
}

fn check_keys(section: &str, data: &Map<String, Value>, allowed: &[&str], source: &str) -> R<()> {
    let mut unknown: Vec<&str> = data
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable();
    let mut allowed: Vec<&str> = allowed.to_vec();
    allowed.sort_unstable();
    err(format!(
        "{source}: unknown key(s) in [{section}]: {} (allowed: {})",
        unknown.join(", "),
        allowed.join(", ")
    ))
}

/// A pattern compiled the way every [match] regex is: case-insensitive and multi-line.
#[derive(Debug, Clone)]
pub struct Pattern {
    pub source: String,
    pub regex: Regex,
}

impl Pattern {
    pub fn compile(pattern: &str) -> Result<Pattern, String> {
        Regex::new(&format!("(?im){pattern}"))
            .map(|regex| Pattern {
                source: pattern.to_string(),
                regex,
            })
            .map_err(|e| e.to_string())
    }

    /// `pattern.search(text) is not None`.
    pub fn search(&self, text: &str) -> bool {
        self.regex.is_match(text).unwrap_or(false)
    }
}

fn regex(value: Option<&Value>, field: &str, source: &str) -> R<Option<Pattern>> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Value::String(s) = value else {
        return err(format!(
            "{source}: {field} must be a string, got {}",
            type_name(value)
        ));
    };
    Pattern::compile(s)
        .map(Some)
        .map_err(|e| TemplateError(format!("{source}: {field} is not a valid regex: {e}")))
}

fn str_tuple(value: Option<&Value>, field: &str, source: &str) -> R<Vec<String>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => {
            Ok(a.iter().map(py_str).collect())
        }
        _ => err(format!(
            "{source}: {field} must be a string or a list of strings"
        )),
    }
}

fn int(value: Option<&Value>, field: &str, source: &str, default: i64) -> R<i64> {
    match value.filter(|v| !v.is_null()) {
        None => Ok(default),
        Some(v) => py_int_of(v).map_err(|_| {
            TemplateError(format!(
                "{source}: {field} must be a whole number, got {}",
                py_repr_value(v)
            ))
        }),
    }
}

fn table<'a>(data: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    data.get(key).and_then(Value::as_object)
}

/// `str(data.get(key, default))`.
fn s(data: &Map<String, Value>, key: &str, default: &str) -> String {
    data.get(key)
        .map(py_str)
        .unwrap_or_else(|| default.to_string())
}

/// `data.get(key)` for a value the reference uses as an optional string.
fn opt_s(data: &Map<String, Value>, key: &str) -> Option<String> {
    data.get(key).filter(|v| !v.is_null()).map(py_str)
}

/// A table of name = value, as sorted (str, str) pairs.
fn header_pairs(value: Option<&Value>, what: &str, source: &str) -> R<Vec<(String, String)>> {
    let Some(v) = value.filter(|v| truthy(v)) else {
        return Ok(Vec::new());
    };
    let Value::Object(map) = v else {
        return err(format!("{source}: {what} must be a table"));
    };
    let mut pairs: Vec<(String, String)> =
        map.iter().map(|(k, v)| (k.clone(), py_str(v))).collect();
    pairs.sort();
    Ok(pairs)
}

// ---------------------------------------------------------------- [match]

/// When a page is this target. Rules are ANDed; the score counts the evidence.
#[derive(Debug, Clone, Default)]
pub struct Match {
    pub content_type: Vec<String>,
    pub status: Vec<i64>,
    pub title_regex: Option<Pattern>,
    pub generator_regex: Option<Pattern>,
    pub body_regex: Option<Pattern>,
    pub url_regex: Option<Pattern>,
    pub headers: Vec<(String, Pattern)>,
}

impl Match {
    const KEYS: &'static [&'static str] = &[
        "content_type",
        "status",
        "title_regex",
        "generator_regex",
        "body_regex",
        "url_regex",
        "header",
    ];

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Match> {
        check_keys("match", data, Self::KEYS, source)?;
        // `data.get("status") or ()`, then iterated: Python iterates whatever it was given.
        let status: Vec<Value> = match data.get("status").filter(|v| truthy(v)) {
            None => Vec::new(),
            Some(v @ Value::Number(_)) if v.is_i64() || v.is_u64() => vec![v.clone()],
            Some(v @ Value::Bool(_)) => vec![v.clone()],
            Some(Value::Array(a)) => a.clone(),
            Some(Value::String(t)) => t.chars().map(|c| Value::String(c.to_string())).collect(),
            Some(Value::Object(o)) => o.keys().map(|k| Value::String(k.clone())).collect(),
            Some(other) => {
                return err(format!("'{}' object is not iterable", type_name(other)));
            }
        };
        let headers = match data.get("header").filter(|v| truthy(v)) {
            None => Map::new(),
            Some(Value::Object(o)) => o.clone(),
            Some(_) => {
                return err(format!(
                    "{source}: [match].header must be a table of name = regex"
                ))
            }
        };
        let content_type = str_tuple(data.get("content_type"), "content_type", source)?
            .into_iter()
            .map(|v| v.to_lowercase())
            .collect();
        let status = status
            .iter()
            .map(|s| int(Some(s), "[match].status", source, 0))
            .collect::<R<Vec<_>>>()?;
        let title_regex = regex(data.get("title_regex"), "title_regex", source)?;
        let generator_regex = regex(data.get("generator_regex"), "generator_regex", source)?;
        let body_regex = regex(data.get("body_regex"), "body_regex", source)?;
        let url_regex = regex(data.get("url_regex"), "url_regex", source)?;
        let mut names: Vec<&String> = headers.keys().collect();
        names.sort();
        let mut header_rules = Vec::new();
        for name in names {
            let pattern = regex(headers.get(name), &format!("header.{name}"), source)?;
            match pattern {
                Some(p) => header_rules.push((name.clone(), p)),
                None => {
                    return err(format!(
                        "{source}: header.{name} must be a string, got NoneType"
                    ))
                }
            }
        }
        Ok(Match {
            content_type,
            status,
            title_regex,
            generator_regex,
            body_regex,
            url_regex,
            headers: header_rules,
        })
    }

    pub fn rule_count(&self) -> usize {
        !self.content_type.is_empty() as usize
            + !self.status.is_empty() as usize
            + self.title_regex.is_some() as usize
            + self.generator_regex.is_some() as usize
            + self.body_regex.is_some() as usize
            + self.url_regex.is_some() as usize
            + self.headers.len()
    }
}

// ---------------------------------------------------------------- [probe]

/// An active request `--detect` may try, for targets that do not advertise.
#[derive(Debug, Clone)]
pub struct Probe {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub expect_regex: Option<Pattern>,
}

impl Probe {
    const KEYS: &'static [&'static str] = &["method", "path", "headers", "body", "expect_regex"];

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Probe> {
        check_keys("probe", data, Self::KEYS, source)?;
        let headers = header_pairs(data.get("headers"), "[probe].headers", source)?;
        Ok(Probe {
            method: s(data, "method", "GET").to_uppercase(),
            path: s(data, "path", ""),
            headers,
            body: opt_s(data, "body"),
            expect_regex: regex(data.get("expect_regex"), "expect_regex", source)?,
        })
    }
}

// ---------------------------------------------------------------- [extract]

/// Which strategy reads the rows, and the options it takes.
#[derive(Debug, Clone)]
pub struct Extract {
    pub strategy: String,
    pub options: Map<String, Value>,
}

impl Extract {
    pub fn named(strategy: &str) -> Extract {
        Extract {
            strategy: strategy.into(),
            options: Map::new(),
        }
    }

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Extract> {
        let Some(strategy) = data.get("strategy").filter(|v| truthy(v)) else {
            return err(format!("{source}: [extract].strategy is required"));
        };
        let options = data
            .iter()
            .filter(|(k, _)| *k != "strategy")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Ok(Extract {
            strategy: py_str(strategy),
            options,
        })
    }
}

// ---------------------------------------------------------------- [navigate]

/// How a listed child becomes the next request.
#[derive(Debug, Clone)]
pub struct Navigate {
    pub kind: String,
    pub param: String,
    pub join: String,
    pub prefix: String,
    pub method: String,
    pub url: String,
    pub body: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl Default for Navigate {
    fn default() -> Self {
        Navigate {
            kind: NAV_HREF.into(),
            param: "path".into(),
            join: "/".into(),
            prefix: String::new(),
            method: "GET".into(),
            url: String::new(),
            body: None,
            headers: Vec::new(),
        }
    }
}

impl Navigate {
    const KEYS: &'static [&'static str] = &[
        "kind", "param", "join", "prefix", "method", "url", "body", "headers",
    ];

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Navigate> {
        check_keys("navigate", data, Self::KEYS, source)?;
        let kind = s(data, "kind", NAV_HREF);
        if !NAV_KINDS.contains(&kind.as_str()) {
            return err(format!(
                "{source}: [navigate].kind must be one of {}, got {}",
                NAV_KINDS.join(", "),
                py_repr(&kind)
            ));
        }
        let headers = header_pairs(data.get("headers"), "[navigate].headers", source)?;
        if kind == NAV_API && !data.get("url").is_some_and(truthy) {
            return err(format!(
                "{source}: [navigate].url is required when kind = \"api\""
            ));
        }
        Ok(Navigate {
            kind,
            param: s(data, "param", "path"),
            join: s(data, "join", "/"),
            prefix: s(data, "prefix", ""),
            method: s(data, "method", "GET").to_uppercase(),
            url: s(data, "url", ""),
            body: opt_s(data, "body"),
            headers,
        })
    }
}

// ---------------------------------------------------------------- [paginate]

/// How to ask for the rest of *this* directory, queued at the same depth.
#[derive(Debug, Clone)]
pub struct Paginate {
    pub kind: String,
    pub param: String,
    pub start: i64,
    pub max_pages: i64,
    pub cursor_field: String,
    pub more_field: String,
}

impl Default for Paginate {
    fn default() -> Self {
        Paginate {
            kind: PAGE_NONE.into(),
            param: "page".into(),
            start: 1,
            max_pages: 500,
            cursor_field: String::new(),
            more_field: String::new(),
        }
    }
}

impl Paginate {
    const KEYS: &'static [&'static str] = &[
        "kind",
        "param",
        "start",
        "max_pages",
        "cursor_field",
        "more_field",
    ];

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Paginate> {
        check_keys("paginate", data, Self::KEYS, source)?;
        let kind = s(data, "kind", PAGE_NONE);
        if !PAGE_KINDS.contains(&kind.as_str()) {
            return err(format!(
                "{source}: [paginate].kind must be one of {}, got {}",
                PAGE_KINDS.join(", "),
                py_repr(&kind)
            ));
        }
        Ok(Paginate {
            kind,
            param: s(data, "param", "page"),
            start: int(data.get("start"), "[paginate].start", source, 1)?,
            max_pages: int(data.get("max_pages"), "[paginate].max_pages", source, 500)?,
            cursor_field: s(data, "cursor_field", ""),
            more_field: s(data, "more_field", ""),
        })
    }

    pub fn enabled(&self) -> bool {
        self.kind != PAGE_NONE
    }
}

// ---------------------------------------------------------------- [download]

/// Where a file's bytes are, when that is not where its listing links.
#[derive(Debug, Clone, Default)]
pub struct Download {
    pub url: String,
}

impl Download {
    const KEYS: &'static [&'static str] = &["url"];

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Download> {
        check_keys("download", data, Self::KEYS, source)?;
        Ok(Download {
            url: s(data, "url", ""),
        })
    }

    pub fn enabled(&self) -> bool {
        !self.url.is_empty()
    }
}

// ---------------------------------------------------------------- the profile

/// One template, loaded and validated.
#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub extract: Extract,
    pub title: String,
    pub priority: i64,
    pub status: String,
    pub notes: String,
    pub r#match: Match,
    pub probe: Option<Probe>,
    pub navigate: Navigate,
    pub paginate: Paginate,
    pub download: Download,
    pub source: String,
}

impl Profile {
    /// A profile built in code, with the defaults a template would get.
    pub fn new(name: &str, title: &str, priority: i64, strategy: &str) -> Profile {
        Profile {
            name: name.into(),
            extract: Extract::named(strategy),
            title: title.into(),
            priority,
            status: STATUS_UNVERIFIED.into(),
            notes: String::new(),
            r#match: Match::default(),
            probe: None,
            navigate: Navigate::default(),
            paginate: Paginate::default(),
            download: Download::default(),
            source: "<builtin>".into(),
        }
    }

    pub fn from_dict(data: &Map<String, Value>, source: &str) -> R<Profile> {
        check_keys("", data, TOP_KEYS, source)?;
        let Some(name) = data.get("name").filter(|v| truthy(v)) else {
            return err(format!("{source}: 'name' is required"));
        };
        let Some(extract) = data.get("extract").and_then(Value::as_object) else {
            return err(format!("{source}: an [extract] section is required"));
        };
        let status = s(data, "status", STATUS_UNVERIFIED);
        if !STATUSES.contains(&status.as_str()) {
            return err(format!(
                "{source}: status must be one of {}, got {}",
                STATUSES.join(", "),
                py_repr(&status)
            ));
        }
        for section in ["match", "probe", "navigate", "paginate", "download"] {
            if let Some(v) = data.get(section) {
                if !v.is_null() && !v.is_object() {
                    return err(format!("{source}: [{section}] must be a table"));
                }
            }
        }
        let empty = Map::new();
        let section = |key: &str| -> &Map<String, Value> {
            data.get(key)
                .filter(|v| truthy(v))
                .and_then(Value::as_object)
                .unwrap_or(&empty)
        };
        let name = py_str(name);
        let title = s(data, "title", "");
        let priority = int(data.get("priority"), "priority", source, 50)?;
        let notes = s(data, "notes", "");
        let r#match = Match::from_dict(section("match"), source)?;
        let probe = match table(data, "probe").filter(|t| !t.is_empty()) {
            Some(t) => Some(Probe::from_dict(t, source)?),
            None => None,
        };
        let extract = Extract::from_dict(extract, source)?;
        let navigate = Navigate::from_dict(section("navigate"), source)?;
        let paginate = Paginate::from_dict(section("paginate"), source)?;
        let download = Download::from_dict(section("download"), source)?;
        Ok(Profile {
            name,
            extract,
            title,
            priority,
            status,
            notes,
            r#match,
            probe,
            navigate,
            paginate,
            download,
            source: source.to_string(),
        })
    }

    pub fn verified(&self) -> bool {
        self.status == STATUS_VERIFIED
    }
}
