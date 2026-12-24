//! The target's own index, read instead of crawled: crawler/listing/strategies/manifest.py.
//!
//! Leak sites publish `tree -f`, `find`, `ls -lR` and sitemap dumps of themselves.
//! Reading one is one request where walking the same tree is thousands over Tor.
//! Directories are taken from the paths themselves: anything that is another entry's
//! parent is a directory. An *empty* directory is a leaf, and no dump format marks it.

use super::anchors::has_extension;
use super::{ExtractContext, ExtractResult, RawEntry, ReadResult};
use crate::listing::page::Page;
use crate::pyval::{opt_str, py_int_of, truthy};
use fancy_regex::Regex;
use log::{info, warn};
use pycompat::{py_rstrip, py_splitlines, py_strip, unquote, urlsplit};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

static TREE_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\s\u{2502}|`+\-\u{251c}\u{2514}\u{2500}]*").unwrap());
static TREE_SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[\s*([0-9.,]+[KMGTP]?)\s*\]\s+").unwrap());
static TREE_SUMMARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\d+ directories?(, \d+ files?)?$").unwrap());
static LS_HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\S.*):$").unwrap());
static LS_ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([-dlbcps])[rwxsStT-]{9}[.+]?\s+\d+\s+\S+\s+\S+\s+(\d+)\s+(\w{3}\s+\d{1,2}\s+(?:\d{2}:\d{2}|\d{4}))\s+(\S.*)$",
    )
    .unwrap()
});
static SITEMAP_LOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<loc>\s*([^<\s]+)\s*</loc>").unwrap());

pub const FORMATS: &[&str] = &["auto", "tree", "find", "ls", "sitemap"];

fn is_match(re: &Regex, s: &str) -> bool {
    re.is_match(s).unwrap_or(false)
}

pub fn read(page: &Page, spec: &Map<String, Value>, _ctx: &ExtractContext) -> ReadResult {
    let mut fmt = opt_str(spec, "format").unwrap_or_else(|| "auto".into());
    if !FORMATS.contains(&fmt.as_str()) {
        fmt = "auto".into();
    }
    if fmt == "auto" {
        fmt = detect_format(&page.body).into();
    }
    let strip = opt_str(spec, "strip_prefix").unwrap_or_default();
    let max_entries = match spec.get("max_entries").filter(|v| truthy(v)) {
        Some(v) => py_int_of(v).map_err(|e| format!("ValueError: {e}"))?,
        None => 500_000,
    };

    let mut sizes: HashMap<String, Option<i64>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (path, size) in parse(&page.body, &fmt, &strip) {
        let known = sizes.contains_key(&path);
        if !known {
            // Checked before the append, so the entry that reaches the cap is whole.
            if order.len() as i64 >= max_entries {
                warn!(
                    "manifest {}: stopping at max_entries={max_entries}",
                    page.url
                );
                break;
            }
            order.push(path.clone());
        }
        if size.is_some() || !known {
            sizes.insert(path, size);
        }
    }
    let parents = parents(&order);
    let entries: Vec<RawEntry> = order
        .iter()
        .map(|p| entry(p, parents.contains(p), sizes.get(p).copied().flatten()))
        .collect();
    info!(
        "manifest {}: {fmt} format, {} entries ({} directories)",
        page.url,
        entries.len(),
        parents.len()
    );
    Ok(ExtractResult {
        is_index: !entries.is_empty(),
        confidence: if entries.is_empty() { 0.0 } else { 1.0 },
        entries,
        generator: Some(format!("manifest:{fmt}")),
        // The dump *is* the whole subtree; queueing its directories would fetch every
        // one of them again.
        expandable: false,
        ..ExtractResult::default()
    })
}

/// One path as a row: a parent is a directory; a leaf with an extension is a file; a
/// leaf without one reads as an empty directory, its block size dropped.
fn entry(path: &str, is_parent: bool, size: Option<i64>) -> RawEntry {
    let name = path.rsplit('/').next().unwrap_or("").to_string();
    let base = RawEntry {
        name: name.clone(),
        path: Some(path.to_string()),
        ..RawEntry::default()
    };
    if is_parent {
        return RawEntry {
            is_dir: Some(true),
            ..base
        };
    }
    if has_extension(&name) {
        return RawEntry {
            is_dir: Some(false),
            size_bytes: size,
            ..base
        };
    }
    RawEntry {
        is_dir: Some(true),
        ..base
    }
}

/// Guess which shell produced this. Cheap: the first few hundred lines decide.
pub fn detect_format(body: &str) -> &'static str {
    let head: String = body.chars().take(20000).collect();
    if is_match(&SITEMAP_LOC, &head) {
        return "sitemap";
    }
    if [
        "\u{251c}\u{2500}\u{2500}",
        "\u{2514}\u{2500}\u{2500}",
        "|--",
        "`--",
    ]
    .iter()
    .any(|m| head.contains(m))
    {
        return "tree";
    }
    for line in py_splitlines(&head).into_iter().take(200) {
        if is_match(&LS_ENTRY, py_strip(line)) {
            return "ls";
        }
    }
    "find"
}

fn parse(body: &str, fmt: &str, strip: &str) -> Vec<(String, Option<i64>)> {
    match fmt {
        "sitemap" => parse_sitemap(body, strip),
        "ls" => parse_ls(body, strip),
        "tree" => parse_tree(body, strip),
        _ => parse_find(body, strip),
    }
}

fn parse_tree(body: &str, strip: &str) -> Vec<(String, Option<i64>)> {
    let mut out = Vec::new();
    for raw in py_splitlines(body) {
        let without = TREE_PREFIX.replace(raw, "");
        let mut line = py_strip(&without).to_string();
        if line.is_empty() || is_match(&TREE_SUMMARY, &line) {
            continue;
        }
        let mut size = None;
        if let Ok(Some(caps)) = TREE_SIZE.captures(&line) {
            size = human_bytes(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
            let end = caps.get(0).map(|m| m.end()).unwrap_or(0);
            line = py_strip(&line[end..]).to_string();
        }
        // Without -f, tree prints bare names: skipped rather than guessed at.
        if !line.contains('/') && !line.starts_with('.') {
            continue;
        }
        let path = clean(&line, strip);
        if !path.is_empty() {
            out.push((path, size));
        }
    }
    out
}

fn parse_find(body: &str, strip: &str) -> Vec<(String, Option<i64>)> {
    py_splitlines(body)
        .into_iter()
        .map(py_strip)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| clean(l, strip))
        .filter(|p| !p.is_empty())
        .map(|p| (p, None))
        .collect()
}

fn parse_ls(body: &str, strip: &str) -> Vec<(String, Option<i64>)> {
    let mut out = Vec::new();
    let mut current = String::new();
    for raw in py_splitlines(body) {
        let line = py_rstrip(raw);
        if py_strip(line).is_empty() {
            continue;
        }
        if let Ok(Some(header)) = LS_HEADER.captures(line) {
            current = clean(header.get(1).map(|m| m.as_str()).unwrap_or(""), strip);
            continue;
        }
        let Ok(Some(caps)) = LS_ENTRY.captures(py_strip(line)) else {
            continue;
        };
        let kind = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let size = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let name = caps.get(4).map(|m| m.as_str()).unwrap_or("");
        let name = py_strip(name.split(" -> ").next().unwrap_or("")).to_string();
        if name == "." || name == ".." {
            continue;
        }
        let joined = if current.is_empty() {
            name
        } else {
            format!("{current}/{name}")
        };
        let path = clean(&joined, strip);
        if !path.is_empty() {
            out.push((path, if kind == "d" { None } else { size.parse().ok() }));
        }
    }
    out
}

fn parse_sitemap(body: &str, strip: &str) -> Vec<(String, Option<i64>)> {
    SITEMAP_LOC
        .captures_iter(body)
        .flatten()
        .filter_map(|c| {
            let loc = c.get(1)?.as_str();
            let path = clean(&urlsplit(loc).map(|p| p.path).unwrap_or_default(), strip);
            (!path.is_empty()).then_some((path, None))
        })
        .collect()
}

/// One entry's path as a relative path with no decoration. `./` prefixes come off one
/// at a time, so a dotfile keeps its dot.
fn clean(path: &str, strip: &str) -> String {
    let mut path = unquote(py_strip(path).trim_matches('"'));
    if !strip.is_empty() && path.starts_with(strip) {
        path = path[strip.len()..].to_string();
    }
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_string();
    }
    let path = path.trim_start_matches('/').trim_end_matches('/');
    // `tree` names the root it was run in as a bare '.', which is the page itself.
    if path == "." {
        String::new()
    } else {
        path.to_string()
    }
}

/// Every path that some other path lives under. That is the directory set.
fn parents(paths: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for path in paths {
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            out.insert(parts[..i].join("/"));
        }
    }
    out
}

fn human_bytes(value: &str) -> Option<i64> {
    let value = py_strip(value).replace(',', "");
    let last = value.chars().last()?;
    let mult: Option<f64> = match last.to_ascii_uppercase() {
        'K' => Some(1024f64),
        'M' => Some(1024f64.powi(2)),
        'G' => Some(1024f64.powi(3)),
        'T' => Some(1024f64.powi(4)),
        'P' => Some(1024f64.powi(5)),
        _ => None,
    };
    match mult {
        Some(m) => value[..value.len() - last.len_utf8()]
            .parse::<f64>()
            .ok()
            .map(|v| (v * m) as i64),
        None => value.parse::<f64>().ok().map(|v| v as i64),
    }
}
