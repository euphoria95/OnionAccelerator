//! The download engine: pieces, a journal beside the file, and lanes that steal work.
//!
//! One engine behind `--mode multi` and `--mode partial`; `oacore/engine.py` is the
//! reference, and the files it leaves on disk are the same, so a transfer begun by one can be
//! finished by the other.
//!
//! - **Pieces.** Every sized file is cut into fixed pieces. Lanes pull the next one from a
//!   shared queue, so a fast lane simply does more of them.
//! - **One file.** `<name>.oa-part` is preallocated and each piece is written at its offset.
//!   There is no merge pass, and a lane holds at most one piece in memory.
//! - **Journal.** `<name>.oa-state` is append-only JSON lines: a job header, then one record
//!   per finished piece. A line is one write, so a SIGKILL can tear at most the last one,
//!   which the reader drops.
//! - **Resume.** A rerun re-hashes the pieces the journal claims and fetches only the rest.
//! - **Validators.** The probe's ETag / Last-Modified go out as `If-Range` on every piece. A
//!   200 to a ranged request, a changed validator or a changed total restarts the file once,
//!   then fails it.
//! - **Slow lanes.** A piece far below the median lane for a whole window is cancelled and
//!   requeued, and its lane moves to a new circuit.
//! - **Endgame.** A late piece among the last few is raced on a second lane.
//! - **Dead lanes.** A request that never reached the site is not charged to the piece: the
//!   daemon is parked and another asked. Only when every daemon has been refused, for
//!   `outage_grace` on end, is the site called unreachable.
//!
//! A file of unknown size, or one that fits in a single piece, is one sequential GET with
//! nothing to resume, and a failure leaves nothing behind.

use crate::config::{DEFAULT_RETRIES, TRANSFER_TIMEOUT};
use crate::download::check_answer;
use crate::net::{self, explain_error};
use crate::sizeprobe::{probe_remote_size_ex, SizeProbe, Validators};
use log::{error, info, warn};
use rand::seq::SliceRandom;
use rvtree::pyjson;
use rvtree::transport::http::{tls_config, Circuit, RequestError, Response};
use rvtree::transport::lanes::{Endpoint, LanePool};
use rvtree::transport::{gate, parse_endpoint, validate_content_range, Verify};
use rvtree::util::now_iso;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

// The stream contract: kinds published here, each with `data` equal to a record written to
// disk: the journal line for start/piece/fail, the custody file for done.
pub const EVENT_DOWNLOAD_START: &str = "download.start";
pub const EVENT_DOWNLOAD_PIECE: &str = "download.piece";
pub const EVENT_DOWNLOAD_DONE: &str = "download.done";
pub const EVENT_DOWNLOAD_FAIL: &str = "download.fail";

pub const DEFAULT_PIECE_SIZE: u64 = 4 * 1024 * 1024;
/// Small enough that a cancelled attempt notices quickly even on a slow lane.
const READ_SIZE: usize = 16 * 1024;
const HASH_BLOCK: usize = 1024 * 1024;
/// How long to wait for a lane: before looking up again to see whether the job is over, and
/// before concluding that something is wedged.
const LANE_POLL: Duration = Duration::from_secs(5);
const LANE_WAIT: Duration = Duration::from_secs(600);
const TICK: Duration = Duration::from_millis(200);

/// Inclusive (start, end) ranges covering [0, size) once; the last may be short.
pub fn plan_pieces(size: u64, piece_size: u64) -> Vec<(u64, u64)> {
    (0..size.div_ceil(piece_size))
        .map(|i| {
            let start = i * piece_size;
            (start, start.saturating_add(piece_size).min(size) - 1)
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub piece_size: u64,
    /// Attempts per piece before the job gives up.
    pub retries: usize,
    /// (connect, read)
    pub timeout: (Duration, Duration),
    /// Discard any journal and start over.
    pub fresh: bool,
    /// Race a late piece among the last N on a second lane; 0 = never.
    pub endgame_pieces: usize,
    /// "Late": running this many times the median finished piece...
    pub race_factor: f64,
    /// ...and never earlier than this many seconds.
    pub race_floor: f64,
    /// Seconds a piece must be slow before it is cancelled.
    pub slow_window: f64,
    /// "Far below": under this fraction of the median; 0 = off.
    pub slow_ratio: f64,
    /// Lanes that must have a rate before there is a median.
    pub slow_min_lanes: usize,
    /// Per piece, so a uniformly bad path cannot thrash.
    pub slow_max_cancels: usize,
    /// Seconds every lane must be refused before giving up.
    pub outage_grace: f64,
    /// After a piece gives up, seconds the ones in flight may take to finish.
    pub drain_grace: f64,
    pub verify: Verify,
    pub file_mode: u32,
}

impl Default for EngineConfig {
    fn default() -> EngineConfig {
        EngineConfig {
            piece_size: DEFAULT_PIECE_SIZE,
            retries: DEFAULT_RETRIES,
            timeout: TRANSFER_TIMEOUT,
            fresh: false,
            endgame_pieces: 3,
            race_factor: 2.0,
            race_floor: 1.0,
            slow_window: 20.0,
            slow_ratio: 0.1,
            slow_min_lanes: 4,
            slow_max_cancels: 2,
            outage_grace: 60.0,
            drain_grace: 10.0,
            verify: Verify::Off,
            file_mode: 0o644,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DownloadResult {
    pub url: String,
    pub path: PathBuf,
    pub ok: bool,
    pub reason: Option<String>,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub pieces_total: usize,
    pub pieces_done: usize,
    pub pieces_resumed: usize,
    pub pieces_by_lane: BTreeMap<usize, usize>,
    pub restarts: usize,
    pub rotations: usize,
    pub slow_cancelled: usize,
    pub raced: usize,
    pub custody: Option<Value>,
}

/// Told every event as it happens, after its record is on disk.
pub type Sink = Arc<dyn Fn(&str, &Value) + Send + Sync>;
/// Told bytes gained, and bytes lost again when an attempt is thrown away.
pub type Progress = Arc<dyn Fn(i64) + Send + Sync>;

/// The source is not the one this transfer started with.
#[derive(Clone, Debug)]
struct Stale {
    /// A plain 200 with the same validators: a server without ranges, not a changed file.
    status200: bool,
    detail: String,
}

enum Fault {
    Stale(Stale),
    Cancelled,
    /// No answer at all: the daemon is gone, or its circuit never reached the site.
    Unreachable(String),
    Other(String),
}

/// What ends a job outside the piece machinery.
enum JobError {
    Stale(Stale),
    Other(String),
}

impl From<std::io::Error> for JobError {
    fn from(e: std::io::Error) -> JobError {
        JobError::Other(e.to_string())
    }
}

impl From<rvtree::Error> for JobError {
    fn from(e: rvtree::Error) -> JobError {
        JobError::Other(e.to_string())
    }
}

/// Who has been refused since the last sign of life, and for how long.
///
/// One daemon that is refused is a dead daemon. All of them refused, once, is a site that is
/// restarting. All of them refused for a whole grace period is a site that is gone, and that
/// is the only one of the three worth ending a job for.
#[derive(Clone, Default)]
struct Refusals {
    since: Option<Instant>,
    count: usize,
    addresses: HashSet<String>,
}

impl Refusals {
    fn add(&mut self, address: &str) {
        if self.addresses.is_empty() {
            self.since = Some(Instant::now());
        }
        self.count += 1;
        self.addresses.insert(address.to_string());
    }

    fn clear(&mut self) {
        self.count = 0;
        self.addresses.clear();
    }

    fn conclusive(&self, everyone: &HashSet<String>, cfg: &EngineConfig) -> bool {
        self.count >= cfg.retries
            && self.addresses.is_superset(everyone)
            && self
                .since
                .is_some_and(|t| t.elapsed().as_secs_f64() >= cfg.outage_grace)
    }
}

fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    match v.len() {
        0 => 0.0,
        n if n % 2 == 1 => v[n / 2],
        n => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `urlsplit(url).netloc`
fn netloc(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

// ----------------------------------------------------------------------- journal

/// Every intact record in `path`; an unreadable line (a torn write) is dropped.
pub fn read_journal(path: &Path) -> Vec<Value> {
    fs::read(path)
        .unwrap_or_default()
        .split(|b| *b == b'\n' || *b == b'\r')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(Value::is_object)
        .collect()
}

fn journal_line(record: &Value) -> Vec<u8> {
    let mut line = pyjson::compact(record).into_bytes();
    line.push(b'\n');
    line
}

struct Journal {
    file: File,
}

impl Journal {
    /// Replace the journal atomically, then keep it open for appending.
    fn rewrite<'a>(
        path: &Path,
        mode: u32,
        records: impl Iterator<Item = &'a Value>,
    ) -> std::io::Result<Journal> {
        let tmp = with_suffix(path, ".tmp");
        let mut text = Vec::new();
        records.for_each(|r| text.extend(journal_line(r)));
        fs::write(&tmp, text)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)?;
        Ok(Journal {
            file: OpenOptions::new().append(true).open(path)?,
        })
    }

    /// One write: the record is in the kernel's hands before anyone is told about it.
    fn append(&mut self, record: &Value) -> std::io::Result<()> {
        self.file.write_all(&journal_line(record))
    }
}

/// SHA-256 of a range of the file, or `None` if the file ends before the range does.
fn hash_range(file: &mut File, start: u64, end: u64) -> std::io::Result<Option<String>> {
    let mut digest = Sha256::new();
    file.seek(SeekFrom::Start(start))?;
    let mut left = end - start + 1;
    let mut block = vec![0u8; HASH_BLOCK];
    while left > 0 {
        let n = file.read(&mut block[..left.min(HASH_BLOCK as u64) as usize])?;
        if n == 0 {
            return Ok(None);
        }
        digest.update(&block[..n]);
        left -= n as u64;
    }
    Ok(Some(hex(digest)))
}

fn hex(digest: Sha256) -> String {
    digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ----------------------------------------------------------------------- the downloader

#[derive(Default)]
struct Shared {
    /// By host.
    outages: HashMap<String, Refusals>,
    workers_out: usize,
    attempts: Vec<Arc<Attempt>>,
    /// Bytes per second of each lane's most recent finished piece.
    rates: HashMap<usize, f64>,
    monitoring: bool,
    /// One lock per local file being written.
    names: HashMap<PathBuf, Arc<Mutex<()>>>,
}

/// What every job of one [`Downloader`] shares. Behind an `Arc` because an abandoned attempt
/// may still sit in a read after the job that started it is over.
struct Core {
    cfg: EngineConfig,
    sink: Option<Sink>,
    job_id: Option<String>,
    progress: Option<Progress>,
    pool: LanePool,
    addresses: HashSet<String>,
    worker_budget: usize,
    shared: Mutex<Shared>,
    closing: AtomicBool,
}

/// A set of lanes and the machinery to move files over them.
///
/// `endpoints` are `host:port` SOCKS5 specs; `None` is a direct connection, which only the
/// engine's own tests use. Each endpoint gets `circuits_per_endpoint` lanes, each with its own
/// SOCKS credential (so its own Tor circuit) and its own User-Agent, pinned for the lane's
/// whole life: one lane is one identity as far as the far end can tell, and changing the
/// header between attempts is a fingerprint, not a defence.
pub struct Downloader {
    core: Arc<Core>,
    pub lane_user_agents: Vec<String>,
}

pub struct Options {
    pub circuits_per_endpoint: usize,
    pub user_agents: Vec<String>,
    pub config: EngineConfig,
    pub sink: Option<Sink>,
    pub job_id: Option<String>,
    pub progress: Option<Progress>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            circuits_per_endpoint: 1,
            user_agents: Vec::new(),
            config: EngineConfig::default(),
            sink: None,
            job_id: None,
            progress: None,
        }
    }
}

impl Downloader {
    pub fn new(endpoints: &[Option<String>], options: Options) -> rvtree::Result<Downloader> {
        let direct = [None];
        let specs = if endpoints.is_empty() {
            &direct[..]
        } else {
            endpoints
        };
        let per = options.circuits_per_endpoint.max(1);
        let n_lanes = specs.len() * per;
        let pool = if options.user_agents.is_empty() {
            vec!["Mozilla/5.0".to_string()]
        } else {
            options.user_agents
        };
        // Distinct where the list allows it: two lanes that look alike are one fingerprint.
        let agents: Vec<String> = if pool.len() >= n_lanes {
            pool.choose_multiple(&mut rand::thread_rng(), n_lanes)
                .cloned()
                .collect()
        } else {
            (0..n_lanes).map(|i| pool[i % pool.len()].clone()).collect()
        };
        let mut endpoints = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            let proxy_url = parse_endpoint(spec.as_deref())?;
            endpoints.push(Endpoint {
                address: proxy_url.clone().unwrap_or_else(|| format!("direct#{i}")),
                proxy_url,
                user_agent: agents[i].clone(),
            });
        }
        let addresses = endpoints.iter().map(|e| e.address.clone()).collect();
        let cfg = options.config;
        let pool = LanePool::over(
            endpoints,
            per,
            |lane| agents[lane].clone(),
            cfg.timeout,
            &tls_config(&cfg.verify)?,
        )?;
        Ok(Downloader {
            core: Arc::new(Core {
                cfg,
                sink: options.sink,
                job_id: options.job_id,
                progress: options.progress,
                pool,
                addresses,
                // A job asks for as many workers as it has pieces to run and the lanes
                // arbitrate between them, but the total is capped so that forty big files
                // in flight cannot mean a thousand threads.
                worker_budget: (3 * n_lanes).max(8),
                shared: Mutex::new(Shared::default()),
                closing: AtomicBool::new(false),
            }),
            lane_user_agents: agents,
        })
    }

    pub fn lanes(&self) -> usize {
        self.core.pool.len()
    }

    /// The circuit each lane is on now, for tests and diagnostics.
    pub fn circuits(&self) -> Vec<Arc<Circuit>> {
        (0..self.lanes())
            .map(|lane| self.core.pool.circuit(lane))
            .collect()
    }

    pub fn download(&self, url: &str, out_path: &Path) -> DownloadResult {
        self.core.start_monitor();
        self.core.transfer(url, out_path)
    }

    /// Files in parallel over the shared lanes, `file_workers` of them in flight at once.
    /// Results come back in the order of `items`.
    pub fn download_many(
        &self,
        items: &[(String, PathBuf)],
        file_workers: usize,
    ) -> Vec<DownloadResult> {
        self.core.start_monitor();
        let next = AtomicU64::new(0);
        let results: Vec<Mutex<Option<DownloadResult>>> =
            items.iter().map(|_| Mutex::new(None)).collect();
        std::thread::scope(|s| {
            for _ in 0..file_workers.min(items.len()).max(1) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                    let Some((url, out)) = items.get(i) else {
                        return;
                    };
                    *lock(&results[i]) = Some(self.core.transfer(url, out));
                });
            }
        });
        results
            .into_iter()
            .map(|r| r.into_inner().unwrap_or_else(|e| e.into_inner()))
            .map(|r| r.expect("every item was run"))
            .collect()
    }
}

impl Drop for Downloader {
    fn drop(&mut self) {
        self.core.closing.store(true, Ordering::Relaxed);
    }
}

impl Core {
    /// Publish to the stream sink. A sink must not break a download.
    fn emit(&self, kind: &str, data: &Value) {
        if let Some(sink) = &self.sink {
            let told = std::panic::AssertUnwindSafe(|| sink(kind, data));
            if std::panic::catch_unwind(told).is_err() {
                warn!("the event sink failed on {kind}");
            }
        }
    }

    fn note_progress(&self, n: i64) {
        if let (Some(progress), true) = (&self.progress, n != 0) {
            progress(n);
        }
    }

    /// The site answered somebody, whatever it said: it is not down.
    fn heard_from(&self, url: &str) {
        if let Some(outage) = lock(&self.shared).outages.get_mut(netloc(url)) {
            outage.clear();
        }
    }

    /// One file from start to end, alone on its local name.
    ///
    /// Two URLs can map onto one name (the run warns about it), and only one file survives.
    /// Side by side they would write into one part file and one journal, and what survived
    /// could be a mix of both, vouched for by a custody record. So they take turns.
    fn transfer(self: &Arc<Core>, url: &str, out: &Path) -> DownloadResult {
        let name = lock(&self.shared)
            .names
            .entry(out.to_path_buf())
            .or_default()
            .clone();
        let _turn = lock(&name);
        Job::new(self, url, out).run()
    }

    /// Record a lane that got no answer. True once that means the site is gone.
    ///
    /// Kept per host and shared by every file on it, so a list of a thousand URLs on a dead
    /// site waits out the grace once and not a thousand times.
    fn refused(&self, url: &str, address: &str) -> bool {
        let mut shared = lock(&self.shared);
        let outage = shared.outages.entry(netloc(url).to_string()).or_default();
        outage.add(address);
        outage.conclusive(&self.addresses, &self.cfg)
    }

    /// A lane for the next try, away from the ones that already failed this piece.
    fn next_lane(
        &self,
        refused: &HashSet<String>,
        last: Option<&str>,
        wait: Duration,
    ) -> rvtree::Result<usize> {
        let mut avoid: HashSet<&str> = refused.iter().map(String::as_str).collect();
        avoid.extend(last);
        if self.addresses.iter().all(|a| avoid.contains(a.as_str())) {
            // They have all had a turn: start another round.
            avoid = last.into_iter().collect();
        }
        let avoid: Vec<String> = avoid.into_iter().map(String::from).collect();
        self.pool.acquire_within(&avoid, wait, true)
    }

    /// Size and validators of `url`, from the first lane that gets through.
    ///
    /// A probe that settles for one dead lane costs far more than itself: with no size there
    /// are no pieces, so the whole file would go down a single circuit with nothing to resume
    /// it from.
    fn probe(&self, url: &str) -> Result<(SizeProbe, Validators), JobError> {
        let mut refusals = Refusals::default();
        loop {
            let lane = self.next_lane(&refusals.addresses, None, LANE_WAIT)?;
            let (probe, validators) = self.probe_on(lane, url);
            if !probe.refused {
                self.pool.mark_alive(lane);
                self.pool.release(lane);
                self.heard_from(url);
                return Ok((probe, validators));
            }
            self.pool.mark_dead(lane);
            self.pool.rotate(lane);
            self.pool.release(lane);
            let address = self.pool.address(lane);
            refusals.add(address);
            let why = probe.error.unwrap_or_default();
            warn!("No answer about {url} on lane {lane}: {why}; asking another lane");
            if self.refused(url, address) {
                return Err(JobError::Other(format!(
                    "no lane could reach the site; last error: {why}"
                )));
            }
        }
    }

    /// The size probe through the lane's own credentialed proxy, so that it rides the circuit
    /// and wears the User-Agent the pieces will.
    fn probe_on(&self, lane: usize, url: &str) -> (SizeProbe, Validators) {
        let circuit = self.pool.circuit(lane);
        let spec = circuit
            .isolated_proxy
            .as_deref()
            .and_then(|p| p.split_once("://"))
            .map(|(_, rest)| rest);
        probe_remote_size_ex(url, spec, Some(&circuit.user_agent), TRANSFER_TIMEOUT)
    }

    /// GET on one lane, telling "no answer" apart from every other way to fail.
    fn open(
        &self,
        circuit: &Circuit,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<Response, Fault> {
        match gate::get(circuit, url, headers, None) {
            Ok((response, _)) => {
                self.heard_from(url);
                Ok(response)
            }
            Err(gate::GetError::Request(RequestError::Connect(m))) => {
                Err(Fault::Unreachable(explain_error(&m)))
            }
            Err(gate::GetError::Request(e)) => Err(Fault::Other(explain_error(e.message()))),
            Err(gate::GetError::Gate(e)) => Err(Fault::Other(explain_error(&e.to_string()))),
        }
    }

    /// Workers a job may start: what it wants, within the budget, and never fewer than one.
    fn reserve_workers(&self, want: usize) -> usize {
        let mut shared = lock(&self.shared);
        let granted = want
            .min(self.worker_budget.saturating_sub(shared.workers_out))
            .max(1);
        shared.workers_out += granted;
        granted
    }

    fn release_workers(&self, n: usize) {
        lock(&self.shared).workers_out -= n;
    }

    // -- the slow-lane watchdog ----------------------------------------------------

    fn start_monitor(self: &Arc<Core>) {
        if self.cfg.slow_ratio <= 0.0 {
            return;
        }
        let mut shared = lock(&self.shared);
        if !shared.monitoring {
            shared.monitoring = true;
            let core = self.clone();
            let _ = std::thread::Builder::new()
                .name("oa-slow-lanes".into())
                .spawn(move || core.monitor());
        }
    }

    /// Cancel an attempt that has run far below the median lane for a whole window.
    ///
    /// The median is over each lane's most recent finished piece, so a farm that is slow
    /// everywhere has a low median too and cancels nothing: the rule is "worse than your
    /// peers", not "slow".
    fn monitor(&self) {
        let cfg = &self.cfg;
        let tick = Duration::from_secs_f64((cfg.slow_window / 4.0).clamp(0.05, 0.5));
        loop {
            std::thread::sleep(tick);
            if self.closing.load(Ordering::Relaxed) {
                return;
            }
            let now = Instant::now();
            let (attempts, rates) = {
                let shared = lock(&self.shared);
                let rates: Vec<f64> = shared.rates.values().copied().collect();
                (shared.attempts.clone(), rates)
            };
            let since = |t: Instant| now.saturating_duration_since(t).as_secs_f64();
            for a in &attempts {
                let mut samples = lock(&a.samples);
                samples.push_back((now, a.bytes.load(Ordering::Relaxed)));
                while samples.len() > 2 && since(samples[1].0) >= cfg.slow_window {
                    samples.pop_front();
                }
            }
            let usual = median(&rates);
            if rates.len() < cfg.slow_min_lanes || usual <= 0.0 {
                continue;
            }
            for a in attempts {
                if a.abort.load(Ordering::Relaxed) {
                    continue;
                }
                let (t0, b0) = lock(&a.samples)[0];
                let span = since(t0);
                if since(a.started) < cfg.slow_window || span < cfg.slow_window * 0.9 {
                    continue;
                }
                let got = a.bytes.load(Ordering::Relaxed) - b0;
                if got as f64 / span < usual * cfg.slow_ratio {
                    a.transfer.cancel_slow(&a);
                }
            }
        }
    }
}

// ----------------------------------------------------------------------- one file

struct Job<'a> {
    core: &'a Arc<Core>,
    url: &'a str,
    out: &'a Path,
    part: PathBuf,
    journal_path: PathBuf,
    custody_path: PathBuf,
    result: DownloadResult,
    started_at: String,
}

impl<'a> Job<'a> {
    fn new(core: &'a Arc<Core>, url: &'a str, out: &'a Path) -> Job<'a> {
        Job {
            core,
            url,
            out,
            part: with_suffix(out, ".oa-part"),
            journal_path: with_suffix(out, ".oa-state"),
            custody_path: with_suffix(out, ".oa.json"),
            result: DownloadResult {
                url: url.to_string(),
                path: out.to_path_buf(),
                ..DownloadResult::default()
            },
            started_at: now_iso(),
        }
    }

    // -- driver ---------------------------------------------------------------

    fn run(mut self) -> DownloadResult {
        let url = self.url;
        let mut sequential_only = false;
        let outcome = loop {
            let attempt = fs::create_dir_all(parent_of(self.out))
                .map_err(JobError::from)
                .and_then(|()| {
                    if sequential_only {
                        self.sequential(None, &Validators::default())
                    } else {
                        self.sized()
                    }
                });
            let stale = match attempt {
                Err(JobError::Stale(stale)) => stale,
                other => break other,
            };
            self.discard();
            if self.result.restarts >= 1 {
                if stale.status200 {
                    // Same validators, still a 200: this is a server without ranges, not a
                    // file that changed. Fetch it whole.
                    sequential_only = true;
                    warn!("{url}: the server does not honour ranges; fetching it in one piece.");
                    continue;
                }
                let why = format!(
                    "the source changed again while downloading ({})",
                    stale.detail
                );
                self.fail(&why, None, None);
                break Ok(());
            }
            self.result.restarts += 1;
            warn!(
                "{url}: the source changed under the transfer ({}); starting the file over once.",
                stale.detail
            );
        };
        if let Err(JobError::Other(why)) = outcome {
            // One bad file must not end the run.
            let why = explain_error(&why);
            error!("[ERR] {url}: {why}");
            let journal = OpenOptions::new().append(true).open(&self.journal_path);
            let mut journal = journal.ok().map(|file| Journal { file });
            self.fail(&why, None, journal.as_mut());
        }
        self.result
    }

    fn discard(&self) {
        for path in [
            &self.journal_path,
            &with_suffix(&self.journal_path, ".tmp"),
            &self.part,
        ] {
            let _ = fs::remove_file(path);
        }
    }

    /// Record a failure: in the journal too, when there is one to resume from.
    fn fail(&mut self, reason: &str, piece: Option<usize>, journal: Option<&mut Journal>) {
        let r = &mut self.result;
        r.ok = false;
        r.reason = Some(reason.to_string());
        let record = json!({
            "kind": "fail", "job_id": self.core.job_id, "url": self.url, "reason": reason,
            "piece": piece, "pieces_done": r.pieces_done, "pieces_total": r.pieces_total,
            "at": now_iso(),
        });
        if let Some(journal) = journal {
            let _ = journal.append(&record);
        }
        self.core.emit(EVENT_DOWNLOAD_FAIL, &record);
        error!("[FAIL] {}: {reason}", self.url);
    }

    // -- sized: pieces, journal, lanes -----------------------------------------

    fn sized(&mut self) -> Result<(), JobError> {
        let (core, url) = (self.core, self.url);
        let cfg = &core.cfg;
        let (probe, validators) = core.probe(url)?;
        let Some(size) = probe.size else {
            warn!("Could not determine the size of {url}; fetching it in one piece.");
            return self.sequential(None, &validators);
        };
        let plan = plan_pieces(size, cfg.piece_size);
        if plan.len() == 1 {
            return self.sequential(Some(size), &validators);
        }

        let loaded = self.load(size, &plan, &validators)?;
        let resumed = loaded.is_some();
        let (done, started_at) = loaded.unwrap_or_else(|| {
            self.discard();
            (BTreeMap::new(), self.started_at.clone())
        });
        let header = json!({
            "kind": "job", "job_id": core.job_id, "url": url,
            "path": self.out.to_string_lossy(), "size": size, "piece_size": cfg.piece_size,
            "pieces": plan.len(), "etag": validators.etag,
            "last_modified": validators.last_modified, "started_at": started_at,
            "resumed_pieces": done.len(),
        });
        let records = std::iter::once(&header).chain(done.values());
        let journal = Journal::rewrite(&self.journal_path, cfg.file_mode, records)?;

        let file = if resumed {
            OpenOptions::new().read(true).write(true).open(&self.part)?
        } else {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .mode(cfg.file_mode)
                .open(&self.part)?;
            file.set_len(size)?;
            file
        };
        let r = &mut self.result;
        r.size = Some(size);
        r.pieces_total = plan.len();
        r.pieces_resumed = done.len();
        r.pieces_done = done.len();
        core.emit(EVENT_DOWNLOAD_START, &header);
        info!(
            "[ENGINE] {url} => {size} bytes in {} piece(s) of {}{}",
            plan.len(),
            cfg.piece_size,
            if done.is_empty() {
                String::new()
            } else {
                format!(", {} already finished", done.len())
            }
        );
        let have: u64 = done.keys().map(|i| plan[*i].1 - plan[*i].0 + 1).sum();
        core.note_progress(have as i64);

        let transfer = Transfer::new(core, url, size, &plan, &done, file, journal, &validators);
        let how = transfer.run();
        let (mut journal, failure, stale, lane_pieces) = {
            let mut st = transfer.lock();
            r.pieces_done = st.done_count;
            r.pieces_by_lane = st.lane_pieces.clone();
            r.raced += st.raced;
            r.rotations += st.rotations;
            r.slow_cancelled += st.slow_cancelled;
            (
                st.journal.take(),
                st.failure.take(),
                st.stale.take(),
                st.lane_pieces.clone(),
            )
        };
        match how {
            Halt::Stale => Err(JobError::Stale(stale.expect("halted on a stale source"))),
            Halt::Failed => {
                let (reason, piece) = failure.expect("a failure has a reason");
                self.fail(&reason, piece, journal.as_mut());
                Ok(())
            }
            Halt::Done => {
                let lanes = lane_pieces
                    .iter()
                    .map(|(lane, n)| self.lane_record(*lane, *n))
                    .collect();
                self.finish(
                    &transfer.file,
                    size,
                    &validators,
                    &started_at,
                    lanes,
                    plan.len(),
                )
            }
        }
    }

    fn lane_record(&self, lane: usize, pieces: usize) -> Value {
        json!({"lane": lane, "endpoint": self.core.pool.address(lane), "pieces": pieces})
    }

    /// Pieces a previous run finished and that still hash right, and when it began; or `None`
    /// to start over.
    #[allow(clippy::type_complexity)]
    fn load(
        &self,
        size: u64,
        plan: &[(u64, u64)],
        validators: &Validators,
    ) -> Result<Option<(BTreeMap<usize, Value>, String)>, JobError> {
        let (cfg, url) = (&self.core.cfg, self.url);
        if cfg.fresh {
            return Ok(None);
        }
        let records = read_journal(&self.journal_path);
        let Some(header) = records.iter().find(|r| r["kind"] == "job") else {
            return Ok(None);
        };
        let whole = fs::metadata(&self.part).is_ok_and(|m| m.is_file() && m.len() == size);
        if header["url"] != url
            || header["size"] != size
            || header["piece_size"] != cfg.piece_size
            || !whole
        {
            return Ok(None);
        }
        let text = |key: &str| header[key].as_str().filter(|s| !s.is_empty());
        let differs = |then: Option<&str>, now: &Option<String>| match (then, now) {
            (Some(then), Some(now)) => then != now,
            _ => false,
        };
        if differs(text("etag"), &validators.etag) {
            info!("{url}: the ETag changed since the last run; starting over.");
            return Ok(None);
        }
        if text("etag").is_none() && differs(text("last_modified"), &validators.last_modified) {
            info!("{url}: Last-Modified changed since the last run; starting over.");
            return Ok(None);
        }
        let mut claimed = BTreeMap::new();
        for rec in &records {
            if rec["kind"] == "piece" && rec["status"] == "done" {
                if let Some(i) = rec["i"].as_u64().filter(|i| *i < plan.len() as u64) {
                    claimed.insert(i as usize, rec.clone());
                }
            }
        }
        let claims = claimed.len();
        let mut file = File::open(&self.part)?;
        let mut verified = BTreeMap::new();
        for (i, rec) in claimed {
            let (start, end) = plan[i];
            if hash_range(&mut file, start, end)?.is_some_and(|sha| rec["sha256"] == sha) {
                verified.insert(i, rec);
            }
        }
        if verified.len() != claims {
            warn!(
                "{url}: {} finished piece(s) no longer match their hash; fetching them again.",
                claims - verified.len()
            );
        }
        let started_at = text("started_at").unwrap_or(&self.started_at).to_string();
        Ok(Some((verified, started_at)))
    }

    fn finish(
        &mut self,
        file: &File,
        size: u64,
        validators: &Validators,
        started_at: &str,
        lanes: Vec<Value>,
        pieces: usize,
    ) -> Result<(), JobError> {
        // The whole-file hash is a separate pass on purpose: the pieces were hashed as they
        // arrived, but this is the one that reads what is actually on disk.
        let mut digest = Sha256::new();
        let mut block = vec![0u8; HASH_BLOCK];
        let mut at = 0u64;
        loop {
            match file.read_at(&mut block, at)? {
                0 => break,
                n => {
                    digest.update(&block[..n]);
                    at += n as u64;
                }
            }
        }
        file.sync_all()?;
        let piece_size = Some(self.core.cfg.piece_size);
        let record = self.custody(
            size,
            hex(digest),
            validators,
            started_at,
            lanes,
            pieces,
            piece_size,
        );
        self.write_custody(&record)?;
        fs::rename(&self.part, self.out)?;
        let _ = fs::remove_file(&self.journal_path);
        info!(
            "[OK] {} -> {} ({size} bytes, {pieces} pieces)",
            self.url,
            self.out.display()
        );
        self.complete(record);
        Ok(())
    }

    fn complete(&mut self, record: Value) {
        let r = &mut self.result;
        r.ok = true;
        r.size = record["size"].as_u64();
        r.sha256 = record["sha256"].as_str().map(String::from);
        self.core.emit(EVENT_DOWNLOAD_DONE, &record);
        r.custody = Some(record);
    }

    #[allow(clippy::too_many_arguments)]
    fn custody(
        &self,
        size: u64,
        sha256: String,
        validators: &Validators,
        started_at: &str,
        lanes: Vec<Value>,
        pieces: usize,
        piece_size: Option<u64>,
    ) -> Value {
        json!({
            "kind": "custody", "job_id": self.core.job_id, "url": self.url,
            "path": self.out.to_string_lossy(), "size": size, "sha256": sha256,
            "etag": validators.etag, "last_modified": validators.last_modified,
            "piece_size": piece_size, "pieces": pieces,
            "resumed_pieces": self.result.pieces_resumed, "restarts": self.result.restarts,
            "lanes": lanes, "started_at": started_at, "finished_at": now_iso(),
        })
    }

    fn write_custody(&self, record: &Value) -> std::io::Result<()> {
        let tmp = with_suffix(&self.custody_path, ".tmp");
        fs::write(&tmp, pyjson::pretty(record) + "\n")?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(self.core.cfg.file_mode))?;
        fs::rename(&tmp, &self.custody_path)
    }

    // -- sequential: no size, or one piece -----------------------------------------

    fn sequential(&mut self, size: Option<u64>, validators: &Validators) -> Result<(), JobError> {
        let (core, url) = (self.core, self.url);
        let cfg = &core.cfg;
        self.result.size = size;
        self.result.pieces_total = 1;
        let header = json!({
            "kind": "job", "job_id": core.job_id, "url": url, "path": self.out.to_string_lossy(),
            "size": size, "piece_size": null, "pieces": 1, "etag": validators.etag,
            "last_modified": validators.last_modified, "started_at": self.started_at,
            "resumed_pieces": 0,
        });
        core.emit(EVENT_DOWNLOAD_START, &header);
        let mut last: Option<String> = None;
        let mut reason = "no attempt was made".to_string();
        let (mut failures, mut refusals, mut gone) = (0, Refusals::default(), false);
        while failures < cfg.retries && !gone {
            let lane = core.next_lane(&refusals.addresses, last.as_deref(), LANE_WAIT)?;
            let mut got = 0u64;
            let outcome = self.whole_body(lane, &mut got, validators);
            let fault = match outcome {
                Ok(record) => {
                    core.pool.mark_alive(lane);
                    core.pool.release(lane);
                    self.result.pieces_done = 1;
                    self.result.pieces_by_lane = BTreeMap::from([(lane, 1)]);
                    let out = self.out.display();
                    info!("[OK] {url} -> {out} ({got} bytes, one piece)");
                    self.complete(record);
                    return Ok(());
                }
                Err(fault) => fault,
            };
            let unreachable = matches!(fault, Fault::Unreachable(_));
            reason = match fault {
                Fault::Unreachable(m) | Fault::Other(m) => m,
                Fault::Stale(s) => s.detail,
                Fault::Cancelled => "cancelled".into(),
            };
            error!("[ERR] Download failed for {url} on lane {lane}: {reason}");
            core.note_progress(-(got as i64));
            core.pool.mark_dead(lane);
            core.pool.rotate(lane);
            core.pool.release(lane);
            self.result.rotations += 1;
            let address = core.pool.address(lane).to_string();
            if unreachable {
                refusals.add(&address);
                gone = core.refused(url, &address) || refusals.conclusive(&core.addresses, cfg);
            } else {
                failures += 1;
            }
            last = Some(address);
            if failures < cfg.retries && !gone {
                warn!(
                    "Retrying {url} on a different lane ({failures} of {} attempts used)",
                    cfg.retries
                );
            }
        }
        self.fail(&reason, None, None);
        Ok(())
    }

    /// The whole file on one lane, staged beside the target and moved into place complete.
    fn whole_body(
        &self,
        lane: usize,
        got: &mut u64,
        validators: &Validators,
    ) -> Result<Value, Fault> {
        let (core, url) = (self.core, self.url);
        let io = |e: std::io::Error| Fault::Other(e.to_string());
        let response = core.open(&core.pool.circuit(lane), url, &[])?;
        check_answer(url, response.status, response.header("content-type"))
            .map_err(Fault::Other)?;
        let mut body = body_of(response).map_err(io)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".oa-")
            .suffix(".part")
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(parent_of(self.out))
            .map_err(io)?;
        let mode = fs::Permissions::from_mode(core.cfg.file_mode);
        fs::set_permissions(tmp.path(), mode).map_err(io)?;
        let mut digest = Sha256::new();
        let mut buf = vec![0u8; READ_SIZE];
        loop {
            let n = read_some(&mut body, &mut buf).map_err(io)?;
            if n == 0 {
                break;
            }
            tmp.write_all(&buf[..n]).map_err(io)?;
            digest.update(&buf[..n]);
            *got += n as u64;
            core.note_progress(n as i64);
        }
        tmp.as_file().sync_all().map_err(io)?;
        let record = self.custody(
            *got,
            hex(digest),
            validators,
            &self.started_at,
            vec![self.lane_record(lane, 1)],
            1,
            None,
        );
        self.write_custody(&record).map_err(io)?;
        tmp.persist(self.out).map_err(|e| io(e.error))?;
        Ok(record)
    }
}

/// A response's body with its content coding undone, as `iter_content` hands it over.
fn body_of(response: Response) -> std::io::Result<Box<dyn Read + Send>> {
    struct Body(Response);
    impl Read for Body {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read_chunk(buf)
        }
    }
    let coding = response
        .header("content-encoding")
        .unwrap_or("")
        .to_string();
    net::decoded(Box::new(Body(response)), &coding)
}

fn read_some(body: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match body.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

// ----------------------------------------------------------------------- one run of a sized file

#[derive(Clone, Copy, PartialEq, Debug)]
enum Halt {
    Done,
    Failed,
    Stale,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Pending,
    Active,
    Done,
}

struct Piece {
    start: u64,
    end: u64,
    state: State,
    failures: usize,
    fetches: usize,
    cancels: usize,
    /// Attempts running right now.
    owners: Vec<Arc<Attempt>>,
    /// Workers that picked it and are waiting for a lane.
    reserved: usize,
    last_address: Option<String>,
    /// Lanes that never got through with this one.
    refusals: Refusals,
}

struct Attempt {
    transfer: Arc<Transfer>,
    piece: usize,
    lane: usize,
    started: Instant,
    abort: AtomicBool,
    /// Aborted for being slow, rather than for having lost or for the job being over.
    slow: AtomicBool,
    bytes: AtomicU64,
    samples: Mutex<VecDeque<(Instant, u64)>>,
}

struct Progressing {
    pieces: Vec<Piece>,
    pending: VecDeque<usize>,
    done_count: usize,
    journal: Option<Journal>,
    halt: Option<Halt>,
    /// Set once a piece gave up: take nothing new, and let the rest land until then.
    drain_until: Option<Instant>,
    failure: Option<(String, Option<usize>)>,
    stale: Option<Stale>,
    /// Seconds each finished piece took, for "late".
    durations: Vec<f64>,
    lane_pieces: BTreeMap<usize, usize>,
    live: Vec<Arc<Attempt>>,
    raced: usize,
    rotations: usize,
    slow_cancelled: usize,
}

impl Progressing {
    fn over(&self) -> bool {
        self.halt.is_some() || self.drain_until.is_some()
    }
}

/// The workers, the queue and the commit rule for one sized file.
///
/// Everything that decides what happens to a piece (who takes it, whether it is done, whether
/// the job is over) happens under `state`; the network and the hashing do not.
struct Transfer {
    core: Arc<Core>,
    url: String,
    size: u64,
    file: File,
    etag: Option<String>,
    last_modified: Option<String>,
    if_range: Option<String>,
    state: Mutex<Progressing>,
    cv: Condvar,
}

impl Transfer {
    #[allow(clippy::too_many_arguments)]
    fn new(
        core: &Arc<Core>,
        url: &str,
        size: u64,
        plan: &[(u64, u64)],
        done: &BTreeMap<usize, Value>,
        file: File,
        journal: Journal,
        validators: &Validators,
    ) -> Arc<Transfer> {
        let pieces: Vec<Piece> = plan
            .iter()
            .enumerate()
            .map(|(i, (start, end))| Piece {
                start: *start,
                end: *end,
                state: if done.contains_key(&i) {
                    State::Done
                } else {
                    State::Pending
                },
                failures: 0,
                fetches: 0,
                cancels: 0,
                owners: Vec::new(),
                reserved: 0,
                last_address: None,
                refusals: Refusals::default(),
            })
            .collect();
        let pending = (0..pieces.len())
            .filter(|i| !done.contains_key(i))
            .collect();
        // A weak ETag cannot be an If-Range validator (RFC 9110 13.1.5); Last-Modified can.
        let strong = validators.etag.clone().filter(|e| !e.starts_with("W/"));
        let if_range = strong.or_else(|| validators.last_modified.clone());
        if if_range.is_none() {
            warn!(
                "{url}: the server gave no ETag or Last-Modified, so a change of the file \
                 mid-transfer can only be noticed by its size."
            );
        }
        Arc::new(Transfer {
            core: core.clone(),
            url: url.to_string(),
            size,
            file,
            etag: validators.etag.clone(),
            last_modified: validators.last_modified.clone(),
            if_range,
            state: Mutex::new(Progressing {
                pieces,
                pending,
                done_count: done.len(),
                journal: Some(journal),
                halt: None,
                drain_until: None,
                failure: None,
                stale: None,
                durations: Vec::new(),
                lane_pieces: BTreeMap::new(),
                live: Vec::new(),
                raced: 0,
                rotations: 0,
                slow_cancelled: 0,
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Progressing> {
        lock(&self.state)
    }

    fn wait<'a>(&self, st: MutexGuard<'a, Progressing>) -> MutexGuard<'a, Progressing> {
        self.cv
            .wait_timeout(st, TICK)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    // -- control ----------------------------------------------------------------

    fn run(self: &Arc<Self>) -> Halt {
        let cfg = &self.core.cfg;
        // The extra workers are the endgame's: a worker with no piece left to take is the one
        // that races somebody else's.
        let wanted = self.lock().pending.len() + cfg.endgame_pieces;
        let workers = self.core.reserve_workers(wanted.min(self.core.pool.len()));
        for n in 0..workers {
            let me = self.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("oa-lane-{n}"))
                .spawn(move || me.worker());
            if let Err(e) = spawned {
                if n == 0 {
                    self.break_down(&format!("could not start a thread: {e}"));
                }
                break; // the workers there are can do it
            }
        }
        let mut st = self.lock();
        if st.done_count == st.pieces.len() {
            st.halt = Some(Halt::Done);
        }
        let how = loop {
            if let Some(how) = st.halt {
                break how;
            }
            if let Some(until) = st.drain_until {
                if st.live.is_empty() || Instant::now() >= until {
                    st.halt = Some(Halt::Failed);
                    break Halt::Failed;
                }
            }
            st = self.wait(st);
        };
        for a in &st.live {
            a.abort.store(true, Ordering::Relaxed);
        }
        self.cv.notify_all();
        drop(st);
        self.core.release_workers(workers);
        how
    }

    fn halt(&self, st: &mut Progressing, how: Halt) {
        st.halt.get_or_insert(how);
        self.cv.notify_all();
    }

    /// Something that is no fault of the network: end the job without waiting for anything.
    fn break_down(&self, why: &str) {
        let mut st = self.lock();
        st.failure
            .get_or_insert_with(|| (format!("internal error: {why}"), None));
        self.halt(&mut st, Halt::Failed);
    }

    /// A piece has run out of attempts. Stop taking work; let what is running land.
    ///
    /// The pieces already in flight are bytes this run has paid for, and committing them is
    /// what makes the rerun cheap, so they get `drain_grace` seconds.
    fn begin_failure(&self, st: &mut Progressing, reason: String, piece: usize) {
        st.failure.get_or_insert((reason, Some(piece)));
        let grace = Duration::from_secs_f64(self.core.cfg.drain_grace);
        st.drain_until.get_or_insert_with(|| Instant::now() + grace);
        self.cv.notify_all();
    }

    /// The watchdog's decision, counted here and not when the attempt notices: on a lane this
    /// slow its next read can come after the job is over.
    fn cancel_slow(&self, a: &Attempt) {
        let mut st = self.lock();
        let piece = &mut st.pieces[a.piece];
        if piece.cancels >= self.core.cfg.slow_max_cancels || a.abort.load(Ordering::Relaxed) {
            return;
        }
        piece.cancels += 1;
        st.slow_cancelled += 1;
        a.slow.store(true, Ordering::Relaxed);
        a.abort.store(true, Ordering::Relaxed);
    }

    // -- scheduling ----------------------------------------------------------------

    fn worker(self: Arc<Self>) {
        let work = std::panic::AssertUnwindSafe(|| {
            while let Some((piece, lane, raced)) = self.next() {
                self.attempt(piece, lane, raced);
            }
        });
        if std::panic::catch_unwind(work).is_err() {
            // A bug here must stop the job, not hang it.
            self.break_down("a download worker panicked");
        }
    }

    /// The next (piece, lane, raced) for a worker, or `None` when the job is over.
    fn next(&self) -> Option<(usize, usize, bool)> {
        let mut st = self.lock();
        let i = loop {
            if st.over() {
                return None;
            }
            if let Some(i) = st.pending.pop_front() {
                st.pieces[i].state = State::Active;
                st.pieces[i].reserved += 1;
                break i;
            }
            if let Some(i) = self.race_candidate(&st) {
                let owner = self.core.pool.address(st.pieces[i].owners[0].lane);
                if let Some(lane) = self.core.pool.try_acquire(&[owner.to_string()], false) {
                    st.pieces[i].reserved += 1;
                    return Some((i, lane, true));
                }
            }
            st = self.wait(st);
        };
        // Outside the lock: waiting for a lane must not stall everyone's commits.
        loop {
            let refused = st.pieces[i].refusals.addresses.clone();
            let last = st.pieces[i].last_address.clone();
            drop(st);
            if let Ok(lane) = self.core.next_lane(&refused, last.as_deref(), LANE_POLL) {
                return Some((i, lane, false));
            }
            st = self.lock(); // every lane is busy or parked: keep waiting
            if st.over() {
                st.pieces[i].reserved -= 1;
                return None;
            }
        }
    }

    /// A *late* piece among the last few, running once, on one lane.
    ///
    /// Racing every one of the last pieces the moment a lane goes idle looks harmless and is
    /// not: when the lanes are equal the pieces finish together, so every race is a second
    /// copy of bytes that were about to arrive. "Behind" is therefore defined against what
    /// the other pieces actually did, and with nothing finished yet nothing is raced.
    fn race_candidate(&self, st: &Progressing) -> Option<usize> {
        let cfg = &self.core.cfg;
        if st.durations.is_empty() || st.pieces.len() - st.done_count > cfg.endgame_pieces {
            return None;
        }
        let late = cfg.race_floor.max(cfg.race_factor * median(&st.durations));
        st.pieces
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.state != State::Done
                    && p.owners.len() == 1
                    && p.reserved == 0
                    && p.owners[0].started.elapsed().as_secs_f64() >= late
            })
            .min_by_key(|(_, p)| p.owners[0].started)
            .map(|(i, _)| i)
    }

    // -- one attempt ---------------------------------------------------------------

    fn attempt(self: &Arc<Self>, i: usize, lane: usize, raced: bool) {
        let core = &self.core;
        let cfg = &core.cfg;
        let started = Instant::now();
        let att = Arc::new(Attempt {
            transfer: self.clone(),
            piece: i,
            lane,
            started,
            abort: AtomicBool::new(false),
            slow: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
            samples: Mutex::new(VecDeque::from([(started, 0)])),
        });
        let (start, end) = {
            let mut st = self.lock();
            let over = st.over();
            let piece = &mut st.pieces[i];
            piece.reserved -= 1;
            if over || piece.state == State::Done {
                drop(st);
                core.pool.release(lane);
                return;
            }
            piece.owners.push(att.clone());
            piece.fetches += 1;
            let range = (piece.start, piece.end);
            st.live.push(att.clone());
            st.raced += usize::from(raced);
            range
        };
        lock(&core.shared).attempts.push(att.clone());

        let fetched = self.fetch(&att, start, end);
        if fetched.is_err() {
            core.note_progress(-(att.bytes.load(Ordering::Relaxed) as i64));
        }
        let mut rotate = false;
        match fetched {
            Ok((body, digest)) => {
                core.pool.mark_alive(lane);
                if let Err(e) = self.commit(&att, start, &body, &digest) {
                    self.break_down(&e.to_string());
                }
            }
            Err(Fault::Cancelled) => {
                if att.slow.load(Ordering::Relaxed) {
                    rotate = true;
                    warn!(
                        "piece {i} on lane {lane} ran far below the median lane for {}s; \
                         requeued, lane rotated",
                        cfg.slow_window
                    );
                }
            }
            Err(Fault::Stale(stale)) => {
                let mut st = self.lock();
                st.stale.get_or_insert(stale);
                self.halt(&mut st, Halt::Stale);
            }
            Err(fault @ (Fault::Unreachable(_) | Fault::Other(_))) => {
                // Any transport failure: another lane, a new circuit.
                rotate = true;
                core.pool.mark_dead(lane);
                self.failed(&att, fault, start, end);
            }
        }

        lock(&core.shared)
            .attempts
            .retain(|a| !Arc::ptr_eq(a, &att));
        if rotate {
            core.pool.rotate(lane);
        }
        let mut st = self.lock();
        st.rotations += usize::from(rotate);
        st.live.retain(|a| !Arc::ptr_eq(a, &att));
        let piece = &mut st.pieces[i];
        piece.owners.retain(|a| !Arc::ptr_eq(a, &att));
        if piece.state == State::Active && piece.owners.is_empty() && piece.reserved == 0 {
            piece.state = State::Pending;
            st.pending.push_front(i);
        }
        drop(st);
        self.cv.notify_all();
        core.pool.release(lane);
    }

    /// Charge a failure to the piece, or to the lane when the site was never reached.
    fn failed(&self, att: &Attempt, fault: Fault, start: u64, end: u64) {
        let (core, cfg) = (&self.core, &self.core.cfg);
        let (i, lane) = (att.piece, att.lane);
        let address = core.pool.address(lane);
        let place = format!("piece {i} (bytes {start}-{end})");
        let mut st = self.lock();
        let piece = &mut st.pieces[i];
        piece.last_address = Some(address.to_string());
        let mut verdict = None;
        match fault {
            Fault::Unreachable(reason) => {
                // Not an attempt at the piece: the request never got there.
                piece.refusals.add(address);
                warn!(
                    "{place} got no answer on lane {lane}: {reason}; lane parked, piece requeued"
                );
                if core.refused(&self.url, address) {
                    verdict = Some(format!(
                        "no lane could reach the site; last error: {reason}"
                    ));
                } else if piece.refusals.conclusive(&core.addresses, cfg) {
                    verdict = Some(format!(
                        "{place} got no answer on any lane; last error: {reason}"
                    ));
                }
            }
            Fault::Other(reason) => {
                piece.failures += 1;
                warn!(
                    "{place} failed on lane {lane}: {reason}; attempt {} of {}",
                    piece.failures, cfg.retries
                );
                if piece.failures >= cfg.retries {
                    verdict = Some(format!(
                        "{place} failed {} times; last error: {reason}",
                        piece.failures
                    ));
                }
            }
            Fault::Cancelled | Fault::Stale(_) => {}
        }
        let lost = piece.state == State::Done;
        if let (Some(verdict), false, None) = (verdict, lost, st.halt) {
            self.begin_failure(&mut st, verdict, i);
        }
    }

    fn fetch(&self, att: &Attempt, start: u64, end: u64) -> Result<(Vec<u8>, String), Fault> {
        let other = |e: &dyn std::fmt::Display| Fault::Other(explain_error(&e.to_string()));
        let range = format!("bytes={start}-{end}");
        let mut headers = vec![("Range", range.as_str())];
        if let Some(validator) = &self.if_range {
            headers.push(("If-Range", validator));
        }
        let circuit = self.core.pool.circuit(att.lane);
        let response = self.core.open(&circuit, &self.url, &headers)?;
        // An HTML error page served with 200 is an error page, not "the server ignored my
        // Range": checked first, so that a busy front end costs a retry and not a restart.
        check_answer(&self.url, response.status, response.header("content-type"))
            .map_err(Fault::Other)?;
        if response.status == 200 {
            return Err(Fault::Stale(self.changed(&response).unwrap_or(Stale {
                status200: true,
                detail: "a ranged request was answered with 200 and the whole entity".into(),
            })));
        }
        if response.status != 206 {
            return Err(Fault::Other(format!(
                "HTTP {} for bytes {start}-{end}",
                response.status
            )));
        }
        let content_range = response.header("content-range");
        validate_content_range(content_range, start, end).map_err(|e| other(&e))?;
        if let Some(stale) = self.changed(&response) {
            return Err(Fault::Stale(stale));
        }
        let total = content_range
            .and_then(|v| v.rsplit_once('/'))
            .map_or("", |(_, t)| t.trim());
        let digits = !total.is_empty() && total.bytes().all(|b| b.is_ascii_digit());
        if digits && total.parse() != Ok(self.size) {
            return Err(Fault::Stale(Stale {
                status200: false,
                detail: format!("size {} is now {total}", self.size),
            }));
        }

        let want = (end - start + 1) as usize;
        let mut body = body_of(response).map_err(|e| other(&e))?;
        let mut buf = vec![0u8; want];
        let (mut got, mut digest) = (0, Sha256::new());
        while got < want {
            let upto = want.min(got + READ_SIZE);
            let n = read_some(&mut body, &mut buf[got..upto]).map_err(|e| other(&e))?;
            if att.abort.load(Ordering::Relaxed) {
                return Err(Fault::Cancelled);
            }
            if n == 0 {
                return Err(Fault::Other(format!(
                    "short range response: asked {want} bytes, got {got}"
                )));
            }
            digest.update(&buf[got..got + n]);
            got += n;
            att.bytes.store(got as u64, Ordering::Relaxed);
            self.core.note_progress(n as i64);
        }
        // The read that finds the end also hands the connection back for the next piece.
        if read_some(&mut body, &mut [0u8; 1]).map_err(|e| other(&e))? > 0 {
            return Err(Fault::Other(
                "the server sent more bytes than the range asked for".into(),
            ));
        }
        Ok((buf, hex(digest)))
    }

    /// Whether a response is from a different version of the file than the one being built.
    fn changed(&self, response: &Response) -> Option<Stale> {
        let (name, then, now) = match &self.etag {
            Some(etag) => ("ETag", etag, response.header("etag")),
            None => (
                "Last-Modified",
                self.last_modified.as_ref()?,
                response.header("last-modified"),
            ),
        };
        let now = now.filter(|now| !now.is_empty() && now != then)?;
        Some(Stale {
            status200: false,
            detail: format!("{name} {then} is now {now}"),
        })
    }

    fn commit(
        &self,
        att: &Arc<Attempt>,
        start: u64,
        body: &[u8],
        digest: &str,
    ) -> std::io::Result<()> {
        let (i, lane) = (att.piece, att.lane);
        let elapsed = att.started.elapsed().as_secs_f64().max(1e-6);
        let mut st = self.lock();
        if st.halt.is_some() || st.pieces[i].state == State::Done {
            drop(st);
            self.core.note_progress(-(body.len() as i64)); // lost the race: waste
            return Ok(());
        }
        self.file.write_all_at(body, start)?;
        let record = json!({
            "kind": "piece", "url": self.url, "i": i, "status": "done", "sha256": digest,
            "lane": lane, "attempts": st.pieces[i].fetches,
        });
        if let Some(journal) = &mut st.journal {
            journal.append(&record)?;
        }
        st.pieces[i].state = State::Done;
        st.done_count += 1;
        st.durations.push(elapsed);
        *st.lane_pieces.entry(lane).or_default() += 1;
        for rival in &st.pieces[i].owners {
            if !Arc::ptr_eq(rival, att) {
                rival.abort.store(true, Ordering::Relaxed);
            }
        }
        // Told before the job can be called done, so that no event follows the last one.
        self.core.emit(EVENT_DOWNLOAD_PIECE, &record);
        if st.done_count == st.pieces.len() {
            self.halt(&mut st, Halt::Done);
        }
        drop(st);
        self.cv.notify_all();
        let rate = body.len() as f64 / elapsed;
        lock(&self.core.shared).rates.insert(lane, rate);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_cover_the_file_once_and_the_last_one_is_short() {
        assert_eq!(
            plan_pieces(10 * 1024 + 5, 4096),
            [(0, 4095), (4096, 8191), (8192, 10244)]
        );
        assert_eq!(plan_pieces(4096, 4096), [(0, 4095)]);
        assert_eq!(plan_pieces(1, 4096), [(0, 0)]);
    }

    #[test]
    fn a_torn_journal_line_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        fs::write(&path, b"{\"kind\":\"job\"}\n[1]\n{\"kind\":\"pie").unwrap();
        assert_eq!(read_journal(&path), [json!({"kind": "job"})]);
        assert!(read_journal(&dir.path().join("none")).is_empty());
    }

    #[test]
    fn a_site_is_gone_only_when_everyone_was_refused_for_the_whole_grace() {
        let everyone: HashSet<String> = ["a", "b"].map(String::from).into();
        let cfg = |grace| EngineConfig {
            retries: 2,
            outage_grace: grace,
            ..EngineConfig::default()
        };
        let mut r = Refusals::default();
        r.add("a");
        r.add("a");
        assert!(!r.conclusive(&everyone, &cfg(0.0)));
        r.add("b");
        assert!(r.conclusive(&everyone, &cfg(0.0)));
        assert!(!r.conclusive(&everyone, &cfg(60.0)));
        r.clear();
        assert!(!r.conclusive(&everyone, &cfg(0.0)));
    }

    #[test]
    fn median_and_netloc() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), 2.5);
        assert_eq!(netloc("http://h:80/a?b"), "h:80");
        assert_eq!(netloc("http://h?x=/"), "h");
    }
}
