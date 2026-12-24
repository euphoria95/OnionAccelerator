//! tests/test_index_cli.py: the actions, through the index CLI's own entry point. The tests
//! that go through the program's command line are in parity/index_parity.sh.

mod support;

use index::cli;
use index::fetch::{Engine, FetchResult};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use support::*;

const FILES: &[(&str, Option<i64>)] = &[
    ("/it/id_rsa", Some(1700)),
    ("/hr/payroll_2024.xlsx", Some(5000)),
    ("/pub/holiday.jpg", Some(9)),
];

fn files() -> Vec<F> {
    FILES.iter().map(|(p, s)| f(p, *s)).collect()
}

struct Out {
    code: i32,
    out: String,
    err: String,
}

fn run(db: &Path, argv: &[&str]) -> Out {
    run_with(db, argv, None)
}

fn run_with(db: &Path, argv: &[&str], hooks: Option<&dyn Engine>) -> Out {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = cli::main(&argv, Some(db.to_str().unwrap()), hooks, &mut out, &mut err);
    Out {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn db(dir: &Path) -> PathBuf {
    dir.join("idx").join("index.db")
}

// ----------------------------------------------------------------------- the actions

#[test]
fn ingest_reports_what_it_added_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    let r = run(&db(tmp.path()), &["ingest", job.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("run1") && r.out.contains("7 new") && r.out.contains("hit"),
        "{}",
        r.out
    );
    let again = run(&db(tmp.path()), &["ingest", job.to_str().unwrap()]);
    assert_eq!(again.code, 0);
    assert!(again.out.contains("0 new"), "{}", again.out);
}

#[test]
fn ingest_takes_several_paths_and_a_scope_file() {
    let tmp = tempfile::tempdir().unwrap();
    let a = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/shares/Example Corp/a.txt", Some(1))],
        &[],
        "completed",
        0,
    );
    let b = write_crawl_dir(
        tmp.path(),
        "run2",
        HOST_A,
        &[f("/shares/Example Corp/a.txt", Some(1))],
        &[],
        "completed",
        1000,
    );
    let scope = tmp.path().join("scope.toml");
    std::fs::write(&scope, "[scope]\norganisations = [\"Example Corp\"]\n").unwrap();
    let r = run(
        &db(tmp.path()),
        &[
            "ingest",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--scope",
            scope.to_str().unwrap(),
        ],
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(
        r.out.contains("run1") && r.out.contains("run2"),
        "{}",
        r.out
    );
    let hits = run(&db(tmp.path()), &["hits", "--min-score", "1"]);
    assert!(
        hits.out.contains("scope:organisation:Example Corp"),
        "{}",
        hits.out
    );
}

#[test]
fn ingest_of_tree_output_needs_to_be_told_the_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let nd = write_ndjson(
        &tmp.path().join("t.nd"),
        &tree_entries(&[("a.txt", Some(1), "file")]),
    );
    let r = run(&db(tmp.path()), &["ingest", nd.to_str().unwrap()]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("archive-url"), "{}", r.err);
    let ok = run(
        &db(tmp.path()),
        &[
            "ingest",
            nd.to_str().unwrap(),
            "--archive-url",
            &format!("http://{HOST_A}/x/b.7z"),
            "--job-id",
            "tree1",
        ],
    );
    assert_eq!(ok.code, 0, "{}", ok.err);
    assert!(ok.out.contains("tree1"), "{}", ok.out);
}

#[test]
fn ingest_of_a_missing_path_fails_clearly() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("nope");
    let r = run(&db(tmp.path()), &["ingest", missing.to_str().unwrap()]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("nope"), "{}", r.err);
}

#[test]
fn diff_prints_added_removed_and_resized() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let r1 = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/a", Some(1)), f("/b", Some(2))],
        &[],
        "completed",
        0,
    );
    let r2 = write_crawl_dir(
        tmp.path(),
        "run2",
        HOST_A,
        &[f("/a", Some(9)), f("/c", Some(3))],
        &[],
        "completed",
        1000,
    );
    run(&d, &["ingest", r1.to_str().unwrap()]);
    run(&d, &["ingest", r2.to_str().unwrap()]);
    let text = run(&d, &["diff", "--target", HOST_A]);
    assert_eq!(text.code, 0, "{}", text.err);
    assert!(
        text.out.contains("+ /c")
            && text.out.contains("- /b")
            && text.out.contains("~ /a")
            && text.out.contains("1 -> 9"),
        "{}",
        text.out
    );
    let js = run(
        &d,
        &[
            "diff", "--target", HOST_A, "--since", "run1", "--format", "json",
        ],
    );
    let data: Value = serde_json::from_str(&js.out).unwrap();
    let added: Vec<&str> = data["added"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(added, vec!["/c"]);
    assert_eq!(
        (data["since"].as_str(), data["until"].as_str()),
        (Some("run1"), Some("run2"))
    );
}

#[test]
fn diff_with_one_sighting_is_a_clear_error() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let r1 = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/a", Some(1))],
        &[],
        "completed",
        0,
    );
    run(&d, &["ingest", r1.to_str().unwrap()]);
    let r = run(&d, &["diff", "--target", HOST_A]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("only one"), "{}", r.err);
}

#[test]
fn search_and_hits_and_runs_and_target() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let s = run(&d, &["search", "payroll"]);
    assert!(
        s.code == 0 && s.out.contains("/hr/payroll_2024.xlsx"),
        "{}",
        s.out
    );
    let h = run(&d, &["hits", "--min-score", "50"]);
    assert!(!h.out.contains("holiday"), "{}", h.out);
    let r = run(&d, &["runs"]);
    assert!(
        r.out.contains("run1") && r.out.contains("completed"),
        "{}",
        r.out
    );
    let t = run(
        &d,
        &[
            "target",
            HOST_A,
            "--label",
            "Case 12",
            "--victim",
            "Example Corp",
            "--group",
            "tier-1",
        ],
    );
    assert_eq!(t.code, 0, "{}", t.err);
    let hj = run(&d, &["hits", "--min-score", "50", "--format", "json"]);
    let rows: Value = serde_json::from_str(&hj.out).unwrap();
    assert_eq!(rows[0]["label"], "Case 12");
}

#[test]
fn a_path_is_a_valid_search_and_a_malformed_raw_query_is_a_usage_error() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let s = run(&d, &["search", "/hr/payroll-2024"]);
    assert!(
        s.code == 0 && s.out.contains("/hr/payroll_2024.xlsx"),
        "{}",
        s.out
    );
    let bad = run(&d, &["search", "--fts", "\"unterminated"]);
    assert_eq!(bad.code, 2);
    assert!(bad.err.to_lowercase().contains("search"), "{}", bad.err);
}

#[test]
fn rescore_applies_a_new_scope_to_what_is_already_indexed() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/shares/Example Corp/a", Some(1))],
        &[],
        "completed",
        0,
    );
    run(&d, &["ingest", job.to_str().unwrap()]);
    let scope = tmp.path().join("scope.toml");
    std::fs::write(&scope, "[scope]\norganisations = [\"Example Corp\"]\n").unwrap();
    let r = run(&d, &["rescore", "--scope", scope.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("rescored"), "{}", r.out);
    assert!(run(&d, &["hits", "--min-score", "1"])
        .out
        .contains("scope:organisation"));
}

#[test]
fn export_to_stdout_and_to_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let csv = run(&d, &["export", "--format", "csv", "--min-score", "50"]);
    assert!(
        csv.code == 0 && csv.out.starts_with("score,host,"),
        "{}",
        csv.out
    );
    let target = tmp.path().join("hits.jsonl");
    let t = target.to_str().unwrap();
    let to_file = run(
        &d,
        &[
            "export",
            "--format",
            "jsonl",
            "--min-score",
            "50",
            "--out",
            t,
        ],
    );
    assert_eq!(to_file.code, 0, "{}", to_file.err);
    assert!(target.exists());
    let again = run(&d, &["export", "--format", "jsonl", "--out", t]);
    assert_eq!(again.code, 1);
    assert!(again.err.contains("exists"), "{}", again.err);
    assert_eq!(run(&d, &["export", "--format", "stix"]).code, 2);
}

#[test]
fn an_unknown_action_and_a_missing_one() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    assert_eq!(run(&d, &["frobnicate"]).code, 2);
    let none = run(&d, &[]);
    assert_eq!(none.code, 2);
    assert!(none.err.contains("ingest"), "{}", none.err);
}

#[test]
fn fetch_needs_the_programs_engine_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let r = run(&d, &["fetch", "--min-score", "50"]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("engine"), "{}", r.err);
}

/// An engine that records what it was asked, and must never be asked to download.
#[derive(Default)]
struct Forbidden {
    calls: RefCell<Vec<String>>,
}

impl Engine for Forbidden {
    fn download(&self, urls: &[String], _p: bool) -> Result<Vec<FetchResult>, String> {
        self.calls.borrow_mut().push(format!("dl {}", urls.len()));
        Ok(vec![])
    }
    fn extract(&self, _a: &str, _m: &str, _d: &Path, _x: i64) -> Result<bool, String> {
        self.calls.borrow_mut().push("ex".into());
        Ok(true)
    }
    fn out_dir(&self) -> String {
        "dl".into()
    }
}

#[test]
fn fetch_dry_run_lists_without_downloading() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let engine = Forbidden::default();
    let r = run_with(
        &d,
        &["fetch", "--min-score", "50", "--dry-run"],
        Some(&engine),
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(engine.calls.borrow().is_empty());
    assert!(
        r.out.contains("/it/id_rsa") && r.out.contains("would fetch"),
        "{}",
        r.out
    );
}

#[test]
fn fetch_with_no_proxy_is_an_error_message_not_a_traceback() {
    struct NoProxies;
    impl Engine for NoProxies {
        fn download(&self, _: &[String], _: bool) -> Result<Vec<FetchResult>, String> {
            Err("no usable SOCKS5 proxy: start a farm".into())
        }
        fn extract(&self, _: &str, _: &str, _: &Path, _: i64) -> Result<bool, String> {
            Err("no usable SOCKS5 proxy: start a farm".into())
        }
        fn out_dir(&self) -> String {
            "dl".into()
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let r = run_with(&d, &["fetch", "--min-score", "50"], Some(&NoProxies));
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no usable SOCKS5 proxy"), "{}", r.err);
}

#[test]
fn fetch_requires_a_threshold() {
    let tmp = tempfile::tempdir().unwrap();
    let r = run(&db(tmp.path()), &["fetch"]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("min-score"), "{}", r.err);
}

// ----------------------------------------------------------------------- argument errors

#[test]
fn usage_errors_are_argparses_words_and_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let cases: &[(&[&str], &str)] = &[
        (&["fetch", "--min-score", "x"], "--mode index fetch: argument --min-score: invalid int value: 'x'"),
        (&["fetch", "--min-score"], "--mode index fetch: argument --min-score: expected one argument"),
        (&["fetch", "--min-score", "5", "--m", "3"], "--mode index fetch: ambiguous option: --m could match --min-score, --max-fetch"),
        (&["search", "x", "--format", "xml"], "--mode index search: argument --format: invalid choice: 'xml' (choose from 'text', 'json')"),
        (&["runs", "extra"], "--mode index runs: unrecognized arguments: extra"),
        (&["live"], "--mode index live: the following arguments are required: --stream-url"),
        (&["target"], "--mode index target: the following arguments are required: host"),
        (&["--bogus"], "--mode index: unknown action '--bogus'; choose one of: ingest, live, diff, search, hits, runs, target, rescore, export, fetch"),
    ];
    for (argv, want) in cases {
        let r = run(&d, argv);
        assert_eq!(r.code, 2, "{argv:?}: {}", r.err);
        assert_eq!(r.err.trim_end(), *want, "{argv:?}");
    }
}

#[test]
fn options_take_the_equals_form_and_any_unique_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    run(&d, &["ingest", job.to_str().unwrap()]);
    let r = run(&d, &["hits", "--min=50", "--lim=5", "--format=json"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let rows: Value = serde_json::from_str(&r.out).unwrap();
    assert!(rows.as_array().unwrap().len() <= 5);
    let dash = run(&d, &["search", "--", "payroll"]);
    assert!(dash.out.contains("payroll"), "{}", dash.out);
}

#[test]
fn json_output_is_python_json() {
    let tmp = tempfile::tempdir().unwrap();
    let d = db(tmp.path());
    let job = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/a/näme.bin", Some(1))],
        &[],
        "completed",
        0,
    );
    run(&d, &["ingest", job.to_str().unwrap()]);
    let r = run(&d, &["search", "name"]);
    assert!(r.out.contains("/a/näme.bin"), "{}", r.out);
    let j = run(&d, &["search", "--format", "json", "name"]);
    assert!(j.out.starts_with("[{\"id\": 3, \"host\": "), "{}", j.out);
    assert!(
        j.out.contains("\\u00e4"),
        "ASCII escapes, as json.dumps writes them: {}",
        j.out
    );
    let _ = json!(null);
}
