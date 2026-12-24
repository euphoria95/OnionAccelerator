//! The crawl orchestrator: workers, layer control, stop conditions. crawler/crawl.py.
//!
//! Everything hard has been pushed into the pieces this drives -- the listing layer decides
//! what is in a page, the pool decides which circuit a request goes down, the fetcher decides
//! what a failure means, the frontier decides what runs next. What is left here is flow
//! control, and it is meant to stay readable as such.
//!
//! The unit of work is one directory. When a listing is read, every subdirectory in it becomes
//! its own job, schedulable on any free circuit: a directory with fifty subdirectories is fifty
//! units of work rather than one long walk.
//!
//! Threads rather than an event loop. The workers block in the frontier; two watchers (the
//! progress line and the time budget) wait on a [`Gate`] that opens the moment the workers are
//! done, so neither outlives the run by a sleep.

use crate::config::{CrawlConfig, ORDER_BFS, ORDER_DFS, STATS_INTERVAL};
use crate::fetcher::{backoff_delay, FetchResult, Fetcher, Verdict};
use crate::frontier::{Frontier, FrontierOptions, HostLimiter, Journal};
use crate::job::{Job, Sink};
use crate::listing::detect::{detect, Finding};
use crate::listing::navigate::seed_request;
use crate::listing::{Listing, ListingEngine, Page, PageRequest};
use crate::proxypool::{CrawlPool, PoolOptions};
use crate::report::{now, CrawlReport, ReportOptions, Totals, EVENT_PROGRESS};
use crate::resume;
use log::{debug, error, info, warn};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// A stopper: called with the signal number when Ctrl-C or SIGTERM arrives.
pub type Stopper = Box<dyn Fn(i32) + Send + Sync>;

/// How a run hears about Ctrl-C and SIGTERM. The binary owns the process's signal handlers;
/// a run hands over its stopper and gets back a guard that keeps it registered until dropped.
/// None means the run does not listen, which is what the tests do.
pub type Interrupts = Arc<dyn Fn(Stopper) -> Box<dyn Send> + Send + Sync>;

/// What a run is given besides its configuration.
#[derive(Clone, Default)]
pub struct RunOptions {
    /// `host:port` of each SOCKS5 daemon.
    pub endpoints: Vec<String>,
    pub user_agents: Vec<String>,
    /// Dial targets directly; the endpoints are labels only. For tests. See
    /// [`crate::proxypool::PoolOptions::direct`].
    pub direct: bool,
    pub sink: Option<Sink>,
    pub interrupts: Option<Interrupts>,
}

/// Run one crawl to completion. Returns (stats, discovered file URLs). Err is the
/// reference's exception text: an unknown profile, a bad template, no journal to resume.
pub fn crawl(config: &CrawlConfig, options: &RunOptions) -> Result<(Value, Vec<String>), String> {
    let pool = CrawlPool::create(pool_options(config, options)).map_err(|e| e.to_string())?;
    let outcome = run_with_pool(config, options, &pool);
    pool.close();
    outcome
}

fn run_with_pool(
    config: &CrawlConfig,
    options: &RunOptions,
    pool: &Arc<CrawlPool>,
) -> Result<(Value, Vec<String>), String> {
    let fetcher = Fetcher::new(Arc::clone(pool), config.max_page_bytes);
    let listing = ListingEngine::build(
        config.profile.as_deref(),
        &config.templates,
        config.allow_offsite,
    )?;
    // Opened before the frontier is built, because the report is its journal: the frontier
    // has to be able to record an admission the moment it accepts one, or a run killed
    // mid-crawl resumes from a queue missing its newest entries.
    let report = Arc::new(
        CrawlReport::open(ReportOptions {
            out_dir: config.out_dir.clone(),
            job_id: config.job_id.clone(),
            seeds: config.seeds.clone(),
            sink: options.sink.clone(),
            stream_bodies: config.stream_bodies,
            stream_body_bytes: config.stream_body_bytes,
        })
        .map_err(|e| e.to_string())?,
    );
    let journal: Arc<dyn Journal> = report.clone();
    let frontier = Arc::new(Frontier::new(FrontierOptions {
        seeds: config.seeds.clone(),
        max_depth: config.max_depth,
        order: config.order.clone(),
        include: config.include.clone(),
        exclude: config.exclude.clone(),
        allow_offsite: config.allow_offsite,
        journal: Some(journal),
    })?);
    let stop = Arc::new(Stop {
        frontier: Arc::clone(&frontier),
        reason: Mutex::new(None),
    });
    let crawler = Crawler {
        config,
        pool: Arc::clone(pool),
        frontier,
        fetcher,
        report: Arc::clone(&report),
        listing,
        hosts: HostLimiter::new(config.per_host),
        stop,
        pages: AtomicUsize::new(0),
        last_failed: Mutex::new(HashMap::new()),
    };
    let stats = crawler.run(options.interrupts.as_ref())?;
    Ok((stats, report.file_urls()))
}

/// Fetch each seed once and report which templates read it, without crawling.
///
/// One request per seed, plus one per probe. That is the whole cost of finding out what a
/// target is, against the thousands a crawl spends discovering the same thing by failing --
/// and failing quietly, because a target nothing can read looks exactly like a target with
/// nothing in it.
pub fn detect_targets<'e>(
    engine: &'e ListingEngine,
    config: &CrawlConfig,
    options: &RunOptions,
) -> Result<Vec<(String, Vec<Finding<'e>>)>, String> {
    let pool = CrawlPool::create(pool_options(config, options)).map_err(|e| e.to_string())?;
    let fetcher = Fetcher::new(Arc::clone(&pool), config.max_page_bytes);
    let fetch = |request: &PageRequest| -> Result<Option<Page>, String> {
        let job = Job {
            request: Some(request.clone()),
            ..Job::new(&request.url, 0)
        };
        let result = fetcher
            .fetch(&job, None)
            .map_err(|e| format!("PoolError: {e}"))?;
        let body = match &result.body {
            Some(body) if result.verdict == Verdict::Ok => body.clone(),
            _ => {
                let status = result
                    .status
                    .map_or_else(|| "None".to_string(), |s| s.to_string());
                debug!(
                    "detect: {} {} -> {status} ({})",
                    request.method,
                    request.url,
                    result
                        .error
                        .as_deref()
                        .filter(|e| !e.is_empty())
                        .unwrap_or(result.verdict.value())
                );
                return Ok(None);
            }
        };
        Ok(Some(page_of(
            result.final_url.as_deref().unwrap_or(&request.url),
            &body,
            &result,
            request.clone(),
        )))
    };
    let outcome: Result<Vec<_>, String> = config
        .seeds
        .iter()
        .map(|seed| -> Result<_, String> {
            Ok((seed.clone(), detect(engine, seed, &fetch, true)?))
        })
        .collect();
    pool.close();
    outcome
}

fn pool_options(config: &CrawlConfig, options: &RunOptions) -> PoolOptions {
    PoolOptions {
        endpoints: options.endpoints.clone(),
        circuits_per_endpoint: config.circuits_per_endpoint,
        user_agents: options.user_agents.clone(),
        connect_timeout: secs(config.connect_timeout),
        read_timeout: secs(config.read_timeout),
        total_timeout: secs(config.total_timeout),
        direct: options.direct,
    }
}

/// A fetched page as a listing reader sees it.
fn page_of(url: &str, body: &str, result: &FetchResult, request: PageRequest) -> Page {
    Page::new(url, body)
        .with_status(result.status.unwrap_or(0))
        .with_content_type(&result.content_type)
        .with_headers(result.headers.clone())
        .with_request(request)
}

/// A duration from the config's seconds. Negative and NaN mean "now"; a budget past any
/// real run is capped rather than overflowing `Duration`, which would panic.
fn secs(value: f64) -> Duration {
    if value.is_nan() || value <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(value.min(1.0e9))
    }
}

/// The name a signal goes by in the stop reason and the logs.
fn signal_name(sig: i32) -> &'static str {
    match sig {
        2 => "SIGINT",
        15 => "SIGTERM",
        _ => "signal",
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A worker that panicked while holding a lock is logged and its job released; the data
    // it left behind is still the crawl's, so carry on rather than cascade.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Lets the watchers sleep until the run ends, and wakes them the moment it does.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn open(&self) {
        *lock(&self.open) = true;
        self.changed.notify_all();
    }

    /// Wait up to `timeout` for the gate to open. True if it did.
    fn wait(&self, timeout: Duration) -> bool {
        let guard = lock(&self.open);
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |open| !*open)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

/// The run's stop state: set once, by whichever of the budgets, the signals or the layer
/// control asks first. Every later request is ignored, as the reference's `_stop` ignores it.
struct Stop {
    frontier: Arc<Frontier>,
    reason: Mutex<Option<String>>,
}

impl Stop {
    fn stop(&self, reason: String) {
        {
            let mut current = lock(&self.reason);
            if current.is_some() {
                return;
            }
            *current = Some(reason.clone());
        }
        warn!("stopping crawl: {reason}");
        self.frontier.close();
    }

    fn stopping(&self) -> bool {
        lock(&self.reason).is_some()
    }

    fn reason(&self) -> Option<String> {
        lock(&self.reason).clone()
    }
}

/// Drives N workers over one frontier until a stop condition fires.
struct Crawler<'a> {
    config: &'a CrawlConfig,
    pool: Arc<CrawlPool>,
    frontier: Arc<Frontier>,
    fetcher: Fetcher,
    report: Arc<CrawlReport>,
    listing: ListingEngine,
    hosts: HostLimiter,
    stop: Arc<Stop>,
    /// Directories listed so far. Counted when read, so the layer switch can fire on exactly
    /// the Nth one.
    pages: AtomicUsize,
    /// Which endpoint last failed a given URL, so its retry is steered elsewhere. Keyed by URL
    /// because a retry is a different Job value.
    last_failed: Mutex<HashMap<String, String>>,
}

impl Crawler<'_> {
    /// Seed, spawn workers, wait, and write the report. Always writes a report.
    fn run(&self, interrupts: Option<&Interrupts>) -> Result<Value, String> {
        // Replayed before seeding, so a seed the previous window already listed is recognised
        // as seen rather than crawled again.
        let resumed = self.config.resume.as_deref().filter(|r| !r.is_empty());
        if let Some(dir) = resumed {
            let state = resume::load(dir)?;
            let (known, queued) = self.frontier.restore(&state)?;
            info!("{}", resume::describe(&state, dir));
            info!("frontier restored: {known} known, {queued} queued to crawl");
        }

        for seed in &self.config.seeds {
            // A forced profile addresses the seed the way it addresses everything else: an API
            // target would otherwise be asked for its root with a GET, answer a JavaScript shell,
            // and the crawl would end before it started.
            let request = match self.listing.forced() {
                Some(profile) => Some(seed_request(profile, seed)?),
                None => None,
            };
            if !self.frontier.add(seed, 0, None, request.as_ref())? {
                // On a resume this is the normal case, not a problem: the seed was listed in an
                // earlier window and is already accounted for.
                if resumed.is_some() {
                    debug!("seed already known from the resumed run: {seed}");
                } else {
                    warn!("seed rejected by the frontier: {seed}");
                }
            }
        }

        let circuits = self.pool.len();
        let workers = self
            .config
            .workers
            .filter(|w| *w > 0)
            .unwrap_or(circuits)
            .min(circuits)
            .max(1);
        info!(
            "crawl starting: {} seed(s), {workers} worker(s) over {circuits} circuit(s), \
             max_depth={}, order={}",
            self.config.seeds.len(),
            self.config
                .max_depth
                .map_or_else(|| "unlimited".to_string(), |d| d.to_string()),
            self.frontier.order()
        );

        // Ctrl-C and SIGTERM stop the crawl cleanly rather than killing it: a crawl that dies on
        // SIGINT still has its JSONL, but no stats.json, tree or urls.txt -- and those are the
        // files anyone opens first. Held only while the workers run, as the reference installs
        // its handlers only for the run, and registered before the first worker can fetch.
        let hold = interrupts.map(|register| {
            let stop = Arc::clone(&self.stop);
            register(Box::new(move |sig: i32| {
                stop.stop(format!("signal {}", signal_name(sig)))
            }))
        });
        let gate = Gate::default();
        let gate_ref = &gate;
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|index| {
                    thread::Builder::new()
                        .name(format!("crawl-worker-{index}"))
                        .spawn_scoped(scope, move || self.worker(index))
                        .expect("the OS refused a crawl worker thread")
                })
                .collect();
            thread::Builder::new()
                .name("crawl-progress".into())
                .spawn_scoped(scope, move || self.progress(gate_ref))
                .expect("the OS refused the progress thread");
            if let Some(budget) = self.config.time_budget.filter(|b| *b != 0.0) {
                thread::Builder::new()
                    .name("crawl-deadline".into())
                    .spawn_scoped(scope, move || self.deadline(gate_ref, budget))
                    .expect("the OS refused the deadline thread");
            }
            for handle in handles {
                if handle.join().is_err() {
                    error!("a crawl worker thread died outside its job; the run goes on");
                }
            }
            gate.open();
            drop(hold);
        });

        let reason = self.stop.reason().unwrap_or_else(|| "completed".into());
        self.report
            .finalize(
                self.frontier.layer_summary(),
                self.pool.stats(),
                self.config_record(),
                &reason,
            )
            .map_err(|e| e.to_string())
    }

    /// Pull jobs until the frontier says the crawl is over.
    fn worker(&self, index: usize) {
        while let Some(job) = self.frontier.get() {
            // A job must be released whatever happens to it, or the frontier waits forever for a
            // `complete` that never comes. An error the reference would raise is handled the same
            // way as a panic here.
            let (requeued, failed) = match catch_unwind(AssertUnwindSafe(|| self.process(&job))) {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(text)) => self.unhandled(index, &job, &text),
                Err(payload) => self.unhandled(
                    index,
                    &job,
                    &format!("panic: {}", panic_text(payload.as_ref())),
                ),
            };
            self.frontier.complete(&job, failed, requeued);
        }
        debug!("worker {index}: frontier drained, exiting");
    }

    /// What the reference's `except Exception` does: log it, record it as a final failure, and
    /// let the job go. `text` is `TypeName: message`, the reference's wording.
    fn unhandled(&self, index: usize, job: &Job, text: &str) -> (bool, bool) {
        error!("worker {index}: unhandled error on {}: {text}", job.url);
        let mut record = Map::new();
        record.insert("url".into(), json!(job.url));
        record.insert("error".into(), json!(text));
        self.report.record_failure(job, &record, true);
        (false, true)
    }

    // ------------------------------------------------------------ one directory

    /// Fetch, read and expand one directory. Returns (requeued, failed).
    fn process(&self, job: &Job) -> Result<(bool, bool), String> {
        let result = {
            let _place = self.hosts.enter(&job.url);
            let exclude = lock(&self.last_failed).get(&job.url).cloned();
            self.fetcher
                .fetch(job, exclude.as_deref())
                .map_err(|e| format!("PoolError: {e}"))?
        };

        self.report.count(|t| {
            t.requests += 1;
            t.bytes_fetched += result.nbytes;
        });
        let record = result.as_record();

        match result.verdict {
            Verdict::Ok => {
                self.forget(&job.url);
                let failed = self.expand(job, &result, &record)?;
                Ok((false, failed))
            }
            Verdict::Leaf => {
                self.forget(&job.url);
                // A leaf that could not be written is already recorded as given up on.
                let failed = !self.report.record_leaf(job, &record);
                Ok((false, failed))
            }
            Verdict::Drop => {
                self.report.record_failure(job, &record, true);
                Ok((false, true))
            }
            Verdict::Retry | Verdict::Rotate => Ok(self.retry(job, &result, &record)),
        }
    }

    /// Read a fetched page and turn each subdirectory into its own job. Every decision about
    /// *what the page says* belongs to the listing layer; what is left here is what the crawler
    /// does about it. Returns true when the job failed: its record could not be written, which
    /// the report has already counted as a final failure. Nothing the listing led to is queued
    /// then, as the reference's exception would have stopped it.
    fn expand(
        &self,
        job: &Job,
        result: &FetchResult,
        record: &Map<String, Value>,
    ) -> Result<bool, String> {
        let page = page_of(
            result.final_url.as_deref().unwrap_or(&job.url),
            result.body.as_deref().unwrap_or(""),
            result,
            job.fetch(),
        );
        // Before the read, so a page that turns out not to be a listing is still searchable by a
        // hunt: "the name we are looking for appeared on a page this crawl declined to expand" is
        // exactly the kind of thing worth knowing.
        self.report.record_page(
            &page.url,
            &page.body,
            Some(page.status),
            Some(&page.content_type),
            job.depth,
            job.parent.as_deref(),
        );
        let listing = self.listing.parse(&page, None)?;

        if !listing.is_index {
            // Not an open directory: a landing page, an app, a file served as HTML. Not expanding
            // it is what stops the crawl turning into a site crawl.
            info!(
                "[SKIP] not a directory index (confidence {:.2}, profile {}): {}",
                listing.confidence,
                listing.profile.as_deref().unwrap_or("None"),
                job.url
            );
            return Ok(!self.report.record_skipped(job, &listing, record));
        }

        if !self.report.record_listing(job, &listing, record) {
            return Ok(true);
        }
        let pages = self.pages.fetch_add(1, Ordering::SeqCst) + 1;

        // The budget is checked before the children are queued. The reference queues them and
        // stops in one uninterrupted step, so no other worker can take one first; here other
        // threads are running, and a child queued before the stop can be taken in the gap. The
        // children are still queued (a resumed run finds them), just never handed out.
        self.check_page_budget();
        self.enqueue(job, &listing)?;
        self.check_layer_switch(pages)?;
        Ok(false)
    }

    fn enqueue(&self, job: &Job, listing: &Listing) -> Result<(), String> {
        if listing.expandable {
            for entry in &listing.directories {
                self.frontier.add(
                    &entry.url,
                    job.depth + 1,
                    Some(&job.url),
                    Some(&entry.listing_request()),
                )?;
            }
        }
        // Another page of *this* directory, not a level below it: queued at the same depth, or a
        // manager with forty pages would grow a tree forty levels deep.
        for following in &listing.more {
            self.frontier.add(
                &following.url,
                job.depth,
                job.parent.as_deref(),
                Some(following),
            )?;
        }
        Ok(())
    }

    fn retry(&self, job: &Job, result: &FetchResult, record: &Map<String, Value>) -> (bool, bool) {
        let mut budget = self.config.retries;
        if let Some(cap) = result.retry_budget {
            budget = budget.min(cap);
        }
        if let Some(endpoint) = &result.endpoint {
            lock(&self.last_failed).insert(job.url.clone(), endpoint.clone());
        }
        if result.verdict == Verdict::Rotate {
            self.report.count(|t| t.rotations += 1);
        }

        if job.attempt + 1 >= budget {
            self.report.record_failure(job, record, true);
            self.forget(&job.url);
            return (false, true);
        }

        self.report.record_failure(job, record, false);
        self.report.count(|t| t.retries += 1);
        let delay = backoff_delay(job.attempt, result.retry_after);
        warn!(
            "[RETRY] {} (attempt {}/{budget}, {}) in {delay:.1}s: {}",
            job.url,
            job.attempt + 1,
            result.verdict.value(),
            result.error.as_deref().unwrap_or("None")
        );
        self.frontier.requeue(job, secs(delay));
        (true, false)
    }

    fn forget(&self, url: &str) {
        lock(&self.last_failed).remove(url);
    }

    // ------------------------------------------------------------ flow control

    /// Stop cleanly once --max-pages directories have been listed.
    fn check_page_budget(&self) {
        let listed = self.pages.load(Ordering::SeqCst);
        if let Some(max) = self.config.max_pages.filter(|m| *m > 0) {
            if listed >= max && !self.stop.stopping() {
                self.stop.stop(format!("max_pages ({max}) reached"));
            }
        }
    }

    /// Flip traversal order once --switch-after directories have been listed. The use for this is
    /// a wide, shallow root: sweep breadth-first until the shape of the tree is known, then dive
    /// depth-first so that whole branches are finished (and written out) instead of every branch
    /// being left half-done.
    fn check_layer_switch(&self, pages: usize) -> Result<(), String> {
        let Some(after) = self.config.switch_after.filter(|n| *n > 0) else {
            return Ok(());
        };
        if pages != after {
            return Ok(());
        }
        let target = if self.frontier.order() == ORDER_BFS {
            ORDER_DFS
        } else {
            ORDER_BFS
        };
        self.frontier.set_order(target)
    }

    /// Stop the crawl when --time-budget expires, unless the workers finish first.
    fn deadline(&self, gate: &Gate, budget: f64) {
        if !gate.wait(secs(budget)) {
            self.stop
                .stop(format!("time budget ({budget:.0}s) expired"));
        }
    }

    /// Periodic progress and per-endpoint balance. The balance line is the one number that says
    /// whether multi-Tor concurrency is actually working: if one endpoint's count is far ahead of
    /// the others, lanes are not being spread and the extra daemons are decoration.
    fn progress(&self, gate: &Gate) {
        loop {
            if gate.wait(STATS_INTERVAL) {
                return;
            }
            let queued = self
                .frontier
                .pending()
                .saturating_sub(self.frontier.in_flight());
            let totals: Totals = self.report.totals();
            let in_flight = self.frontier.in_flight();
            let seen = self.frontier.seen();
            let balance = self.pool.balance_line();
            info!(
                "progress: {} dir(s), {} file(s), {queued} queued, {in_flight} in flight, {seen} \
                 seen | {balance}",
                totals.directories, totals.files
            );
            // The same facts to anyone attached to the stream, so a consumer can tell a crawl
            // that is finding nothing from a crawl that has stopped moving.
            self.report.emit(
                EVENT_PROGRESS,
                &json!({
                    "directories": totals.directories,
                    "files": totals.files,
                    "failures": totals.failures,
                    "queued": queued,
                    "in_flight": in_flight,
                    "seen": seen,
                    "bytes_fetched": totals.bytes_fetched,
                    "endpoints": balance,
                    "at": now(),
                }),
            );
        }
    }

    /// The knobs this run used, echoed into stats.json so it can be reproduced.
    fn config_record(&self) -> Value {
        let circuits = self.pool.len();
        json!({
            "max_depth": self.config.max_depth,
            "order": self.frontier.order(),
            "workers": self.config.workers.filter(|w| *w > 0).unwrap_or(circuits),
            "circuits": circuits,
            "per_host": self.config.per_host,
            "retries": self.config.retries,
            "max_pages": self.config.max_pages,
            "time_budget": self.config.time_budget,
            "allow_offsite": self.config.allow_offsite,
            "include": self.config.include.as_ref().map(|r| r.as_str()),
            "exclude": self.config.exclude.as_ref().map(|r| r.as_str()),
            "profile": self.config.profile,
            "templates": self.config.templates,
            "resumed_from": self.config.resume,
        })
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}
