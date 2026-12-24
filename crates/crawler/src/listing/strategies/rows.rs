//! Rows located by CSS selector, for pages the structural reader cannot read.
//! crawler/listing/strategies/rows.py.

use super::anchors::{classify_href, page_dir, Verdict};
use super::{ExtractContext, ExtractResult, RawEntry, ReadResult};
use crate::config::JUNK_LINK_TEXT;
use crate::listing::dom::{self, N};
use crate::listing::page::Page;
use crate::listing::profile::NAV_HREF;
use crate::listing::rowtext::{parse_date, parse_size};
use crate::pyval::opt_str;
use crate::urlnorm::norm;
use log::debug;
use pycompat::{py_repr, py_strip, urljoin};
use scraper::Selector;
use serde_json::{Map, Value};
use std::collections::HashSet;

fn compile(spec: &Map<String, Value>, key: &str) -> Result<Option<Selector>, String> {
    opt_str(spec, key)
        .map(|css| dom::selector(&css))
        .transpose()
}

fn text(node: Option<N>) -> String {
    node.map(|n| dom::get_text(n, " ", true))
        .unwrap_or_default()
}

pub fn read(page: &Page, spec: &Map<String, Value>, ctx: &ExtractContext) -> ReadResult {
    let row_css = opt_str(spec, "row").unwrap_or_else(|| "tr".into());
    let row_selector = dom::selector(&row_css)?;
    let link_selector = compile(spec, "link")?;
    let name_selector = compile(spec, "name")?;
    let size_selector = compile(spec, "size")?;
    let date_selector = compile(spec, "date")?;
    let dir_when = compile(spec, "dir_when")?;
    let file_when = compile(spec, "file_when")?;
    let skip_when = compile(spec, "skip")?;
    let href_attr = opt_str(spec, "href_attr").unwrap_or_else(|| "href".into());

    let soup = page.soup();
    let root = soup.tree.root();
    let base = norm(&page.url);
    let pagedir = page_dir(&page.url);
    // The structural scope test only means something when the link *is* the address.
    let structural = ctx.address_kind == NAV_HREF;

    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in dom::select(root, &row_selector) {
        if let Some(skip) = &skip_when {
            if dom::select_one(row, skip).is_some() {
                continue;
            }
        }
        let link = match &link_selector {
            Some(sel) => dom::select_one(row, sel),
            None => dom::find_all_with(row, "a", "href").next(),
        };
        let Some(link) = link else { continue };
        let Some(raw_href) = dom::attr(link, &href_attr).filter(|h| !h.is_empty()) else {
            continue;
        };
        let mut href = py_strip(raw_href).to_string();
        let name = match &name_selector {
            Some(sel) => text(dom::select_one(row, sel)),
            None => text(Some(link)),
        };
        let name = py_strip(&name).trim_end_matches('/').to_string();
        if name.is_empty() || JUNK_LINK_TEXT.contains(&name.to_lowercase().as_str()) {
            continue;
        }
        if structural {
            let (verdict, absolute) = classify_href(&href, &base, &pagedir, ctx.allow_offsite);
            match (verdict, absolute) {
                (Verdict::Keep, Some(a)) => href = a,
                _ => continue,
            }
        } else {
            href = urljoin(&base, &href).map_err(|e| format!("ValueError: {e}"))?;
        }
        if !seen.insert(href.clone()) {
            continue;
        }
        let row_text = dom::get_text(row, " ", true);
        let size_text = match &size_selector {
            Some(sel) => text(dom::select_one(row, sel)),
            None => row_text.clone(),
        };
        let date_text = match &date_selector {
            Some(sel) => text(dom::select_one(row, sel)),
            None => row_text.clone(),
        };
        entries.push(RawEntry {
            is_dir: kind(row, dir_when.as_ref(), file_when.as_ref()),
            href: Some(href),
            size_bytes: parse_size(&size_text, if size_selector.is_some() { "" } else { &name }),
            mtime_text: parse_date(&date_text),
            name,
            path: None,
        });
    }
    debug!(
        "rows url={} selector={} kept={}",
        page.url,
        py_repr(&row_css),
        entries.len()
    );
    Ok(ExtractResult {
        entries,
        base_url: Some(base),
        title: dom::find(root, "title").map(|n| dom::get_text(n, " ", true)),
        ..ExtractResult::default()
    })
}

/// True, False, or None for "the row does not say".
fn kind(row: N, dir_when: Option<&Selector>, file_when: Option<&Selector>) -> Option<bool> {
    if let Some(sel) = dir_when {
        if dom::select_one(row, sel).is_some() {
            return Some(true);
        }
    }
    if let Some(sel) = file_when {
        if dom::select_one(row, sel).is_some() {
            return Some(false);
        }
    }
    if dir_when.is_some() {
        // The template named the directory marker, so its absence is an answer.
        return Some(false);
    }
    None
}
