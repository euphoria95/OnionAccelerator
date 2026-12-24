//! multi and partial mode end to end, through local SOCKS5 servers to local origins.
//! Ports tests/test_local_paths.py and tests/test_download_integrity.py, and adds the
//! end-to-end cases the Python suite leaves to its parity harness.
//!
//! The download directories are relative to the working directory, as in the reference,
//! so every test that writes runs in its own temp directory under one process-wide lock.

use onion_accelerator::download::{
    multi_download_mode, partial_download_mode, Plan, DOWNLOAD_MODE,
};
use onion_accelerator::paths::{url_to_local_path, warn_on_path_collisions};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use test_support::*;

static CWD: Mutex<()> = Mutex::new(());

/// Run `f` with a fresh temp directory as the working directory.
fn in_tmp<R>(f: impl FnOnce(&Path) -> R) -> R {
    let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let old = std::env::current_dir().unwrap();
    std::env::set_current_dir(dir.path()).unwrap();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(dir.path())));
    std::env::set_current_dir(old).unwrap();
    match r {
        Ok(r) => r,
        Err(p) => std::panic::resume_unwind(p),
    }
}

fn plan(retries: usize) -> Plan {
    Plan {
        retries,
        ..Plan::default()
    }
}

/// The downloads themselves, without the custody record each one leaves beside it.
fn payloads(root: &Path) -> Vec<PathBuf> {
    let mut files = files_under(root);
    files.retain(|p| !p.to_string_lossy().ends_with(".oa.json"));
    files
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

// ------------------------------------------------------------------ local paths

const HOST: &str = "examplexyz.onion";

fn local(path: &str) -> PathBuf {
    url_to_local_path(&format!("http://{HOST}{path}"), "downloads", true)
}

#[test]
fn the_remote_tree_is_mirrored() {
    assert_eq!(
        local("/a/b/readme.txt"),
        Path::new("downloads").join(HOST).join("a/b/readme.txt")
    );
    // Percent-encoding is spelling, not structure: %20 is part of a name.
    assert_eq!(
        local("/a/my%20docs/readme.txt"),
        Path::new("downloads")
            .join(HOST)
            .join("a/my docs/readme.txt")
    );
}

#[test]
fn an_encoded_separator_still_nests() {
    assert_eq!(
        local("/TOK/dumps%2Fraw/part.bin"),
        local("/TOK/dumps/raw/part.bin")
    );
    assert_eq!(
        local("/TOK/dumps%2Fraw/part.bin"),
        Path::new("downloads")
            .join(HOST)
            .join("TOK/dumps/raw/part.bin")
    );
}

#[test]
fn nothing_escapes_the_download_directory() {
    let root = Path::new("downloads").join(HOST);
    for path in [
        "/../../etc/passwd",
        "/a/..%2F..%2Fetc/passwd",
        "/a/%2e%2e%2f%2e%2e%2fetc/passwd",
        "/a/..%5C..%5Cwindows",
        "/%2F%2F/etc/passwd",
    ] {
        let got = local(path);
        assert!(
            got.starts_with(&root),
            "{path} escaped to {}",
            got.display()
        );
        assert!(
            got.components()
                .all(|c| !matches!(c, std::path::Component::ParentDir)),
            "{path} kept a '..': {}",
            got.display()
        );
    }
}

// ------------------------------------------------------------------ collisions

#[test]
fn flat_layout_collisions_are_counted() {
    let urls: Vec<String> = (1..=3)
        .map(|i| format!("http://h.onion/a/v{i}/Thumbs.db"))
        .collect();
    assert_eq!(warn_on_path_collisions(&urls, false, "downloads"), 2);
    assert_eq!(warn_on_path_collisions(&urls, true, "downloads"), 0);
}

#[test]
fn distinct_basenames_never_collide() {
    let urls = s(&["http://h.onion/a/one.txt", "http://h.onion/b/two.txt"]);
    assert_eq!(warn_on_path_collisions(&urls, false, "downloads"), 0);
}

// ------------------------------------------------------------------ clobbering

/// An origin that promises 1000 bytes, sends 10, and hangs up: a mid-body failure, after
/// the temp file exists.
fn truncating_origin() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for sock in listener.incoming().flatten() {
            let mut r = BufReader::new(sock);
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = r.get_mut().write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 1000\r\n\r\n0123456789",
            );
        }
    });
    port
}

#[test]
fn a_failed_download_leaves_an_existing_file_alone() {
    let socks = Socks5Server::new();
    let port = truncating_origin();
    in_tmp(|_| {
        let url = format!("http://127.0.0.1:{port}/a/v3/Thumbs.db");
        let out = url_to_local_path(&url, "downloads", false);
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, b"the good file that arrived earlier").unwrap();
        let results = multi_download_mode(std::slice::from_ref(&url), &[socks.address()], &plan(1));
        assert!(!results[0].ok);
        assert_eq!(
            std::fs::read(&out).unwrap(),
            b"the good file that arrived earlier"
        );
    });
}

#[test]
fn no_partial_files_are_left_behind() {
    let socks = Socks5Server::new();
    let port = truncating_origin();
    in_tmp(|cwd| {
        let results = multi_download_mode(
            &[format!("http://127.0.0.1:{port}/a/thing.zip")],
            &[socks.address()],
            &plan(1),
        );
        assert!(!results[0].ok);
        assert_eq!(files_under(cwd), Vec::<PathBuf>::new());
    });
}

// ------------------------------------------------------------------ multi, end to end

/// A tree of files to serve, written into `root`.
fn write_tree(root: &Path, files: &[(&str, Vec<u8>)]) {
    for (rel, data) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn multi_mirrors_a_tree_through_the_pool_at_the_umask() {
    let origin_dir = tempfile::tempdir().unwrap();
    let files = [
        ("a/one.bin", pattern(200_000, 1)),
        ("b/one.bin", pattern(300_000, 2)),
        ("c/d/two.txt", b"hello\n".to_vec()),
    ];
    write_tree(origin_dir.path(), &files);
    let origin = RangeServer::with(RangeOptions {
        root: Some(origin_dir.path().to_path_buf()),
        ..RangeOptions::default()
    });
    let (p1, p2) = (Socks5Server::new(), Socks5Server::new());
    in_tmp(|cwd| {
        let urls: Vec<String> = files.iter().map(|(rel, _)| origin.url(rel)).collect();
        let plan = Plan {
            preserve_path: true,
            circuits_per_endpoint: 2,
            ..Plan::default()
        };
        multi_download_mode(&urls, &[p1.address(), p2.address()], &plan);
        let host = format!("127.0.0.1_{}", origin.http.port);
        for (rel, data) in &files {
            let got = cwd.join("downloads").join(&host).join(rel);
            assert_eq!(&std::fs::read(&got).unwrap(), data, "{rel}");
            let mode = std::fs::metadata(&got).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, *DOWNLOAD_MODE, "{rel} has mode {mode:o}");
        }
        // Nothing but the downloads, each with its record.
        assert_eq!(payloads(&cwd.join("downloads")).len(), files.len());
        assert_eq!(files_under(&cwd.join("downloads")).len(), 2 * files.len());
    });
    // Every lane has a circuit of its own: no request goes out without a credential.
    for p in [&p1, &p2] {
        assert!(
            !p.credentials().contains_key("<anonymous>"),
            "{:?}",
            p.credentials()
        );
    }
    assert!(p1.connections() + p2.connections() >= files.len());
}

#[test]
fn multi_retries_a_dead_proxy_on_a_live_one() {
    let origin_dir = tempfile::tempdir().unwrap();
    write_tree(origin_dir.path(), &[("f.bin", pattern(5000, 7))]);
    let origin = RangeServer::with(RangeOptions {
        root: Some(origin_dir.path().to_path_buf()),
        ..RangeOptions::default()
    });
    let live = Socks5Server::new();
    let dead = format!("127.0.0.1:{}", dead_port());
    in_tmp(|cwd| {
        // The dead proxy is first in rotation, so the first attempt fails on it.
        multi_download_mode(
            &[origin.url("f.bin")],
            &[dead.clone(), live.address()],
            &plan(3),
        );
        let got = cwd
            .join("downloads")
            .join(format!("127.0.0.1_{}", origin.http.port))
            .join("f.bin");
        assert_eq!(std::fs::read(got).unwrap(), pattern(5000, 7));
    });
}

/// An origin answering every path from a closure, logging each request.
fn origin(
    handler: impl Fn(&Request) -> Response + Send + Sync + 'static,
) -> (HttpServer, Arc<Mutex<Vec<Request>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    let srv = HttpServer::start(
        Arc::new(move |r: &Request| {
            l.lock().unwrap().push(r.clone());
            handler(r)
        }),
        None,
    );
    (srv, log)
}

#[test]
fn an_error_page_is_never_saved_under_the_files_name() {
    let (srv, _) = origin(|r| match r.path() {
        "/model.STEP" => Response::new(200)
            .header("Content-Type", "text/html; charset=utf-8")
            .body(b"<html>not available</html>".to_vec()),
        "/note.txt" => Response::new(404)
            .header("Content-Type", "text/plain")
            .body(b"the note itself".to_vec()),
        _ => Response::new(404).body(b"gone".to_vec()),
    });
    let socks = Socks5Server::new();
    in_tmp(|cwd| {
        let base = srv.base();
        multi_download_mode(
            &[
                format!("{base}/model.STEP"),
                format!("{base}/note.txt"),
                format!("{base}/bare404.bin"),
            ],
            &[socks.address()],
            &plan(1),
        );
        let dir = cwd
            .join("downloads")
            .join(format!("127.0.0.1_{}", srv.port));
        assert!(
            !dir.join("model.STEP").exists(),
            "markup for a .STEP is an error page"
        );
        assert_eq!(
            std::fs::read(dir.join("note.txt")).unwrap(),
            b"the note itself",
            "a 404 with a believable body is the file"
        );
        assert!(
            !dir.join("bare404.bin").exists(),
            "a bad status with no content type is a failure"
        );
    });
}

#[test]
fn requests_look_like_requests_and_encoded_bodies_are_decoded() {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(b"plain text, sent gzipped\n").unwrap();
    let gzipped = gz.finish().unwrap();
    let (srv, log) = origin(move |_| {
        Response::new(200)
            .header("Content-Type", "text/plain")
            .header("Content-Encoding", "gzip")
            .body(gzipped.clone())
    });
    let socks = Socks5Server::new();
    in_tmp(|cwd| {
        let results = multi_download_mode(
            &[format!("{}/notes.txt", srv.base())],
            &[socks.address()],
            &plan(1),
        );
        assert!(results[0].ok, "{:?}", results[0].reason);
        let got = cwd
            .join("downloads")
            .join(format!("127.0.0.1_{}", srv.port))
            .join("notes.txt");
        assert_eq!(std::fs::read(got).unwrap(), b"plain text, sent gzipped\n");
    });
    let requests = log.lock().unwrap().clone();
    let req = requests.last().unwrap();
    assert_eq!(req.method, "GET");
    assert_eq!(req.header("accept-encoding"), Some("identity"));
    assert_eq!(req.header("accept"), Some("*/*"));
    let agents: std::collections::HashSet<_> =
        requests.iter().map(|r| r.header("user-agent")).collect();
    assert_eq!(agents.len(), 1, "one lane is one identity: {agents:?}");
}

// ------------------------------------------------------------------ partial, end to end

#[test]
fn partial_splits_across_the_pool_and_reassembles() {
    let origin_dir = tempfile::tempdir().unwrap();
    let data = pattern(3 * 1024 * 1024 + 12_345, 9);
    write_tree(origin_dir.path(), &[("big.bin", data.clone())]);
    let origin = RangeServer::with(RangeOptions {
        root: Some(origin_dir.path().to_path_buf()),
        ..RangeOptions::default()
    });
    let (p1, p2) = (Socks5Server::new(), Socks5Server::new());
    in_tmp(|cwd| {
        let plan = Plan {
            piece_size: 1024 * 1024,
            ..Plan::default()
        };
        let results = partial_download_mode(
            &[origin.url("big.bin")],
            &[p1.address(), p2.address()],
            &plan,
        );
        assert_eq!((results[0].ok, results[0].pieces_total), (true, 4));
        let dir = cwd
            .join("partials")
            .join(format!("127.0.0.1_{}", origin.http.port));
        assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), data);
        assert_eq!(files_under(&dir).len(), 2, "the file and its record");
    });
    let mut ranges: Vec<String> = origin.requests().into_iter().filter(|r| r != "-").collect();
    ranges.sort();
    ranges.dedup();
    assert_eq!(ranges.len(), 4, "{ranges:?}");
}

#[test]
fn partial_falls_back_to_one_stream_when_the_size_is_a_secret() {
    let data = pattern(70_000, 3);
    let srv = ProbeServer::new(ProbeOptions {
        body: data.clone(),
        head_status: Some(405),
        range_status: Some(501),
        chunked: true,
        ..ProbeOptions::default()
    });
    let socks = Socks5Server::new();
    in_tmp(|cwd| {
        partial_download_mode(
            &[format!("{}/secret.bin", srv.base())],
            &[socks.address()],
            &plan(1),
        );
        let got = cwd
            .join("partials")
            .join(format!("127.0.0.1_{}", srv.port))
            .join("secret.bin");
        assert_eq!(std::fs::read(got).unwrap(), data);
    });
}

#[test]
fn a_server_that_ignores_ranges_is_fetched_whole_and_never_spliced() {
    let origin_dir = tempfile::tempdir().unwrap();
    let data = pattern(2 * 1024 * 1024, 4);
    write_tree(origin_dir.path(), &[("big.bin", data.clone())]);
    let origin = RangeServer::with(RangeOptions {
        root: Some(origin_dir.path().to_path_buf()),
        ignore_ranges: true,
        ..RangeOptions::default()
    });
    let (p1, p2) = (Socks5Server::new(), Socks5Server::new());
    in_tmp(|cwd| {
        let plan = Plan {
            piece_size: 1024 * 1024,
            retries: 1,
            ..Plan::default()
        };
        let results = partial_download_mode(
            &[origin.url("big.bin")],
            &[p1.address(), p2.address()],
            &plan,
        );
        assert_eq!((results[0].ok, results[0].restarts), (true, 1));
        let dir = cwd
            .join("partials")
            .join(format!("127.0.0.1_{}", origin.http.port));
        assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), data);
        assert_eq!(payloads(&dir).len(), 1);
    });
}

/// A failure keeps what arrived, and the same command finishes it.
#[test]
fn a_failed_transfer_resumes() {
    let data = pattern(4 * 65536, 6);
    let body = data.clone();
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let b = broken.clone();
    let (srv, log) = origin(move |r| {
        let base = |status| {
            Response::new(status)
                .header("Content-Type", "application/octet-stream")
                .header("ETag", "\"v1\"")
        };
        let Some(range) = r.header("range") else {
            return base(200).body(body.clone());
        };
        let (from, to) = range.trim_start_matches("bytes=").split_once('-').unwrap();
        let (from, to): (usize, usize) = (from.parse().unwrap(), to.parse().unwrap());
        if from == 3 * 65536 && b.load(std::sync::atomic::Ordering::SeqCst) {
            return base(503).body(Vec::new());
        }
        base(206)
            .header("Content-Range", format!("bytes {from}-{to}/{}", body.len()))
            .body(body[from..=to].to_vec())
    });
    let socks = Socks5Server::new();
    in_tmp(|cwd| {
        let plan = Plan {
            piece_size: 65536,
            retries: 1,
            ..Plan::default()
        };
        let url = [format!("{}/f.bin", srv.base())];
        let proxies = [socks.address()];
        let first = multi_download_mode(&url, &proxies, &plan).remove(0);
        // A 503 that carries a type and a body is taken for the file, mislabelled; for a
        // piece that is still not the range.
        assert!(!first.ok && first.pieces_done == 3, "{first:?}");
        broken.store(false, std::sync::atomic::Ordering::SeqCst);
        let before = log.lock().unwrap().len();
        let second = multi_download_mode(&url, &proxies, &plan).remove(0);
        assert!(second.ok && second.pieces_resumed == 3, "{second:?}");
        let ranged = log.lock().unwrap()[before..]
            .iter()
            .filter(|r| r.header("range").is_some())
            .count();
        assert_eq!(ranged, 1, "only the missing piece is fetched");
        let got = files_under(cwd);
        assert_eq!(got.len(), 2, "no journal or scratch file is left: {got:?}");
        assert_eq!(std::fs::read(&got[0]).unwrap(), data);
    });
}

// ------------------------------------------------------------------ tor's refusals

/// Tor's ExtendedErrors replies reach the log named, not as "unknown error": 0xF0 is a
/// dead onion descriptor, which is a verdict on the target, not on the proxy.
#[test]
fn a_tor_onion_refusal_is_named() {
    for (code, why) in onion_accelerator::config::TOR_SOCKS_REPLIES {
        let socks = Socks5Server::refusing(code);
        let agent = onion_accelerator::net::agent(
            Some(&socks.address()),
            (
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(5),
            ),
        )
        .unwrap();
        let err = match onion_accelerator::net::send(
            &agent,
            "GET",
            "http://example.onion/x",
            None,
            &[],
        ) {
            Ok(_) => panic!("0x{code:02x}: the refusal was not an error"),
            Err(e) => e,
        };
        assert!(
            err.connect,
            "0x{code:02x}: a refused CONNECT is a connection error"
        );
        let explained = onion_accelerator::net::explain_error(&err.message);
        assert!(
            explained.ends_with(&format!("(tor: {why})")),
            "0x{code:02x}: {explained}"
        );
    }
}

/// Only one of two files with one local name survives, but it must be one of them, whole, and
/// the custody record beside it must be about that one.
#[test]
fn files_with_one_local_name_are_never_mixed() {
    use onion_accelerator::engine::{Downloader, Options};
    let root = tempfile::tempdir().unwrap();
    let size = 20 << 20;
    write_tree(
        root.path(),
        &[
            ("v1/same.bin", vec![b'1'; size]),
            ("v2/same.bin", vec![b'2'; size]),
        ],
    );
    let server = RangeServer::with(RangeOptions {
        root: Some(root.path().to_path_buf()),
        ..RangeOptions::default()
    });
    let downloader = Downloader::new(&[None, None], Options::default()).unwrap();
    for round in 0..2 {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("same.bin");
        let items: Vec<_> = ["v1", "v2"]
            .map(|v| (server.url(&format!("{v}/same.bin")), out.clone()))
            .into();
        let results = downloader.download_many(&items, 2);
        assert!(results.iter().all(|r| r.ok), "round {round}: {results:?}");
        let data = std::fs::read(&out).unwrap();
        assert_eq!(data.len(), size);
        assert!(data.iter().all(|b| *b == data[0]), "round {round}: mixed");
        let record = std::fs::read_to_string(dir.path().join("same.bin.oa.json")).unwrap();
        let from = format!("/v{}/same.bin", data[0] as char);
        assert!(record.contains(&from), "round {round}: {record}");
        assert_eq!(files_under(dir.path()).len(), 2, "round {round}");
    }
}
