//! What a listing is, independent of how it was obtained or read: crawler/listing/model.py.
//!
//! * [`PageRequest`]: a fetch, not a URL. The file managers that serve a tree from a JSON
//!   API cannot be listed by a GET of a link, and one extra field per request is the
//!   whole cost of supporting them. Hashable, because the frontier deduplicates on it.
//! * [`Entry`]: one row of a listing.
//! * [`Listing`]: the result of reading one page.

use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};

pub const DEFAULT_METHOD: &str = "GET";

/// One HTTP request that is expected to answer with a listing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PageRequest {
    pub url: String,
    pub method: String,
    /// Sorted pairs, so two requests that differ only in header order are one request.
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub profile: Option<String>,
    /// The logical directory this request asks for, in the target's own terms.
    pub path: Option<String>,
    /// True when `url` is the target's listing endpoint rather than the directory's
    /// address; nothing may re-point such a request at the directory's URL.
    pub endpoint: bool,
}

impl PageRequest {
    /// The overwhelmingly common case, spelled short.
    pub fn get(url: &str) -> PageRequest {
        PageRequest {
            url: url.to_string(),
            method: DEFAULT_METHOD.into(),
            headers: Vec::new(),
            body: None,
            profile: None,
            path: None,
            endpoint: false,
        }
    }

    pub fn get_with_profile(url: &str, profile: Option<&str>) -> PageRequest {
        PageRequest {
            profile: profile.map(String::from),
            ..PageRequest::get(url)
        }
    }

    /// The same request pointed somewhere else: used when following a redirect.
    pub fn with_url(&self, url: &str) -> PageRequest {
        PageRequest {
            url: url.to_string(),
            ..self.clone()
        }
    }

    /// What makes this request distinct from another beyond its URL: the method, the
    /// body, and the directory an endpoint request asks for. Empty for a plain GET.
    pub fn identity(&self) -> String {
        let empty_body = self.body.as_deref().is_none_or(str::is_empty);
        if self.method == DEFAULT_METHOD && empty_body && !self.endpoint {
            return String::new();
        }
        let material = format!(
            "{}\x00{}",
            self.path.as_deref().unwrap_or(""),
            self.body.as_deref().unwrap_or("")
        );
        let digest = Sha1::digest(material.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("{}:{}", self.method, &hex[..16])
    }
}

/// One row of a directory listing.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// The entry's own address: what a file is downloaded from, where a directory lives.
    pub url: String,
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: Option<i64>,
    pub mtime_text: Option<String>,
    /// How to list a directory, when that is not a GET of `url`.
    pub request: Option<PageRequest>,
    /// Set only when a target serves a file's bytes from another URL than its listing's.
    pub download_url: Option<String>,
}

impl Entry {
    /// The URL to actually pull the bytes from.
    pub fn fetch_url(&self) -> &str {
        self.download_url.as_deref().unwrap_or(&self.url)
    }

    /// How to fetch this entry's own listing. Directories only.
    pub fn listing_request(&self) -> PageRequest {
        self.request
            .clone()
            .unwrap_or_else(|| PageRequest::get(&self.url))
    }

    pub fn as_record(&self) -> Map<String, Value> {
        let mut record = Map::new();
        record.insert("url".into(), json!(self.url));
        record.insert("name".into(), json!(self.name));
        record.insert("is_dir".into(), json!(self.is_dir));
        record.insert("size_bytes".into(), json!(self.size_bytes));
        record.insert("mtime_text".into(), json!(self.mtime_text));
        if let Some(d) = self.download_url.as_deref().filter(|d| !d.is_empty()) {
            record.insert("download_url".into(), json!(d));
        }
        record
    }
}

/// The result of reading one page.
#[derive(Clone, Debug, PartialEq)]
pub struct Listing {
    pub base_url: String,
    pub directories: Vec<Entry>,
    pub files: Vec<Entry>,
    /// May this page be expanded?
    pub is_index: bool,
    pub confidence: f64,
    pub title: Option<String>,
    pub generator: Option<String>,
    pub profile: Option<String>,
    /// Requests that finish this same directory (pagination), queued at its own depth.
    pub more: Vec<PageRequest>,
    /// False when the entries already are the whole subtree, as a manifest's are.
    pub expandable: bool,
}

impl Listing {
    pub fn total(&self) -> usize {
        self.directories.len() + self.files.len()
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.directories.iter().chain(self.files.iter())
    }
}

/// Directories and files, in one pass, preserving order within each.
pub fn split_entries(entries: Vec<Entry>) -> (Vec<Entry>, Vec<Entry>) {
    entries.into_iter().partition(|e| e.is_dir)
}

/// Collapse entries that address the same thing. The first link keeps its place and the
/// last one's text wins, as a dict keyed on the URL does it.
pub fn dedupe(entries: Vec<Entry>) -> Vec<Entry> {
    let mut order: Vec<Entry> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for entry in entries {
        match index.get(&entry.url) {
            Some(&i) => order[i] = entry,
            None => {
                index.insert(entry.url.clone(), order.len());
                order.push(entry);
            }
        }
    }
    order
}

/// A header mapping as the sorted pair list `PageRequest` stores.
pub fn headers_tuple(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut pairs = headers.to_vec();
    pairs.sort();
    pairs
}
