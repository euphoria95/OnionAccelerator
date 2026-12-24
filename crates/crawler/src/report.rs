//! The artefacts a crawl leaves behind: crawler/report.py. The bytes on disk are the
//! contract: either program must be able to read, and resume, what the other wrote.
//!
//! Output is append-only JSONL, flushed per line as it is written, so a run killed at hour
//! three still has everything it found. A record goes to disk first and then to the sink, and
//! the sink gets the same value that was written. Each record's line is written under the
//! report's lock in one `write_all`, so lines from different workers never interleave.
//!
//! Failures writing to disk follow the reference's worker handling, which is the nearest sane
//! behaviour: the error is logged, the job is recorded as a failure (abandoned, when final),
//! and the crawl goes on. A record that cannot be written is never dropped without a log line.

use crate::config::{
    DIRS_FILE, FAILED_FILE, FRONTIER_FILE, LISTING_FILE, STATS_FILE, TREE_FILE, URLS_FILE,
};
use crate::frontier::Journal;
use crate::job::{Job, Sink};
use crate::listing::{Entry, Listing};
use crate::pyval::py_str;
use crate::urlnorm::{dedup_key, host_of, path_segments};
use log::{debug, error, info, warn};
use pycompat::normpath;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

// The event kinds this module publishes. They are plain strings: tests/test_stream_contract
// -- and eventstream's KINDS table -- fail if these drift.
pub const EVENT_DIR: &str = "crawl.dir";
pub const EVENT_FILE: &str = "crawl.file";
pub const EVENT_SKIP: &str = "crawl.skip";
pub const EVENT_FAIL: &str = "crawl.fail";
pub const EVENT_PAGE: &str = "crawl.page";
pub const EVENT_PROGRESS: &str = "crawl.progress";

/// Run-level counters, mirrored into stats.json in this order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Totals {
    pub directories: u64,
    pub files: u64,
    /// Fetched and read, and not a directory listing.
    pub skipped: u64,
    /// Sum of the sizes the *listings* advertised. Signed: the reference adds whatever a
    /// listing says, and a JSON listing can say -1 for "unknown".
    pub bytes_seen: i64,
    /// What the crawler actually pulled over Tor.
    pub bytes_fetched: u64,
    pub requests: u64,
    pub retries: u64,
    pub rotations: u64,
    pub failures: u64,
    /// Directories that exhausted their retry budget and were never listed. Each is a whole
    /// subtree missing from the manifest, which is why it is counted apart from `failures`
    /// and why it decides whether a drained frontier may call itself complete.
    pub abandoned: u64,
}

pub struct ReportOptions {
    pub out_dir: String,
    pub job_id: String,
    pub seeds: Vec<String>,
    pub sink: Option<Sink>,
    pub stream_bodies: bool,
    pub stream_body_bytes: usize,
}

/// Streams crawl output into `out_dir`, then renders the summaries. Shared by reference
/// between the workers; every method takes `&self`.
pub struct CrawlReport {
    out_dir: String,
    job_id: String,
    seeds: Vec<String>,
    /// Epoch seconds at construction.
    started: f64,
    sink: Option<Sink>,
    stream_bodies: bool,
    stream_body_bytes: usize,
    state: Mutex<State>,
    /// Held across one record's line and its sink event, so the stream lists records in the order
    /// the files do. Apart from `state`, which the sink may take while the record is published.
    publish: Mutex<()>,
}

struct State {
    files: Files,
    totals: Totals,
    /// File URLs deduplicated by identity; the value is the spelling to fetch. The frontier
    /// only queues directories, but one file can be linked from two of them.
    file_urls: HashMap<String, String>,
    tree: Children,
    sink_failures: u64,
}

struct Files {
    listing: File,
    dirs: File,
    failed: File,
    frontier: File,
}

#[derive(Clone, Copy)]
enum Which {
    Listing,
    Dirs,
    Failed,
    Frontier,
}

impl Files {
    fn get(&mut self, which: Which) -> &mut File {
        match which {
            Which::Listing => &mut self.listing,
            Which::Dirs => &mut self.dirs,
            Which::Failed => &mut self.failed,
            Which::Frontier => &mut self.frontier,
        }
    }
}

/// The rendered tree: each node's children in insertion order, as the reference's dicts keep
/// them. Rendering sorts them, stably, so insertion order still breaks ties.
#[derive(Default)]
struct Children {
    items: Vec<(String, Node)>,
    index: HashMap<String, usize>,
}

struct Node {
    is_dir: bool,
    size: Option<i64>,
    mtime: Option<String>,
    children: Children,
}

impl Node {
    fn new() -> Node {
        Node {
            is_dir: true,
            size: None,
            mtime: None,
            children: Children::default(),
        }
    }
}

impl Children {
    /// `setdefault(name, new directory node)`.
    fn entry(&mut self, name: &str) -> &mut Node {
        let at = match self.index.get(name) {
            Some(&i) => i,
            None => {
                self.items.push((name.to_string(), Node::new()));
                let i = self.items.len() - 1;
                self.index.insert(name.to_string(), i);
                i
            }
        };
        &mut self.items[at].1
    }
}

impl CrawlReport {
    /// Create the directory and open the four append-only files.
    pub fn open(options: ReportOptions) -> io::Result<CrawlReport> {
        let started = now_epoch();
        let dir = Path::new(&options.out_dir);
        std::fs::create_dir_all(dir)?;
        let files = Files {
            listing: open_append(dir, LISTING_FILE)?,
            dirs: open_append(dir, DIRS_FILE)?,
            failed: open_append(dir, FAILED_FILE)?,
            frontier: open_append(dir, FRONTIER_FILE)?,
        };
        info!("crawl output: {}", absolute(dir));
        Ok(CrawlReport {
            out_dir: options.out_dir,
            job_id: options.job_id,
            seeds: options.seeds,
            started,
            sink: options.sink,
            stream_bodies: options.stream_bodies,
            stream_body_bytes: options.stream_body_bytes,
            publish: Mutex::new(()),
            state: Mutex::new(State {
                files,
                totals: Totals::default(),
                file_urls: HashMap::new(),
                tree: Children::default(),
                sink_failures: 0,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn totals(&self) -> Totals {
        self.lock().totals.clone()
    }

    /// Change the counters the orchestrator owns (requests, bytes_fetched, retries, rotations).
    pub fn count(&self, change: impl FnOnce(&mut Totals)) {
        change(&mut self.lock().totals);
    }

    /// One successfully parsed directory, plus every file it contained. `record` is
    /// `FetchResult::as_record`.
    ///
    /// False when it could not be written. The job then stands recorded as given up on, and the
    /// caller must not queue what the listing led to: a resume will read this directory again.
    #[must_use]
    pub fn record_listing(
        &self,
        job: &Job,
        listing: &Listing,
        record: &Map<String, Value>,
    ) -> bool {
        if let Err(e) = self.try_listing(job, listing, record) {
            self.job_failed(job, &e);
            return false;
        }
        info!(
            "[DIR ] depth={} {} dir(s) {} file(s) {}",
            job.depth,
            listing.directories.len(),
            listing.files.len(),
            job.url
        );
        true
    }

    fn try_listing(
        &self,
        job: &Job,
        listing: &Listing,
        result: &Map<String, Value>,
    ) -> io::Result<()> {
        self.lock().totals.directories += 1;
        let endpoint = result.get("endpoint").cloned().unwrap_or(Value::Null);
        let mut record = result.clone();
        put(&mut record, listing_fields(job, listing, true));
        self.write(Which::Dirs, EVENT_DIR, &Value::Object(record))?;
        self.journal_done(&job.url)?;
        self.add_to_tree(&job.url, true, None, None);
        for entry in &listing.files {
            self.file_record(
                entry,
                Some(&job.url),
                job.depth + 1,
                endpoint.clone(),
                Value::Null,
                Value::Null,
            )?;
        }
        Ok(())
    }

    /// A page that was fetched and read but is not a directory listing.
    ///
    /// Kept out of the file manifest, which is the point: the URL was queued because a listing
    /// put it in its *directory* column, and answering with HTML does not make it a file.
    /// Recording it as one would put a directory into urls.txt. It goes into dirs.jsonl with the
    /// score that disqualified it, so "why was this not crawled" is answered on disk.
    ///
    /// False when it could not be written, as for `record_listing`.
    #[must_use]
    pub fn record_skipped(
        &self,
        job: &Job,
        listing: &Listing,
        record: &Map<String, Value>,
    ) -> bool {
        if let Err(e) = self.try_skipped(job, listing, record) {
            self.job_failed(job, &e);
            return false;
        }
        true
    }

    fn try_skipped(
        &self,
        job: &Job,
        listing: &Listing,
        result: &Map<String, Value>,
    ) -> io::Result<()> {
        self.lock().totals.skipped += 1;
        let mut record = result.clone();
        put(&mut record, listing_fields(job, listing, false));
        self.write(Which::Dirs, EVENT_SKIP, &Value::Object(record))?;
        self.journal_done(&job.url)?;
        self.add_to_tree(&job.url, true, None, None);
        Ok(())
    }

    /// A URL queued as a directory that turned out to be a file. Happens when a listing
    /// strips its trailing slashes: the server answered with a file. Not the same as a page
    /// that parsed but did not look like a listing; see `record_skipped`.
    ///
    /// False when it could not be written, as for `record_listing`.
    #[must_use]
    pub fn record_leaf(&self, job: &Job, record: &Map<String, Value>) -> bool {
        if let Err(e) = self.try_leaf(job, record) {
            self.job_failed(job, &e);
            return false;
        }
        true
    }

    fn try_leaf(&self, job: &Job, result: &Map<String, Value>) -> io::Result<()> {
        let url = match result.get("final_url") {
            Some(v) if crate::pyval::truthy(v) => py_str(v),
            _ => job.url.clone(),
        };
        let name = path_segments(&job.url)
            .pop()
            .unwrap_or_else(|| "/".to_string());
        let entry = Entry {
            url,
            name,
            is_dir: false,
            size_bytes: result
                .get("bytes")
                .filter(|v| crate::pyval::truthy(v))
                .and_then(Value::as_i64),
            mtime_text: None,
            request: None,
            download_url: None,
        };
        self.file_record(
            &entry,
            job.parent.as_deref(),
            job.depth,
            result.get("endpoint").cloned().unwrap_or(Value::Null),
            result.get("status").cloned().unwrap_or(Value::Null),
            result.get("content_type").cloned().unwrap_or(Value::Null),
        )?;
        self.journal_done(&job.url)
    }

    /// A failed attempt. `is_final` marks the one that exhausted the retry budget.
    pub fn record_failure(&self, job: &Job, result: &Map<String, Value>, is_final: bool) {
        self.lock().totals.failures += 1;
        let mut record = result.clone();
        put(
            &mut record,
            vec![
                ("depth", json!(job.depth)),
                ("parent", opt_str(job.parent.as_deref())),
                ("attempts", json!(job.attempt + 1)),
                ("final", json!(is_final)),
                ("at", json!(now())),
            ],
        );
        if let Err(e) = self.write(Which::Failed, EVENT_FAIL, &Value::Object(record.clone())) {
            error!(
                "[WRITE] could not write a failure record for {}: {e}; record: {}",
                job.url,
                crate::pyval::py_repr_value(&Value::Object(record.clone()))
            );
        }
        if is_final {
            self.lock().totals.abandoned += 1;
            let error = record
                .get("error")
                .map_or_else(|| "None".to_string(), py_str);
            error!(
                "[FAIL] gave up on {} after {} attempt(s): {error}",
                job.url,
                job.attempt + 1
            );
        }
    }

    /// A discovered file. Ignored if it was already recorded. `endpoint`, `status` and
    /// `content_type` are what the fetch that found it saw, or None.
    pub fn record_file(
        &self,
        entry: &Entry,
        parent: Option<&str>,
        depth: usize,
        endpoint: Option<&str>,
        status: Option<u16>,
        content_type: Option<&str>,
    ) {
        let result = self.file_record(
            entry,
            parent,
            depth,
            opt_str(endpoint),
            status.map_or(Value::Null, Value::from),
            opt_str(content_type),
        );
        if let Err(e) = result {
            error!("[WRITE] could not record file {}: {e}", entry.url);
        }
    }

    fn file_record(
        &self,
        entry: &Entry,
        parent: Option<&str>,
        depth: usize,
        endpoint: Value,
        status: Value,
        content_type: Value,
    ) -> io::Result<()> {
        let key = dedup_key(&entry.url);
        // What urls.txt lists is what --download fetches. Where a target browses at one URL and
        // serves bytes at another, the identity stays the browse URL and only this spelling
        // differs. An empty download_url means none, as in Python's `or`.
        let fetch = entry
            .download_url
            .as_deref()
            .filter(|d| !d.is_empty())
            .unwrap_or(entry.url.as_str())
            .to_string();
        {
            let mut st = self.lock();
            if st.file_urls.contains_key(&key) {
                return Ok(());
            }
            st.file_urls.insert(key, fetch);
            st.totals.files += 1;
            if let Some(size) = entry.size_bytes.filter(|s| *s != 0) {
                st.totals.bytes_seen = st.totals.bytes_seen.saturating_add(size);
            }
        }
        let path = format!("/{}", path_segments(&entry.url).join("/"));
        let record = json!({
            "url": entry.url,
            "host": host_of(&entry.url),
            "path": path,
            "name": entry.name,
            "size_bytes": entry.size_bytes,
            "mtime_text": entry.mtime_text,
            "download_url": entry.download_url,
            "depth": depth,
            "parent": opt_str(parent),
            "http_status": status,
            "content_type": content_type,
            "endpoint": endpoint,
            "discovered_at": now(),
        });
        self.write(Which::Listing, EVENT_FILE, &record)?;
        self.add_to_tree(
            &entry.url,
            false,
            entry.size_bytes,
            entry.mtime_text.as_deref(),
        );
        Ok(())
    }

    /// Publish a fetched page's text. Does nothing unless --stream-bodies is on. Never written
    /// to disk: the artefacts are a manifest, and a copy of every listing's markup is neither
    /// evidence anyone asked for nor something to leave lying around.
    pub fn record_page(
        &self,
        url: &str,
        body: &str,
        status: Option<u16>,
        content_type: Option<&str>,
        depth: usize,
        parent: Option<&str>,
    ) {
        if !self.stream_bodies || self.sink.is_none() {
            return;
        }
        // Counted in bytes, because that is what the flag promises and what crosses the socket.
        // Cutting the str would cap characters, and Cyrillic or CJK names are 2 to 4 bytes each.
        let raw = body.as_bytes();
        let cap = self.stream_body_bytes;
        let kept = &raw[..raw.len().min(cap)];
        let clipped = match std::str::from_utf8(kept) {
            Ok(text) => text,
            // A cut inside a character: keep the whole characters before it, as decode("ignore")
            // does for a clean cut.
            Err(e) => std::str::from_utf8(&kept[..e.valid_up_to()]).unwrap_or(""),
        };
        self.emit(
            EVENT_PAGE,
            &json!({
                "url": url,
                "host": host_of(url),
                "status": status.map_or(Value::Null, Value::from),
                "content_type": opt_str(content_type),
                "depth": depth,
                "parent": opt_str(parent),
                "bytes": raw.len(),
                "truncated": raw.len() > cap,
                "body": clipped,
                "at": now(),
            }),
        );
    }

    /// Publish one event, if anyone is listening.
    ///
    /// A sink must not block. It is called without the report's lock held, so it may read
    /// `totals()`. A sink that fails -- an Err, or a panic, which is caught here -- costs the run
    /// a log line, not the run. The sink is not dropped after a failure: one bad record must
    /// not take the stream dark for the rest of the crawl. Only the first failure is logged at
    /// WARNING; the rest go to DEBUG.
    pub fn emit(&self, kind: &str, data: &Value) {
        let Some(sink) = &self.sink else {
            return;
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(kind, data)));
        let failure = match outcome {
            Ok(Ok(())) => return,
            Ok(Err(reason)) => reason,
            Err(payload) => format!("panic: {}", panic_text(payload.as_ref())),
        };
        let count = {
            let mut st = self.lock();
            st.sink_failures += 1;
            st.sink_failures
        };
        if count == 1 {
            warn!(
                "event sink failed on {kind} ({failure}); the crawl continues and keeps publishing"
            );
        } else {
            debug!("event sink failed on {kind} ({failure})");
        }
    }

    /// Write stats.json, tree.txt and urls.txt. Returns the stats it wrote.
    pub fn finalize(
        &self,
        layers: Value,
        endpoints: Vec<Value>,
        config: Value,
        stopped_because: &str,
    ) -> io::Result<Value> {
        let elapsed = now_epoch() - self.started;
        let totals = self.totals();
        // A frontier can drain two ways: every directory listed, or the rest given up on. Both
        // leave nothing queued, so only the first earns "completed"; the second is "incomplete".
        // Reasons other than draining (a budget, a signal) already say what they were.
        let stopped = if stopped_because == "completed" && totals.abandoned > 0 {
            "incomplete"
        } else {
            stopped_because
        };
        let stats = json!({
            "job_id": self.job_id,
            "seeds": self.seeds,
            "started_at": iso_stamp(self.started),
            "finished_at": iso_stamp(now_epoch()),
            "elapsed_s": py_round(elapsed, 1),
            "stopped_because": stopped,
            "totals": totals_value(&totals),
            "layers": layers,
            "endpoints": endpoints,
            "config": config,
        });
        let dir = Path::new(&self.out_dir);
        write_whole(
            dir,
            STATS_FILE,
            &(rvtree::pyjson::pretty_unicode(&stats) + "\n"),
        )?;

        let mut urls = String::new();
        for url in self.file_urls() {
            urls.push_str(&url);
            urls.push('\n');
        }
        write_whole(dir, URLS_FILE, &urls)?;

        let mut tree = String::new();
        for line in self.render_tree() {
            tree.push_str(&line);
            tree.push('\n');
        }
        write_whole(dir, TREE_FILE, &tree)?;

        info!(
            "crawl finished ({stopped}): {} directories, {} files, {} advertised, {} fetched, {elapsed:.1}s{}",
            totals.directories,
            totals.files,
            human_size_signed(Some(totals.bytes_seen)),
            human_size(Some(totals.bytes_fetched)),
            if totals.abandoned > 0 {
                format!(
                    " -- {} subtree(s) abandoned, see {FAILED_FILE}",
                    totals.abandoned
                )
            } else {
                String::new()
            }
        );
        Ok(stats)
    }

    /// The discovered files, sorted as the reference sorts them: what `--download` is handed.
    pub fn file_urls(&self) -> Vec<String> {
        let mut urls: Vec<String> = self.lock().file_urls.values().cloned().collect();
        urls.sort();
        urls
    }

    pub fn render_tree(&self) -> Vec<String> {
        let st = self.lock();
        let mut hosts: Vec<&(String, Node)> = st.tree.items.iter().collect();
        hosts.sort_by(|a, b| a.0.cmp(&b.0));
        let mut lines = Vec::new();
        for (host, node) in hosts {
            lines.push(host.clone());
            render_children(&node.children, "", &mut lines);
            lines.push(String::new());
        }
        lines
    }

    // ------------------------------------------------------------ internals

    /// Record a write error against the job that was being recorded, as the reference's worker
    /// does: a failure, abandoned, logged. Nothing else is recorded for the job.
    fn job_failed(&self, job: &Job, err: &io::Error) {
        error!("[WRITE] could not record {}: {err}", job.url);
        let mut record = Map::new();
        record.insert("url".into(), json!(job.url));
        record.insert("error".into(), json!(format!("OSError: {}", os_text(err))));
        self.record_failure(job, &record, true);
    }

    /// Write one record to `which`, then publish it. Disk first: if the two ever disagree about
    /// whether a record exists, the file is the one an investigation is defended on.
    fn write(&self, which: Which, kind: &str, record: &Value) -> io::Result<()> {
        // The reference writes a record and publishes it in one step on one thread. Here the two
        // must not interleave with another worker's, or the stream would list records in another
        // order from the files.
        let _publishing = self
            .publish
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.write_line(which, record)?;
        self.emit(kind, record);
        Ok(())
    }

    fn write_line(&self, which: Which, record: &Value) -> io::Result<()> {
        let mut line = rvtree::pyjson::dumps_unicode(record);
        line.push('\n');
        let mut st = self.lock();
        let file = st.files.get(which);
        file.write_all(line.as_bytes())?;
        file.flush()
    }

    fn journal_done(&self, url: &str) -> io::Result<()> {
        self.write_line(Which::Frontier, &json!({"k": "done", "url": url}))
    }

    fn add_to_tree(&self, url: &str, is_dir: bool, size: Option<i64>, mtime: Option<&str>) {
        let mut st = self.lock();
        let mut node = st.tree.entry(&host_of(url));
        for segment in path_segments(url) {
            node = node.children.entry(&segment);
        }
        node.is_dir = is_dir;
        if size.is_some() {
            node.size = size;
        }
        if let Some(mtime) = mtime.filter(|m| !m.is_empty()) {
            node.mtime = Some(mtime.to_string());
        }
    }
}

impl Journal for CrawlReport {
    /// Journal a directory the frontier accepted. Called with the frontier's lock held. A write
    /// error cannot be returned through the trait, so it is logged: the record is then missing
    /// from the journal, and a resumed run would redo that directory rather than skip it.
    fn record_admitted(&self, url: &str, depth: usize, parent: Option<&str>, request: &Value) {
        let record = json!({
            "k": "add",
            "url": url,
            "depth": depth,
            "parent": opt_str(parent),
            "request": request,
        });
        if let Err(e) = self.write_line(Which::Frontier, &record) {
            error!("[WRITE] could not journal {url} to {FRONTIER_FILE}: {e}");
        }
    }

    /// Journal a directory nothing should fetch again. A give-up is deliberately not settled:
    /// it stays pending so a resumed run retries the subtrees the last one abandoned.
    fn record_done(&self, url: &str) {
        if let Err(e) = self.journal_done(url) {
            error!("[WRITE] could not journal {url} as done to {FRONTIER_FILE}: {e}");
        }
    }
}

/// The fields a directory record adds to the one `FetchResult` gave, in the reference's order.
fn listing_fields(job: &Job, listing: &Listing, is_index: bool) -> Vec<(&'static str, Value)> {
    vec![
        ("depth", json!(job.depth)),
        ("parent", opt_str(job.parent.as_deref())),
        ("attempts", json!(job.attempt + 1)),
        ("n_dirs", json!(listing.directories.len())),
        ("n_files", json!(listing.files.len())),
        ("is_index", json!(is_index)),
        ("confidence", json!(py_round(listing.confidence, 2))),
        ("profile", opt_str(listing.profile.as_deref())),
        ("server", opt_str(listing.generator.as_deref())),
        ("title", opt_str(listing.title.as_deref())),
        ("discovered_at", json!(now())),
    ]
}

/// Python's `dict.update`: an existing key keeps its place and takes the new value.
fn put(record: &mut Map<String, Value>, fields: Vec<(&str, Value)>) {
    for (key, value) in fields {
        record.insert(key.to_string(), value);
    }
}

fn totals_value(t: &Totals) -> Value {
    json!({
        "directories": t.directories,
        "files": t.files,
        "skipped": t.skipped,
        "bytes_seen": t.bytes_seen,
        "bytes_fetched": t.bytes_fetched,
        "requests": t.requests,
        "retries": t.retries,
        "rotations": t.rotations,
        "failures": t.failures,
        "abandoned": t.abandoned,
    })
}

fn render_children(children: &Children, prefix: &str, out: &mut Vec<String>) {
    let mut names: Vec<&(String, Node)> = children.items.iter().collect();
    // Directories first, then by lower-cased name. Stable, so case-only ties keep insertion order.
    names.sort_by(|a, b| (!a.1.is_dir, py_lower(&a.0)).cmp(&(!b.1.is_dir, py_lower(&b.0))));
    let last_at = names.len().saturating_sub(1);
    for (i, pair) in names.iter().enumerate() {
        let (name, child) = (&pair.0, &pair.1);
        let last = i == last_at;
        let branch = if last { "`-- " } else { "|-- " };
        let mut label = name.clone();
        if child.is_dir {
            label.push('/');
        } else if let Some(size) = child.size {
            label = format!("{label}  ({})", human_size_signed(Some(size)));
        }
        out.push(format!("{prefix}{branch}{label}"));
        if !child.children.items.is_empty() {
            let next = format!("{prefix}{}", if last { "    " } else { "|   " });
            render_children(&child.children, &next, out);
        }
    }
}

/// Python's `str.lower()`, which applies the final-sigma rule as Rust's does.
fn py_lower(s: &str) -> String {
    s.to_lowercase()
}

/// `None` for an absent value, else the string.
fn opt_str(s: Option<&str>) -> Value {
    s.map_or(Value::Null, Value::from)
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "unknown".to_string()
}

/// `OSError` text as Python spells it: "[Errno 28] No space left on device".
fn os_text(err: &io::Error) -> String {
    let full = err.to_string();
    let strerror = match full.find(" (os error") {
        Some(at) => full[..at].to_string(),
        None => full,
    };
    match err.raw_os_error() {
        Some(code) => format!("[Errno {code}] {strerror}"),
        None => strerror,
    }
}

fn open_append(dir: &Path, name: &str) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
}

/// Replace a whole summary file, as Python's "w" mode does.
fn write_whole(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    let mut file = File::create(dir.join(name))?;
    file.write_all(text.as_bytes())?;
    file.flush()
}

/// `os.path.abspath`: joined onto the working directory and normalised, nothing resolved.
fn absolute(path: &Path) -> String {
    let joined: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    normpath(&joined.display().to_string())
}

/// Python's `round(x, ndigits)`: the exact binary value rounded half to even, then read back
/// as the nearest double. Rust's fixed-precision formatting rounds the same way.
pub fn py_round(x: f64, ndigits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.ndigits$}").parse().unwrap_or(x)
}

/// Bytes as a human-readable string. "-" for unknown, "0 B" for zero, as the listing convention.
pub fn human_size(nbytes: Option<u64>) -> String {
    size_text(nbytes.map(i128::from))
}

/// `human_size` for a value that may be negative, as a listing can advertise one.
pub fn human_size_signed(nbytes: Option<i64>) -> String {
    size_text(nbytes.map(i128::from))
}

fn size_text(nbytes: Option<i128>) -> String {
    let n = match nbytes {
        None => return "-".to_string(),
        Some(0) => return "0 B".to_string(),
        Some(n) => n,
    };
    let mut value = n as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024.0 || unit == "PiB" {
            return if unit == "B" {
                format!("{} B", value as i64)
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!("the last unit always returns")
}

/// The stamp every record of a run carries: `2026-12-23T10:00:00Z`.
pub fn now() -> String {
    iso_stamp(now_epoch())
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))`. gmtime floors a fractional epoch.
pub fn iso_stamp(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86_400);
    let of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

/// Days since 1970-01-01 to (year, month, day) in the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}
