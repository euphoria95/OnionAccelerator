//! A pool of circuits, one per lane, with the crawler's own liveness rules:
//! crawler/proxypool.py.
//!
//! Two ideas carry over from the reference's `LanePool`, and the code keeps both:
//!
//! * **Lanes are interleaved across endpoints** (lane `i` serves endpoint `i % E`) and
//!   handed out from one shared cursor, so even a sequential caller rotates across daemons.
//! * **acquire relaxes STRICT -> NO_EXCLUDE -> ANY**, so a retry prefers a different live
//!   daemon, settles for any live one, and when every endpoint is parked still hands back a
//!   stale lane. It takes what is free right now: it does not wait for a better lane that is
//!   busy, which is where it parts from rvtree's `LanePool::acquire`.
//!
//! The rules differ from rvtree's in two more places, which is why this pool keeps its own
//! state rather than reusing `LanePool`. A crawler endpoint is parked after
//! `ENDPOINT_DEATH_STREAK` failures in a row and stays parked until a success brings it back;
//! rvtree parks for a timed back-off.
//!
//! One circuit per lane: each lane is an isolated Tor circuit because Tor keys circuits on the
//! SOCKS username and password (`IsolateSOCKSAuth`). `rotate` gives a lane a new random
//! credential, which is the only way off a dead circuit.

use crate::config::LANE_WAIT_TIMEOUT;
use log::{debug, info, warn};
use pycompat::py_repr;
use rvtree::transport::http::{tls_config, Circuit, Verify};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// "no SOCKS endpoints ...", "no lane became free ...", "pool is closed", or an address that
/// is not host:port. The text is the reference's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolError(pub String);

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PoolError {}

pub struct PoolOptions {
    /// `host:port` of each SOCKS5 daemon.
    pub endpoints: Vec<String>,
    pub circuits_per_endpoint: usize,
    pub user_agents: Vec<String>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub total_timeout: Duration,
    /// The Tor seam. True dials targets directly and keeps the endpoints as mere labels, as
    /// the reference's tests do with their own connector factory. False in production.
    pub direct: bool,
}

/// The user agent of a lane whose caller named none, as the reference sends.
const FALLBACK_UA: &str = "Mozilla/5.0";

/// One SOCKS daemon's counters and liveness. There is one entry per address given, as the
/// reference keeps one `Endpoint` object per address, even when two name the same daemon.
#[derive(Debug, Default)]
struct EndpointState {
    address: String,
    requests: u64,
    failures: u64,
    bytes_in: u64,
    latency_total: f64,
    streak: u32,
}

/// One circuit on one endpoint: the unit that is leased out. Its circuit is replaced on
/// rotation; its index, endpoint and user agent never change.
struct Lane {
    index: usize,
    endpoint: usize,
    user_agent: String,
    circuit: Mutex<Arc<Circuit>>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Constraint {
    Strict,
    NoExclude,
    Any,
}

#[derive(Default)]
struct State {
    endpoints: Vec<EndpointState>,
    /// Addresses parked as dead. Keyed by address, as the reference's `_dead` set is.
    dead: HashSet<String>,
    free: Vec<bool>,
    rotations: Vec<u64>,
    cursor: usize,
    closed: bool,
}

/// Round-robin pool of circuit-isolated lanes.
pub struct CrawlPool {
    lanes: Vec<Lane>,
    state: Mutex<State>,
    cv: Condvar,
    total_timeout: Duration,
}

/// A lane held for one request. Dropping it gives the lane back, which also happens when the
/// holder panics.
pub struct Lease {
    pool: Arc<CrawlPool>,
    lane: usize,
}

impl Lease {
    pub fn lane(&self) -> usize {
        self.lane
    }

    /// Address of the endpoint this lane is on.
    pub fn endpoint(&self) -> String {
        let ep = self.pool.lanes[self.lane].endpoint;
        self.pool.lock().endpoints[ep].address.clone()
    }

    /// The lane's circuit as it is now. A rotation replaces it for the next lease.
    pub fn circuit(&self) -> Arc<Circuit> {
        self.pool.lanes[self.lane]
            .circuit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pool.release(self.lane);
    }
}

impl CrawlPool {
    /// Build `endpoints.len() * circuits_per_endpoint` lanes, each on its own circuit.
    pub fn create(options: PoolOptions) -> Result<Arc<CrawlPool>, PoolError> {
        if options.endpoints.is_empty() {
            return Err(PoolError("no SOCKS endpoints to build a pool from".into()));
        }
        if options.circuits_per_endpoint < 1 {
            return Err(PoolError("circuits_per_endpoint must be >= 1".into()));
        }
        let mut endpoints = Vec::new();
        for address in &options.endpoints {
            validate_address(address)?;
            endpoints.push(EndpointState {
                address: address.clone(),
                ..EndpointState::default()
            });
        }
        let tls = tls_config(&Verify::Off).map_err(|e| PoolError(e.to_string()))?;
        let timeouts = (options.connect_timeout, options.read_timeout);
        let mut lanes = Vec::new();
        for i in 0..endpoints.len() * options.circuits_per_endpoint {
            let endpoint = i % endpoints.len();
            // One UA per lane for the lane's lifetime: a User-Agent that changes on a fixed
            // circuit is itself a distinguishing pattern.
            let user_agent = if options.user_agents.is_empty() {
                FALLBACK_UA.to_string()
            } else {
                options.user_agents[i % options.user_agents.len()].clone()
            };
            let proxy =
                (!options.direct).then(|| format!("socks5h://{}", endpoints[endpoint].address));
            let circuit =
                Circuit::with_label("oa", i, proxy, user_agent.clone(), timeouts, tls.clone())
                    .map_err(|e| PoolError(e.to_string()))?;
            lanes.push(Lane {
                index: i,
                endpoint,
                user_agent,
                circuit: Mutex::new(Arc::new(circuit)),
            });
        }
        info!(
            "circuit pool: {} lane(s) over {} endpoint(s) ({} circuit(s) each)",
            lanes.len(),
            endpoints.len(),
            options.circuits_per_endpoint
        );
        let free = vec![true; lanes.len()];
        let rotations = vec![0; lanes.len()];
        Ok(Arc::new(CrawlPool {
            lanes,
            state: Mutex::new(State {
                endpoints,
                free,
                rotations,
                ..State::default()
            }),
            cv: Condvar::new(),
            total_timeout: options.total_timeout,
        }))
    }

    /// Lanes, not endpoints.
    #[allow(clippy::len_without_is_empty)] // a pool always has a lane
    pub fn len(&self) -> usize {
        self.lanes.len()
    }

    /// How long one request may take in all, body included. Each hop of a redirect chain
    /// gets this to itself, as aiohttp's `ClientTimeout.total` applies per request.
    pub fn total_timeout(&self) -> Duration {
        self.total_timeout
    }

    /// stats.json's "endpoints".
    pub fn stats(&self) -> Vec<Value> {
        self.lock().endpoints.iter().map(endpoint_record).collect()
    }

    /// A one-line per-endpoint request count, for the progress log.
    pub fn balance_line(&self) -> String {
        let st = self.lock();
        st.endpoints
            .iter()
            .map(|e| {
                let mut s = format!("{}={}", e.address, e.requests);
                if e.failures > 0 {
                    s.push_str(&format!("/{}f", e.failures));
                }
                if st.dead.contains(&e.address) {
                    s.push('*');
                }
                s
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }

    /// Check a lane out, avoiding the endpoint `exclude` names if any other lane can serve.
    /// Waits up to `LANE_WAIT_TIMEOUT` for a lane to come free; the error is the reference's.
    pub fn acquire(self: &Arc<Self>, exclude: Option<&str>) -> Result<Lease, PoolError> {
        let deadline = Instant::now() + LANE_WAIT_TIMEOUT;
        let mut st = self.lock();
        loop {
            if st.closed {
                return Err(PoolError("pool is closed".into()));
            }
            for constraint in [Constraint::Strict, Constraint::NoExclude, Constraint::Any] {
                if let Some(lane) = self.pick(&mut st, constraint, exclude) {
                    return Ok(Lease {
                        pool: self.clone(),
                        lane,
                    });
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PoolError(format!(
                    "no lane became free within {:.0}s ({} lane(s), all busy)",
                    LANE_WAIT_TIMEOUT.as_secs_f64(),
                    self.lanes.len()
                )));
            }
            st = self
                .cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// One full turn of the cursor, looking for a free lane that `constraint` accepts.
    fn pick(&self, st: &mut State, constraint: Constraint, exclude: Option<&str>) -> Option<usize> {
        let n = self.lanes.len();
        for _ in 0..n {
            let lane = st.cursor % n;
            st.cursor += 1;
            if !st.free[lane] {
                continue;
            }
            let address = st.endpoints[self.lanes[lane].endpoint].address.as_str();
            if constraint <= Constraint::NoExclude && st.dead.contains(address) {
                continue;
            }
            if constraint == Constraint::Strict && exclude == Some(address) {
                continue;
            }
            st.free[lane] = false;
            return Some(lane);
        }
        None
    }

    fn release(&self, lane: usize) {
        self.lock().free[lane] = true;
        self.cv.notify_all();
    }

    /// Count a request the server answered: its bytes, its latency, and the endpoint is alive.
    pub fn record_success(&self, lease: &Lease, nbytes: u64, elapsed: Duration) {
        let mut st = self.lock();
        let ep = self.lanes[lease.lane].endpoint;
        {
            let state = &mut st.endpoints[ep];
            state.requests += 1;
            state.bytes_in += nbytes;
            state.latency_total += elapsed.as_secs_f64();
        }
        self.mark_alive(&mut st, ep);
    }

    /// Count a failure, and park the endpoint once it has failed `death_streak` times in a row.
    pub fn record_failure(&self, lease: &Lease, death_streak: u32) {
        let mut st = self.lock();
        let ep = self.lanes[lease.lane].endpoint;
        {
            let state = &mut st.endpoints[ep];
            state.requests += 1;
            state.failures += 1;
            state.streak += 1;
        }
        if st.endpoints[ep].streak >= death_streak {
            self.mark_dead(&mut st, ep);
        }
    }

    /// Give the lease's lane a new circuit: a new credential, and the old one is let go.
    pub fn rotate(&self, lease: &Lease) {
        let lane = &self.lanes[lease.lane];
        let old = lane
            .circuit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(fresh) = old.fresh() {
            *lane.circuit.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(fresh);
        }
        let mut st = self.lock();
        st.rotations[lane.index] += 1;
        let count = st.rotations[lane.index];
        let address = st.endpoints[lane.endpoint].address.clone();
        drop(st);
        debug!(
            "lane {} rotated onto a new circuit (endpoint={}, rotation #{})",
            lane.index, address, count
        );
    }

    /// The SOCKS `user:password` each lane presents now; `None` when it dials directly.
    pub fn credentials(&self) -> Vec<Option<String>> {
        self.lanes
            .iter()
            .map(|lane| {
                let circuit = lane
                    .circuit
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                circuit.isolated_proxy.as_deref().and_then(userinfo)
            })
            .collect()
    }

    /// How many times each lane has been rotated.
    pub fn rotations(&self) -> Vec<u64> {
        self.lock().rotations.clone()
    }

    /// The consecutive-failure count of the first endpoint with this address.
    pub fn streak(&self, address: &str) -> Option<u32> {
        let st = self.lock();
        st.endpoints
            .iter()
            .find(|e| e.address == address)
            .map(|e| e.streak)
    }

    pub fn is_parked(&self, address: &str) -> bool {
        self.lock().dead.contains(address)
    }

    /// The endpoint address of each lane, in lane order.
    pub fn lane_endpoints(&self) -> Vec<String> {
        let st = self.lock();
        self.lanes
            .iter()
            .map(|lane| st.endpoints[lane.endpoint].address.clone())
            .collect()
    }

    /// The user agent of each lane, in lane order.
    pub fn user_agents(&self) -> Vec<String> {
        self.lanes
            .iter()
            .map(|lane| lane.user_agent.clone())
            .collect()
    }

    /// Park an endpoint, and say so once: not every failure that lands on it again.
    fn mark_dead(&self, st: &mut State, ep: usize) {
        let address = st.endpoints[ep].address.clone();
        if st.dead.insert(address.clone()) {
            warn!(
                "endpoint {} parked as dead after {} consecutive failure(s)",
                address, st.endpoints[ep].streak
            );
        }
    }

    /// A success clears the streak, and brings a parked endpoint back.
    fn mark_alive(&self, st: &mut State, ep: usize) {
        st.endpoints[ep].streak = 0;
        let address = st.endpoints[ep].address.clone();
        if st.dead.remove(&address) {
            info!("endpoint {} recovered", address);
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `host:port` as the reference parses it: the host may be bracketed IPv6, which the proxy URL
/// needs, so the address is kept whole.
fn validate_address(address: &str) -> Result<(), PoolError> {
    let (host, port) = match address.rfind(':') {
        Some(i) => (&address[..i], &address[i + 1..]),
        None => ("", ""),
    };
    if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PoolError(format!(
            "not a host:port SOCKS endpoint: {}",
            py_repr(address)
        )));
    }
    Ok(())
}

/// The `user:password` of a `scheme://user:password@host:port` proxy URL.
fn userinfo(proxy: &str) -> Option<String> {
    let (_, rest) = proxy.split_once("://")?;
    let (userinfo, _) = rest.rsplit_once('@')?;
    Some(userinfo.to_string())
}

/// One endpoint as stats.json writes it. `mean_latency_s` is rounded as Python's `round(x, 3)`.
fn endpoint_record(e: &EndpointState) -> Value {
    let mean = if e.requests > 0 {
        e.latency_total / e.requests as f64
    } else {
        0.0
    };
    let mut rec = Map::new();
    rec.insert("endpoint".into(), json!(e.address));
    rec.insert("requests".into(), json!(e.requests));
    rec.insert("failures".into(), json!(e.failures));
    rec.insert("bytes_in".into(), json!(e.bytes_in));
    rec.insert("mean_latency_s".into(), json!(round3(mean)));
    Value::Object(rec)
}

/// Python's `round(x, 3)`: the nearest value with three decimals, ties to even on the exact
/// binary value, which is also what Rust's formatter does.
pub fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round3_matches_python() {
        assert_eq!(round3(0.0), 0.0);
        assert_eq!(round3(0.1234), 0.123);
        assert_eq!(round3(0.0625), 0.062); // exact tie: Python rounds to the even digit
        assert_eq!(round3(2.5), 2.5);
    }

    #[test]
    fn endpoint_addresses_are_host_and_port() {
        assert!(validate_address("127.0.0.1:9050").is_ok());
        assert!(validate_address("[::1]:9050").is_ok());
        for bad in ["9050", ":9050", "host:", "host:port", "host:9050x"] {
            let err = validate_address(bad).unwrap_err();
            assert!(
                err.0.starts_with("not a host:port SOCKS endpoint: "),
                "{bad}: {err}"
            );
        }
    }
}
