//! `--mode crawl`, `--detect` and their stream, through the binary. The crawl goes through a
//! SOCKS5 relay from test-support to an "Index of /" tree served on 127.0.0.1, so the whole
//! path is the real one except the Tor daemon. No test touches a farm, a Tor client or the
//! network: every SOCKS endpoint and HTTP server is one this file started.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use test_support::{dead_port, HttpServer, Request, Response, Socks5Server};

/// The tree the crawls walk: four directories, four files.
const TREE: &[(&str, &[&str])] = &[
    ("/", &["a/", "b/", "top.bin"]),
    ("/a/", &["c/", "a1.txt"]),
    ("/a/c/", &["deep.zip"]),
    ("/b/", &["b1.iso"]),
];
const FILES: &[(&str, &[u8])] = &[
    ("/a/a1.txt", b"alpha"),
    ("/a/c/deep.zip", b"zipzip"),
    ("/b/b1.iso", b"isoiso"),
    ("/top.bin", b"topbin"),
];

/// A listing server. `listing_delay` slows every listing; `hit` is set on the first one, so a
/// test knows the crawl has reached the server before it signals.
struct Site {
    port: u16,
    hit: Arc<AtomicBool>,
    _server: HttpServer,
}

fn site(tree: &'static [(&'static str, &'static [&'static str])], listing_delay: Duration) -> Site {
    let hit = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&hit);
    let server = HttpServer::start(
        Arc::new(move |req: &Request| -> Response {
            seen.store(true, Ordering::SeqCst);
            if let Some((_, links)) = tree.iter().find(|(p, _)| *p == req.path()) {
                std::thread::sleep(listing_delay);
                return Response::new(200)
                    .header("Content-Type", "text/html; charset=UTF-8")
                    .body(listing(req.path(), links).into_bytes());
            }
            if let Some((_, bytes)) = FILES.iter().find(|(p, _)| *p == req.path()) {
                return Response::new(200)
                    .header("Content-Type", "application/octet-stream")
                    .body(bytes.to_vec());
            }
            Response::error(404)
        }),
        None,
    );
    Site {
        port: server.port,
        hit,
        _server: server,
    }
}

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

fn seed(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

/// The binary in `dir`, with no farm and no tor it could find.
fn command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_onion-accelerator"));
    c.args(args)
        .current_dir(dir)
        .env("ONIONACCELERATOR_FARM_DIR", dir.join("farm"))
        .env("ONIONACCELERATOR_TOR", "/nonexistent/tor");
    c
}

fn run_in(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().expect("running the binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The one crawl directory a run made, and its stats.json.
fn only_crawl(dir: &Path) -> (PathBuf, serde_json::Value) {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir.join("crawls"))
        .expect("a crawls directory")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    let job = found.pop().unwrap();
    let stats = std::fs::read_to_string(job.join("stats.json")).expect("stats.json");
    (job, serde_json::from_str(&stats).unwrap())
}

/// Read one attached consumer's events until the stream ends.
fn read_events(addr: &str) -> Vec<serde_json::Value> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(format!("GET /events HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
        .unwrap();
    let mut r = BufReader::new(s);
    let mut line = String::new();
    while r.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
        line.clear();
    }
    let mut body = String::new();
    loop {
        let mut size = String::new();
        r.read_line(&mut size).unwrap();
        let n = usize::from_str_radix(size.trim(), 16).unwrap();
        let mut data = vec![0; n + 2];
        r.read_exact(&mut data).unwrap();
        if n == 0 {
            break;
        }
        body.push_str(std::str::from_utf8(&data[..n]).unwrap());
    }
    body.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Read a child's stdout until a line contains `needle`, and return that line. Panics if the
/// child closes its stdout first.
fn wait_for_line(out: &mut BufReader<std::process::ChildStdout>, needle: &str) -> String {
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            out.read_line(&mut line).unwrap() > 0,
            "no line with {needle:?}"
        );
        if line.contains(needle) {
            return line;
        }
    }
}

/// Spawn a stream-attached run, read the address it bound, and return the child and the events
/// its consumer saw. The child's stdout is drained in the background so it never blocks.
fn streamed(
    dir: &Path,
    args: &[&str],
) -> (std::process::ExitStatus, Vec<serde_json::Value>, String) {
    let mut child = command(dir, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut err = child.stderr.take().unwrap();
    let line = wait_for_line(&mut out, "event stream on http://");
    let addr = line
        .split("event stream on http://")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let drain = std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = out.read_to_string(&mut rest);
        rest
    });
    let errs = std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = err.read_to_string(&mut rest);
        rest
    });
    let events = read_events(&addr);
    let status = child.wait().unwrap();
    let stdout = drain.join().unwrap();
    let _ = errs.join();
    (status, events, stdout)
}

fn kinds(events: &[serde_json::Value]) -> Vec<&str> {
    events.iter().map(|e| e["kind"].as_str().unwrap()).collect()
}

// ----------------------------------------------------------------- refusals before any contact

#[test]
fn a_negative_max_depth_is_a_usage_error_before_anything_is_contacted() {
    let dir = tempfile::tempdir().unwrap();
    let socks = Socks5Server::new();
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--socks",
            &socks.address(),
            "--url",
            "http://a.test/",
            "--max-depth",
            "-1",
        ],
    );
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("error: --max-depth must be 0 or more"),
        "{}",
        text(&out.stderr)
    );
    assert!(!dir.path().join("crawls").exists());
}

#[test]
fn dead_socks_endpoints_are_refused_with_the_reference_message() {
    let dir = tempfile::tempdir().unwrap();
    let dead = format!("127.0.0.1:{}", dead_port());
    for mode in [
        &["--mode", "crawl"][..],
        &["--mode", "crawl", "--detect"][..],
    ] {
        let mut args = mode.to_vec();
        args.extend_from_slice(&["--socks", &dead, "--url", "http://a.test/"]);
        let out = run_in(dir.path(), &args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let log = text(&out.stdout);
        assert!(
            log.contains("None of the --socks endpoints are reachable."),
            "{log}"
        );
        assert!(
            log.contains("No usable proxies available. Aborting."),
            "{log}"
        );
    }
    assert!(!dir.path().join("crawls").exists());
}

#[test]
fn an_unknown_profile_fails_detection_with_exit_1_and_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let socks = Socks5Server::new();
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--detect",
            "--profile",
            "nosuch",
            "--socks",
            &socks.address(),
            "--url",
            "http://a.test/",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stdout).contains("unknown crawl profile 'nosuch'; have: "),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(socks.connections(), 0);
}

#[test]
fn a_bad_include_pattern_is_refused_before_the_crawl_starts() {
    let dir = tempfile::tempdir().unwrap();
    let socks = Socks5Server::new();
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--include",
            "(",
            "--socks",
            &socks.address(),
            "--url",
            "http://a.test/",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("Bad --include/--exclude regex: "));
    assert!(!dir.path().join("crawls").exists());
}

// ----------------------------------------------------------------- --detect

#[test]
fn detect_exits_0_when_a_template_reads_the_seed_and_says_the_command_to_crawl_with() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::ZERO);
    let socks = Socks5Server::new();
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--detect",
            "--socks",
            &socks.address(),
            "--url",
            &seed(s.port),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
    let log = text(&out.stdout);
    assert!(log.contains(&seed(s.port)), "{log}");
    assert!(log.contains("--profile"), "{log}");
    assert!(log.contains("detection finished (exit 0)."), "{log}");
}

#[test]
fn detect_exits_1_when_nothing_reads_the_seed() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(&[], Duration::ZERO);
    let socks = Socks5Server::new();
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--detect",
            "--socks",
            &socks.address(),
            "--url",
            &seed(s.port),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(text(&out.stdout).contains("detection finished (exit 1)."));
}

#[test]
fn detect_streams_its_result_and_a_run_stop_to_a_consumer() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::ZERO);
    let socks = Socks5Server::new();
    let url = seed(s.port);
    let (status, events, _) = streamed(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--detect",
            "--socks",
            &socks.address(),
            "--url",
            &url,
            "--stream",
            "127.0.0.1:0",
            "--stream-wait",
        ],
    );
    assert_eq!(status.code(), Some(0));
    let k = kinds(&events);
    assert_eq!(k[0], "stream.hello");
    assert_eq!(k[1], "run.start");
    assert_eq!(events[1]["data"]["mode"], "detect");
    let result = events
        .iter()
        .find(|e| e["kind"] == "detect.result")
        .unwrap();
    assert_eq!(result["data"]["seed"], url);
    assert_eq!(result["data"]["usable"], true);
    let stop = events.last().unwrap();
    assert_eq!(stop["kind"], "run.stop");
    assert_eq!(stop["data"]["matched"], 1);
    assert_eq!(stop["data"]["stopped_because"], "finished");
}

// ----------------------------------------------------------------- a crawl

#[test]
fn a_crawl_through_socks_writes_its_report_and_exits_0() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::ZERO);
    let socks = Socks5Server::new();
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--socks",
            &socks.address(),
            "--url",
            &seed(s.port),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
    let log = text(&out.stdout);
    assert!(log.contains("Crawl manifest: "), "{log}");
    assert!(log.contains("crawl mode finished (exit 0)."), "{log}");
    let (job, stats) = only_crawl(dir.path());
    assert_eq!(stats["stopped_because"], "completed");
    assert_eq!(stats["totals"]["directories"], 4);
    assert_eq!(stats["totals"]["files"], 4);
    assert!(job.join("urls.txt").exists());
    assert!(job.join("tree.txt").exists());
    assert!(
        socks.connections() > 0,
        "the crawl went through the SOCKS relay"
    );
}

#[test]
fn a_crawl_streams_every_event_and_ends_with_a_run_stop_that_says_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::ZERO);
    let socks = Socks5Server::new();
    let url = seed(s.port);
    let (status, events, _) = streamed(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--socks",
            &socks.address(),
            "--url",
            &url,
            "--stream",
            "127.0.0.1:0",
            "--stream-wait",
        ],
    );
    assert_eq!(status.code(), Some(0));
    let k = kinds(&events);
    assert_eq!(k[0], "stream.hello");
    assert_eq!(k[1], "run.start");
    assert_eq!(events[1]["data"]["target"], serde_json::json!([url]));
    assert!(k.contains(&"crawl.dir"), "{k:?}");
    assert!(k.contains(&"crawl.file"), "{k:?}");
    let stop = events.last().unwrap();
    assert_eq!(stop["kind"], "run.stop");
    assert_eq!(stop["data"]["mode"], "crawl");
    assert_eq!(stop["data"]["stopped_because"], "completed");
    assert_eq!(stop["data"]["files"], 4);
    assert_eq!(stop["data"]["downloaded"], 0);
    assert_eq!(k.iter().filter(|x| **x == "run.stop").count(), 1);
}

#[test]
fn download_fetches_what_the_crawl_found_and_the_run_stop_counts_it() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::ZERO);
    let socks = Socks5Server::new();
    let (status, events, _) = streamed(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--download",
            "--socks",
            &socks.address(),
            "--url",
            &seed(s.port),
            "--stream",
            "127.0.0.1:0",
            "--stream-wait",
        ],
    );
    assert_eq!(status.code(), Some(0));
    assert_eq!(events.last().unwrap()["data"]["downloaded"], 4);
    let downloads = dir.path().join("downloads");
    let mut names = Vec::new();
    let mut stack = vec![downloads];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                names.push(p.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    // Each with its custody record beside it.
    let expected: Vec<String> = ["a1.txt", "b1.iso", "deep.zip", "top.bin"]
        .iter()
        .flat_map(|name| [name.to_string(), format!("{name}.oa.json")])
        .collect();
    assert_eq!(names, expected);
}

#[test]
fn a_run_that_is_not_started_yet_is_stopped_by_ctrl_c_with_exit_130() {
    // Waiting for a consumer is not a crawl: no stopper is held, so the default answer applies.
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::ZERO);
    let socks = Socks5Server::new();
    let mut child = command(
        dir.path(),
        &[
            "--mode",
            "crawl",
            "--socks",
            &socks.address(),
            "--url",
            &seed(s.port),
            "--stream",
            "127.0.0.1:0",
            "--stream-wait",
        ],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    wait_for_line(&mut out, "Waiting for a consumer");
    send(&child, libc::SIGINT);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    assert!(!s.hit.load(Ordering::SeqCst), "the crawl never started");
}

// ----------------------------------------------------------------- signals during a crawl

fn send(child: &Child, sig: i32) {
    // SAFETY: signalling a child this test started, by its pid.
    unsafe { libc::kill(child.id() as libc::pid_t, sig) };
}

/// Start a slow crawl, wait until its first listing request is on the server, and return it
/// with its stdout reader. Its first listing takes a few seconds, so a signal lands mid-request.
fn slow_crawl(
    dir: &Path,
    s: &Site,
    socks: &Socks5Server,
) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut child = command(
        dir,
        &[
            "--mode",
            "crawl",
            "--socks",
            &socks.address(),
            "--url",
            &seed(s.port),
        ],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !s.hit.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "the crawl never reached the server"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    (child, out)
}

#[test]
fn sigint_during_a_crawl_stops_it_cleanly_and_a_second_one_is_absorbed() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::from_millis(1500));
    let socks = Socks5Server::new();
    let (mut child, mut out) = slow_crawl(dir.path(), &s, &socks);

    send(&child, libc::SIGINT);
    std::thread::sleep(Duration::from_millis(100));
    send(&child, libc::SIGINT);
    let drain = std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = out.read_to_string(&mut rest);
        rest
    });
    let status = child.wait().unwrap();
    let log = drain.join().unwrap();

    // The listing under way finishes; then the report is written and the run exits as a run that
    // listed something does.
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(log.contains("stopping crawl: signal SIGINT"), "{log}");
    let (_, stats) = only_crawl(dir.path());
    assert_eq!(stats["stopped_because"], "signal SIGINT");
    assert!(stats["totals"]["directories"].as_u64().unwrap() >= 1);
}

#[test]
fn sigterm_during_a_crawl_stops_it_the_same_way() {
    let dir = tempfile::tempdir().unwrap();
    let s = site(TREE, Duration::from_millis(1500));
    let socks = Socks5Server::new();
    let (mut child, mut out) = slow_crawl(dir.path(), &s, &socks);

    send(&child, libc::SIGTERM);
    let drain = std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = out.read_to_string(&mut rest);
        rest
    });
    let status = child.wait().unwrap();
    drain.join().unwrap();

    assert_eq!(status.code(), Some(0));
    let (_, stats) = only_crawl(dir.path());
    assert_eq!(stats["stopped_because"], "signal SIGTERM");
}
