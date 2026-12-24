//! The command line's contract with scripts: exit codes, help, and Ctrl-C.

mod support;

use std::io::Read;
use std::net::TcpListener;
use std::time::{Duration, Instant};
use support::*;

#[test]
fn usage_errors_exit_2() {
    for args in [
        &[][..],
        &["list"][..],
        &["list", "--bogus", "x"][..],
        &["frobnicate"][..],
    ] {
        assert_eq!(rvtree(args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn help_and_version_exit_0() {
    for args in [
        &["help"][..],
        &["help", "list"][..],
        &["--version"][..],
        &["list", "--help"][..],
    ] {
        let out = rvtree(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert!(!out.stdout.is_empty() || !out.stderr.is_empty(), "{args:?}");
    }
    let help = stdout(&rvtree(&["help", "list"])) + &stderr(&rvtree(&["help", "list"]));
    for flag in [
        "--format",
        "--proxy",
        "--endpoints",
        "--limit-blocks",
        "--spool",
    ] {
        assert!(help.contains(flag), "help list lacks {flag}");
    }
}

#[test]
fn the_default_proxy_is_tor_browsers_with_remote_dns() {
    let help = stdout(&rvtree(&["help", "list"])) + &stderr(&rvtree(&["help", "list"]));
    assert!(help.contains("socks5h://127.0.0.1:9150"), "{help}");
}

#[test]
fn errors_are_one_line_on_stderr_with_nothing_on_stdout() {
    let srv = RangeServer::new();
    let out = rvtree(&["list", &srv.url("missing.zip"), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("rvtree: HTTP 404"), "{err}");
}

#[test]
fn ctrl_c_exits_130() {
    // A server that accepts and never answers: the listing blocks until interrupted.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for s in listener.incoming().flatten() {
            held.push(s);
        }
    });
    let url = format!("http://127.0.0.1:{port}/test.zip");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rvtree"))
        .args(["list", &url, "--proxy", "none", "--timeout", "60"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let pid = child.id().to_string();
    assert!(std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap()
        .success());
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "rvtree ignored SIGINT"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(status.code(), Some(130), "{err}");
}
