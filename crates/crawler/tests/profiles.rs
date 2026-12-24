//! Ports of tests/test_profiles.py and tests/test_detect.py: every shipped template
//! loads, a broken one is refused by name, a `verified` template reads its fixture, and
//! --detect ranks each fixture's own profile first.

use crawler::config::INDEX_CONFIDENCE_THRESHOLD;
use crawler::listing::detect::{rank, render};
use crawler::listing::navigate::seed_request;
use crawler::listing::registry::{load_file, load_profiles, BUILTIN, FALLBACK};
use crawler::{Listing, ListingEngine, Page, Profile};
use std::collections::HashSet;

fn load(name: &str) -> String {
    let path = format!("{}/../../tests/listings/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn profiles() -> Vec<Profile> {
    load_profiles(&[]).unwrap()
}

fn engine() -> ListingEngine {
    ListingEngine::new(profiles(), None, false).unwrap()
}

fn by_name(name: &str) -> Profile {
    profiles().into_iter().find(|p| p.name == name).unwrap()
}

fn read(profile: &str, fixture: &str, url: &str, seed: &str, content_type: &str) -> Listing {
    let p = by_name(profile);
    let request = seed_request(&p, if seed.is_empty() { url } else { seed }).unwrap();
    let page = Page::new(url, &load(fixture))
        .with_request(request)
        .with_content_type(content_type);
    engine().parse(&page, Some(&p)).unwrap()
}

fn names(entries: &[crawler::Entry]) -> HashSet<String> {
    entries.iter().map(|e| e.name.clone()).collect()
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------- the templates load

#[test]
fn every_builtin_template_loads() {
    let files = BUILTIN.iter().filter(|(n, _)| n.ends_with(".toml")).count();
    assert_eq!(
        profiles().len(),
        files,
        "a template file was skipped by the loader"
    );
    assert!(profiles().iter().any(|p| p.name == FALLBACK));
    // Every file is compiled in; the directory also holds the README on writing one.
    let dir = format!("{}/../../data/templates", env!("CARGO_MANIFEST_DIR"));
    let on_disk = std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().extension() == Some("toml".as_ref()))
        .count();
    assert_eq!(BUILTIN.len(), on_disk);
}

#[test]
fn names_and_priorities_are_sane() {
    let ps = profiles();
    let unique: HashSet<&str> = ps.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(unique.len(), ps.len(), "duplicate template name");
    assert_eq!(
        by_name(FALLBACK).priority,
        0,
        "the fallback must lose every tie"
    );
    assert!(ps
        .iter()
        .filter(|p| p.name != FALLBACK)
        .all(|p| p.priority > 0));
}

#[test]
fn a_broken_template_is_rejected_by_name() {
    let cases = [
        ("name = \"x\"\n[extract]\nstrategy = \"anchors\"\n[match]\nnope = 1\n", "unknown key"),
        ("name = \"x\"\n[extract]\nstrategy = \"nosuch\"\n", "unknown [extract].strategy"),
        ("name = \"x\"\n[extract]\nstrategy = \"rows\"\nrowz = \"tr\"\n", "not taken by"),
        ("name = \"x\"\n[extract]\nstrategy = \"anchors\"\n[navigate]\nkind = \"telepathy\"\n", "[navigate].kind"),
        ("name = \"x\"\n[extract]\nstrategy = \"anchors\"\n[match]\ntitle_regex = \"(unclosed\"\n", "not a valid regex"),
        ("[extract]\nstrategy = \"anchors\"\n", "'name' is required"),
        ("name = \"x\"\n", "[extract] section is required"),
        ("name = \"x\"\n[extract\n", "not valid TOML"),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (bad, message) in cases {
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, bad).unwrap();
        let err = load_file(&path.to_string_lossy()).unwrap_err();
        assert!(err.0.contains("broken.toml"), "{err}");
        assert!(err.0.contains(message), "{bad:?}: {err}");
    }
}

#[test]
fn the_errors_are_worded_as_the_reference_words_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.toml");
    let msg = |text: &str| {
        std::fs::write(&path, text).unwrap();
        load_file(&path.to_string_lossy()).unwrap_err().0
    };
    assert_eq!(
        msg("name = \"x\"\n[extract]\nstrategy = \"anchors\"\n[match]\nnope = 1\nzed = 2\n"),
        "t.toml: unknown key(s) in [match]: nope, zed (allowed: body_regex, content_type, \
         generator_regex, header, status, title_regex, url_regex)"
    );
    assert_eq!(
        msg("name = \"x\"\n[extract]\nstrategy = \"nosuch\"\n"),
        "t.toml: unknown [extract].strategy 'nosuch' (have: anchors, json, manifest, rows, xml)"
    );
    assert_eq!(
        msg("name = \"x\"\npriority = [1]\n[extract]\nstrategy = \"anchors\"\n"),
        "t.toml: priority must be a whole number, got [1]"
    );
    assert_eq!(
        msg("name = \"x\"\nstatus = \"maybe\"\n[extract]\nstrategy = \"anchors\"\n"),
        "t.toml: status must be one of verified, unverified, got 'maybe'"
    );
}

#[test]
fn a_user_template_directory_extends_the_builtins() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mine.toml"),
        "name = \"mine\"\ntitle = \"t\"\npriority = 99\n[extract]\nstrategy = \"anchors\"\n",
    )
    .unwrap();
    let ps = load_profiles(&[dir.path().to_string_lossy().into_owned()]).unwrap();
    assert_eq!(ps[0].name, "mine", "a higher priority must sort first");
    assert!(ps.iter().any(|p| p.name == FALLBACK));
}

#[test]
fn a_user_template_can_replace_a_builtin() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("apache.toml"),
        "name = \"apache-autoindex\"\ntitle = \"mine\"\n[extract]\nstrategy = \"anchors\"\n",
    )
    .unwrap();
    let ps = load_profiles(&[dir.path().to_string_lossy().into_owned()]).unwrap();
    assert_eq!(
        ps.iter()
            .find(|p| p.name == "apache-autoindex")
            .unwrap()
            .title,
        "mine"
    );
}

// ---------------------------------------------------------------- verified means verified

const VERIFIED_FIXTURES: &[(&str, &str)] = &[
    ("generic-structural", "custom_template.html"),
    ("apache-autoindex", "apache_table.html"),
    ("nginx-autoindex", "nginx.html"),
    ("lighttpd-dirlisting", "lighttpd.html"),
    ("nginx-json", "nginx_autoindex.json"),
    ("tiny-file-manager", "tiny_file_manager.html"),
    ("laravel-encoded-segment", "filemanager_encoded.html"),
    ("tree-dump", "tree_dump.txt"),
    ("ls-lr-dump", "ls_lr.txt"),
    ("find-dump", "find_list.txt"),
    ("sitemap-xml", "sitemap.xml"),
];

#[test]
fn every_verified_template_has_a_fixture() {
    let verified: HashSet<String> = profiles()
        .iter()
        .filter(|p| p.verified())
        .map(|p| p.name.clone())
        .collect();
    let tested: HashSet<String> = VERIFIED_FIXTURES
        .iter()
        .map(|(n, _)| n.to_string())
        .collect();
    assert_eq!(verified, tested);
}

#[test]
fn a_verified_template_reads_its_fixture() {
    for (name, fixture) in VERIFIED_FIXTURES {
        let url = match *name {
            "nginx-json" => "http://examplexyz.onion/files/",
            "tiny-file-manager" => "http://examplexyz.onion/index.php?p=files",
            "laravel-encoded-segment" => "http://examplexyz.onion/r/filemanager/TOK/dumps%2Fraw",
            _ => "http://examplexyz.onion/files/",
        };
        let content_type = if *name == "nginx-json" {
            "application/json"
        } else {
            "text/html"
        };
        let listing = read(name, fixture, url, "", content_type);
        assert!(listing.is_index, "{name} refused its own fixture");
        assert!(
            listing.total() > 0,
            "{name} found nothing in its own fixture"
        );
        assert_eq!(listing.profile.as_deref(), Some(*name));
        for entry in listing.entries() {
            assert!(!entry.name.is_empty(), "an entry with no name");
            assert!(
                entry.url.starts_with("http"),
                "unresolved URL: {}",
                entry.url
            );
            let bare = entry.name.trim_matches('.').to_lowercase();
            assert!(
                !["", "parent directory", ".."].contains(&bare.as_str()),
                "{entry:?}"
            );
        }
    }
}

// ---------------------------------------------------------------- per-family behaviour

#[test]
fn tiny_file_manager_addresses_children_by_query_parameter() {
    let url = "http://examplexyz.onion/index.php?p=files";
    let listing = read(
        "tiny-file-manager",
        "tiny_file_manager.html",
        url,
        "",
        "text/html",
    );
    assert_eq!(names(&listing.directories), set(&["archive", "incoming"]));
    assert_eq!(names(&listing.files), set(&["dump.sql.gz", "README.txt"]));
    assert!(listing
        .directories
        .iter()
        .all(|e| e.url.contains("p=files%2F") || e.url.contains("p=files/")));
    assert!(!listing.entries().any(|e| e.name == ".."));
    let dump = listing
        .files
        .iter()
        .find(|e| e.name == "dump.sql.gz")
        .unwrap();
    assert_eq!(dump.size_bytes, Some(512 * 1024 * 1024));
    let readme = listing
        .files
        .iter()
        .find(|e| e.name == "README.txt")
        .unwrap();
    assert_eq!(readme.size_bytes, Some((4.1f64 * 1024.0) as i64));
    assert_eq!(
        dump.download_url.as_deref(),
        Some("http://examplexyz.onion/index.php?p=files&dl=dump.sql.gz")
    );
    assert_eq!(dump.fetch_url(), dump.download_url.as_deref().unwrap());
    let structural = engine()
        .parse(
            &Page::new(url, &load("tiny_file_manager.html")).with_content_type("text/html"),
            Some(&by_name(FALLBACK)),
        )
        .unwrap();
    assert_eq!(structural.total(), 0);
}

#[test]
fn the_encoded_separator_file_manager_still_reads_structurally() {
    let listing = read(
        "laravel-encoded-segment",
        "filemanager_encoded.html",
        "http://examplexyz.onion/r/filemanager/TOK/dumps%2Fraw",
        "",
        "text/html",
    );
    assert_eq!(names(&listing.directories), set(&["archive", "incoming"]));
    assert_eq!(names(&listing.files), set(&["dump.sql.gz", "README.txt"]));
    assert!(listing.entries().all(|e| e.url.contains("dumps%2Fraw")));
}

#[test]
fn a_json_api_answer_reads_without_any_markup() {
    let listing = read(
        "alist",
        "alist_api.json",
        "http://examplexyz.onion/api/fs/list",
        "http://examplexyz.onion/",
        "application/json",
    );
    assert_eq!(names(&listing.directories), set(&["archive", "incoming"]));
    for entry in &listing.directories {
        let request = entry.listing_request();
        assert_eq!(request.method, "POST");
        assert!(request.url.ends_with("/api/fs/list"));
        assert!(request
            .body
            .unwrap_or_default()
            .contains(&format!("\"/{}\"", entry.name)));
    }
    assert!(listing
        .files
        .iter()
        .all(|e| e.download_url.as_deref().is_some_and(|d| d.contains("/d/"))));
}

#[test]
fn a_webdav_multistatus_reads_as_a_listing() {
    let listing = read(
        "webdav-propfind",
        "webdav_propfind.xml",
        "http://examplexyz.onion/files/",
        "",
        "application/xml",
    );
    let all: HashSet<String> = listing.entries().map(|e| e.name.clone()).collect();
    assert!(all.contains("archive") && all.contains("dump.sql.gz"));
    assert_eq!(listing.entries().filter(|e| e.name == "files").count(), 0);
    let dump = listing
        .files
        .iter()
        .find(|e| e.name == "dump.sql.gz")
        .unwrap();
    assert_eq!(dump.size_bytes, Some(536870912));
}

#[test]
fn a_bucket_listing_pages_on_its_continuation_token() {
    let listing = read(
        "s3-bucket-xml",
        "s3_bucket.xml",
        "http://examplexyz.onion/?list-type=2&prefix=files/",
        "",
        "application/xml",
    );
    assert_eq!(names(&listing.directories), set(&["archive", "incoming"]));
    assert_eq!(names(&listing.files), set(&["dump.sql.gz", "README.txt"]));
    assert!(
        !listing.more.is_empty(),
        "a truncated bucket listing queued no continuation"
    );
    assert!(listing.more[0].url.contains("1ueGcxLPRx1Tr"));
}

// ---------------------------------------------------------------- the guard and the match

const ONE_FILE: &str = concat!(
    "<html><head><title>archive</title>",
    "<link rel=\"stylesheet\" href=\"/theme/apaxy/style.css\"></head><body>",
    "<form action=\"/search\"><input name=\"q\"></form>",
    "<table><tr><td><a href=\"old.tar\">old.tar</a></td><td>512</td></tr></table>",
    "</body></html>"
);
const APPLICATION: &str = concat!(
    "<html><head><title>Welcome</title></head><body>",
    "<form action=\"/search\"><input name=\"q\"></form>",
    "<a href=\"/rules\">Rules</a><a href=\"/faq\">FAQ</a><a href=\"/login\">Log in</a>",
    "<a href=\"topic-1\">First topic</a><a href=\"topic-2\">Second topic</a>",
    "</body></html>"
);

fn html(body: &str, url: &str) -> Page {
    Page::new(url, body).with_content_type("text/html")
}

#[test]
fn a_matched_template_expands_a_directory_holding_one_file() {
    let listing = engine()
        .parse(
            &html(ONE_FILE, "http://h.onion/files/archive/"),
            Some(&by_name("fancyindex-theme")),
        )
        .unwrap();
    assert!(
        listing.confidence < INDEX_CONFIDENCE_THRESHOLD,
        "the fixture must be a hard one"
    );
    assert!(
        listing.is_index,
        "refused its own target at confidence {}",
        listing.confidence
    );
    assert_eq!(
        listing
            .files
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["old.tar"]
    );
}

#[test]
fn the_structural_reader_still_refuses_the_same_page() {
    let page = html(ONE_FILE, "http://h.onion/files/archive/");
    assert!(
        !engine()
            .parse(&page, Some(&by_name(FALLBACK)))
            .unwrap()
            .is_index
    );
}

#[test]
fn a_locked_profile_does_not_vouch_for_every_page_on_the_host() {
    let shared = engine();
    assert_eq!(
        shared.profile_for(&html(ONE_FILE, "http://h.onion/")).name,
        "fancyindex-theme"
    );
    let app = html(APPLICATION, "http://h.onion/a/");
    assert_eq!(
        shared.profile_for(&app).name,
        "fancyindex-theme",
        "the lock should hold"
    );
    assert!(
        !shared.parse(&app, None).unwrap().is_index,
        "but the application must still be refused"
    );
}

// ---------------------------------------------------------------- detection ranks

fn page(fixture: &str, url: &str, content_type: &str, headers: &[(&str, &str)]) -> Page {
    Page::new(url, &load(fixture))
        .with_content_type(content_type)
        .with_headers(
            headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
}

/// (fixture, url, content type, headers, the profile that should rank first)
type RankCase<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)], &'a str);

#[test]
fn a_fixture_ranks_its_own_profile_first() {
    let cases: &[RankCase] = &[
        (
            "apache_table.html",
            "http://h.onion/files/",
            "text/html",
            &[],
            "apache-autoindex",
        ),
        (
            "apache_pre.html",
            "http://h.onion/files/",
            "text/html",
            &[],
            "apache-autoindex",
        ),
        (
            "nginx.html",
            "http://h.onion/files/",
            "text/html",
            &[("Server", "nginx/1.24.0")],
            "nginx-autoindex",
        ),
        (
            "lighttpd.html",
            "http://h.onion/files/",
            "text/html",
            &[],
            "lighttpd-dirlisting",
        ),
        (
            "nginx_autoindex.json",
            "http://h.onion/files/",
            "application/json",
            &[],
            "nginx-json",
        ),
        (
            "tiny_file_manager.html",
            "http://h.onion/index.php?p=files",
            "text/html",
            &[],
            "tiny-file-manager",
        ),
        (
            "tree_dump.txt",
            "http://h.onion/List_of_files.txt",
            "text/plain",
            &[],
            "tree-dump",
        ),
        (
            "ls_lr.txt",
            "http://h.onion/listing.txt",
            "text/plain",
            &[],
            "ls-lr-dump",
        ),
        (
            "sitemap.xml",
            "http://h.onion/sitemap.xml",
            "application/xml",
            &[],
            "sitemap-xml",
        ),
        (
            "s3_bucket.xml",
            "http://h.onion/?list-type=2",
            "application/xml",
            &[],
            "s3-bucket-xml",
        ),
    ];
    let e = engine();
    for (fixture, url, ct, headers, expected) in cases {
        let p = page(fixture, url, ct, headers);
        let findings = rank(&e, &p);
        assert!(!findings.is_empty(), "{fixture} matched nothing at all");
        assert_eq!(findings[0].profile.name, *expected, "{fixture}");
        assert!(
            findings[0].usable(),
            "{expected} matched {fixture} but read nothing out of it"
        );
    }
}

#[test]
fn a_page_with_no_template_still_reads_structurally() {
    let e = engine();
    let p = page(
        "custom_template.html",
        "http://h.onion/files/sub/",
        "text/html",
        &[],
    );
    let findings = rank(&e, &p);
    let best = &findings[0];
    assert_eq!(best.profile.name, FALLBACK);
    assert!(best.usable() && best.directories == 2 && best.files == 2);
}

#[test]
fn an_application_ranks_nothing_usable() {
    let e = engine();
    let p = page(
        "not_an_index.html",
        "http://h.onion/files/sub/",
        "text/html",
        &[],
    );
    assert!(!rank(&e, &p).iter().any(|f| f.usable()));
}

#[test]
fn selection_is_locked_per_host() {
    let driver = engine();
    let first = driver.profile_for(&page(
        "tiny_file_manager.html",
        "http://h.onion/index.php?p=files",
        "text/html",
        &[],
    ));
    assert_eq!(first.name, "tiny-file-manager");
    let second = driver.profile_for(&page(
        "custom_template.html",
        "http://h.onion/index.php?p=x",
        "text/html",
        &[],
    ));
    assert_eq!(second.name, "tiny-file-manager");
    let other = driver.profile_for(&page(
        "apache_table.html",
        "http://other.onion/files/",
        "text/html",
        &[],
    ));
    assert_eq!(other.name, "apache-autoindex");
}

#[test]
fn a_forced_profile_skips_detection_entirely() {
    let driver = ListingEngine::new(profiles(), Some("alist"), false).unwrap();
    let p = page(
        "apache_table.html",
        "http://h.onion/files/",
        "text/html",
        &[],
    );
    assert_eq!(driver.profile_for(&p).name, "alist");
}

#[test]
fn an_unknown_forced_profile_is_refused_with_the_list() {
    let err = ListingEngine::new(profiles(), Some("nosuchthing"), false)
        .err()
        .unwrap();
    assert!(
        err.starts_with("unknown crawl profile 'nosuchthing'; have: "),
        "{err}"
    );
    assert!(err.contains(FALLBACK));
}

#[test]
fn the_report_names_the_command_to_run_next() {
    let seed = "http://h.onion/index.php?p=files";
    let e = engine();
    let p = page("tiny_file_manager.html", seed, "text/html", &[]);
    let text = render(&rank(&e, &p), seed, "");
    assert!(text.contains("--profile tiny-file-manager") && text.contains(seed));
}

#[test]
fn the_report_says_when_the_structural_reader_is_enough_and_when_nothing_read() {
    let seed = "http://h.onion/files/sub/";
    let e = engine();
    let p = page("custom_template.html", seed, "text/html", &[]);
    assert!(render(&rank(&e, &p), seed, "").contains("no --profile needed"));
    let p = page("not_an_index.html", seed, "text/html", &[]);
    assert!(render(&rank(&e, &p), seed, "").contains("No profile read this page as a listing"));
    let seed = "http://h.onion/?list-type=2";
    let p = page("s3_bucket.xml", seed, "application/xml", &[]);
    assert!(render(&rank(&e, &p), seed, "").contains("unverified"));
}
