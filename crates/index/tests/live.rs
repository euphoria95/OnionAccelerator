//! tests/test_index_live.py: building the index from a running job's event stream.
//!
//! The stream's contract is that an event's `data` is byte-for-byte the record the run writes
//! to disk. An index built live and one built from the same run's artefacts must be
//! row-for-row equal, and a live consumer that lost events must say so and mend itself.
//!
//! Every server here is started by the test itself on 127.0.0.1 with an ephemeral port.

mod support;

use eventstream::server::StatusFn;
use eventstream::{Event, EventBus, StreamServer};
use index::ingest::{ingest_dir, ingest_ndjson, Ingester};
use index::live::{follow, FollowOptions, LiveError, LiveSummary};
use index::rules::{load_rules, RuleSet};
use index::store::Index;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use support::*;

fn files() -> Vec<F> {
    vec![
        f("/pub/readme.txt", Some(120)),
        f("/hr/payroll_2024.xlsx", Some(5000)),
        f("/it/id_rsa", Some(2)),
        f("/top.bin", None),
    ]
}

fn job(dir: &Path) -> PathBuf {
    write_crawl_dir(dir, "run1", HOST_A, &files(), &[], "completed", 0)
}

fn open_index(dir: &Path, name: &str) -> Index {
    Index::open(Some(dir.join(name).join("index.db").to_str().unwrap())).unwrap()
}

/// A real EventBus behind a real StreamServer, on a loopback port.
struct Run {
    bus: Arc<EventBus>,
    server: StreamServer,
}

impl Run {
    fn new(job_id: &str, token: Option<&str>, status: Option<StatusFn>, buffer: usize) -> Run {
        let bus = EventBus::new(job_id, "crawl", buffer, 10_000);
        let server = StreamServer::new(
            Arc::clone(&bus),
            "127.0.0.1:0",
            token.map(str::to_string),
            status,
        )
        .unwrap()
        .start()
        .unwrap();
        Run { bus, server }
    }

    fn url(&self) -> String {
        self.server.url()
    }

    fn publish(&self, events: Vec<(String, Value)>) {
        for (kind, data) in events {
            self.bus.publish(&kind, data);
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.server.stop(Duration::from_secs(1));
    }
}

type Outcome = (Index, Result<LiveSummary, LiveError>);

/// Run the consumer on its own thread, as the test's own thread publishes.
fn consume(
    ix: Index,
    url: String,
    rules: RuleSet,
    reconcile: Option<String>,
    token: Option<String>,
    retries: Option<u32>,
) -> Receiver<Outcome> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let outcome = {
            let mut opts = FollowOptions::new(&rules);
            opts.poll = Duration::from_millis(50);
            opts.reconcile = reconcile.as_deref();
            opts.token = token.as_deref();
            opts.retries = retries;
            follow(&ix, &url, &opts)
        };
        let _ = tx.send((ix, outcome));
    });
    rx
}

fn wait(rx: &Receiver<Outcome>) -> Outcome {
    rx.recv_timeout(Duration::from_secs(30))
        .expect("the consumer did not finish")
}

fn entries(ix: &Index) -> i64 {
    rows(ix, "SELECT COUNT(*) FROM entries")[0][0]
        .as_i64()
        .unwrap()
}

// ----------------------------------------------------------------------- the equality

#[test]
fn a_live_index_and_an_offline_one_are_row_for_row_equal() {
    let tmp = tempfile::tempdir().unwrap();
    let rules = load_rules(None, &[]).unwrap();
    let job = job(tmp.path());
    let expected = {
        let offline = open_index(tmp.path(), "offline");
        ingest_dir(&offline, job.to_str().unwrap(), &rules).unwrap();
        dump(&offline)
    };
    let livex = open_index(tmp.path(), "live");
    {
        let mut ing = Ingester::new(&livex, &rules);
        // A live consumer sees files before the directories that contain them, and interleaves
        // the two: shuffle the replay to prove order does not matter.
        let events = crawl_events(&job);
        let (stop, rest): (Vec<_>, Vec<_>) = events.into_iter().partition(|(k, _)| k == "run.stop");
        let half = rest.len() / 2;
        let shuffled: Vec<_> = rest[half..]
            .iter()
            .chain(rest[..half].iter())
            .cloned()
            .chain(stop)
            .collect();
        for (kind, data) in shuffled {
            ing.apply("run1", &kind, &data).unwrap();
        }
        ing.flush().unwrap();
    }
    assert_eq!(dump(&livex), expected);
}

#[test]
fn the_equality_holds_for_a_tree_walk_too() {
    let tmp = tempfile::tempdir().unwrap();
    let rules = load_rules(None, &[]).unwrap();
    let members = tree_entries(&[
        ("d", Some(0), "dir"),
        ("d/a.txt", Some(1), "file"),
        ("d/b.pst", Some(2), "file"),
    ]);
    let url = format!("http://{HOST_A}/x/backup.7z");
    let nd = write_ndjson(&tmp.path().join("t.nd"), &members);
    let expected = {
        let offline = open_index(tmp.path(), "offline");
        ingest_ndjson(
            &offline,
            nd.to_str().unwrap(),
            &url,
            Some("t1"),
            &rules,
            None,
            None,
        )
        .unwrap();
        dump(&offline)
    };
    let livex = open_index(tmp.path(), "live");
    {
        let mut ing = Ingester::new(&livex, &rules);
        ing.apply("t1", "run.start", &json!({"mode": "tree"}))
            .unwrap();
        ing.apply(
            "t1",
            "tree.open",
            &json!({"url": url, "format": "7z", "size": 10}),
        )
        .unwrap();
        for m in &members {
            ing.apply("t1", "tree.entry", m).unwrap();
        }
        ing.apply("t1", "tree.done", &json!({"url": url, "entries": 3}))
            .unwrap();
        ing.flush().unwrap();
    }
    assert_eq!(dump(&livex), expected);
}

// ----------------------------------------------------------------------- over the wire

#[test]
fn the_consumer_indexes_a_run_to_its_end_and_returns() {
    let tmp = tempfile::tempdir().unwrap();
    let rules = load_rules(None, &[]).unwrap();
    let job = job(tmp.path());
    let run = Run::new("run1", None, None, 10_000);
    let livex = open_index(tmp.path(), "live");
    run.publish(vec![(
        "run.start".into(),
        json!({"mode": "crawl", "target": [format!("http://{HOST_A}/")]}),
    )]);
    let rx = consume(
        livex,
        run.url(),
        load_rules(None, &[]).unwrap(),
        None,
        None,
        None,
    );
    thread::sleep(Duration::from_millis(200));
    run.publish(crawl_events(&job));
    let (livex, result) = wait(&rx);
    let summary = result.unwrap();
    assert_eq!(summary.runs, vec!["run1"]);
    assert_eq!(summary.gaps, 0);
    let live_dump = dump(&livex);

    let offline = open_index(tmp.path(), "offline");
    ingest_dir(&offline, job.to_str().unwrap(), &rules).unwrap();
    assert_eq!(live_dump, dump(&offline));
}

#[test]
fn a_consumer_that_attaches_late_replays_what_the_run_still_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let job = job(tmp.path());
    let run = Run::new("run1", None, None, 10_000);
    run.publish(crawl_events(&job));
    let rx = consume(
        open_index(tmp.path(), "live"),
        run.url(),
        load_rules(None, &[]).unwrap(),
        None,
        None,
        None,
    );
    let (livex, result) = wait(&rx);
    assert_eq!(result.unwrap().runs, vec!["run1"]);
    assert_eq!(entries(&livex), 8);
}

/// A scripted stream: the first connection is cut after four events (Content-Length promises
/// more than is sent), later ones send every event after the `since` they asked for.
struct Flaky {
    url: String,
    asked: Arc<Mutex<Vec<u64>>>,
}

fn flaky_stream(lines: Vec<(u64, String)>) -> Flaky {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let asked_in = Arc::clone(&asked);
    thread::spawn(move || {
        for (connection, stream) in listener.incoming().flatten().enumerate() {
            if connection >= 3 {
                break;
            }
            let mut stream = stream;
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let request = String::from_utf8_lossy(&head).to_string();
            let since: u64 = request
                .split("since=")
                .nth(1)
                .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            asked_in
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(since);
            let pending: Vec<&(u64, String)> =
                lines.iter().filter(|(seq, _)| *seq > since).collect();
            if connection == 0 {
                let mut body = String::new();
                for (_, line) in pending.iter().take(4) {
                    body += &format!("{line}\n");
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: 1000000\r\n\r\n{body}"
                );
                // Cut the connection: the reader gets less than it was promised.
            } else {
                let mut body = String::new();
                for (_, line) in &pending {
                    body += &format!("{line}\n");
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n{body}"
                );
            }
            let _ = stream.flush();
        }
    });
    Flaky { url, asked }
}

#[test]
fn a_dropped_connection_resumes_from_the_last_sequence_number() {
    let tmp = tempfile::tempdir().unwrap();
    let job = job(tmp.path());
    let lines: Vec<(u64, String)> = crawl_events(&job)
        .into_iter()
        .enumerate()
        .map(|(i, (kind, data))| {
            let seq = i as u64 + 1;
            let event = Event::new(seq, "2026-11-10T00:00:00Z", "run1", "crawl", &kind, data);
            (seq, event.line().to_string())
        })
        .collect();
    let flaky = flaky_stream(lines);
    let rx = consume(
        open_index(tmp.path(), "live"),
        flaky.url.clone(),
        load_rules(None, &[]).unwrap(),
        None,
        None,
        None,
    );
    let (livex, result) = wait(&rx);
    let summary = result.unwrap();
    assert!(summary.reconnects >= 1, "{summary:?}");
    assert_eq!(entries(&livex), 8);
    let asked = flaky.asked.lock().unwrap().clone();
    assert!(
        asked.iter().any(|s| *s > 0),
        "the reconnect did not carry a cursor: {asked:?}"
    );
    assert_eq!(
        asked.get(1).copied(),
        Some(4),
        "the reconnect resumes after seq 4"
    );
}

#[test]
fn events_lost_to_a_slow_consumer_are_reported_and_mended_from_the_artefacts() {
    // stream.gap says how many were lost; the run's own JSONL is complete.
    let tmp = tempfile::tempdir().unwrap();
    let rules = load_rules(None, &[]).unwrap();
    let job = job(tmp.path());
    let expected = {
        let offline = open_index(tmp.path(), "offline");
        ingest_dir(&offline, job.to_str().unwrap(), &rules).unwrap();
        dump(&offline)
    };
    let job_dir = job.to_str().unwrap().to_string();
    let status: StatusFn = Box::new(move || Ok(json!({"job_id": "run1", "out_dir": job_dir})));
    let run = Run::new("run1", None, Some(status), 3);
    // Ten events into a ring of three.
    run.publish(crawl_events(&job));
    let rx = consume(
        open_index(tmp.path(), "live"),
        run.url(),
        rules,
        None,
        None,
        None,
    );
    let (livex, result) = wait(&rx);
    let summary = result.unwrap();
    assert!(summary.gaps >= 1 && summary.lost >= 1, "{summary:?}");
    assert_eq!(
        summary.reconciled,
        vec![job.to_str().unwrap().to_string()],
        "the gap was not mended"
    );
    assert_eq!(
        dump(&livex),
        expected,
        "after reconciliation the two indexes still differ"
    );
}

#[test]
fn a_gap_with_no_artefacts_to_mend_it_is_reported_not_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let job = job(tmp.path());
    let run = Run::new("run1", None, None, 3);
    run.publish(crawl_events(&job));
    let rx = consume(
        open_index(tmp.path(), "live"),
        run.url(),
        load_rules(None, &[]).unwrap(),
        None,
        None,
        None,
    );
    let (_, result) = wait(&rx);
    let summary = result.unwrap();
    assert!(summary.lost >= 1);
    assert!(summary.reconciled.is_empty());
}

#[test]
fn reconcile_names_a_directory_explicitly() {
    let tmp = tempfile::tempdir().unwrap();
    let job = job(tmp.path());
    let run = Run::new("run1", None, None, 3);
    run.publish(crawl_events(&job));
    let rx = consume(
        open_index(tmp.path(), "live"),
        run.url(),
        load_rules(None, &[]).unwrap(),
        Some(job.to_str().unwrap().to_string()),
        None,
        None,
    );
    let (_, result) = wait(&rx);
    assert_eq!(
        result.unwrap().reconciled,
        vec![job.to_str().unwrap().to_string()]
    );
}

#[test]
fn a_token_protected_stream_needs_the_token() {
    let tmp = tempfile::tempdir().unwrap();
    let job = job(tmp.path());
    let run = Run::new("run1", Some("s3cret"), None, 10_000);
    run.publish(crawl_events(&job));
    let rules = load_rules(None, &[]).unwrap();
    {
        let ix = open_index(tmp.path(), "live");
        let mut opts = FollowOptions::new(&rules);
        opts.poll = Duration::from_millis(50);
        let err = follow(&ix, &run.url(), &opts).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("401") || text.contains("403") || text.contains("token"),
            "{text}"
        );
    }
    let rx = consume(
        open_index(tmp.path(), "live"),
        run.url(),
        rules,
        None,
        Some("s3cret".into()),
        None,
    );
    let (_, result) = wait(&rx);
    assert_eq!(result.unwrap().runs, vec!["run1"]);
}

#[test]
fn a_second_run_on_the_same_port_starts_from_its_own_first_event() {
    // A cursor belongs to one run: carrying seq 12 into a new run would skip its first 12.
    let tmp = tempfile::tempdir().unwrap();
    let first = write_crawl_dir(
        tmp.path(),
        "runA",
        HOST_A,
        &[f("/a.txt", Some(1))],
        &[],
        "completed",
        0,
    );
    let second = write_crawl_dir(
        tmp.path(),
        "runB",
        HOST_A,
        &[f("/b.txt", Some(2))],
        &[],
        "completed",
        1000,
    );
    let livex = open_index(tmp.path(), "live");
    let (livex, _) = {
        let run_a = Run::new("runA", None, None, 10_000);
        run_a.publish(crawl_events(&first));
        let rx = consume(
            livex,
            run_a.url(),
            load_rules(None, &[]).unwrap(),
            None,
            None,
            None,
        );
        wait(&rx)
    };
    let (livex, _) = {
        let run_b = Run::new("runB", None, None, 10_000);
        run_b.publish(crawl_events(&second));
        let rx = consume(
            livex,
            run_b.url(),
            load_rules(None, &[]).unwrap(),
            None,
            None,
            None,
        );
        wait(&rx)
    };
    let paths: Vec<String> = rows(&livex, "SELECT path FROM entries")
        .iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect();
    assert!(paths.contains(&"/a.txt".to_string()) && paths.contains(&"/b.txt".to_string()));
    let mut jobs: Vec<String> = rows(&livex, "SELECT job_id FROM runs")
        .iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect();
    jobs.sort();
    assert_eq!(jobs, vec!["runA", "runB"]);
}

#[test]
fn an_unreachable_stream_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open_index(tmp.path(), "live");
    // A port nothing listens on: bound, then released.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let rules = load_rules(None, &[]).unwrap();
    let mut opts = FollowOptions::new(&rules);
    opts.poll = Duration::from_millis(50);
    opts.retries = Some(1);
    let err = follow(&ix, &format!("http://127.0.0.1:{port}"), &opts).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("cannot connect"), "{text}");
}

#[test]
fn events_of_other_kinds_are_ignored_not_fatal() {
    let tmp = tempfile::tempdir().unwrap();
    let run = Run::new("run1", None, None, 10_000);
    run.publish(vec![
        ("crawl.progress".into(), json!({"directories": 1})),
        ("something.new".into(), json!({"x": 1})),
        ("crawl.file".into(), json!({"url": "not-a-record"})),
        (
            "run.stop".into(),
            json!({"mode": "crawl", "stopped_because": "completed"}),
        ),
    ]);
    let rx = consume(
        open_index(tmp.path(), "live"),
        run.url(),
        load_rules(None, &[]).unwrap(),
        None,
        None,
        None,
    );
    let (livex, result) = wait(&rx);
    assert!(result.is_ok());
    assert_eq!(entries(&livex), 0);
}
