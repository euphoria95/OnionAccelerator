//! Scoring a path: rule packs as data, the operator's scope.toml, and explainable hits.
//! index/rules.py.
//!
//! A rule is a regular expression, a score from 1 to 100, and a reason. A hit stores the
//! rule that fired, the reason, and the span of the path it matched, so a score of 80 can be
//! read back as "these three characters, because this".
//!
//! The patterns are Python's: they are parsed by [`pyre`], which accepts exactly what
//! `re.compile` accepts, and run as the translation of that parse in fancy-regex. Paths are
//! written by the server being investigated, so matching is defended: a regex with a nested
//! unbounded repeat is refused at load, and only the last [`MAX_MATCH`] characters of a path
//! are matched.

mod pycase;
/// Python's regex dialect: the parser, the translation to fancy-regex, and the guard.
pub mod pyre;

use crate::store::Index;
use log::{info, warn};
use pycompat::{py_os_error, py_repr};
use rusqlite::params;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

include!(concat!(env!("OUT_DIR"), "/builtin_packs.rs"));

/// Only this many characters at the end of a path are matched.
pub const MAX_MATCH: usize = 1024;
const MIN_SCORE: i64 = 1;
const MAX_SCORE: i64 = 100;

/// What a scope term scores unless `[scope.scores]` says otherwise: your own name in a path
/// is the strongest signal, a supplier's the weakest of the named ones.
const SCOPE_KINDS: [(&str, &str, i64); 4] = [
    ("organisations", "organisation", 70),
    ("domains", "domain", 70),
    ("suppliers", "supplier", 50),
    ("regexes", "regex", 60),
];

/// A rule pack or scope file that cannot be used, with the file and the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleError(pub String);

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RuleError {}

/// `start` and `end` are offsets into the whole path in characters, as Python counts them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleHit {
    pub rule: String,
    pub score: i64,
    pub reason: String,
    pub start: usize,
    pub end: usize,
}

/// What a rule's regex is matched against: the whole path, or only its last component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    Path,
    Name,
}

pub struct Rule {
    pub id: String,
    pub score: i64,
    pub reason: String,
    pub on: On,
    pub pattern: String,
    pub positive: Vec<String>,
    pub negative: Vec<String>,
    regex: fancy_regex::Regex,
    /// See [`pyre::sieve`].
    sieve: String,
    /// Set after the first match the engine could not finish, so the warning says it once.
    warned: AtomicBool,
}

impl Rule {
    /// The hit for `path`, or None. `start`/`end` are offsets into the whole path.
    pub fn match_path(&self, path: &str) -> Option<RuleHit> {
        let (start, mut offset) = tail(path);
        let mut text = &path[start..];
        if self.on == On::Name {
            let name = last_component(text);
            offset += text[..text.len() - name.len()].chars().count();
            text = name;
        }
        let found = match self.regex.find(text) {
            Ok(found) => found?,
            Err(e) => {
                // The engine gave up where Python would only have taken longer. That is not a
                // "no hit" to report quietly, so say so, once for each rule.
                if !self.warned.swap(true, Ordering::Relaxed) {
                    warn!(
                        "rule {} gave up matching ({e}); paths it could not finish are not \
                         scored by it",
                        self.id
                    );
                }
                return None;
            }
        };
        let start = offset + text[..found.start()].chars().count();
        let end = offset + text[..found.end()].chars().count();
        Some(RuleHit {
            rule: self.id.clone(),
            score: self.score,
            reason: self.reason.clone(),
            start,
            end,
        })
    }

    pub fn search(&self, path: &str) -> bool {
        self.match_path(path).is_some()
    }
}

/// The byte offset where the matched tail of `path` starts, and its length in characters
/// before it: the path's last `MAX_MATCH` characters.
fn tail(path: &str) -> (usize, usize) {
    let n = path.chars().count();
    if n <= MAX_MATCH {
        return (0, 0);
    }
    let skip = n - MAX_MATCH;
    let byte = path.char_indices().nth(skip).map_or(0, |(b, _)| b);
    (byte, skip)
}

fn last_component(text: &str) -> &str {
    text.rfind('/').map_or(text, |slash| &text[slash + 1..])
}

/// The sieves of the rules that read the same text, tried together in one pass.
struct Sieve {
    /// None if the patterns are too large to join: then every rule is tried.
    set: Option<regex::RegexSet>,
    /// Which rule each pattern of `set` belongs to.
    rules: Vec<usize>,
}

impl Sieve {
    fn new(rules: &[Rule], on: On) -> Sieve {
        let (indices, patterns): (Vec<usize>, Vec<&str>) = rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.on == on)
            .map(|(i, r)| (i, r.sieve.as_str()))
            .unzip();
        Sieve {
            set: regex::RegexSet::new(patterns).ok(),
            rules: indices,
        }
    }

    /// Add the rules that may match `text`.
    fn candidates(&self, text: &str, out: &mut Vec<usize>) {
        match &self.set {
            Some(set) => out.extend(set.matches(text).iter().map(|i| self.rules[i])),
            None => out.extend(&self.rules),
        }
    }
}

pub struct RuleSet {
    rules: Vec<Rule>,
    path_sieve: Sieve,
    name_sieve: Sieve,
}

impl RuleSet {
    pub fn new(rules: Vec<Rule>) -> RuleSet {
        RuleSet {
            path_sieve: Sieve::new(&rules, On::Path),
            name_sieve: Sieve::new(&rules, On::Name),
            rules,
        }
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every rule that fires on `path`, best first, ties by rule id.
    pub fn score_path(&self, path: &str) -> Vec<RuleHit> {
        let text = &path[tail(path).0..];
        let mut candidates = Vec::new();
        self.path_sieve.candidates(text, &mut candidates);
        self.name_sieve
            .candidates(last_component(text), &mut candidates);
        let mut hits: Vec<RuleHit> = candidates
            .into_iter()
            .filter_map(|i| self.rules[i].match_path(path))
            .collect();
        hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.rule.cmp(&b.rule)));
        hits
    }
}

/// A pattern compiled as the rules compile theirs, for the parity driver and for tools that
/// check a regex by itself. Its error is the rule's message without the rule.
pub fn compile_pattern(pattern: &str) -> Result<fancy_regex::Regex, String> {
    let parsed = pyre::parse(pattern)?;
    fancy_regex::Regex::new(&pyre::translate(&parsed)).map_err(|e| engine_message(&e.to_string()))
}

/// The regex engine's own message, except for its size limit. Python compiles a repeat such
/// as `x{4294967294}` without complaint; the engine cannot build it, and says only that it
/// failed to build an automaton. Say what it is instead.
fn engine_message(message: &str) -> String {
    if message.contains("error building NFA") {
        "the pattern is too large for the regex engine: a repeat count is too big".to_string()
    } else {
        message.to_string()
    }
}

/// The rule's regex, parsed as Python would and translated for fancy-regex, after the two
/// checks Python's loader never made: the nested-repeat guard.
fn compile(id: &str, pattern: &str) -> Result<(fancy_regex::Regex, String), RuleError> {
    let bad = |e: &str| RuleError(format!("rule {id}: bad regex {}: {e}", py_repr(pattern)));
    let parsed = pyre::parse(pattern).map_err(|e| bad(&e))?;
    if let Some(problem) = pyre::backtracking_risk(&parsed.root) {
        return Err(RuleError(format!(
            "rule {id}: regex {} may backtrack catastrophically ({problem}); rewrite it without \
             nested unbounded repeats",
            py_repr(pattern)
        )));
    }
    let regex = fancy_regex::Regex::new(&pyre::translate(&parsed))
        .map_err(|e| bad(&engine_message(&e.to_string())))?;
    Ok((regex, pyre::sieve(&parsed)))
}

// ----------------------------------------------------------------------- TOML values

/// Python's `bool(value)` for a TOML value.
fn truthy(v: &toml::Value) -> bool {
    match v {
        toml::Value::String(s) => !s.is_empty(),
        toml::Value::Integer(i) => *i != 0,
        toml::Value::Float(f) => *f != 0.0,
        toml::Value::Boolean(b) => *b,
        toml::Value::Array(a) => !a.is_empty(),
        toml::Value::Table(t) => !t.is_empty(),
        toml::Value::Datetime(_) => true,
    }
}

/// Python's `repr()` of what tomllib would have produced for the value.
fn py_repr_value(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => py_repr(s),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) if f.is_nan() => "nan".into(),
        toml::Value::Float(f) if f.is_infinite() => if *f > 0.0 { "inf" } else { "-inf" }.into(),
        toml::Value::Float(f) => rvtree::pyjson::py_float(*f),
        toml::Value::Boolean(b) => if *b { "True" } else { "False" }.into(),
        toml::Value::Datetime(d) => py_repr(&d.to_string()),
        toml::Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", inner.join(", "))
        }
        toml::Value::Table(t) => {
            let inner: Vec<String> = t
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr_value(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Python's `str()`: a string is itself, anything else is its repr.
fn py_str(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => py_repr_value(other),
    }
}

fn score_of(value: &toml::Value, where_: &str) -> Result<i64, RuleError> {
    match value {
        toml::Value::Integer(i) if (MIN_SCORE..=MAX_SCORE).contains(i) => Ok(*i),
        other => Err(RuleError(format!(
            "{where_}: score must be an integer from {MIN_SCORE} to {MAX_SCORE}, got {}",
            py_repr_value(other)
        ))),
    }
}

/// `tuple(table.get("positive", ()))`: a list's items, a string's characters.
fn examples(v: Option<&toml::Value>, where_: &str, key: &str) -> Result<Vec<String>, RuleError> {
    match v {
        None => Ok(Vec::new()),
        Some(toml::Value::Array(items)) => Ok(items.iter().map(py_str).collect()),
        Some(toml::Value::String(s)) => Ok(s.chars().map(|c| c.to_string()).collect()),
        Some(_) => Err(RuleError(format!(
            "{where_}: {key} must be a list of strings"
        ))),
    }
}

fn read_toml(path: &str) -> Result<toml::Table, RuleError> {
    let bytes = fs::read(path).map_err(|e| {
        RuleError(format!(
            "{path}: cannot be read: {}: {}",
            py_os_error(&e),
            py_repr(path)
        ))
    })?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| RuleError(format!("{path}: not valid TOML: {e}")))?;
    parse_toml(text, path)
}

fn parse_toml(text: &str, path: &str) -> Result<toml::Table, RuleError> {
    text.parse::<toml::Table>()
        .map_err(|e| RuleError(format!("{path}: not valid TOML: {}", e.message())))
}

fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

// ----------------------------------------------------------------------- rules from tables

const RULE_KEYS: [&str; 7] = [
    "id", "score", "regex", "reason", "on", "positive", "negative",
];

fn rule_from_table(table: &toml::Table, where_: &str, prefix: &str) -> Result<Rule, RuleError> {
    let missing: Vec<&str> = ["id", "score", "regex", "reason"]
        .into_iter()
        .filter(|k| !table.contains_key(*k))
        .collect();
    if !missing.is_empty() {
        return Err(RuleError(format!(
            "{where_}: a rule needs {}",
            missing.join(", ")
        )));
    }
    let mut unknown: Vec<&str> = table
        .keys()
        .map(String::as_str)
        .filter(|k| !RULE_KEYS.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(RuleError(format!(
            "{where_}: unknown rule key(s) {}",
            unknown.join(", ")
        )));
    }
    let on = match table.get("on") {
        None => On::Path,
        Some(toml::Value::String(s)) if s == "path" => On::Path,
        Some(toml::Value::String(s)) if s == "name" => On::Name,
        Some(other) => {
            return Err(RuleError(format!(
                "{where_}: 'on' must be \"path\" or \"name\", got {}",
                py_repr_value(other)
            )))
        }
    };
    let id_value = &table["id"];
    let id = py_str(id_value);
    let score = score_of(&table["score"], &format!("{where_} ({id})"))?;
    let reason = py_str(&table["reason"]);
    let pattern = py_str(&table["regex"]);
    let positive = examples(table.get("positive"), where_, "positive")?;
    let negative = examples(table.get("negative"), where_, "negative")?;
    let full_id = format!("{prefix}{id}");
    let (regex, sieve) = compile(&full_id, &pattern)?;
    Ok(Rule {
        id: full_id,
        score,
        reason,
        on,
        pattern,
        positive,
        negative,
        regex,
        sieve,
        warned: AtomicBool::new(false),
    })
}

/// The rules of one pack's text. The pack's name prefixes its rule ids.
fn pack_rules(file: &str, data: &toml::Table) -> Result<Vec<Rule>, RuleError> {
    let name = match data.get("pack") {
        None => None,
        Some(pack) if !truthy(pack) => None,
        Some(toml::Value::Table(t)) => t.get("name").filter(|v| truthy(v)).map(py_str),
        Some(_) => return Err(RuleError(format!("{file}: [pack] must be a table"))),
    };
    let name = name.unwrap_or_else(|| file.strip_suffix(".toml").unwrap_or(file).to_string());
    let prefix = format!("{name}:");
    let tables = match data.get("rule") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => items
            .iter()
            .map(|t| match t {
                toml::Value::Table(t) => Ok(t),
                _ => Err(RuleError(format!("{file}: each [[rule]] must be a table"))),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(RuleError(format!(
                "{file}: rule must be a list of [[rule]] tables"
            )))
        }
    };
    tables
        .into_iter()
        .map(|t| rule_from_table(t, file, &prefix))
        .collect()
}

/// The operator's scope.toml as rules: literals for terms, regexes where asked for.
pub fn load_scope(path: &str) -> Result<Vec<Rule>, RuleError> {
    if !Path::new(path).is_file() {
        return Err(RuleError(format!("scope file {path} does not exist")));
    }
    let data = read_toml(path)?;
    let where_ = basename(path);
    let scope = match data.get("scope") {
        None => toml::Table::new(),
        Some(toml::Value::Table(t)) => t.clone(),
        Some(_) => return Err(RuleError(format!("{where_}: [scope] must be a table"))),
    };
    let scores = match scope.get("scores") {
        Some(toml::Value::Table(t)) => t.clone(),
        _ => toml::Table::new(),
    };
    let mut known: Vec<&str> = SCOPE_KINDS.iter().map(|(k, _, _)| *k).collect();
    known.push("scores");
    known.sort_unstable();
    if let Some(key) = scope.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(RuleError(format!(
            "{where_}: unknown [scope] key {}; expected one of {}",
            py_repr(key),
            known.join(", ")
        )));
    }
    let kinds: Vec<&str> = SCOPE_KINDS.iter().map(|(k, _, _)| *k).collect();
    if let Some(key) = scores.keys().find(|k| !kinds.contains(&k.as_str())) {
        let mut sorted = kinds.clone();
        sorted.sort_unstable();
        return Err(RuleError(format!(
            "{where_}: [scope.scores] has no {}; expected one of {}",
            py_repr(key),
            sorted.join(", ")
        )));
    }
    let mut rules = Vec::new();
    for (key, label, default) in SCOPE_KINDS {
        let terms: Vec<String> = match scope.get(key) {
            None => Vec::new(),
            Some(toml::Value::Array(items)) => {
                let strings: Option<Vec<String>> = items
                    .iter()
                    .map(|t| match t {
                        toml::Value::String(s) if !s.is_empty() => Some(s.clone()),
                        _ => None,
                    })
                    .collect();
                strings.ok_or_else(|| {
                    RuleError(format!(
                        "{where_}: [scope] {key} must be a list of non-empty strings"
                    ))
                })?
            }
            Some(_) => {
                return Err(RuleError(format!(
                    "{where_}: [scope] {key} must be a list of non-empty strings"
                )))
            }
        };
        let score_value = scores
            .get(key)
            .cloned()
            .unwrap_or(toml::Value::Integer(default));
        let score = score_of(&score_value, &format!("{where_} [scope.scores] {key}"))?;
        let literal = key != "regexes";
        for term in terms {
            let pattern = if literal {
                format!("(?i){}", re_escape(&term))
            } else {
                term.clone()
            };
            let reason = if literal {
                format!("matches your scope: {label} '{term}'")
            } else {
                format!("matches your scope regex {}", py_repr(&term))
            };
            let id = format!("scope:{label}:{term}");
            let (regex, sieve) = compile(&id, &pattern)?;
            rules.push(Rule {
                id,
                score,
                reason,
                on: On::Path,
                pattern,
                positive: Vec::new(),
                negative: Vec::new(),
                regex,
                sieve,
                warned: AtomicBool::new(false),
            });
        }
    }
    if let Some(toml::Value::Array(tables)) = data.get("rule") {
        for t in tables {
            match t {
                toml::Value::Table(t) => rules.push(rule_from_table(t, where_, "")?),
                _ => {
                    return Err(RuleError(format!(
                        "{where_}: each [[rule]] must be a table"
                    )))
                }
            }
        }
    }
    Ok(rules)
}

/// Python's `re.escape`: the characters the regex syntax gives a meaning to, and the
/// whitespace that verbose mode would drop. Nothing else is escaped.
fn re_escape(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for c in term.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\u{b}\u{c}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The built-in packs, any extra pack directories, and the operator's scope file.
pub fn load_rules(scope_path: Option<&str>, pack_dirs: &[String]) -> Result<RuleSet, RuleError> {
    let mut by_id: BTreeMap<String, Rule> = BTreeMap::new();
    for (file, text) in BUILTIN_PACKS {
        let data = parse_toml(text, file)?;
        for rule in pack_rules(file, &data)? {
            by_id.insert(rule.id.clone(), rule);
        }
    }
    for dir in pack_dirs {
        if !Path::new(dir).is_dir() {
            return Err(RuleError(format!(
                "rule pack directory {dir} does not exist"
            )));
        }
        let listing = fs::read_dir(dir)
            .map_err(|e| RuleError(format!("{dir}: cannot be listed: {}", py_os_error(&e))))?;
        let mut names: Vec<String> = listing
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.') && !n.starts_with('_') && n.ends_with(".toml"))
            .collect();
        names.sort();
        for name in names {
            let path = Path::new(dir).join(&name);
            let path = path.to_string_lossy().into_owned();
            let data = read_toml(&path)?;
            for rule in pack_rules(&name, &data)? {
                if by_id.contains_key(&rule.id) {
                    info!("rule {} from {dir} overrides an earlier one", rule.id);
                }
                by_id.insert(rule.id.clone(), rule);
            }
        }
    }
    if let Some(scope) = scope_path.filter(|s| !s.is_empty()) {
        for rule in load_scope(scope)? {
            by_id.insert(rule.id.clone(), rule);
        }
    }
    Ok(RuleSet::new(by_id.into_values().collect()))
}

// ----------------------------------------------------------------------- re-scoring

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RescoreCounts {
    pub entries: u64,
    pub hits: u64,
}

/// Entries read per batch: the ids are walked in ranges, so a million entries are never all
/// in memory at once.
const RESCORE_BATCH: i64 = 20_000;

/// Replace every hit with what `rules` says now. Terms withdrawn lose their hits.
pub fn rescore(ix: &Index, rules: &RuleSet) -> rusqlite::Result<RescoreCounts> {
    rescore_batched(ix, rules, RESCORE_BATCH)
}

/// `rescore`, reading `batch` entries at a time. The default is `RESCORE_BATCH`; a smaller
/// batch lets a test cross many id-range boundaries without scoring tens of thousands of paths.
pub fn rescore_batched(ix: &Index, rules: &RuleSet, batch: i64) -> rusqlite::Result<RescoreCounts> {
    ix.begin()?;
    let result = rescore_in_transaction(ix, rules, batch.max(1));
    match result {
        Ok(counts) => {
            ix.commit()?;
            Ok(counts)
        }
        Err(e) => {
            if !ix.conn.is_autocommit() {
                let _ = ix.conn.execute_batch("ROLLBACK");
            }
            Err(e)
        }
    }
}

fn rescore_in_transaction(
    ix: &Index,
    rules: &RuleSet,
    batch: i64,
) -> rusqlite::Result<RescoreCounts> {
    let conn = &ix.conn;
    let mut counts = RescoreCounts::default();
    conn.execute("DELETE FROM hits", [])?;
    let mut last: i64 = 0;
    loop {
        let rows: Vec<(i64, String)> = {
            let mut stmt = conn
                .prepare_cached("SELECT id, path FROM entries WHERE id > ? ORDER BY id LIMIT ?")?;
            let rows = stmt.query_map(params![last, batch], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let Some(&(last_id, _)) = rows.last() else {
            break;
        };
        let mut stmt = conn.prepare_cached(
            "INSERT OR REPLACE INTO hits(entry_id, rule, score, reason, span_start, span_end) \
             VALUES (?,?,?,?,?,?)",
        )?;
        for (entry_id, path) in &rows {
            counts.entries += 1;
            for hit in rules.score_path(path) {
                stmt.execute(params![
                    entry_id,
                    hit.rule,
                    hit.score,
                    hit.reason,
                    hit.start as i64,
                    hit.end as i64
                ])?;
                counts.hits += 1;
            }
        }
        last = last_id;
    }
    Ok(counts)
}
