//! The event bus: one run's facts, in order, fanned out to whoever is listening.
//!
//! Two rules shape everything here, as in `eventstream/bus.py`.
//!
//! **Publishing never blocks.** The bus is called from the crawl's workers and from
//! rvtree's walker threads, on the path that is otherwise fetching bytes over Tor. A
//! consumer that stops reading must cost the run nothing, so `publish` holds a lock only
//! long enough to stamp a sequence number and hand out references, and every queue is
//! bounded.
//!
//! **Loss is reported, never silent.** A consumer that falls far enough behind loses
//! events, and is told exactly how many, so it can go back to the JSONL on disk.

use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------- the kinds

pub const STREAM_HELLO: &str = "stream.hello";
pub const STREAM_GAP: &str = "stream.gap";
pub const STREAM_HEARTBEAT: &str = "stream.heartbeat";
pub const RUN_START: &str = "run.start";
pub const RUN_STOP: &str = "run.stop";
pub const CRAWL_DIR: &str = "crawl.dir";
pub const CRAWL_FILE: &str = "crawl.file";
pub const CRAWL_SKIP: &str = "crawl.skip";
pub const CRAWL_FAIL: &str = "crawl.fail";
pub const CRAWL_PROGRESS: &str = "crawl.progress";
pub const CRAWL_PAGE: &str = "crawl.page";
pub const TREE_OPEN: &str = "tree.open";
pub const TREE_ENTRY: &str = "tree.entry";
pub const TREE_DONE: &str = "tree.done";
pub const DETECT_RESULT: &str = "detect.result";

/// kind -> what it means, served verbatim by `GET /schema`, in this order.
pub const KINDS: &[(&str, &str)] = &[
    (
        STREAM_HELLO,
        "First line on every connection: run metadata and the current cursor.",
    ),
    (
        STREAM_GAP,
        "This consumer fell behind and lost events. 'lost' says how many.",
    ),
    (
        STREAM_HEARTBEAT,
        "Idle keepalive, so a quiet run does not look like a dead socket.",
    ),
    (
        RUN_START,
        "The run began. Carries the mode, the target(s) and the configuration.",
    ),
    (
        RUN_STOP,
        "The run ended. Carries why it stopped and the final totals.",
    ),
    (
        CRAWL_DIR,
        "One directory listed. The same record as a line of dirs.jsonl.",
    ),
    (
        CRAWL_FILE,
        "One file discovered. The same record as a line of listing.jsonl.",
    ),
    (
        CRAWL_SKIP,
        "A page that was fetched and read but is not a directory listing.",
    ),
    (
        CRAWL_FAIL,
        "One failed attempt. The same record as a line of failed.jsonl.",
    ),
    (
        CRAWL_PROGRESS,
        "Periodic counters: directories, files, queued, in flight, seen.",
    ),
    (
        CRAWL_PAGE,
        "Fetched page text, truncated. Only with --stream-bodies.",
    ),
    (
        TREE_OPEN,
        "A remote archive was opened: format, size, range support, gate.",
    ),
    (
        TREE_ENTRY,
        "One member of a remote archive, as it is walked out of the headers.",
    ),
    (
        TREE_DONE,
        "The archive walk finished: entries, bytes fetched, requests spent.",
    ),
    (
        DETECT_RESULT,
        "Which listing templates read a target, and how well.",
    ),
];

/// `KINDS` as the JSON object `/schema` serves.
pub fn kinds_json() -> Value {
    Value::Object(
        KINDS
            .iter()
            .map(|(k, v)| (k.to_string(), Value::from(*v)))
            .collect(),
    )
}

/// The replay ring, in events.
pub const DEFAULT_BUFFER: usize = 10_000;
/// Per consumer: the depth at which a slow reader starts losing events.
pub const DEFAULT_QUEUE: usize = 2_000;

/// Fields that identify the thing an event is about, best first (`shape=line`).
pub const LOCATOR_FIELDS: &[&str] = &["url", "path", "final_url", "target", "seed"];

/// One published fact, and its NDJSON line, built once and shared by every consumer.
#[derive(Debug)]
pub struct Event {
    pub seq: u64,
    pub ts: String,
    pub run: Arc<str>,
    pub mode: Arc<str>,
    pub kind: String,
    pub data: Value,
    line: OnceLock<String>,
}

impl Event {
    pub fn new(seq: u64, ts: &str, run: &str, mode: &str, kind: &str, data: Value) -> Event {
        Event {
            seq,
            ts: ts.to_string(),
            run: run.into(),
            mode: mode.into(),
            kind: kind.to_string(),
            data,
            line: OnceLock::new(),
        }
    }

    /// The wire form: one JSON object, no newlines inside it. `ensure_ascii=False` and
    /// compact separators, matching what crawler/report.py writes to disk.
    pub fn line(&self) -> &str {
        self.line.get_or_init(|| {
            rvtree::pyjson::compact_unicode(&json!({
                "seq": self.seq, "ts": self.ts, "run": &*self.run, "mode": &*self.mode,
                "kind": self.kind, "data": self.data,
            }))
        })
    }

    /// What this event is about, as a bare non-empty string, or None.
    pub fn locator(&self) -> Option<&str> {
        LOCATOR_FIELDS.iter().find_map(|f| {
            self.data
                .get(*f)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
    }
}

struct SubState {
    queue: VecDeque<Arc<Event>>,
    lost: u64,
    delivered: u64,
    closed: bool,
}

struct SubShared {
    id: u64,
    maxlen: usize,
    since: Option<u64>,
    attached: SystemTime,
    state: Mutex<SubState>,
    wake: Condvar,
}

impl SubShared {
    fn lock(&self) -> MutexGuard<'_, SubState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    // -- producer side (called with the bus lock held) -------------------------
    fn offer(&self, event: &Arc<Event>) {
        let mut st = self.lock();
        if st.queue.len() == self.maxlen {
            // The push below evicts the oldest. Counting it here is what makes
            // stream.gap exact.
            st.lost += 1;
            st.queue.pop_front();
        }
        st.queue.push_back(Arc::clone(event));
        self.wake.notify_all();
    }

    fn shutdown(&self) {
        self.lock().closed = true;
        self.wake.notify_all();
    }

    fn stats(&self) -> Value {
        let st = self.lock();
        json!({
            "since": self.since,
            "delivered": st.delivered,
            "lost": st.lost,
            "queued": st.queue.len(),
            "attached_s": round1(seconds_since(self.attached)),
        })
    }
}

/// One consumer's view of the bus: a bounded queue and a loss counter.
pub struct Subscription {
    bus: Arc<EventBus>,
    shared: Arc<SubShared>,
}

impl Subscription {
    /// Wait for events. Returns (events, lost before them, closed). `None` waits forever.
    ///
    /// `lost` counts the events dropped since the last call and is reset by reporting it.
    pub fn take(&self, timeout: Option<Duration>) -> (Vec<Arc<Event>>, u64, bool) {
        let mut st = self.shared.lock();
        if st.queue.is_empty() && !st.closed {
            st = match timeout {
                Some(t) => {
                    self.shared
                        .wake
                        .wait_timeout_while(st, t, |s| s.queue.is_empty() && !s.closed)
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
                None => self
                    .shared
                    .wake
                    .wait_while(st, |s| s.queue.is_empty() && !s.closed)
                    .unwrap_or_else(|p| p.into_inner()),
            };
        }
        let events: Vec<Arc<Event>> = st.queue.drain(..).collect();
        let lost = std::mem::take(&mut st.lost);
        st.delivered += events.len() as u64;
        (events, lost, st.closed)
    }

    /// Detach. Safe to call twice.
    pub fn close(&self) {
        self.bus.unsubscribe(self);
        self.shared.lock().closed = true;
    }

    pub fn closed(&self) -> bool {
        self.shared.lock().closed
    }

    pub fn since(&self) -> Option<u64> {
        self.shared.since
    }

    pub fn stats(&self) -> Value {
        self.shared.stats()
    }
}

struct Inner {
    seq: u64,
    published: u64,
    ring: VecDeque<Arc<Event>>,
    subscribers: Vec<Arc<SubShared>>,
    counts: Map<String, Value>,
    next_id: u64,
}

type Callback = Box<dyn Fn() + Send + Sync>;

/// The run's event sequence, and the consumers reading it. A bus is itself the sink the
/// producers are handed (it implements `rvtree::Sink`), so they need nothing from here.
pub struct EventBus {
    pub run: String,
    pub mode: String,
    started: SystemTime,
    ring_max: usize,
    queue_max: usize,
    inner: Mutex<Inner>,
    on_subscribe: Mutex<Option<Arc<Callback>>>,
}

impl EventBus {
    pub fn new(run: &str, mode: &str, buffer: usize, queue: usize) -> Arc<EventBus> {
        Arc::new(EventBus {
            run: run.to_string(),
            mode: mode.to_string(),
            started: SystemTime::now(),
            ring_max: buffer.max(1),
            queue_max: queue.max(1),
            inner: Mutex::new(Inner {
                seq: 0,
                published: 0,
                ring: VecDeque::new(),
                subscribers: Vec::new(),
                counts: Map::new(),
                next_id: 0,
            }),
            on_subscribe: Mutex::new(None),
        })
    }

    /// A bus with the default ring and queue depths.
    pub fn with_defaults(run: &str, mode: &str) -> Arc<EventBus> {
        EventBus::new(run, mode, DEFAULT_BUFFER, DEFAULT_QUEUE)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Record one fact. Never blocks on a consumer, never fails, never does I/O.
    /// `Value::Null` stands for "no data" and is published as `{}`.
    pub fn publish(&self, kind: &str, data: Value) -> Arc<Event> {
        let data = if data.is_null() { json!({}) } else { data };
        let mut inner = self.lock();
        inner.seq += 1;
        let event = Arc::new(Event::new(
            inner.seq,
            &iso(SystemTime::now()),
            &self.run,
            &self.mode,
            kind,
            data,
        ));
        if inner.ring.len() == self.ring_max {
            inner.ring.pop_front();
        }
        inner.ring.push_back(Arc::clone(&event));
        inner.published += 1;
        let n = inner.counts.get(kind).and_then(Value::as_u64).unwrap_or(0);
        inner.counts.insert(kind.to_string(), Value::from(n + 1));
        for s in &inner.subscribers {
            s.offer(&event);
        }
        event
    }

    /// Attach a consumer. `since=N` replays everything after seq N that is still held.
    ///
    /// Registration and the backlog snapshot happen under one lock, which is what stops
    /// an event published mid-subscribe from being delivered twice or not at all.
    pub fn subscribe(self: &Arc<Self>, since: Option<u64>) -> Subscription {
        let shared = {
            let mut inner = self.lock();
            let mut backlog: Vec<Arc<Event>> = Vec::new();
            let mut lost = 0;
            if let Some(since) = since {
                backlog = inner
                    .ring
                    .iter()
                    .filter(|e| e.seq > since)
                    .cloned()
                    .collect();
                if let Some(first) = inner.ring.front() {
                    if since + 1 < first.seq {
                        // Asked for events the ring has already evicted. Say so.
                        lost = first.seq - 1 - since;
                    }
                }
            }
            // A backlog longer than the queue is the same loss as falling behind live.
            let overflow = backlog.len().saturating_sub(self.queue_max);
            lost += overflow as u64;
            let queue: VecDeque<Arc<Event>> = backlog.into_iter().skip(overflow).collect();
            inner.next_id += 1;
            let shared = Arc::new(SubShared {
                id: inner.next_id,
                maxlen: self.queue_max,
                since,
                attached: SystemTime::now(),
                state: Mutex::new(SubState {
                    queue,
                    lost,
                    delivered: 0,
                    closed: false,
                }),
                wake: Condvar::new(),
            });
            inner.subscribers.push(Arc::clone(&shared));
            shared
        };
        let callback = self
            .on_subscribe
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = callback {
            cb();
        }
        Subscription {
            bus: Arc::clone(self),
            shared,
        }
    }

    pub fn unsubscribe(&self, subscriber: &Subscription) {
        let id = subscriber.shared.id;
        self.lock().subscribers.retain(|s| s.id != id);
    }

    /// Called once per new consumer. `--stream-wait` is the only user.
    pub fn on_subscribe(&self, callback: impl Fn() + Send + Sync + 'static) {
        *self.on_subscribe.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(Arc::new(Box::new(callback)));
    }

    /// End the stream: every consumer's next take() reports closed.
    pub fn close(&self) {
        let subscribers = std::mem::take(&mut self.lock().subscribers);
        for s in subscribers {
            s.shutdown();
        }
    }

    pub fn seq(&self) -> u64 {
        self.lock().seq
    }

    pub fn published(&self) -> u64 {
        self.lock().published
    }

    pub fn subscribers(&self) -> usize {
        self.lock().subscribers.len()
    }

    /// How many events of this kind have been published.
    pub fn count(&self, kind: &str) -> u64 {
        self.lock()
            .counts
            .get(kind)
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    pub fn started(&self) -> SystemTime {
        self.started
    }

    /// Has every attached consumer been handed everything published?
    pub fn drained(&self) -> bool {
        let inner = self.lock();
        inner.subscribers.iter().all(|s| s.lock().queue.is_empty())
    }

    pub fn stats(&self) -> Value {
        let inner = self.lock();
        json!({
            "run": self.run,
            "mode": self.mode,
            "started_at": iso(self.started),
            "uptime_s": round1(seconds_since(self.started)),
            "seq": inner.seq,
            "published": inner.published,
            "buffered": inner.ring.len(),
            "oldest_seq": inner.ring.front().map(|e| e.seq),
            "kinds": Value::Object(inner.counts.clone()),
            "consumers": inner.subscribers.iter().map(|s| s.stats()).collect::<Vec<_>>(),
        })
    }
}

impl rvtree::Sink for EventBus {
    fn publish(&self, kind: &str, data: &Value) -> Result<(), String> {
        EventBus::publish(self, kind, data.clone());
        Ok(())
    }
}

/// UTC, to the second: the same stamp crawler/report.py writes into its records.
pub fn iso(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = rvtree::util::utc_parts(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

pub(crate) fn seconds_since(t: SystemTime) -> f64 {
    SystemTime::now()
        .duration_since(t)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `round(x, 1)`.
pub(crate) fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
