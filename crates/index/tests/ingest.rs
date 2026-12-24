//! tests/test_index_ingest.py: reading crawl and tree output into the index, offline and
//! idempotently. The real-crawl test stays with the Python reference: it needs its crawler.

mod support;

use index::ingest::{ingest_dir, ingest_ndjson, IngestError, Ingester};
use index::rules::load_rules;
use index::store::Index;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use support::*;

fn open(dir: &Path) -> Index {
    Index::open(Some(dir.join("idx").join("index.db").to_str().unwrap())).unwrap()
}

fn files() -> Vec<F> {
    vec![
        f("/pub/readme.txt", Some(120)),
        fm("/pub/data/report.xlsx", Some(5000), "2025-03-04 10:00"),
        f("/top.bin", None),
    ]
}

fn q(ix: &Index, sql: &str) -> Vec<Vec<Value>> {
    rows(ix, sql)
}

fn s(v: &str) -> Value {
    json!(v)
}

// ----------------------------------------------------------------------- one run

#[test]
fn a_crawl_directory_becomes_a_run_a_target_and_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    let summary = ingest_dir(&ix, job.to_str().unwrap(), &load_rules(None, &[]).unwrap()).unwrap();

    assert_eq!(summary.job_id.as_deref(), Some("run1"));
    assert_eq!(summary.entries_new, 6);
    assert_eq!(
        q(
            &ix,
            "SELECT job_id, mode, source, stopped_because FROM runs"
        ),
        vec![vec![s("run1"), s("crawl"), s("crawl"), s("completed")]]
    );
    assert_eq!(
        q(&ix, "SELECT host, label, grp, victim FROM targets"),
        vec![vec![s(HOST_A), Value::Null, Value::Null, Value::Null]]
    );
    let mut paths: Vec<String> = q(&ix, "SELECT path FROM entries")
        .iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "/",
            "/pub",
            "/pub/data",
            "/pub/data/report.xlsx",
            "/pub/readme.txt",
            "/top.bin"
        ]
    );
    let report = q(
        &ix,
        "SELECT name, size, mtime_text, kind, source, fetch_url FROM entries WHERE path='/pub/data/report.xlsx'",
    );
    assert_eq!(
        report,
        vec![vec![
            s("report.xlsx"),
            json!(5000),
            s("2025-03-04 10:00"),
            s("file"),
            s("crawl"),
            s(&format!("http://{HOST_A}/pub/data/report.xlsx")),
        ]]
    );
    assert_eq!(
        q(&ix, "SELECT size FROM entries WHERE path='/top.bin'"),
        vec![vec![Value::Null]],
        "an unknown size stays unknown, not 0"
    );
    let pubdir = q(&ix, "SELECT kind, size FROM entries WHERE path='/pub'");
    assert_eq!(pubdir, vec![vec![s("dir"), Value::Null]]);
}

#[test]
fn a_download_url_that_differs_from_the_browse_url_is_what_fetch_uses() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let extra = vec![file_record_at(
        HOST_A,
        "/fm/view/a.zip",
        Some(10),
        DEFAULT_MTIME,
        0,
        Some(&format!("http://{HOST_A}/fm/get?id=a.zip")),
    )];
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &[], &extra, "completed", 0);
    ingest_dir(&ix, job.to_str().unwrap(), &load_rules(None, &[]).unwrap()).unwrap();
    assert_eq!(
        q(
            &ix,
            "SELECT fetch_url FROM entries WHERE path='/fm/view/a.zip'"
        ),
        vec![vec![s(&format!("http://{HOST_A}/fm/get?id=a.zip"))]]
    );
}

#[test]
fn runs_are_timed_from_the_records_not_from_the_clock() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    ingest_dir(&ix, job.to_str().unwrap(), &load_rules(None, &[]).unwrap()).unwrap();
    let row = q(&ix, "SELECT started_at, finished_at FROM runs");
    assert_eq!(row[0][0], s("2026-11-10T00:00:00Z"));
    assert!(row[0][1].as_str().unwrap() > "2026-11-10T00:00:00Z");
}

#[test]
fn a_directory_without_stats_json_is_still_ingested() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    fs::remove_file(job.join("stats.json")).unwrap();
    ingest_dir(&ix, job.to_str().unwrap(), &load_rules(None, &[]).unwrap()).unwrap();
    assert_eq!(
        q(&ix, "SELECT job_id, stopped_because FROM runs"),
        vec![vec![s("run1"), Value::Null]]
    );
}

#[test]
fn hostile_records_do_not_break_the_ingest() {
    use std::io::Write;
    // A listing can say anything; one bad line must not lose the other thousand.
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    let mut listing = fs::OpenOptions::new()
        .append(true)
        .open(job.join("listing.jsonl"))
        .unwrap();
    writeln!(listing, "this is not json").unwrap();
    writeln!(listing, "{}", json!({"url": 12, "path": null})).unwrap();
    writeln!(
        listing,
        "{}",
        file_record(HOST_A, &format!("/x{}", "y".repeat(5000)), Some(1))
    )
    .unwrap();
    writeln!(listing, "{}", file_record(HOST_A, "/ok.bin", Some(-5))).unwrap();
    writeln!(listing, "{}", file_record(HOST_A, "/nul\u{0}name", Some(1))).unwrap();
    drop(listing);
    let summary = ingest_dir(&ix, job.to_str().unwrap(), &load_rules(None, &[]).unwrap()).unwrap();
    assert!(summary.skipped >= 2, "skipped {}", summary.skipped);
    let paths: Vec<String> = q(&ix, "SELECT path FROM entries")
        .iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect();
    assert!(paths.iter().any(|p| p == "/pub/readme.txt"));
    assert!(paths.iter().any(|p| p == "/ok.bin"));
    assert_eq!(
        q(&ix, "SELECT size FROM entries WHERE path='/ok.bin'"),
        vec![vec![Value::Null]],
        "a negative size is not a size"
    );
}

#[test]
fn a_missing_directory_is_an_error_not_an_empty_run() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let missing = tmp.path().join("nope");
    let err = ingest_dir(
        &ix,
        missing.to_str().unwrap(),
        &load_rules(None, &[]).unwrap(),
    )
    .unwrap_err();
    assert!(matches!(err, IngestError::NotFound(_)), "{err:?}");
    assert_eq!(q(&ix, "SELECT COUNT(*) FROM runs"), vec![vec![json!(0)]]);
}

// ----------------------------------------------------------------------- idempotent

#[test]
fn ingesting_the_same_run_twice_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    ingest_dir(&ix, job.to_str().unwrap(), &rules).unwrap();
    let first = dump(&ix);
    let again = ingest_dir(&ix, job.to_str().unwrap(), &rules).unwrap();
    assert_eq!(dump(&ix), first);
    assert_eq!(again.entries_new, 0);
}

#[test]
fn an_old_run_ingested_again_after_a_newer_one_changes_nothing() {
    // Idempotence must hold for run 1 even once run 2 has moved last_run past it.
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let old = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    let mut newer = files();
    newer.push(f("/added.txt", Some(1)));
    let new = write_crawl_dir(tmp.path(), "run2", HOST_A, &newer, &[], "completed", 1000);
    ingest_dir(&ix, old.to_str().unwrap(), &rules).unwrap();
    ingest_dir(&ix, new.to_str().unwrap(), &rules).unwrap();
    let before = dump(&ix);
    ingest_dir(&ix, old.to_str().unwrap(), &rules).unwrap();
    assert_eq!(dump(&ix), before);
}

#[test]
fn a_partly_ingested_run_is_completed_by_ingesting_it_again() {
    let tmp = tempfile::tempdir().unwrap();
    let rules = load_rules(None, &[]).unwrap();
    let ix = open(tmp.path());
    let job = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    {
        let mut ing = Ingester::new(&ix, &rules);
        for (kind, data) in crawl_events(&job).into_iter().take(3) {
            ing.apply("run1", &kind, &data).unwrap();
        }
        ing.flush().unwrap();
    }
    ingest_dir(&ix, job.to_str().unwrap(), &rules).unwrap();
    let full = dump(&ix);

    let other_dir = tmp.path().join("other");
    let other = Index::open(Some(other_dir.join("index.db").to_str().unwrap())).unwrap();
    ingest_dir(&other, job.to_str().unwrap(), &rules).unwrap();
    assert_eq!(dump(&other), full);
}

// ----------------------------------------------------------------------- across runs

#[test]
fn a_second_run_extends_what_it_saw_again_and_adds_what_is_new() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let r1 = write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0);
    let mut more = files();
    more.push(f("/new.txt", Some(7)));
    let r2 = write_crawl_dir(tmp.path(), "run2", HOST_A, &more, &[], "completed", 1000);
    ingest_dir(&ix, r1.to_str().unwrap(), &rules).unwrap();
    ingest_dir(&ix, r2.to_str().unwrap(), &rules).unwrap();

    assert_eq!(
        q(
            &ix,
            "SELECT fr.job_id, lr.job_id FROM entries e JOIN runs fr ON fr.id=e.first_run \
               JOIN runs lr ON lr.id=e.last_run WHERE e.path='/pub/readme.txt'"
        ),
        vec![vec![s("run1"), s("run2")]]
    );
    assert_eq!(
        q(
            &ix,
            "SELECT fr.job_id, lr.job_id FROM entries e JOIN runs fr ON fr.id=e.first_run \
               JOIN runs lr ON lr.id=e.last_run WHERE e.path='/new.txt'"
        ),
        vec![vec![s("run2"), s("run2")]]
    );
    // Seen at the same size in consecutive runs: one segment, not two.
    assert_eq!(
        q(
            &ix,
            "SELECT r.job_id, v.size, lr.job_id FROM entry_versions v \
               JOIN runs r ON r.id=v.run_id JOIN runs lr ON lr.id=v.last_run \
               WHERE v.entry_id=(SELECT id FROM entries WHERE path='/pub/readme.txt')"
        ),
        vec![vec![s("run1"), json!(120), s("run2")]]
    );
}

#[test]
fn a_changed_size_starts_a_new_segment_and_updates_the_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let r1 = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/a.bin", Some(10))],
        &[],
        "completed",
        0,
    );
    let r2 = write_crawl_dir(
        tmp.path(),
        "run2",
        HOST_A,
        &[f("/a.bin", Some(99))],
        &[],
        "completed",
        1000,
    );
    ingest_dir(&ix, r1.to_str().unwrap(), &rules).unwrap();
    ingest_dir(&ix, r2.to_str().unwrap(), &rules).unwrap();
    assert_eq!(
        q(&ix, "SELECT size FROM entries WHERE path='/a.bin'"),
        vec![vec![json!(99)]]
    );
    assert_eq!(
        q(
            &ix,
            "SELECT r.job_id, v.size, lr.job_id FROM entry_versions v \
               JOIN runs r ON r.id=v.run_id JOIN runs lr ON lr.id=v.last_run \
               WHERE v.entry_id=(SELECT id FROM entries WHERE path='/a.bin') ORDER BY v.run_id"
        ),
        vec![
            vec![s("run1"), json!(10), s("run1")],
            vec![s("run2"), json!(99), s("run2")]
        ]
    );
}

#[test]
fn an_entry_that_vanishes_and_returns_gets_a_second_segment() {
    // Without this a diff would call a file present in the run it was missing from.
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let r1 = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/a.bin", Some(10))],
        &[],
        "completed",
        0,
    );
    let r2 = write_crawl_dir(
        tmp.path(),
        "run2",
        HOST_A,
        &[f("/b.bin", Some(1))],
        &[],
        "completed",
        1000,
    );
    let r3 = write_crawl_dir(
        tmp.path(),
        "run3",
        HOST_A,
        &[f("/a.bin", Some(10))],
        &[],
        "completed",
        2000,
    );
    for r in [&r1, &r2, &r3] {
        ingest_dir(&ix, r.to_str().unwrap(), &rules).unwrap();
    }
    assert_eq!(
        q(
            &ix,
            "SELECT r.job_id, v.size, lr.job_id FROM entry_versions v \
               JOIN runs r ON r.id=v.run_id JOIN runs lr ON lr.id=v.last_run \
               WHERE v.entry_id=(SELECT id FROM entries WHERE path='/a.bin') ORDER BY v.run_id"
        ),
        vec![
            vec![s("run1"), json!(10), s("run1")],
            vec![s("run3"), json!(10), s("run3")]
        ]
    );
}

#[test]
fn two_targets_in_one_run_are_tracked_separately() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let a = write_crawl_dir(
        tmp.path(),
        "run1",
        HOST_A,
        &[f("/x.bin", Some(1))],
        &[],
        "completed",
        0,
    );
    ingest_dir(&ix, a.to_str().unwrap(), &rules).unwrap();
    // A run that crawled B only must not look like it removed A's files.
    let b = write_crawl_dir(
        tmp.path(),
        "run2",
        HOST_B,
        &[f("/y.bin", Some(2))],
        &[],
        "completed",
        1000,
    );
    ingest_dir(&ix, b.to_str().unwrap(), &rules).unwrap();
    assert_eq!(
        q(
            &ix,
            "SELECT t.host, r.job_id FROM run_targets rt JOIN targets t ON t.id=rt.target_id \
               JOIN runs r ON r.id=rt.run_id ORDER BY 1"
        ),
        vec![vec![s(HOST_A), s("run1")], vec![s(HOST_B), s("run2")]]
    );
    assert_eq!(
        q(&ix, "SELECT lr.job_id FROM entries e JOIN runs lr ON lr.id=e.last_run WHERE e.path='/x.bin'"),
        vec![vec![s("run1")]]
    );
}

// ----------------------------------------------------------------------- archives

const ARCHIVE_HOST: &str = HOST_A;

fn archive() -> String {
    format!("http://{ARCHIVE_HOST}/dumps/backup.7z")
}

#[test]
fn tree_output_is_indexed_under_its_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let nd = write_ndjson(
        &tmp.path().join("tree.ndjson"),
        &tree_entries(&[
            ("docs", Some(0), "dir"),
            ("docs/plan.docx", Some(4096), "file"),
            ("docs/notes.txt", Some(12), "file"),
            ("top.cfg", Some(7), "file"),
        ]),
    );
    let summary = ingest_ndjson(
        &ix,
        nd.to_str().unwrap(),
        &archive(),
        Some("tree1"),
        &rules,
        None,
        None,
    )
    .unwrap();
    assert_eq!(summary.entries_new, 5);
    assert_eq!(
        q(&ix, "SELECT name, size, kind, source, fetch_url FROM entries WHERE path='/dumps/backup.7z!/docs/plan.docx'"),
        vec![vec![s("plan.docx"), json!(4096), s("file"), s("tree"), s(&archive())]]
    );
    assert_eq!(
        q(
            &ix,
            "SELECT kind FROM entries WHERE path='/dumps/backup.7z!/docs'"
        ),
        vec![vec![s("dir")]]
    );
    assert_eq!(
        q(
            &ix,
            "SELECT kind, source FROM entries WHERE path='/dumps/backup.7z!'"
        ),
        vec![vec![s("dir"), s("tree")]],
        "the archive's own root"
    );
    assert_eq!(
        q(&ix, "SELECT mode, source FROM runs"),
        vec![vec![s("tree"), s("tree")]]
    );
    assert_eq!(q(&ix, "SELECT host FROM targets"), vec![vec![s(HOST_A)]]);
}

#[test]
fn tree_ingest_is_idempotent_and_survives_a_torn_last_line() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let nd = write_ndjson(
        &tmp.path().join("tree.ndjson"),
        &tree_entries(&[("a.txt", Some(1), "file"), ("b.txt", Some(2), "file")]),
    );
    // An interrupted run keeps what it had.
    let mut fh = fs::OpenOptions::new().append(true).open(&nd).unwrap();
    write!(fh, "{{\"path\":\"c.tx").unwrap();
    drop(fh);
    ingest_ndjson(
        &ix,
        nd.to_str().unwrap(),
        &archive(),
        Some("tree1"),
        &rules,
        None,
        None,
    )
    .unwrap();
    let first = dump(&ix);
    ingest_ndjson(
        &ix,
        nd.to_str().unwrap(),
        &archive(),
        Some("tree1"),
        &rules,
        None,
        None,
    )
    .unwrap();
    assert_eq!(dump(&ix), first);
    assert_eq!(
        q(
            &ix,
            "SELECT COUNT(*) FROM entries WHERE source='tree' AND kind='file'"
        ),
        vec![vec![json!(2)]]
    );
}

#[test]
fn a_hostile_member_name_stays_a_name() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    let nd = write_ndjson(
        &tmp.path().join("tree.ndjson"),
        &tree_entries(&[
            ("../../etc/passwd", Some(1), "file"),
            ("a/../../b", Some(1), "file"),
            ("/abs/path", Some(1), "file"),
        ]),
    );
    ingest_ndjson(
        &ix,
        nd.to_str().unwrap(),
        &archive(),
        Some("tree1"),
        &rules,
        None,
        None,
    )
    .unwrap();
    for r in q(&ix, "SELECT path FROM entries WHERE kind='file'") {
        let path = r[0].as_str().unwrap();
        assert!(path.starts_with("/dumps/backup.7z!/"), "{path}");
    }
}

#[test]
fn archive_url_is_required_for_tree_output() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let nd = write_ndjson(
        &tmp.path().join("tree.ndjson"),
        &tree_entries(&[("a.txt", Some(1), "file")]),
    );
    let err = ingest_ndjson(
        &ix,
        nd.to_str().unwrap(),
        "",
        Some("t"),
        &load_rules(None, &[]).unwrap(),
        None,
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("archive"), "{err}");
}

// ----------------------------------------------------------------------- custody

fn custody(url: &str, sha: &str, job: &str, size: i64) -> Value {
    json!({
        "kind": "custody", "job_id": job, "url": url, "path": "downloads/x", "size": size,
        "sha256": sha, "etag": "\"v1\"", "last_modified": "Wed, 01 Oct 2025 08:00:00 GMT",
        "piece_size": 4194304, "pieces": 1, "resumed_pieces": 0, "restarts": 0,
        "lanes": [], "started_at": "2026-11-15T10:00:00Z", "finished_at": "2026-11-15T10:01:00Z",
    })
}

#[test]
fn a_custody_record_is_linked_to_the_entry_it_downloaded() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    ingest_dir(
        &ix,
        write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0)
            .to_str()
            .unwrap(),
        &rules,
    )
    .unwrap();
    {
        let mut ing = Ingester::new(&ix, &rules);
        ing.apply(
            "dl-1",
            "download.done",
            &custody(
                &format!("http://{HOST_A}/pub/readme.txt"),
                &"ab".repeat(32),
                "dl-1",
                10,
            ),
        )
        .unwrap();
        ing.flush().unwrap();
    }
    assert_eq!(
        q(
            &ix,
            "SELECT e.path, d.sha256, d.size, d.etag, d.job_id FROM downloads d \
               JOIN entries e ON e.id=d.entry_id"
        ),
        vec![vec![
            s("/pub/readme.txt"),
            s(&"ab".repeat(32)),
            json!(10),
            s("\"v1\""),
            s("dl-1")
        ]]
    );
    let stored = q(&ix, "SELECT custody_json FROM downloads");
    let parsed: Value = serde_json::from_str(stored[0][0].as_str().unwrap()).unwrap();
    assert_eq!(parsed["kind"], "custody");
}

#[test]
fn custody_files_found_under_a_directory_are_ingested_once() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    ingest_dir(
        &ix,
        write_crawl_dir(tmp.path(), "run1", HOST_A, &files(), &[], "completed", 0)
            .to_str()
            .unwrap(),
        &rules,
    )
    .unwrap();
    let drop_dir = tmp.path().join("downloads").join(HOST_A).join("pub");
    fs::create_dir_all(&drop_dir).unwrap();
    fs::write(
        drop_dir.join("readme.txt.oa.json"),
        custody(
            &format!("http://{HOST_A}/pub/readme.txt"),
            &"ab".repeat(32),
            "dl-1",
            10,
        )
        .to_string(),
    )
    .unwrap();
    fs::write(drop_dir.join("stray.oa.json"), "{ not json").unwrap();
    let root = tmp.path().join("downloads");
    ingest_dir(&ix, root.to_str().unwrap(), &rules).unwrap();
    ingest_dir(&ix, root.to_str().unwrap(), &rules).unwrap();
    assert_eq!(
        q(&ix, "SELECT COUNT(*) FROM downloads"),
        vec![vec![json!(1)]]
    );
}

#[test]
fn a_custody_record_for_an_unknown_url_is_kept_unlinked() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(tmp.path());
    let rules = load_rules(None, &[]).unwrap();
    {
        let mut ing = Ingester::new(&ix, &rules);
        ing.apply(
            "dl-1",
            "download.done",
            &custody("http://elsewhere.test/f.bin", &"ab".repeat(32), "dl-1", 10),
        )
        .unwrap();
        ing.flush().unwrap();
    }
    assert_eq!(
        q(&ix, "SELECT entry_id, url FROM downloads"),
        vec![vec![Value::Null, s("http://elsewhere.test/f.bin")]]
    );
}
