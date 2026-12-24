//! Ports of the pool checks in tests/test_socks_transport.py and tests/test_crawl_local.py:
//! one circuit per lane, rotation, the acquire order, parking and recovery, and the counters.
//! Everything runs against local SOCKS servers that stand in for the daemons; nothing reaches
//! Tor or the network.

use crawler::proxypool::{CrawlPool, PoolOptions};
use serde_json::Value;
use std::time::Duration;
use test_support::Socks5Server;

const UAS: [&str; 2] = ["Mozilla/5.0 (pool test A)", "Mozilla/5.0 (pool test B)"];

fn options(endpoints: Vec<String>, circuits: usize) -> PoolOptions {
    PoolOptions {
        endpoints,
        circuits_per_endpoint: circuits,
        user_agents: UAS.iter().map(|s| s.to_string()).collect(),
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        total_timeout: Duration::from_secs(10),
        direct: false,
    }
}

fn direct(endpoints: Vec<String>, circuits: usize) -> PoolOptions {
    PoolOptions {
        direct: true,
        ..options(endpoints, circuits)
    }
}

fn pool(endpoints: Vec<String>, circuits: usize) -> std::sync::Arc<CrawlPool> {
    CrawlPool::create(options(endpoints, circuits)).expect("pool")
}

// ---------------------------------------------------------------- the isolation claim

#[test]
fn every_lane_presents_its_own_credential() {
    // Distinct SOCKS credentials are what make lanes distinct Tor circuits. Lanes that shared a
    // credential would share a circuit, and the pool would be four sessions queueing through one
    // guard.
    let (a, b) = (Socks5Server::new(), Socks5Server::new());
    let pool = pool(vec![a.address(), b.address()], 3);
    let creds: Vec<String> = pool
        .credentials()
        .into_iter()
        .map(|c| c.expect("socks"))
        .collect();
    assert_eq!(creds.len(), 6);
    let distinct: std::collections::HashSet<_> = creds.iter().collect();
    assert_eq!(distinct.len(), 6, "{creds:?}");
    for cred in &creds {
        let (user, secret) = cred.split_once(':').expect("user:password");
        assert!(user.starts_with("oa"), "{cred}");
        assert!(
            secret.len() >= 16,
            "the secret is random, not a lane number: {cred}"
        );
    }
}

#[test]
fn rotate_replaces_the_credential() {
    // `rotate` is the only way off a dead circuit, so it must actually change one.
    let proxy = Socks5Server::new();
    let pool = pool(vec![proxy.address()], 1);
    let before = pool.credentials()[0].clone();
    let lease = pool.acquire(None).expect("lease");
    pool.rotate(&lease);
    drop(lease);
    let after = pool.credentials()[0].clone();
    assert_ne!(before, after);
    assert_eq!(pool.rotations(), vec![1]);
}

#[test]
fn direct_lanes_dial_without_a_credential() {
    // Direct mode keeps the endpoints as labels only: nothing is proxied, nothing is isolated.
    let pool = CrawlPool::create(direct(
        vec!["127.0.0.1:19050".into(), "127.0.0.1:19052".into()],
        1,
    ))
    .expect("pool");
    assert!(pool.credentials().iter().all(Option::is_none));
    assert_eq!(
        pool.lane_endpoints(),
        ["127.0.0.1:19050", "127.0.0.1:19052"]
    );
}

// ---------------------------------------------------------------- leasing

#[test]
fn lanes_are_interleaved_across_endpoints() {
    // Lane i serves endpoint i % E, so a sequential caller rotates across the daemons.
    let pool = CrawlPool::create(direct(vec!["a.test:1".into(), "b.test:2".into()], 2)).unwrap();
    assert_eq!(
        pool.lane_endpoints(),
        ["a.test:1", "b.test:2", "a.test:1", "b.test:2"]
    );
    let mut seen = Vec::new();
    for _ in 0..4 {
        let lease = pool.acquire(None).unwrap();
        seen.push(lease.endpoint());
        std::mem::forget(lease); // hold them all, so the cursor alone decides
    }
    assert_eq!(seen, ["a.test:1", "b.test:2", "a.test:1", "b.test:2"]);
}

#[test]
fn a_lease_is_released_on_drop_and_on_panic() {
    // The lane comes back when its holder is done, and also when the holder panics.
    let pool = CrawlPool::create(direct(vec!["a.test:1".into()], 1)).unwrap();
    drop(pool.acquire(None).unwrap());
    let shared = pool.clone();
    let panicked = std::thread::spawn(move || {
        let _lease = shared.acquire(None).unwrap();
        panic!("the holder dies with the lane");
    })
    .join();
    assert!(panicked.is_err());
    let _again = pool
        .acquire(None)
        .expect("the lane was released during the unwind");
}

#[test]
fn strict_prefers_another_endpoint_then_settles_for_the_excluded_one() {
    let pool = CrawlPool::create(direct(vec!["a.test:1".into(), "b.test:2".into()], 1)).unwrap();
    let first = pool.acquire(Some("a.test:1")).unwrap();
    assert_eq!(
        first.endpoint(),
        "b.test:2",
        "STRICT skips the excluded endpoint"
    );
    // The only other lane is busy; NO_EXCLUDE and ANY settle for the excluded daemon at once.
    let second = pool.acquire(Some("b.test:2")).unwrap();
    assert_eq!(second.endpoint(), "a.test:1");
}

#[test]
fn a_parked_endpoint_is_avoided_until_nothing_else_is_free() {
    // Parked endpoints are skipped by STRICT and NO_EXCLUDE; ANY takes a stale lane rather than
    // giving up. That is the difference between a retry that finds a live daemon and one that
    // still gets the page from a dead one.
    let pool = CrawlPool::create(direct(vec!["a.test:1".into(), "b.test:2".into()], 1)).unwrap();
    let lease = pool.acquire(None).unwrap();
    for _ in 0..3 {
        pool.record_failure(&lease, 3);
    }
    drop(lease);
    assert!(pool.is_parked("a.test:1"));
    let lease = pool.acquire(None).unwrap();
    assert_eq!(
        lease.endpoint(),
        "b.test:2",
        "NO_EXCLUDE skips the parked daemon"
    );
    drop(lease);
    // With the live daemon busy, a retry that excluded it has only the parked one left.
    let busy = pool.acquire(None).unwrap();
    assert_eq!(busy.endpoint(), "b.test:2");
    let lease = pool.acquire(Some("b.test:2")).unwrap();
    assert_eq!(
        lease.endpoint(),
        "a.test:1",
        "ANY settles for the parked one"
    );
}

#[test]
fn an_endpoint_is_parked_after_its_streak_and_a_success_brings_it_back() {
    let pool = CrawlPool::create(direct(vec!["a.test:1".into()], 1)).unwrap();
    let lease = pool.acquire(None).unwrap();
    pool.record_failure(&lease, 3);
    pool.record_failure(&lease, 3);
    assert!(
        !pool.is_parked("a.test:1"),
        "two in a row is not yet a dead daemon"
    );
    pool.record_failure(&lease, 3);
    assert!(pool.is_parked("a.test:1"));
    assert_eq!(pool.balance_line(), "a.test:1=3/3f*");
    pool.record_success(&lease, 10, Duration::from_millis(40));
    assert!(!pool.is_parked("a.test:1"));
    assert_eq!(pool.streak("a.test:1"), Some(0));
    assert_eq!(pool.balance_line(), "a.test:1=4/3f");
}

#[test]
fn a_closed_pool_refuses_every_lease() {
    let pool = CrawlPool::create(direct(vec!["a.test:1".into()], 1)).unwrap();
    pool.close();
    let err = pool.acquire(None).err().expect("closed");
    assert_eq!(err.to_string(), "pool is closed");
}

// ---------------------------------------------------------------- counters

#[test]
fn stats_carry_the_reference_fields_and_rounded_latency() {
    let pool = CrawlPool::create(direct(vec!["a.test:1".into()], 1)).unwrap();
    let lease = pool.acquire(None).unwrap();
    pool.record_success(&lease, 100, Duration::from_millis(1));
    pool.record_success(&lease, 50, Duration::from_millis(2));
    pool.record_failure(&lease, 3);
    drop(lease);
    let stats = pool.stats();
    let rec = stats[0].as_object().expect("object");
    let keys: Vec<&str> = rec.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "endpoint",
            "requests",
            "failures",
            "bytes_in",
            "mean_latency_s"
        ]
    );
    assert_eq!(rec["endpoint"], Value::from("a.test:1"));
    assert_eq!(rec["requests"], Value::from(3));
    assert_eq!(rec["failures"], Value::from(1));
    assert_eq!(rec["bytes_in"], Value::from(150));
    // (0.001 + 0.002) / 3 = 0.001 exactly, rounded to three places as Python rounds it.
    assert_eq!(rec["mean_latency_s"], Value::from(0.001));
}

#[test]
fn an_endpoint_with_no_requests_has_zero_latency() {
    let pool = CrawlPool::create(direct(vec!["a.test:1".into()], 1)).unwrap();
    assert_eq!(pool.stats()[0]["mean_latency_s"], Value::from(0.0));
    assert_eq!(pool.balance_line(), "a.test:1=0");
}

#[test]
fn creation_refuses_what_the_reference_refuses() {
    let err = CrawlPool::create(direct(vec![], 1))
        .err()
        .expect("no endpoints");
    assert_eq!(err.to_string(), "no SOCKS endpoints to build a pool from");
    let err = CrawlPool::create(direct(vec!["a.test:1".into()], 0))
        .err()
        .expect("zero circuits");
    assert_eq!(err.to_string(), "circuits_per_endpoint must be >= 1");
    for bad in ["9050", "host:", "host:port"] {
        let err = CrawlPool::create(direct(vec![bad.into()], 1))
            .err()
            .expect("bad address");
        assert_eq!(
            err.to_string(),
            format!("not a host:port SOCKS endpoint: '{bad}'")
        );
    }
}
