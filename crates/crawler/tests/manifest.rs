//! Ports of tests/test_manifest.py: four dump formats, one tree.

use crawler::listing::registry::load_profiles;
use crawler::listing::strategies::manifest::detect_format;
use crawler::{Listing, ListingEngine, Page, Profile};
use serde_json::json;
use std::collections::{HashMap, HashSet};

fn load(name: &str) -> String {
    let path = format!("{}/../../tests/listings/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn by_name(name: &str) -> Profile {
    load_profiles(&[])
        .unwrap()
        .into_iter()
        .find(|p| p.name == name)
        .unwrap()
}

fn engine() -> ListingEngine {
    ListingEngine::new(load_profiles(&[]).unwrap(), None, false).unwrap()
}

fn parse_as(profile: &Profile, url: &str, body: &str, content_type: &str) -> Listing {
    let page = Page::new(url, body).with_content_type(content_type);
    engine().parse(&page, Some(profile)).unwrap()
}

fn read(profile: &str, fixture: &str, content_type: &str) -> Listing {
    parse_as(
        &by_name(profile),
        "http://h.onion/manifest.txt",
        &load(fixture),
        content_type,
    )
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn expected_files() -> HashSet<String> {
    set(&[
        "http://h.onion/files/archive/old.tar",
        "http://h.onion/files/dump.sql.gz",
        "http://h.onion/files/README.txt",
        "http://h.onion/pub/leak.7z",
    ])
}

fn expected_dirs() -> HashSet<String> {
    set(&[
        "http://h.onion/files/",
        "http://h.onion/files/archive/",
        "http://h.onion/pub/",
    ])
}

fn urls(entries: &[crawler::Entry]) -> HashSet<String> {
    entries.iter().map(|e| e.url.clone()).collect()
}

fn sizes(entries: &[crawler::Entry]) -> HashMap<String, Option<i64>> {
    entries
        .iter()
        .map(|e| (e.name.clone(), e.size_bytes))
        .collect()
}

#[test]
fn every_dump_format_yields_the_same_tree() {
    for (profile, fixture, ct) in [
        ("tree-dump", "tree_dump.txt", "text/plain"),
        ("ls-lr-dump", "ls_lr.txt", "text/plain"),
        ("find-dump", "find_list.txt", "text/plain"),
        ("sitemap-xml", "sitemap.xml", "application/xml"),
    ] {
        assert_eq!(
            urls(&read(profile, fixture, ct).files),
            expected_files(),
            "{profile}"
        );
    }
}

#[test]
fn directories_are_inferred_from_the_paths() {
    for (profile, fixture) in [("tree-dump", "tree_dump.txt"), ("ls-lr-dump", "ls_lr.txt")] {
        let listing = read(profile, fixture, "text/plain");
        assert!(
            expected_dirs().is_subset(&urls(&listing.directories)),
            "{profile}"
        );
        assert!(listing.directories.iter().all(|e| e.size_bytes.is_none()));
    }
}

#[test]
fn an_empty_directory_survives_a_tree_dump() {
    let listing = read("tree-dump", "tree_dump.txt", "text/plain");
    assert!(urls(&listing.directories).contains("http://h.onion/files/incoming/"));
}

#[test]
fn sizes_come_through_where_the_format_carries_them() {
    let tree = sizes(&read("tree-dump", "tree_dump.txt", "text/plain").files);
    assert_eq!(tree["dump.sql.gz"], Some(512 * 1024 * 1024));
    assert_eq!(tree["README.txt"], Some((4.1f64 * 1024.0) as i64));
    assert_eq!(tree["leak.7z"], Some((1.2f64 * 1024f64.powi(3)) as i64));
    let ls = sizes(&read("ls-lr-dump", "ls_lr.txt", "text/plain").files);
    assert_eq!(ls["dump.sql.gz"], Some(536870912));
    assert_eq!(ls["README.txt"], Some(4198));
    assert!(read("find-dump", "find_list.txt", "text/plain")
        .files
        .iter()
        .all(|e| e.size_bytes.is_none()));
}

#[test]
fn a_manifest_is_not_expanded_and_its_summary_is_not_an_entry() {
    let listing = read("tree-dump", "tree_dump.txt", "text/plain");
    assert!(
        !listing.directories.is_empty(),
        "directories still belong in the report"
    );
    assert!(
        !listing.expandable,
        "a manifest's directories must never be fetched"
    );
    assert!(!listing.entries().any(|e| e.name.contains("directories")));
}

#[test]
fn the_dump_resolves_against_its_own_directory() {
    let listing = parse_as(
        &by_name("tree-dump"),
        "http://h.onion/r/fm/TOK/List_of_files.txt",
        &load("tree_dump.txt"),
        "text/plain",
    );
    assert!(urls(&listing.files).contains("http://h.onion/r/fm/TOK/files/dump.sql.gz"));
}

#[test]
fn the_format_is_recognised_without_being_told() {
    for (fixture, expected) in [
        ("tree_dump.txt", "tree"),
        ("ls_lr.txt", "ls"),
        ("find_list.txt", "find"),
        ("sitemap.xml", "sitemap"),
    ] {
        assert_eq!(detect_format(&load(fixture)), expected, "{fixture}");
    }
}

#[test]
fn a_dotfile_keeps_its_dot() {
    let body = "./.env\n./.git/config.ini\n./files/.htaccess\n";
    let listing = parse_as(
        &by_name("find-dump"),
        "http://h.onion/list.txt",
        body,
        "text/plain",
    );
    let all: HashSet<String> = listing.entries().map(|e| e.url.clone()).collect();
    assert_eq!(
        all,
        set(&[
            "http://h.onion/.env",
            "http://h.onion/.git/config.ini",
            "http://h.onion/files/.htaccess"
        ])
    );
}

#[test]
fn the_entry_that_reaches_max_entries_keeps_its_size() {
    let mut profile = by_name("tree-dump");
    profile.extract.options = json!({"format": "tree", "max_entries": 3})
        .as_object()
        .unwrap()
        .clone();
    let listing = parse_as(
        &profile,
        "http://h.onion/manifest.txt",
        &load("tree_dump.txt"),
        "text/plain",
    );
    assert_eq!(listing.total(), 3);
    let all: HashMap<String, Option<i64>> = listing
        .entries()
        .map(|e| (e.name.clone(), e.size_bytes))
        .collect();
    assert_eq!(all.get("old.tar"), Some(&Some(512)), "{all:?}");
}
