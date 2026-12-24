//! The live event sink an embedding caller (OnionAccelerator's `--mode tree`) listens on.
//! Ported from remote_viewer's test_sink.py.

mod support;

use rvtree::sink::{EVENT_DONE, EVENT_ENTRY, EVENT_OPEN};
use serde_json::Value;
use std::sync::Mutex;
use support::*;

fn listen(url: &str) -> (i32, Vec<(String, Value)>) {
    let events = Mutex::new(Vec::new());
    let sink = |kind: &str, data: &Value| -> Result<(), String> {
        events
            .lock()
            .unwrap()
            .push((kind.to_string(), data.clone()));
        Ok(())
    };
    let code = rvtree::run(
        ["rvtree", "list", url, "--proxy", "none", "-q", "-f", "json"],
        None,
        Some(&sink),
    );
    (code, events.into_inner().unwrap())
}

#[test]
fn every_member_reaches_the_sink_exactly_once() {
    let srv = RangeServer::new();
    for name in [
        "test.zip",
        "test.tar",
        "test.7z",
        "test.rar5.rar",
        "test.multiblock.tar.xz",
    ] {
        let (code, events) = listen(&srv.url(name));
        assert_eq!(code, 0, "{name}");
        let paths: Vec<&str> = events
            .iter()
            .filter(|(k, _)| k == EVENT_ENTRY)
            .map(|(_, d)| d["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths.len(), 14, "{name}");
        let distinct: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(distinct.len(), 14, "{name}: a member was published twice");
    }
}

#[test]
fn the_sink_sees_the_same_object_ndjson_does() {
    let srv = RangeServer::new();
    let url = srv.url("test.tar");
    let (_, events) = listen(&url);
    let ndjson = stdout(&rvtree(&["list", &url, "--proxy", "none", "-f", "ndjson"]));
    let lines: Vec<Value> = ndjson
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let published: Vec<Value> = events
        .into_iter()
        .filter(|(k, _)| k == EVENT_ENTRY)
        .map(|(_, d)| d)
        .collect();
    assert_eq!(published, lines);
}

#[test]
fn the_archive_is_announced_before_the_walk_and_summarised_after() {
    let srv = RangeServer::new();
    let url = srv.url("test.zip");
    let (_, events) = listen(&url);
    let kinds: Vec<&str> = events.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(kinds.first(), Some(&EVENT_OPEN));
    assert_eq!(kinds.last(), Some(&EVENT_DONE));
    assert_eq!(kinds.iter().filter(|k| **k == EVENT_OPEN).count(), 1);
    assert_eq!(events[0].1["url"], url);
    let done = &events.last().unwrap().1;
    assert_eq!(done["entries"], 14, "{done}");
}

#[test]
fn a_broken_consumer_does_not_break_the_listing() {
    let srv = RangeServer::new();
    let sink = |_: &str, _: &Value| -> Result<(), String> { Err("consumer went away".into()) };
    let code = rvtree::run(
        [
            "rvtree",
            "list",
            &srv.url("test.zip"),
            "--proxy",
            "none",
            "-q",
        ],
        None,
        Some(&sink),
    );
    assert_eq!(code, 0);
}

#[test]
fn a_listing_without_a_sink_behaves_exactly_as_before() {
    let srv = RangeServer::new();
    let code = rvtree::run(
        [
            "rvtree",
            "list",
            &srv.url("test.zip"),
            "--proxy",
            "none",
            "-q",
        ],
        None,
        None,
    );
    assert_eq!(code, 0);
}
