//! The index, fed from a running job's event stream. index/live.py.
//!
//! The same ingester as the offline path, attached to `--stream` the way a keyword matcher
//! attaches to it, and it takes over the two things such a script gets wrong:
//!
//! * **Reconnecting from where it stopped.** A dropped socket resumes with `since=<last seq>`,
//!   so a laptop that slept through twenty minutes of a crawl still gets them, provided the
//!   run's replay buffer still holds them. A cursor belongs to one run: if a different run
//!   answers on the same port, it is started from its first event, because carrying seq 4812
//!   across would skip its first 4812 findings and report nothing missing.
//! * **Gaps.** A consumer that falls behind loses events, and the run says how many
//!   (`stream.gap`). An index with a silent hole in it is worse than none, so a gap is counted
//!   and, when the run's own output directory can be read -- named with `reconcile`, or
//!   announced by the run's /status -- that directory is ingested after the run stops. It is
//!   complete (the stream's contract is that `data` is the record on disk), and ingest is
//!   idempotent, so it fills exactly the holes. Without it the loss is reported loudly with
//!   the command that mends it; it is never swallowed.

use crate::ingest::{ingest_dir, IngestError, Ingester};
use crate::rules::RuleSet;
use crate::store::Index;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::time::{Duration, Instant};

/// Everything the index records; `stream.*` control lines are delivered whatever the filter.
pub const KINDS: &str = "crawl.dir,crawl.file,tree,run,download.done";
/// The run heartbeats every 60 s by default; silence past 2.5x is a dead socket.
pub const READ_TIMEOUT: Duration = Duration::from_secs(150);
pub const DEFAULT_RETRIES: u32 = 10;

/// The stream cannot be used: refused, unauthorised or unreachable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamError(pub String);

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamError {}

/// Why following stopped: the stream itself, or the index.
#[derive(Debug)]
pub enum LiveError {
    Stream(StreamError),
    Db(rusqlite::Error),
    Ingest(IngestError),
}

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LiveError::Stream(e) => write!(f, "{e}"),
            LiveError::Db(e) => write!(f, "{e}"),
            LiveError::Ingest(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LiveError {}

impl From<rusqlite::Error> for LiveError {
    fn from(e: rusqlite::Error) -> LiveError {
        LiveError::Db(e)
    }
}

impl From<IngestError> for LiveError {
    fn from(e: IngestError) -> LiveError {
        LiveError::Ingest(e)
    }
}

/// What following did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveSummary {
    pub runs: Vec<String>,
    pub events: i64,
    pub gaps: i64,
    pub lost: i64,
    pub reconnects: i64,
    pub reconciled: Vec<String>,
    pub skipped: i64,
}

/// How to follow. `since` is the sequence number to start after; `retries` is how many
/// reconnects in a row are allowed before giving up.
pub struct FollowOptions<'a> {
    pub token: Option<&'a str>,
    pub rules: &'a RuleSet,
    pub reconcile: Option<&'a str>,
    pub keep_following: bool,
    pub since: i64,
    pub poll: Duration,
    pub retries: Option<u32>,
}

impl<'a> FollowOptions<'a> {
    pub fn new(rules: &'a RuleSet) -> FollowOptions<'a> {
        FollowOptions {
            token: None,
            rules,
            reconcile: None,
            keep_following: false,
            since: 0,
            poll: Duration::from_secs(3),
            retries: None,
        }
    }
}

/// What reading one connection came to.
enum Flow {
    /// Take the next event.
    Next,
    /// A different run is on the stream: reconnect from its first event.
    Restart,
    /// The run has stopped and the caller does not keep following.
    Finish,
}

/// Why one connection ended: the link (retried), or something that must stop everything.
enum Link {
    Retry(String),
    Fatal(LiveError),
}

/// Python's truth value of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `int(data.get("lost") or 0)`: what a gap says it lost, read the way Python reads it.
fn lost_count(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => pycompat::py_int(s).unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

/// A GET with the bearer token, if there is one. Timeouts are the agent's: a socket that
/// goes quiet for `timeout` is a dead one, as `urlopen(timeout=...)` reads it.
fn request(timeout: Duration, url: &str, token: Option<&str>) -> ureq::Request {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .build();
    let req = agent.get(url);
    match token.filter(|t| !t.is_empty()) {
        Some(t) => req.set("Authorization", &format!("Bearer {t}")),
        None => req,
    }
}

/// Decoded events from ONE connection. Returns when it ends; `Link::Retry` when it breaks.
///
/// Reconnection is the caller's: it alone knows the cursor and whether the run changed.
fn read_events(
    base: &str,
    token: Option<&str>,
    since: i64,
    handle: &mut dyn FnMut(Value) -> Result<Flow, LiveError>,
) -> Result<Flow, Link> {
    let query = pycompat::urlencode(&[("kinds", KINDS.to_string()), ("since", since.to_string())]);
    let url = format!("{}/events?{query}", base.trim_end_matches('/'));
    let response = match request(READ_TIMEOUT, &url, token).call() {
        Ok(response) => response,
        Err(ureq::Error::Status(code, response)) => {
            let mut body = Vec::new();
            let _ = response.into_reader().take(200).read_to_end(&mut body);
            let detail: String = String::from_utf8_lossy(&body)
                .trim()
                .chars()
                .take(200)
                .collect();
            let hint = if code == 401 || code == 403 {
                " (a token is required: --token)"
            } else {
                ""
            };
            return Err(Link::Fatal(LiveError::Stream(StreamError(format!(
                "{url}: HTTP {code}{hint}: {detail}"
            )))));
        }
        Err(ureq::Error::Transport(t)) => return Err(Link::Retry(t.to_string())),
    };
    let mut reader = BufReader::new(response.into_reader());
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) => return Ok(Flow::Next),
            Ok(_) => {}
            Err(e) => return Err(Link::Retry(e.to_string())),
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // A line that is not JSON is skipped, as the reference skips it.
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match handle(event).map_err(Link::Fatal)? {
            Flow::Next => {}
            other => return Ok(other),
        }
    }
}

/// `_out_dir`: where the run says it writes its artefacts, from its /status.
pub fn out_dir(base: &str, token: Option<&str>) -> Option<String> {
    let url = format!("{}/status", base.trim_end_matches('/'));
    let body = request(Duration::from_secs(10), &url, token).call().ok()?;
    let mut text = String::new();
    body.into_reader().read_to_string(&mut text).ok()?;
    let status: Value = serde_json::from_str(&text).ok()?;
    match status.get("run") {
        Some(Value::Object(run)) => run
            .get("out_dir")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// The state one follow carries across connections.
struct State<'a> {
    ix: &'a Index,
    ing: Ingester<'a>,
    summary: LiveSummary,
    run_id: Option<String>,
    run_gaps: HashMap<Option<String>, i64>,
    cursor: i64,
    /// Reconnects in a row that found nothing; any event resets it.
    failures: u32,
    last_flush: Instant,
}

/// Index a run as it happens, until it stops (or forever with `keep_following`).
pub fn follow(
    ix: &Index,
    base_url: &str,
    opts: &FollowOptions<'_>,
) -> Result<LiveSummary, LiveError> {
    let mut st = State {
        ix,
        ing: Ingester::new(ix, opts.rules),
        summary: LiveSummary::default(),
        run_id: None,
        run_gaps: HashMap::new(),
        cursor: opts.since,
        failures: 0,
        last_flush: Instant::now(),
    };
    let limit = opts.retries.unwrap_or(DEFAULT_RETRIES);
    let outcome = loop {
        let result = read_events(base_url, opts.token, st.cursor, &mut |event| {
            handle_event(&mut st, base_url, opts, event)
        });
        match result {
            Ok(Flow::Restart) => continue,
            Ok(Flow::Finish) => break Ok(()),
            Ok(Flow::Next) => {
                // The stream closed cleanly without a run.stop: the run is over (or the server
                // went down). Either way there is nothing more to wait for, unless following.
                if !opts.keep_following {
                    break mend_and_flush(&mut st, base_url, opts);
                }
                std::thread::sleep(opts.poll);
            }
            Err(Link::Fatal(e)) => break Err(e),
            Err(Link::Retry(why)) => {
                st.failures += 1;
                st.summary.reconnects += 1;
                if let Err(e) = st.ing.flush() {
                    break Err(LiveError::Db(e));
                }
                if st.failures > limit {
                    break Err(LiveError::Stream(StreamError(format!(
                        "cannot connect to {base_url}: {why}"
                    ))));
                }
                log::warn!(
                    "disconnected ({why}); retrying in {:.0}s from seq {}",
                    opts.poll.as_secs_f64(),
                    st.cursor
                );
                std::thread::sleep(opts.poll);
            }
        }
    };
    let flushed = st.ing.flush().map_err(LiveError::Db);
    outcome?;
    flushed?;
    Ok(st.summary)
}

/// One event off the stream.
fn handle_event(
    st: &mut State<'_>,
    base_url: &str,
    opts: &FollowOptions<'_>,
    event: Value,
) -> Result<Flow, LiveError> {
    // Findings carry the run on the envelope; the control lines do not, and stream.hello names
    // it in its data -- which is the first line, and so the one that tells a gap or a stop
    // which run it belongs to.
    st.failures = 0;
    let payload = match event.get("data") {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => Value::Object(Default::default()),
    };
    // `event.get("run") or payload.get("run")`: the first if it is truthy, whatever its type.
    let named = match event.get("run").filter(|v| truthy(v)) {
        Some(run) => run.as_str().map(str::to_string),
        None => payload
            .get("run")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    if let Some(named) = named.filter(|n| !n.is_empty() && st.run_id.as_deref() != Some(n.as_str()))
    {
        let mut restart = false;
        if st.run_id.is_some() {
            log::warn!(
                "a different run ({named}) is now on this stream; starting it from its first event"
            );
            st.cursor = 0;
            restart = true;
        }
        st.run_id = Some(named);
        if restart {
            return Ok(Flow::Restart);
        }
    }
    if let Some(seq) = event.get("seq").and_then(Value::as_i64) {
        st.cursor = seq;
    }
    let kind = event
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind == "stream.gap" {
        let lost = lost_count(payload.get("lost"));
        st.summary.gaps += 1;
        st.summary.lost += lost;
        *st.run_gaps.entry(st.run_id.clone()).or_insert(0) += lost;
        log::warn!(
            "lost {} event(s): this index fell behind the run; the run's own directory is complete",
            payload
                .get("lost")
                .map_or("None".to_string(), |v| v.to_string())
        );
        return Ok(Flow::Next);
    }
    if kind.starts_with("stream.") {
        return Ok(Flow::Next);
    }
    st.summary.events += 1;
    let job = st.run_id.clone().unwrap_or_default();
    if !st.ing.apply(&job, &kind, &payload)? {
        st.summary.skipped += 1;
    }
    if let Some(run) = st.run_id.as_ref() {
        if !st.summary.runs.contains(run) && kind != "download.done" {
            st.summary.runs.push(run.clone());
        }
    }
    if st.last_flush.elapsed() > Duration::from_secs(2) {
        st.ing.flush()?;
        st.last_flush = Instant::now();
    }
    if kind == "run.stop" {
        st.ing.flush()?;
        mend(
            st.ix,
            base_url,
            opts,
            st.run_id.clone(),
            &st.run_gaps,
            &mut st.summary,
        )?;
        if !opts.keep_following {
            return Ok(Flow::Finish);
        }
    }
    Ok(Flow::Next)
}

/// The stream ended for good: flush, mend, and report.
fn mend_and_flush(
    st: &mut State<'_>,
    base_url: &str,
    opts: &FollowOptions<'_>,
) -> Result<(), LiveError> {
    st.ing.flush()?;
    mend(
        st.ix,
        base_url,
        opts,
        st.run_id.clone(),
        &st.run_gaps,
        &mut st.summary,
    )
}

/// After a run that lost events, read its directory so the index has everything.
fn mend(
    ix: &Index,
    base: &str,
    opts: &FollowOptions<'_>,
    run_id: Option<String>,
    run_gaps: &HashMap<Option<String>, i64>,
    summary: &mut LiveSummary,
) -> Result<(), LiveError> {
    let lost = run_gaps.get(&run_id).copied().unwrap_or(0);
    if lost == 0 {
        return Ok(());
    }
    let where_ = opts
        .reconcile
        .filter(|r| !r.is_empty())
        .map(str::to_string)
        .or_else(|| out_dir(base, opts.token));
    match where_ {
        Some(dir) if std::path::Path::new(&dir).is_dir() => {
            ingest_dir(ix, &dir, opts.rules)?;
            log::info!("mended {lost} lost event(s) from {dir}");
            summary.reconciled.push(dir);
        }
        other => {
            log::error!(
                "run {} lost {lost} event(s) and its directory {} cannot be read here; once it can, \
                 run:  --mode index ingest <that directory>  (idempotent)",
                run_id.as_deref().unwrap_or("None"),
                other.as_deref().unwrap_or("is unknown")
            );
        }
    }
    Ok(())
}
