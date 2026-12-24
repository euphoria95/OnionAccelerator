//! Replaying a previous crawl's frontier journal: crawler/resume.py.
//!
//! A crawl of a large tree over Tor is not one sitting, so a restart needs the two facts
//! no other output records together: which directories were already *settled* (not
//! fetched again) and which were *discovered but never reached* (queued first).
//! `frontier.jsonl` is the write-ahead journal of exactly that, flushed per line.

use crate::listing::PageRequest;
use crate::pyval::{py_int_of, py_str, truthy, truthy_opt};
use log::warn;
use pycompat::{py_repr, py_strip};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::config::FRONTIER_FILE;

/// What a previous run had queued and what it had finished.
#[derive(Clone, Debug, Default)]
pub struct ResumeState {
    /// Every directory the old frontier accepted, in order: the journal's own records.
    pub admitted: Vec<Map<String, Value>>,
    /// Those it settled: listed, skipped, or found to be a file.
    pub done: HashSet<String>,
}

impl ResumeState {
    /// Admitted but never settled: what the next run has to do.
    ///
    /// Give-ups are in here on purpose: a directory abandoned after exhausting its retries
    /// was never listed, and the next window is a fresh chance at it.
    pub fn pending(&self) -> Vec<&Map<String, Value>> {
        self.admitted
            .iter()
            .filter(|rec| match rec.get("url").and_then(Value::as_str) {
                Some(url) => !self.done.contains(url),
                // Python: `None not in done` is true, so a record without a url is pending.
                None => true,
            })
            .collect()
    }
}

/// Read a previous run's frontier journal. Err is the reference's message for a journal
/// that is not there or cannot be read at all; damaged records are skipped and counted.
///
/// Damage is tolerated line by line. A journal is flushed per line, so a process killed
/// mid-write leaves a cut last line, and that must not cost the whole resume. The
/// reference reads with strict UTF-8 and lets a bad byte raise out of `load`, which also
/// loses a journal that was cut inside a multi-byte character; here such a line is one
/// damaged record.
pub fn load(job_dir: &str) -> Result<ResumeState, String> {
    let path = Path::new(job_dir).join(FRONTIER_FILE);
    let shown = path.display().to_string();
    if !path.is_file() {
        return Err(format!(
            "no frontier journal at {shown} -- a crawl can only be resumed from a run that \
             wrote one (runs before --resume existed did not)"
        ));
    }
    let file = std::fs::File::open(&path).map_err(|e| os_error_text(&e, &shown))?;
    let mut reader = BufReader::new(file);

    let mut state = ResumeState::default();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut damaged = 0usize;
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        let read = reader
            .read_until(b'\n', &mut chunk)
            .map_err(|e| os_error_text(&e, &shown))?;
        if read == 0 {
            break;
        }
        if chunk.last() == Some(&b'\n') {
            chunk.pop();
        }
        // Python reads in universal-newline mode, so a lone CR ends a line too.
        for raw in chunk.split(|&b| b == b'\r') {
            let text = match std::str::from_utf8(raw) {
                Ok(text) => text,
                Err(_) => {
                    damaged += 1;
                    continue;
                }
            };
            let line = py_strip(text);
            if line.is_empty() {
                continue;
            }
            let value: Value = match serde_json::from_str(line) {
                Ok(value) => value,
                Err(_) => {
                    damaged += 1;
                    continue;
                }
            };
            let Some(record) = value.as_object() else {
                damaged += 1;
                continue;
            };
            // Python's `not url` rejects None, "" and 0 alike; a url that is not a string
            // would crash the replay later, so it is damage here.
            let Some(url) = record
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            else {
                damaged += 1;
                continue;
            };
            match record.get("k").and_then(Value::as_str) {
                Some("done") => {
                    state.done.insert(url.to_string());
                }
                Some("add") => {
                    // The journal can legitimately hold a URL twice if a previous resume
                    // replayed it. The frontier deduplicates anyway, but keeping the replay
                    // single-copy keeps the new journal from doubling on every window.
                    if seen_urls.insert(url.to_string()) {
                        state.admitted.push(record.clone());
                    }
                }
                _ => damaged += 1,
            }
        }
    }
    if damaged > 0 {
        warn!("frontier journal {shown}: skipped {damaged} unreadable record(s)");
    }
    Ok(state)
}

/// The one-line summary a resumed run logs.
pub fn describe(state: &ResumeState, job_dir: &str) -> String {
    format!(
        "resuming from {job_dir}: {} directory(ies) known, {} already done, {} to crawl",
        state.admitted.len(),
        state.done.len(),
        state.pending().len()
    )
}

/// `OSError` text as Python spells it: "[Errno 2] No such file or directory: 'path'".
fn os_error_text(err: &std::io::Error, path: &str) -> String {
    let full = err.to_string();
    let strerror = match full.find(" (os error") {
        Some(at) => &full[..at],
        None => full.as_str(),
    };
    match err.raw_os_error() {
        Some(code) => format!("[Errno {code}] {strerror}: {}", py_repr(path)),
        None => format!("{strerror}: {}", py_repr(path)),
    }
}

// ---------------------------------------------------------------- request round-trip

/// A PageRequest as JSON, or null for the plain-GET case that needs no record.
pub fn request_to_value(request: Option<&PageRequest>) -> Value {
    let Some(request) = request else {
        return Value::Null;
    };
    let mut record = Map::new();
    record.insert("url".into(), Value::from(request.url.as_str()));
    record.insert("method".into(), Value::from(request.method.as_str()));
    record.insert(
        "headers".into(),
        Value::Array(
            request
                .headers
                .iter()
                .map(|(k, v)| Value::Array(vec![Value::from(k.as_str()), Value::from(v.as_str())]))
                .collect(),
        ),
    );
    record.insert("body".into(), opt_str_value(request.body.as_deref()));
    record.insert("profile".into(), opt_str_value(request.profile.as_deref()));
    record.insert("path".into(), opt_str_value(request.path.as_deref()));
    record.insert("endpoint".into(), Value::Bool(request.endpoint));
    Value::Object(record)
}

fn opt_str_value(s: Option<&str>) -> Value {
    s.map_or(Value::Null, Value::from)
}

/// The inverse. Headers come back in journal order, as the pairs that keep a request
/// hashable. Returns None for a record that is absent or empty, as Python's `if not record`
/// does. A record that is present but not an object, or has no url, is ignored with a
/// warning: Python would raise there, and a silent plain GET would be the wrong request.
pub fn request_from_value(record: Option<&Value>) -> Option<PageRequest> {
    let record = record?;
    if !truthy(record) {
        return None;
    }
    let Some(object) = record.as_object() else {
        warn!("frontier journal: ignoring a request record that is not an object");
        return None;
    };
    let Some(url) = object.get("url") else {
        warn!("frontier journal: ignoring a request record with no url");
        return None;
    };
    let headers = match object.get("headers") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item.as_array().map(Vec::as_slice) {
                Some([k, v]) => Some((py_str(k), py_str(v))),
                _ => {
                    warn!("frontier journal: ignoring a request header that is not a pair");
                    None
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    let method = match object.get("method") {
        Some(m) if truthy(m) => py_str(m),
        _ => "GET".to_string(),
    };
    Some(PageRequest {
        url: py_str(url),
        method,
        headers,
        body: object.get("body").filter(|v| !v.is_null()).map(py_str),
        profile: object.get("profile").filter(|v| !v.is_null()).map(py_str),
        path: object.get("path").filter(|v| !v.is_null()).map(py_str),
        endpoint: truthy_opt(object.get("endpoint")),
    })
}

/// `int(record.get("depth") or 0)`, as the frontier reads a restored record's depth.
pub fn restored_depth(record: &Map<String, Value>) -> Result<i64, String> {
    match record.get("depth") {
        Some(v) if truthy(v) => py_int_of(v),
        _ => Ok(0),
    }
}
