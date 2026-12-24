//! The crawl orchestrator end to end, against an "Index of /" tree served by test-support's
//! HTTP server. The pool dials the server directly (`RunOptions::direct`): the endpoints are
//! labels that point at nothing, so no SOCKS daemon and no Tor is involved.
//!
//! Covers what the reference's crawl does for a run: a full tree, retries, a subtree given up
//! on, the budgets, a run resumed from its journal, the layer switch, filters, a signal, and
//! the refusal of an unknown profile.

use crawler::config::CrawlConfig;
use crawler::crawl::{crawl, detect_targets, Interrupts, RunOptions, Stopper};
use crawler::listing::ListingEngine;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use test_support::{dead_port, HttpServer, Request, Response};

/// What the test site serves at one path.
#[derive(Clone)]
enum Node {
    /// A directory listing linking these names. A trailing slash marks a subdirectory.
    Dir(&'static [&'static str]),
    /// A file, with these bytes.
    File(&'static [u8]),
}

use Node::{Dir, File};

/// The tree most tests crawl: four directories, four files.
const TREE: &[(&str, Node)] = &[
    ("/", Dir(&["a/", "b/", "top.bin"])),
    ("/a/", Dir(&["c/", "a1.txt"])),
    ("/a/c/", Dir(&["deep.zip"])),
    ("/a/a1.txt", File(b"alpha")),
    ("/a/c/deep.zip", File(b"zipzip")),
    ("/b/", Dir(&["b1.iso"])),
    ("/b/b1.iso", File(b"isoiso")),
    ("/top.bin", File(b"topbin")),
];

/// The site: its tree, how many 503s each path answers first, and how long a listing takes.
struct Site {
    port: u16,
    _server: HttpServer,
}

fn site(tree: &[(&str, Node)], flaky: &[(&str, usize)], listing_delay: Duration) -> Site {
    let nodes: HashMap<String, Node> = tree
        .iter()
        .map(|(p, n)| (p.to_string(), n.clone()))
        .collect();
    let flaky = Mutex::new(
        flaky
            .iter()
            .map(|(p, n)| (p.to_string(), *n))
            .collect::<HashMap<String, usize>>(),
    );
    let server = HttpServer::start(
        Arc::new(move |req: &Request| -> Response {
            {
                let mut left = flaky.lock().unwrap();
                if let Some(n) = left.get_mut(req.path()) {
                    if *n > 0 {
                        *n -= 1;
                        return Response::new(503)
                            .header("Retry-After", "0")
                            .body(b"busy\n".to_vec());
                    }
                }
            }
            match nodes.get(req.path()) {
                Some(Node::Dir(links)) => {
                    std::thread::sleep(listing_delay);
                    Response::new(200)
                        .header("Content-Type", "text/html; charset=UTF-8")
                        .body(listing(req.path(), links).into_bytes())
                }
                Some(Node::File(bytes)) => Response::new(200)
                    .header("Content-Type", "application/octet-stream")
                    .body(bytes.to_vec()),
                None => Response::error(404),
            }
        }),
        None,
    );
    Site {
        port: server.port,
        _server: server,
    }
}

/// An Apache-style listing, the shape the structural reader is built for.
fn listing(path: &str, links: &[&str]) -> String {
    let mut html = format!(
        "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 3.2 Final//EN\">\n<html>\n <head>\n  \
         <title>Index of {path}</title>\n </head>\n <body>\n<h1>Index of {path}</h1>\n<pre>\
         <a href=\"../\">Parent Directory</a>                             -   \n"
    );
    for link in links {
        if link.ends_with('/') {
            html.push_str(&format!(
                "<a href=\"{link}\">{link}</a>                2023-11-02 14:31    -   \n"
            ));
        } else {
            html.push_str(&format!(
                "<a href=\"{link}\">{link}</a>             2023-11-02 14:28  4.1K  \n"
            ));
        }
    }
    html.push_str("</pre>\n<address>Apache/2.4.52 (Ubuntu) Server</address>\n</body></html>\n");
    html
}

fn config(port: u16, work: &Path, job: &str) -> CrawlConfig {
    let mut config = CrawlConfig::new(vec![format!("http://127.0.0.1:{port}/")]);
    config.out_dir = work.join("crawls").join(job).display().to_string();
    config.job_id = job.to_string();
    config.circuits_per_endpoint = 1;
    config.per_host = 4;
    config.connect_timeout = 5.0;
    config.read_timeout = 10.0;
    config.total_timeout = 20.0;
    config
}

/// Two lanes, so two workers. The endpoints are labels: direct dialling never reaches them.
fn options() -> RunOptions {
    RunOptions {
        endpoints: vec![
            format!("127.0.0.1:{}", dead_port()),
            format!("127.0.0.1:{}", dead_port()),
        ],
        user_agents: vec!["crawl-test/1".into()],
        direct: true,
        sink: None,
        interrupts: None,
    }
}

fn run(config: &CrawlConfig) -> (Value, Vec<String>) {
    crawl(config, &options()).expect("the crawl runs")
}

fn read_lines(path: impl AsRef<Path>) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

fn total(stats: &Value, field: &str) -> u64 {
    stats["totals"][field].as_u64().unwrap()
}

#[test]
fn a_small_tree_is_crawled_to_the_end_and_every_artefact_is_written() {
    let s = site(TREE, &[], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let cfg = config(s.port, work.path(), "job-tree");

    let (stats, files) = run(&cfg);

    assert_eq!(stats["stopped_because"], "completed");
    assert_eq!(total(&stats, "directories"), 4);
    assert_eq!(total(&stats, "files"), 4);
    assert_eq!(files.len(), 4);
    assert!(files.windows(2).all(|w| w[0] <= w[1]), "sorted: {files:?}");
    let out = Path::new(&cfg.out_dir);
    assert_eq!(read_lines(out.join("urls.txt")), files);
    assert!(out.join("tree.txt").exists());
    assert_eq!(stats["job_id"], "job-tree");

    // stats.json's config record: the keys, in the reference's order.
    let keys: Vec<&str> = stats["config"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "max_depth",
            "order",
            "workers",
            "circuits",
            "per_host",
            "retries",
            "max_pages",
            "time_budget",
            "allow_offsite",
            "include",
            "exclude",
            "profile",
            "templates",
            "resumed_from",
        ]
    );
    assert_eq!(stats["config"]["workers"], 2);
    assert_eq!(stats["config"]["circuits"], 2);
    assert_eq!(stats["config"]["order"], "bfs");
    assert_eq!(stats["config"]["include"], Value::Null);
}

#[test]
fn a_transient_failure_is_retried_and_the_directory_is_still_listed() {
    let s = site(TREE, &[("/b/", 2)], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let cfg = config(s.port, work.path(), "job-retry");

    let (stats, files) = run(&cfg);

    assert_eq!(stats["stopped_because"], "completed");
    assert_eq!(total(&stats, "retries"), 2);
    assert_eq!(total(&stats, "directories"), 4);
    assert_eq!(files.len(), 4);
}

#[test]
fn a_directory_that_never_answers_is_abandoned_and_the_run_says_incomplete() {
    let s = site(TREE, &[("/a/", 100)], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let cfg = config(s.port, work.path(), "job-abandon");

    let (stats, files) = run(&cfg);

    // /a/ and everything under it is given up on; the rest of the tree is still crawled.
    assert_eq!(stats["stopped_because"], "incomplete");
    assert!(total(&stats, "abandoned") >= 1, "{stats}");
    assert_eq!(total(&stats, "directories"), 2);
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files.iter().all(|f| !f.contains("/a/")), "{files:?}");
}

#[test]
fn max_pages_stops_the_crawl_and_says_why() {
    let s = site(TREE, &[], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let mut cfg = config(s.port, work.path(), "job-pages");
    cfg.max_pages = Some(2);

    let (stats, _) = run(&cfg);

    assert_eq!(stats["stopped_because"], "max_pages (2) reached");
    assert!(total(&stats, "directories") >= 2, "{stats}");
    assert_eq!(stats["config"]["max_pages"], 2);
}

#[test]
fn the_time_budget_stops_a_slow_crawl_at_the_deadline() {
    let s = site(TREE, &[], Duration::from_millis(1500));
    let work = tempfile::tempdir().unwrap();
    let mut cfg = config(s.port, work.path(), "job-budget");
    cfg.time_budget = Some(1.0);

    let started = std::time::Instant::now();
    let (stats, _) = run(&cfg);

    assert_eq!(stats["stopped_because"], "time budget (1s) expired");
    // The request under way finishes; nothing after it starts.
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(stats["config"]["time_budget"], 1.0);
}

#[test]
fn a_run_stopped_midway_resumes_from_its_journal_and_lists_only_what_is_left() {
    let s = site(TREE, &[], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let mut first = config(s.port, work.path(), "job-first");
    first.max_pages = Some(1);
    let (stats1, files1) = run(&first);
    assert_eq!(total(&stats1, "directories"), 1);

    let mut second = config(s.port, work.path(), "job-second");
    second.resume = Some(first.out_dir.clone());
    let (stats2, files2) = run(&second);

    // Each directory is listed by exactly one of the two runs, and so is each file.
    assert_eq!(
        total(&stats1, "directories") + total(&stats2, "directories"),
        4
    );
    assert_eq!(files1.len() + files2.len(), 4);
    assert_eq!(stats2["stopped_because"], "completed");
    assert_eq!(stats2["config"]["resumed_from"], first.out_dir);
}

#[test]
fn switch_after_turns_the_traversal_once_and_the_record_shows_where_it_ended() {
    let s = site(TREE, &[], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let mut cfg = config(s.port, work.path(), "job-switch");
    cfg.switch_after = Some(1);

    let (stats, _) = run(&cfg);

    assert_eq!(total(&stats, "directories"), 4);
    assert_eq!(stats["config"]["order"], "dfs");
}

#[test]
fn exclude_keeps_matching_directories_out_and_is_recorded_as_written() {
    let s = site(TREE, &[], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let mut cfg = config(s.port, work.path(), "job-exclude");
    cfg.exclude = CrawlConfig::compile_filter(Some("/b/")).unwrap();

    let (stats, files) = run(&cfg);

    assert_eq!(total(&stats, "directories"), 3);
    assert!(files.iter().all(|f| !f.contains("/b/")), "{files:?}");
    assert_eq!(stats["config"]["exclude"], "/b/");
}

#[test]
fn a_signal_stops_the_crawl_and_a_second_one_is_absorbed() {
    let s = site(TREE, &[], Duration::from_millis(800));
    let work = tempfile::tempdir().unwrap();
    let cfg = config(s.port, work.path(), "job-signal");

    // The run hands over its stopper and keeps the guard; dropping the guard must unregister.
    let slot: Arc<Mutex<Option<Stopper>>> = Arc::new(Mutex::new(None));
    let dropped = Arc::new(Mutex::new(false));
    struct Flag(Arc<Mutex<bool>>);
    impl Drop for Flag {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = true;
        }
    }
    let registry = {
        let slot = Arc::clone(&slot);
        let dropped = Arc::clone(&dropped);
        Arc::new(move |stop: Stopper| -> Box<dyn Send> {
            *slot.lock().unwrap() = Some(stop);
            Box::new(Flag(Arc::clone(&dropped)))
        }) as Interrupts
    };
    let mut opts = options();
    opts.interrupts = Some(registry);

    let runner = std::thread::spawn(move || crawl(&cfg, &opts).expect("the crawl runs"));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let stopper = loop {
        if let Some(stop) = slot.lock().unwrap().take() {
            break stop;
        }
        assert!(
            !runner.is_finished(),
            "the crawl ended before it held a stopper"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the crawl never held a stopper"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    // The first signal stops it; the second finds it already stopping and does nothing.
    std::thread::sleep(Duration::from_millis(150));
    stopper(2);
    stopper(15);
    let (stats, _) = runner.join().unwrap();

    assert_eq!(stats["stopped_because"], "signal SIGINT");
    assert!(total(&stats, "directories") >= 1);
    assert!(
        *dropped.lock().unwrap(),
        "the guard is dropped when the run ends"
    );
}

#[test]
fn an_unknown_profile_is_refused_before_anything_is_written() {
    let s = site(TREE, &[], Duration::ZERO);
    let work = tempfile::tempdir().unwrap();
    let mut cfg = config(s.port, work.path(), "job-noprofile");
    cfg.profile = Some("nosuchprofile".into());

    let err = crawl(&cfg, &options()).unwrap_err();

    assert!(
        err.starts_with("unknown crawl profile 'nosuchprofile'; have: "),
        "{err}"
    );
    assert!(!Path::new(&cfg.out_dir).exists());
}

#[test]
fn detect_reports_the_template_that_reads_the_seed() {
    let s = site(TREE, &[], Duration::ZERO);
    let cfg = CrawlConfig::new(vec![format!("http://127.0.0.1:{}/", s.port)]);
    let engine = ListingEngine::build(None, &[], false).unwrap();

    let results = detect_targets(&engine, &cfg, &options()).unwrap();

    assert_eq!(results.len(), 1);
    let (seed, findings) = &results[0];
    assert_eq!(seed, &cfg.seeds[0]);
    assert!(findings.iter().any(|f| f.usable()), "{findings:?}");
}
