//! The proof-of-work gate and spooling, against a port of gateserver.py. Ported from
//! remote_viewer's test_gate.py.

mod support;

use rvtree::fileio::ReadAt;
use rvtree::transport::probe::probe;
use rvtree::transport::spool::spool;
use rvtree::transport::{gate, Transport, Verify, DEFAULT_UA};
use std::time::Duration;
use support::*;

#[test]
fn other_html_is_not_mistaken_for_a_gate() {
    let page = "<html><form action=\"/search\"><input name=\"q\"></form></html>";
    assert!(gate::detect(page, "http://example.onion/")
        .unwrap()
        .is_none());
}

#[test]
fn a_gate_alone_does_not_cost_random_access() {
    let g = GateServer::new("test.zip", 3, true);
    let v = list_json(&g.url(), &[]);
    assert_eq!(v["meta"]["entries"], 14);
    let st = g.state.lock().unwrap();
    assert!(st.solved >= 1);
    // Each grant is spent once: every ranged download had its own solved challenge.
    assert_eq!(st.solved, st.downloads);
    assert!(st.tokens.is_empty(), "a granted token was left unspent");
}

#[test]
fn the_probe_reports_the_entity_behind_the_gate() {
    let g = GateServer::new("test.zip", 3, true);
    let out = rvtree(&["probe", &g.url(), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    let size = std::fs::metadata(fixture("test.zip")).unwrap().len();
    assert!(text.contains(&rvtree::util::thousands(size)), "{text}");
    assert!(text.contains("proof-of-work"), "{text}");
}

#[test]
fn an_unaffordable_difficulty_is_refused_rather_than_attempted() {
    let g = GateServer::new("test.zip", 8, true);
    let started = std::time::Instant::now();
    let out = rvtree(&["list", &g.url(), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(started.elapsed().as_secs() < 30);
    assert_eq!(g.state.lock().unwrap().solved, 0);
}

#[test]
fn listing_a_rangeless_archive_refuses_until_asked_to_spool() {
    let g = GateServer::new("test.zip", 3, false);
    let out = rvtree(&["list", &g.url(), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(stderr(&out).contains("--spool"), "{}", stderr(&out));
}

#[test]
fn spooling_lists_the_archive_it_could_not_range_over() {
    let g = GateServer::new("test.zip", 3, false);
    let v = list_json(&g.url(), &["--spool-temp"]);
    assert_eq!(v["meta"]["entries"], 14);
}

fn direct() -> Transport {
    Transport::classic(
        None,
        1,
        DEFAULT_UA,
        (Duration::from_secs(10), Duration::from_secs(10)),
        1,
        Verify::Off,
    )
    .unwrap()
}

#[test]
fn a_finished_spool_is_reused_instead_of_fetched_again() {
    let g = GateServer::new("test.zip", 3, false);
    let t = direct();
    let caps = probe(&t, &g.url(), false).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("copy.zip");

    drop(
        spool(
            &t,
            &g.url(),
            Some(&target),
            Some(caps.size),
            None,
            Default::default(),
            &mut |_| {},
        )
        .unwrap(),
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        std::fs::read(fixture("test.zip")).unwrap()
    );
    let after_first = g.state.lock().unwrap().downloads;

    // A rangeless server has no resume: a second run that fetched again would pay the
    // whole transfer twice.
    let reused = spool(
        &t,
        &g.url(),
        Some(&target),
        Some(caps.size),
        None,
        Default::default(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(g.state.lock().unwrap().downloads, after_first);
    assert_eq!(reused.size(), caps.size);
    drop(reused);
    assert!(target.exists(), "a named spool is kept");
}

#[test]
fn a_named_spool_lists_the_same_through_the_cli() {
    let g = GateServer::new("test.zip", 3, false);
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("test.zip");
    let spool = spool.to_str().unwrap();
    let first = list_json(&g.url(), &["--spool", spool]);
    let second = list_json(&g.url(), &["--spool", spool]);
    assert_eq!(first["entries"], second["entries"]);
}

#[test]
fn a_temporary_spool_is_removed_when_it_is_closed() {
    let g = GateServer::new("test.zip", 3, false);
    let tmp = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rvtree"))
        .args(["list", &g.url(), "--proxy", "none", "--spool-temp"])
        .env("TMPDIR", tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert!(left.is_empty(), "temporary spool left behind: {left:?}");
}

#[test]
fn extract_through_a_gate_with_ranges() {
    let g = GateServer::new("test.zip", 3, true);
    let out = rvtree(&[
        "extract",
        &g.url(),
        "payload/sub/deep/note.md",
        "--proxy",
        "none",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        out.stdout,
        std::fs::read(fixtures().join("payload/sub/deep/note.md")).unwrap()
    );
}
