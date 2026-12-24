//! A connection through a proxy that answers at once is used at once.

use onion_accelerator::net;
use std::net::TcpListener;
use std::time::{Duration, Instant};

/// ureq makes the SOCKS connection in a thread and waited for its signal without looking whether
/// it had come already. A signal sent before the wait began was lost, and the request then sat out
/// its whole connect timeout. Threads enough to keep every core busy make that likely.
#[test]
fn a_proxy_that_answers_before_the_wait_begins_costs_no_timeout() {
    // A port nobody listens on refuses in microseconds, like a tor that has died.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let proxy = format!("127.0.0.1:{port}");
    let timeout = Duration::from_secs(4);
    let threads = 8 * std::thread::available_parallelism().map_or(4, |n| n.get());
    let slowest = std::thread::scope(|s| {
        let lanes: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut slowest = Duration::ZERO;
                    for _ in 0..100 {
                        let agent = net::agent(Some(&proxy), (timeout, timeout)).unwrap();
                        let t = Instant::now();
                        assert!(net::send(&agent, "GET", "http://a.test/", None, &[]).is_err());
                        slowest = slowest.max(t.elapsed());
                    }
                    slowest
                })
            })
            .collect();
        lanes.into_iter().map(|l| l.join().unwrap()).max().unwrap()
    });
    assert!(slowest < timeout, "one request waited {slowest:?}");
}
