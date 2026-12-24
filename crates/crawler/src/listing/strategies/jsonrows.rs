//! Listings that arrive as JSON: nginx's `autoindex_format json`, Caddy's browse, and
//! every file-manager API. crawler/listing/strategies/jsonrows.py.
//!
//! A body that is not a listing reads as no entries and `is_index = false`, never as an
//! empty directory: empty is a fact the crawler would record and move on from.

use super::{ExtractContext, ExtractResult, RawEntry, ReadResult};
use crate::listing::page::Page;
use crate::pyval::{opt_str, py_str, truthy};
use log::debug;
use pycompat::{py_isdigit, py_strip};
use serde_json::{Map, Value};

const NAME_KEYS: &[&str] = &["name", "Name", "filename"];
const SIZE_KEYS: &[&str] = &["size", "Size", "bytes"];
const DATE_KEYS: &[&str] = &["mtime", "ModTime", "modified", "mod_time"];
const TYPE_KEYS: &[&str] = &["type", "Type", "mime"];
const DIR_FLAG_KEYS: &[&str] = &["is_dir", "isDir", "IsDir", "dir", "directory"];
const DIR_TYPES: &[&str] = &["directory", "dir", "folder"];

/// Follow a dotted key path. An empty path is the document itself.
pub fn dig<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(data);
    }
    let mut current = data;
    for key in path.split('.') {
        current = current.as_object()?.get(key)?;
    }
    Some(current)
}

fn first<'a>(row: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter(|k| !k.is_empty())
        .find_map(|k| row.get(*k))
}

fn keys_or<'a>(chosen: &'a Option<String>, defaults: &'a [&'a str]) -> Vec<&'a str> {
    match chosen {
        Some(k) => vec![k.as_str()],
        None => defaults.to_vec(),
    }
}

fn is_dir(
    row: &Map<String, Value>,
    dir_field: Option<&str>,
    dir_value: Option<&Value>,
    type_field: Option<&str>,
) -> Option<bool> {
    if let Some(field) = dir_field {
        let value = row.get(field).unwrap_or(&Value::Null);
        if let Some(want) = dir_value.filter(|v| !v.is_null()) {
            return Some(py_str(value).to_lowercase() == py_str(want).to_lowercase());
        }
        return Some(truthy(value));
    }
    for key in DIR_FLAG_KEYS {
        if let Some(Value::Bool(b)) = row.get(*key) {
            return Some(*b);
        }
    }
    let kind_keys: Vec<&str> = match type_field {
        Some(t) => vec![t],
        None => TYPE_KEYS.to_vec(),
    };
    first(row, &kind_keys)
        .filter(|v| !v.is_null())
        .map(|k| DIR_TYPES.contains(&py_str(k).to_lowercase().as_str()))
}

fn as_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Bool(_) | Value::Null => None,
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) if py_isdigit(py_strip(s)) => py_strip(s).parse().ok(),
        _ => None,
    }
}

fn maybe_str(value: Option<&Value>) -> Option<String> {
    value.filter(|v| !v.is_null()).map(py_str)
}

pub fn read(page: &Page, spec: &Map<String, Value>, _ctx: &ExtractContext) -> ReadResult {
    let Some(data) = page.json() else {
        debug!("json url={} body is not JSON", page.url);
        return Ok(ExtractResult::not_a_listing());
    };
    let rows_path = opt_str(spec, "rows").unwrap_or_default();
    let Some(Value::Array(rows)) = dig(data, &rows_path) else {
        debug!(
            "json url={} no row array at {}",
            page.url,
            if rows_path.is_empty() {
                "'<root>'".to_string()
            } else {
                pycompat::py_repr(&rows_path)
            }
        );
        return Ok(ExtractResult::not_a_listing());
    };
    let name_key = opt_str(spec, "name");
    let size_key = opt_str(spec, "size");
    let date_key = opt_str(spec, "date");
    let path_key = opt_str(spec, "path");
    let href_key = opt_str(spec, "href");
    let dir_field = opt_str(spec, "dir_field");
    let dir_value = spec.get("dir_value");
    let type_field = opt_str(spec, "type_field");

    let mut entries = Vec::new();
    for row in rows {
        let Value::Object(row) = row else { continue };
        let name_value = first(row, &keys_or(&name_key, NAME_KEYS)).filter(|v| truthy(v));
        let name = py_strip(&name_value.map(py_str).unwrap_or_default()).to_string();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        entries.push(RawEntry {
            name: name.trim_end_matches('/').to_string(),
            is_dir: is_dir(row, dir_field.as_deref(), dir_value, type_field.as_deref()),
            href: href_key.as_deref().and_then(|k| maybe_str(row.get(k))),
            path: path_key.as_deref().and_then(|k| maybe_str(row.get(k))),
            size_bytes: as_int(first(row, &keys_or(&size_key, SIZE_KEYS))),
            mtime_text: maybe_str(first(row, &keys_or(&date_key, DATE_KEYS))),
        });
    }
    let cursor = opt_str(spec, "cursor_field").and_then(|f| maybe_str(dig(data, &f)));
    let more = opt_str(spec, "more_field").is_some_and(|f| dig(data, &f).is_some_and(truthy));
    debug!(
        "json url={} rows={} cursor={}",
        page.url,
        entries.len(),
        cursor.as_deref().unwrap_or("None")
    );
    Ok(ExtractResult {
        entries,
        is_index: true,
        confidence: 1.0,
        generator: Some("json".into()),
        has_more: more || cursor.as_deref().is_some_and(|c| !c.is_empty()),
        cursor,
        ..ExtractResult::default()
    })
}
