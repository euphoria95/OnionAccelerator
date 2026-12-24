//! The range engine against servers that misbehave the ways real ones do. Ported from
//! remote_viewer's test_transport.py.

mod support;

use rvtree::fileio::FileLike;
use rvtree::transport::rangefile::{Blob, RangeFile};
use rvtree::transport::{probe::probe, Headers, Transport, Verify, DEFAULT_UA};
use rvtree::Error;
use std::time::Duration;
use support::*;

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

fn zip_bytes() -> Vec<u8> {
    std::fs::read(fixture("test.zip")).unwrap()
}

#[test]
fn never_sends_a_suffix_range() {
    let srv = RangeServer::new();
    let out = rvtree(&["list", &srv.url("test.zip"), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let reqs = srv.requests();
    assert!(!reqs.is_empty());
    assert!(
        reqs.iter().all(|r| !r.starts_with("bytes=-")),
        "suffix range sent: {reqs:?}"
    );
}

#[test]
fn works_against_a_server_that_501s_on_suffix_ranges() {
    let srv = RangeServer::with(RangeOptions {
        reject_suffix: true,
        ..Default::default()
    });
    let v = list_json(&srv.url("test.zip"), &[]);
    assert_eq!(v["meta"]["entries"], 14);
}

#[test]
fn aborts_when_server_ignores_range() {
    let srv = RangeServer::with(RangeOptions {
        ignore_ranges: true,
        ..Default::default()
    });
    let t = direct();
    let err = t.get_range(&srv.url("test.zip"), 0, 99).unwrap_err();
    assert!(matches!(err, Error::RangeNotHonoured(_)), "{err:?}");
    // Refused before the body: a 23 MiB entity must not be counted as fetched.
    assert!(
        t.bytes_fetched() < 1024,
        "read {} bytes of a refused body",
        t.bytes_fetched()
    );

    let out = rvtree(&["list", &srv.url("test.zip"), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("does not support partial content"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn multirange_probe_reports_unsupported() {
    let srv = RangeServer::new();
    let caps = probe(&direct(), &srv.url("test.zip"), true).unwrap();
    assert!(caps.accepts_ranges);
    assert!(!caps.multirange);
    assert_eq!(caps.size, zip_bytes().len() as u64);
}

#[test]
fn refuses_socks5_because_it_leaks_dns() {
    let r = Transport::classic(
        Some("socks5://127.0.0.1:9"),
        1,
        DEFAULT_UA,
        (Duration::from_secs(1), Duration::from_secs(1)),
        0,
        Verify::Off,
    );
    assert!(r.is_err());
    let out = rvtree(&[
        "list",
        "http://example.onion/a.zip",
        "--proxy",
        "socks5://127.0.0.1:9",
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("socks5h"), "{}", stderr(&out));
}

#[test]
fn isolated_circuits_get_distinct_credentials() {
    let socks = Socks5Server::new();
    let proxy = format!("socks5h://{}", socks.address());
    let t = Transport::classic(
        Some(&proxy),
        4,
        DEFAULT_UA,
        (Duration::from_secs(10), Duration::from_secs(10)),
        1,
        Verify::Off,
    )
    .unwrap();
    let users: Vec<String> = t.credentials().into_iter().map(|c| c.unwrap()).collect();
    assert_eq!(users, ["rv0", "rv1", "rv2", "rv3"]);

    // And the proxy sees them, with the hostname left for it to resolve.
    let srv = RangeServer::new();
    let url = srv.url("test.zip").replace("127.0.0.1", "localhost");
    assert_eq!(t.get_range(&url, 0, 3).unwrap(), b"PK\x03\x04");
    let seen = socks.credentials();
    assert!(!seen.is_empty());
    for cred in seen.keys() {
        let (user, password) = cred.split_once(':').unwrap();
        assert!(users.iter().any(|u| u == user), "{seen:?}");
        assert_eq!(
            password.len(),
            16,
            "a random 8-byte hex password per circuit: {cred}"
        );
    }
    assert!(socks
        .targets
        .lock()
        .unwrap()
        .iter()
        .all(|h| h.starts_with("localhost:")));
}

#[test]
fn a_proxied_connection_is_reused() {
    // The vendored ureq fix: one lane, many requests, one SOCKS connection.
    let socks = Socks5Server::new();
    let proxy = format!("socks5h://{}", socks.address());
    let t = Transport::classic(
        Some(&proxy),
        1,
        DEFAULT_UA,
        (Duration::from_secs(10), Duration::from_secs(10)),
        1,
        Verify::Off,
    )
    .unwrap();
    let srv = RangeServer::new();
    let url = srv.url("test.zip");
    for i in 0..10 {
        t.get_range(&url, i * 100, i * 100 + 99).unwrap();
    }
    assert_eq!(socks.connections(), 1, "{:?}", socks.credentials());
}

#[test]
fn content_range_mismatch_is_rejected() {
    let srv = RangeServer::with(RangeOptions {
        wrong_content_range: true,
        ..Default::default()
    });
    let err = direct()
        .get_range(&srv.url("test.zip"), 10, 19)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("server returned range 11-20, expected 10-19"),
        "{err}"
    );
}

#[test]
fn content_range_accepted_when_it_matches() {
    let srv = RangeServer::new();
    let got = direct().get_range(&srv.url("test.zip"), 10, 19).unwrap();
    assert_eq!(got, zip_bytes()[10..20]);
}

#[test]
fn seek_from_end_becomes_an_absolute_range() {
    let srv = RangeServer::new();
    let data = zip_bytes();
    let size = data.len() as u64;
    let blob = Blob::remote(
        direct(),
        &srv.url("test.zip"),
        size,
        Headers::new(),
        Default::default(),
    );
    let mut f = RangeFile::new(blob);
    f.seek(size - 22);
    assert_eq!(f.read(22).unwrap(), data[data.len() - 22..]);
    let reqs = srv.requests();
    assert!(reqs.iter().all(|r| !r.starts_with("bytes=-")), "{reqs:?}");
    assert!(
        reqs.iter().any(|r| r.ends_with(&format!("-{}", size - 1))),
        "{reqs:?}"
    );
}

#[test]
fn listing_a_zip_reads_only_its_tail() {
    let srv = RangeServer::new();
    let v = list_json(&srv.url("test.zip"), &[]);
    let fetched = v["meta"]["bytes_fetched"].as_u64().unwrap();
    assert!(fetched < 64 * 1024, "{fetched} bytes to list a zip");
    assert!(v["meta"]["requests"].as_u64().unwrap() <= 5);
}
