//! Ports of the report's behaviour as the reference's tests and the Python module state it,
//! with the byte-level comparison left to parity/crawl_report_parity.sh. The helpers' expected
//! values were read from CPython (round, '%.1f', human_size, gmtime) and are pinned here.

use crawler::job::{Job, Sink};
use crawler::listing::{Entry, Listing};
use crawler::report::{
    human_size, human_size_signed, iso_stamp, py_round, CrawlReport, ReportOptions, Totals,
};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

fn options(dir: &Path, sink: Option<Sink>) -> ReportOptions {
    ReportOptions {
        out_dir: dir.display().to_string(),
        job_id: "test".into(),
        seeds: vec!["http://h.onion/pub/".into()],
        sink,
        stream_bodies: false,
        stream_body_bytes: 64 * 1024,
    }
}

fn lines(dir: &Path, name: &str) -> Vec<Value> {
    fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{name}: {l}: {e}")))
        .collect()
}

fn keys(v: &Value) -> Vec<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn listing(files: Vec<Entry>, dirs: Vec<Entry>) -> Listing {
    Listing {
        base_url: "http://h.onion/pub/".into(),
        directories: dirs,
        files,
        is_index: true,
        confidence: 0.875,
        title: Some("Index of /pub".into()),
        generator: None,
        profile: Some("anchors".into()),
        more: Vec::new(),
        expandable: true,
    }
}

fn file(url: &str, name: &str, size: Option<i64>) -> Entry {
    Entry {
        url: url.into(),
        name: name.into(),
        is_dir: false,
        size_bytes: size,
        mtime_text: Some("2026-01-02 03:04".into()),
        request: None,
        download_url: None,
    }
}

fn subdir(url: &str, name: &str) -> Entry {
    Entry {
        is_dir: true,
        ..file(url, name, None)
    }
}

fn job(url: &str, depth: usize) -> Job {
    Job {
        parent: Some("http://h.onion/pub/".into()),
        ..Job::new(url, depth)
    }
}

// ---------------------------------------------------------------- the helpers

#[test]
fn human_size_reads_the_way_the_reference_prints_it() {
    // Values from CPython's human_size.
    let cases: [(Option<u64>, &str); 9] = [
        (None, "-"),
        (Some(0), "0 B"),
        (Some(1023), "1023 B"),
        (Some(1024), "1.0 KiB"),
        (Some(1280), "1.2 KiB"),
        (Some(1536), "1.5 KiB"),
        (Some(1_048_575), "1024.0 KiB"),
        (Some(1_125_899_906_842_624), "1.0 PiB"),
        (Some(u64::MAX), "16384.0 PiB"),
    ];
    for (n, text) in cases {
        assert_eq!(human_size(n), text, "{n:?}");
    }
    assert_eq!(human_size_signed(Some(-1)), "-1 B");
    assert_eq!(human_size_signed(Some(-2000)), "-2000 B");
}

#[test]
fn round_is_the_references_round_half_even_on_the_binary_value() {
    // round(x, 2) from CPython. 0.125 and 0.375 are exact, so they are ties.
    let cases = [
        (0.125, 2, 0.12),
        (0.375, 2, 0.38),
        (2.675, 2, 2.67),
        (0.005, 2, 0.01),
        (1.005, 2, 1.0),
        (0.555, 2, 0.56),
        (0.835, 2, 0.83),
        (12.345, 1, 12.3),
        (0.25, 1, 0.2),
        (0.35, 1, 0.3),
        (0.999, 2, 1.0),
    ];
    for (x, nd, want) in cases {
        assert_eq!(py_round(x, nd), want, "round({x}, {nd})");
    }
    assert_eq!(
        py_round(-0.001, 2).to_bits(),
        (-0.0f64).to_bits(),
        "round keeps the sign of zero"
    );
}

#[test]
fn stamps_are_utc_floored_like_gmtime() {
    // time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(e)) from CPython.
    let cases = [
        (0.0, "1970-01-01T00:00:00Z"),
        (1.9, "1970-01-01T00:00:01Z"),
        (-0.5, "1969-12-31T23:59:59Z"),
        (1_703_325_600.0, "2023-12-23T10:00:00Z"),
        (951_782_400.0, "2000-02-29T00:00:00Z"),
        (4_102_444_800.0, "2100-01-01T00:00:00Z"),
        (1_798_848_000.5, "2027-01-02T00:00:00Z"),
        (86_399.999, "1970-01-01T23:59:59Z"),
        (1_709_164_800.0, "2024-02-29T00:00:00Z"),
        (253_402_300_799.0, "9999-12-31T23:59:59Z"),
        (-86_401.25, "1969-12-30T23:59:58Z"),
    ];
    for (epoch, text) in cases {
        assert_eq!(iso_stamp(epoch), text, "{epoch}");
    }
}

// ---------------------------------------------------------------- records

#[test]
fn a_listing_record_keeps_the_references_key_order() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let mut result = Map::new();
    result.insert("url".into(), json!("http://h.onion/pub/a/"));
    result.insert("status".into(), json!(200));
    result.insert("endpoint".into(), json!(null));
    let l = listing(
        vec![file("http://h.onion/pub/a/x.bin", "x.bin", Some(10))],
        vec![],
    );
    assert!(report.record_listing(&job("http://h.onion/pub/a/", 1), &l, &result));

    let dirs = lines(dir.path(), "dirs.jsonl");
    assert_eq!(
        keys(&dirs[0]),
        [
            "url",
            "status",
            "endpoint",
            "depth",
            "parent",
            "attempts",
            "n_dirs",
            "n_files",
            "is_index",
            "confidence",
            "profile",
            "server",
            "title",
            "discovered_at",
        ]
    );
    assert_eq!(
        dirs[0]["confidence"],
        json!(0.88),
        "round(0.875, 2) is 0.88 with half-even on 0.875"
    );
    let files = lines(dir.path(), "listing.jsonl");
    assert_eq!(
        keys(&files[0]),
        [
            "url",
            "host",
            "path",
            "name",
            "size_bytes",
            "mtime_text",
            "download_url",
            "depth",
            "parent",
            "http_status",
            "content_type",
            "endpoint",
            "discovered_at",
        ]
    );
    assert_eq!(files[0]["depth"], json!(2));
    assert_eq!(files[0]["path"], json!("/pub/a/x.bin"));
}

#[test]
fn a_file_is_recorded_once_and_urls_txt_lists_its_fetch_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let mut browse = file("http://h.onion/pub/a.bin", "a.bin", Some(3));
    browse.download_url = Some("http://h.onion/raw/a.bin".into());
    report.record_file(&browse, Some("http://h.onion/pub/"), 1, None, None, None);
    report.record_file(&browse, Some("http://h.onion/pub/"), 1, None, None, None);
    let spelled = file("http://h.onion/pub/a.bin/", "a.bin", Some(3));
    report.record_file(&spelled, None, 1, None, None, None);
    assert_eq!(lines(dir.path(), "listing.jsonl").len(), 1);
    assert_eq!(report.totals().files, 1);
    assert_eq!(report.totals().bytes_seen, 3);
    assert_eq!(
        report.file_urls(),
        vec!["http://h.onion/raw/a.bin".to_string()]
    );
}

#[test]
fn an_empty_download_url_means_none_as_in_pythons_or() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let mut e = file("http://h.onion/pub/b.bin", "b.bin", None);
    e.download_url = Some(String::new());
    report.record_file(&e, None, 1, None, None, None);
    assert_eq!(
        report.file_urls(),
        vec!["http://h.onion/pub/b.bin".to_string()]
    );
}

#[test]
fn a_skipped_page_goes_to_dirs_but_not_to_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let mut l = listing(vec![], vec![]);
    l.is_index = false;
    l.confidence = 0.1;
    assert!(report.record_skipped(&job("http://h.onion/pub/page/", 1), &l, &Map::new()));
    let dirs = lines(dir.path(), "dirs.jsonl");
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0]["is_index"], json!(false));
    assert!(report.file_urls().is_empty());
    assert_eq!(report.totals().skipped, 1);
    assert_eq!(report.totals().directories, 0);
}

#[test]
fn a_leaf_is_a_file_under_its_final_url() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let mut result = Map::new();
    result.insert("final_url".into(), json!("http://h.onion/pub/notes.txt"));
    result.insert("bytes".into(), json!(42));
    result.insert("status".into(), json!(200));
    result.insert("content_type".into(), json!("text/plain"));
    assert!(report.record_leaf(&job("http://h.onion/pub/notes.txt/", 2), &result));
    let files = lines(dir.path(), "listing.jsonl");
    assert_eq!(files[0]["name"], json!("notes.txt"));
    assert_eq!(files[0]["http_status"], json!(200));
    assert_eq!(files[0]["content_type"], json!("text/plain"));
    assert_eq!(files[0]["size_bytes"], json!(42));
    assert_eq!(report.totals().bytes_seen, 42);
    // The leaf itself is settled in the journal.
    let journal = lines(dir.path(), "frontier.jsonl");
    assert_eq!(
        journal.last().unwrap(),
        &json!({"k": "done", "url": "http://h.onion/pub/notes.txt/"})
    );
}

#[test]
fn a_failure_is_counted_and_only_a_final_one_is_abandoned() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let j = job("http://h.onion/pub/x/", 1);
    let mut result = Map::new();
    result.insert("error".into(), json!("HTTP 503"));
    report.record_failure(&j, &result, false);
    assert_eq!(report.totals().abandoned, 0);
    report.record_failure(&j, &result, true);
    let t = report.totals();
    assert_eq!((t.failures, t.abandoned), (2, 1));
    let failed = lines(dir.path(), "failed.jsonl");
    assert_eq!(failed[1]["final"], json!(true));
    assert_eq!(failed[1]["attempts"], json!(1));
}

#[test]
fn the_journal_is_written_as_the_frontier_expects() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    use crawler::frontier::Journal;
    report.record_admitted(
        "http://h.onion/pub/a/",
        1,
        Some("http://h.onion/pub/"),
        &Value::Null,
    );
    report.record_done("http://h.onion/pub/a/");
    let journal = lines(dir.path(), "frontier.jsonl");
    assert_eq!(
        journal[0].to_string(),
        r#"{"k":"add","url":"http://h.onion/pub/a/","depth":1,"parent":"http://h.onion/pub/","request":null}"#
    );
    assert_eq!(
        journal[1].to_string(),
        r#"{"k":"done","url":"http://h.onion/pub/a/"}"#
    );
}

// ---------------------------------------------------------------- the sink

#[derive(Default)]
struct Seen {
    events: Mutex<Vec<(String, Value)>>,
}

#[test]
fn the_sink_gets_the_record_that_was_written() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(Seen::default());
    let tap = Arc::clone(&seen);
    let sink: Sink = Arc::new(move |kind: &str, data: &Value| {
        tap.events
            .lock()
            .unwrap()
            .push((kind.to_string(), data.clone()));
        Ok(())
    });
    let report = CrawlReport::open(options(dir.path(), Some(sink))).unwrap();
    let mut result = Map::new();
    result.insert(
        "url".into(),
        json!("http://h.onion/pub/é/😀 \u{2028}\"q\"\\"),
    );
    let l = listing(
        vec![file("http://h.onion/pub/\u{1}é.bin", "\u{1}é.bin", None)],
        vec![],
    );
    assert!(report.record_listing(&job("http://h.onion/pub/é/", 1), &l, &result));

    let events = seen.events.lock().unwrap();
    let on_disk: Vec<Value> = lines(dir.path(), "dirs.jsonl")
        .into_iter()
        .chain(lines(dir.path(), "listing.jsonl"))
        .collect();
    let published: Vec<Value> = events.iter().map(|(_, v)| v.clone()).collect();
    assert_eq!(
        published, on_disk,
        "the sink sees exactly what is on disk, in order"
    );
    let kinds: Vec<&str> = events.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(kinds, ["crawl.dir", "crawl.file"]);
}

#[test]
fn a_failing_sink_costs_a_log_line_and_the_stream_keeps_going() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(0u32));
    let counter = Arc::clone(&calls);
    let sink: Sink = Arc::new(move |_kind: &str, _data: &Value| {
        *counter.lock().unwrap() += 1;
        Err("consumer choked".to_string())
    });
    let report = CrawlReport::open(options(dir.path(), Some(sink))).unwrap();
    let mut result = Map::new();
    result.insert("url".into(), json!("http://h.onion/pub/a/"));
    let l = listing(vec![], vec![]);
    assert!(report.record_listing(&job("http://h.onion/pub/a/", 1), &l, &result));
    assert!(report.record_listing(&job("http://h.onion/pub/b/", 1), &l, &result));
    assert_eq!(
        *calls.lock().unwrap(),
        2,
        "a failing sink is still called for the next record"
    );
    assert_eq!(
        lines(dir.path(), "dirs.jsonl").len(),
        2,
        "disk is written regardless"
    );
}

#[test]
fn a_panicking_sink_is_a_failed_sink_not_a_dead_worker() {
    let dir = tempfile::tempdir().unwrap();
    let sink: Sink = Arc::new(|_kind: &str, _data: &Value| panic!("consumer exploded"));
    let report = CrawlReport::open(options(dir.path(), Some(sink))).unwrap();
    let l = listing(vec![], vec![]);
    assert!(report.record_listing(&job("http://h.onion/pub/a/", 1), &l, &Map::new()));
    assert_eq!(lines(dir.path(), "dirs.jsonl").len(), 1);
    assert_eq!(report.totals().directories, 1);
}

#[test]
fn a_sink_may_read_the_totals_while_a_record_is_being_written() {
    // The report's lock is not held while the sink runs, so a sink that asks for totals() does
    // not deadlock with the worker that is calling it.
    let dir = tempfile::tempdir().unwrap();
    let report = Arc::new(CrawlReport::open(options(dir.path(), None)).unwrap());
    let inner = Arc::clone(&report);
    let sink: Sink = Arc::new(move |_kind: &str, _data: &Value| {
        let _ = inner.totals();
        Ok(())
    });
    let report2 = CrawlReport::open(ReportOptions {
        sink: Some(sink),
        ..options(&dir.path().join("second"), None)
    })
    .unwrap();
    let l = listing(
        vec![file("http://h.onion/pub/q.bin", "q.bin", Some(1))],
        vec![],
    );
    let done = thread::spawn(move || {
        assert!(report2.record_listing(&job("http://h.onion/pub/", 1), &l, &Map::new()));
        report2.totals().files
    });
    assert_eq!(done.join().unwrap(), 1);
}

// ---------------------------------------------------------------- disk

#[test]
fn a_full_disk_is_logged_and_the_directory_is_recorded_as_abandoned() {
    // /dev/full accepts the open and fails every write with ENOSPC. Nothing is written to it.
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/dev/full", dir.path().join("dirs.jsonl")).unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    let l = listing(
        vec![file("http://h.onion/pub/z.bin", "z.bin", Some(9))],
        vec![],
    );
    assert!(!report.record_listing(&job("http://h.onion/pub/z/", 1), &l, &Map::new()));

    let t = report.totals();
    // Like the reference's worker: the failure is recorded against the job, and abandoned.
    assert_eq!((t.directories, t.failures, t.abandoned), (1, 1, 1));
    // Nothing after the failed write happened: no journal entry, no file.
    assert_eq!(lines(dir.path(), "frontier.jsonl").len(), 0);
    assert_eq!(lines(dir.path(), "listing.jsonl").len(), 0);
    let failed = lines(dir.path(), "failed.jsonl");
    assert_eq!(failed.len(), 1);
    assert_eq!(
        failed[0]["error"],
        json!("OSError: [Errno 28] No space left on device")
    );
    assert_eq!(failed[0]["final"], json!(true));
}

#[test]
fn a_full_failure_log_does_not_stop_the_crawl() {
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/dev/full", dir.path().join("failed.jsonl")).unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    report.record_failure(&job("http://h.onion/pub/x/", 1), &Map::new(), true);
    let t = report.totals();
    assert_eq!(
        (t.failures, t.abandoned),
        (1, 1),
        "the count is kept even if its line is not"
    );
}

// ---------------------------------------------------------------- summaries

#[test]
fn an_exhausted_drain_is_incomplete_and_a_budget_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    report.record_failure(&job("http://h.onion/pub/x/", 1), &Map::new(), true);
    let stats = report
        .finalize(json!({}), vec![], json!({}), "completed")
        .unwrap();
    assert_eq!(stats["stopped_because"], json!("incomplete"));

    let report2 = CrawlReport::open(options(&dir.path().join("two"), None)).unwrap();
    report2.record_failure(&job("http://h.onion/pub/x/", 1), &Map::new(), true);
    let stats2 = report2
        .finalize(json!({}), vec![], json!({}), "max_pages (2) reached")
        .unwrap();
    assert_eq!(stats2["stopped_because"], json!("max_pages (2) reached"));
}

#[test]
fn stats_list_the_totals_in_the_references_order() {
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    report.count(|t: &mut Totals| {
        t.requests = 7;
        t.bytes_fetched = 1024;
    });
    let stats = report
        .finalize(
            json!({"0": {"queued": 1, "done": 1, "failed": 0}}),
            vec![],
            json!({"a": 1}),
            "completed",
        )
        .unwrap();
    assert_eq!(
        keys(&stats["totals"]),
        [
            "directories",
            "files",
            "skipped",
            "bytes_seen",
            "bytes_fetched",
            "requests",
            "retries",
            "rotations",
            "failures",
            "abandoned",
        ]
    );
    assert_eq!(stats["totals"]["requests"], json!(7));
    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("stats.json")).unwrap()).unwrap();
    assert_eq!(on_disk["job_id"], json!("test"));
    assert_eq!(on_disk["seeds"], json!(["http://h.onion/pub/"]));
    assert!(fs::read_to_string(dir.path().join("stats.json"))
        .unwrap()
        .starts_with("{\n  \"job_id\": \"test\""));
    assert_eq!(fs::read_to_string(dir.path().join("urls.txt")).unwrap(), "");
}

#[test]
fn the_tree_puts_directories_first_and_sizes_files() {
    // A child directory joins the tree when it is itself recorded, not when its parent lists it.
    let dir = tempfile::tempdir().unwrap();
    let report = CrawlReport::open(options(dir.path(), None)).unwrap();
    assert!(report.record_listing(
        &job("http://h.onion/pub/", 0),
        &listing(
            vec![
                file("http://h.onion/pub/B.txt", "B.txt", Some(2048)),
                file("http://h.onion/pub/a.txt", "a.txt", None),
            ],
            vec![subdir("http://h.onion/pub/Zed/", "Zed")],
        ),
        &Map::new(),
    ));
    let tree = report.render_tree();
    assert_eq!(
        tree,
        vec![
            "h.onion".to_string(),
            "`-- pub/".to_string(),
            "    |-- a.txt".to_string(),
            "    `-- B.txt  (2.0 KiB)".to_string(),
            String::new(),
        ]
    );
}

// ---------------------------------------------------------------- concurrency

#[test]
fn concurrent_workers_never_interleave_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let report = Arc::new(CrawlReport::open(options(dir.path(), None)).unwrap());
    let l = Arc::new(listing(
        vec![file(
            "http://h.onion/pub/long.bin",
            &"n".repeat(300),
            Some(5),
        )],
        vec![],
    ));
    let mut handles = Vec::new();
    for t in 0..8 {
        let report = Arc::clone(&report);
        let l = Arc::clone(&l);
        handles.push(thread::spawn(move || {
            for i in 0..150 {
                let url = format!("http://h.onion/pub/t{t}/d{i}/");
                assert!(report.record_listing(&job(&url, 1), &l, &Map::new()));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let dirs = lines(dir.path(), "dirs.jsonl");
    let files = lines(dir.path(), "listing.jsonl");
    assert_eq!(dirs.len(), 8 * 150);
    // Each directory adds one file; the file's URL is shared, so it is recorded once in all.
    assert_eq!(files.len(), 1);
    assert_eq!(report.totals().directories, 8 * 150);
    assert_eq!(report.totals().files, 1);
    assert_eq!(report.totals().bytes_seen, 5);
}

#[test]
fn the_stream_lists_records_in_the_order_the_files_do() {
    // The first record's sink event is held up while a second worker writes and publishes its
    // record. Written first, published second would put the stream out of order with the files.
    // With the publish lock the second worker waits its turn, so the order is the file order.
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let first = Arc::new(AtomicBool::new(true));
    let (tap, held, flag) = (Arc::clone(&order), Arc::clone(&entered), Arc::clone(&first));
    let sink: Sink = Arc::new(move |kind: &str, data: &Value| {
        if kind == "crawl.dir" {
            if flag.swap(false, Ordering::SeqCst) {
                held.store(true, Ordering::SeqCst);
                thread::sleep(std::time::Duration::from_millis(300));
            }
            tap.lock()
                .unwrap()
                .push(data["url"].as_str().unwrap_or_default().to_string());
        }
        Ok(())
    });
    let report = Arc::new(CrawlReport::open(options(dir.path(), Some(sink))).unwrap());
    let l = Arc::new(listing(vec![], vec![]));
    let spawn = |url: &'static str| {
        let (report, l) = (Arc::clone(&report), Arc::clone(&l));
        thread::spawn(move || {
            let mut fetched = Map::new();
            fetched.insert("url".into(), json!(url));
            assert!(report.record_listing(&job(url, 1), &l, &fetched));
        })
    };
    let a = spawn("http://h.onion/pub/first/");
    while !entered.load(Ordering::SeqCst) {
        thread::sleep(std::time::Duration::from_millis(1));
    }
    let b = spawn("http://h.onion/pub/second/");
    a.join().unwrap();
    b.join().unwrap();
    let written: Vec<String> = lines(dir.path(), "dirs.jsonl")
        .iter()
        .map(|r| r["url"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        written,
        ["http://h.onion/pub/first/", "http://h.onion/pub/second/"]
    );
    assert_eq!(order.lock().unwrap().clone(), written);
}
