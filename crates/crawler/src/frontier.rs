//! The crawl frontier: what to fetch next, exactly once, at the right depth.
//! crawler/frontier.py, with a mutex and a condvar where the reference has an event loop.
//!
//! Three things a plain queue cannot do:
//!
//! * **A sort key that can change.** Breadth-first and depth-first differ only in how the
//!   ready heap is ordered, so switching mid-run re-keys work that is already queued.
//! * **Backoff without occupying a worker.** A job that must wait out a 503 sits in a second
//!   heap keyed on its ready time; the worker that failed it goes straight back for work.
//! * **Termination that cannot lose a job.** The crawl is over when nothing is ready, nothing
//!   is deferred and no worker is mid-request. A requeue puts the job into the deferred heap
//!   under the same lock that releases its in-flight slot, so it is never in neither place.

use crate::config::{ORDER_BFS, ORDER_DFS};
use crate::job::Job;
use crate::listing::PageRequest;
use crate::pyval::py_str;
use crate::resume::{request_from_value, request_to_value, restored_depth, ResumeState};
use crate::urlnorm::{dedup_key, dir_url, host_of, is_within, normalize_url};
use fancy_regex::Regex;
use log::{debug, info, warn};
use pycompat::py_repr;
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// What the frontier needs of a report: somewhere to record queue transitions. Called with
/// the frontier's lock held, so an implementation must not call back into the frontier.
pub trait Journal: Send + Sync {
    fn record_admitted(&self, url: &str, depth: usize, parent: Option<&str>, request: &Value);
    fn record_done(&self, url: &str);
}

pub struct FrontierOptions {
    pub seeds: Vec<String>,
    pub max_depth: Option<usize>,
    pub order: String,
    pub include: Option<Regex>,
    pub exclude: Option<Regex>,
    pub allow_offsite: bool,
    /// None disables journaling, which is what the tests and --detect use.
    pub journal: Option<Arc<dyn Journal>>,
}

/// A concurrency cap per target host.
///
/// An onion service is usually one process behind three relays. Pointing forty lanes at it
/// does not make it forty times faster; it makes it refuse connections, which the crawler
/// reads as failure and retries, which makes it worse. This bounds the self-inflicted half.
pub struct HostLimiter {
    limit: usize,
    held: Mutex<HashMap<String, usize>>,
    released: Condvar,
}

/// One request's place under a host's cap, given back when dropped. Dropping it runs during
/// a panic's unwinding too, so a worker that dies mid-request does not shrink the cap.
pub struct HostPermit<'a> {
    limiter: &'a HostLimiter,
    host: String,
}

impl HostLimiter {
    pub fn new(limit: usize) -> HostLimiter {
        HostLimiter {
            limit: limit.max(1),
            held: Mutex::new(HashMap::new()),
            released: Condvar::new(),
        }
    }

    /// Wait for a place under the cap of `url`'s host.
    pub fn enter(&self, url: &str) -> HostPermit<'_> {
        let host = host_of(url);
        let mut held = lock_map(&self.held);
        while held.get(&host).copied().unwrap_or(0) >= self.limit {
            held = self
                .released
                .wait(held)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *held.entry(host.clone()).or_insert(0) += 1;
        HostPermit {
            limiter: self,
            host,
        }
    }
}

fn lock_map(m: &Mutex<HashMap<String, usize>>) -> MutexGuard<'_, HashMap<String, usize>> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Drop for HostPermit<'_> {
    fn drop(&mut self) {
        let mut held = lock_map(&self.limiter.held);
        if let Some(n) = held.get_mut(&self.host) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                held.remove(&self.host);
            }
        }
        self.limiter.released.notify_all();
    }
}

/// Per-depth counters, so a run's shape is readable from the log.
#[derive(Clone, Copy, Debug, Default)]
struct LayerStats {
    queued: i64,
    done: i64,
    failed: i64,
}

impl LayerStats {
    fn outstanding(&self) -> i64 {
        self.queued - self.done - self.failed
    }
}

/// A runnable job, ordered by its key. `BinaryHeap` pops the largest, so the comparison is
/// reversed: the smallest key comes out first, and `seq` (unique) breaks no ties.
struct Ready {
    key: (i64, i64),
    seq: i64,
    job: Job,
}

impl PartialEq for Ready {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Ready {}
impl PartialOrd for Ready {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ready {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.key, other.seq).cmp(&(self.key, self.seq))
    }
}

/// A job waiting out its backoff. Smallest ready time first.
struct Deferred {
    at: Instant,
    seq: i64,
    job: Job,
}

impl PartialEq for Deferred {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Deferred {}
impl PartialOrd for Deferred {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Deferred {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.at, other.seq).cmp(&(self.at, self.seq))
    }
}

struct State {
    order: String,
    ready: BinaryHeap<Ready>,
    deferred: BinaryHeap<Deferred>,
    seen: HashSet<String>,
    counter: i64,
    in_flight: usize,
    closed: bool,
    finished: bool,
    layers: BTreeMap<usize, LayerStats>,
}

impl State {
    /// Heap key for the current traversal order. Breadth-first drains shallow layers first
    /// and keeps discovery order within a layer. Depth-first inverts both, so it dives.
    fn key(&self, depth: usize, seq: i64) -> (i64, i64) {
        let depth = depth as i64;
        if self.order == ORDER_DFS {
            (-depth, -seq)
        } else {
            (depth, seq)
        }
    }

    fn next_seq(&mut self) -> i64 {
        let seq = self.counter;
        self.counter += 1;
        seq
    }

    /// Insert into the ready heap under a fresh sequence number. Caller holds the lock.
    fn push_ready(&mut self, job: Job) {
        let seq = self.next_seq();
        let key = self.key(job.depth, seq);
        self.ready.push(Ready { key, seq, job });
    }

    /// Move every deferred job whose backoff has expired into the ready heap.
    fn promote(&mut self, now: Instant) {
        while self.deferred.peek().is_some_and(|d| d.at <= now) {
            if let Some(d) = self.deferred.pop() {
                self.push_ready(d.job);
            }
        }
    }
}

/// Whether a filter matches. None, with a warning, when the pattern gives up on this URL
/// (fancy-regex's backtrack limit, where Python would go on for hours): the caller then stays
/// out of the directory, because going where --exclude may have said not to is the worse error.
fn matches(re: &Regex, url: &str, flag: &str) -> Option<bool> {
    match re.is_match(url) {
        Ok(hit) => Some(hit),
        Err(e) => {
            warn!("{flag} could not be decided ({e}); not crawling {url}");
            None
        }
    }
}

/// Depth-ordered, deduplicated queue of directories to crawl. Shared by reference between
/// the workers; every method takes `&self`.
pub struct Frontier {
    journal: Option<Arc<dyn Journal>>,
    max_depth: Option<usize>,
    include: Option<Regex>,
    exclude: Option<Regex>,
    allow_offsite: bool,
    /// Every seed's directory is a scope root. A crawl of /pub/ must not climb into /admin/
    /// just because something on the page linked there.
    scopes: Vec<String>,
    state: Mutex<State>,
    cv: Condvar,
}

impl Frontier {
    pub fn new(options: FrontierOptions) -> Result<Frontier, String> {
        let scopes = options
            .seeds
            .iter()
            .map(|s| dir_url(s).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Frontier {
            journal: options.journal,
            max_depth: options.max_depth,
            include: options.include,
            exclude: options.exclude,
            allow_offsite: options.allow_offsite,
            scopes,
            state: Mutex::new(State {
                order: options.order,
                ready: BinaryHeap::new(),
                deferred: BinaryHeap::new(),
                seen: HashSet::new(),
                counter: 0,
                in_flight: 0,
                closed: false,
                finished: false,
                layers: BTreeMap::new(),
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Switch traversal order, re-ordering everything already queued.
    pub fn set_order(&self, order: &str) -> Result<(), String> {
        if order != ORDER_BFS && order != ORDER_DFS {
            return Err(format!("unknown order: {}", py_repr(order)));
        }
        let mut st = self.lock();
        if st.order == order {
            return Ok(());
        }
        st.order = order.to_string();
        // Keep each job's sequence number: only the key changes, so discovery order still
        // breaks ties within a depth.
        let rekeyed: Vec<Ready> = std::mem::take(&mut st.ready)
            .into_vec()
            .into_iter()
            .map(|r| Ready {
                key: st.key(r.job.depth, r.seq),
                ..r
            })
            .collect();
        let count = rekeyed.len();
        st.ready = BinaryHeap::from(rekeyed);
        info!("traversal order switched to {order} ({count} job(s) re-ordered)");
        self.cv.notify_all();
        Ok(())
    }

    pub fn order(&self) -> String {
        self.lock().order.clone()
    }

    /// Offer a newly discovered directory. True if it was accepted. Err where the reference
    /// raises: a URL its parser refuses.
    ///
    /// Every rejection is logged at DEBUG rather than swallowed: "why didn't it crawl that
    /// directory" is the first question anyone asks of a crawl.
    pub fn add(
        &self,
        url: &str,
        depth: usize,
        parent: Option<&str>,
        request: Option<&PageRequest>,
    ) -> Result<bool, String> {
        let normalized = normalize_url(url).map_err(|e| e.to_string())?;
        if let Some(max) = self.max_depth {
            if depth > max {
                debug!("skip depth={depth} > max_depth={max} url={normalized}");
                return Ok(false);
            }
        }
        if !self.in_scope(&normalized) {
            debug!("skip out-of-scope url={normalized}");
            return Ok(false);
        }
        if let Some(re) = &self.exclude {
            if matches(re, &normalized, "--exclude").unwrap_or(true) {
                debug!("skip --exclude match url={normalized}");
                return Ok(false);
            }
        }
        if let Some(re) = &self.include {
            if !matches(re, &normalized, "--include").unwrap_or(false) {
                debug!("skip no --include match url={normalized}");
                return Ok(false);
            }
        }

        // Queued under the URL as the server spells it, remembered under an identity that
        // spelling cannot vary: one directory reachable as `/a/b` and `/a%2Fb` is one
        // directory, and crawling it twice doubles a whole subtree. An API target's URL is
        // not its whole identity, so the request adds what a URL cannot express; a plain GET
        // adds nothing, which keeps the folding above working.
        let key = key_for(&normalized, request);
        let mut st = self.lock();
        if st.seen.contains(&key) {
            debug!("skip already-seen url={normalized}");
            return Ok(false);
        }
        st.seen.insert(key);
        let pinned = pin(request, &normalized);
        let journal_request = request_to_value(pinned.as_ref());
        st.layers.entry(depth).or_default().queued += 1;
        st.push_ready(Job {
            url: normalized.clone(),
            depth,
            parent: parent.map(str::to_string),
            attempt: 0,
            not_before: None,
            request: pinned,
        });
        // Journalled before the lock is released, so no worker can fetch the job before its
        // admission is on disk.
        if let Some(journal) = &self.journal {
            journal.record_admitted(&normalized, depth, parent, &journal_request);
        }
        self.cv.notify_one();
        Ok(true)
    }

    fn in_scope(&self, url: &str) -> bool {
        self.allow_offsite || self.scopes.iter().any(|scope| is_within(scope, url))
    }

    /// Replay a previous run's journal. Returns (known, queued).
    ///
    /// Everything the old run admitted becomes seen, so a directory it already listed is
    /// never fetched twice across windows. What it never settled is queued at the depth it
    /// was found at, keeping breadth-first ordering meaningful. The replay is re-journaled
    /// into this run's directory, so each window's output is self-contained.
    pub fn restore(&self, state: &ResumeState) -> Result<(usize, usize), String> {
        let mut known = 0;
        let mut queued = 0;
        let mut st = self.lock();
        for record in &state.admitted {
            let Some(url_value) = record.get("url").filter(|v| crate::pyval::truthy(v)) else {
                continue;
            };
            let Some(url) = url_value.as_str() else {
                return Err(format!(
                    "frontier journal: a url must be a string, not {}",
                    crate::pyval::type_name(url_value)
                ));
            };
            let request = request_from_value(record.get("request"));
            let key = key_for(url, request.as_ref());
            if st.seen.contains(&key) {
                continue;
            }
            st.seen.insert(key);
            known += 1;
            let depth = depth_from_record(record)?;
            // Parent is a string everywhere this port writes a journal; a hand-edited
            // non-string one is kept as its str() rather than refused.
            let parent = record.get("parent").filter(|v| !v.is_null()).map(py_str);
            let journal_request = request_to_value(request.as_ref());
            if let Some(journal) = &self.journal {
                journal.record_admitted(url, depth, parent.as_deref(), &journal_request);
            }
            if state.done.contains(url) {
                if let Some(journal) = &self.journal {
                    journal.record_done(url);
                }
                continue;
            }
            st.layers.entry(depth).or_default().queued += 1;
            st.push_ready(Job {
                url: url.to_string(),
                depth,
                parent,
                attempt: 0,
                not_before: None,
                request,
            });
            queued += 1;
        }
        self.cv.notify_all();
        Ok((known, queued))
    }

    /// Put a failed job back, runnable again after `delay`. Must be called before the
    /// matching `complete`, or the job can fall through the termination check: between the
    /// two calls it is in neither the queue nor the in-flight count.
    pub fn requeue(&self, job: &Job, delay: Duration) {
        let mut st = self.lock();
        let retried = job.retry(delay);
        let at = retried.not_before.unwrap_or_else(Instant::now);
        let seq = st.next_seq();
        debug!(
            "requeued url={} attempt={} delay={:.1}s",
            job.url,
            retried.attempt,
            delay.as_secs_f64()
        );
        st.deferred.push(Deferred {
            at,
            seq,
            job: retried,
        });
        self.cv.notify_all();
    }

    /// The next runnable job, or None when the crawl is over. Blocks.
    ///
    /// None means over, not "empty right now": a worker that gets None can exit.
    pub fn get(&self) -> Option<Job> {
        let mut st = self.lock();
        loop {
            if st.closed {
                return None;
            }
            st.promote(Instant::now());
            if let Some(ready) = st.ready.pop() {
                st.in_flight += 1;
                return Some(ready.job);
            }
            if st.deferred.is_empty() && st.in_flight == 0 {
                st.finished = true;
                self.cv.notify_all();
                return None;
            }
            st = self.wait_for_work(st);
        }
    }

    /// Block until something might be runnable: a notification, or the next deferred job's
    /// ready time when one is waiting.
    fn wait_for_work<'a>(&self, st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let timeout = match st.deferred.peek() {
            None => {
                return self
                    .cv
                    .wait(st)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            Some(next) => next.at.saturating_duration_since(Instant::now()),
        };
        // A zero timeout would spin, so it is nudged, as the reference does with `or 0.01`.
        let timeout = if timeout.is_zero() {
            Duration::from_millis(10)
        } else {
            timeout
        };
        match self.cv.wait_timeout(st, timeout) {
            Ok((guard, _)) => guard,
            Err(poisoned) => poisoned.into_inner().0,
        }
    }

    /// Release a job's in-flight slot. Exactly once per `get`.
    ///
    /// A requeued job releases its slot without being counted: it has not finished, and
    /// counting every attempt would drive the layer's outstanding total negative.
    pub fn complete(&self, job: &Job, failed: bool, requeued: bool) {
        let mut st = self.lock();
        st.in_flight = st.in_flight.saturating_sub(1);
        let stats = st.layers.entry(job.depth).or_default();
        if requeued {
            self.cv.notify_all();
            return;
        }
        if failed {
            stats.failed += 1;
        } else {
            stats.done += 1;
        }
        if stats.outstanding() == 0 && stats.queued > 0 {
            info!(
                "layer {} drained: {} done, {} failed",
                job.depth, stats.done, stats.failed
            );
        }
        self.cv.notify_all();
    }

    /// Abandon the crawl: wake every worker so they can exit.
    pub fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        self.cv.notify_all();
    }

    pub fn seen(&self) -> usize {
        self.lock().seen.len()
    }

    /// Ready, deferred and in flight together.
    pub fn pending(&self) -> usize {
        let st = self.lock();
        st.ready.len() + st.deferred.len() + st.in_flight
    }

    pub fn in_flight(&self) -> usize {
        self.lock().in_flight
    }

    pub fn finished(&self) -> bool {
        self.lock().finished
    }

    /// stats.json's "layers": {"0": {"queued": .., "done": .., "failed": ..}}, by depth.
    pub fn layer_summary(&self) -> Value {
        let st = self.lock();
        let mut out = Map::new();
        for (depth, s) in &st.layers {
            let mut entry = Map::new();
            entry.insert("queued".into(), Value::from(s.queued));
            entry.insert("done".into(), Value::from(s.done));
            entry.insert("failed".into(), Value::from(s.failed));
            out.insert(depth.to_string(), Value::Object(entry));
        }
        Value::Object(out)
    }
}

/// The identity a directory is deduplicated under. See `add` for why.
fn key_for(normalized: &str, request: Option<&PageRequest>) -> String {
    let key = dedup_key(normalized);
    match request.map(PageRequest::identity) {
        Some(identity) if !identity.is_empty() => format!("{identity}|{key}"),
        _ => key,
    }
}

/// Keep a plain GET in step with the URL the frontier normalised, so it is not fetched
/// twice under two spellings. An endpoint request is left exactly as it is: its URL is the
/// target's own listing endpoint, and rewriting it to the directory would send the crawl
/// to a URL the target does not serve.
fn pin(request: Option<&PageRequest>, url: &str) -> Option<PageRequest> {
    let request = request?;
    if request.endpoint || request.url == url {
        return Some(request.clone());
    }
    Some(request.with_url(url))
}

/// `int(record.get("depth") or 0)` as a non-negative depth. A negative or oversized value
/// cannot be a layer here, so it refuses the replay instead of being clamped.
fn depth_from_record(record: &Map<String, Value>) -> Result<usize, String> {
    let depth = restored_depth(record)?;
    usize::try_from(depth).map_err(|_| {
        let url = record.get("url").map(py_str).unwrap_or_default();
        format!("frontier journal: depth {depth} is out of range for {url}")
    })
}
