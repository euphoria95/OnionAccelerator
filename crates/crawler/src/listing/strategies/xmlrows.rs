//! Listings that arrive as XML: WebDAV's PROPFIND and S3-compatible bucket listings.
//! crawler/listing/strategies/xmlrows.py.
//!
//! Namespace prefixes are matched loosely (`D:response`, `d:response` and `response` are
//! the same element), because which prefix a server picks is arbitrary.

use super::{ExtractContext, ExtractResult, RawEntry, ReadResult};
use crate::listing::dom::XEl;
use crate::listing::page::Page;
use crate::pyval::{opt_str, py_str, truthy_opt};
use log::debug;
use pycompat::{py_isdigit, py_strip, unquote};
use serde_json::{Map, Value};

fn text(node: &XEl, name: Option<&str>) -> String {
    match name {
        Some(n) if !n.is_empty() => node.find_one(n).map(XEl::text_stripped).unwrap_or_default(),
        _ => String::new(),
    }
}

fn basename(value: &str) -> String {
    let trimmed = value.trim_end_matches('/');
    unquote(trimmed.rsplit('/').next().unwrap_or(""))
}

fn as_int(value: &str) -> Option<i64> {
    let v = py_strip(value);
    if py_isdigit(v) {
        v.parse().ok()
    } else {
        None
    }
}

pub fn read(page: &Page, spec: &Map<String, Value>, _ctx: &ExtractContext) -> ReadResult {
    let soup = page.xml();
    let row_name = opt_str(spec, "rows").unwrap_or_else(|| "response".into());
    let name_tag = opt_str(spec, "name");
    let href_tag = opt_str(spec, "href");
    let size_tag = opt_str(spec, "size");
    let date_tag = opt_str(spec, "date");
    let dir_when = opt_str(spec, "dir_when");
    let path_is_name = truthy_opt(spec.get("path_is_name"));

    let mut entries = Vec::new();
    for row in soup.find_all(&row_name) {
        let href = href_tag.as_deref().map(|t| text(row, Some(t)));
        let raw_name = name_tag.as_deref().map(|t| text(row, Some(t)));
        let raw_name = raw_name.filter(|n| !n.is_empty());
        let name = match &raw_name {
            Some(n) => n.clone(),
            None => basename(href.as_deref().unwrap_or("")),
        };
        if name.is_empty() {
            continue;
        }
        let is_dir = dir_when.as_deref().map(|d| row.find_one(d).is_some());
        entries.push(RawEntry {
            name: basename(&name),
            is_dir,
            path: if path_is_name {
                raw_name.clone().or_else(|| href.clone())
            } else {
                None
            },
            href,
            size_bytes: size_tag
                .as_deref()
                .and_then(|t| as_int(&text(row, Some(t)))),
            mtime_text: date_tag.as_deref().map(|t| text(row, Some(t))),
        });
    }

    // A bucket listing keeps its "directories" in a separate element entirely.
    if let Some(dir_rows) = opt_str(spec, "dir_rows") {
        let dir_name_tag = opt_str(spec, "dir_name").unwrap_or_else(|| "prefix".into());
        for row in soup.find_all(&dir_rows) {
            let value = text(row, Some(&dir_name_tag));
            if value.is_empty() {
                continue;
            }
            entries.push(RawEntry {
                name: basename(value.trim_end_matches('/')),
                is_dir: Some(true),
                path: path_is_name.then(|| value.clone()),
                href: (!path_is_name).then(|| value.clone()),
                ..RawEntry::default()
            });
        }
    }

    let cursor = spec
        .get("cursor_field")
        .filter(|v| crate::pyval::truthy(v))
        .map(|f| text(soup, Some(&py_str(f))));
    let more = spec
        .get("more_field")
        .filter(|v| crate::pyval::truthy(v))
        .map(|f| text(soup, Some(&py_str(f))))
        .unwrap_or_default();
    debug!(
        "xml url={} rows={} cursor={}",
        page.url,
        entries.len(),
        cursor
            .as_deref()
            .map(pycompat::py_repr)
            .unwrap_or_else(|| "None".into())
    );
    let cursor = cursor.filter(|c| !c.is_empty());
    Ok(ExtractResult {
        is_index: !entries.is_empty() || soup.find_one(&row_name).is_some(),
        entries,
        confidence: 1.0,
        generator: Some("xml".into()),
        has_more: py_strip(&more).to_lowercase() == "true" || cursor.is_some(),
        cursor,
        ..ExtractResult::default()
    })
}
