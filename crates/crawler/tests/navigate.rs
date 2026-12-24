//! Ports of tests/test_navigate.py: how a listed row becomes the next request, under each
//! of the four addressing schemes. (The two frontier cases live in tests/frontier.rs.)

use crawler::listing::model::PageRequest;
use crawler::listing::navigate::{next_page, resolve, seed_request, Location};
use crawler::listing::profile::{Download, Navigate, Paginate, Profile};
use crawler::listing::strategies::{ExtractResult, RawEntry};

fn profile(nav: Navigate) -> Profile {
    let mut p = Profile::new("test", "", 50, "anchors");
    p.navigate = nav;
    p
}

fn nav(kind: &str) -> Navigate {
    Navigate {
        kind: kind.into(),
        ..Navigate::default()
    }
}

fn query(param: &str) -> Navigate {
    Navigate {
        param: param.into(),
        ..nav("query")
    }
}

fn api() -> Navigate {
    Navigate {
        method: "POST".into(),
        url: "{origin}/api/fs/list".into(),
        body: Some(r#"{"path": "/{path}", "page": 1}"#.into()),
        ..nav("api")
    }
}

fn at<'p>(p: &'p Profile, url: &str, path: Option<&str>) -> Location<'p> {
    let request = PageRequest {
        path: path.map(String::from),
        ..PageRequest::get(url)
    };
    Location::of(p, url, &request)
}

fn raw(name: &str) -> RawEntry {
    RawEntry {
        name: name.into(),
        ..RawEntry::default()
    }
}

fn dir(name: &str) -> RawEntry {
    RawEntry {
        is_dir: Some(true),
        ..raw(name)
    }
}

fn file(name: &str, size: i64) -> RawEntry {
    RawEntry {
        is_dir: Some(false),
        size_bytes: Some(size),
        ..raw(name)
    }
}

fn one(location: &Location, r: RawEntry) -> crawler::Entry {
    resolve(location, &r).unwrap().unwrap()
}

// ---------------------------------------------------------------- href

#[test]
fn a_link_is_the_address() {
    let p = profile(nav("href"));
    let location = at(&p, "http://h.onion/files/", None);
    let e = one(
        &location,
        RawEntry {
            href: Some("http://h.onion/files/archive/".into()),
            ..dir("archive")
        },
    );
    assert_eq!(e.url, "http://h.onion/files/archive/");
    assert_eq!(e.listing_request().method, "GET");
}

#[test]
fn a_name_without_a_link_is_resolved_against_the_page() {
    let p = profile(nav("href"));
    let location = at(&p, "http://h.onion/files/", None);
    assert_eq!(
        one(&location, dir("archive")).url,
        "http://h.onion/files/archive/"
    );
    assert_eq!(
        one(&location, file("dump.sql.gz", 10)).url,
        "http://h.onion/files/dump.sql.gz"
    );
}

#[test]
fn a_name_that_needs_escaping_gets_it() {
    let p = profile(nav("href"));
    let location = at(&p, "http://h.onion/files/", None);
    assert_eq!(
        one(&location, file("Q1 2019 report.txt", 1)).url,
        "http://h.onion/files/Q1%202019%20report.txt"
    );
}

// ---------------------------------------------------------------- query

#[test]
fn a_query_parameter_carries_the_path() {
    let p = profile(query("p"));
    let location = at(&p, "http://h.onion/index.php?p=files", None);
    let e = one(&location, dir("archive"));
    assert_eq!(e.url, "http://h.onion/index.php?p=files%2Farchive");
    assert_eq!(e.listing_request().path.as_deref(), Some("files/archive"));
}

#[test]
fn the_other_query_parameters_survive() {
    let p = profile(query("p"));
    let location = at(&p, "http://h.onion/index.php?token=abc123&p=files", None);
    let e = one(&location, dir("archive"));
    assert!(
        e.url.contains("token=abc123") && e.url.contains("p=files%2Farchive"),
        "{}",
        e.url
    );
}

#[test]
fn a_row_addressing_this_directory_or_its_parent_is_not_an_entry() {
    let p = profile(query("p"));
    let location = at(&p, "http://h.onion/i.php?p=files/archive", None);
    let with_path = |name: &str, path: &str| RawEntry {
        path: Some(path.into()),
        ..dir(name)
    };
    assert!(resolve(&location, &with_path("..", "files"))
        .unwrap()
        .is_none());
    assert!(resolve(&location, &with_path("self", "files/archive"))
        .unwrap()
        .is_none());
    assert!(
        resolve(&location, &with_path("deeper", "files/archive/deeper"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_download_template_sends_the_bytes_somewhere_else() {
    let mut p = profile(query("p"));
    p.download = Download {
        url: "{root}?p={path}&dl={name}".into(),
    };
    let location = at(&p, "http://h.onion/index.php?p=files", None);
    let e = one(&location, file("dump.sql.gz", 10));
    assert_eq!(e.url, "http://h.onion/index.php?p=files%2Fdump.sql.gz");
    assert_eq!(
        e.download_url.as_deref(),
        Some("http://h.onion/index.php?p=files/dump.sql.gz&dl=dump.sql.gz")
    );
    assert_eq!(e.fetch_url(), e.download_url.as_deref().unwrap());
}

// ---------------------------------------------------------------- encoded

#[test]
fn an_encoded_segment_folds_the_whole_path() {
    let p = profile(Navigate {
        prefix: "r/fm/TOK".into(),
        ..nav("encoded")
    });
    let location = at(&p, "http://h.onion/r/fm/TOK/dumps%2Fraw", None);
    let e = one(&location, dir("nested"));
    assert_eq!(e.url, "http://h.onion/r/fm/TOK/dumps%2Fraw%2Fnested");
    assert_eq!(
        e.listing_request().path.as_deref(),
        Some("dumps/raw/nested")
    );
}

#[test]
fn an_encoded_target_reads_its_own_position_from_the_url() {
    let p = profile(Navigate {
        prefix: "r/fm/TOK".into(),
        ..nav("encoded")
    });
    let location = at(&p, "http://h.onion/r/fm/TOK/dumps%2Fraw", None);
    assert_eq!(location.path, "dumps/raw");
    assert_eq!(location.root, "http://h.onion/r/fm/TOK");
}

// ---------------------------------------------------------------- api

#[test]
fn an_api_child_is_a_request_not_a_url() {
    let p = profile(api());
    let location = at(&p, "http://h.onion/api/fs/list", Some("dumps"));
    let request = one(&location, dir("raw")).listing_request();
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "http://h.onion/api/fs/list");
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"path": "/dumps/raw", "page": 1}"#)
    );
    assert_eq!(request.path.as_deref(), Some("dumps/raw"));
    assert!(request.endpoint);
}

#[test]
fn a_json_body_survives_substitution() {
    let p = profile(Navigate {
        method: "POST".into(),
        url: "{origin}/api".into(),
        body: Some(r#"{"path": "{path}", "opts": {"deep": true}}"#.into()),
        ..nav("api")
    });
    let location = at(&p, "http://h.onion/api", Some(""));
    assert_eq!(
        one(&location, dir("dumps"))
            .listing_request()
            .body
            .as_deref(),
        Some(r#"{"path": "dumps", "opts": {"deep": true}}"#)
    );
}

#[test]
fn a_quote_in_a_name_cannot_break_out_of_the_body() {
    let p = profile(api());
    let location = at(&p, "http://h.onion/api/fs/list", Some(""));
    assert_eq!(
        one(&location, dir("we\"ird"))
            .listing_request()
            .body
            .as_deref(),
        Some(r#"{"path": "/we\"ird", "page": 1}"#)
    );
}

#[test]
fn the_seed_of_an_api_target_is_asked_for_in_its_own_scheme() {
    let request = seed_request(&profile(api()), "http://h.onion/pub/dumps/").unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "http://h.onion/api/fs/list");
    assert_eq!(
        request.body.as_deref(),
        Some(r#"{"path": "/pub/dumps", "page": 1}"#)
    );
}

#[test]
fn the_seed_of_an_ordinary_target_stays_a_plain_get() {
    let request = seed_request(&profile(nav("href")), "http://h.onion/files/").unwrap();
    assert_eq!(
        (request.method.as_str(), request.url.as_str()),
        ("GET", "http://h.onion/files/")
    );
    assert_eq!(
        request.identity(),
        "",
        "a plain GET must not disturb frontier deduplication"
    );
}

// ---------------------------------------------------------------- pagination

fn paged(kind: &str, param: &str, max_pages: i64) -> Paginate {
    Paginate {
        kind: kind.into(),
        param: param.into(),
        max_pages,
        ..Paginate::default()
    }
}

fn result(entries: Vec<RawEntry>, cursor: Option<&str>) -> ExtractResult {
    ExtractResult {
        entries,
        cursor: cursor.map(String::from),
        ..ExtractResult::default()
    }
}

#[test]
fn a_paged_directory_asks_for_the_next_page_at_the_same_depth() {
    let mut p = profile(query("p"));
    p.paginate = paged("query", "page", 500);
    let location = at(&p, "http://h.onion/i.php?p=files&page=1", None);
    let following = next_page(&location, &result(vec![raw("a")], None), 0)
        .unwrap()
        .unwrap();
    assert!(
        following.url.contains("page=2") && following.url.contains("p=files"),
        "{}",
        following.url
    );
}

#[test]
fn paging_stops_when_a_page_comes_back_empty_or_at_the_cap() {
    let mut p = profile(query("p"));
    p.paginate = paged("query", "page", 500);
    let location = at(&p, "http://h.onion/i.php?p=files&page=9", None);
    assert!(next_page(&location, &result(vec![], None), 8)
        .unwrap()
        .is_none());
    let mut p = profile(query("p"));
    p.paginate = paged("query", "page", 3);
    let location = at(&p, "http://h.onion/i.php?p=files&page=4", None);
    assert!(next_page(&location, &result(vec![raw("a")], None), 3)
        .unwrap()
        .is_none());
}

#[test]
fn a_cursor_is_followed_only_while_the_server_hands_one_out() {
    let mut p = profile(nav("href"));
    p.paginate = paged("cursor", "continuation-token", 500);
    let location = at(&p, "http://h.onion/?list-type=2", None);
    let with = next_page(&location, &result(vec![], Some("abc123")), 0)
        .unwrap()
        .unwrap();
    assert!(
        with.url.contains("continuation-token=abc123"),
        "{}",
        with.url
    );
    assert!(next_page(&location, &result(vec![], None), 1)
        .unwrap()
        .is_none());
}

#[test]
fn a_target_without_pagination_never_queues_a_second_page() {
    let p = profile(nav("href"));
    let location = at(&p, "http://h.onion/files/", None);
    assert!(next_page(&location, &result(vec![raw("a")], Some("x")), 0)
        .unwrap()
        .is_none());
}

// ---------------------------------------------------------------- the kind

#[test]
fn kind_is_inferred_only_when_the_page_did_not_say() {
    let p = profile(nav("href"));
    let location = at(&p, "http://h.onion/f/", None);
    let cases = [
        (
            RawEntry {
                href: Some("http://h.onion/f/archive/".into()),
                ..raw("archive")
            },
            true,
        ),
        (raw("archive"), true),
        (raw("notes.txt"), false),
        (
            RawEntry {
                size_bytes: Some(4096),
                ..raw("archive")
            },
            false,
        ),
        (
            RawEntry {
                is_dir: Some(true),
                size_bytes: Some(4096),
                ..raw("archive")
            },
            true,
        ),
    ];
    for (r, expected) in cases {
        assert_eq!(one(&location, r.clone()).is_dir, expected, "{r:?}");
    }
}
