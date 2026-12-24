//! The strategies: five ways of finding the rows in a page, and nothing else.
//! crawler/listing/strategies/__init__.py.
//!
//! A strategy answers *where are the entries*, in the target's own terms: a link, a name,
//! a relative path. It does not decide how a child is addressed or build requests.

pub mod anchors;
pub mod jsonrows;
pub mod manifest;
pub mod rows;
pub mod xmlrows;

use super::page::Page;
use serde_json::{Map, Value};

/// One row, in whatever terms the page expressed it. `is_dir: None` means the page did
/// not say and the reader could not tell; navigation decides.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawEntry {
    pub name: String,
    pub is_dir: Option<bool>,
    pub href: Option<String>,
    pub path: Option<String>,
    pub size_bytes: Option<i64>,
    pub mtime_text: Option<String>,
}

/// Everything one strategy learned from one page.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractResult {
    pub entries: Vec<RawEntry>,
    pub is_index: bool,
    pub confidence: f64,
    pub title: Option<String>,
    pub generator: Option<String>,
    pub base_url: Option<String>,
    pub cursor: Option<String>,
    pub has_more: bool,
    /// False when the entries already are the whole subtree (a manifest).
    pub expandable: bool,
}

impl Default for ExtractResult {
    fn default() -> Self {
        ExtractResult {
            entries: Vec::new(),
            is_index: true,
            confidence: 1.0,
            title: None,
            generator: None,
            base_url: None,
            cursor: None,
            has_more: false,
            expandable: true,
        }
    }
}

impl ExtractResult {
    /// "This body is not a listing": no rows, and not an empty directory either.
    pub fn not_a_listing() -> ExtractResult {
        ExtractResult {
            is_index: false,
            confidence: 0.0,
            ..ExtractResult::default()
        }
    }
}

/// What a strategy needs from the run that is not on the page.
#[derive(Debug, Clone)]
pub struct ExtractContext {
    pub allow_offsite: bool,
    /// The profile's `[navigate].kind`: whether "this link points below the page" means
    /// anything.
    pub address_kind: String,
    /// A named template matched this page, so a strategy that would guess, should not.
    pub trusted: bool,
}

impl Default for ExtractContext {
    fn default() -> Self {
        ExtractContext {
            allow_offsite: false,
            address_kind: "href".into(),
            trusted: false,
        }
    }
}

/// An exception a strategy raised, as `f"{type(exc).__name__}: {exc}"` would word it.
pub type ReadResult = Result<ExtractResult, String>;

/// A named reader plus the option keys its templates may set.
pub struct Strategy {
    pub name: &'static str,
    pub options: &'static [&'static str],
    pub read: fn(&Page, &Map<String, Value>, &ExtractContext) -> ReadResult,
    pub summary: &'static str,
}

/// Every strategy, in name order.
pub static ALL: &[Strategy] = &[
    Strategy {
        name: "anchors",
        options: &["junk_text", "min_confidence"],
        read: anchors::read,
        summary: "every <a href>, filtered by where it points. Needs no template.",
    },
    Strategy {
        name: "json",
        options: &[
            "rows",
            "name",
            "size",
            "date",
            "path",
            "href",
            "dir_field",
            "dir_value",
            "type_field",
            "cursor_field",
            "more_field",
        ],
        read: jsonrows::read,
        summary: "a JSON array of rows, at the document root or at a dotted path.",
    },
    Strategy {
        name: "manifest",
        options: &["format", "strip_prefix", "max_entries"],
        read: manifest::read,
        summary: "a published tree/find/ls-lR/sitemap dump: one request for a whole subtree.",
    },
    Strategy {
        name: "rows",
        options: &[
            "row",
            "link",
            "name",
            "size",
            "date",
            "dir_when",
            "file_when",
            "skip",
            "href_attr",
        ],
        read: rows::read,
        summary: "table or list rows located by CSS selector.",
    },
    Strategy {
        name: "xml",
        options: &[
            "rows",
            "name",
            "href",
            "size",
            "date",
            "dir_when",
            "dir_rows",
            "dir_name",
            "path_is_name",
            "cursor_field",
            "more_field",
        ],
        read: xmlrows::read,
        summary: "XML elements: WebDAV PROPFIND responses, S3 bucket listings.",
    },
];

pub fn get(name: &str) -> Option<&'static Strategy> {
    ALL.iter().find(|s| s.name == name)
}

pub fn names() -> Vec<&'static str> {
    ALL.iter().map(|s| s.name).collect()
}
