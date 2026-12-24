//! The pooled transport over several SOCKS5 daemons: isolation, hedging, splitting and
//! failover. Local SOCKS5 servers stand in for Tor. Ported from remote_viewer's
//! test_pooled.py.

mod support;

use rvtree::transport::{parse_endpoint, split_spans, PoolOptions, Race, Transport};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use support::*;

fn pool(endpoints: &[String], per_endpoint: usize) -> Transport {
    Transport::pooled(PoolOptions {
        endpoints: endpoints.to_vec(),
        circuits_per_endpoint: per_endpoint,
        timeout: (Duration::from_secs(5), Duration::from_secs(20)),
        retries: 3,
        ..Default::default()
    })
    .unwrap()
}

fn tar_bytes() -> Vec<u8> {
    std::fs::read(fixture("test.tar")).unwrap()
}

#[test]
fn split_spans_are_contiguous_and_cover_the_range() {
    for (start, end, lanes) in [(0, 10 << 20, 4), (17, 5 << 20, 3), (0, 999, 8), (5, 5, 2)] {
        let spans = split_spans(start, end, lanes, 1 << 20);
        assert_eq!(spans.first().unwrap().0, start);
        assert_eq!(spans.last().unwrap().1, end);
        for w in spans.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0);
        }
        assert!(spans.len() <= lanes);
    }
    // Never finer than the split floor.
    assert_eq!(split_spans(0, (3 << 20) - 1, 8, 1 << 20).len(), 3);
}

#[test]
fn endpoint_specs_are_parsed_the_way_onionaccelerator_writes_them() {
    assert_eq!(
        parse_endpoint(Some("127.0.0.1:9050")).unwrap().as_deref(),
        Some("socks5h://127.0.0.1:9050")
    );
    assert_eq!(
        parse_endpoint(Some("[::1]:9050")).unwrap().as_deref(),
        Some("socks5h://[::1]:9050")
    );
    assert_eq!(parse_endpoint(Some("none")).unwrap(), None);
    assert!(parse_endpoint(Some("socks5://127.0.0.1:9050")).is_err());
    let err = parse_endpoint(Some("localhost")).unwrap_err();
    assert!(err.to_string().contains("expected host:port"), "{err}");
}

#[test]
fn each_endpoint_gets_its_own_isolated_circuits() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    assert_eq!(t.lanes(), 4);
    assert_eq!(t.daemons(), 2);
    let srv = RangeServer::new();
    let url = srv.url("test.tar").replace("127.0.0.1", "localhost");
    for i in 0..16u64 {
        t.get_range(&url, i * 4096, i * 4096 + 511).unwrap();
    }
    let (ca, cb) = (a.credentials(), b.credentials());
    assert!(
        !ca.is_empty() && !cb.is_empty(),
        "load did not reach both daemons: {ca:?} {cb:?}"
    );
    let users = |c: &std::collections::HashMap<String, usize>| -> HashSet<String> {
        c.keys()
            .map(|k| k.split(':').next().unwrap().to_string())
            .collect()
    };
    assert!(
        users(&ca).is_disjoint(&users(&cb)),
        "a credential was shared between daemons"
    );
}

#[test]
fn connections_are_reused_across_requests() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    let srv = RangeServer::new();
    let url = srv.url("test.tar");
    for i in 0..40u64 {
        t.get_range(&url, i * 8192, i * 8192 + 1023).unwrap();
    }
    // Hedged copies may each open a lane's connection once; never one per request.
    assert!(
        a.connections() + b.connections() <= 6,
        "{:?} {:?}",
        a.credentials(),
        b.credentials()
    );
}

/// The copies that lose a race keep their connections: over Tor a new one is a new stream.
#[test]
fn a_lost_race_does_not_cost_the_lane_its_connection() {
    let socks = [
        Socks5Server::new(),
        Socks5Server::new(),
        Socks5Server::new(),
    ];
    let addresses: Vec<String> = socks.iter().map(|s| s.address()).collect();
    let t = pool(&addresses, 1);
    let turn = std::sync::atomic::AtomicU64::new(0);
    let srv = HttpServer::start(
        std::sync::Arc::new(move |_: &Request| {
            // The three copies of a request answer one after another.
            let n = turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(15 * (n % 3)));
            Response::new(206)
                .header("Content-Range", "bytes 0-16383/1000000")
                .body(vec![7; 16384])
        }),
        None,
    );
    let url = format!("{}/x", srv.base());
    for _ in 0..30 {
        assert_eq!(t.get_range(&url, 0, 16383).unwrap(), vec![7; 16384]);
        std::thread::sleep(Duration::from_millis(40)); // the losers finish
    }
    let opened: usize = socks.iter().map(|s| s.connections()).sum();
    assert_eq!(opened, 3, "one connection for each lane");
}

#[test]
fn a_large_range_is_split_and_byte_identical() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    let srv = RangeServer::new();
    let data = tar_bytes();
    let (start, end) = (12_345u64, 12_345 + (6 << 20) - 1);
    let got = t.get_range(&srv.url("test.tar"), start, end).unwrap();
    assert!(
        got == data[start as usize..=end as usize],
        "split range differs from the file"
    );
    let reqs = srv.requests();
    assert!(
        reqs.len() >= 4,
        "a 6 MiB range on 4 lanes was not split: {reqs:?}"
    );
}

#[test]
fn small_ranges_are_never_split() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    let srv = RangeServer::new();
    t.get_range(&srv.url("test.tar"), 0, (512 << 10) - 1)
        .unwrap();
    let reqs = srv.requests();
    assert!(reqs.iter().all(|r| r == "bytes=0-524287"), "{reqs:?}");
}

#[test]
fn hedged_bytes_are_the_right_bytes() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    let srv = RangeServer::new();
    let data = tar_bytes();
    for (s, e) in [(0u64, 511u64), (1 << 20, (1 << 20) + 4095), (100, 60_000)] {
        assert!(t.get_range(&srv.url("test.tar"), s, e).unwrap() == data[s as usize..=e as usize]);
    }
}

#[test]
fn hedging_needs_more_than_one_daemon() {
    let a = Socks5Server::new();
    let t = pool(&[a.address()], 4);
    let srv = RangeServer::new();
    t.get_range(&srv.url("test.tar"), 0, 511).unwrap();
    assert_eq!(srv.requests().len(), 1, "{:?}", srv.requests());
}

#[test]
fn get_ranges_returns_spans_in_the_order_asked() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    let srv = RangeServer::new();
    let data = tar_bytes();
    let spans = [
        (900_000u64, 900_099u64),
        (0, 99),
        (5_000_000, 5_000_511),
        (512, 1023),
    ];
    let got = t.get_ranges(&srv.url("test.tar"), &spans).unwrap();
    for ((s, e), g) in spans.iter().zip(&got) {
        assert!(*g == data[*s as usize..=*e as usize], "span {s}-{e}");
    }
}

#[test]
fn a_dead_endpoint_is_parked_and_the_retry_lands_elsewhere() {
    let live = Socks5Server::new();
    let dead = format!("127.0.0.1:{}", dead_port());
    let t = pool(&[dead, live.address()], 1);
    let srv = RangeServer::new();
    let data = tar_bytes();
    for i in 0..6u64 {
        let (s, e) = (i * 100_000, i * 100_000 + 99_999);
        assert!(t.get_range(&srv.url("test.tar"), s, e).unwrap() == data[s as usize..=e as usize]);
    }
    assert!(live.connections() >= 1);
}

#[test]
fn hedging_still_answers_when_one_endpoint_is_dead() {
    let live = Socks5Server::new();
    let dead = format!("127.0.0.1:{}", dead_port());
    let t = pool(&[live.address(), dead], 2);
    let srv = RangeServer::new();
    let data = tar_bytes();
    assert!(t.get_range(&srv.url("test.tar"), 0, 1023).unwrap() == data[..1024]);
}

#[test]
fn a_listing_through_the_pool_matches_a_direct_one() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let srv = RangeServer::new();
    let endpoints = format!("{},{}", a.address(), b.address());
    for name in [
        "test.zip",
        "test.tar",
        "test.multiblock.tar.xz",
        "test.rar5.rar",
        "test.7z",
    ] {
        let url = srv.url(name);
        let direct = rvtree(&["list", &url, "--proxy", "none", "-f", "long"]);
        let pooled = rvtree(&[
            "list",
            &url,
            "--endpoints",
            &endpoints,
            "--circuits-per-endpoint",
            "2",
            "-f",
            "long",
        ]);
        assert_eq!(pooled.status.code(), Some(0), "{name}: {}", stderr(&pooled));
        assert_eq!(stdout(&direct), stdout(&pooled), "{name}");
    }
}

#[test]
fn many_threads_can_share_one_pool() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let t = pool(&[a.address(), b.address()], 2);
    let srv = RangeServer::new();
    let url = srv.url("test.tar");
    let data = std::sync::Arc::new(tar_bytes());
    std::thread::scope(|s| {
        for i in 0..8u64 {
            let (t, url, data) = (t.clone(), url.clone(), data.clone());
            s.spawn(move || {
                for j in 0..5u64 {
                    let start = (i * 5 + j) * 50_000;
                    let got = t.get_range(&url, start, start + 49_999).unwrap();
                    assert!(got == data[start as usize..start as usize + 50_000]);
                }
            });
        }
    });
}

// ------------------------------------------------------------- a late request is raced

/// A TCP relay in front of a SOCKS5 server that lets answers through drop by drop.
///
/// That is what a bad circuit does: every read arrives well inside the read timeout, so
/// nothing ever fails, and the whole is still many times slower than its peers.
fn trickle(up: String, step: usize, pause: Duration) -> String {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut up = TcpStream::connect(&up).unwrap();
            let (mut from, mut to) = (conn.try_clone().unwrap(), up.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(std::net::Shutdown::Both);
            });
            let mut conn = conn;
            std::thread::spawn(move || {
                let mut buf = vec![0u8; step];
                while let Ok(n @ 1..) = up.read(&mut buf) {
                    if conn.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    std::thread::sleep(pause);
                }
                let _ = up.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    address
}

fn racing(endpoints: Vec<String>, race: Race) -> Transport {
    Transport::pooled(PoolOptions {
        endpoints,
        timeout: (Duration::from_secs(5), Duration::from_secs(20)),
        hedge: 1,
        race,
        ..Default::default()
    })
    .unwrap()
}

fn quick() -> Race {
    Race {
        factor: 3.0,
        floor: Duration::from_millis(300),
        blind: Duration::from_millis(600),
        tick: Duration::from_millis(10),
    }
}

fn all_lanes_come_back(t: &Transport) -> bool {
    let began = Instant::now();
    while t.free_lanes() < t.lanes() && began.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    t.free_lanes() == t.lanes()
}

#[test]
fn a_trickling_piece_is_raced_and_its_lane_gets_a_new_circuit() {
    let (a, b, c) = (
        Socks5Server::new(),
        Socks5Server::new(),
        Socks5Server::new(),
    );
    let slow = trickle(a.address(), 1024, Duration::from_millis(50));
    let t = racing(vec![slow, b.address(), c.address()], quick());
    let srv = RangeServer::new();
    let data = tar_bytes();
    let began = Instant::now();
    let want = 3 << 20;
    assert!(t.get_range(&srv.url("test.tar"), 0, want - 1).unwrap() == data[..want as usize]);
    // Alone, that lane would need about 50 s.
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    assert!(all_lanes_come_back(&t));
    // Every lane once more: only the slow one shows up under a second credential.
    for _ in 0..3 {
        t.get_range(&srv.url("test.tar"), 0, 999).unwrap();
    }
    let circuits = [&a, &b, &c].map(|s| s.credentials().len());
    assert_eq!(circuits, [2, 1, 1]);
}

#[test]
fn with_no_idle_lane_a_late_request_is_left_alone() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let step = Duration::from_millis(100);
    let slow = |s: &Socks5Server| trickle(s.address(), 16 * 1024, step);
    let t = racing(vec![slow(&a), slow(&b)], quick());
    let srv = RangeServer::new();
    let data = tar_bytes();
    let held = t.open_stream(&srv.url("test.zip")).unwrap();
    srv.clear();
    let got = t.get_range(&srv.url("test.tar"), 0, 199_999).unwrap();
    assert!(got == data[..200_000]);
    assert_eq!(srv.requests().len(), 1, "{:?}", srv.requests());
    drop(held);
    assert!(all_lanes_come_back(&t));
}

#[test]
fn racing_under_load_loses_no_lane_and_no_byte() {
    // Everything counts as late, so copies finish and are dropped at the same moment.
    let servers: Vec<_> = (0..6).map(|_| Socks5Server::new()).collect();
    let always = Race {
        factor: 0.0,
        floor: Duration::ZERO,
        blind: Duration::ZERO,
        tick: Duration::from_micros(200),
    };
    let t = racing(servers.iter().map(Socks5Server::address).collect(), always);
    let srv = RangeServer::new();
    let url = srv.url("test.tar");
    let data = tar_bytes();
    std::thread::scope(|s| {
        for k in 0..4u64 {
            let (t, url, data) = (&t, &url, &data);
            s.spawn(move || {
                for i in 0..50u64 {
                    let at = (k * 50 + i) * 7919 % 900_000;
                    let got = t.get_range(url, at, at + 149_999).unwrap();
                    assert!(got == data[at as usize..at as usize + 150_000]);
                }
            });
        }
    });
    assert!(srv.requests().len() > 200, "nothing was raced");
    assert!(all_lanes_come_back(&t));
}

#[test]
fn a_dead_daemon_is_not_handed_the_retry_because_it_is_idle() {
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    drop(a);
    let dead = format!("127.0.0.1:{}", dead_port());
    let slow = trickle(b.address(), 32 * 1024, Duration::from_millis(50));
    let t = racing(vec![dead, slow], Race::default());
    let srv = RangeServer::new();
    let data = tar_bytes();
    let spans: Vec<(u64, u64)> = (0..4)
        .map(|i| (i * 100_000, i * 100_000 + 99_999))
        .collect();
    let got = t.get_ranges(&srv.url("test.tar"), &spans).unwrap();
    assert!(got.concat() == data[..400_000]);
    assert!(all_lanes_come_back(&t));
}

/// The first request of a run used to get one race and no more: a site that was slow for that
/// long, as a defended or busy onion is, ended the run although every later request is retried.
#[test]
fn first_contact_is_tried_again_like_any_other_request() {
    let body = tar_bytes();
    let size = body.len();
    let srv = RawServer::start(move |mut stream, n| {
        use std::io::Write;
        let _ = read_one_request(&stream);
        if n < 3 {
            return; // one whole race of three copies is hung up on
        }
        let _ = write!(
            stream,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{size}\r\n\
             Content-Length: 1\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(&body[..1]);
    });
    let socks: Vec<_> = (0..4).map(|_| Socks5Server::new()).collect();
    let t = pool(&socks.iter().map(|s| s.address()).collect::<Vec<_>>(), 1);
    let url = format!("{}/test.tar", srv.base());
    assert_eq!(t.head_like(&url).unwrap().0, size as u64);
    assert!(all_lanes_come_back(&t));
}

/// An answer is an answer: a 404 is not asked for again.
#[test]
fn a_refusal_by_the_site_is_not_retried() {
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    let srv = RawServer::start(move |mut stream, _| {
        use std::io::Write;
        if read_one_request(&stream).is_some() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let socks: Vec<_> = (0..4).map(|_| Socks5Server::new()).collect();
    let t = pool(&socks.iter().map(|s| s.address()).collect::<Vec<_>>(), 1);
    assert!(t.head_like(&format!("{}/none.tar", srv.base())).is_err());
    let n = asked.load(std::sync::atomic::Ordering::SeqCst);
    assert!(n <= 3, "asked {n} times");
}
