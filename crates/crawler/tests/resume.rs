//! Ports of the resume cases in tests/test_crawl_local.py (the journal's own contract), plus
//! what the reference's own tests do not reach: damaged lines, the bytes Python tolerates, and
//! the request round-trip. Each journal is written as bytes so a test can say exactly what it holds.

use crawler::listing::PageRequest;
use crawler::resume::{describe, load, request_from_value, request_to_value, ResumeState};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn journal_dir(lines: &[&[u8]]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut body = Vec::new();
    for line in lines {
        body.extend_from_slice(line);
    }
    fs::write(dir.path().join("frontier.jsonl"), body).unwrap();
    dir
}

fn path_str(dir: &Path) -> String {
    dir.display().to_string()
}

#[test]
fn a_missing_journal_is_the_references_message() {
    let dir = tempfile::tempdir().unwrap();
    let err = load(&path_str(dir.path())).unwrap_err();
    assert!(err.starts_with("no frontier journal at "), "{err}");
    assert!(
        err.contains("a crawl can only be resumed from a run that wrote one"),
        "{err}"
    );
}

#[test]
fn admitted_and_done_are_read_and_duplicates_kept_once() {
    let dir = journal_dir(&[
        br#"{"k": "add", "url": "http://h/a/", "depth": 1, "parent": "http://h/", "request": null}"#,
        b"\n",
        br#"{"k": "add", "url": "http://h/b/", "depth": 1, "parent": "http://h/", "request": null}"#,
        b"\n",
        br#"{"k": "done", "url": "http://h/a/"}"#,
        b"\n",
        // A replayed admission: kept once, first copy wins.
        br#"{"k": "add", "url": "http://h/a/", "depth": 9, "parent": null, "request": null}"#,
        b"\n",
    ]);
    let state = load(&path_str(dir.path())).unwrap();
    let urls: Vec<&str> = state
        .admitted
        .iter()
        .map(|r| r["url"].as_str().unwrap())
        .collect();
    assert_eq!(urls, vec!["http://h/a/", "http://h/b/"]);
    assert_eq!(state.admitted[0]["depth"], json!(1));
    assert_eq!(state.done.len(), 1);
    let pending: Vec<&str> = state
        .pending()
        .iter()
        .map(|r| r["url"].as_str().unwrap())
        .collect();
    assert_eq!(pending, vec!["http://h/b/"]);
    assert_eq!(
        describe(&state, "/x"),
        "resuming from /x: 2 directory(ies) known, 1 already done, 1 to crawl"
    );
}

#[test]
fn a_cut_last_line_is_skipped_and_the_rest_is_kept() {
    // A process killed mid-write leaves a partial last record. Losing the whole resume over it
    // would defeat the point of journalling per line.
    let dir = journal_dir(&[
        br#"{"k": "add", "url": "http://h/a/", "depth": 1, "parent": null, "request": null}"#,
        b"\n",
        br#"{"k": "add", "url": "http://h/b/", "de"#,
    ]);
    let state = load(&path_str(dir.path())).unwrap();
    assert_eq!(state.admitted.len(), 1);
}

#[test]
fn every_kind_of_damaged_line_is_skipped_and_the_others_survive() {
    let dir = journal_dir(&[
        b"not json at all\n",
        b"[1, 2, 3]\n", // a list: the reference would crash on it, here it is damage
        b"42\n",
        b"NaN\n", // Python's json accepts it; it is not a record
        br#"{"k": "add"}"#,
        b"\n", // no url
        br#"{"k": "add", "url": ""}"#,
        b"\n",
        br#"{"k": "add", "url": 7}"#,
        b"\n",
        br#"{"k": "bogus", "url": "http://h/x/"}"#,
        b"\n",
        br#"{"url": "http://h/y/"}"#,
        b"\n",
        b"   \n\n",     // blank lines are not damage
        b"\x1c\x85 \n", // only Python-whitespace: blank after strip
        br#"{"k": "add", "url": "http://h/ok/", "depth": 2, "parent": null, "request": null}"#,
        b"\n",
    ]);
    let state = load(&path_str(dir.path())).unwrap();
    let urls: Vec<&str> = state
        .admitted
        .iter()
        .map(|r| r["url"].as_str().unwrap())
        .collect();
    assert_eq!(urls, vec!["http://h/ok/"]);
}

#[test]
fn a_line_that_is_not_utf8_is_one_damaged_record_not_a_failed_load() {
    // The reference reads strictly and lets UnicodeDecodeError out of load(), which also loses a
    // journal cut inside a multi-byte character. Here the bad line is skipped and the rest kept.
    let dir = journal_dir(&[
        br#"{"k": "add", "url": "http://h/a/", "depth": 1, "parent": null, "request": null}"#,
        b"\n",
        b"{\"k\": \"add\", \"url\": \"http://h/\xff/\"}\n",
        br#"{"k": "add", "url": "http://h/c/", "depth": 1, "parent": null, "request": null}"#,
        b"\n",
        b"{\"k\": \"add\", \"url\": \"http://h/\xe2\x82",
    ]);
    let state = load(&path_str(dir.path())).unwrap();
    let urls: Vec<&str> = state
        .admitted
        .iter()
        .map(|r| r["url"].as_str().unwrap())
        .collect();
    assert_eq!(urls, vec!["http://h/a/", "http://h/c/"]);
}

#[test]
fn a_lone_carriage_return_ends_a_line_as_it_does_in_python() {
    // Python reads in universal-newline mode: "\r" and "\r\n" both end a line.
    let dir = journal_dir(&[
        br#"{"k": "done", "url": "http://h/a/"}"#,
        b"\r",
        br#"{"k": "add", "url": "http://h/b/", "depth": 1, "parent": null, "request": null}"#,
        b"\r\n",
    ]);
    let state = load(&path_str(dir.path())).unwrap();
    assert!(state.done.contains("http://h/a/"));
    assert_eq!(state.admitted.len(), 1);
}

#[test]
fn unicode_separators_inside_a_record_do_not_end_it() {
    // json.dumps(ensure_ascii=False) writes U+2028 raw; Python's line iterator does not split on it.
    let line = "{\"k\": \"add\", \"url\": \"http://h/a\u{2028}b/\", \"depth\": 1, \"parent\": null, \"request\": null}\n";
    let dir = journal_dir(&[line.as_bytes()]);
    let state = load(&path_str(dir.path())).unwrap();
    assert_eq!(state.admitted[0]["url"], json!("http://h/a\u{2028}b/"));
}

#[test]
fn a_record_written_by_python_is_read_back_unchanged() {
    // Python's writer, from CrawlReport: json.dumps(record, ensure_ascii=False, default=str).
    let python_line = "{\"k\": \"add\", \"url\": \"http://h/%C3%A9t%C3%A9/\\u00e9\\ud83d\\ude00\", \"depth\": 3, \"parent\": \"http://h/\", \"request\": {\"url\": \"http://h/api\", \"method\": \"POST\", \"headers\": [[\"Content-Type\", \"application/json\"]], \"body\": \"{\\\"path\\\": \\\"/\\u00e9\\\"}\", \"profile\": \"alist\", \"path\": \"/\\u00e9\", \"endpoint\": true}}\n";
    let dir = journal_dir(&[python_line.as_bytes()]);
    let state = load(&path_str(dir.path())).unwrap();
    let record = &state.admitted[0];
    assert_eq!(record["depth"], json!(3));
    let request = request_from_value(record.get("request")).unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(request.body.as_deref(), Some("{\"path\": \"/\u{e9}\"}"));
    assert!(request.endpoint);
}

#[test]
fn a_request_round_trips_through_the_journal() {
    let request = PageRequest {
        method: "POST".into(),
        headers: vec![("B".into(), "2".into()), ("A".into(), "1".into())],
        body: Some(String::new()),
        profile: Some("alist".into()),
        path: Some("/pub".into()),
        endpoint: true,
        ..PageRequest::get("http://h/api/fs/list")
    };
    let value = request_to_value(Some(&request));
    assert_eq!(
        value.to_string(),
        r#"{"url":"http://h/api/fs/list","method":"POST","headers":[["B","2"],["A","1"]],"body":"","profile":"alist","path":"/pub","endpoint":true}"#
    );
    assert_eq!(request_from_value(Some(&value)), Some(request));
}

#[test]
fn a_plain_get_needs_no_record() {
    assert_eq!(request_to_value(None), Value::Null);
    assert_eq!(request_from_value(None), None);
    assert_eq!(request_from_value(Some(&Value::Null)), None);
    assert_eq!(request_from_value(Some(&json!({}))), None);
}

#[test]
fn a_request_missing_its_optional_fields_gets_the_references_defaults() {
    let request = request_from_value(Some(&json!({"url": "http://h/x/"}))).unwrap();
    assert_eq!(request.method, "GET");
    assert!(request.headers.is_empty());
    assert_eq!(request.body, None);
    assert!(!request.endpoint);
}

#[test]
fn an_empty_state_has_nothing_pending() {
    assert!(ResumeState::default().pending().is_empty());
}
