//! Ports of tests/test_indexparse.py: the universal "Index of" reading, run against the
//! reference's own listing fixtures (five servers and a hand-rolled template, all
//! describing the same directory) plus the negative one.

use crawler::indexparse::{parse_index, score_index};
use crawler::listing::rowtext::parse_size;
use crawler::urlnorm::{dedup_key, is_parent_dir, is_within, match_segments, path_segments};
use crawler::Listing;
use std::collections::HashSet;

const BASE: &str = "http://examplexyz.onion/files/";

const FILEMANAGER_ONE_ENTRY: &str = concat!(
    r#"<html><head><meta charset="utf-8"></head><body>"#,
    r#"<form action="/r/fm/TOK/search" method="get"><input name="search"></form>"#,
    r#"<table><thead><tr>"#,
    r#"<th><a href="?C=N&O=A">Name</a><a href="?C=N&O=D">down</a></th>"#,
    r#"<th><a href="?C=S&O=A">Size</a><a href="?C=S&O=D">down</a></th>"#,
    r#"<th><a href="?C=M&O=A">Date</a><a href="?C=M&O=D">down</a></th>"#,
    r#"</tr></thead><tbody>"#,
    r#"<tr><td><a href="/r/fm/TOK">Parent directory/</a></td><td>-</td><td>-</td></tr>"#,
    r#"<tr><td><a href="/r/fm/TOK/IT/report.txt">report.txt</a></td>"#,
    r#"<td>88</td><td>2024-01-01 00:00</td></tr>"#,
    r#"</tbody></table></body></html>"#,
);
const FILEMANAGER_BASE: &str = "http://examplexyz.onion/r/fm/TOK/IT";

const FILEMANAGER_ENCODED: &str = concat!(
    r#"<html><head><meta charset="utf-8"></head><body>"#,
    r#"<form action="/r/fm/TOK/search" method="get"><input name="search"></form>"#,
    r#"<table><thead><tr>"#,
    r#"<th><a href="?C=N&O=A">Name</a><a href="?C=N&O=D">down</a></th>"#,
    r#"<th><a href="?C=S&O=A">Size</a><a href="?C=S&O=D">down</a></th>"#,
    r#"</tr></thead><tbody>"#,
    r#"<tr><td><a href="/r/fm/TOK/dumps">Parent directory/</a></td><td>-</td></tr>"#,
    r#"<tr><td><a href="/r/fm/TOK/dumps%2Fraw/nested">"#,
    r#"<img src="/static/icons/folder.svg">nested</a></td><td>-</td></tr>"#,
    r#"<tr><td><a href="/r/fm/TOK/dumps%2Fraw/part.bin">part.bin</a></td><td>271K</td></tr>"#,
    r#"</tbody></table></body></html>"#,
);
const ENCODED_BASES: [&str; 2] = [
    "http://examplexyz.onion/r/fm/TOK/dumps/raw",
    "http://examplexyz.onion/r/fm/TOK/dumps%2Fraw",
];

const FORBIDDEN_SUBSTRINGS: &[&str] = &["?C=", "?N=", "?M=", "?S=", "?T=", "?sort="];
const FORBIDDEN_NAMES: &[&str] = &[
    "name",
    "last modified",
    "size",
    "description",
    "parent directory",
    "..",
    "up one level",
    "type",
];

fn load(name: &str) -> String {
    let path = format!("{}/../../tests/listings/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn parse(html: &str, base: &str) -> Listing {
    parse_index(html, base, "", false).unwrap()
}

fn urls<'a>(entries: impl Iterator<Item = &'a crawler::Entry>) -> HashSet<String> {
    entries.map(|e| e.url.clone()).collect()
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn expected_dirs() -> HashSet<String> {
    set(&[
        "http://examplexyz.onion/files/archive/",
        "http://examplexyz.onion/files/incoming/",
    ])
}

fn expected_files() -> HashSet<String> {
    set(&[
        "http://examplexyz.onion/files/dump.sql.gz",
        "http://examplexyz.onion/files/README.txt",
    ])
}

const SERVERS: [&str; 4] = [
    "apache_pre.html",
    "apache_table.html",
    "nginx.html",
    "lighttpd.html",
];

#[test]
fn every_server_yields_the_same_listing() {
    for fixture in SERVERS {
        let listing = parse(&load(fixture), BASE);
        assert!(listing.is_index, "{fixture} scored {}", listing.confidence);
        assert_eq!(
            urls(listing.directories.iter()),
            expected_dirs(),
            "{fixture}"
        );
        assert_eq!(urls(listing.files.iter()), expected_files(), "{fixture}");
    }
}

#[test]
fn navigation_and_sorting_junk_is_dropped() {
    for fixture in SERVERS.iter().chain(["custom_template.html"].iter()) {
        let base = if fixture.contains("custom") {
            "http://examplexyz.onion/files/sub/"
        } else {
            BASE
        };
        let listing = parse(&load(fixture), base);
        for entry in listing.entries() {
            assert!(
                !FORBIDDEN_NAMES.contains(&entry.name.trim().to_lowercase().as_str()),
                "{entry:?}"
            );
            for junk in FORBIDDEN_SUBSTRINGS {
                assert!(!entry.url.contains(junk), "{entry:?}");
            }
            assert!(
                entry.url.contains("/files/") && !entry.url.ends_with("/files/"),
                "{entry:?}"
            );
        }
    }
}

#[test]
fn sizes_and_dates_are_recovered() {
    for fixture in SERVERS {
        let listing = parse(&load(fixture), BASE);
        let dump = listing
            .files
            .iter()
            .find(|e| e.name == "dump.sql.gz")
            .unwrap();
        assert_eq!(dump.size_bytes, Some(512 * 1024 * 1024), "{fixture}");
        assert!(dump.mtime_text.is_some(), "{fixture}");
        let readme = listing
            .files
            .iter()
            .find(|e| e.name == "README.txt")
            .unwrap();
        assert!(
            [Some(4198), Some((4.1f64 * 1024.0) as i64)].contains(&readme.size_bytes),
            "{fixture}"
        );
        assert!(
            listing.directories.iter().all(|d| d.size_bytes.is_none()),
            "{fixture}"
        );
    }
}

// ---------------------------------------------------------------- hard cases

#[test]
fn directories_without_a_trailing_slash() {
    let listing = parse(
        &load("custom_template.html"),
        "http://examplexyz.onion/files/sub/",
    );
    let names = |es: &[crawler::Entry]| es.iter().map(|e| e.name.clone()).collect::<HashSet<_>>();
    assert_eq!(names(&listing.directories), set(&["archive", "incoming"]));
    assert_eq!(names(&listing.files), set(&["dump.sql.gz", "notes"]));
    assert!(listing.is_index);
}

#[test]
fn breadcrumbs_are_not_entries() {
    let listing = parse(
        &load("custom_template.html"),
        "http://examplexyz.onion/files/sub/",
    );
    let all = urls(listing.entries());
    assert!(!all.contains("http://examplexyz.onion/"));
    assert!(!all.contains("http://examplexyz.onion/files/"));
}

#[test]
fn json_autoindex() {
    let listing = parse_index(
        &load("nginx_autoindex.json"),
        BASE,
        "application/json",
        false,
    )
    .unwrap();
    assert!(listing.is_index);
    assert_eq!(urls(listing.directories.iter()), expected_dirs());
    assert_eq!(urls(listing.files.iter()), expected_files());
    let sizes: HashSet<(String, Option<i64>)> = listing
        .files
        .iter()
        .map(|e| (e.name.clone(), e.size_bytes))
        .collect();
    assert_eq!(
        sizes,
        [
            ("dump.sql.gz".to_string(), Some(536870912)),
            ("README.txt".to_string(), Some(4198))
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn json_that_is_not_a_listing_falls_back_instead_of_reporting_empty() {
    let listing = parse_index(r#"{"error": "nope"}"#, BASE, "application/json", false).unwrap();
    assert_eq!(listing.total(), 0);
    assert!(!listing.is_index);
}

#[test]
fn a_web_application_is_not_an_index() {
    let listing = parse(
        &load("not_an_index.html"),
        "http://examplexyz.onion/files/sub/",
    );
    assert!(!listing.is_index);
    assert!(listing.confidence < 0.5);
}

#[test]
fn offsite_links_are_dropped_unless_asked_for() {
    let page = load("not_an_index.html");
    let base = "http://examplexyz.onion/files/sub/";
    assert!(parse(&page, base)
        .files
        .iter()
        .all(|e| !e.url.contains("elsewherexyz")));
    let entries = parse_index(&page, base, "", true).unwrap();
    assert!(entries.files.iter().all(|e| !e.url.starts_with("mailto")));
}

#[test]
fn empty_directory_is_still_an_index() {
    let html = "<html><head><title>Index of /files/empty/</title></head><body>\
                <h1>Index of /files/empty/</h1><pre><a href=\"../\">../</a></pre></body></html>";
    let listing = parse(html, "http://examplexyz.onion/files/empty/");
    assert!(listing.is_index);
    assert_eq!(listing.total(), 0);
}

#[test]
fn duplicate_links_collapse() {
    let html = "<html><title>Index of /files/</title><body><table>\
                <tr><td><a href=\"archive/\"><img src=\"/i/folder.gif\" alt=\"[DIR]\"></a></td>\
                <td><a href=\"archive/\">archive/</a></td></tr></table></body></html>";
    let listing = parse(html, BASE);
    assert_eq!(listing.directories.len(), 1);
    assert_eq!(listing.directories[0].name, "archive");
}

// ---------------------------------------------------------------- the parent-link signal

#[test]
fn single_entry_directory_is_still_an_index() {
    let listing = parse(FILEMANAGER_ONE_ENTRY, FILEMANAGER_BASE);
    assert!(listing.is_index, "scored only {}", listing.confidence);
    assert_eq!(
        listing
            .files
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["report.txt"]
    );
    assert_eq!(listing.files[0].size_bytes, Some(88));
}

#[test]
fn parent_up_link_is_a_signal_not_an_entry() {
    let listing = parse(FILEMANAGER_ONE_ENTRY, FILEMANAGER_BASE);
    let all = urls(listing.entries());
    assert!(!all.contains("http://examplexyz.onion/r/fm/TOK"));
    assert!(!all.contains("http://examplexyz.onion/r/fm/TOK/"));
    for e in listing.entries() {
        assert!(!["parent directory", "parent directory/"]
            .contains(&e.name.trim().to_lowercase().as_str()));
    }
}

#[test]
fn parent_link_does_not_rescue_an_application() {
    let listing = parse(
        &load("not_an_index.html"),
        "http://examplexyz.onion/files/sub/",
    );
    assert!(!listing.is_index);
    assert!(listing.confidence < 0.5);
}

#[test]
fn is_parent_dir_is_segment_aligned() {
    assert!(is_parent_dir("http://h.onion/a/b", "http://h.onion/a/b/c/"));
    assert!(is_parent_dir(
        "http://h.onion/a/b/",
        "http://h.onion/a/b/c/"
    ));
    assert!(is_parent_dir(
        "http://h.onion/files/",
        "http://h.onion/files/sub/"
    ));
    assert!(!is_parent_dir("http://h.onion/a/", "http://h.onion/a/b/c/"));
    assert!(!is_parent_dir(
        "http://h.onion/rules",
        "http://h.onion/files/sub/"
    ));
    assert!(!is_parent_dir(
        "http://other.onion/a/",
        "http://h.onion/a/b/"
    ));
}

// ------------------------------------------------- the encoded-separator file manager

#[test]
fn encoded_separators_are_still_this_directory_s_children() {
    for base in ENCODED_BASES {
        let listing = parse(FILEMANAGER_ENCODED, base);
        assert_eq!(
            listing
                .directories
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["nested"]
        );
        assert_eq!(
            listing
                .files
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["part.bin"]
        );
        assert!(
            listing.is_index,
            "{base} scored only {}",
            listing.confidence
        );
    }
}

#[test]
fn the_parent_link_survives_the_encoding_too() {
    let (encoded, decoded) = (ENCODED_BASES[1], ENCODED_BASES[0]);
    assert!(is_parent_dir(
        "http://examplexyz.onion/r/fm/TOK/dumps",
        encoded
    ));
    assert!(is_parent_dir(
        "http://examplexyz.onion/r/fm/TOK/dumps",
        decoded
    ));
    let listing = parse(FILEMANAGER_ENCODED, encoded);
    assert!(!urls(listing.entries()).contains("http://examplexyz.onion/r/fm/TOK/dumps"));
}

#[test]
fn a_slash_less_self_link_is_not_an_entry() {
    let page = FILEMANAGER_ENCODED.replace(
        r#"<tr><td><a href="/r/fm/TOK/dumps">Parent directory/</a></td><td>-</td></tr>"#,
        r#"<tr><td><a href="/r/fm/TOK/dumps">dumps</a><a href="/r/fm/TOK/dumps%2Fraw">raw</a></td><td>-</td></tr>"#,
    );
    let listing = parse(&page, ENCODED_BASES[0]);
    let names: HashSet<String> = listing.directories.iter().map(|e| e.name.clone()).collect();
    assert_eq!(names, set(&["nested"]));
}

#[test]
fn one_directory_spelled_two_ways_by_the_same_server() {
    let page = FILEMANAGER_ENCODED.replace("dumps", "Q1+2019").replace(
        r#"<a href="/r/fm/TOK/Q1+2019">"#,
        r#"<a href="/r/fm/TOK/Q1%202019">"#,
    );
    let base = "http://examplexyz.onion/r/fm/TOK/Q1+2019%2FLCC";
    assert!(is_parent_dir(
        "http://examplexyz.onion/r/fm/TOK/Q1%202019",
        base
    ));
    let listing = parse(&page, base);
    assert!(listing.is_index, "scored only {}", listing.confidence);
    assert_eq!(
        listing
            .directories
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["nested"]
    );
}

#[test]
fn the_faithful_reading_keeps_a_literal_plus() {
    let url = "http://examplexyz.onion/pub/C%2B%2B%20notes.txt";
    assert_eq!(path_segments(url), ["pub", "C++ notes.txt"]);
    assert_eq!(match_segments(url), ["pub", "C++ notes.txt"]);
    assert_eq!(
        path_segments("http://examplexyz.onion/pub/a+b"),
        ["pub", "a+b"]
    );
    assert_eq!(
        match_segments("http://examplexyz.onion/pub/a+b"),
        ["pub", "a b"]
    );
}

#[test]
fn is_within_reads_the_tree_not_the_text() {
    let seed = "http://examplexyz.onion/r/fm/TOK/";
    assert!(is_within(
        seed,
        "http://examplexyz.onion/r/fm/TOK/dumps%2Fraw/part.bin"
    ));
    assert!(is_within(
        "http://examplexyz.onion/r/fm/TOK/dumps/",
        "http://examplexyz.onion/r/fm/TOK/dumps%2Fraw/part.bin"
    ));
    assert!(!is_within(
        "http://examplexyz.onion/r/fm/TOK/dumps/",
        "http://examplexyz.onion/r/fm/TOK/dumpsx%2FLCC/part.bin"
    ));
    assert!(!is_within(seed, "http://examplexyz.onion/r/fm/OTHER%2Fx"));
}

#[test]
fn dedup_key_folds_the_spellings_of_one_directory() {
    let keys: HashSet<String> = [
        "http://examplexyz.onion/r/fm/TOK/dumps%2Fraw",
        "http://examplexyz.onion/r/fm/TOK/dumps/raw",
        "http://examplexyz.onion/r/fm/TOK/dumps/raw/",
    ]
    .iter()
    .map(|u| dedup_key(u))
    .collect();
    assert_eq!(keys.len(), 1);
    assert_ne!(
        dedup_key("http://examplexyz.onion/a?p=1"),
        dedup_key("http://examplexyz.onion/a?p=2")
    );
}

#[test]
fn path_segments_splits_an_encoded_separator() {
    assert_eq!(
        path_segments("http://examplexyz.onion/r/fm/TOK/dumps%2Fraw/part.bin"),
        ["r", "fm", "TOK", "dumps", "raw", "part.bin"]
    );
    assert_eq!(
        path_segments("http://examplexyz.onion/a/b%20c/d"),
        ["a", "b c", "d"]
    );
}

#[test]
fn score_index_counts_the_parent_link() {
    let without = score_index(None, 1, 8, 6, true, None, false);
    let with_link = score_index(None, 1, 8, 6, true, None, true);
    assert!(without < 0.5 && 0.5 <= with_link);
}

// ---------------------------------------------------------------- units

#[test]
fn parse_size_reads_each_unit() {
    let cases: [(&str, Option<i64>); 6] = [
        ("2023-11-02 14:29  512M", Some(512 * 1024 * 1024)),
        ("2023-11-02 14:29  4.1K", Some((4.1f64 * 1024.0) as i64)),
        (
            "2023-11-02 14:29  1.2 GiB",
            Some((1.2f64 * 1024f64.powi(3)) as i64),
        ),
        ("02-Nov-2023 14:29  536870912", Some(536870912)),
        ("2023-11-02 14:31    -", None),
        ("", None),
    ];
    for (row, expected) in cases {
        assert_eq!(parse_size(row, ""), expected, "{row:?}");
    }
}

#[test]
fn size_ignores_digits_in_the_filename() {
    assert_eq!(
        parse_size(
            "leak-2024.tar.gz  2023-11-02 14:29  4.1K",
            "leak-2024.tar.gz"
        ),
        Some((4.1f64 * 1024.0) as i64)
    );
}

#[test]
fn score_index_needs_more_than_in_scope_links() {
    assert!(score_index(Some("Welcome"), 20, 25, 0, true, None, false) < 0.5);
    assert!(score_index(Some("Index of /pub"), 2, 3, 0, false, None, false) >= 0.5);
}
