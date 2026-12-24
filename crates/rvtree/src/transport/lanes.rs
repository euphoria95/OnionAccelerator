//! Lanes: circuits spread over independent SOCKS daemons, and who may take which.
//!
//! Shared by the pooled transport and by the download engine, so that both treat a dead
//! daemon the same way.

use super::http::Circuit;
use crate::error::{Error, Result};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a caller waits for any lane before giving up. Every holder is bounded by its
/// own request timeout, so this only fires if something is genuinely wedged.
const LANE_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

/// A failed endpoint is parked, then let back in: for a second at first, doubling with
/// every failure that follows without a success between them. Parking for good would lose a
/// daemon to one timed-out circuit; not parking at all hands the next range straight back to
/// a daemon that has just refused one.
const PARK_BASE: Duration = Duration::from_secs(1);

const PARK_MAX: Duration = Duration::from_secs(120);

/// One SOCKS5 daemon. Liveness is tracked per endpoint, not per lane.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub address: String,
    pub proxy_url: Option<String>,
    pub user_agent: String,
}

/// One circuit on one endpoint — the unit that is checked out of the pool.
struct Lane {
    endpoint: usize,
    circuit: Mutex<Arc<Circuit>>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Constraint {
    Strict,
    NoExclude,
    Any,
}

struct PoolState {
    free: Vec<bool>,
    /// Address -> (parked until, consecutive failures).
    parked: HashMap<String, (Instant, u32)>,
    idx: usize,
    taken: Vec<u64>,
    /// Classic mode's LIFO stack of free lanes.
    stack: Vec<usize>,
}

/// Round-robin pool of lanes with OnionAccelerator's failover contract.
///
/// `acquire` prefers a live, non-excluded lane; failing that a live one; failing that
/// any lane at all — when every endpoint is parked, a stale retry still beats giving up.
///
/// *Failing that* means there is no such lane, not that they are all busy this instant. A
/// dead daemon's lane is the one that is always idle, because it fails in milliseconds, so a
/// pool that settles for whatever is free hands every retry straight back to it.
pub struct LanePool {
    lanes: Vec<Lane>,
    endpoints: Vec<Endpoint>,
    lifo: bool,
    state: Mutex<PoolState>,
    cv: Condvar,
}

impl LanePool {
    /// `per_endpoint` lanes on each endpoint, each a circuit of its own.
    ///
    /// Interleaved, so consecutive lane indices land on different daemons and a sequential
    /// caller rotates across all of them.
    pub fn over(
        endpoints: Vec<Endpoint>,
        per_endpoint: usize,
        user_agent: impl Fn(usize) -> String,
        timeout: (Duration, Duration),
        tls: &Arc<rustls::ClientConfig>,
    ) -> Result<LanePool> {
        let mut lanes = Vec::new();
        for _ in 0..per_endpoint.max(1) {
            for (e, endpoint) in endpoints.iter().enumerate() {
                let index = lanes.len();
                let circuit = Circuit::new(
                    index,
                    endpoint.proxy_url.clone(),
                    user_agent(index),
                    timeout,
                    tls.clone(),
                )?;
                lanes.push((e, circuit));
            }
        }
        Ok(LanePool::new(lanes, endpoints, false))
    }

    /// `lanes`: the endpoint each one is on, and its circuit. `lifo` is classic mode's stack.
    pub(super) fn new(
        lanes: Vec<(usize, Circuit)>,
        endpoints: Vec<Endpoint>,
        lifo: bool,
    ) -> LanePool {
        let lanes: Vec<Lane> = lanes
            .into_iter()
            .map(|(endpoint, circuit)| Lane {
                endpoint,
                circuit: Mutex::new(Arc::new(circuit)),
            })
            .collect();
        let n = lanes.len();
        LanePool {
            lanes,
            endpoints,
            lifo,
            state: Mutex::new(PoolState {
                free: vec![true; n],
                parked: HashMap::new(),
                idx: 0,
                taken: vec![0; n],
                stack: (0..n).collect(),
            }),
            cv: Condvar::new(),
        }
    }

    #[allow(clippy::len_without_is_empty)] // a pool always has a lane
    pub fn len(&self) -> usize {
        self.lanes.len()
    }

    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    /// How many times each lane has been handed out.
    pub fn taken(&self) -> Vec<u64> {
        self.lock().taken.clone()
    }

    /// Lanes nobody holds.
    pub fn idle(&self) -> usize {
        self.lock().free.iter().filter(|f| **f).count()
    }

    /// The lane's circuit as it is now. A request keeps the one it started on, so a lane can
    /// move to another while an abandoned request still sits in a read on the old one.
    pub fn circuit(&self, lane: usize) -> Arc<Circuit> {
        self.lanes[lane]
            .circuit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Move the lane to a brand-new circuit.
    pub fn rotate(&self, lane: usize) {
        if let Some(fresh) = self.circuit(lane).fresh() {
            *self.lanes[lane]
                .circuit
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Arc::new(fresh);
        }
    }

    /// Address of the endpoint the lane is on.
    pub fn address(&self, lane: usize) -> &str {
        &self.endpoints[self.lanes[lane].endpoint].address
    }

    fn pick(
        &self,
        st: &mut PoolState,
        constraint: Constraint,
        exclude: &[String],
    ) -> Option<usize> {
        if self.lifo {
            let lane = st.stack.pop()?;
            st.free[lane] = false;
            st.taken[lane] += 1;
            return Some(lane);
        }
        let n = self.lanes.len();
        for _ in 0..n {
            let lane = st.idx % n;
            st.idx += 1;
            if !st.free[lane] || !self.suits(st, lane, constraint, exclude) {
                continue;
            }
            st.free[lane] = false;
            st.taken[lane] += 1;
            return Some(lane);
        }
        None
    }

    fn suits(
        &self,
        st: &PoolState,
        lane: usize,
        constraint: Constraint,
        exclude: &[String],
    ) -> bool {
        let address = self.address(lane);
        let parked = || {
            st.parked
                .get(address)
                .is_some_and(|(until, _)| Instant::now() < *until)
        };
        if constraint <= Constraint::NoExclude && parked() {
            return false;
        }
        constraint != Constraint::Strict || !exclude.iter().any(|e| e == address)
    }

    /// Check a lane out, waiting for a good one rather than settling for a bad one.
    pub fn acquire(&self, exclude: &[String]) -> Result<usize> {
        self.acquire_within(exclude, LANE_WAIT_TIMEOUT, false)
    }

    /// [`LanePool::acquire`] with a time limit. `patient` changes only what happens when every
    /// endpoint is parked: wait for the first of them to be let back in, instead of retrying a
    /// parked one at once. The download engine asks for that, because it can sit out a site
    /// that is restarting.
    pub fn acquire_within(
        &self,
        exclude: &[String],
        timeout: Duration,
        patient: bool,
    ) -> Result<usize> {
        let constraints: &[Constraint] = if patient {
            &[Constraint::Strict, Constraint::NoExclude]
        } else {
            &[Constraint::Strict, Constraint::NoExclude, Constraint::Any]
        };
        let deadline = Instant::now() + timeout;
        let mut st = self.lock();
        loop {
            for &constraint in constraints {
                if let Some(lane) = self.pick(&mut st, constraint, exclude) {
                    return Ok(lane);
                }
                if (0..self.lanes.len()).any(|l| self.suits(&st, l, constraint, exclude)) {
                    break; // one exists and is busy: worth waiting for
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::transport(format!(
                    "no lane became free within {}s ({} lane(s), all busy)",
                    timeout.as_secs(),
                    self.lanes.len()
                )));
            }
            // A release wakes this early; the end of a parking has nobody to announce it.
            let wake = st
                .parked
                .values()
                .map(|(until, _)| *until)
                .filter(|until| *until > now)
                .fold(deadline, Instant::min);
            let pause = wake - now + Duration::from_millis(1);
            st = self
                .cv
                .wait_timeout(st, pause)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Take a lane only if one is sitting idle. `strict` refuses to fall back to the
    /// excluded endpoint: a hedge copy down the same daemon races nothing.
    pub fn try_acquire(&self, exclude: &[String], strict: bool) -> Option<usize> {
        let mut st = self.lock();
        let constraints: &[Constraint] = if strict {
            &[Constraint::Strict]
        } else {
            &[Constraint::Strict, Constraint::NoExclude]
        };
        constraints
            .iter()
            .find_map(|c| self.pick(&mut st, *c, exclude))
    }

    pub fn release(&self, lane: usize) {
        let mut st = self.lock();
        st.free[lane] = true;
        if self.lifo {
            st.stack.push(lane);
        }
        drop(st);
        // All of them: waiters differ in what they will accept.
        self.cv.notify_all();
    }

    pub fn mark_dead(&self, lane: usize) {
        let address = self.address(lane).to_string();
        let now = Instant::now();
        let mut st = self.lock();
        let (until, strikes) = st.parked.get(&address).copied().unwrap_or((now, 0));
        if now < until {
            return; // several lanes on one daemon reporting the same incident
        }
        let pause = PARK_BASE.saturating_mul(1 << strikes.min(16)).min(PARK_MAX);
        st.parked.insert(address, (now + pause, strikes + 1));
    }

    pub fn mark_alive(&self, lane: usize) {
        if self.lock().parked.remove(self.address(lane)).is_some() {
            self.cv.notify_all();
        }
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}
