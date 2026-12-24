//! The structural reader: every `<a href>`, filtered by where it points.
//! crawler/listing/strategies/anchors.py.
//!
//! The markup is ignored entirely. Every link on the page is filtered structurally:
//! a link that resolves above the page is navigation (`../`, `/`, every breadcrumb), a
//! link to the page itself carrying only a query is a sort control, and a link off-host
//! or with a non-http scheme is not part of this tree. What survives is the listing.

use super::{ExtractContext, ExtractResult, RawEntry, ReadResult};
use crate::config::{INDEX_CONFIDENCE_THRESHOLD, JUNK_LINK_TEXT};
use crate::listing::dom::{self, N};
use crate::listing::page::Page;
use crate::listing::rowtext::{parse_date, parse_size};
use crate::pyval::{py_float_of, py_str};
use crate::urlnorm::{basename, dir_url, is_parent_dir, is_same_dir, is_within, normalize_url};
use fancy_regex::Regex;
use log::debug;
use pycompat::{py_strip, unquote, urljoin, urlsplit, urlunsplit};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// Schemes that are never a directory entry.
const DEAD_SCHEMES: &[&str] = &["javascript", "mailto", "data", "tel", "ftp", "magnet"];

/// A file extension means "this is a file" even without a size column.
pub static HAS_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.[A-Za-z0-9]{1,8}$").unwrap());

pub fn has_extension(name: &str) -> bool {
    HAS_EXTENSION.is_match(name).unwrap_or(false)
}

/// `str.strip().lower().rstrip("/")`.
fn junk_key(text: &str) -> String {
    py_strip(text)
        .to_lowercase()
        .trim_end_matches('/')
        .to_string()
}

pub fn read(page: &Page, spec: &Map<String, Value>, ctx: &ExtractContext) -> ReadResult {
    let mut junk: HashSet<String> = JUNK_LINK_TEXT.iter().map(|s| s.to_string()).collect();
    if let Some(extra) = spec.get("junk_text").filter(|v| crate::pyval::truthy(v)) {
        let items: Vec<Value> = match extra {
            Value::Array(a) => a.clone(),
            Value::String(s) => s.chars().map(|c| Value::String(c.to_string())).collect(),
            other => vec![other.clone()],
        };
        for t in items {
            junk.insert(py_strip(&py_str(&t)).to_lowercase());
        }
    }
    let threshold = match spec.get("min_confidence") {
        Some(v) => py_float_of(v).map_err(|e| format!("ValueError: {e}"))?,
        None => INDEX_CONFIDENCE_THRESHOLD,
    };

    let soup = page.soup();
    let root = soup.tree.root();
    let base = effective_base(root, &page.url);
    let pagedir = page_dir(&page.url);

    let mut order: Vec<String> = Vec::new();
    let mut entries: HashMap<String, RawEntry> = HashMap::new();
    let mut total_links = 0usize;
    let mut sort_links = 0usize;
    let mut has_parent_link = false;

    for anchor in dom::find_all_with(root, "a", "href") {
        total_links += 1;
        let href = py_strip(dom::attr(anchor, "href").unwrap_or("")).to_string();
        let (verdict, url) = classify_href(&href, &base, &pagedir, ctx.allow_offsite);
        match verdict {
            Verdict::Sort => {
                sort_links += 1;
                continue;
            }
            Verdict::Parent => {
                has_parent_link = true;
                continue;
            }
            Verdict::Drop => continue,
            Verdict::Keep => {}
        }
        let Some(url) = url else { continue };
        let text = link_text(anchor);
        if junk.contains(&junk_key(&text)) {
            continue;
        }
        let row = row_text(anchor);
        // Icon + name links to one target: the last one wins, keeping the first's place.
        if !entries.contains_key(&url) {
            order.push(url.clone());
        }
        entries.insert(url.clone(), build(&url, &text, &row, anchor));
    }

    let title = title(root);
    let generator = generator(root);
    let confidence = score_index(
        title.as_deref(),
        entries.len(),
        total_links,
        sort_links,
        dom::find(root, "form").is_some(),
        generator.as_deref(),
        has_parent_link,
    );
    debug!(
        "anchors url={base} links={total_links} kept={} sort={sort_links} parent={} conf={confidence:.2} server={}",
        entries.len(),
        if has_parent_link { "True" } else { "False" },
        generator.as_deref().unwrap_or("None")
    );
    Ok(ExtractResult {
        entries: order
            .into_iter()
            .filter_map(|u| entries.remove(&u))
            .collect(),
        // A template that matched has already answered the question the threshold
        // guesses at; the confidence is still reported.
        is_index: ctx.trusted || confidence >= threshold,
        confidence,
        title,
        generator,
        base_url: Some(base),
        ..ExtractResult::default()
    })
}

/// How confident we are that this page is a directory index, in [0, 1]. This exists to
/// stop the crawler walking into an *application*.
pub fn score_index(
    title: Option<&str>,
    n_entries: usize,
    n_links: usize,
    n_sort_links: usize,
    has_form: bool,
    generator: Option<&str>,
    has_parent_link: bool,
) -> f64 {
    let mut score = 0.0;
    if let Some(t) = title {
        let t = py_strip(t).to_lowercase();
        if t.starts_with("index of") || t.starts_with("directory listing") {
            score += 0.5;
        }
    }
    if generator.is_some_and(|g| !g.is_empty()) {
        score += 0.2;
    }
    if n_sort_links > 0 {
        score += 0.3;
    }
    if has_parent_link {
        score += 0.3;
    }
    if n_entries >= 2 {
        score += 0.2;
    }
    if !has_form {
        score += 0.1;
    }
    if n_links > 0 && n_entries as f64 / n_links as f64 >= 0.6 {
        score += 0.2;
    }
    f64::min(score, 1.0)
}

// ---------------------------------------------------------------- href classification

/// The directory the *page itself* represents, as a URL ending in '/'.
pub fn page_dir(url: &str) -> String {
    let normalized = crate::urlnorm::norm(url);
    let parts = urlsplit(&normalized).unwrap_or_default();
    let path = if parts.path.ends_with('/') {
        parts.path.clone()
    } else {
        format!("{}/", parts.path)
    };
    urlunsplit(&parts.scheme, &parts.netloc, &path, "", "")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    Sort,
    Parent,
    Drop,
}

/// Decide what one href is. The URL comes back only with `Keep`.
pub fn classify_href(
    href: &str,
    base: &str,
    pagedir: &str,
    allow_offsite: bool,
) -> (Verdict, Option<String>) {
    if href.is_empty() || href.starts_with('#') {
        return (Verdict::Drop, None);
    }
    let first = href.split('/').next().unwrap_or("");
    let scheme = if first.contains(':') {
        href.split(':').next().unwrap_or("").to_lowercase()
    } else {
        String::new()
    };
    if DEAD_SCHEMES.contains(&scheme.as_str()) {
        return (Verdict::Drop, None);
    }
    let Ok(absolute) = urljoin(base, href).and_then(|j| normalize_url(&j)) else {
        return (Verdict::Drop, None);
    };
    let parts = urlsplit(&absolute).unwrap_or_default();
    if parts.scheme != "http" && parts.scheme != "https" {
        return (Verdict::Drop, None);
    }
    let base_parts = urlsplit(base).unwrap_or_default();
    // A link to this very page that differs only by its query string is a control.
    if parts.netloc == base_parts.netloc && parts.path == base_parts.path && !parts.query.is_empty()
    {
        return (Verdict::Sort, None);
    }
    if !allow_offsite && parts.netloc != base_parts.netloc {
        return (Verdict::Drop, None);
    }
    // The up-link, tested before the self-link rule: when the page is a directory served
    // without a trailing slash, `base` is already its parent.
    if is_parent_dir(&absolute, pagedir) {
        return (Verdict::Parent, None);
    }
    if is_same_dir(&absolute, pagedir) {
        return (Verdict::Drop, None);
    }
    if !is_within(base, &absolute) {
        return (Verdict::Drop, None);
    }
    (Verdict::Keep, Some(absolute))
}

/// Assemble one row, inferring the name, the kind, and any row metadata.
fn build(url: &str, text: &str, row: &str, anchor: N) -> RawEntry {
    let stripped = py_strip(text).trim_end_matches('/');
    let name = if stripped.is_empty() {
        basename(url).unwrap_or_else(|| url.to_string())
    } else {
        stripped.to_string()
    };
    let name = unquote(&name);
    let is_dir = looks_like_dir(url, text, row, anchor);
    RawEntry {
        name,
        is_dir: Some(is_dir),
        href: Some(url.to_string()),
        size_bytes: if is_dir { None } else { parse_size(row, text) },
        mtime_text: parse_date(row),
        path: None,
    }
}

/// Is this entry a directory? The trailing slash is authoritative when present.
fn looks_like_dir(url: &str, text: &str, row: &str, anchor: N) -> bool {
    if urlsplit(url).unwrap_or_default().path.ends_with('/') {
        return true;
    }
    if py_strip(text).ends_with('/') {
        return true;
    }
    if icon_says_dir(anchor) {
        return true;
    }
    let name = basename(url).unwrap_or_default();
    !has_extension(&name) && parse_size(row, text).is_none()
}

/// Apache-style `[DIR]` / folder-icon markers, wherever the template put them.
fn icon_says_dir(anchor: N) -> bool {
    let Some(row) = dom::find_parent(anchor, &["tr", "li"]).or_else(|| dom::parent(anchor)) else {
        return false;
    };
    for img in dom::find_all(row, "img").take(4) {
        let alt = py_strip(dom::attr(img, "alt").unwrap_or("")).to_uppercase();
        let src = dom::attr(img, "src").unwrap_or("").to_lowercase();
        if ["[DIR]", "[   ]", "DIR"].contains(&alt.as_str())
            || src.contains("folder")
            || src.contains("back.gif")
        {
            return alt == "[DIR]" || alt == "DIR" || src.contains("folder");
        }
    }
    let row_classes = if row.value().is_element() {
        dom::classes(row).join(" ")
    } else {
        String::new()
    };
    let classes = format!("{} {}", dom::classes(anchor).join(" "), row_classes).to_lowercase();
    classes.contains("dir") || classes.contains("folder")
}

// ---------------------------------------------------------------- text extraction

/// The anchor's visible text, or its title/alt if it renders as an icon only.
fn link_text(anchor: N) -> String {
    let text = dom::get_text(anchor, " ", true);
    if !text.is_empty() {
        return text;
    }
    for a in ["title", "aria-label"] {
        if let Some(v) = dom::attr(anchor, a).filter(|v| !v.is_empty()) {
            return py_strip(v).to_string();
        }
    }
    if let Some(img) = dom::find(anchor, "img") {
        if let Some(alt) = dom::attr(img, "alt").filter(|v| !v.is_empty()) {
            return py_strip(alt).to_string();
        }
    }
    String::new()
}

/// The listing row this anchor belongs to, as flat text. `<pre>` layouts have no
/// container, so their rows are the text siblings up to the next newline.
fn row_text(anchor: N) -> String {
    if let Some(container) = dom::find_parent(anchor, &["tr", "li"]) {
        return dom::get_text(container, " ", true);
    }
    let mut pieces: Vec<String> = Vec::new();
    for sibling in anchor.next_siblings() {
        if let Some(name) = dom::name(sibling) {
            if ["br", "a", "hr"].contains(&name) {
                break;
            }
            pieces.push(dom::get_text(sibling, " ", true));
            continue;
        }
        let Some(chunk) = dom::string_of(sibling) else {
            continue;
        };
        if let Some((line, _)) = chunk.split_once('\n') {
            pieces.push(line.to_string());
            break;
        }
        pieces.push(chunk.to_string());
    }
    let joined: Vec<&str> = pieces
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .collect();
    py_strip(&joined.join(" ")).to_string()
}

/// The page's title, preferring <h1> because templates often only set that one.
pub fn title(root: N) -> Option<String> {
    for tag in ["h1", "title"] {
        if let Some(node) = dom::find(root, tag) {
            let text = dom::get_text(node, " ", true);
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// The server signature an autoindex footer leaves behind, if any.
pub fn generator(root: N) -> Option<String> {
    let address = dom::find(root, "address")?;
    let text = dom::get_text(address, " ", true);
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(200).collect())
}

/// The URL relative hrefs resolve against: `<base href>` if present, else the page,
/// normalised to a directory.
fn effective_base(root: N, base_url: &str) -> String {
    if let Some(tag) = dom::find_all_with(root, "base", "href").next() {
        let href = dom::attr(tag, "href").unwrap_or("");
        if let Ok(d) = urljoin(base_url, href).and_then(|j| dir_url(&j)) {
            return d;
        }
    }
    let normalized = crate::urlnorm::norm(base_url);
    if urlsplit(&normalized)
        .unwrap_or_default()
        .path
        .ends_with('/')
    {
        return normalized;
    }
    dir_url(&normalized).unwrap_or(normalized)
}
