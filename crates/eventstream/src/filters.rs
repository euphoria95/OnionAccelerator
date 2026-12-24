//! What a consumer asked for, parsed out of the query string.
//!
//! Every parse failure names the parameter and what was wrong with it, because the reader
//! of that message is writing a client against a live run and cannot afford to guess.

use crate::bus::Event;
use fancy_regex::Regex;
use pycompat::{py_float, py_int, py_repr};
use serde_json::{json, Value};
use std::fmt;

pub const NDJSON: &str = "ndjson";
pub const LINE: &str = "line";
pub const SHAPES: &[&str] = &[NDJSON, LINE];

/// Seconds between keepalives on an idle stream.
pub const DEFAULT_HEARTBEAT: f64 = 15.0;
pub const MIN_HEARTBEAT: f64 = 1.0;

/// Families that describe the stream itself or the run's lifecycle. Never filtered out.
pub const CONTROL_FAMILIES: &[&str] = &["stream.", "run."];

const ACCEPTED: &[&str] = &["since", "kinds", "match", "shape", "heartbeat", "token"];

/// A malformed query. The server turns this into a 400 with the message intact.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectorError(pub String);

impl fmt::Display for SelectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SelectorError {}

/// One consumer's filter. Pure: no I/O, no state.
#[derive(Debug, Clone)]
pub struct Selector {
    pub since: Option<u64>,
    pub kinds: Vec<String>,
    pub pattern: Option<Regex>,
    pub shape: &'static str,
    pub heartbeat: f64,
}

impl Default for Selector {
    fn default() -> Self {
        Selector {
            since: None,
            kinds: Vec::new(),
            pattern: None,
            shape: NDJSON,
            heartbeat: DEFAULT_HEARTBEAT,
        }
    }
}

pub type Query = [(String, Vec<String>)];

impl Selector {
    /// Build from `parse_qs` output. Unknown parameters are an error: a typo in `kinds=`
    /// that silently returns everything looks exactly like a filter that matched
    /// everything.
    pub fn from_query(query: &Query) -> Result<Selector, SelectorError> {
        let mut unknown: Vec<&str> = query
            .iter()
            .map(|(k, _)| k.as_str())
            .filter(|k| !ACCEPTED.contains(k))
            .collect();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            unknown.dedup();
            return Err(SelectorError(format!(
                "unknown parameter(s): {}. Accepted: since, kinds, match, shape, heartbeat, token.",
                unknown.join(", ")
            )));
        }
        Ok(Selector {
            since: since(one(query, "since")?)?,
            kinds: kinds(one(query, "kinds")?)?,
            pattern: regex(one(query, "match")?)?,
            shape: shape(one(query, "shape")?)?,
            heartbeat: heartbeat(one(query, "heartbeat")?)?,
        })
    }

    /// Does this event pass the filter? Control and lifecycle events always do.
    pub fn wants(&self, event: &Event) -> bool {
        if CONTROL_FAMILIES.iter().any(|f| event.kind.starts_with(f)) {
            return true;
        }
        if !self.kinds.is_empty() && !in_family(&event.kind, &self.kinds) {
            return false;
        }
        if let Some(re) = &self.pattern {
            if !re.is_match(event.line()).unwrap_or(false) {
                return false;
            }
        }
        true
    }

    /// The event as this consumer wants to read it, or None to send nothing.
    pub fn render<'e>(&self, event: &'e Event) -> Option<&'e str> {
        if self.shape == LINE {
            return event.locator();
        }
        Some(event.line())
    }

    /// What the server understood, echoed back in stream.hello.
    pub fn describe(&self) -> Value {
        json!({
            "since": self.since,
            "kinds": self.kinds,
            "match": self.pattern.as_ref().map(|r| r.as_str()),
            "shape": self.shape,
            "heartbeat": self.heartbeat,
        })
    }
}

/// `crawl` selects every crawl.* kind; `crawl.file` selects exactly one.
fn in_family(kind: &str, wanted: &[String]) -> bool {
    wanted.iter().any(|name| {
        kind == name
            || kind
                .strip_prefix(name.as_str())
                .is_some_and(|r| r.starts_with('.'))
    })
}

/// `str.strip()`: Python strips Unicode whitespace, as `str::trim` does.
fn one(query: &Query, name: &str) -> Result<Option<String>, SelectorError> {
    let Some((_, values)) = query.iter().find(|(k, _)| k == name) else {
        return Ok(None);
    };
    if values.is_empty() {
        return Ok(None);
    }
    if values.len() > 1 {
        return Err(SelectorError(format!(
            "{name} given {} times; give it once",
            values.len()
        )));
    }
    let value = values[0].trim();
    if value.is_empty() {
        return Err(SelectorError(format!(
            "{name} was given with no value; omit it entirely to leave it unset"
        )));
    }
    Ok(Some(value.to_string()))
}

fn since(value: Option<String>) -> Result<Option<u64>, SelectorError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let seq = py_int(&value).ok_or_else(|| {
        SelectorError(format!(
            "since must be a sequence number, not {}",
            py_repr(&value)
        ))
    })?;
    if seq < 0 {
        return Err(SelectorError(
            "since cannot be negative; use since=0 for everything held".into(),
        ));
    }
    Ok(Some(seq as u64))
}

fn kinds(value: Option<String>) -> Result<Vec<String>, SelectorError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let names: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(String::from)
        .collect();
    if names.is_empty() {
        return Err(SelectorError(
            "kinds was empty; omit it to receive every kind".into(),
        ));
    }
    Ok(names)
}

fn regex(value: Option<String>) -> Result<Option<Regex>, SelectorError> {
    let Some(value) = value else {
        return Ok(None);
    };
    Regex::new(&value)
        .map(Some)
        .map_err(|e| SelectorError(format!("match is not a valid regex: {e}")))
}

fn shape(value: Option<String>) -> Result<&'static str, SelectorError> {
    let Some(value) = value else {
        return Ok(NDJSON);
    };
    SHAPES.iter().copied().find(|s| *s == value).ok_or_else(|| {
        SelectorError(format!(
            "shape must be one of {}, not {}",
            SHAPES.join(", "),
            py_repr(&value)
        ))
    })
}

fn heartbeat(value: Option<String>) -> Result<f64, SelectorError> {
    let Some(value) = value else {
        return Ok(DEFAULT_HEARTBEAT);
    };
    let seconds = py_float(&value).ok_or_else(|| {
        SelectorError(format!(
            "heartbeat must be seconds, not {}",
            py_repr(&value)
        ))
    })?;
    if seconds < 0.0 {
        return Err(SelectorError(
            "heartbeat cannot be negative; use heartbeat=0 to disable it".into(),
        ));
    }
    if 0.0 < seconds && seconds < MIN_HEARTBEAT {
        return Ok(MIN_HEARTBEAT);
    }
    Ok(seconds)
}
