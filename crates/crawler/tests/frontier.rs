//! Ports of tests/test_frontier.py (all 17 cases) and the two frontier cases of
//! tests/test_navigate.py, plus what only a threaded port can show: a stress run with many
//! workers and random requeues, the journal's order, and the host limiter's release on panic.

use crawler::config::{ORDER_BFS, ORDER_DFS};
use crawler::frontier::{Frontier, FrontierOptions, HostLimiter, Journal};
use crawler::job::Job;
use crawler::listing::navigate::{resolve, Location};
use crawler::listing::registry::{find, load_profiles};
use crawler::listing::strategies::RawEntry;
use crawler::listing::PageRequest;
use crawler::resume::{request_to_value, ResumeState};
use fancy_regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SEED: &str = "http://examplexyz.onion/files/";

fn make(max_depth: Option<usize>, order: &str) -> Frontier {
    Frontier::new(FrontierOptions {
        seeds: vec![SEED.into()],
        max_depth,
        order: order.into(),
        include: None,
        exclude: None,
        allow_offsite: false,
        journal: None,
    })
    .unwrap()
}

fn with_max_depth(max_depth: Option<usize>) -> Frontier {
    make(max_depth, ORDER_BFS)
}

fn seed_depth(max_depth: usize) -> Frontier {
    with_max_depth(Some(max_depth))
}

/// Take every job the frontier hands out, completing each one immediately.
fn drain(frontier: &Frontier) -> Vec<Job> {
    let mut jobs = Vec::new();
    while let Some(job) = frontier.get() {
        frontier.complete(&job, false, false);
        jobs.push(job);
    }
    jobs
}

/// Run `f` on another thread and wait at most `limit` for its answer. A hang is a failed test
/// rather than a stuck one.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("did not finish within {limit:?}"))
}

// ---------------------------------------------------------------- deduplication

#[test]
fn a_url_is_queued_once() {
    let frontier = seed_depth(3);
    assert!(frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap());
    assert!(!frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap());
    // ...including when it arrives in a different but equivalent form.
    assert!(!frontier
        .add(&format!("{SEED}a/#anchor"), 1, None, None)
        .unwrap());
    assert!(!frontier
        .add(&format!("{SEED}b/../a/"), 1, None, None)
        .unwrap());
    assert!(!frontier
        .add("HTTP://EXAMPLEXYZ.ONION/files/a/", 1, None, None)
        .unwrap());
    assert_eq!(frontier.seen(), 1);
    assert_eq!(drain(&frontier).len(), 1);
}

#[test]
fn an_encoded_separator_is_the_same_directory() {
    // `a%2Fb` and `a/b` are one directory, so they cost one crawl of that subtree.
    let frontier = seed_depth(3);
    assert!(frontier
        .add(&format!("{SEED}a%2Fb"), 2, None, None)
        .unwrap());
    assert!(!frontier.add(&format!("{SEED}a/b"), 2, None, None).unwrap());
    assert!(!frontier.add(&format!("{SEED}a/b/"), 2, None, None).unwrap());
    assert_eq!(frontier.seen(), 1);

    // The spelling the server published is the one that gets fetched.
    let urls: Vec<String> = drain(&frontier).into_iter().map(|j| j.url).collect();
    assert_eq!(urls, vec![format!("{SEED}a%2Fb")]);
}

#[test]
fn an_encoded_separator_stays_in_scope() {
    // Scope is asked of the decoded path: `files/a%2Fb` is inside the seed, and
    // `other%2Fa` is not inside `files/`.
    let frontier = seed_depth(3);
    assert!(frontier
        .add(&format!("{SEED}a%2Fb%2Fc"), 3, None, None)
        .unwrap());
    assert!(!frontier
        .add("http://examplexyz.onion/other%2Fa", 1, None, None)
        .unwrap());
}

#[test]
fn a_symlink_loop_terminates() {
    // The failure this exists to prevent: a directory that contains itself.
    let frontier = seed_depth(10);
    frontier
        .add(&format!("{SEED}loop/"), 1, None, None)
        .unwrap();
    let mut seen = 0;
    while let Some(job) = frontier.get() {
        seen += 1;
        assert!(seen < 50, "the loop was not cut");
        // Every listing of loop/ links loop/ again, one level down.
        frontier.add(&job.url, job.depth + 1, None, None).unwrap();
        frontier.complete(&job, false, false);
    }
    assert_eq!(seen, 1);
}

// ---------------------------------------------------------------- ordering

#[test]
fn bfs_drains_a_layer_before_the_next() {
    let frontier = make(Some(3), ORDER_BFS);
    frontier
        .add(&format!("{SEED}deep/a/b/"), 3, None, None)
        .unwrap();
    frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap();
    frontier
        .add(&format!("{SEED}mid/a/"), 2, None, None)
        .unwrap();
    frontier.add(&format!("{SEED}b/"), 1, None, None).unwrap();

    let depths: Vec<usize> = drain(&frontier).iter().map(|j| j.depth).collect();
    assert_eq!(depths, vec![1, 1, 2, 3]);
}

#[test]
fn dfs_takes_the_deepest_first() {
    let frontier = make(Some(3), ORDER_DFS);
    frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap();
    frontier
        .add(&format!("{SEED}mid/a/"), 2, None, None)
        .unwrap();
    frontier
        .add(&format!("{SEED}deep/a/b/"), 3, None, None)
        .unwrap();

    let depths: Vec<usize> = drain(&frontier).iter().map(|j| j.depth).collect();
    assert_eq!(depths, vec![3, 2, 1]);
}

#[test]
fn order_switch_reorders_work_already_queued() {
    // The reason this is a heap and not a queue with a fixed key: flipping the order must
    // re-order what is already queued, not only what is discovered afterwards.
    let frontier = make(Some(3), ORDER_BFS);
    for (depth, path) in [(1, "a/"), (2, "mid/a/"), (3, "deep/a/b/")] {
        frontier
            .add(&format!("{SEED}{path}"), depth, None, None)
            .unwrap();
    }
    let first = frontier.get().unwrap();
    assert_eq!(first.depth, 1);
    frontier.complete(&first, false, false);

    frontier.set_order(ORDER_DFS).unwrap();
    let depths: Vec<usize> = drain(&frontier).iter().map(|j| j.depth).collect();
    assert_eq!(depths, vec![3, 2]);
}

#[test]
fn an_unknown_order_is_refused_with_the_references_message() {
    let frontier = make(None, ORDER_BFS);
    assert_eq!(
        frontier.set_order("sideways").unwrap_err(),
        "unknown order: 'sideways'"
    );
    assert_eq!(frontier.order(), ORDER_BFS);
}

// ---------------------------------------------------------------- retries

#[test]
fn a_requeued_job_comes_back_and_is_not_double_counted() {
    let frontier = with_max_depth(Some(3));
    frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap();

    let job = frontier.get().unwrap();
    frontier.requeue(&job, Duration::ZERO);
    frontier.complete(&job, false, true);

    let again = frontier.get().unwrap();
    assert_eq!(again.url, job.url);
    assert_eq!(again.attempt, 1);
    frontier.complete(&again, false, false);

    let layer = frontier.layer_summary();
    assert_eq!(layer["1"], json!({"queued": 1, "done": 1, "failed": 0}));
}

#[test]
fn backoff_defers_without_blocking_and_without_terminating() {
    // A deferred job keeps the crawl alive even when nothing else is runnable. If get()
    // read an empty ready heap as "finished", every worker would exit while a job waited
    // out its backoff, and the crawl would report success having dropped it.
    let frontier = with_max_depth(Some(3));
    frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap();
    let job = frontier.get().unwrap();

    frontier.requeue(&job, Duration::from_millis(250));
    frontier.complete(&job, false, true);

    let started = Instant::now();
    let again = frontier
        .get()
        .expect("a deferred job is not the end of the crawl");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200),
        "returned after only {elapsed:?}"
    );
    frontier.complete(&again, false, false);
    assert!(frontier.get().is_none());
    assert!(frontier.finished());
}

#[test]
fn the_last_worker_can_requeue_without_the_job_being_lost() {
    // With one job outstanding and one worker holding it, the ready heap is empty. If a
    // second worker read that as "the crawl is over" before the first requeued, the job
    // would vanish. The in-flight count is what makes the second worker wait.
    let frontier = Arc::new(with_max_depth(Some(3)));
    frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap();
    let held = frontier.get().unwrap();

    let (tx, rx) = mpsc::channel();
    let other = Arc::clone(&frontier);
    thread::spawn(move || {
        let _ = tx.send(other.get());
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(60)).is_err(),
        "the second worker concluded the crawl was over"
    );

    frontier.requeue(&held, Duration::ZERO);
    frontier.complete(&held, false, true);

    let job = rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("the requeued job was lost");
    assert_eq!(job.url, held.url);
    frontier.complete(&job, false, false);
}

// ---------------------------------------------------------------- filters

#[test]
fn depth_cap() {
    let frontier = seed_depth(2);
    assert!(frontier.add(&format!("{SEED}a/b/"), 2, None, None).unwrap());
    assert!(!frontier
        .add(&format!("{SEED}a/b/c/"), 3, None, None)
        .unwrap());
}

#[test]
fn no_depth_cap_when_unlimited() {
    // Termination then rests on deduplication, not on a level limit: an arbitrarily deep but
    // finite directory must still be fully accepted.
    let frontier = with_max_depth(None);
    let deep = format!("{SEED}a/b/c/d/e/f/g/h/i/j/");
    assert!(frontier.add(&deep, 10, None, None).unwrap());
    assert!(frontier
        .add(&format!("{SEED}a/b/c/d/e/f/g/h/i/j/k/l/"), 12, None, None)
        .unwrap());
}

#[test]
fn scope_is_the_seed_directory() {
    let frontier = seed_depth(3);
    assert!(!frontier
        .add("http://examplexyz.onion/other/", 1, None, None)
        .unwrap());
    assert!(!frontier
        .add("http://elsewherexyz.onion/files/", 1, None, None)
        .unwrap());
    assert!(!frontier
        .add("http://examplexyz.onion/", 1, None, None)
        .unwrap());
    assert!(frontier
        .add(&format!("{SEED}deeper/"), 1, None, None)
        .unwrap());
}

#[test]
fn allow_offsite_lifts_the_scope() {
    let frontier = Frontier::new(FrontierOptions {
        seeds: vec![SEED.into()],
        max_depth: Some(3),
        order: ORDER_BFS.into(),
        include: None,
        exclude: None,
        allow_offsite: true,
        journal: None,
    })
    .unwrap();
    assert!(frontier
        .add("http://elsewherexyz.onion/files/", 1, None, None)
        .unwrap());
}

#[test]
fn include_and_exclude() {
    let frontier = Frontier::new(FrontierOptions {
        seeds: vec![SEED.into()],
        max_depth: Some(3),
        order: ORDER_BFS.into(),
        include: Some(Regex::new(r"/dumps?/").unwrap()),
        exclude: Some(Regex::new(r"/thumbs/").unwrap()),
        allow_offsite: false,
        journal: None,
    })
    .unwrap();
    assert!(frontier
        .add(&format!("{SEED}dump/"), 1, None, None)
        .unwrap());
    assert!(!frontier
        .add(&format!("{SEED}photos/"), 1, None, None)
        .unwrap());
    assert!(!frontier
        .add(&format!("{SEED}dump/thumbs/"), 2, None, None)
        .unwrap());
}

// ---------------------------------------------------------------- termination

#[test]
fn close_wakes_a_waiting_worker() {
    let frontier = Arc::new(with_max_depth(Some(3)));
    frontier.add(&format!("{SEED}a/"), 1, None, None).unwrap();
    let _held = frontier.get().unwrap();

    let (tx, rx) = mpsc::channel();
    let other = Arc::clone(&frontier);
    thread::spawn(move || {
        let _ = tx.send(other.get().is_none());
    });
    assert!(rx.recv_timeout(Duration::from_millis(60)).is_err());

    frontier.close();
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
}

// ---------------------------------------------------------------- host limiter

#[test]
fn host_limiter_is_per_host() {
    let limiter = Arc::new(HostLimiter::new(1));
    let a = limiter.enter("http://a.onion/x/");
    // A second request to the same host waits; a different host does not.
    let blocked = {
        let limiter = Arc::clone(&limiter);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _permit = limiter.enter("http://a.onion/y/");
            let _ = tx.send(());
        });
        rx
    };
    assert!(blocked.recv_timeout(Duration::from_millis(60)).is_err());
    drop(limiter.enter("http://b.onion/x/"));
    drop(a);
    assert!(blocked.recv_timeout(Duration::from_secs(5)).is_ok());
}

#[test]
fn a_host_permit_is_given_back_when_its_holder_panics() {
    let limiter = Arc::new(HostLimiter::new(1));
    let crashing = Arc::clone(&limiter);
    let outcome = thread::spawn(move || {
        let _permit = crashing.enter("http://a.onion/");
        panic!("the worker dies holding its place");
    })
    .join();
    assert!(outcome.is_err());
    // The permit was dropped during unwinding, so the host is not stuck at its cap.
    within(Duration::from_secs(5), move || {
        drop(limiter.enter("http://a.onion/z/"))
    });
}

#[test]
fn a_zero_limit_still_admits_one_request() {
    let limiter = HostLimiter::new(0);
    drop(limiter.enter("http://a.onion/"));
}

// ---------------------------------------------------------------- navigate's frontier cases

fn endpoint_entry(
    profile: &str,
    page: &str,
    path: &str,
) -> (RawEntry, Option<crawler::listing::Entry>) {
    let prof = find(&load_profiles(&[]).unwrap(), profile).unwrap().clone();
    let request = PageRequest {
        path: Some(String::new()),
        ..PageRequest::get(page)
    };
    let location = Location::of(&prof, page, &request);
    let raw = RawEntry {
        name: path.into(),
        is_dir: Some(true),
        ..RawEntry::default()
    };
    let entry = resolve(&location, &raw).unwrap();
    (raw, entry)
}

#[test]
fn the_frontier_does_not_repoint_an_endpoint_request() {
    // The frontier queues a job under the URL that identifies the directory, and keeps a plain
    // GET in step with the spelling it normalised. An endpoint request is the case where those
    // are two URLs on purpose, and rewriting it sends the crawl to a URL the target does not serve.
    let cases = [
        ("filebrowser", "GET", "http://h.onion/api/resources/pub"),
        (
            "laravel-filemanager",
            "GET",
            "http://h.onion/filemanager/jsonitems?working_dir=/pub&type=Files",
        ),
        (
            "elfinder",
            "GET",
            "http://h.onion/elfinder/connector?cmd=open&target=pub",
        ),
        ("alist", "POST", "http://h.onion/api/fs/list"),
        ("webdav-propfind", "PROPFIND", "http://h.onion/pub"),
    ];
    for (name, method, url) in cases {
        let (_, entry) = endpoint_entry(name, "http://h.onion/", "pub");
        let entry = entry.unwrap_or_else(|| panic!("{name}: no entry"));
        let frontier = Frontier::new(FrontierOptions {
            seeds: vec!["http://h.onion/".into()],
            max_depth: None,
            order: ORDER_BFS.into(),
            include: None,
            exclude: None,
            allow_offsite: false,
            journal: None,
        })
        .unwrap();
        assert!(frontier
            .add(&entry.url, 1, None, Some(&entry.listing_request()))
            .unwrap());
        let job = frontier.get().unwrap();
        let fetch = job.fetch();
        assert_eq!(
            (fetch.method.as_str(), fetch.url.as_str()),
            (method, url),
            "{name}"
        );
    }
}

#[test]
fn two_directories_behind_one_endpoint_are_two_jobs() {
    // Dedup folds URL spellings; it must not fold two directories sharing an endpoint.
    let prof = find(&load_profiles(&[]).unwrap(), "alist").unwrap().clone();
    let page = "http://h.onion/";
    let request = PageRequest {
        path: Some(String::new()),
        ..PageRequest::get(page)
    };
    let location = Location::of(&prof, page, &request);
    let frontier = Frontier::new(FrontierOptions {
        seeds: vec![page.into()],
        max_depth: None,
        order: ORDER_BFS.into(),
        include: None,
        exclude: None,
        allow_offsite: false,
        journal: None,
    })
    .unwrap();
    for name in ["pub", "dumps"] {
        let raw = RawEntry {
            name: name.into(),
            is_dir: Some(true),
            ..RawEntry::default()
        };
        let entry = resolve(&location, &raw).unwrap().unwrap();
        assert!(frontier
            .add(&entry.url, 1, None, Some(&entry.listing_request()))
            .unwrap());
    }
}

// ---------------------------------------------------------------- restore and the journal

#[derive(Default)]
struct Recorder {
    lines: Mutex<Vec<String>>,
}

impl Journal for Recorder {
    fn record_admitted(&self, url: &str, depth: usize, parent: Option<&str>, request: &Value) {
        let line =
            json!({"k": "add", "url": url, "depth": depth, "parent": parent, "request": request});
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn record_done(&self, url: &str) {
        self.lines
            .lock()
            .unwrap()
            .push(json!({"k": "done", "url": url}).to_string());
    }
}

fn record(url: &str, depth: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("url".into(), json!(url));
    m.insert("depth".into(), depth);
    m.insert("parent".into(), json!(SEED));
    m.insert("request".into(), Value::Null);
    m
}

#[test]
fn restore_settles_what_was_done_and_queues_what_was_not() {
    let journal = Arc::new(Recorder::default());
    let frontier = Frontier::new(FrontierOptions {
        seeds: vec![SEED.into()],
        max_depth: None,
        order: ORDER_BFS.into(),
        include: None,
        exclude: None,
        allow_offsite: false,
        journal: Some(journal.clone()),
    })
    .unwrap();
    let state = ResumeState {
        admitted: vec![
            record(&format!("{SEED}a/"), json!(1)),
            record(&format!("{SEED}b/"), json!("2")),
            record(&format!("{SEED}c/"), json!(null)),
        ],
        done: [format!("{SEED}a/")].into_iter().collect(),
    };
    assert_eq!(frontier.restore(&state).unwrap(), (3, 2));
    let urls: Vec<String> = drain(&frontier).into_iter().map(|j| j.url).collect();
    assert_eq!(urls, vec![format!("{SEED}c/"), format!("{SEED}b/")]);
    // Each admission is journalled again in this run, and a settled one is settled right after.
    let lines = journal.lines.lock().unwrap();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains(&format!("{SEED}a/")) && lines[0].contains(r#""k":"add""#));
    assert!(lines[1].contains(r#""k":"done""#) && lines[1].contains(&format!("{SEED}a/")));
}

#[test]
fn restore_reads_the_depth_as_int_or_zero() {
    // int(record.get("depth") or 0): a missing, empty or zero depth is 0, a string is parsed.
    let frontier = with_max_depth(None);
    let state = ResumeState {
        admitted: vec![
            record(&format!("{SEED}zero/"), json!("")),
            record(&format!("{SEED}text/"), json!(" 4 ")),
            record(&format!("{SEED}float/"), json!(2.9)),
        ],
        done: Default::default(),
    };
    frontier.restore(&state).unwrap();
    let mut depths: Vec<(String, usize)> = drain(&frontier)
        .into_iter()
        .map(|j| (j.url, j.depth))
        .collect();
    depths.sort();
    assert_eq!(
        depths,
        vec![
            (format!("{SEED}float/"), 2),
            (format!("{SEED}text/"), 4),
            (format!("{SEED}zero/"), 0),
        ]
    );
}

#[test]
fn restore_refuses_a_depth_python_would_not_parse() {
    let frontier = with_max_depth(None);
    let state = ResumeState {
        admitted: vec![record(&format!("{SEED}x/"), json!("deep"))],
        done: Default::default(),
    };
    let err = frontier.restore(&state).unwrap_err();
    assert_eq!(err, "invalid literal for int() with base 10: 'deep'");
}

#[test]
fn a_journalled_request_comes_back_as_the_same_request() {
    let frontier = with_max_depth(None);
    let request = PageRequest {
        method: "POST".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: Some("{\"path\": \"/pub\"}".into()),
        path: Some("/pub".into()),
        endpoint: true,
        ..PageRequest::get(&format!("{SEED}api"))
    };
    let mut rec = record(&format!("{SEED}api"), json!(1));
    rec.insert("request".into(), request_to_value(Some(&request)));
    let state = ResumeState {
        admitted: vec![rec],
        done: Default::default(),
    };
    frontier.restore(&state).unwrap();
    let job = frontier.get().unwrap();
    assert_eq!(job.request.as_ref(), Some(&request));
}

// ---------------------------------------------------------------- stress

/// Depth of the stress tree: each node below it has three children, down to this level.
const STRESS_DEPTH: usize = 6;

/// Expected directories below four roots: each node down to `STRESS_DEPTH` has three children.
/// Each one has a unique path, so dedup never folds two of them.
fn expected_urls() -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut frontier: Vec<(String, usize)> = (0..4).map(|i| (format!("{SEED}n{i}/"), 1)).collect();
    while let Some((url, depth)) = frontier.pop() {
        out.push((url.clone(), depth));
        if depth < STRESS_DEPTH {
            for i in 0..3 {
                frontier.push((format!("{url}c{i}/"), depth + 1));
            }
        }
    }
    out
}

/// A small deterministic generator, one per worker, so requeue decisions differ per thread
/// without the run depending on a clock.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn many_workers_and_random_requeues_lose_nothing_and_run_nothing_twice() {
    let outcome = within(Duration::from_secs(120), || {
        let frontier = Arc::new(with_max_depth(None));
        frontier.add(&format!("{SEED}n0/"), 1, None, None).unwrap();
        // Seed the other three roots the same way the tree expects them.
        for i in 1..4 {
            frontier
                .add(&format!("{SEED}n{i}/"), 1, None, None)
                .unwrap();
        }
        let expected = expected_urls();
        let runs: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let requeues = Arc::new(Mutex::new(0usize));
        let working = Arc::new(std::sync::atomic::AtomicBool::new(true));

        // Switch traversal order under the workers' feet: the re-keying must never lose or
        // duplicate a job. It runs on its own thread and stops once the workers are done.
        let flipper = {
            let frontier = Arc::clone(&frontier);
            let flag = Arc::clone(&working);
            thread::spawn(move || {
                let mut order = ORDER_DFS;
                while flag.load(std::sync::atomic::Ordering::Relaxed) {
                    frontier.set_order(order).unwrap();
                    order = if order == ORDER_DFS {
                        ORDER_BFS
                    } else {
                        ORDER_DFS
                    };
                    thread::sleep(Duration::from_micros(300));
                }
            })
        };

        thread::scope(|scope| {
            for worker in 0..16u64 {
                let frontier = Arc::clone(&frontier);
                let runs = Arc::clone(&runs);
                let requeues = Arc::clone(&requeues);
                scope.spawn(move || {
                    let mut rng = Lcg(worker.wrapping_mul(0x9E37_79B9) + 1);
                    while let Some(job) = frontier.get() {
                        // Roughly one job in five goes back on the heap with a small delay, up to
                        // three attempts. A requeue must neither lose the job nor run it twice.
                        if job.attempt < 3 && rng.next().is_multiple_of(5) {
                            frontier.requeue(&job, Duration::from_micros(rng.next() % 2000));
                            frontier.complete(&job, false, true);
                            *requeues.lock().unwrap() += 1;
                            continue;
                        }
                        // The work of a listing: admit the children, then count the run.
                        if job.depth < STRESS_DEPTH {
                            for i in 0..3 {
                                let child = format!("{}c{i}/", job.url);
                                frontier
                                    .add(&child, job.depth + 1, Some(&job.url), None)
                                    .unwrap();
                            }
                        }
                        // A small share of runs end as failures, which must still settle.
                        let failed = rng.next().is_multiple_of(50);
                        *runs.lock().unwrap().entry(job.url.clone()).or_insert(0) += 1;
                        frontier.complete(&job, failed, false);
                    }
                });
            }
        });
        working.store(false, std::sync::atomic::Ordering::Relaxed);
        flipper.join().unwrap();

        assert!(frontier.get().is_none());
        assert!(frontier.finished());
        assert_eq!(frontier.pending(), 0);
        assert_eq!(frontier.in_flight(), 0);
        let runs = Arc::try_unwrap(runs).unwrap().into_inner().unwrap();
        let requeued = *requeues.lock().unwrap();
        (
            expected,
            runs,
            frontier.layer_summary(),
            frontier.seen(),
            requeued,
        )
    });
    let (expected, runs, layers, seen, requeued) = outcome;

    let expected_set: std::collections::HashSet<String> =
        expected.iter().map(|(u, _)| u.clone()).collect();
    // Every directory ran exactly once: none lost, none run twice.
    assert_eq!(runs.len(), expected.len(), "directories run");
    for (url, count) in &runs {
        assert_eq!(*count, 1, "{url} ran {count} times");
        assert!(expected_set.contains(url), "unexpected {url}");
    }
    assert_eq!(seen, expected.len());
    assert!(requeued > 0, "the stress run never requeued anything");

    // Every queued job settled, and the layers add up.
    let mut queued = 0;
    let mut settled = 0;
    for (_, stats) in layers.as_object().unwrap() {
        queued += stats["queued"].as_u64().unwrap();
        settled += stats["done"].as_u64().unwrap() + stats["failed"].as_u64().unwrap();
    }
    assert_eq!(queued, settled);
    assert_eq!(settled as usize, expected.len());
}

#[test]
fn a_journal_records_admissions_in_the_order_they_were_accepted() {
    let journal = Arc::new(Recorder::default());
    let frontier = Frontier::new(FrontierOptions {
        seeds: vec![SEED.into()],
        max_depth: None,
        order: ORDER_DFS.into(),
        include: None,
        exclude: None,
        allow_offsite: false,
        journal: Some(journal.clone()),
    })
    .unwrap();
    for name in ["a/", "b/", "a/", "c/"] {
        frontier
            .add(&format!("{SEED}{name}"), 1, None, None)
            .unwrap();
    }
    let lines = journal.lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 3, "the duplicate is not journalled");
    assert!(lines[0].contains("/a/") && lines[1].contains("/b/") && lines[2].contains("/c/"));
}

#[test]
fn a_job_is_normalised_before_it_is_queued() {
    let frontier = with_max_depth(None);
    frontier
        .add("HTTP://EXAMPLEXYZ.ONION/files/./x/#frag", 1, None, None)
        .unwrap();
    let job = frontier.get().unwrap();
    assert_eq!(job.url, format!("{SEED}x/"));
    assert_eq!(job.attempt, 0);
    assert!(job.not_before.is_none());
    let _ = frontier
        .add("http://h.onion:abc/", 1, None, None)
        .unwrap_err();
}

#[test]
fn a_filter_that_gives_up_keeps_the_crawl_out() {
    // Python would match this for hours; fancy-regex stops at its backtrack limit.
    let endless = || Some(Regex::new(r"(x+x+)+(?=y)").unwrap());
    let url = format!("http://h.test/pub/{}/", "x".repeat(60));
    for (include, exclude) in [(None, endless()), (endless(), None)] {
        let frontier = Frontier::new(FrontierOptions {
            seeds: vec!["http://h.test/pub/".into()],
            max_depth: None,
            order: "bfs".into(),
            include,
            exclude,
            allow_offsite: false,
            journal: None,
        })
        .unwrap();
        assert_eq!(frontier.add(&url, 1, None, None), Ok(false));
    }
}

#[test]
fn a_child_admitted_after_the_stop_is_kept_but_never_handed_out() {
    // The crawl stops at --max-pages after the listing that reached it has queued its children.
    // The children stay in the frontier, so a resumed run finds them; no worker may take one.
    let frontier = make(None, ORDER_BFS);
    frontier.close();
    assert!(frontier
        .add("http://examplexyz.onion/files/child/", 1, Some(SEED), None)
        .unwrap());
    assert!(frontier.get().is_none());
}
