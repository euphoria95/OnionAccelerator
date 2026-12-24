//! The universal "Index of /" reading, kept at its old address: crawler/indexparse.py.
//!
//! Parse one page structurally, with no template and no profile: the reading a target
//! gets when nothing knows anything specific about it.

use crate::listing::model::{dedupe, split_entries, Entry, Listing, PageRequest};
use crate::listing::navigate::{resolve, Location};
use crate::listing::page::Page;
use crate::listing::profile::Profile;
use crate::listing::strategies::{anchors, jsonrows, ExtractContext, ExtractResult};
use serde_json::Map;

pub use crate::listing::strategies::anchors::score_index;

fn structural() -> Profile {
    Profile::new(
        "generic-structural",
        "Any open directory, read structurally",
        0,
        "anchors",
    )
}

fn json_profile() -> Profile {
    Profile::new("json-autoindex", "nginx/Caddy JSON autoindex", 80, "json")
}

/// Extract the directory listing from `html`, which was served at `base_url`.
/// `content_type` only decides HTML vs JSON; a JSON body that is not a listing falls
/// through to the markup path rather than being reported as an empty directory.
pub fn parse_index(
    html: &str,
    base_url: &str,
    content_type: &str,
    allow_offsite: bool,
) -> Result<Listing, String> {
    let page = Page::new(base_url, html)
        .with_content_type(content_type)
        .with_request(PageRequest::get(base_url));
    let ctx = ExtractContext {
        allow_offsite,
        ..ExtractContext::default()
    };
    let options = Map::new();
    if content_type.to_lowercase().contains("json") {
        let result = jsonrows::read(&page, &options, &ctx)?;
        if result.is_index {
            return assemble(&json_profile(), &page, result);
        }
    }
    let result = anchors::read(&page, &options, &ctx)?;
    assemble(&structural(), &page, result)
}

fn assemble(profile: &Profile, page: &Page, result: ExtractResult) -> Result<Listing, String> {
    let base = result.base_url.clone().unwrap_or_else(|| page.url.clone());
    let request = page
        .request
        .clone()
        .unwrap_or_else(|| PageRequest::get(&page.url));
    let location = Location::of(profile, &base, &request);
    let mut entries = Vec::new();
    for raw in &result.entries {
        if let Some(e) = resolve(&location, raw)? {
            entries.push(e);
        }
    }
    let (directories, files) = split_entries(dedupe(entries));
    Ok(Listing {
        base_url: base,
        directories,
        files,
        is_index: result.is_index,
        confidence: result.confidence,
        title: result.title,
        generator: result.generator,
        profile: Some(profile.name.clone()),
        more: Vec::new(),
        expandable: true,
    })
}

/// Directories first, then files: the order the report renders them in.
pub fn iter_entries(listing: &Listing) -> impl Iterator<Item = &Entry> {
    listing.entries()
}
