//! The HTTP face of the bus: an endless NDJSON body, and three things to ask about it.
//!
//! ```text
//! GET /events    one JSON object per line, forever, until the run ends
//! GET /status    a snapshot: counters, cursor, who is attached
//! GET /schema    the event kinds and what they mean
//! GET /health    liveness, for a supervisor
//! ```
//!
//! Deliberately small: one thread per connection on a std listener, the same footprint as
//! the reference's `ThreadingHTTPServer`, and nothing that would grow into a framework.
//!
//! Opsec, as in the reference: loopback by default, no CORS, a Host check so a page in
//! the analyst's browser cannot reach the stream by rebinding DNS, and a flat refusal to
//! bind anywhere but loopback without a token.

use crate::bus::{kinds_json, round1, seconds_since, EventBus, Subscription};
use crate::bus::{STREAM_GAP, STREAM_HEARTBEAT, STREAM_HELLO};
use crate::filters::{Selector, LINE};
use log::{debug, info, warn};
use pycompat::{parse_qs, py_repr, urlparse_path};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const API_VERSION: u64 = 1;
pub const DEFAULT_BIND: &str = "127.0.0.1:8787";
/// How long a consumer's socket may take over a read or a write before its thread is
/// reclaimed. Nothing to do with how long a stream may stay open, which is forever.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const NDJSON_TYPE: &str = "application/x-ndjson";
pub const SSE_TYPE: &str = "text/event-stream";
const SERVER_VERSION: &str = "OnionAccelerator-eventstream/1";
const MAX_LINE: usize = 65536;
const MAX_HEADERS: usize = 100;

fn usage(run: &str, mode: &str, url: &str) -> String {
    format!(
        "OnionAccelerator event stream (API v{API_VERSION}), run {run}, mode {mode}.

  GET /events   one JSON object per line, until the run ends
  GET /status   counters, cursor and attached consumers
  GET /schema   the event kinds
  GET /health   liveness

/events parameters:
  since=SEQ     replay everything after this sequence number, then follow
  kinds=A,B     only these kinds; a family prefix works ('crawl' takes every crawl.*)
  match=REGEX   only lines matching this regex
  shape=SHAPE   ndjson (default) or line, which emits only the URL or path
  heartbeat=S   seconds between keepalives on an idle stream; 0 disables

Examples:
  curl -sN '{url}/events?kinds=crawl.file&match=(?i)passw'
  curl -sN '{url}/events?shape=line&kinds=crawl.file' | tee found.txt
  curl -s  '{url}/status' | jq
"
    )
}

/// What `/status` asks the run for. An `Err` is reported in place of the run's counters.
pub type StatusFn = Box<dyn Fn() -> Result<Value, String> + Send + Sync>;

struct Shared {
    bus: Arc<EventBus>,
    token: Option<String>,
    status: Option<StatusFn>,
    host: String,
    port: Mutex<u16>,
}

impl Shared {
    fn url(&self) -> String {
        url_for(
            &self.host,
            *self.port.lock().unwrap_or_else(|p| p.into_inner()),
        )
    }

    /// Bearer token or `?token=`. No token configured means loopback-only, so open.
    fn authorised(&self, headers: &Headers, query: &[(String, Vec<String>)]) -> bool {
        let Some(token) = self.token.as_deref().filter(|t| !t.is_empty()) else {
            return true;
        };
        let header = headers.get("Authorization").unwrap_or("");
        let offered = if let Some(rest) = header.strip_prefix("Bearer ") {
            rest.trim().to_string()
        } else {
            query
                .iter()
                .find(|(k, _)| k == "token")
                .and_then(|(_, v)| v.first())
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_default()
        };
        constant_time_eq(offered.as_bytes(), token.as_bytes())
    }

    /// Reject a Host this server was not asked to answer to (DNS rebinding).
    fn host_allowed(&self, headers: &Headers) -> bool {
        let name = host_name(headers.get("Host").unwrap_or(""));
        if name.is_empty() {
            return false;
        }
        if name == self.host || name == "localhost" || is_loopback(&name) {
            return true;
        }
        is_wildcard(&self.host)
    }

    fn snapshot(&self) -> Value {
        let mut payload = json!({"api": API_VERSION, "stream": self.bus.stats()});
        if let Some(status) = &self.status {
            payload["run"] = match status() {
                Ok(v) => v,
                Err(e) => json!({"error": e}),
            };
        }
        payload
    }
}

/// `hmac.compare_digest`: the time taken does not depend on where the inputs differ.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() != b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

fn url_for(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Serves one EventBus over HTTP, on its own threads.
pub struct StreamServer {
    shared: Arc<Shared>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    first_consumer: Arc<(Mutex<bool>, Condvar)>,
}

impl StreamServer {
    /// Validate the bind. Refuses anything but loopback without a token.
    pub fn new(
        bus: Arc<EventBus>,
        bind: &str,
        token: Option<String>,
        status: Option<StatusFn>,
    ) -> Result<StreamServer, String> {
        let (host, port) = parse_bind(bind)?;
        if !is_loopback(&host) && token.as_deref().is_none_or(str::is_empty) {
            return Err(format!(
                "refusing to bind the event stream to {host}: anything but loopback \
                 publishes the run's findings to the network. Pass --stream-token to do \
                 it deliberately, or bind 127.0.0.1 and reach it over an SSH tunnel."
            ));
        }
        let first_consumer = Arc::new((Mutex::new(false), Condvar::new()));
        let fc = Arc::clone(&first_consumer);
        bus.on_subscribe(move || {
            *fc.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
            fc.1.notify_all();
        });
        Ok(StreamServer {
            shared: Arc::new(Shared {
                bus,
                token,
                status,
                host,
                port: Mutex::new(port),
            }),
            stopping: Arc::new(AtomicBool::new(false)),
            thread: None,
            first_consumer,
        })
    }

    /// Bind, then serve on a background thread. Errors if the port is taken.
    pub fn start(mut self) -> io::Result<StreamServer> {
        let host = &self.shared.host;
        let want_v6 = host.contains(':');
        let addr: SocketAddr = (host.as_str(), *self.shared.port.lock().unwrap())
            .to_socket_addrs()?
            .find(|a| a.is_ipv6() == want_v6)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("cannot resolve {host}"),
                )
            })?;
        let listener = TcpListener::bind(addr)?;
        let port = listener.local_addr()?.port();
        *self.shared.port.lock().unwrap() = port;
        listener.set_nonblocking(true)?;
        let shared = Arc::clone(&self.shared);
        let stopping = Arc::clone(&self.stopping);
        self.thread = Some(
            thread::Builder::new()
                .name("eventstream-http".into())
                .spawn(move || accept_loop(listener, shared, stopping))?,
        );
        let url = self.url();
        info!("event stream on {url} -- attach with: curl -sN '{url}/events'");
        Ok(self)
    }

    /// Let consumers finish reading, then shut down. The wait is bounded: a consumer that
    /// has genuinely stopped reading must not hold the process open.
    pub fn stop(&mut self, drain_timeout: Duration) {
        let bus = &self.shared.bus;
        let deadline = Instant::now() + drain_timeout;
        while bus.subscribers() > 0 && !bus.drained() {
            if Instant::now() >= deadline {
                warn!(
                    "event stream: {} consumer(s) still behind after {:.0}s; closing anyway \
                     (the JSONL on disk is complete)",
                    bus.subscribers(),
                    drain_timeout.as_secs_f64()
                );
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        bus.close();
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// Block until something attaches to /events. True if one did.
    pub fn wait_for_consumer(&self, timeout: Option<Duration>) -> bool {
        let (lock, cv) = &*self.first_consumer;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        match timeout {
            Some(t) => {
                *cv.wait_timeout_while(guard, t, |attached| !*attached)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
            None => *cv
                .wait_while(guard, |attached| !*attached)
                .unwrap_or_else(|p| p.into_inner()),
        }
    }

    pub fn url(&self) -> String {
        self.shared.url()
    }

    pub fn host(&self) -> &str {
        &self.shared.host
    }

    pub fn port(&self) -> u16 {
        *self.shared.port.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn bus(&self) -> &Arc<EventBus> {
        &self.shared.bus
    }
}

impl Drop for StreamServer {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop(Duration::ZERO);
        }
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>, stopping: Arc<AtomicBool>) {
    while !stopping.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let shared = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name("eventstream-conn".into())
                    .spawn(move || {
                        if let Err(e) = handle(stream, peer, &shared) {
                            debug!("event stream consumer {} went away: {e}", peer.ip());
                        }
                    });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                debug!("event stream accept failed: {e}");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

// ---------------------------------------------------------------- HTTP plumbing

/// Request headers in arrival order; lookups are case-insensitive and take the first.
struct Headers(Vec<(String, String)>);

impl Headers {
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Request {
    command: String,
    path: String,
    headers: Headers,
    close: bool,
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        414 => "Request-URI Too Long",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        505 => "HTTP Version Not Supported",
        _ => "???",
    }
}

fn explain(code: u16) -> &'static str {
    match code {
        400 => "Bad request syntax or unsupported method",
        414 => "URI is too long",
        431 => {
            "The server is unwilling to process the request because its header fields are too large"
        }
        501 => "Server does not support this operation",
        505 => "Cannot fulfill request",
        _ => "???",
    }
}

/// `email.utils.formatdate(usegmt=True)`.
fn http_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = rvtree::util::utc_parts(secs);
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]
        [secs.div_euclid(86400).rem_euclid(7) as usize];
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][m as usize - 1];
    format!("{wd}, {d:02} {mon} {y:04} {hh:02}:{mm:02}:{ss:02} GMT")
}

fn status_line(code: u16) -> String {
    format!(
        "HTTP/1.1 {code} {}\r\nServer: {SERVER_VERSION}\r\nDate: {}\r\n",
        reason(code),
        http_date()
    )
}

/// `BaseHTTPRequestHandler.send_error`: the stock HTML body, then close.
fn send_error(w: &mut TcpStream, code: u16, message: Option<String>) -> io::Result<()> {
    let message = message.unwrap_or_else(|| reason(code).to_string());
    let body = format!(
        "<!DOCTYPE HTML>
<html lang=\"en\">
    <head>
        <meta charset=\"utf-8\">
        <style type=\"text/css\">
            :root {{
                color-scheme: light dark;
            }}
        </style>
        <title>Error response</title>
    </head>
    <body>
        <h1>Error response</h1>
        <p>Error code: {code}</p>
        <p>Message: {}.</p>
        <p>Error code explanation: {code} - {}.</p>
    </body>
</html>
",
        html_escape(&message),
        html_escape(explain(code))
    );
    let head = format!(
        "{}Connection: close\r\nContent-Type: text/html;charset=utf-8\r\nContent-Length: {}\r\n\r\n",
        status_line(code).replacen(reason(code), &message, 1),
        body.len()
    );
    w.write_all(head.as_bytes())?;
    w.write_all(body.as_bytes())?;
    w.flush()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

enum Parsed {
    Request(Request),
    Closed,
    Error,
}

/// One request line plus headers, as `BaseHTTPRequestHandler.parse_request` reads them.
fn read_request(reader: &mut BufReader<TcpStream>, w: &mut TcpStream) -> io::Result<Parsed> {
    let mut line = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(Parsed::Closed);
    }
    if line.len() > MAX_LINE {
        send_error(w, 414, None)?;
        return Ok(Parsed::Error);
    }
    let text = String::from_utf8_lossy(&line);
    let request_line = text.trim_end_matches(['\r', '\n']);
    let words: Vec<&str> = request_line.split_whitespace().collect();
    if words.is_empty() {
        return Ok(Parsed::Closed);
    }
    if words.len() != 3 || !words[2].starts_with("HTTP/") {
        send_error(
            w,
            400,
            Some(format!("Bad request syntax ({})", py_repr(request_line))),
        )?;
        return Ok(Parsed::Error);
    }
    let version = &words[2][5..];
    let Some((major, minor)) = version
        .split_once('.')
        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
    else {
        send_error(
            w,
            400,
            Some(format!("Bad request version ({})", py_repr(words[2]))),
        )?;
        return Ok(Parsed::Error);
    };
    if major >= 2 {
        send_error(w, 505, Some(format!("Invalid HTTP version ({version})")))?;
        return Ok(Parsed::Error);
    }
    let mut close = (major, minor) < (1, 1);
    let mut headers = Vec::new();
    loop {
        let mut raw = Vec::new();
        reader
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut raw)?;
        if raw.len() > MAX_LINE {
            send_error(w, 431, Some("Line too long".into()))?;
            return Ok(Parsed::Error);
        }
        let h = String::from_utf8_lossy(&raw);
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            send_error(w, 431, Some("Too many headers".into()))?;
            return Ok(Parsed::Error);
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let headers = Headers(headers);
    match headers
        .get("Connection")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("close") => close = true,
        Some("keep-alive") if (major, minor) >= (1, 1) => close = false,
        _ => {}
    }
    Ok(Parsed::Request(Request {
        command: words[0].to_string(),
        path: words[1].to_string(),
        headers,
        close,
    }))
}

fn handle(stream: TcpStream, peer: SocketAddr, shared: &Arc<Shared>) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    let mut w = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while let Parsed::Request(req) = read_request(&mut reader, &mut w)? {
        debug!("{} \"{} {}\"", peer.ip(), req.command, req.path);
        if req.command != "GET" {
            send_error(
                &mut w,
                501,
                Some(format!("Unsupported method ({})", py_repr(&req.command))),
            )?;
            break;
        }
        let keep_open = do_get(&mut w, &req, shared)?;
        if req.close || !keep_open {
            break;
        }
    }
    let _ = w.shutdown(Shutdown::Both);
    Ok(())
}

/// Answer one GET. Returns whether the connection may carry another request.
fn do_get(w: &mut TcpStream, req: &Request, shared: &Arc<Shared>) -> io::Result<bool> {
    let (parsed, query) = match urlparse_path(&req.path) {
        Ok((p, _)) => {
            let q = parse_qs(&p.query, true);
            (p, q)
        }
        Err(e) => {
            // The reference's urlparse raises inside the handler; the stdlib then drops
            // the connection without an answer.
            debug!("unparseable request target {}: {e}", py_repr(&req.path));
            return Ok(false);
        }
    };
    if !shared.host_allowed(&req.headers) {
        send_json(
            w,
            403,
            &json!({"error": "host not allowed",
                    "detail": "this stream answers only to its bind address"}),
            &[],
        )?;
        return Ok(true);
    }
    if !shared.authorised(&req.headers, &query) {
        send_json(
            w,
            401,
            &json!({"error": "unauthorised",
                    "detail": "pass Authorization: Bearer <token> or ?token="}),
            &[("WWW-Authenticate", "Bearer realm=\"eventstream\"")],
        )?;
        return Ok(true);
    }
    let trimmed = parsed.path.trim_end_matches('/');
    let route = if trimmed.is_empty() { "/" } else { trimmed };
    match route {
        "/health" => send_json(w, 200, &json!({"ok": true, "run": shared.bus.run}), &[])?,
        "/schema" => send_json(
            w,
            200,
            &json!({"api": API_VERSION,
                    "envelope": ["seq", "ts", "run", "mode", "kind", "data"],
                    "kinds": kinds_json()}),
            &[],
        )?,
        "/status" => send_json(w, 200, &shared.snapshot(), &[])?,
        "/events" => {
            events(w, req, &query, shared)?;
            return Ok(false);
        }
        "/" => {
            let text = usage(&shared.bus.run, &shared.bus.mode, &shared.url());
            respond(w, 200, "text/plain; charset=utf-8", text.as_bytes(), &[])?;
        }
        _ => send_json(
            w,
            404,
            &json!({"error": "no such endpoint",
                    "detail": "try /events, /status, /schema or /health"}),
            &[],
        )?,
    }
    Ok(true)
}

fn respond(
    w: &mut TcpStream,
    code: u16,
    content_type: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> io::Result<()> {
    let mut head = status_line(code);
    head.push_str(&format!(
        "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
        body.len()
    ));
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())?;
    w.write_all(body)?;
    w.flush()
}

/// `json.dumps(payload, indent=2) + "\n"`, ASCII-escaped as the reference sends it.
fn send_json(
    w: &mut TcpStream,
    code: u16,
    payload: &Value,
    headers: &[(&str, &str)],
) -> io::Result<()> {
    let body = rvtree::pyjson::pretty(payload) + "\n";
    respond(w, code, "application/json", body.as_bytes(), headers)
}

// ---------------------------------------------------------------- the stream

fn events(
    w: &mut TcpStream,
    req: &Request,
    query: &[(String, Vec<String>)],
    shared: &Arc<Shared>,
) -> io::Result<()> {
    let mut selector = match Selector::from_query(query) {
        Ok(s) => s,
        Err(e) => {
            return send_json(w, 400, &json!({"error": "bad query", "detail": e.0}), &[]);
        }
    };
    let sse = req.headers.get("Accept").unwrap_or("").contains(SSE_TYPE);
    if sse && selector.since.is_none() {
        // A browser reconnecting an EventSource sends the last id it saw: that is
        // exactly `since`.
        if let Some(last) = req.headers.get("Last-Event-ID") {
            if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
                selector.since = last.parse().ok();
            }
        }
    }
    // Registered before the headers go out; everything after it is guarded so a consumer
    // that dies between connect and first byte is still unsubscribed.
    let subscriber = shared.bus.subscribe(selector.since);
    let result = (|| -> io::Result<()> {
        let mut head = status_line(200);
        head.push_str(&format!(
            "Content-Type: {}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\n\
             X-Accel-Buffering: no\r\n\r\n",
            if sse { SSE_TYPE } else { NDJSON_TYPE }
        ));
        w.write_all(head.as_bytes())?;
        w.flush()?;
        pump(w, &subscriber, &selector, sse, shared)?;
        // The run ended: end the body properly, so a consumer can tell "finished" from
        // "the connection broke" (curl exits 18 on an unterminated body).
        w.write_all(b"0\r\n\r\n")?;
        w.flush()
    })();
    subscriber.close();
    result
}

fn pump(
    w: &mut TcpStream,
    subscriber: &Subscription,
    selector: &Selector,
    sse: bool,
    shared: &Arc<Shared>,
) -> io::Result<()> {
    control(w, STREAM_HELLO, &hello(shared, selector), selector, sse)?;
    // Keyed off the last write, not off an empty take: a busy run behind a narrow filter
    // drops every event it takes, and that consumer still needs a heartbeat to be
    // noticed when it has gone.
    let wait = Duration::from_secs_f64(if selector.heartbeat > 0.0 {
        selector.heartbeat
    } else {
        60.0
    });
    let mut last_write = Instant::now();
    loop {
        let (events, lost, closed) = subscriber.take(Some(wait));
        if lost > 0 {
            let resuming = events.first().map(|e| e.seq);
            control(w, STREAM_GAP, &gap(lost, resuming), selector, sse)?;
            last_write = Instant::now();
        }
        for event in &events {
            if !selector.wants(event) {
                continue;
            }
            if let Some(payload) = selector.render(event) {
                emit(w, payload, sse, Some(event.seq))?;
                last_write = Instant::now();
            }
        }
        if closed {
            return Ok(());
        }
        if selector.heartbeat > 0.0 && last_write.elapsed().as_secs_f64() >= selector.heartbeat {
            control(w, STREAM_HEARTBEAT, &heartbeat(&shared.bus), selector, sse)?;
            last_write = Instant::now();
        }
    }
}

/// A protocol line in the shape this consumer asked for: commented under `shape=line`,
/// so `grep -v '^#'` leaves a clean locator list. Never dropped.
fn control(
    w: &mut TcpStream,
    kind: &str,
    data: &Value,
    selector: &Selector,
    sse: bool,
) -> io::Result<()> {
    if selector.shape == LINE {
        return emit(w, &format!("# {}", comment(kind, data)), sse, None);
    }
    let line = rvtree::pyjson::compact_unicode(&json!({"kind": kind, "data": data}));
    emit(w, &line, sse, None)
}

fn emit(w: &mut TcpStream, payload: &str, sse: bool, seq: Option<u64>) -> io::Result<()> {
    if sse {
        let head = seq.map(|s| format!("id: {s}\n")).unwrap_or_default();
        chunk(w, format!("{head}data: {payload}\n\n").as_bytes())
    } else {
        chunk(w, format!("{payload}\n").as_bytes())
    }
}

/// One chunk of a chunked body, flushed immediately: a stream that arrives in 8 KB blocks
/// is not something you can grep against a running crawl.
fn chunk(w: &mut TcpStream, payload: &[u8]) -> io::Result<()> {
    let mut buf = format!("{:X}\r\n", payload.len()).into_bytes();
    buf.extend_from_slice(payload);
    buf.extend_from_slice(b"\r\n");
    w.write_all(&buf)?;
    w.flush()
}

// ---------------------------------------------------------------- control lines

fn hello(shared: &Shared, selector: &Selector) -> Value {
    let bus = &shared.bus;
    json!({"api": API_VERSION, "run": bus.run, "mode": bus.mode, "cursor": bus.seq(),
           "published": bus.published(), "filter": selector.describe(),
           "hint": "reconnect with ?since=<the seq of your last line>"})
}

fn gap(lost: u64, resuming_at: Option<u64>) -> Value {
    json!({"lost": lost, "resuming_at": resuming_at,
           "hint": "this consumer fell behind; the run's JSONL on disk is complete"})
}

fn heartbeat(bus: &EventBus) -> Value {
    json!({"seq": bus.seq(), "published": bus.published(),
           "uptime_s": round1(seconds_since(bus.started()))})
}

/// `str(value)` for a JSON value, as an f-string would print it.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(other) => other.to_string(),
    }
}

/// One control line for a consumer reading `shape=line`. Terse and human-first.
fn comment(kind: &str, data: &Value) -> String {
    match kind {
        STREAM_GAP => format!(
            "gap: {} event(s) lost -- the run's JSONL on disk is complete",
            py_str(data.get("lost"))
        ),
        STREAM_HEARTBEAT => format!(
            "heartbeat: seq {}, {} published",
            py_str(data.get("seq")),
            py_str(data.get("published"))
        ),
        _ => format!(
            "{kind} run={} mode={} cursor={}",
            py_str(data.get("run")),
            py_str(data.get("mode")),
            py_str(data.get("cursor"))
        ),
    }
}

// ---------------------------------------------------------------- addresses

/// `'host:port'`, `'[::1]:port'` or a bare port into (host, port).
pub fn parse_bind(value: &str) -> Result<(String, u16), String> {
    let text = value.trim();
    if text.is_empty() {
        return parse_bind(DEFAULT_BIND);
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(("127.0.0.1".into(), port_of(text)?));
    }
    if let Some(rest) = text.strip_prefix('[') {
        let (host, _, port) = pycompat::partition(rest, "]");
        return Ok((host.to_string(), port_of(port.trim_start_matches(':'))?));
    }
    if text.matches(':').count() > 1 {
        return Err(format!(
            "not a bind address: {} -- bracket an IPv6 address so the port can be told \
             from it (try [::1]:8787)",
            py_repr(value)
        ));
    }
    let (host, _, port) = pycompat::rpartition(text, ":");
    if host.is_empty() || port.is_empty() {
        return Err(format!(
            "not a bind address: {} (try 127.0.0.1:8787)",
            py_repr(value)
        ));
    }
    Ok((host.to_string(), port_of(port)?))
}

fn port_of(text: &str) -> Result<u16, String> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("not a port: {}", py_repr(text)));
    }
    text.parse::<u16>()
        .map_err(|_| format!("not a port: {}", py_repr(text)))
}

/// The name out of a Host header, without its port and without its brackets.
fn host_name(header: &str) -> String {
    let text = header.trim();
    if let Some(rest) = text.strip_prefix('[') {
        return pycompat::partition(rest, "]").0.to_string();
    }
    if text.matches(':').count() == 1 {
        pycompat::rpartition(text, ":").0.to_string()
    } else {
        text.to_string()
    }
}

fn ip_of(host: &str) -> Option<IpAddr> {
    pycompat::parse_ip(host)
}

/// `ipaddress.ip_address(host).is_loopback`, plus `localhost` and the empty host.
pub fn is_loopback(host: &str) -> bool {
    if host.is_empty() || host == "localhost" {
        return true;
    }
    match ip_of(host) {
        Some(IpAddr::V4(a)) => a.is_loopback(),
        Some(IpAddr::V6(a)) => {
            a.is_loopback() || a.to_ipv4_mapped().is_some_and(|m| m.is_loopback())
        }
        None => false,
    }
}

/// `'0.0.0.0'` or `'::'`: a bind that answers on every address this machine has.
pub fn is_wildcard(host: &str) -> bool {
    match ip_of(host) {
        Some(IpAddr::V4(a)) => a.is_unspecified(),
        Some(IpAddr::V6(a)) => {
            a.is_unspecified() || a.to_ipv4_mapped().is_some_and(|m| m.is_unspecified())
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_header_loses_its_port_and_brackets() {
        assert_eq!(host_name("127.0.0.1:8787"), "127.0.0.1");
        assert_eq!(host_name("[::1]:8787"), "::1");
        assert_eq!(host_name("localhost"), "localhost");
        assert_eq!(host_name("::1"), "::1");
    }

    #[test]
    fn compare_digest_needs_the_whole_token() {
        assert!(constant_time_eq(b"s3cret", b"s3cret"));
        assert!(!constant_time_eq(b"s3cre", b"s3cret"));
        assert!(!constant_time_eq(b"", b"s3cret"));
    }

    #[test]
    fn line_shape_comments_word_values_as_python_prints_them() {
        let hello = json!({"run": "job", "mode": "crawl", "cursor": 3});
        assert_eq!(
            comment(STREAM_HELLO, &hello),
            "stream.hello run=job mode=crawl cursor=3"
        );
        assert_eq!(
            comment(STREAM_HEARTBEAT, &json!({"seq": 1, "published": 2})),
            "heartbeat: seq 1, 2 published"
        );
    }

    #[test]
    fn http_dates_are_rfc_1123() {
        let d = http_date();
        assert!(d.ends_with(" GMT") && d.len() == 29, "{d}");
    }
}
