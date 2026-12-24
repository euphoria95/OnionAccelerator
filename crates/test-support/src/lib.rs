//! Local servers for the integration tests, ported from remote_viewer's test suite:
//! `rangeserver.py`, `gateserver.py` and the parent project's `socks5server.py`.
//!
//! Every server binds 127.0.0.1 on an ephemeral port and lives as long as its handle.
//! Nothing here, and no test using it, reaches Tor or the network.
//!
//! Shared by every crate's integration tests: rvtree's and onion-accelerator's.

#![allow(clippy::new_without_default)] // test fixtures, built explicitly where used

use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// remote_viewer's fixtures: the archives every listing test runs against.
pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

pub fn fixture(name: &str) -> PathBuf {
    let p = fixtures().join(name);
    assert!(
        p.exists(),
        "missing fixture {} (run tests/make_fixtures.sh)",
        p.display()
    );
    p
}

// ------------------------------------------------------------------ HTTP plumbing

/// One parsed request.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    pub fn query(&self, key: &str) -> Option<String> {
        let q = self.target.split_once('?')?.1;
        form_value(q, key)
    }
}

/// A `key=value&...` value, percent-decoded.
pub fn form_value(form: &str, key: &str) -> Option<String> {
    form.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| {
            percent_encoding::percent_decode_str(&v.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned()
        })
    })
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Send the body as one chunk under `Transfer-Encoding: chunked`, no Content-Length.
    pub chunked: bool,
}

impl Response {
    pub fn new(status: u16) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            chunked: false,
        }
    }

    pub fn header(mut self, k: &str, v: impl Into<String>) -> Response {
        self.headers.push((k.to_string(), v.into()));
        self
    }

    pub fn body(mut self, body: Vec<u8>) -> Response {
        self.body = body;
        self
    }

    pub fn error(status: u16) -> Response {
        Response::new(status)
            .header("Content-Type", "text/html")
            .body(format!("error {status}\n").into_bytes())
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        403 => "Forbidden",
        404 => "Not Found",
        416 => "Requested Range Not Satisfiable",
        501 => "Not Implemented",
        _ => "Status",
    }
}

type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;

/// A threaded HTTP/1.1 server with keep-alive, optionally over TLS.
pub struct HttpServer {
    pub port: u16,
    pub scheme: &'static str,
    stop: Arc<AtomicBool>,
    /// TCP connections accepted (for TLS: handshakes attempted).
    pub connections: Arc<AtomicUsize>,
}

impl HttpServer {
    pub fn start(handler: Handler, tls: Option<Arc<rustls::ServerConfig>>) -> HttpServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let scheme = if tls.is_some() { "https" } else { "http" };
        let (s, c) = (stop.clone(), connections.clone());
        thread::spawn(move || {
            for sock in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(sock) = sock else { continue };
                c.fetch_add(1, Ordering::SeqCst);
                let (handler, tls) = (handler.clone(), tls.clone());
                thread::spawn(move || {
                    let _ = sock.set_nodelay(true);
                    match tls {
                        None => serve_connection(sock, &handler),
                        Some(cfg) => {
                            let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                                return;
                            };
                            serve_connection(rustls::StreamOwned::new(conn, sock), &handler);
                        }
                    }
                });
            }
        });
        HttpServer {
            port,
            scheme,
            stop,
            connections,
        }
    }

    pub fn base(&self) -> String {
        format!("{}://127.0.0.1:{}", self.scheme, self.port)
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn read_request<R: BufRead>(r: &mut R) -> Option<Request> {
    let mut line = String::new();
    if r.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).ok()? == 0 {
            return None;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    r.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        target,
        headers,
        body,
    })
}

fn serve_connection<S: Read + Write>(stream: S, handler: &Handler) {
    let mut reader = BufReader::new(stream);
    while let Some(req) = read_request(&mut reader) {
        let resp = handler(&req);
        let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
        for (k, v) in &resp.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        let has_length = resp
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        if resp.chunked {
            head.push_str("Transfer-Encoding: chunked\r\n");
        } else if !has_length {
            head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
        }
        head.push_str("\r\n");
        let w = reader.get_mut();
        let mut out = head.into_bytes();
        if req.method != "HEAD" {
            if resp.chunked {
                out.extend_from_slice(format!("{:x}\r\n", resp.body.len()).as_bytes());
                out.extend_from_slice(&resp.body);
                out.extend_from_slice(b"\r\n0\r\n\r\n");
            } else {
                out.extend_from_slice(&resp.body);
            }
        }
        // A client that stops reading (a 200 to a range, an aborted hedge) is not an
        // error for the server.
        if w.write_all(&out).and_then(|_| w.flush()).is_err() {
            return;
        }
    }
}

/// Read one request off a connection, for a handler of a [`RawServer`] that wants the request
/// before it misbehaves.
pub fn read_one_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    read_request(&mut reader)
}

/// A TCP server that hands each accepted connection to `handler`, with its index. For the
/// failures an HTTP server cannot be made to produce: a close before the answer, a body cut
/// short, a trickle of bytes, an HTTP/1.0 reply with no length.
pub struct RawServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
    /// Connections accepted so far.
    pub connections: Arc<AtomicUsize>,
}

impl RawServer {
    pub fn start(handler: impl Fn(TcpStream, usize) + Send + Sync + 'static) -> RawServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let (s, c) = (stop.clone(), connections.clone());
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for sock in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(sock) = sock else { continue };
                let index = c.fetch_add(1, Ordering::SeqCst);
                let handler = handler.clone();
                thread::spawn(move || handler(sock, index));
            }
        });
        RawServer {
            port,
            stop,
            connections,
        }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for RawServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

// ------------------------------------------------------------------ range server

/// How a [`RangeServer`] misbehaves: each is a way a real server has.
#[derive(Clone, Default)]
pub struct RangeOptions {
    /// Answer `bytes=-N` with 501, as kernel.org's cache tier does.
    pub reject_suffix: bool,
    /// Answer every range with 200 and the full entity.
    pub ignore_ranges: bool,
    /// Answer every range with a Content-Range for different bytes.
    pub wrong_content_range: bool,
    pub extra_headers: Vec<(String, String)>,
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// Serve this directory instead of the fixtures.
    pub root: Option<PathBuf>,
}

/// `rangeserver.py`: single ranges, multirange refused with 501, and a request log.
pub struct RangeServer {
    pub http: HttpServer,
    /// The Range header of every GET/HEAD of an existing file, or "-" for none.
    pub requests: Arc<Mutex<Vec<String>>>,
}

impl RangeServer {
    pub fn new() -> RangeServer {
        RangeServer::with(RangeOptions::default())
    }

    pub fn with(opts: RangeOptions) -> RangeServer {
        let root = opts.root.clone().unwrap_or_else(fixtures);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let tls = opts.tls.clone();
        let handler: Handler =
            Arc::new(move |req: &Request| range_handler(&root, &opts, &log, req));
        RangeServer {
            http: HttpServer::start(handler, tls),
            requests,
        }
    }

    pub fn url(&self, name: &str) -> String {
        format!("{}/{}", self.http.base(), name)
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.requests.lock().unwrap().clear();
    }
}

fn common(resp: Response, opts: &RangeOptions) -> Response {
    let mut resp = resp.header("Accept-Ranges", "bytes");
    let ctype = opts
        .extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "application/octet-stream".into());
    resp = resp.header("Content-Type", ctype);
    for (k, v) in &opts.extra_headers {
        if !k.eq_ignore_ascii_case("content-type") {
            resp = resp.header(k, v.clone());
        }
    }
    resp
}

fn range_handler(
    root: &Path,
    opts: &RangeOptions,
    log: &Mutex<Vec<String>>,
    req: &Request,
) -> Response {
    let rel = req.path().trim_start_matches('/');
    let full = root.join(rel);
    if rel.contains("..") || !full.is_file() {
        return Response::error(404);
    }
    let data = std::fs::read(&full).unwrap();
    let size = data.len() as u64;
    let rng = req.header("range").map(str::to_string);
    log.lock()
        .unwrap()
        .push(rng.clone().unwrap_or_else(|| "-".into()));

    let Some(rng) = rng.filter(|_| !opts.ignore_ranges) else {
        return common(Response::new(200), opts).body(data);
    };
    if rng.contains(',') {
        return Response::error(501);
    }
    let Some((a, b)) = rng
        .trim()
        .strip_prefix("bytes=")
        .and_then(|s| s.split_once('-'))
    else {
        return Response::error(501);
    };
    let (start, end) = if a.is_empty() {
        if opts.reject_suffix {
            return Response::error(501);
        }
        let n: u64 = b.parse().unwrap_or(0);
        (size.saturating_sub(n), size.saturating_sub(1))
    } else {
        let start: u64 = a.parse().unwrap();
        (
            start,
            if b.is_empty() {
                size.saturating_sub(1)
            } else {
                b.parse().unwrap()
            },
        )
    };
    if start >= size || end < start {
        return Response::new(416).header("Content-Range", format!("bytes */{size}"));
    }
    let end = end.min(size - 1);
    let body = data[start as usize..=end as usize].to_vec();
    let claimed = if opts.wrong_content_range {
        (start + 1, end + 1)
    } else {
        (start, end)
    };
    common(Response::new(206), opts)
        .header(
            "Content-Range",
            format!("bytes {}-{}/{size}", claimed.0, claimed.1),
        )
        .body(body)
}

// ------------------------------------------------------------------ gate server

/// `gateserver.py`: a proof-of-work download gate, details and all. The first GET answers
/// 200 with a chunked HTML challenge; the answer is POSTed to `/verify`, which 302s to a
/// single-use `/download?token=...`; the download ignores Range unless `verified_ranges`.
pub struct GateServer {
    pub http: HttpServer,
    pub state: Arc<Mutex<GateState>>,
    name: String,
}

#[derive(Default)]
pub struct GateState {
    pub seeds: HashSet<String>,
    pub tokens: HashSet<String>,
    pub solved: usize,
    pub downloads: usize,
}

const CHALLENGE_PAGE: &str = r#"<!DOCTYPE html>
<html><head><title>[ SYSTEM VERIFICATION ]</title></head>
<body>
  <form id="form" method="POST" action="/verify" style="display:none;">
    <input type="hidden" name="challenge" value="{seed}">
    <input type="hidden" name="nonce" id="nonce">
  </form>
  <script>
    (function() {
      const challenge = "{seed}";
      const difficulty =  {difficulty} ;
      async function sha256(message) {
        const buf = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(message));
        return Array.from(new Uint8Array(buf)).map(b => b.toString(16).padStart(2, "0")).join("");
      }
    })();
  </script>
</body></html>
"#;

fn token() -> String {
    let n: u128 = rand::random();
    format!("{n:032x}")
}

impl GateServer {
    pub fn new(name: &str, difficulty: usize, verified_ranges: bool) -> GateServer {
        let state = Arc::new(Mutex::new(GateState::default()));
        let (st, file) = (state.clone(), fixture(name));
        let fname = name.to_string();
        let handler: Handler = Arc::new(move |req: &Request| {
            gate_handler(&st, &file, &fname, difficulty, verified_ranges, req)
        });
        GateServer {
            http: HttpServer::start(handler, None),
            state,
            name: name.to_string(),
        }
    }

    pub fn url(&self) -> String {
        format!("{}/files/{}", self.http.base(), self.name)
    }
}

fn challenge(st: &Mutex<GateState>, difficulty: usize) -> Response {
    let seed = token();
    st.lock().unwrap().seeds.insert(seed.clone());
    let page = CHALLENGE_PAGE
        .replace("{seed}", &seed)
        .replace("{difficulty}", &difficulty.to_string());
    let mut resp = Response::new(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(page.into_bytes());
    resp.chunked = true;
    resp
}

fn gate_handler(
    st: &Mutex<GateState>,
    file: &Path,
    name: &str,
    difficulty: usize,
    verified_ranges: bool,
    req: &Request,
) -> Response {
    if req.method == "POST" {
        if req.path() != "/verify" {
            return Response::error(404);
        }
        let form = String::from_utf8_lossy(&req.body).into_owned();
        let seed = form_value(&form, "challenge").unwrap_or_default();
        let nonce = form_value(&form, "nonce").unwrap_or_default();
        let digest = Sha256::digest(format!("{seed}{nonce}").as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let mut s = st.lock().unwrap();
        if !s.seeds.contains(&seed) || !hex.starts_with(&"0".repeat(difficulty)) {
            return Response::error(403);
        }
        s.seeds.remove(&seed);
        s.solved += 1;
        let t = token();
        s.tokens.insert(t.clone());
        return Response::new(302).header("Location", format!("/download?token={t}"));
    }
    if req.method == "HEAD" || req.path() != "/download" {
        return challenge(st, difficulty);
    }
    let t = req.query("token").unwrap_or_default();
    {
        let mut s = st.lock().unwrap();
        if !s.tokens.remove(&t) {
            // Spent, or never granted. The gate does not say so; it simply starts again.
            drop(s);
            return challenge(st, difficulty);
        }
        s.downloads += 1;
    }
    let data = std::fs::read(file).unwrap();
    let size = data.len() as u64;
    if let (Some(rng), true) = (req.header("range"), verified_ranges) {
        let (a, b) = rng.split_once('=').unwrap().1.split_once('-').unwrap();
        let start: u64 = a.parse().unwrap();
        let end = if b.is_empty() {
            size - 1
        } else {
            b.parse::<u64>().unwrap().min(size - 1)
        };
        return Response::new(206)
            .header("Content-Range", format!("bytes {start}-{end}/{size}"))
            .header("Accept-Ranges", "bytes")
            .header("Content-Type", "application/octet-stream")
            .body(data[start as usize..=end as usize].to_vec());
    }
    Response::new(200)
        .header("Accept-Ranges", "none")
        .header("Content-Type", "application/octet-stream")
        .header(
            "Content-Disposition",
            format!("attachment; filename=\"{name}\""),
        )
        .body(data)
}

// ------------------------------------------------------------------ TLS

/// A rustls server config presenting the fixtures' self-signed certificate for 127.0.0.1.
pub fn self_signed_tls() -> Arc<rustls::ServerConfig> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let certs = rustls_pemfile::certs(&mut BufReader::new(
        std::fs::File::open(fixture("selfsigned.crt")).unwrap(),
    ))
    .collect::<Result<Vec<_>, _>>()
    .unwrap();
    let key = rustls_pemfile::private_key(&mut BufReader::new(
        std::fs::File::open(fixture("selfsigned.key")).unwrap(),
    ))
    .unwrap()
    .unwrap();
    Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    )
}

// ------------------------------------------------------------------ SOCKS5

/// `socks5server.py`: SOCKS5 CONNECT with username/password auth, recording which
/// credential each connection presented: Tor's circuit isolation, observable.
pub struct Socks5Server {
    pub port: u16,
    pub credentials: Arc<Mutex<HashMap<String, usize>>>,
    pub targets: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Socks5Server {
    pub fn new() -> Socks5Server {
        Socks5Server::start(TcpListener::bind("127.0.0.1:0").unwrap(), None)
    }

    /// On a chosen port, for a test that needs endpoints at base_port+N. `None` if the
    /// port is taken.
    pub fn on_port(port: u16) -> Option<Socks5Server> {
        TcpListener::bind(("127.0.0.1", port))
            .ok()
            .map(|l| Socks5Server::start(l, None))
    }

    /// Refuses every CONNECT with this reply code: 0xF0-0xF7 are tor's ExtendedErrors.
    pub fn refusing(reply: u8) -> Socks5Server {
        Socks5Server::start(TcpListener::bind("127.0.0.1:0").unwrap(), Some(reply))
    }

    fn start(listener: TcpListener, reply: Option<u8>) -> Socks5Server {
        let port = listener.local_addr().unwrap().port();
        let credentials = Arc::new(Mutex::new(HashMap::new()));
        let targets = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (c, t, s) = (credentials.clone(), targets.clone(), stop.clone());
        thread::spawn(move || {
            for sock in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(sock) = sock else { continue };
                let (c, t) = (c.clone(), t.clone());
                thread::spawn(move || {
                    let _ = socks_serve(sock, &c, &t, reply);
                });
            }
        });
        Socks5Server {
            port,
            credentials,
            targets,
            stop,
        }
    }

    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub fn credentials(&self) -> HashMap<String, usize> {
        self.credentials.lock().unwrap().clone()
    }

    pub fn connections(&self) -> usize {
        self.credentials.lock().unwrap().values().sum()
    }
}

impl Drop for Socks5Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn read_n(s: &mut TcpStream, n: usize) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

fn socks_serve(
    mut s: TcpStream,
    creds: &Mutex<HashMap<String, usize>>,
    targets: &Mutex<Vec<String>>,
    reply: Option<u8>,
) -> std::io::Result<()> {
    let hello = read_n(&mut s, 2)?;
    let methods = read_n(&mut s, hello[1] as usize)?;
    let who = if methods.contains(&2) {
        s.write_all(b"\x05\x02")?;
        let _ver = read_n(&mut s, 1)?;
        let ulen = read_n(&mut s, 1)?[0] as usize;
        let user = String::from_utf8_lossy(&read_n(&mut s, ulen)?).into_owned();
        let plen = read_n(&mut s, 1)?[0] as usize;
        let pass = String::from_utf8_lossy(&read_n(&mut s, plen)?).into_owned();
        s.write_all(b"\x01\x00")?;
        format!("{user}:{pass}")
    } else {
        s.write_all(b"\x05\x00")?;
        "<anonymous>".into()
    };
    *creds.lock().unwrap().entry(who).or_default() += 1;
    let req = read_n(&mut s, 4)?;
    let host = match req[3] {
        1 => read_n(&mut s, 4)?
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join("."),
        3 => {
            let n = read_n(&mut s, 1)?[0] as usize;
            String::from_utf8_lossy(&read_n(&mut s, n)?).into_owned()
        }
        _ => return Ok(()),
    };
    let p = read_n(&mut s, 2)?;
    let port = u16::from_be_bytes([p[0], p[1]]);
    targets.lock().unwrap().push(format!("{host}:{port}"));
    if let Some(code) = reply {
        return s.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]);
    }
    let Ok(up) = TcpStream::connect((host.as_str(), port)) else {
        return s.write_all(b"\x05\x05\x00\x01\0\0\0\0\0\0");
    };
    s.write_all(b"\x05\x00\x00\x01\0\0\0\0\0\0")?;
    let (mut a, mut b) = (s.try_clone()?, up.try_clone()?);
    let fwd = thread::spawn(move || {
        let _ = std::io::copy(&mut a, &mut b);
        let _ = b.shutdown(Shutdown::Write);
    });
    let (mut up, mut s) = (up, s);
    let _ = std::io::copy(&mut up, &mut s);
    let _ = s.shutdown(Shutdown::Write);
    let _ = fwd.join();
    Ok(())
}

/// A loopback port with nothing listening: a dead Tor daemon.
pub fn dead_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Two free consecutive loopback ports, for endpoints discovered as base_port+0..1.
/// Returns servers bound on both, so nothing can take them in between.
pub fn socks_pair() -> (Socks5Server, Socks5Server) {
    for _ in 0..200 {
        let base = dead_port();
        if base == u16::MAX {
            continue;
        }
        if let Some(a) = Socks5Server::on_port(base) {
            if let Some(b) = Socks5Server::on_port(base + 1) {
                return (a, b);
            }
        }
    }
    panic!("no two consecutive free loopback ports");
}

// ------------------------------------------------------------------ probe server

/// How a [`ProbeServer`] misbehaves: `tests/probeserver.py`'s options.
#[derive(Clone, Default)]
pub struct ProbeOptions {
    pub body: Vec<u8>,
    /// Answer HEAD with this instead of 200 (405 for a HEAD-hostile server).
    pub head_status: Option<u16>,
    /// Answer any Range with this instead of serving it (501).
    pub range_status: Option<u16>,
    /// Answer a Range with 200 and the whole entity.
    pub ignore_ranges: bool,
    /// No Content-Length: the body is delimited by closing the connection.
    pub omit_content_length: bool,
    /// Transfer-Encoding: chunked, so no length is advertised anywhere.
    pub chunked: bool,
    /// 302 every other path to this one.
    pub redirect: Option<String>,
    pub extra_headers: Vec<(String, String)>,
    /// Hold every HEAD this long before answering: a hung first rung.
    pub head_delay: Option<std::time::Duration>,
}

/// `probeserver.py`: the failure modes the size ladder exists to survive, with a log of
/// (method, Range) per request and a count of how much body actually got out.
pub struct ProbeServer {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<(String, String)>>>,
    pub bytes_written: Arc<AtomicUsize>,
    body_done: Arc<(Mutex<bool>, std::sync::Condvar)>,
    stop: Arc<AtomicBool>,
}

impl ProbeServer {
    pub fn new(opts: ProbeOptions) -> ProbeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let bytes_written = Arc::new(AtomicUsize::new(0));
        let body_done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let opts = Arc::new(opts);
        let (r, w, d, s) = (
            requests.clone(),
            bytes_written.clone(),
            body_done.clone(),
            stop.clone(),
        );
        thread::spawn(move || {
            for sock in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(sock) = sock else { continue };
                let (r, w, d, o) = (r.clone(), w.clone(), d.clone(), opts.clone());
                thread::spawn(move || probe_connection(sock, &o, &r, &w, &d));
            }
        });
        ProbeServer {
            port,
            requests,
            bytes_written,
            body_done,
            stop,
        }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }

    pub fn methods(&self) -> Vec<String> {
        self.requests().into_iter().map(|(m, _)| m).collect()
    }

    pub fn bytes_written(&self) -> usize {
        self.bytes_written.load(Ordering::SeqCst)
    }

    /// Block until a payload write has finished or been cut off.
    pub fn wait_for_body(&self, timeout: std::time::Duration) -> bool {
        let (lock, cv) = &*self.body_done;
        let done = lock.lock().unwrap();
        let (done, _) = cv.wait_timeout_while(done, timeout, |d| !*d).unwrap();
        *done
    }
}

impl Drop for ProbeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn probe_connection(
    sock: TcpStream,
    o: &ProbeOptions,
    log: &Mutex<Vec<(String, String)>>,
    written: &AtomicUsize,
    done: &(Mutex<bool>, std::sync::Condvar),
) {
    let mut reader = BufReader::new(sock);
    while let Some(req) = read_request(&mut reader) {
        log.lock().unwrap().push((
            req.method.clone(),
            req.header("range").unwrap_or("-").to_string(),
        ));
        let w = reader.get_mut();
        let keep = probe_answer(w, &req, o, written, done);
        if !keep {
            return;
        }
    }
}

fn status_line(code: u16) -> String {
    let text = match code {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        405 => "Method Not Allowed",
        416 => "Requested Range Not Satisfiable",
        501 => "Not Implemented",
        _ => "Status",
    };
    format!("HTTP/1.1 {code} {text}\r\n")
}

/// Answer one request; false when the connection must close.
fn probe_answer(
    w: &mut TcpStream,
    req: &Request,
    o: &ProbeOptions,
    written: &AtomicUsize,
    done: &(Mutex<bool>, std::sync::Condvar),
) -> bool {
    let extra: String = o
        .extra_headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    if let Some(target) = o.redirect.as_deref().filter(|t| req.path() != *t) {
        let head = format!(
            "{}Location: {target}\r\nContent-Length: 0\r\n\r\n",
            status_line(302)
        );
        return w.write_all(head.as_bytes()).is_ok();
    }
    // send_error: no body on a HEAD, which must not carry one.
    let is_head = req.method == "HEAD";
    let error = |w: &mut TcpStream, code: u16| -> bool {
        let body = format!("error {code}\n");
        let head = format!(
            "{}Content-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
            status_line(code),
            body.len(),
            if is_head { "" } else { body.as_str() }
        );
        w.write_all(head.as_bytes()).is_ok()
    };
    let size = o.body.len();
    if req.method == "HEAD" {
        if let Some(d) = o.head_delay {
            thread::sleep(d);
        }
        if let Some(code) = o.head_status.filter(|c| *c != 200) {
            return error(w, code);
        }
        return entity_head(w, o, size, &extra).is_ok() && !o.omit_content_length;
    }
    let rng = req
        .header("range")
        .filter(|_| !o.ignore_ranges)
        .map(str::to_string);
    if let Some(rng) = rng {
        if let Some(code) = o.range_status.filter(|c| *c != 206) {
            return error(w, code);
        }
        let parsed = rng
            .trim()
            .strip_prefix("bytes=")
            .and_then(|s| s.split_once('-'));
        let Some((a, b)) = parsed else {
            return error(w, 501);
        };
        let (start, end) = if a.is_empty() {
            (
                size.saturating_sub(b.parse().unwrap_or(0)),
                size.saturating_sub(1),
            )
        } else {
            let start: usize = a.parse().unwrap_or(0);
            (
                start,
                if b.is_empty() {
                    size.saturating_sub(1)
                } else {
                    b.parse::<usize>().unwrap_or(0).min(size.saturating_sub(1))
                },
            )
        };
        if start >= size || end < start {
            let head = format!(
                "{}Content-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n",
                status_line(416)
            );
            return w.write_all(head.as_bytes()).is_ok();
        }
        let head = format!(
            "{}Content-Range: bytes {start}-{end}/{size}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{extra}\r\n",
            status_line(206),
            end - start + 1
        );
        if w.write_all(head.as_bytes()).is_err() {
            return false;
        }
        return write_payload(w, &o.body[start..=end], false, written, done);
    }
    if entity_head(w, o, size, &extra).is_err() {
        return false;
    }
    write_payload(w, &o.body, o.chunked, written, done) && !o.omit_content_length
}

fn entity_head(
    w: &mut TcpStream,
    o: &ProbeOptions,
    size: usize,
    extra: &str,
) -> std::io::Result<()> {
    let length = if o.chunked {
        "Transfer-Encoding: chunked\r\n".to_string()
    } else if o.omit_content_length {
        "Connection: close\r\n".to_string()
    } else {
        format!("Content-Length: {size}\r\n")
    };
    w.write_all(
        format!(
            "{}Accept-Ranges: bytes\r\n{length}{extra}\r\n",
            status_line(200)
        )
        .as_bytes(),
    )
}

/// Write the payload in 64 KiB pieces, counting what got out before the client hung up.
fn write_payload(
    w: &mut TcpStream,
    body: &[u8],
    chunked: bool,
    written: &AtomicUsize,
    done: &(Mutex<bool>, std::sync::Condvar),
) -> bool {
    let mut ok = true;
    for piece in body.chunks(64 * 1024) {
        let res = if chunked {
            w.write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                .and_then(|_| w.write_all(piece))
                .and_then(|_| w.write_all(b"\r\n"))
        } else {
            w.write_all(piece)
        };
        if res.is_err() {
            ok = false;
            break;
        }
        written.fetch_add(piece.len(), Ordering::SeqCst);
    }
    if ok && chunked {
        ok = w.write_all(b"0\r\n\r\n").is_ok();
    }
    let _ = w.flush();
    let (lock, cv) = done;
    *lock.lock().unwrap() = true;
    cv.notify_all();
    ok
}
