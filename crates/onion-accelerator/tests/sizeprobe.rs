//! The size probe, rung by rung, against servers that each defeat the rungs above it.
//! Port of tests/test_size_probe.py. Nothing here touches Tor: probes go direct
//! (`proxy: None`), which is what the Python suite's `oa` fixture arranges.

use onion_accelerator::sizeprobe::{
    get_remote_file_size, probe_remote_size, probe_remote_size_within, SizeProbe,
};
use onion_accelerator::speedtest::check_url_availability;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;
use test_support::*;

const UA: Option<&str> = Some("Mozilla/5.0 (probe test)");
const PAYLOAD_SIZE: usize = 1_048_576;
const LARGE: usize = 16 * 1024 * 1024;

fn payload_server(extra: Vec<(String, String)>) -> (RangeServer, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("file.zip"), vec![b'x'; PAYLOAD_SIZE]).unwrap();
    let srv = RangeServer::with(RangeOptions {
        root: Some(dir.path().to_path_buf()),
        extra_headers: extra,
        ..RangeOptions::default()
    });
    (srv, dir)
}

fn probe(opts: ProbeOptions) -> ProbeServer {
    ProbeServer::new(opts)
}

#[test]
fn content_length_on_a_head_is_the_first_rung() {
    let (srv, _dir) = payload_server(vec![]);
    let p = probe_remote_size(&srv.url("file.zip"), None, UA);
    assert_eq!(srv.requests(), ["-"], "one HEAD should have settled it");
    assert_eq!(
        p,
        SizeProbe {
            size: Some(PAYLOAD_SIZE as u64),
            reachable: true,
            source: "Content-Length".into(),
            error: None,
            refused: false,
        }
    );
}

#[test]
fn content_disposition_is_the_second_rung_and_shares_the_round_trip() {
    let srv = probe(ProbeOptions {
        body: vec![b'y'; 4096],
        omit_content_length: true,
        extra_headers: vec![(
            "Content-Disposition".into(),
            "attachment; filename=\"file.zip\"; size=1048576".into(),
        )],
        ..ProbeOptions::default()
    });
    let p = probe_remote_size(&format!("{}/file.zip", srv.base()), None, UA);
    assert_eq!(
        srv.methods(),
        ["HEAD"],
        "rungs 1 and 2 read the same response"
    );
    assert_eq!(p.size, Some(1_048_576));
    assert_eq!(p.source, "Content-Disposition size=");
}

#[test]
fn content_range_is_the_third_rung_when_head_is_refused() {
    let srv = probe(ProbeOptions {
        body: vec![b'z'; PAYLOAD_SIZE],
        head_status: Some(405),
        ..ProbeOptions::default()
    });
    let p = probe_remote_size(&format!("{}/file.bin", srv.base()), None, UA);
    assert_eq!(srv.methods(), ["HEAD", "GET"]);
    assert_eq!(
        srv.requests()[1],
        ("GET".to_string(), "bytes=0-0".to_string())
    );
    assert_eq!(p.size, Some(PAYLOAD_SIZE as u64));
    assert_eq!(p.source, "Content-Range");
}

#[test]
fn a_server_that_ignores_the_range_still_answers_on_the_third_rung() {
    let srv = probe(ProbeOptions {
        body: vec![b'w'; PAYLOAD_SIZE],
        head_status: Some(405),
        ignore_ranges: true,
        ..ProbeOptions::default()
    });
    let p = probe_remote_size(&format!("{}/file.bin", srv.base()), None, UA);
    assert_eq!(srv.methods(), ["HEAD", "GET"]);
    assert_eq!(p.size, Some(PAYLOAD_SIZE as u64));
    assert_eq!(p.source, "Content-Length");
}

#[test]
fn streamed_get_is_the_last_rung_and_aborts_before_the_body() {
    let srv = probe(ProbeOptions {
        body: vec![b'q'; LARGE],
        head_status: Some(405),
        range_status: Some(501),
        ..ProbeOptions::default()
    });
    let p = probe_remote_size(&format!("{}/big.iso", srv.base()), None, UA);
    assert_eq!(srv.methods(), ["HEAD", "GET", "GET"]);
    assert!(
        srv.wait_for_body(Duration::from_secs(10)),
        "the write never finished or aborted"
    );
    assert!(
        srv.bytes_written() < LARGE / 4,
        "the body was drained: {} bytes",
        srv.bytes_written()
    );
    assert_eq!(p.size, Some(LARGE as u64));
    assert_eq!(p.source, "Content-Length");
}

#[test]
fn a_redirected_head_still_yields_the_size() {
    let srv = probe(ProbeOptions {
        body: vec![b'r'; PAYLOAD_SIZE],
        redirect: Some("/real.bin".into()),
        ..ProbeOptions::default()
    });
    let p = probe_remote_size(&format!("{}/download", srv.base()), None, UA);
    assert_eq!(srv.methods(), ["HEAD", "HEAD"]);
    assert_eq!(p.size, Some(PAYLOAD_SIZE as u64));
    assert_eq!(p.source, "Content-Length");
}

#[test]
fn a_chunked_server_that_says_nothing_yields_no_size() {
    let srv = probe(ProbeOptions {
        body: vec![b'c'; 4096],
        head_status: Some(405),
        range_status: Some(501),
        chunked: true,
        ..ProbeOptions::default()
    });
    let p = probe_remote_size(&format!("{}/file.bin", srv.base()), None, UA);
    assert_eq!(
        srv.methods(),
        ["HEAD", "GET", "GET"],
        "every rung was tried"
    );
    assert_eq!(p.size, None);
    assert!(
        p.reachable,
        "the server answered, it just would not say how big"
    );
}

#[test]
fn a_content_encoded_response_reports_no_size() {
    let (srv, _dir) = payload_server(vec![("Content-Encoding".into(), "gzip".into())]);
    let p = probe_remote_size(&srv.url("file.zip"), None, UA);
    assert_eq!(p.size, None);
    assert!(p.reachable);
}

#[test]
fn a_missing_file_yields_no_size() {
    let (srv, _dir) = payload_server(vec![]);
    let p = probe_remote_size(&srv.url("absent.zip"), None, UA);
    assert_eq!(p.size, None);
    assert!(!p.reachable);
    assert_eq!(p.error.as_deref(), Some("HTTP 404"));
}

#[test]
fn an_unreachable_endpoint_yields_no_size() {
    let p = probe_remote_size(&format!("http://127.0.0.1:{}/f.bin", dead_port()), None, UA);
    assert_eq!(p.size, None);
    assert!(!p.reachable);
    assert!(p.error.is_some());
}

#[test]
fn a_connection_error_stops_the_ladder_after_one_probe() {
    // A "proxy" that accepts and hangs up: every probe through it is a connection error,
    // and three of them would cost three connect budgets to learn nothing.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let a = accepts.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(s);
        }
    });
    let p = probe_remote_size(
        "http://example.invalid/f.bin",
        Some(&format!("127.0.0.1:{port}")),
        UA,
    );
    assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(p.size, None);
    assert!(!p.reachable);
}

#[test]
fn a_non_connection_failure_falls_through_to_the_next_probe() {
    // The HEAD hangs past the read budget: that probe is out, the range GET is not.
    let srv = probe(ProbeOptions {
        body: vec![b'h'; 4096],
        head_delay: Some(Duration::from_secs(3)),
        ..ProbeOptions::default()
    });
    let p = probe_remote_size_within(
        &format!("{}/f.bin", srv.base()),
        None,
        UA,
        (Duration::from_secs(5), Duration::from_secs(1)),
    );
    assert_eq!(p.size, Some(4096));
}

#[test]
fn reachability_survives_a_connection_error_later_in_the_ladder() {
    // One connection that answers HEAD with no size and closes, then nothing listens.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((sock, _)) = listener.accept() {
            let mut r = BufReader::new(sock);
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = r
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        }
        drop(listener);
    });
    let p = probe_remote_size(&format!("http://127.0.0.1:{port}/f.bin"), None, UA);
    assert_eq!(p.size, None);
    assert!(p.reachable, "an earlier probe did get an answer");
}

#[test]
fn get_remote_file_size_returns_the_bare_size() {
    let (srv, _dir) = payload_server(vec![]);
    assert_eq!(
        get_remote_file_size(&srv.url("file.zip"), None, UA),
        Some(PAYLOAD_SIZE as u64)
    );
}

#[test]
fn get_remote_file_size_returns_none_when_nothing_answers() {
    assert_eq!(
        get_remote_file_size(&format!("http://127.0.0.1:{}/f.bin", dead_port()), None, UA),
        None
    );
}

/// check_url_availability goes through a proxy, as speedtest_mode calls it.
#[test]
fn check_url_availability_sees_a_head_hostile_server_as_available() {
    let socks = Socks5Server::new();
    let srv = probe(ProbeOptions {
        body: vec![b'z'; PAYLOAD_SIZE],
        head_status: Some(405),
        ..ProbeOptions::default()
    });
    let (ok, size, eta) = check_url_availability(
        &format!("{}/f.bin", srv.base()),
        &socks.address(),
        UA,
        Some(PAYLOAD_SIZE as f64 / 2.0),
    );
    assert!(ok);
    assert_eq!(size, Some(PAYLOAD_SIZE as u64));
    assert!((eta.unwrap() - 2.0).abs() < 1e-9);
}

#[test]
fn check_url_availability_reports_availability_without_a_size() {
    let socks = Socks5Server::new();
    let srv = probe(ProbeOptions {
        body: vec![b'c'; 4096],
        head_status: Some(405),
        range_status: Some(501),
        chunked: true,
        ..ProbeOptions::default()
    });
    assert_eq!(
        check_url_availability(&format!("{}/f.bin", srv.base()), &socks.address(), UA, None),
        (true, None, None)
    );
}

#[test]
fn check_url_availability_reports_an_unreachable_url() {
    let socks = Socks5Server::new();
    let url = format!("http://127.0.0.1:{}/f.bin", dead_port());
    assert_eq!(
        check_url_availability(&url, &socks.address(), UA, None),
        (false, None, None)
    );
}
