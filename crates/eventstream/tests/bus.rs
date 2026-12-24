//! Ports of tests/test_stream_bus.py: the bus and the query filters.

use eventstream::bus::{Event, EventBus, KINDS};
use eventstream::filters::{Selector, NDJSON};
use serde_json::{json, Value};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn bus() -> Arc<EventBus> {
    EventBus::new("job-1", "crawl", 100, 50)
}

fn urls(events: &[Arc<Event>]) -> Vec<String> {
    events
        .iter()
        .map(|e| e.data["url"].as_str().unwrap().to_string())
        .collect()
}

type Pairs<'a> = [(&'a str, &'a [&'a str])];

fn q(pairs: &Pairs) -> Vec<(String, Vec<String>)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
        .collect()
}

// ----------------------------------------------------------------- sequencing

#[test]
fn sequence_numbers_start_at_one_and_never_repeat() {
    let b = bus();
    let seqs: Vec<u64> = (0..5)
        .map(|i| b.publish("crawl.file", json!({"url": format!("u{i}")})).seq)
        .collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
}

#[test]
fn a_bus_is_itself_a_sink() {
    let b = bus();
    let sink: &dyn rvtree::Sink = &*b;
    rvtree::sink::publish(sink, "crawl.file", &json!({"url": "http://x.onion/a"}));
    assert_eq!(b.seq(), 1);
}

#[test]
fn every_consumer_is_handed_the_same_event_not_a_copy() {
    let b = bus();
    let (one, two) = (b.subscribe(None), b.subscribe(None));
    b.publish("crawl.file", json!({"url": "u", "size_bytes": 12}));
    let (a, _, _) = one.take(Some(Duration::ZERO));
    let (c, _, _) = two.take(Some(Duration::ZERO));
    assert!(Arc::ptr_eq(&a[0], &c[0]));
}

#[test]
fn publishing_with_no_consumers_costs_nothing_and_still_counts() {
    let b = bus();
    b.publish("crawl.file", json!({"url": "u"}));
    assert_eq!((b.published(), b.subscribers()), (1, 0));
}

// ----------------------------------------------------------------- replay

#[test]
fn since_replays_what_a_late_consumer_missed() {
    let b = bus();
    for i in 0..5 {
        b.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let (events, lost, _) = b.subscribe(Some(2)).take(Some(Duration::ZERO));
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [3, 4, 5]);
    assert_eq!(lost, 0);
}

#[test]
fn subscribing_without_since_starts_from_now() {
    let b = bus();
    b.publish("crawl.file", json!({"url": "old"}));
    let s = b.subscribe(None);
    let (events, lost, closed) = s.take(Some(Duration::ZERO));
    assert!(events.is_empty() && lost == 0 && !closed);
    b.publish("crawl.file", json!({"url": "new"}));
    assert_eq!(urls(&s.take(Some(Duration::ZERO)).0), ["new"]);
}

#[test]
fn since_zero_takes_everything_still_held() {
    let b = bus();
    for i in 0..3 {
        b.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let (events, lost, _) = b.subscribe(Some(0)).take(Some(Duration::ZERO));
    assert_eq!((events.len(), lost), (3, 0));
}

#[test]
fn asking_for_events_the_ring_has_evicted_is_reported_as_loss() {
    let small = EventBus::new("job", "crawl", 5, 2000);
    for i in 0..20 {
        small.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let (events, lost, _) = small.subscribe(Some(0)).take(Some(Duration::ZERO));
    assert_eq!(lost, 15);
    assert_eq!(
        events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [16, 17, 18, 19, 20]
    );
}

#[test]
fn a_replay_longer_than_the_queue_is_counted_as_loss_too() {
    let b = EventBus::new("job", "crawl", 100, 3);
    for i in 0..10 {
        b.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let (events, lost, _) = b.subscribe(Some(0)).take(Some(Duration::ZERO));
    assert_eq!(lost, 7);
    assert_eq!(urls(&events), ["u7", "u8", "u9"]);
}

// ----------------------------------------------------------------- backpressure

#[test]
fn a_slow_consumer_loses_the_oldest_events_and_is_told_how_many() {
    let slow = EventBus::new("job", "crawl", 10_000, 3);
    let s = slow.subscribe(None);
    for i in 0..10 {
        slow.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let (events, lost, _) = s.take(Some(Duration::ZERO));
    assert_eq!(lost, 7);
    assert_eq!(urls(&events), ["u7", "u8", "u9"]);
}

#[test]
fn the_loss_counter_resets_once_it_has_been_reported() {
    let slow = EventBus::new("job", "crawl", 10_000, 2);
    let s = slow.subscribe(None);
    for i in 0..6 {
        slow.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    assert_eq!(s.take(Some(Duration::ZERO)).1, 4);
    slow.publish("crawl.file", json!({"url": "next"}));
    assert_eq!(s.take(Some(Duration::ZERO)).1, 0);
}

#[test]
fn publishing_to_a_consumer_that_never_reads_stays_fast() {
    let slow = EventBus::new("job", "crawl", 10_000, 10);
    let _wedged = slow.subscribe(None);
    for i in 0..1000 {
        slow.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let started = Instant::now();
    for i in 0..1000 {
        slow.publish("crawl.file", json!({"url": format!("v{i}")}));
    }
    let per_call = started.elapsed() / 1000;
    assert!(
        per_call < Duration::from_millis(1),
        "{per_call:?} per publish"
    );
}

#[test]
fn one_slow_consumer_does_not_cost_a_fast_one_anything() {
    let shared = EventBus::new("job", "crawl", 10_000, 5);
    let (slow, fast) = (shared.subscribe(None), shared.subscribe(None));
    for i in 0..20 {
        shared.publish("crawl.file", json!({"url": format!("u{i}")}));
        fast.take(Some(Duration::ZERO));
    }
    assert_eq!(slow.take(Some(Duration::ZERO)).1, 15);
    shared.publish("crawl.file", json!({"url": "last"}));
    let (events, lost, _) = fast.take(Some(Duration::ZERO));
    assert_eq!(lost, 0);
    assert_eq!(urls(&events), ["last"]);
}

// ----------------------------------------------------------------- threading

#[test]
fn concurrent_publishers_produce_one_unbroken_sequence() {
    let b = bus();
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let b = Arc::clone(&b);
            thread::spawn(move || {
                for i in 0..200 {
                    b.publish("tree.entry", json!({"path": format!("p{i}")}));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!((b.seq(), b.published()), (1600, 1600));
}

#[test]
fn a_waiting_consumer_wakes_when_something_is_published() {
    let b = bus();
    let s = b.subscribe(None);
    let waiter = thread::spawn(move || s.take(Some(Duration::from_secs(2))));
    thread::sleep(Duration::from_millis(50));
    b.publish("crawl.file", json!({"url": "u"}));
    let (events, _, _) = waiter.join().unwrap();
    assert_eq!(urls(&events), ["u"]);
}

#[test]
fn closing_the_bus_releases_everyone_waiting() {
    let b = bus();
    let s = b.subscribe(None);
    let started = Instant::now();
    let waiter = thread::spawn(move || s.take(Some(Duration::from_secs(5))));
    thread::sleep(Duration::from_millis(50));
    b.close();
    let (_, _, closed) = waiter.join().unwrap();
    assert!(closed);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn unsubscribing_stops_delivery() {
    let b = bus();
    let s = b.subscribe(None);
    s.close();
    b.publish("crawl.file", json!({"url": "u"}));
    assert_eq!(b.subscribers(), 0);
}

// ----------------------------------------------------------------- the wire form

#[test]
fn the_line_carries_the_envelope_and_the_record() {
    let b = bus();
    let e = b.publish(
        "crawl.file",
        json!({"url": "http://x.onion/á b.txt", "size_bytes": 3}),
    );
    let payload: Value = serde_json::from_str(e.line()).unwrap();
    assert_eq!(
        payload,
        json!({"seq": 1, "ts": e.ts, "run": "job-1", "mode": "crawl", "kind": "crawl.file",
               "data": {"url": "http://x.onion/á b.txt", "size_bytes": 3}})
    );
    // ensure_ascii=False, compact separators, envelope first.
    assert!(e.line().starts_with("{\"seq\":1,\"ts\":\""), "{}", e.line());
    assert!(e.line().contains("á b.txt"));
}

#[test]
fn the_line_is_built_once_and_shared() {
    let b = bus();
    let e = b.publish("crawl.file", json!({"url": "u"}));
    assert!(std::ptr::eq(e.line(), e.line()));
}

#[test]
fn no_data_is_published_as_an_empty_object() {
    let b = bus();
    assert_eq!(b.publish("run.stop", Value::Null).data, json!({}));
}

#[test]
fn the_locator_is_whatever_names_the_thing() {
    let b = bus();
    assert_eq!(
        b.publish("crawl.file", json!({"url": "u"})).locator(),
        Some("u")
    );
    assert_eq!(
        b.publish("tree.entry", json!({"path": "p"})).locator(),
        Some("p")
    );
    assert_eq!(
        b.publish("crawl.progress", json!({"queued": 3})).locator(),
        None
    );
    // A list of targets names nothing a pipe could fetch.
    assert_eq!(
        b.publish("run.start", json!({"target": ["a", "b"]}))
            .locator(),
        None
    );
}

// ----------------------------------------------------------------- selectors

fn event(kind: &str, data: Value) -> Event {
    Event::new(1, "2026-01-01T00:00:00Z", "job", "crawl", kind, data)
}

#[test]
fn a_bare_selector_takes_everything() {
    assert!(Selector::default().wants(&event("tree.entry", json!({"path": "p"}))));
}

#[test]
fn kinds_selects_a_family_by_prefix() {
    let s = Selector::from_query(&q(&[("kinds", &["crawl"])])).unwrap();
    assert!(s.wants(&event("crawl.file", json!({"url": "u"}))));
    assert!(s.wants(&event("crawl.dir", json!({"url": "u"}))));
    assert!(!s.wants(&event("tree.entry", json!({"path": "p"}))));
    // A prefix is a family, not a substring.
    assert!(!s.wants(&event("crawlx.file", json!({}))));
}

#[test]
fn kinds_selects_one_kind_exactly() {
    let s = Selector::from_query(&q(&[("kinds", &["crawl.file,tree.entry"])])).unwrap();
    assert!(s.wants(&event("crawl.file", json!({"url": "u"}))));
    assert!(!s.wants(&event("crawl.dir", json!({"url": "u"}))));
}

#[test]
fn match_is_applied_to_the_whole_line_not_only_the_url() {
    let s = Selector::from_query(&q(&[("match", &["(?i)acme"])])).unwrap();
    assert!(s.wants(&event(
        "crawl.dir",
        json!({"url": "u", "title": "Acme Ltd backups"})
    )));
    assert!(!s.wants(&event(
        "crawl.dir",
        json!({"url": "u", "title": "holiday photos"})
    )));
}

#[test]
fn control_events_are_never_filtered_out() {
    let s = Selector::from_query(&q(&[
        ("kinds", &["crawl.file"]),
        ("match", &["nothing-matches"]),
    ]))
    .unwrap();
    assert!(s.wants(&event("stream.gap", json!({"lost": 4}))));
    assert!(s.wants(&event("run.stop", json!({}))));
}

#[test]
fn shape_line_renders_only_the_locator() {
    let s = Selector::from_query(&q(&[("shape", &["line"])])).unwrap();
    let e = event("crawl.file", json!({"url": "http://x.onion/a"}));
    assert_eq!(s.render(&e), Some("http://x.onion/a"));
    assert_eq!(
        s.render(&event("crawl.progress", json!({"queued": 2}))),
        None
    );
}

#[test]
fn shape_ndjson_is_the_default_and_renders_the_line() {
    assert_eq!(Selector::default().shape, NDJSON);
    let e = event("crawl.file", json!({"url": "u"}));
    let v: Value = serde_json::from_str(Selector::default().render(&e).unwrap()).unwrap();
    assert_eq!(v["kind"], "crawl.file");
}

#[test]
fn a_bad_query_names_what_is_wrong_with_it() {
    let cases: &[(&Pairs, &str)] = &[
        (&[("kind", &["crawl"])], "unknown parameter"),
        (&[("match", &["("])], "not a valid regex"),
        (&[("since", &["soon"])], "sequence number"),
        (&[("since", &["-1"])], "cannot be negative"),
        (&[("shape", &["yaml"])], "shape must be one of"),
        (&[("heartbeat", &["often"])], "must be seconds"),
        (&[("kinds", &[""])], "omit it"),
        (&[("since", &["1", "2"])], "give it once"),
    ];
    for (query, message) in cases {
        let err = Selector::from_query(&q(query)).unwrap_err();
        assert!(err.0.contains(message), "{query:?}: {}", err.0);
    }
}

#[test]
fn bad_query_messages_are_worded_as_the_reference_words_them() {
    let msg = |query: &[(&str, &[&str])]| Selector::from_query(&q(query)).unwrap_err().0;
    assert_eq!(
        msg(&[("kind", &["crawl"]), ("zz", &["1"])]),
        "unknown parameter(s): kind, zz. Accepted: since, kinds, match, shape, heartbeat, token."
    );
    assert_eq!(
        msg(&[("since", &["soon"])]),
        "since must be a sequence number, not 'soon'"
    );
    assert_eq!(
        msg(&[("shape", &["yaml"])]),
        "shape must be one of ndjson, line, not 'yaml'"
    );
    assert_eq!(
        msg(&[("kinds", &[" "])]),
        "kinds was given with no value; omit it entirely to leave it unset"
    );
    assert_eq!(
        msg(&[("kinds", &[",,"])]),
        "kinds was empty; omit it to receive every kind"
    );
}

#[test]
fn a_silly_heartbeat_is_clamped_rather_than_refused() {
    let hb = |v: &str| {
        Selector::from_query(&q(&[("heartbeat", &[v])]))
            .unwrap()
            .heartbeat
    };
    assert_eq!(hb("0.001"), 1.0);
    assert_eq!(hb("0"), 0.0);
    assert_eq!(hb("2.5"), 2.5);
}

#[test]
fn the_filter_describes_itself_for_the_hello_line() {
    let d = Selector::from_query(&q(&[("kinds", &["crawl"]), ("match", &["x"])]))
        .unwrap()
        .describe();
    assert_eq!(
        rvtree::pyjson::compact(&d),
        r#"{"since":null,"kinds":["crawl"],"match":"x","shape":"ndjson","heartbeat":15.0}"#
    );
}

// ----------------------------------------------------------------- introspection

#[test]
fn status_reports_the_cursor_the_kinds_and_the_consumers() {
    let b = bus();
    let _s = b.subscribe(None);
    b.publish("crawl.file", json!({"url": "u"}));
    b.publish("crawl.file", json!({"url": "v"}));
    b.publish("crawl.dir", json!({"url": "d"}));
    let stats = b.stats();
    assert_eq!(stats["seq"], 3);
    assert_eq!(
        rvtree::pyjson::compact(&stats["kinds"]),
        r#"{"crawl.file":2,"crawl.dir":1}"#
    );
    assert_eq!(stats["consumers"].as_array().unwrap().len(), 1);
}

#[test]
fn drained_says_whether_everyone_has_been_handed_everything() {
    let b = bus();
    let s = b.subscribe(None);
    b.publish("crawl.file", json!({"url": "u"}));
    assert!(!b.drained());
    s.take(Some(Duration::ZERO));
    assert!(b.drained());
}

// ----------------------------------------------------------------- the contract

#[test]
fn each_kind_is_namespaced_and_says_what_it_means() {
    let re = regex_lite(r"^[a-z]+\.[a-z_]+$");
    for (kind, description) in KINDS {
        assert!(re(kind), "{kind}");
        assert!(
            description.trim().ends_with('.') && description.len() > 20,
            "{kind}"
        );
    }
}

#[test]
fn rvtree_publishes_only_kinds_the_schema_describes() {
    for kind in [
        rvtree::sink::EVENT_OPEN,
        rvtree::sink::EVENT_ENTRY,
        rvtree::sink::EVENT_DONE,
    ] {
        assert!(KINDS.iter().any(|(k, _)| *k == kind), "{kind}");
    }
}

fn regex_lite(pattern: &str) -> impl Fn(&str) -> bool {
    let re = fancy_regex::Regex::new(pattern).unwrap();
    move |s| re.is_match(s).unwrap()
}
