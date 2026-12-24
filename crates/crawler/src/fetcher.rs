//! One HTTP request over one circuit, and what to conclude from how it went:
//! crawler/fetcher.py.
//!
//! Tor turns error handling from a formality into the main event. A request can fail because
//! the onion is down, because its descriptor could not be fetched, because the circuit died
//! halfway through the body, because an exit is overloaded, or because the service itself is
//! rate-limiting, and the right response differs in each case. Retrying down a circuit that has
//! gone away is pure waste; rotating onto a new circuit because of a 404 is worse.
//!
//! So every outcome is reduced to one of five verdicts, and the worker in crawl.rs does nothing
//! but act on the verdict. The classification lives here, in one place, where it can be read and
//! argued with.

mod charset;
mod codec_aliases;

use crate::config::{
    BACKOFF_BASE, BACKOFF_CAP, ENDPOINT_DEATH_STREAK, MAX_RETRY_AFTER, READ_CHUNK,
};
use crate::job::Job;
use crate::listing::PageRequest;
use crate::proxypool::{CrawlPool, Lease, PoolError};
use crate::urlnorm::normalize_url;
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use log::debug;
use pycompat::{py_int, py_strip, urlsplit};
use rvtree::transport::http::{Circuit, Failure, Outgoing, Reply};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::io::{self, Read};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Tor's ExtendedErrors SOCKS replies (tor(1), SocksPort ExtendedErrors): what went wrong on
/// the *onion's* side of the connection. The daemon only sends them when the SocksPort asks
/// for them, and otherwise says 'host unreachable' for all of them. Mirrored in the download
/// modes' table, which cannot import this crate; the tests keep the two equal.
pub const TOR_SOCKS_REPLIES: &[(u8, &str)] = &[
    (0xF0, "onion descriptor not found"),
    (0xF1, "onion descriptor invalid"),
    (0xF2, "onion introduction failed"),
    (0xF3, "onion rendezvous failed"),
    (0xF4, "onion client authorization missing"),
    (0xF5, "onion client authorization wrong"),
    (0xF6, "invalid onion address"),
    (0xF7, "onion introduction timed out"),
];

/// Nothing will change on a retry: the address is malformed, its descriptor is broken, or it
/// wants credentials this crawler does not have.
const ONION_PERMANENT: &[u8] = &[0xF1, 0xF4, 0xF5, 0xF6];

/// The service is offline or overloaded. A new circuit changes nothing, because the fault is at
/// the far end, so these back off rather than spend a rotation. Not DROP: a missing descriptor is
/// also what an HSDir churn, or a service that restarted a minute ago, looks like.
const ONION_BACKOFF: &[u8] = &[0xF0, 0xF2, 0xF7];

// 0xF3, a failed rendezvous, is the one a fresh circuit can fix: it rotates.

/// Redirects followed per fetch.
pub const MAX_REDIRECTS: usize = 5;

/// Bodies worth handing to the parser. Anything else is a file that happened to be linked from a
/// listing, and reading it whole over Tor would be a waste of a circuit. A prefix match, as the
/// reference's `startswith` is.
const PARSEABLE: &[&str] = &[
    "text/html",
    "application/xhtml",
    "text/plain",
    "application/json",
    "text/json",
    "application/xml",
    "text/xml",
];

/// Statuses that mean "the server is there, but not now".
const TRANSIENT_STATUS: &[u16] = &[408, 425, 429, 502, 503, 504, 522, 523, 524];

/// Statuses that mean "this URL, definitively, no".
const PERMANENT_STATUS: &[u16] = &[400, 401, 402, 403, 404, 405, 410, 414, 451];

const REDIRECT_STATUS: &[u16] = &[301, 302, 303, 307, 308];

/// The headers of the reference's session, in the order aiohttp writes them.
const SESSION_HEADERS: &[(&str, &str)] = &[
    (
        "Accept",
        "text/html,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8",
    ),
    ("Accept-Language", "en-US,en;q=0.9"),
    ("Connection", "keep-alive"),
];

/// What aiohttp advertises and decodes in this environment: `gzip` and `deflate` always, `zstd`
/// because the interpreter has the zstd module, and no `br`, which needs the brotli package.
const ACCEPT_ENCODING: &str = "gzip, deflate, zstd";

/// What the worker should do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A body worth parsing.
    Ok,
    /// Reached it, but it is a file, not a listing.
    Leaf,
    /// Transient: back off and try again, preferably elsewhere.
    Retry,
    /// The circuit is gone: rebuild the lane, then retry.
    Rotate,
    /// Permanent: record it and move on.
    Drop,
}

impl Verdict {
    pub fn value(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Leaf => "leaf",
            Verdict::Retry => "retry",
            Verdict::Rotate => "rotate",
            Verdict::Drop => "drop",
        }
    }
}

/// Everything one attempt produced, successful or not.
#[derive(Clone, Debug)]
pub struct FetchResult {
    pub verdict: Verdict,
    pub url: String,
    pub final_url: Option<String>,
    pub status: Option<u16>,
    pub content_type: String,
    pub body: Option<String>,
    pub nbytes: u64,
    pub elapsed: Duration,
    pub error: Option<String>,
    pub retry_after: Option<f64>,
    /// Address of the endpoint that carried it.
    pub endpoint: Option<String>,
    pub lane_index: Option<usize>,
    pub retry_budget: Option<usize>,
    /// Set when tor answered with an ExtendedErrors code.
    pub socks_reply: Option<u8>,
    pub headers: Vec<(String, String)>,
}

impl FetchResult {
    /// A result with its verdict, URL and error, and nothing else.
    fn bare(verdict: Verdict, url: &str, error: Option<String>) -> FetchResult {
        FetchResult {
            verdict,
            url: url.to_string(),
            final_url: None,
            status: None,
            content_type: String::new(),
            body: None,
            nbytes: 0,
            elapsed: Duration::ZERO,
            error,
            retry_after: None,
            endpoint: None,
            lane_index: None,
            retry_budget: None,
            socks_reply: None,
            headers: Vec::new(),
        }
    }

    /// The fields of dirs.jsonl and failed.jsonl that come from the fetch, in order.
    pub fn as_record(&self) -> Map<String, Value> {
        let mut rec = Map::new();
        rec.insert("url".into(), Value::from(self.url.as_str()));
        rec.insert("final_url".into(), opt_str(&self.final_url));
        rec.insert(
            "status".into(),
            self.status.map_or(Value::Null, Value::from),
        );
        rec.insert(
            "content_type".into(),
            Value::from(self.content_type.as_str()),
        );
        rec.insert("bytes".into(), Value::from(self.nbytes));
        rec.insert("elapsed_ms".into(), Value::from(round_ms(self.elapsed)));
        rec.insert("verdict".into(), Value::from(self.verdict.value()));
        rec.insert("error".into(), opt_str(&self.error));
        rec.insert("endpoint".into(), opt_str(&self.endpoint));
        rec
    }
}

fn opt_str(v: &Option<String>) -> Value {
    v.as_deref().map_or(Value::Null, Value::from)
}

/// Python's `round(seconds * 1000)`: ties to even.
fn round_ms(elapsed: Duration) -> i64 {
    (elapsed.as_secs_f64() * 1000.0).round_ties_even() as i64
}

/// Fetches one directory listing per call, over a leased circuit.
pub struct Fetcher {
    pool: Arc<CrawlPool>,
    max_page_bytes: usize,
}

/// Why one attempt produced no result. Each kind is classified in one place, `classify`, and
/// the error text starts with the exception class the reference would raise for the same
/// failure, because the verdict follows from that class.
enum Problem {
    /// Failed before the response head arrived.
    Head(Failure),
    /// The body broke off, or the connection failed while it was being read.
    Body(io::Error),
    /// Body bytes that are not valid for their Content-Encoding: aiohttp raises this as a payload
    /// error, which rotates.
    Coding(String),
    /// A deflate body that ends before its stream does. aiohttp raises a client response error for
    /// it, which retries.
    Truncated(String),
    /// A Content-Encoding this interpreter cannot decode at all (br). aiohttp fails the response
    /// with a client response error before reading the body, which retries.
    Response(String),
    /// A value the reference rejects with ValueError: a URL that does not parse.
    Value(String),
}

/// The message of the error a read gets when the hop's total deadline has passed. The
/// reference raises `TimeoutError` for this, not the socket timeout, so the two must be told apart.
const TOTAL_TIMEOUT_MESSAGE: &str = "total timeout reached while reading";

/// What reading a body came to.
enum Body {
    /// All of it, decoded, with the count of bytes it took to get there.
    Full { bytes: Vec<u8>, nbytes: u64 },
    /// Past the cap. The count is what had been read when the cap was passed.
    TooBig { nbytes: u64 },
}

impl Fetcher {
    pub fn new(pool: Arc<CrawlPool>, max_page_bytes: usize) -> Fetcher {
        Fetcher {
            pool,
            max_page_bytes,
        }
    }

    /// Fetch `job`, following same-host redirects, and classify the outcome. `exclude` is the
    /// address of the endpoint that failed this job last time; the pool avoids it if it can,
    /// which is the difference between retrying a dead daemon three times and getting the page.
    /// Err is the pool's: no lane became free, or the pool is closed.
    pub fn fetch(&self, job: &Job, exclude: Option<&str>) -> Result<FetchResult, PoolError> {
        let started = Instant::now();
        let lease: Lease = self.pool.acquire(exclude)?;
        let circuit = lease.circuit();
        let mut result = match self.request(&circuit, &job.fetch()) {
            Ok(result) => result,
            Err(problem) => classify(problem, &job.url),
        };
        result.elapsed = started.elapsed();
        result.endpoint = Some(lease.endpoint());
        result.lane_index = Some(lease.lane());

        // A DROP means the *server* answered -- 404, 403, an off-host redirect. That proves the
        // circuit works, so like a success it counts in the endpoint's favour. Only RETRY and
        // ROTATE are the transport's fault.
        match result.verdict {
            Verdict::Ok | Verdict::Leaf | Verdict::Drop => {
                self.pool
                    .record_success(&lease, result.nbytes, result.elapsed);
            }
            // An ExtendedErrors reply counts neither way. It proves the daemon is alive, but it
            // moved no bytes; counting it as a failure is how a dead onion used to park every
            // healthy daemon in the pool, one streak at a time.
            _ if result.socks_reply.is_none() => {
                self.pool.record_failure(&lease, ENDPOINT_DEATH_STREAK);
            }
            _ => {}
        }
        if result.verdict == Verdict::Rotate {
            self.pool.rotate(&lease);
        }

        debug!(
            "job={} lane={} endpoint={} depth={} attempt={} status={} bytes={} ms={} verdict={} url={}{}",
            (std::ptr::from_ref(job) as usize) % 100_000,
            lease.lane(),
            result.endpoint.as_deref().unwrap_or("-"),
            job.depth,
            job.attempt,
            result.status.map_or_else(|| "None".to_string(), |s| s.to_string()),
            result.nbytes,
            round_ms(result.elapsed),
            result.verdict.value(),
            job.url,
            result
                .error
                .as_ref()
                .map_or_else(String::new, |e| format!(" error={e}")),
        );
        Ok(result)
    }

    /// Send `request`, following redirects by hand so every hop is visible and checked.
    ///
    /// Not a plain GET: a listing is not always one. A WebDAV collection is a PROPFIND, and half
    /// the file managers worth crawling answer a POST whose body says which directory is wanted.
    /// The redirect handling, the size cap and the verdict taxonomy are the same either way; only
    /// the verb and the body change, and a redirect is re-sent with both, because a 307 that
    /// turned a POST into a GET would fetch the wrong thing and report success.
    fn request(&self, circuit: &Circuit, request: &PageRequest) -> Result<FetchResult, Problem> {
        let url = request.url.as_str();
        let mut current = request.url.clone();
        let headers = request_headers(request);
        for hop in 0..=MAX_REDIRECTS {
            let hop_deadline = Instant::now() + self.pool.total_timeout();
            let mut reply = send(circuit, request, &current, &headers, hop_deadline)
                .map_err(|failure| at_deadline(failure, hop_deadline))?;
            let status = reply.status;
            if response_has_body(&request.method, status)
                && content_coding(&reply).as_deref() == Some("br")
            {
                // aiohttp builds its brotli decoder while the head is parsed, and this
                // interpreter has no brotli: the response fails before its status is seen.
                return Err(Problem::Response(
                    "400, message='Can not decode content-encoding: brotli (br). Please install `Brotli`'"
                        .into(),
                ));
            }
            let content_type = py_strip(
                reply
                    .header("content-type")
                    .unwrap_or("")
                    .split(';')
                    .next()
                    .unwrap_or(""),
            )
            .to_string();

            if REDIRECT_STATUS.contains(&status) {
                let location = reply.header("location").unwrap_or("").to_string();
                if location.is_empty() {
                    let mut out = FetchResult::bare(
                        Verdict::Drop,
                        url,
                        Some("redirect without Location".into()),
                    );
                    out.status = Some(status);
                    return Ok(out);
                }
                let target = normalize(&yarl_join(&current, &location).map_err(Problem::Value)?)?;
                if netloc(&target)? != netloc(&normalize(&current)?)? {
                    // Following an off-host redirect would walk the crawl off the tree, and on Tor
                    // it can walk it onto the clearnet entirely.
                    let mut out =
                        FetchResult::bare(Verdict::Drop, url, Some("off-host redirect".into()));
                    out.final_url = Some(target);
                    out.status = Some(status);
                    return Ok(out);
                }
                debug!("redirect {status} {current} -> {target} (hop {})", hop + 1);
                current = target;
                continue;
            }

            if TRANSIENT_STATUS.contains(&status) {
                let mut out = status_result(
                    Verdict::Retry,
                    url,
                    &current,
                    status,
                    content_type,
                    Some(format!("HTTP {status}")),
                );
                out.retry_after = retry_after(reply.header("retry-after"));
                return Ok(out);
            }
            if PERMANENT_STATUS.contains(&status) {
                return Ok(status_result(
                    Verdict::Drop,
                    url,
                    &current,
                    status,
                    content_type,
                    Some(format!("HTTP {status}")),
                ));
            }
            if status >= 500 {
                // An unrecognised 5xx gets exactly one more chance: it is more often a broken
                // application than an overloaded one.
                let mut out = status_result(
                    Verdict::Retry,
                    url,
                    &current,
                    status,
                    content_type,
                    Some(format!("HTTP {status}")),
                );
                out.retry_budget = Some(1);
                return Ok(out);
            }
            if status >= 400 {
                return Ok(status_result(
                    Verdict::Drop,
                    url,
                    &current,
                    status,
                    content_type,
                    Some(format!("HTTP {status}")),
                ));
            }

            if !PARSEABLE.iter().any(|p| content_type.starts_with(p)) {
                // Don't pull the body: this is a file, and the listing already told us everything
                // we wanted to know about it. The reply is dropped unread, as aiohttp's is.
                let mut out =
                    status_result(Verdict::Leaf, url, &current, status, content_type, None);
                out.nbytes = declared_length(&reply);
                return Ok(out);
            }

            let fields: Vec<(String, String)> = reply
                .fields()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let charset = reply
                .header("content-type")
                .and_then(charset::charset_of)
                .unwrap_or_else(|| "utf-8".into());
            return Ok(
                match self.read_body(&mut reply, &request.method, status, hop_deadline)? {
                    Body::Full { bytes, nbytes } => {
                        let mut out =
                            status_result(Verdict::Ok, url, &current, status, content_type, None);
                        out.body = Some(charset::decode(&bytes, &charset));
                        out.nbytes = nbytes;
                        out.headers = fields;
                        out
                    }
                    // Not a leaf: a leaf is recorded as a *file*, and a directory whose listing
                    // outgrew the cap would then land in the manifest as one -- its subtree silently
                    // missing and --download fetching its HTML. A failure says what happened and how
                    // to undo it.
                    Body::TooBig { nbytes } => {
                        let mut out = status_result(
                            Verdict::Drop,
                            url,
                            &current,
                            status,
                            content_type,
                            Some(format!(
                                "page over --max-page-bytes ({}); raise it to read this directory",
                                self.max_page_bytes
                            )),
                        );
                        out.nbytes = nbytes;
                        out
                    }
                },
            );
        }
        let mut out = FetchResult::bare(
            Verdict::Drop,
            url,
            Some(format!("more than {MAX_REDIRECTS} redirects")),
        );
        out.final_url = Some(current);
        Ok(out)
    }

    /// Read the decoded body, up to `max_page_bytes`. The cap is checked after each read, as the
    /// reference checks it after each chunk, so `nbytes` counts what was read, not what the server
    /// sent.
    fn read_body(
        &self,
        reply: &mut Reply,
        method: &str,
        status: u16,
        deadline: Instant,
    ) -> Result<Body, Problem> {
        if !response_has_body(method, status) {
            return Ok(Body::Full {
                bytes: Vec::new(),
                nbytes: 0,
            });
        }
        let coding = content_coding(reply);
        let fault: Fault = Rc::default();
        let raw = Tap {
            inner: reply.body(),
            fault: fault.clone(),
            deadline,
        };
        let mut bytes = Vec::new();
        match decode_into(
            coding.as_deref(),
            raw,
            &fault,
            self.max_page_bytes,
            &mut bytes,
        )? {
            Extent::Done(nbytes) => Ok(Body::Full { bytes, nbytes }),
            Extent::Over(nbytes) => Ok(Body::TooBig { nbytes }),
        }
    }
}

/// A hop that failed before its head arrived. A timeout once the total deadline has passed is
/// that deadline's, as it is for a body: see [`Tap`].
fn at_deadline(failure: Failure, deadline: Instant) -> Problem {
    match failure {
        Failure::Timeout(_) if Instant::now() >= deadline => Problem::Body(io::Error::new(
            io::ErrorKind::TimedOut,
            TOTAL_TIMEOUT_MESSAGE,
        )),
        other => Problem::Head(other),
    }
}

/// Turn a failed attempt into the verdict the worker acts on.
///
/// The distinction that matters is *retry here* versus *retry somewhere else*. A timeout may just
/// be a slow onion, so it is worth another go on a fresh lane. A dead circuit, a SOCKS-level
/// refusal or a mid-body disconnect will keep failing the same way until the circuit is rebuilt,
/// so those rotate first.
fn classify(problem: Problem, url: &str) -> FetchResult {
    let (verdict, error) = match problem {
        Problem::Head(failure) => return classify_head(failure, url),
        Problem::Body(err) => classify_body(&err),
        Problem::Coding(coding) => (
            Verdict::Rotate,
            format!(
                "ClientPayloadError: 400, message:\n  Can not decode content-encoding: {coding}"
            ),
        ),
        Problem::Truncated(coding) => (
            Verdict::Retry,
            format!("ClientResponseError: 400, message='{coding}'"),
        ),
        Problem::Response(text) => (Verdict::Retry, format!("ClientResponseError: {text}")),
        Problem::Value(text) => (Verdict::Drop, format!("ValueError: {text}")),
    };
    FetchResult::bare(verdict, url, Some(error))
}

/// A body read that failed. The total deadline is a retry; a socket read timeout is a retry too;
/// a body that stops under the connection is a payload the server did not finish, so the lane
/// rotates.
fn classify_body(err: &io::Error) -> (Verdict, String) {
    if err.kind() == io::ErrorKind::TimedOut && err.to_string() == TOTAL_TIMEOUT_MESSAGE {
        return (Verdict::Retry, "TimeoutError:".into());
    }
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => (
            Verdict::Retry,
            "SocketTimeoutError: Timeout on reading data from socket".into(),
        ),
        _ => (
            Verdict::Rotate,
            "ClientPayloadError: Response payload is not completed".into(),
        ),
    }
}

fn classify_head(failure: Failure, url: &str) -> FetchResult {
    match failure {
        Failure::Socks { reply, message } => {
            let detail = format!("ProxyError: {message}");
            match reply.and_then(|code| tor_reply_text(code).map(|text| (code, text))) {
                Some((code, text)) => {
                    let verdict = if ONION_PERMANENT.contains(&code) {
                        Verdict::Drop
                    } else if ONION_BACKOFF.contains(&code) {
                        Verdict::Retry
                    } else {
                        Verdict::Rotate
                    };
                    let mut out =
                        FetchResult::bare(verdict, url, Some(format!("{detail} (tor: {text})")));
                    out.socks_reply = Some(code);
                    out
                }
                // Without ExtendedErrors, tor answers a SOCKS request for an unreachable onion
                // with 'TTL expired' or 'host unreachable': a failed descriptor fetch or a failed
                // rendezvous, lumped together. A new circuit can fix either; a retry down this one
                // cannot.
                None => FetchResult::bare(Verdict::Rotate, url, Some(detail)),
            }
        }
        Failure::Connect(text) => FetchResult::bare(
            Verdict::Rotate,
            url,
            Some(format!("ClientConnectorError: {text}")),
        ),
        Failure::Timeout(_) => FetchResult::bare(
            Verdict::Retry,
            url,
            Some("SocketTimeoutError: Timeout on reading data from socket".into()),
        ),
        Failure::Disconnected(_) => FetchResult::bare(
            Verdict::Rotate,
            url,
            Some("ServerDisconnectedError: Server disconnected".into()),
        ),
        Failure::Reset(text) => {
            FetchResult::bare(Verdict::Rotate, url, Some(format!("ClientOSError: {text}")))
        }
        Failure::InvalidUrl(text) => {
            FetchResult::bare(Verdict::Drop, url, Some(format!("InvalidURL: {text}")))
        }
        Failure::Other(text) => {
            FetchResult::bare(Verdict::Retry, url, Some(format!("ClientError: {text}")))
        }
    }
}

/// The name of an ExtendedErrors code, if it is one of tor's.
fn tor_reply_text(code: u8) -> Option<&'static str> {
    TOR_SOCKS_REPLIES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, text)| *text)
}

/// A status-carrying result for a response whose head arrived. `error` is set only where the
/// reference sets one: a status that failed, and never a LEAF or an OK.
fn status_result(
    verdict: Verdict,
    url: &str,
    current: &str,
    status: u16,
    content_type: String,
    error: Option<String>,
) -> FetchResult {
    let mut out = FetchResult::bare(verdict, url, error);
    out.final_url = Some(current.to_string());
    out.status = Some(status);
    out.content_type = content_type;
    out
}

/// `normalize_url`, with its ValueError as a problem.
fn normalize(url: &str) -> Result<String, Problem> {
    normalize_url(url).map_err(|e| Problem::Value(e.0))
}

/// The netloc `urlsplit` finds in `url`, which the scope test compares.
fn netloc(url: &str) -> Result<String, Problem> {
    urlsplit(url)
        .map(|parts| parts.netloc)
        .map_err(|e| Problem::Value(e.0))
}

/// The headers the reference sends for `request`: the session's, aiohttp's default
/// Accept-Encoding, and the request's own headers replacing any of them by name. The body's
/// Content-Type and Content-Length follow aiohttp's rules for `data=`.
fn request_headers(request: &PageRequest) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = SESSION_HEADERS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    headers.push(("Accept-Encoding".into(), ACCEPT_ENCODING.into()));
    for (name, value) in &request.headers {
        set_header(&mut headers, name, value);
    }
    match &request.body {
        Some(_) => {
            if !has_header(&headers, "content-type") {
                headers.push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
            }
        }
        None if !matches!(
            request.method.as_str(),
            "GET" | "HEAD" | "OPTIONS" | "TRACE"
        ) =>
        {
            if !has_header(&headers, "content-length") {
                headers.push(("Content-Length".into(), "0".into()));
            }
        }
        None => {}
    }
    headers
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    match headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        Some(slot) => *slot = (name.to_string(), value.to_string()),
        None => headers.push((name.to_string(), value.to_string())),
    }
}

/// Whether aiohttp reads a body for this response: never for HEAD, 204, 304 or an interim 1xx.
fn response_has_body(method: &str, status: u16) -> bool {
    method != "HEAD" && !matches!(status, 204 | 304) && !(100..200).contains(&status)
}

/// Send one hop. A request whose connection the server closed before it answered is sent once
/// more when its method is idempotent, as aiohttp does for `ServerDisconnectedError`.
fn send(
    circuit: &Circuit,
    request: &PageRequest,
    url: &str,
    headers: &[(String, String)],
    deadline: Instant,
) -> Result<Reply, Failure> {
    let refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let out = || Outgoing {
        method: &request.method,
        url,
        headers: &refs,
        body: request.body.as_deref().map(str::as_bytes),
        // Bounds the head and the body, on top of the circuit's connect and read timeouts.
        deadline: Some(deadline.saturating_duration_since(Instant::now())),
    };
    let idempotent = matches!(
        request.method.as_str(),
        "GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE"
    );
    match circuit.exchange(&out()) {
        Err(Failure::Disconnected(_)) if idempotent => circuit.exchange(&out()),
        other => other,
    }
}

/// The Content-Encoding aiohttp decodes, lower-cased, or `None` for one it passes through.
fn content_coding(reply: &Reply) -> Option<String> {
    let value = reply.header("content-encoding")?;
    if !value.is_ascii() {
        return None;
    }
    let lowered = value.to_ascii_lowercase();
    ["gzip", "deflate", "br", "zstd"]
        .contains(&lowered.as_str())
        .then_some(lowered)
}

/// The Content-Length of a response, read as `int()` reads it, or 0. Never fatal.
fn declared_length(reply: &Reply) -> u64 {
    reply
        .header("content-length")
        .and_then(py_int)
        .map_or(0, |n| n.max(0) as u64)
}

/// Shares the first read error of the raw body with the caller. A decoder reports only that it
/// failed; this says whether the body or the bytes were at fault, which is the difference between
/// rotating and not.
type Fault = Rc<RefCell<Option<io::Error>>>;

/// The raw body, with its own read errors recorded in `fault`. An error that comes once the
/// hop's total deadline has passed is that deadline's, not the read timeout's: the reference
/// raises a different exception for each.
struct Tap<'a> {
    inner: &'a mut (dyn Read + Send + Sync),
    fault: Fault,
    deadline: Instant,
}

impl Read for Tap<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).map_err(|err| {
            let err = if err.kind() == io::ErrorKind::TimedOut && Instant::now() >= self.deadline {
                io::Error::new(io::ErrorKind::TimedOut, TOTAL_TIMEOUT_MESSAGE)
            } else {
                err
            };
            *self.fault.borrow_mut() = Some(io::Error::new(err.kind(), err.to_string()));
            err
        })
    }
}

/// How far a body read got.
enum Extent {
    /// The whole decoded body, of this many bytes.
    Done(u64),
    /// Past the cap, after this many bytes.
    Over(u64),
}

/// Read the decoded body into `out`, up to `max` bytes. A body that ends short under gzip or zstd
/// is kept, as aiohttp keeps it: those decoders do not check for a final frame. Deflate is
/// checked, as aiohttp checks it. A raw read error is a body problem; a decoder's own failure is a
/// coding problem.
fn decode_into<R: Read>(
    coding: Option<&str>,
    raw: R,
    fault: &Fault,
    max: usize,
    out: &mut Vec<u8>,
) -> Result<Extent, Problem> {
    // The first byte picks the deflate decoder, as aiohttp's does. An empty body is empty under
    // every coding, so the decoder is not built for one.
    let mut raw = raw;
    let mut first = [0u8; 1];
    let got = match raw.read(&mut first) {
        Ok(0) => return Ok(Extent::Done(0)),
        Ok(n) => n,
        Err(err) => return Err(Problem::Body(take_fault(fault, err))),
    };
    let chained = io::Cursor::new(first[..got].to_vec()).chain(raw);
    let mut dec: Box<dyn Read + '_> = match coding {
        Some("gzip") => Box::new(MultiGzDecoder::new(chained)),
        Some("deflate") if first[0] & 0x0f == 8 => Box::new(ZlibDecoder::new(chained)),
        Some("deflate") => Box::new(DeflateDecoder::new(chained)),
        Some("zstd") => match ruzstd::StreamingDecoder::new(chained) {
            Ok(d) => Box::new(d),
            Err(_) => return Err(Problem::Coding(coding_name(coding))),
        },
        _ => Box::new(chained),
    };
    let tolerant_eof = coding != Some("deflate");
    let mut buf = vec![0u8; READ_CHUNK];
    let mut total: u64 = 0;
    let failed = |err: io::Error, total: u64| -> Result<Extent, Problem> {
        if let Some(raw_fault) = fault.borrow_mut().take() {
            return Err(Problem::Body(raw_fault));
        }
        if err.kind() == io::ErrorKind::UnexpectedEof {
            if tolerant_eof {
                return Ok(Extent::Done(total));
            }
            return Err(Problem::Truncated(coding_name(coding)));
        }
        Err(Problem::Coding(coding_name(coding)))
    };
    loop {
        let (n, stopped) = fill(&mut *dec, &mut buf);
        if n == 0 {
            return match stopped {
                None => Ok(Extent::Done(total)),
                Some(err) => failed(err, total),
            };
        }
        total += n as u64;
        if total > max as u64 {
            return Ok(Extent::Over(total));
        }
        out.extend_from_slice(&buf[..n]);
        if let Some(err) = stopped {
            return failed(err, total);
        }
    }
}

/// Read into `buf` until it is full or the body ends. One read returns whatever the connection
/// holds at that moment, a fraction of a chunk, and the cap is checked once per chunk. The
/// reference reads 64 KiB chunks, each as much as has arrived, so a body that has arrived counts
/// the same on both sides. Returns the bytes read, and the error that stopped the reads, if any.
fn fill(dec: &mut dyn Read, buf: &mut [u8]) -> (usize, Option<io::Error>) {
    let mut n = 0;
    while n < buf.len() {
        match dec.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(err) => return (n, Some(err)),
        }
    }
    (n, None)
}

/// The raw body's own error, if it left one, else the error as it came.
fn take_fault(fault: &Fault, err: io::Error) -> io::Error {
    fault.borrow_mut().take().unwrap_or(err)
}

fn coding_name(coding: Option<&str>) -> String {
    coding.unwrap_or("identity").to_string()
}

/// yarl's `URL(base).join(URL(reference))`, as a string. The reference is read as yarl reads it:
/// a scheme is kept only when it differs from the base's and is one that joins; a network
/// location replaces the base's; a path replaces the base's last segment; a query or fragment
/// survives only when the reference names neither a path nor its own.
fn yarl_join(base: &str, reference: &str) -> Result<String, String> {
    let b = urlsplit(base).map_err(|e| e.0)?;
    let reference = requote(reference);
    let r = urlsplit(&reference).map_err(|e| e.0)?;
    let scheme = if r.scheme.is_empty() {
        b.scheme.clone()
    } else {
        r.scheme.to_ascii_lowercase()
    };
    if scheme != b.scheme || !USES_RELATIVE.contains(&scheme.as_str()) {
        return Ok(reference);
    }
    if !r.netloc.is_empty() && USES_RELATIVE.contains(&scheme.as_str()) {
        return Ok(from_parts(
            &scheme,
            &r.netloc,
            &r.path,
            &r.query,
            &r.fragment,
        ));
    }
    let path = if r.path.is_empty() {
        b.path.clone()
    } else if r.path.starts_with('/') {
        remove_dots_if_any(&r.path)
    } else if b.path.is_empty() {
        remove_dots_if_any(&format!("/{}", r.path))
    } else if b.path.ends_with('/') {
        remove_dots_if_any(&format!("{}{}", b.path, r.path))
    } else {
        let dir = b.path.rfind('/').map_or("", |i| &b.path[..=i]);
        remove_dots_if_any(&format!("{dir}{}", r.path))
    };
    let names_path = !r.path.is_empty();
    let query = if names_path || !r.query.is_empty() {
        r.query.clone()
    } else {
        b.query.clone()
    };
    let fragment = if names_path || !r.fragment.is_empty() {
        r.fragment.clone()
    } else {
        b.fragment.clone()
    };
    Ok(from_parts(&scheme, &b.netloc, &path, &query, &fragment))
}

/// Schemes whose relative references join against a base, as yarl's `USES_RELATIVE` lists them.
const USES_RELATIVE: &[&str] = &[
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];

fn from_parts(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let mut out = String::new();
    if !scheme.is_empty() {
        out.push_str(scheme);
        out.push(':');
    }
    if !netloc.is_empty() {
        out.push_str("//");
        out.push_str(netloc);
    }
    out.push_str(path);
    if !query.is_empty() {
        out.push('?');
        out.push_str(query);
    }
    if !fragment.is_empty() {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// Remove dot segments, but only when the path has a dot to remove, as yarl does.
fn remove_dots_if_any(path: &str) -> String {
    if path.contains('.') {
        remove_dot_segments(path)
    } else {
        path.to_string()
    }
}

/// RFC 3986 section 5.2.4, for the paths a redirect makes.
fn remove_dot_segments(path: &str) -> String {
    let trailing = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut joined = out.join("/");
    if !joined.starts_with('/') {
        joined.insert(0, '/');
    }
    if trailing && !joined.ends_with('/') {
        joined.push('/');
    }
    joined
}

/// Percent-encode what yarl encodes in a reference: anything outside the URL's own character set,
/// and every non-ASCII byte. Existing escapes are left as they are.
fn requote(reference: &str) -> String {
    let mut out = String::with_capacity(reference.len());
    for &b in reference.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?#[]%".contains(&b);
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `_retry_after`: a Retry-After value as delta-seconds or an HTTP-date, in seconds from now.
fn retry_after(value: Option<&str>) -> Option<f64> {
    let value = py_strip(value?);
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse::<f64>().ok();
    }
    let when = parse_http_date(value)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    Some((when as f64 - now).max(0.0))
}

const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTH_NAMES: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// `email.utils.parsedate_to_datetime` as seconds since the epoch, where a date without a zone is
/// taken as UTC. `None` where Python raises ValueError. The steps are `email.utils._parsedate_tz`'s:
/// the weekday goes, the RFC 850 dashes split, and the day and month may come either way round.
fn parse_http_date(value: &str) -> Option<i64> {
    let mut data: Vec<String> = value.split_whitespace().map(str::to_string).collect();
    if data.is_empty() {
        return None;
    }
    if data[0].ends_with(',') || DAY_NAMES.contains(&data[0].to_ascii_lowercase().as_str()) {
        data.remove(0);
    } else if let Some(i) = data[0].rfind(',') {
        data[0] = data[0][i + 1..].to_string();
    }
    if data.len() == 3 {
        let stuff: Vec<String> = data[0].split('-').map(str::to_string).collect();
        if stuff.len() == 3 {
            data = [stuff, data[1..].to_vec()].concat();
        }
    }
    if data.len() == 4 {
        let s = data[3].clone();
        match s.find('+').or_else(|| s.find('-')) {
            Some(i) if i > 0 => {
                data[3] = s[..i].to_string();
                data.insert(4, s[i..].to_string());
            }
            _ => data.push(String::new()),
        }
    }
    if data.len() < 5 {
        return None;
    }
    data.truncate(5);
    let [mut dd, mut mm, mut yy, mut tm, mut tz]: [String; 5] = data.try_into().ok()?;
    if dd.is_empty() || mm.is_empty() || yy.is_empty() {
        return None;
    }
    if !MONTH_NAMES.contains(&mm.to_ascii_lowercase().as_str()) {
        let swapped = dd.to_ascii_lowercase();
        dd = mm.clone();
        mm = swapped;
    }
    let month = MONTH_NAMES
        .iter()
        .position(|m| *m == mm.to_ascii_lowercase())? as u32
        + 1;
    if dd.ends_with(',') {
        dd.pop();
    }
    if yy.find(':').is_some_and(|i| i > 0) {
        std::mem::swap(&mut yy, &mut tm);
    }
    if yy.ends_with(',') {
        yy.pop();
    }
    if !yy.starts_with(|c: char| c.is_ascii_digit()) {
        std::mem::swap(&mut yy, &mut tz);
    }
    if tm.ends_with(',') {
        tm.pop();
    }
    let clock: Vec<&str> = tm.split(':').collect();
    let (hh, mi, ss) = match clock.as_slice() {
        [h, m] => (*h, *m, "0"),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    let (mut year, day, hour, minute, second) = (
        py_int(&yy)?,
        py_int(&dd)?,
        py_int(hh)?,
        py_int(mi)?,
        py_int(ss)?,
    );
    if year < 100 {
        year += if year > 68 { 1900 } else { 2000 };
    }
    let offset = match zone_offset(&tz.to_ascii_uppercase()) {
        Some(hours_x100) => Some(hours_x100),
        None => py_int(&tz).filter(|n| *n != 0 || !tz.starts_with('-')),
    }
    .map(|z| {
        let sign = if z < 0 { -1 } else { 1 };
        let z = z.abs();
        sign * ((z / 100) * 3600 + (z % 100) * 60)
    });
    if !(1..=9999).contains(&year)
        || !(1..=i64::from(days_in(year, month))).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
    {
        return None;
    }
    let days = rvtree::util::days_from_civil(year, month, day as u32);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset.unwrap_or(0))
}

/// The zone names `email.utils` knows, in the hundreds-of-hours form it stores them in.
fn zone_offset(name: &str) -> Option<i64> {
    Some(match name {
        "UT" | "UTC" | "GMT" | "Z" => 0,
        "AST" => -400,
        "ADT" => -300,
        "EST" => -500,
        "EDT" => -400,
        "CST" => -600,
        "CDT" => -500,
        "MST" => -700,
        "MDT" => -600,
        "PST" => -800,
        "PDT" => -700,
        _ => return None,
    })
}

fn days_in(year: i64, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Exponential backoff with full jitter, or the server's own answer if it gave one. Seconds.
///
/// Full jitter rather than a fixed schedule because the failures being backed off are correlated:
/// a dozen workers hitting one overloaded onion would otherwise retry in lockstep and overload it
/// again at exactly the same moment.
pub fn backoff_delay(attempt: usize, retry_after: Option<f64>) -> f64 {
    use rand::Rng;
    if let Some(ra) = retry_after {
        return ra.clamp(0.0, MAX_RETRY_AFTER);
    }
    let exp = 2f64.powi(attempt.min(1000) as i32);
    let ceiling = (BACKOFF_BASE * exp).min(BACKOFF_CAP);
    if ceiling <= 0.0 {
        return 0.0;
    }
    rand::thread_rng().gen_range(0.0..=ceiling)
}

/// `requote` and `from_parts` are the pieces a redirect's location is built from; these pin them.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yarl_join_resolves_like_yarl() {
        let cases = [
            ("http://h/a/b/", "c", "http://h/a/b/c"),
            ("http://h/a/b/", "/x y", "http://h/x%20y"),
            ("http://h/a/b", "../../../q?x=1", "http://h/q?x=1"),
            ("http://h/a/", "//other/p", "http://other/p"),
            ("http://h/a/", "https://z/p", "https://z/p"),
            ("http://h/a/b?q=1", "?r=2", "http://h/a/b?r=2"),
            ("http://h/a/b", "#frag", "http://h/a/b#frag"),
            ("http://h/a/b", "\\x\\y", "http://h/a/%5Cx%5Cy"),
        ];
        for (base, reference, want) in cases {
            assert_eq!(
                yarl_join(base, reference).unwrap(),
                want,
                "{base} + {reference}"
            );
        }
    }

    #[test]
    fn retry_after_forms() {
        assert_eq!(retry_after(Some("120")), Some(120.0));
        assert_eq!(retry_after(Some("  7 ")), Some(7.0));
        assert_eq!(retry_after(Some("")), None);
        assert_eq!(retry_after(Some("soon")), None);
        assert_eq!(
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480)
        );
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Wed, 31 Feb 2015 07:28:00 GMT"), None);
    }

    #[test]
    fn backoff_honours_the_servers_answer() {
        assert_eq!(backoff_delay(3, Some(5.0)), 5.0);
        assert_eq!(backoff_delay(3, Some(1e9)), MAX_RETRY_AFTER);
        assert_eq!(backoff_delay(3, Some(-1.0)), 0.0);
        for attempt in 0..40 {
            let d = backoff_delay(attempt, None);
            assert!((0.0..=BACKOFF_CAP).contains(&d), "{d}");
        }
    }
}

#[cfg(test)]
mod body_cap_tests {
    use super::*;

    /// A body that arrives a few bytes per read, as a socket delivers one that is still in flight.
    struct Trickle {
        left: Vec<u8>,
        per_read: usize,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.per_read.min(buf.len()).min(self.left.len());
            buf[..n].copy_from_slice(&self.left[..n]);
            self.left.drain(..n);
            Ok(n)
        }
    }

    #[test]
    fn an_over_cap_page_counts_the_chunk_the_reference_would_have_read() {
        // Python reads 64 KiB chunks, so a 31 647-byte page that has arrived is one chunk and
        // the cap trips on all of it, however the socket split it into reads.
        let fault: Fault = Rc::default();
        let body = Trickle {
            left: vec![b'x'; 31_647],
            per_read: 3,
        };
        let mut out = Vec::new();
        match decode_into(None, body, &fault, 4096, &mut out) {
            Ok(Extent::Over(n)) => assert_eq!(n, 31_647),
            _ => panic!("the page is over the cap"),
        }
    }

    #[test]
    fn an_under_cap_page_is_all_there() {
        let fault: Fault = Rc::default();
        let body = Trickle {
            left: b"hello, listing".to_vec(),
            per_read: 2,
        };
        let mut out = Vec::new();
        match decode_into(None, body, &fault, 4096, &mut out) {
            Ok(Extent::Done(n)) => assert_eq!(n, 14),
            _ => panic!("the page is under the cap"),
        }
        assert_eq!(out, b"hello, listing");
    }
}
