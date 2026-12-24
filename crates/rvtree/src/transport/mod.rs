//! Range engine over a pool of independent SOCKS5 endpoints.
//!
//! The Python reference had two engines: `tor.Transport`, every circuit on one daemon
//! handed out from a LIFO stack, and `PooledTransport`, many independent daemons handed
//! out round-robin. The second was written to be byte-identical to the first when given
//! no endpoints, so here they are one engine with a `classic` switch. Classic mode keeps
//! the old contract exactly — LIFO checkout, no splitting, no hedging, no batched
//! `get_ranges`, a sleep before every retry — because that is what `rvtree list` without
//! `--endpoints` has always done, and its request counts are what the parity harness
//! compares.
//!
//! Pooled mode has three regimes, falling out of one axis, the number of bytes asked for:
//!
//! * up to 64 KiB — **hedge**. Send the same range to several endpoints and keep the
//!   first answer. A header chain is serially dependent, so the only way to make it
//!   finish sooner is to make each round trip finish sooner.
//! * under 1 MiB — **plain**. One lane, with failover across endpoints on retry.
//! * 1 MiB and over — **split**, using OnionAccelerator's own size-aware formula.
//!
//! Plain and split requests are also **raced when late**: one that is heading for several times
//! what its peers needed gets another copy on an idle lane of another daemon, and the first
//! whole answer wins. A circuit seldom dies outright; it trickles, every read arrives in
//! time, and no timeout fires while the whole walk waits behind it.

pub mod gate;
pub mod http;
pub mod lanes;
pub mod probe;
pub mod rangefile;
pub mod spool;

use crate::error::{Error, Result};
use crate::util::hb;
use http::{check_proxy, Circuit, RequestError, Response};
pub use http::{Headers, Verify, DEFAULT_UA};
pub use lanes::Endpoint;
use lanes::LanePool;
use log::{debug, info, warn};
use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const DEFAULT_PROXY: &str = "socks5h://127.0.0.1:9150";

/// OnionAccelerator's MIN_PARTIAL_CHUNK_SIZE, kept identical on purpose: the two
/// projects split a byte range the same way.
pub const MIN_SPLIT: u64 = 1024 * 1024;

/// Above this a duplicate request costs real bandwidth rather than a rounding error.
pub const HEDGE_MAX_BYTES: u64 = 64 * 1024;

/// Measured against the latency distribution in a real two-hour capture (n=7538, p50
/// 0.66 s, p90 1.54 s, p99 4.66 s): k=2 gives 1.58x, k=3 1.81x, k=4 only 1.93x.
pub const DEFAULT_HEDGE: usize = 3;
pub const DEFAULT_HEAD_RACE: usize = 3;

/// A hedge copy that has not answered in this long has already lost.
const HEDGE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// When a request counts as late and gets another copy on another daemon.
///
/// At the speed it is going it will take `factor` times what its peers lately needed for as
/// many bytes. Never before `floor`, nor before the time its peers needed.
/// Relative on purpose: when every circuit is slow none of them is late, and a second copy
/// would only take bandwidth from the first. Until `RACE_PEERS` requests have finished there
/// is nothing to compare with, hence `blind`.
#[derive(Clone, Copy)]
pub struct Race {
    pub factor: f64,
    pub floor: Duration,
    pub blind: Duration,
    pub tick: Duration,
}

impl Default for Race {
    fn default() -> Race {
        Race {
            factor: 3.0,
            floor: Duration::from_secs(3),
            blind: Duration::from_secs(15),
            tick: Duration::from_millis(250),
        }
    }
}

/// Judged by where a request is heading, not by waiting until it is there: a large piece at a
/// tenth of the usual speed would otherwise be given minutes. The last half is for one that is
/// nearly done, where a fresh copy would arrive second.
fn heading_late(race: &Race, usual: f64, elapsed: f64, got: u64, want: u64) -> bool {
    if elapsed <= race.floor.as_secs_f64().max(usual) {
        return false;
    }
    if got == 0 {
        return true;
    }
    let total = elapsed * want as f64 / got as f64;
    total > race.factor * usual && total - elapsed > usual
}

const RACE_PEERS: usize = 3;
const RACE_COPIES: usize = 3;
const RACE_HISTORY: usize = 32;

/// Body read size. Only visible in how often in-flight progress moves.
pub const CHUNK: usize = 64 * 1024;

const DIRECT: &str = "direct";

thread_local! {
    /// Set while a thread is executing a fetch on a transport's behalf, so a fetch that
    /// re-enters the transport takes the plain path rather than fanning out again.
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
}

fn in_worker() -> bool {
    IN_WORKER.with(Cell::get)
}

struct WorkerScope(bool);

impl WorkerScope {
    fn enter() -> WorkerScope {
        WorkerScope(IN_WORKER.with(|w| w.replace(true)))
    }
}

impl Drop for WorkerScope {
    fn drop(&mut self) {
        IN_WORKER.with(|w| w.set(self.0));
    }
}

/// Turn an endpoint spec into a proxy URL, or `None` for a direct connection.
///
/// `host:port` is the form OnionAccelerator uses throughout, and means SOCKS5 with
/// remote DNS. A fully qualified URL is passed through, validated by the same check
/// that refuses `socks5://`.
pub fn parse_endpoint(spec: Option<&str>) -> Result<Option<String>> {
    let Some(spec) = spec else { return Ok(None) };
    let spec = spec.trim();
    if matches!(spec.to_lowercase().as_str(), "" | "none" | DIRECT) {
        return Ok(None);
    }
    if spec.contains("://") {
        return check_proxy(Some(spec));
    }
    // rsplit keeps an IPv6 literal such as [::1]:9050 intact.
    let parsed = spec.rsplit_once(':').filter(|(host, port)| {
        !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
    });
    let Some((host, port)) = parsed else {
        return Err(Error::transport(format!(
            "unparseable endpoint '{spec}': expected host:port, or a socks5h:// URL"
        )));
    };
    check_proxy(Some(&format!("socks5h://{host}:{port}")))
}

/// First column of a tab-separated file; the rest are usage weights and are ignored.
pub fn load_user_agents(path: &str) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .map_err(|_| Error::transport(format!("user-agent file not found: {path}")))?;
    let agents: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let ua = line.trim().split('\t').next().unwrap_or("").trim();
            (!ua.is_empty()).then(|| ua.to_string())
        })
        .collect();
    if agents.is_empty() {
        return Err(Error::transport(format!("no user-agent strings in {path}")));
    }
    Ok(agents)
}

/// Partition an inclusive range the way OnionAccelerator partitions a download.
///
/// `n = min(lanes, max(1, want / min_split))`: at most one span per lane, never finer
/// than `min_split`, and the last span absorbs the remainder.
pub fn split_spans(start: u64, end: u64, lanes: usize, min_split: u64) -> Vec<(u64, u64)> {
    if end < start {
        return Vec::new();
    }
    let want = end - start + 1;
    let n = (lanes.max(1) as u64).min((want / min_split.max(1)).max(1));
    let step = want / n;
    (0..n)
        .map(|i| {
            let s = start + i * step;
            let e = if i == n - 1 {
                end
            } else {
                start + (i + 1) * step - 1
            };
            (s, e)
        })
        .collect()
}

#[derive(Default)]
struct Counters {
    bytes_fetched: u64,
    requests_made: u64,
    seconds_transferring: f64,
    bytes_inflight: i64,
    active: usize,
    busy_since: Option<Instant>,
    /// What recent requests needed: seconds for a small one, seconds per byte for the rest.
    small: VecDeque<f64>,
    bulk: VecDeque<f64>,
}

/// What the owner of a request and the thread running it know about each other.
#[derive(Default)]
struct Watch {
    /// Nobody is waiting for this any more; checked at every read.
    stop: AtomicBool,
    received: AtomicU64,
}

impl Watch {
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

const RUNNING: u8 = 0;
const DONE: u8 = 1;
const DROPPED: u8 = 2;

type Finish = (Arc<Racer>, std::result::Result<Vec<u8>, Fail>);

/// One copy of a request, running in a thread of its own so that its caller can stop waiting.
struct Racer {
    lane: usize,
    started: Instant,
    watch: Watch,
    late: AtomicBool,
    /// `RUNNING` until the thread ends or the caller drops it, whichever is first. That
    /// decides which of the two gives the lane back.
    state: AtomicU8,
}

impl Racer {
    fn settle(&self, to: u8) -> bool {
        self.state
            .compare_exchange(RUNNING, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// How one attempt failed, sorted the way the retry ladder needs.
enum Fail {
    /// Not worth retrying anywhere: the server ignores ranges, or the certificate is bad.
    Fatal(Error),
    /// Worth another attempt, on another circuit.
    Retry(Error),
}

struct Inner {
    classic: bool,
    pool: LanePool,
    retries: usize,
    verify: Verify,
    timeout: (Duration, Duration),
    hedge: usize,
    head_race: usize,
    min_split: u64,
    race: Race,
    counters: Mutex<Counters>,
}

/// Range-request engine with byte/request accounting. Cheap to clone; clones share the
/// pool and the counters.
#[derive(Clone)]
pub struct Transport {
    inner: Arc<Inner>,
}

/// Everything needed to build a pooled transport.
pub struct PoolOptions {
    pub endpoints: Vec<String>,
    pub circuits_per_endpoint: usize,
    pub user_agents: Option<Vec<String>>,
    pub timeout: (Duration, Duration),
    pub retries: usize,
    pub verify: Verify,
    pub hedge: usize,
    pub race: Race,
}

impl Default for PoolOptions {
    fn default() -> PoolOptions {
        PoolOptions {
            endpoints: Vec::new(),
            circuits_per_endpoint: 1,
            user_agents: None,
            timeout: (Duration::from_secs(60), Duration::from_secs(120)),
            retries: 3,
            verify: Verify::Off,
            hedge: DEFAULT_HEDGE,
            race: Race::default(),
        }
    }
}

impl Transport {
    /// `tor.Transport`: `circuits` isolated circuits on one proxy (or direct).
    pub fn classic(
        proxy: Option<&str>,
        circuits: usize,
        user_agent: &str,
        timeout: (Duration, Duration),
        retries: usize,
        verify: Verify,
    ) -> Result<Transport> {
        let proxy = check_proxy(proxy)?;
        let tls = http::tls_config(&verify)?;
        let endpoint = Endpoint {
            address: proxy.clone().unwrap_or_else(|| format!("{DIRECT}#0")),
            proxy_url: proxy.clone(),
            user_agent: user_agent.to_string(),
        };
        let lanes = (0..circuits.max(1))
            .map(|i| {
                let circuit = Circuit::new(
                    i,
                    proxy.clone(),
                    user_agent.to_string(),
                    timeout,
                    tls.clone(),
                )?;
                Ok((0, circuit))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Transport::build(
            true,
            LanePool::new(lanes, vec![endpoint], true),
            retries,
            verify,
            timeout,
            1,
            1,
            MIN_SPLIT,
            Race::default(),
        ))
    }

    /// `PooledTransport`: lanes interleaved across independent endpoints.
    pub fn pooled(opts: PoolOptions) -> Result<Transport> {
        let specs: Vec<Option<&str>> = if opts.endpoints.is_empty() {
            vec![None]
        } else {
            opts.endpoints.iter().map(|s| Some(s.as_str())).collect()
        };
        let uas = opts
            .user_agents
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| vec![DEFAULT_UA.to_string()]);
        let tls = http::tls_config(&opts.verify)?;
        let mut endpoints = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            let proxy_url = parse_endpoint(*spec)?;
            endpoints.push(Endpoint {
                // Direct endpoints are labelled apart because they genuinely are
                // independent: one failing says nothing about the others.
                address: proxy_url.clone().unwrap_or_else(|| format!("{DIRECT}#{i}")),
                proxy_url,
                // Pinned per endpoint for the whole run: one daemon is one identity.
                user_agent: uas[i % uas.len()].clone(),
            });
        }
        let agents: Vec<String> = endpoints.iter().map(|e| e.user_agent.clone()).collect();
        let pool = LanePool::over(
            endpoints,
            opts.circuits_per_endpoint,
            |lane| agents[lane % agents.len()].clone(),
            opts.timeout,
            &tls,
        )?;
        Ok(Transport::build(
            false,
            pool,
            opts.retries,
            opts.verify,
            opts.timeout,
            opts.hedge.max(1),
            DEFAULT_HEAD_RACE,
            MIN_SPLIT,
            opts.race,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        classic: bool,
        pool: LanePool,
        retries: usize,
        verify: Verify,
        timeout: (Duration, Duration),
        hedge: usize,
        head_race: usize,
        min_split: u64,
        race: Race,
    ) -> Transport {
        Transport {
            inner: Arc::new(Inner {
                classic,
                pool,
                retries,
                verify,
                timeout,
                hedge,
                head_race,
                min_split,
                race,
                counters: Mutex::new(Counters::default()),
            }),
        }
    }

    // -- surface ---------------------------------------------------------------

    pub fn is_classic(&self) -> bool {
        self.inner.classic
    }

    /// Lanes in the pool.
    pub fn lanes(&self) -> usize {
        self.inner.pool.len()
    }

    /// What callers that size work by lane count should use. The classic engine never
    /// advertised lanes, so the reference treated it as one.
    pub fn lanes_hint(&self) -> usize {
        if self.inner.classic {
            1
        } else {
            self.lanes()
        }
    }

    /// Distinct endpoints, which is what hedging and racing actually depend on.
    pub fn daemons(&self) -> usize {
        let addresses: HashSet<&str> = self
            .inner
            .pool
            .endpoints()
            .iter()
            .map(|e| e.address.as_str())
            .collect();
        addresses.len()
    }

    pub fn min_split(&self) -> u64 {
        self.inner.min_split
    }

    /// Whether `get_ranges` batches. The classic engine had no such method, and the
    /// segment finder falls back to one positional read per window without it.
    pub fn batches(&self) -> bool {
        !self.inner.classic
    }

    pub fn verify(&self) -> &Verify {
        &self.inner.verify
    }

    pub fn endpoints(&self) -> &[Endpoint] {
        self.inner.pool.endpoints()
    }

    pub fn bytes_fetched(&self) -> u64 {
        self.counters().bytes_fetched
    }

    pub fn requests_made(&self) -> u64 {
        self.counters().requests_made
    }

    pub fn bytes_inflight(&self) -> u64 {
        self.counters().bytes_inflight.max(0) as u64
    }

    /// Observed bytes/second, used to decide seek-versus-read-through and to price a
    /// single-block .xz. Pooled mode times by the wall clock whenever *any* request is
    /// in flight, so n lanes in parallel do not understate the rate by n.
    pub fn throughput(&self) -> f64 {
        let c = self.counters();
        if c.seconds_transferring <= 0.0 {
            return 512.0 * 1024.0;
        }
        c.bytes_fetched as f64 / c.seconds_transferring
    }

    /// How many times each lane has been handed out, for tests and diagnostics.
    pub fn lane_counts(&self) -> Vec<u64> {
        self.inner.pool.taken()
    }

    /// Lanes nobody holds right now, for tests and diagnostics.
    pub fn free_lanes(&self) -> usize {
        self.inner.pool.idle()
    }

    /// The SOCKS username each lane currently presents (`None` for direct lanes).
    pub fn credentials(&self) -> Vec<Option<String>> {
        (0..self.lanes())
            .map(|lane| self.circuit(lane).credential.clone())
            .collect()
    }

    fn counters(&self) -> MutexGuard<'_, Counters> {
        self.inner
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    // -- accounting ------------------------------------------------------------

    fn count_request(&self) {
        self.counters().requests_made += 1;
    }

    fn account_bytes(&self, n: u64) {
        self.counters().bytes_fetched += n;
    }

    /// The classic engine's bookkeeping: one completed request, its bytes, its time.
    fn account_classic(&self, n: u64, seconds: f64) {
        let mut c = self.counters();
        c.bytes_fetched += n;
        c.requests_made += 1;
        c.seconds_transferring += seconds;
    }

    fn inflight(&self, delta: i64) {
        self.counters().bytes_inflight += delta;
    }

    fn enter_transfer(&self) {
        let mut c = self.counters();
        if c.active == 0 {
            c.busy_since = Some(Instant::now());
        }
        c.active += 1;
    }

    fn leave_transfer(&self) {
        let mut c = self.counters();
        c.active = c.active.saturating_sub(1);
        if c.active == 0 {
            if let Some(since) = c.busy_since.take() {
                c.seconds_transferring += since.elapsed().as_secs_f64();
            }
        }
    }

    // -- one HTTP request ------------------------------------------------------

    /// The lane's circuit as it is now. A request keeps the one it started on, so a lane can
    /// move to another while an abandoned request still sits in a read on the old one.
    fn circuit(&self, lane: usize) -> Arc<Circuit> {
        self.inner.pool.circuit(lane)
    }

    fn lane_label(&self, lane: usize) -> String {
        if self.inner.classic {
            format!("circuit {lane}")
        } else {
            format!("lane {lane} ({})", self.inner.pool.address(lane))
        }
    }

    /// Read a body in chunks, publishing what has arrived and watching for an abort.
    ///
    /// The abort counts once per whole [`CHUNK`] and at the end, not after every read. The
    /// last few KiB of a copy that lost its race are on their way already, and a body read to
    /// its end leaves the connection usable; one dropped half read costs the lane's next
    /// request a new stream through Tor.
    fn drain(
        &self,
        resp: &mut Response,
        abort: Option<&Watch>,
        want: u64,
    ) -> std::result::Result<Vec<u8>, Fail> {
        let mut body = Vec::new();
        let mut buf = vec![0u8; CHUNK];
        let mut received: i64 = 0;
        let abandoned = || match abort.is_some_and(|a| a.stopped()) {
            true => Err(Fail::Retry(Error::transport(
                "abandoned: nobody is waiting for this range",
            ))),
            false => Ok(()),
        };
        let result = loop {
            match resp.read_chunk(&mut buf) {
                Ok(0) => break abandoned(),
                Ok(n) => {
                    let chunks = received as usize / CHUNK;
                    body.extend_from_slice(&buf[..n]);
                    received += n as i64;
                    if received as usize / CHUNK > chunks && (received as u64) < want {
                        if let Err(e) = abandoned() {
                            self.inflight(n as i64);
                            break Err(e);
                        }
                    }
                    if let Some(a) = abort {
                        a.received.store(received as u64, Ordering::Relaxed);
                    }
                    self.inflight(n as i64);
                    if received as u64 > want {
                        // A body with no end would otherwise be collected here until
                        // memory ran out.
                        break Err(Fail::Retry(Error::transport(format!(
                            "the server sent more than the {want} bytes asked for"
                        ))));
                    }
                }
                Err(e) => break Err(Fail::Retry(Error::transport(e.to_string()))),
            }
        };
        // Whatever happens next, these bytes stop being "in flight".
        self.inflight(-received);
        result.map(|()| body)
    }

    /// Fetch one absolute range on one lane. Never retries; the caller decides that.
    fn one_request(
        &self,
        url: &str,
        start: u64,
        end: u64,
        lane: usize,
        abort: Option<&Watch>,
        deadline: Option<Duration>,
    ) -> std::result::Result<Vec<u8>, Fail> {
        let want = end - start + 1;
        debug!(
            "GET bytes={start}-{end} ({}) on {}",
            hb(want),
            self.lane_label(lane)
        );
        let classic = self.inner.classic;
        if !classic {
            self.count_request();
            self.enter_transfer();
        }
        let t0 = Instant::now();
        let result = self.range_body(url, start, end, lane, abort, deadline);
        if !classic {
            self.leave_transfer();
        }
        let body = result?;
        let elapsed = t0.elapsed().as_secs_f64().max(1e-6);
        if classic {
            self.account_classic(body.len() as u64, elapsed);
        } else if body.len() as u64 != want {
            return Err(Fail::Retry(Error::transport(format!(
                "short range response: asked {want} bytes, got {}",
                body.len()
            ))));
        } else {
            self.account_bytes(body.len() as u64);
            let mut c = self.counters();
            let (peers, took) = if want <= HEDGE_MAX_BYTES {
                (&mut c.small, elapsed)
            } else {
                (&mut c.bulk, elapsed / want as f64)
            };
            if peers.len() == RACE_HISTORY {
                peers.pop_front();
            }
            peers.push_back(took);
        }
        debug!(
            "got  bytes={start}-{end}: {} in {elapsed:.2}s ({}/s) on {}",
            hb(body.len() as u64),
            crate::util::human_bytes(body.len() as f64 / elapsed),
            self.lane_label(lane)
        );
        if classic && body.len() as u64 != want {
            // The classic engine checked length after accounting and did not retry it.
            return Err(Fail::Fatal(Error::transport(format!(
                "short range response: asked {want} bytes, got {}",
                body.len()
            ))));
        }
        Ok(body)
    }

    fn range_body(
        &self,
        url: &str,
        start: u64,
        end: u64,
        lane: usize,
        abort: Option<&Watch>,
        deadline: Option<Duration>,
    ) -> std::result::Result<Vec<u8>, Fail> {
        let range = format!("bytes={start}-{end}");
        let circuit = self.circuit(lane);
        let (mut resp, effective) = match gate::get(&circuit, url, &[("Range", &range)], deadline) {
            Ok(r) => r,
            Err(gate::GetError::Request(RequestError::Tls(m))) => {
                return Err(Fail::Fatal(
                    RequestError::Tls(m).into_error(url, &self.inner.verify),
                ))
            }
            Err(gate::GetError::Request(e)) => {
                return Err(Fail::Retry(Error::transport(e.message().to_string())))
            }
            Err(gate::GetError::Gate(e)) => return Err(Fail::Retry(e)),
        };
        drop(circuit);
        if resp.status == 200 {
            // The server ignored Range and is about to hand us the entire entity. On a
            // 100 GB archive that is catastrophic, so bail out before touching the body.
            return Err(Fail::Fatal(Error::RangeNotHonoured(no_ranges(
                url, &effective,
            ))));
        }
        if resp.status != 206 {
            return Err(Fail::Retry(Error::transport(format!(
                "HTTP {} for range {start}-{end}",
                resp.status
            ))));
        }
        validate_content_range(resp.header("content-range"), start, end).map_err(Fail::Retry)?;
        self.drain(&mut resp, abort, end - start + 1)
    }

    fn rotate(&self, lane: usize) {
        self.inner.pool.rotate(lane);
    }

    // -- fetching --------------------------------------------------------------

    /// Fetch the inclusive byte range `[start, end]`.
    ///
    /// Always an absolute range. Suffix ranges (`bytes=-N`) are never emitted: some CDN
    /// tiers answer them with HTTP 501, so anything that needs an archive footer must
    /// compute the absolute offset from Content-Length.
    pub fn get_range(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        if end < start {
            return Ok(Vec::new());
        }
        if self.inner.classic {
            return self.classic_range(url, start, end);
        }
        let want = end - start + 1;
        if want <= HEDGE_MAX_BYTES && self.inner.hedge > 1 && self.daemons() > 1 && !in_worker() {
            return self.hedged(url, start, end);
        }
        if want < self.inner.min_split || self.lanes() == 1 || in_worker() {
            return self.fetch_span(url, (start, end), None, None);
        }
        self.split(url, start, end)
    }

    fn classic_range(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        let mut last: Option<Error> = None;
        for attempt in 0..self.inner.retries {
            let lane = self.inner.pool.acquire(&[])?;
            match self.one_request(url, start, end, lane, None, None) {
                Ok(body) => {
                    self.inner.pool.release(lane);
                    return Ok(body);
                }
                Err(Fail::Fatal(e)) => {
                    self.inner.pool.release(lane);
                    return Err(e);
                }
                Err(Fail::Retry(e)) => {
                    // WARNING, not DEBUG: a run gone quiet because it is patiently
                    // retrying should say so without being asked.
                    warn!(
                        "range {start}-{end} failed on {} ({e}); rotating circuit, attempt {} of {}",
                        self.lane_label(lane),
                        attempt + 1,
                        self.inner.retries
                    );
                    self.rotate(lane);
                    self.inner.pool.release(lane);
                    last = Some(e);
                    if attempt + 1 < self.inner.retries {
                        std::thread::sleep(Duration::from_secs_f64(1.5 * (attempt + 1) as f64));
                    }
                }
            }
        }
        Err(Error::transport(format!(
            "range {start}-{end} failed after {} attempts: {}",
            self.inner.retries,
            last.map(|e| e.to_string()).unwrap_or_else(|| "None".into())
        )))
    }

    /// Seconds a request for `want` bytes has lately been taking, once that is known.
    fn usual(&self, want: u64) -> Option<f64> {
        let small = want <= HEDGE_MAX_BYTES;
        let mut peers: Vec<f64> = {
            let c = self.counters();
            if small { &c.small } else { &c.bulk }
                .iter()
                .copied()
                .collect()
        };
        if peers.len() < RACE_PEERS {
            return None;
        }
        peers.sort_by(f64::total_cmp);
        let (hi, lo) = (peers.len() / 2, (peers.len() - 1) / 2);
        let median = (peers[lo] + peers[hi]) / 2.0;
        Some(if small { median } else { median * want as f64 })
    }

    fn is_late(&self, racer: &Racer, want: u64) -> bool {
        let race = &self.inner.race;
        let elapsed = racer.started.elapsed().as_secs_f64();
        let Some(usual) = self.usual(want) else {
            return elapsed > race.blind.as_secs_f64();
        };
        heading_late(
            race,
            usual,
            elapsed,
            racer.watch.received.load(Ordering::Relaxed),
            want,
        )
    }

    fn launch(
        &self,
        url: &str,
        span: (u64, u64),
        lane: usize,
        tx: &mpsc::Sender<Finish>,
    ) -> std::result::Result<Arc<Racer>, Fail> {
        let racer = Arc::new(Racer {
            lane,
            started: Instant::now(),
            watch: Watch::default(),
            late: AtomicBool::new(false),
            state: AtomicU8::new(RUNNING),
        });
        let (me, it, url, tx) = (self.clone(), racer.clone(), url.to_string(), tx.clone());
        let spawned = std::thread::Builder::new()
            .name("rv-lane".into())
            .spawn(move || {
                let r = me.one_request(&url, span.0, span.1, it.lane, Some(&it.watch), None);
                if it.settle(DONE) {
                    let _ = tx.send((it, r));
                } else if !it.late.load(Ordering::SeqCst) {
                    me.inner.pool.release(it.lane);
                }
            });
        match spawned {
            Ok(_) => Ok(racer),
            Err(e) => {
                self.inner.pool.release(lane);
                Err(Fail::Retry(Error::transport(format!(
                    "could not start a fetch thread: {e}"
                ))))
            }
        }
    }

    /// One attempt at a range, with another copy on another daemon if it runs late.
    ///
    /// Takes ownership of `lane`. Only idle lanes are enlisted, so a busy pool never queues
    /// behind a race. A late copy that loses gives its lane back at once, on a new circuit:
    /// the old one may sit in a read for the whole timeout, and handing the same slow path
    /// out again would let one bad circuit hold up a walk over and over.
    fn raced(
        &self,
        url: &str,
        (start, end): (u64, u64),
        lane: usize,
        abort: Option<&Watch>,
    ) -> std::result::Result<Vec<u8>, Fail> {
        let pool = &self.inner.pool;
        let want = end - start + 1;
        let (tx, rx) = mpsc::channel();
        let mut tried = vec![pool.address(lane).to_string()];
        let mut running = vec![self.launch(url, (start, end), lane, &tx)?];
        let result = loop {
            match rx.recv_timeout(self.inner.race.tick) {
                Ok((racer, result)) => match result {
                    Ok(body) => {
                        pool.mark_alive(racer.lane);
                        break Ok(body);
                    }
                    // A verdict on the server, not on this lane.
                    Err(Fail::Fatal(e)) => break Err(Fail::Fatal(e)),
                    Err(Fail::Retry(e)) => {
                        running.retain(|r| !Arc::ptr_eq(r, &racer));
                        if !abort.is_some_and(|a| a.stopped()) {
                            pool.mark_dead(racer.lane);
                            self.rotate(racer.lane);
                        }
                        pool.release(racer.lane);
                        if running.is_empty() {
                            break Err(Fail::Retry(e));
                        }
                    }
                },
                Err(_) if abort.is_some_and(|a| a.stopped()) => {
                    break Err(Fail::Retry(Error::transport(
                        "abandoned: a sibling sub-range already failed",
                    )))
                }
                Err(_) => {
                    let last = running.last().expect("a race with no copy left has ended");
                    if running.len() >= RACE_COPIES || !self.is_late(last, want) {
                        continue;
                    }
                    last.late.store(true, Ordering::SeqCst);
                    if let Some(spare) = pool.try_acquire(&tried, true) {
                        debug!(
                            "bytes={start}-{end} is late on {} ({} of {} in {:.1}s); racing it on {}",
                            self.lane_label(last.lane),
                            hb(last.watch.received.load(Ordering::Relaxed)),
                            hb(want),
                            last.started.elapsed().as_secs_f64(),
                            self.lane_label(spare)
                        );
                        tried.push(pool.address(spare).to_string());
                        if let Ok(racer) = self.launch(url, (start, end), spare, &tx) {
                            running.push(racer);
                        }
                    }
                }
            }
        };
        for racer in running {
            racer.watch.stop();
            if !racer.settle(DROPPED) {
                pool.release(racer.lane); // it had ended, so the lane was still ours
            } else if racer.late.load(Ordering::SeqCst) {
                self.rotate(racer.lane);
                pool.release(racer.lane);
            }
        }
        result
    }

    /// Fetch one span, retrying on a *different* endpoint each time. Ownership of `lane`
    /// passes to this method, which always releases whatever it is holding.
    fn fetch_span(
        &self,
        url: &str,
        span: (u64, u64),
        lane: Option<usize>,
        abort: Option<&Watch>,
    ) -> Result<Vec<u8>> {
        let _scope = WorkerScope::enter();
        let (start, end) = span;
        let mut lane = lane;
        let mut last: Option<Error> = None;
        let mut last_endpoint: Vec<String> = Vec::new();
        // With one daemon there is nowhere to race to, so no thread is spent on it.
        let raced = !self.inner.classic && self.daemons() > 1;
        let pool = &self.inner.pool;
        let result = (|| {
            for attempt in 0..self.inner.retries {
                if abort.is_some_and(|a| a.stopped()) {
                    return Err(Error::transport(
                        "abandoned: a sibling sub-range already failed",
                    ));
                }
                let held = match lane {
                    Some(l) => l,
                    None => {
                        let l = pool.acquire(&last_endpoint)?;
                        lane = Some(l);
                        l
                    }
                };
                let outcome = if raced {
                    lane = None; // `raced` gives it back, whatever happens
                    self.raced(url, span, held, abort)
                } else {
                    self.one_request(url, start, end, held, abort, None)
                };
                match outcome {
                    Ok(body) => {
                        if !raced {
                            pool.mark_alive(held);
                        }
                        return Ok(body);
                    }
                    Err(Fail::Fatal(e)) => {
                        if let Some(a) = abort {
                            a.stop();
                        }
                        return Err(e);
                    }
                    Err(Fail::Retry(e)) => {
                        warn!(
                            "range {start}-{end} failed on {}: {e}; parking that endpoint, attempt {} of {}",
                            self.lane_label(held),
                            attempt + 1,
                            self.inner.retries
                        );
                        last_endpoint = vec![pool.address(held).to_string()];
                        last = Some(e);
                        if !raced {
                            pool.mark_dead(held);
                            self.rotate(held);
                            // Release before re-acquiring: no thread ever holds a lane while
                            // waiting for another, which keeps the pool deadlock-free.
                            pool.release(held);
                            lane = None;
                        }
                        if self.lanes() == 1 && attempt + 1 < self.inner.retries {
                            // Nowhere else to go, so back off.
                            std::thread::sleep(Duration::from_secs_f64(1.5 * (attempt + 1) as f64));
                        }
                    }
                }
            }
            Err(Error::transport(format!(
                "range {start}-{end} failed after {} attempts: {}",
                self.inner.retries,
                last.as_ref()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "None".into())
            )))
        })();
        if let Some(l) = lane {
            pool.release(l);
        }
        result
    }

    /// Fan a large range out across lanes and reassemble it in order.
    fn split(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        let want = end - start + 1;
        let pool = &self.inner.pool;
        let mut held = vec![pool.acquire(&[])?];
        let limit = self
            .lanes()
            .min((want / self.inner.min_split).max(1) as usize);
        while held.len() < limit {
            match pool.try_acquire(&[], false) {
                Some(l) => held.push(l),
                None => break, // pool is busy; degrade rather than queue behind ourselves
            }
        }
        let spans = split_spans(start, end, held.len(), self.inner.min_split);
        for lane in held.drain(spans.len()..) {
            pool.release(lane);
        }
        if spans.len() == 1 {
            return self.fetch_span(url, spans[0], Some(held[0]), None);
        }
        debug!(
            "splitting bytes={start}-{end} ({}) across {} lanes",
            hb(want),
            spans.len()
        );
        let abort = Watch::default();
        let parts: Vec<Result<Vec<u8>>> = std::thread::scope(|s| {
            let workers: Vec<_> = (1..spans.len())
                .map(|i| {
                    let (span, lane, abort) = (spans[i], held[i], &abort);
                    std::thread::Builder::new()
                        .name("rv-fetch".into())
                        .spawn_scoped(s, move || {
                            let r = self.fetch_span(url, span, Some(lane), Some(abort));
                            if r.is_err() {
                                abort.stop();
                            }
                            r
                        })
                        .expect("spawning a fetch thread")
                })
                .collect();
            // The calling thread takes span 0, so progress never depends on a worker
            // being schedulable, and every span already holds its own lane.
            let first = self.fetch_span(url, spans[0], Some(held[0]), Some(&abort));
            if first.is_err() {
                abort.stop();
            }
            let mut parts = vec![first];
            parts.extend(
                workers
                    .into_iter()
                    .map(|w| w.join().expect("fetch thread panicked")),
            );
            parts
        });
        let mut body = Vec::with_capacity(want as usize);
        for part in parts {
            body.extend_from_slice(&part?);
        }
        if body.len() as u64 != want {
            return Err(Error::transport(format!(
                "short split response: asked {want} bytes, got {}",
                body.len()
            )));
        }
        Ok(body)
    }

    /// A single attempt for a hedge racer. Releases its lane; never retries.
    fn one_shot(
        &self,
        url: &str,
        span: (u64, u64),
        lane: usize,
        abort: &Watch,
        deadline: Option<Duration>,
    ) -> std::result::Result<Vec<u8>, Fail> {
        let _scope = WorkerScope::enter();
        let pool = &self.inner.pool;
        let result = self.one_request(url, span.0, span.1, lane, Some(abort), deadline);
        match &result {
            Ok(_) => pool.mark_alive(lane),
            // A copy abandoned because a peer already answered says nothing about this
            // endpoint. One that failed on its own is not worth racing again.
            Err(_) if !abort.stopped() => {
                pool.mark_dead(lane);
                self.rotate(lane);
            }
            Err(_) => {}
        }
        pool.release(lane);
        result
    }

    /// Race a small range across endpoints and keep the first answer.
    ///
    /// Only spare lanes are enlisted, so this costs nothing when the pool is busy and
    /// turns itself off when parallel walkers are using every lane.
    fn hedged(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        let pool = &self.inner.pool;
        let mut held = vec![pool.acquire(&[])?];
        let want = self.inner.hedge.min(self.daemons());
        while held.len() < want {
            let last = pool.address(*held.last().unwrap()).to_string();
            match pool.try_acquire(std::slice::from_ref(&last), true) {
                Some(l) => held.push(l),
                None => break,
            }
        }
        if held.len() == 1 {
            return self.fetch_span(url, (start, end), Some(held[0]), None);
        }

        let abort = Arc::new(Watch::default());
        // Losers get a shortened clock: a copy still silent after this long was never
        // going to win, and its lane is worth more back in the pool.
        let loser = self.inner.timeout.0 + self.inner.timeout.1.min(HEDGE_READ_TIMEOUT);
        let (tx, rx) = mpsc::channel();
        let copies = held.len();
        for (i, lane) in held.into_iter().enumerate() {
            let (me, url, abort, tx) = (self.clone(), url.to_string(), abort.clone(), tx.clone());
            let deadline = (i > 0).then_some(loser);
            std::thread::Builder::new()
                .name("rv-fetch".into())
                .spawn(move || {
                    let r = me.one_shot(&url, (start, end), lane, &abort, deadline);
                    let _ = tx.send(r);
                })
                .expect("spawning a hedge thread");
        }
        drop(tx);
        let mut errors: Vec<Error> = Vec::new();
        let outcome = loop {
            match rx.recv() {
                Ok(Ok(body)) => break Some(Ok(body)),
                Ok(Err(Fail::Fatal(e))) if matches!(e, Error::RangeNotHonoured(_)) => {
                    break Some(Err(e))
                }
                Ok(Err(Fail::Fatal(e)) | Err(Fail::Retry(e))) => errors.push(e),
                Err(_) => break None,
            }
        };
        // Whoever is still running is racing for an answer nobody wants.
        abort.stop();
        if let Some(result) = outcome {
            return result;
        }
        // Every copy failed. Fall through to the full retry ladder.
        debug!(
            "all {copies} hedge copies of bytes={start}-{end} failed ({}); falling back to retries",
            errors
                .first()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no error recorded".into())
        );
        self.fetch_span(url, (start, end), None, None)
    }

    /// Fetch several disjoint ranges concurrently, returned in the order given.
    pub fn get_ranges(&self, url: &str, spans: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        match spans.len() {
            0 => return Ok(Vec::new()),
            1 => return Ok(vec![self.get_range(url, spans[0].0, spans[0].1)?]),
            _ => {}
        }
        if in_worker() || self.inner.classic {
            return spans
                .iter()
                .map(|s| self.fetch_span(url, *s, None, None))
                .collect();
        }
        let abort = Watch::default();
        let parts: Vec<Result<Vec<u8>>> = std::thread::scope(|s| {
            let workers: Vec<_> = spans[1..]
                .iter()
                .map(|span| {
                    let (span, abort) = (*span, &abort);
                    std::thread::Builder::new()
                        .name("rv-fetch".into())
                        .spawn_scoped(s, move || {
                            let r = self.fetch_span(url, span, None, Some(abort));
                            if r.is_err() {
                                abort.stop();
                            }
                            r
                        })
                        .expect("spawning a fetch thread")
                })
                .collect();
            let first = self.fetch_span(url, spans[0], None, Some(&abort));
            if first.is_err() {
                abort.stop();
            }
            let mut parts = vec![first];
            parts.extend(
                workers
                    .into_iter()
                    .map(|w| w.join().expect("fetch thread panicked")),
            );
            parts
        });
        parts.into_iter().collect()
    }

    /// Learn the entity size and validators without downloading anything.
    ///
    /// A one-byte Range GET rather than HEAD: it yields the total size via
    /// Content-Range *and* proves 206 support in one round trip, and it works against
    /// servers that refuse HEAD. Raced across a few endpoints in pooled mode, because it
    /// is the request every run blocks on and the one where a dead proxy shows up.
    ///
    /// Pooled, a race that nobody answered is run again on new circuits, as often as any other
    /// request is tried: a defended or busy onion can need longer than one connect timeout, and
    /// all copies of one race give up at the same moment. An answer, whatever it says, is final.
    pub fn head_like(&self, url: &str) -> Result<(u64, Headers)> {
        let attempts = if self.inner.classic {
            1
        } else {
            self.inner.retries.max(1)
        };
        let mut attempt = 1;
        loop {
            match self.race_head(url) {
                Err(HeadError::NoAnswer(e)) if attempt < attempts => {
                    warn!("no answer yet ({e}); new circuits, attempt {attempt} of {attempts}");
                    std::thread::sleep(Duration::from_secs_f64(1.5 * attempt as f64));
                    attempt += 1;
                }
                Ok(head) => return Ok(head),
                Err(HeadError::NoAnswer(e) | HeadError::Final(e)) => return Err(e),
            }
        }
    }

    fn race_head(&self, url: &str) -> std::result::Result<(u64, Headers), HeadError> {
        let pool = &self.inner.pool;
        let racers = if self.inner.classic {
            1
        } else {
            self.inner.head_race.min(self.daemons())
        };
        let mut held = vec![pool.acquire(&[]).map_err(HeadError::Final)?];
        while held.len() < racers {
            let last = pool.address(*held.last().unwrap()).to_string();
            match pool.try_acquire(std::slice::from_ref(&last), true) {
                Some(l) => held.push(l),
                None => break,
            }
        }
        if held.len() == 1 {
            let r = self.head_once(url, held[0]);
            if matches!(r, Err(HeadError::NoAnswer(_))) {
                self.rotate(held[0]);
            }
            pool.release(held[0]);
            return r;
        }
        let (tx, rx) = mpsc::channel();
        let abort = Arc::new(Watch::default());
        for lane in held {
            let (me, url, abort, tx) = (self.clone(), url.to_string(), abort.clone(), tx.clone());
            std::thread::Builder::new()
                .name("rv-fetch".into())
                .spawn(move || {
                    let _scope = WorkerScope::enter();
                    let r = me.head_once(&url, lane);
                    match &r {
                        Ok(_) => me.inner.pool.mark_alive(lane),
                        Err(e) if !abort.stopped() => {
                            me.inner.pool.mark_dead(lane);
                            if matches!(e, HeadError::NoAnswer(_)) {
                                me.rotate(lane);
                            }
                        }
                        Err(_) => {}
                    }
                    me.inner.pool.release(lane);
                    let _ = tx.send(r);
                })
                .expect("spawning a probe thread");
        }
        drop(tx);
        // What the site itself said counts for more than a copy that never reached it.
        let mut silent = None;
        let mut said = None;
        let outcome = loop {
            match rx.recv() {
                Ok(Ok(head)) => break Some(head),
                Ok(Err(e @ HeadError::NoAnswer(_))) => silent = silent.or(Some(e)),
                Ok(Err(e)) => said = said.or(Some(e)),
                Err(_) => break None,
            }
        };
        abort.stop();
        match outcome {
            Some(head) => Ok(head),
            None => Err(said.or(silent).unwrap_or_else(|| {
                HeadError::Final(Error::transport(format!("could not probe {url}")))
            })),
        }
    }

    /// Neither counted nor accounted: `requests_made` means range requests, and it is
    /// what the listing summary and the byte budgets in the tests are stated in.
    fn head_once(&self, url: &str, lane: usize) -> std::result::Result<(u64, Headers), HeadError> {
        let circuit = self.circuit(lane);
        let (mut resp, effective) = match gate::get(&circuit, url, &[("Range", "bytes=0-0")], None)
        {
            Ok(r) => r,
            // The first request of every run, so it is where a dead proxy or a rejected
            // certificate surfaces. Said plainly rather than as a stack of causes.
            Err(gate::GetError::Request(e)) => {
                let last = matches!(e, RequestError::Tls(_));
                let e = e.into_error(url, &self.inner.verify);
                return Err(if last {
                    HeadError::Final(e)
                } else {
                    HeadError::NoAnswer(e)
                });
            }
            Err(gate::GetError::Gate(e)) => return Err(HeadError::Final(e)),
        };
        drop(circuit);
        read_head(&mut resp, url, &effective).map_err(HeadError::Final)
    }

    /// Open the whole entity as one forward stream, for servers that refuse ranges.
    ///
    /// No seeking, no resuming, one shot from byte zero. The lane stays checked out for
    /// as long as the stream lives.
    pub fn open_stream(&self, url: &str) -> Result<Stream> {
        let lane = self.inner.pool.acquire(&[])?;
        let got = {
            let circuit = self.circuit(lane);
            gate::get(&circuit, url, &[], None)
        };
        let (resp, effective) = match got {
            Ok(r) => r,
            Err(e) => {
                self.inner.pool.release(lane);
                return Err(match e {
                    gate::GetError::Request(e) => e.into_error(url, &self.inner.verify),
                    gate::GetError::Gate(e) => e,
                });
            }
        };
        let fail = |msg: String| {
            self.inner.pool.release(lane);
            Err(Error::transport(msg))
        };
        if resp.status != 200 {
            return fail(format!("HTTP {} streaming {effective}", resp.status));
        }
        let size = match resp.header("content-length") {
            Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                v.parse::<u64>().unwrap_or(0)
            }
            _ => {
                return fail(format!(
                    "{effective} streams without a Content-Length, so there is no way to know how \
                     much is coming or whether it all arrived"
                ))
            }
        };
        Ok(Stream {
            transport: self.clone(),
            lane: Some(lane),
            url: effective,
            size,
            headers: resp.headers.clone(),
            resp,
        })
    }

    /// Opportunistic check for multipart/byteranges. Probed rather than assumed — some
    /// CDN tiers answer a multi-range request with 501.
    pub fn supports_multirange(&self, url: &str, size: u64) -> bool {
        if size < 4096 {
            return false;
        }
        let Ok(lane) = self.inner.pool.acquire(&[]) else {
            return false;
        };
        let range = format!("bytes=0-15,{}-{}", size - 16, size - 1);
        let ok = match self.circuit(lane).get(url, &[("Range", &range)], None) {
            Ok(r) => {
                r.status == 206
                    && r.header("content-type")
                        .is_some_and(|c| c.to_lowercase().contains("multipart/byteranges"))
            }
            Err(_) => false,
        };
        self.inner.pool.release(lane);
        ok
    }
}

/// Why the first request of a run failed.
enum HeadError {
    /// Nobody answered: worth asking again.
    NoAnswer(Error),
    /// The site, its gate or its certificate said no.
    Final(Error),
}

/// One open forward-only transfer of a whole entity. Dropping it releases its lane.
pub struct Stream {
    transport: Transport,
    lane: Option<usize>,
    resp: Response,
    pub url: String,
    pub size: u64,
    pub headers: Headers,
}

impl Stream {
    /// Copy the body into `sink`, booking every byte against the transport as it lands.
    /// `on_block` sees the running total after each block.
    pub fn copy_to(
        &mut self,
        sink: &mut dyn std::io::Write,
        block: usize,
        on_block: &mut dyn FnMut(u64),
    ) -> Result<u64> {
        let t = self.transport.clone();
        let classic = t.inner.classic;
        if !classic {
            t.count_request();
            t.enter_transfer();
        }
        let t0 = Instant::now();
        let mut buf = vec![0u8; block];
        let mut fetched: u64 = 0;
        let result = loop {
            match self.resp.read_chunk(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    fetched += n as u64;
                    t.inflight(n as i64);
                    if let Err(e) = sink.write_all(&buf[..n]) {
                        break Err(Error::Io(e));
                    }
                    on_block(fetched);
                }
                Err(e) => {
                    break Err(Error::transport(format!(
                        "transfer of {} failed: {e}",
                        self.url
                    )))
                }
            }
        };
        t.inflight(-(fetched as i64));
        if classic {
            t.account_classic(fetched, t0.elapsed().as_secs_f64().max(1e-6));
        } else {
            t.account_bytes(fetched);
            t.leave_transfer();
        }
        result.map(|()| fetched)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.resp.read_chunk(buf)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(lane) = self.lane.take() {
            self.transport.inner.pool.release(lane);
        }
    }
}

/// Why a Range request came back 200, said as precisely as the evidence allows.
fn no_ranges(url: &str, effective: &str) -> String {
    if effective != url {
        return format!(
            "{url} is behind a proof-of-work gate, and the URL it grants ({}) serves the whole \
             entity in one stream: it answered a Range request with 200. Gates of this shape hand \
             the file out through the application rather than the web server, so there is no \
             partial content to ask for and no way to resume.",
            effective.split('?').next().unwrap_or(effective)
        );
    }
    format!("server returned 200 for a Range request ({url}); it does not support partial content")
}

/// Written into the headers `head_like` returns when the entity sat behind a gate.
/// rvtree's own annotation, namespaced so it cannot collide with a real header.
pub const GATE_HEADER: &str = "x-rvtree-gate";

/// Turn the answer to a one-byte Range probe into a size and the entity's headers.
fn read_head(resp: &mut Response, url: &str, effective: &str) -> Result<(u64, Headers)> {
    let mut headers = resp.headers.clone();
    if effective != url {
        headers.insert(GATE_HEADER.into(), "proof-of-work".into());
    }
    let server = headers.get("server").cloned().unwrap_or_else(|| "-".into());
    match resp.status {
        206 => {
            let cr = headers.get("content-range").cloned().unwrap_or_default();
            let total = cr.rsplit('/').next().unwrap_or("").trim();
            let Some(total) = digits(total) else {
                return Err(Error::transport(format!(
                    "unparseable Content-Range: {}",
                    crate::util::py_repr(&cr)
                )));
            };
            // One byte was asked for. The second read finds the end, which is what lets the
            // connection be used again; dropping the response discards anything more.
            let mut sink = [0u8; 64];
            if matches!(resp.read_chunk(&mut sink), Ok(1)) {
                let _ = resp.read_chunk(&mut sink);
            }
            info!("{url}: {}, ranges honoured, server {server}", hb(total));
            Ok((total, headers))
        }
        200 => {
            let Some(length) = headers.get("content-length").and_then(|v| digits(v)) else {
                return Err(Error::transport(format!(
                    "{effective} ignored Range and gave no Content-Length either, so nothing can \
                     be learned about it without downloading it"
                )));
            };
            info!(
                "{effective}: {}, ranges NOT honoured, server {server}",
                hb(length)
            );
            Ok((length, headers))
        }
        status => Err(Error::transport(format!("HTTP {status} probing {url}"))),
    }
}

fn digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Confirm the server sent back the range we actually asked for.
pub fn validate_content_range(value: Option<&str>, start: u64, end: u64) -> Result<()> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Err(Error::transport("206 response without Content-Range"));
    };
    let mut spec = value.trim();
    if spec.len() >= 5 && spec[..5].eq_ignore_ascii_case("bytes") {
        spec = spec[5..].trim_start();
    }
    let got = spec.split('/').next().unwrap_or("").trim();
    let parsed = got
        .split_once('-')
        .and_then(|(a, b)| Some((a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?)));
    let Some((got_start, got_end)) = parsed else {
        return Err(Error::transport(format!(
            "unparseable Content-Range: {}",
            crate::util::py_repr(value)
        )));
    };
    if got_start != start || got_end != end {
        return Err(Error::transport(format!(
            "server returned range {got_start}-{got_end}, expected {start}-{end}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_spans_matches_partial_download() {
        assert_eq!(split_spans(0, 0, 4, MIN_SPLIT), vec![(0, 0)]);
        assert_eq!(
            split_spans(0, MIN_SPLIT - 1, 8, MIN_SPLIT),
            vec![(0, MIN_SPLIT - 1)]
        );
        let spans = split_spans(10, 10 + 4 * MIN_SPLIT + 6, 4, MIN_SPLIT);
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[0].0, 10);
        assert_eq!(spans[3].1, 10 + 4 * MIN_SPLIT + 6);
        for w in spans.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0);
        }
        assert!(split_spans(5, 4, 4, MIN_SPLIT).is_empty());
    }

    #[test]
    fn endpoints_parse() {
        assert_eq!(
            parse_endpoint(Some("127.0.0.1:9050")).unwrap().as_deref(),
            Some("socks5h://127.0.0.1:9050")
        );
        assert_eq!(
            parse_endpoint(Some("[::1]:9050")).unwrap().as_deref(),
            Some("socks5h://[::1]:9050")
        );
        assert_eq!(parse_endpoint(Some(" direct ")).unwrap(), None);
        assert!(parse_endpoint(Some("socks5://h:1")).is_err());
        assert!(parse_endpoint(Some("nonsense")).is_err());
    }

    #[test]
    fn content_range_is_checked() {
        assert!(validate_content_range(Some("bytes 0-9/100"), 0, 9).is_ok());
        assert!(validate_content_range(Some("bytes 1-9/100"), 0, 9).is_err());
        assert!(validate_content_range(None, 0, 9).is_err());
        assert!(validate_content_range(Some("bytes x-y/100"), 0, 9).is_err());
    }

    #[test]
    fn late_is_judged_by_where_a_request_is_heading() {
        for (elapsed, got, late) in [
            (2.0, 0, false),
            (9.0, 500_000, false),
            (12.0, 0, true),
            (12.0, 200_000, true),
            (12.0, 500_000, false),
            (50.0, 900_000, false),
            (50.0, 700_000, true),
        ] {
            let said = heading_late(&Race::default(), 10.0, elapsed, got, 1_000_000);
            assert_eq!(said, late, "{elapsed} s, {got} bytes");
        }
    }
}
