//! --mode tree end to end: the binary discovers two SOCKS5 endpoints on --base-port,
//! hands rvtree a pooled transport over them, and lists a fixture served locally.
//!
//! The endpoints sit on a free port pair chosen per test, so discovery finds them
//! before it could ever fall back to a local Tor client on 9150.

use std::path::Path;
use std::process::{Command, Output};
use test_support::*;

fn tree(dir: &Path, base_port: u16, url: &str, rv: &[&str]) -> Output {
    let base = base_port.to_string();
    let mut args = vec![
        "--mode",
        "tree",
        "--base-port",
        &base,
        "--count",
        "2",
        "--url",
        url,
        "--",
    ];
    args.extend_from_slice(rv);
    Command::new(env!("CARGO_BIN_EXE_onion-accelerator"))
        .args(&args)
        .current_dir(dir)
        .output()
        .expect("running the binary")
}

/// Every file under the fixtures' payload/, with its size: what a listing must show.
fn payload() -> Vec<(String, u64)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, u64)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            if meta.is_dir() {
                walk(root, &p, out);
            } else if meta.is_file() {
                let rel = p
                    .strip_prefix(root.parent().unwrap())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, meta.len()));
            }
        }
    }
    let root = fixtures().join("payload");
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out
}

#[test]
fn a_listing_runs_over_the_discovered_endpoints() {
    let (a, b) = socks_pair();
    let origin = RangeServer::new();
    let work = tempfile::tempdir().unwrap();
    for name in ["test.zip", "test.tar", "test.7z"] {
        let out = tree(
            work.path(),
            a.port,
            &origin.url(name),
            &["list", "-f", "json"],
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The job's own [INFO] lines share stdout with rvtree's document, as in the
        // reference: the document is the block from a lone "{" to a lone "}".
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines
            .iter()
            .position(|l| *l == "{")
            .expect("a json document");
        let end = lines
            .iter()
            .rposition(|l| *l == "}")
            .expect("a json document");
        let json: serde_json::Value =
            serde_json::from_str(&lines[start..=end].join("\n")).expect("rvtree's json");
        assert!(
            lines[..start]
                .iter()
                .all(|l| ["[INFO] ", "[WARNING] "].iter().any(|p| l.starts_with(p))),
            "{name}: {:?}",
            &lines[..start]
        );
        let entries = json["entries"].as_array().unwrap();
        for (path, size) in payload() {
            let e = entries
                .iter()
                .find(|e| e["path"] == path.as_str())
                .unwrap_or_else(|| panic!("{name}: {path} missing"));
            assert_eq!(e["size"], size, "{name}: {path}");
        }
        let log = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(
            !log.contains("9150"),
            "{name}: fell back to the local Tor client"
        );
    }
    // Both discovered endpoints carried traffic, one isolated lane each.
    assert!(
        a.connections() > 0 && b.connections() > 0,
        "a={} b={}",
        a.connections(),
        b.connections()
    );
    // The job's own log, and rvtree's, under logs/.
    let logs: Vec<String> = std::fs::read_dir(work.path().join("logs"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        logs.iter().any(|l| l.starts_with("OnionAccelerator_")),
        "{logs:?}"
    );
    assert!(logs.iter().any(|l| l.starts_with("rvtree_")), "{logs:?}");
}

#[test]
fn rvtrees_exit_code_is_the_runs() {
    let (a, _b) = socks_pair();
    let origin = RangeServer::new();
    let work = tempfile::tempdir().unwrap();
    // gzip has no index: rvtree refuses with its single-block code instead of
    // downloading the whole thing.
    let out = tree(work.path(), a.port, &origin.url("test.tar.gz"), &["list"]);
    let direct = rvtree::cli::run(
        [
            "rvtree",
            "list",
            &origin.url("test.tar.gz"),
            "--proxy",
            "none",
        ],
        None,
        None,
    );
    assert_ne!(direct, 0);
    assert_eq!(out.status.code(), Some(direct));
    // And a usage error inside rvtree's own arguments is rvtree's 2.
    let out = tree(
        work.path(),
        a.port,
        &origin.url("test.zip"),
        &["list", "--no-such-flag"],
    );
    assert_eq!(out.status.code(), Some(2));
}

/// Reads a chunked /events body to its end, the way `curl -sN` would.
fn read_events(addr: &str) -> Vec<serde_json::Value> {
    use std::io::{BufRead, BufReader, Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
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

#[test]
fn a_streamed_listing_publishes_every_member_and_ends_with_run_stop() {
    use std::io::BufRead;
    let (a, _b) = socks_pair();
    let origin = RangeServer::new();
    let work = tempfile::tempdir().unwrap();
    let base = a.port.to_string();
    let url = origin.url("test.zip");
    let mut child = Command::new(env!("CARGO_BIN_EXE_onion-accelerator"))
        .args([
            "--mode",
            "tree",
            "--base-port",
            &base,
            "--count",
            "2",
            "--url",
            &url,
            "--stream",
            "127.0.0.1:0",
            "--stream-wait",
            "--",
            "list",
            "-f",
            "json",
        ])
        .current_dir(work.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut line = String::new();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "no stream address logged"
        );
        if let Some(rest) = line.strip_prefix("[INFO] event stream on http://") {
            break rest.split_whitespace().next().unwrap().to_string();
        }
    };
    let events = read_events(&addr);
    let drain = std::thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
    assert_eq!(child.wait().unwrap().code(), Some(0));
    drain.join().unwrap().unwrap();

    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds[0], "stream.hello");
    assert_eq!(kinds[1], "run.start");
    assert_eq!(events[1]["data"]["target"], serde_json::json!([url]));
    assert_eq!(kinds[2], "tree.open");
    assert_eq!(kinds[kinds.len() - 2], "tree.done");
    assert_eq!(*kinds.last().unwrap(), "run.stop");
    let stop = &events.last().unwrap()["data"];
    assert_eq!(stop["exit_code"], 0);
    assert_eq!(stop["stopped_because"], "finished");
    let entries = kinds.iter().filter(|k| **k == "tree.entry").count();
    assert!(entries > 0);
    assert_eq!(events[kinds.len() - 2]["data"]["entries"], entries);
}
