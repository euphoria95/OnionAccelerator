//! Ports of tests/test_stream_server.py: the HTTP face, driven the way a consumer drives
//! it, over a real socket on an ephemeral port.

use eventstream::bus::{EventBus, KINDS};
use eventstream::server::{is_loopback, parse_bind, StreamServer, API_VERSION};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn bus() -> Arc<EventBus> {
    EventBus::new("job-7", "crawl", 100, 20)
}

fn server(bus: &Arc<EventBus>) -> StreamServer {
    let status: eventstream::server::StatusFn =
        Box::new(|| Ok(json!({"seeds": ["http://x.onion/"], "out_dir": "/tmp/c"})));
    StreamServer::new(Arc::clone(bus), "127.0.0.1:0", None, Some(status))
        .unwrap()
        .start()
        .unwrap()
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    reader: BufReader<TcpStream>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body(mut self) -> Vec<u8> {
        let n: usize = self.header("Content-Length").unwrap().parse().unwrap();
        let mut body = vec![0; n];
        self.reader.read_exact(&mut body).unwrap();
        body
    }

    fn json(self) -> Value {
        serde_json::from_slice(&self.body()).unwrap()
    }

    /// One chunk of a chunked body; None at the terminating zero-length chunk.
    fn chunk(&mut self) -> Option<Vec<u8>> {
        let mut size = String::new();
        if self.reader.read_line(&mut size).ok()? == 0 {
            return None;
        }
        let n = usize::from_str_radix(size.trim(), 16).ok()?;
        let mut data = vec![0; n + 2];
        self.reader.read_exact(&mut data).ok()?;
        data.truncate(n);
        (n > 0).then_some(data)
    }
}

fn request(url: &str, path: &str, headers: &[(&str, &str)]) -> Response {
    let addr = url.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap();
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    Response {
        status,
        headers,
        reader,
    }
}

fn get(url: &str, path: &str) -> (u16, Value) {
    let r = request(url, path, &[]);
    (r.status, r.json())
}

/// Attaches to /events and collects lines on its own thread, the way `curl -sN` would.
struct Consumer {
    lines: Arc<Mutex<Vec<String>>>,
    done: Arc<Mutex<Option<bool>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Consumer {
    fn attach(url: &str, path: &str, headers: &[(&str, &str)]) -> Consumer {
        let (url, path) = (url.to_string(), path.to_string());
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(Mutex::new(None));
        let (l, d) = (Arc::clone(&lines), Arc::clone(&done));
        let handle = thread::spawn(move || {
            let h: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let mut r = request(&url, &path, &h);
            let mut pending = String::new();
            let terminated;
            loop {
                match r.chunk() {
                    Some(data) => {
                        pending.push_str(&String::from_utf8(data).unwrap());
                        while let Some(i) = pending.find('\n') {
                            let line = pending[..i].to_string();
                            pending.drain(..=i);
                            l.lock().unwrap().push(line);
                        }
                    }
                    None => {
                        terminated = true;
                        break;
                    }
                }
            }
            *d.lock().unwrap() = Some(terminated);
        });
        Consumer {
            lines,
            done,
            handle: Some(handle),
        }
    }

    fn wait_for(&self, count: usize, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        while self.lines.lock().unwrap().len() < count && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.lines.lock().unwrap().clone()
    }

    fn join(&mut self, timeout: Duration) -> Option<bool> {
        let deadline = Instant::now() + timeout;
        while self.done.lock().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if self.done.lock().unwrap().is_some() {
            self.handle.take().map(|h| h.join());
        }
        *self.done.lock().unwrap()
    }
}

fn parse(line: &str) -> Value {
    serde_json::from_str(line).unwrap_or_else(|e| panic!("{line:?}: {e}"))
}

const T: Duration = Duration::from_secs(3);

// ----------------------------------------------------------------- the stream

#[test]
fn a_consumer_is_told_where_it_is_before_anything_else() {
    let b = bus();
    let srv = server(&b);
    b.publish("crawl.file", json!({"url": "before"}));
    let c = Consumer::attach(&srv.url(), "/events", &[]);
    let hello = parse(&c.wait_for(1, T)[0]);
    assert_eq!(hello["kind"], "stream.hello");
    assert_eq!(hello["data"]["cursor"], 1);
    assert_eq!(hello["data"]["api"], API_VERSION);
}

#[test]
fn the_hello_line_is_spelled_as_the_reference_spells_it() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(&srv.url(), "/events?kinds=crawl", &[]);
    assert_eq!(
        c.wait_for(1, T)[0],
        "{\"kind\":\"stream.hello\",\"data\":{\"api\":1,\"run\":\"job-7\",\"mode\":\"crawl\",\
         \"cursor\":0,\"published\":0,\"filter\":{\"since\":null,\"kinds\":[\"crawl\"],\
         \"match\":null,\"shape\":\"ndjson\",\"heartbeat\":15.0},\
         \"hint\":\"reconnect with ?since=<the seq of your last line>\"}}"
    );
}

#[test]
fn events_arrive_while_the_run_is_still_going() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(&srv.url(), "/events", &[]);
    c.wait_for(1, T);
    b.publish(
        "crawl.file",
        json!({"url": "http://x.onion/a.txt", "size_bytes": 4}),
    );
    let lines = c.wait_for(2, T);
    assert_eq!(parse(&lines[1])["data"]["url"], "http://x.onion/a.txt");
}

#[test]
fn each_line_is_flushed_on_its_own() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(&srv.url(), "/events", &[]);
    c.wait_for(1, T);
    b.publish("crawl.file", json!({"url": "first"}));
    assert_eq!(c.wait_for(2, T).len(), 2);
    b.publish("crawl.file", json!({"url": "second"}));
    assert_eq!(c.wait_for(3, T).len(), 3);
}

#[test]
fn a_reconnect_picks_up_from_the_sequence_number_it_had() {
    let b = bus();
    let srv = server(&b);
    for i in 0..5 {
        b.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let c = Consumer::attach(&srv.url(), "/events?since=2", &[]);
    let lines = c.wait_for(4, T);
    let urls: Vec<Value> = lines[1..]
        .iter()
        .map(|l| parse(l)["data"]["url"].clone())
        .collect();
    assert_eq!(urls, [json!("u2"), json!("u3"), json!("u4")]);
}

#[test]
fn kinds_and_match_filter_before_anything_crosses_the_socket() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(
        &srv.url(),
        "/events?kinds=crawl.file&match=(?i)payroll",
        &[],
    );
    c.wait_for(1, T);
    b.publish("crawl.file", json!({"url": "http://x.onion/holiday.jpg"}));
    b.publish("crawl.dir", json!({"url": "http://x.onion/payroll/"}));
    b.publish(
        "crawl.file",
        json!({"url": "http://x.onion/payroll_2019.xlsx"}),
    );
    let lines = c.wait_for(2, T);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(c.wait_for(2, Duration::ZERO).len(), 2);
    assert!(parse(&lines[1])["data"]["url"]
        .as_str()
        .unwrap()
        .ends_with("payroll_2019.xlsx"));
}

#[test]
fn shape_line_is_something_you_can_pipe() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(&srv.url(), "/events?shape=line&kinds=crawl.file", &[]);
    c.wait_for(1, T);
    b.publish("crawl.file", json!({"url": "http://x.onion/a.txt"}));
    b.publish("crawl.progress", json!({"queued": 2}));
    let lines = c.wait_for(2, T);
    assert_eq!(lines[0], "# stream.hello run=job-7 mode=crawl cursor=0");
    assert_eq!(lines[1], "http://x.onion/a.txt");
}

#[test]
fn a_consumer_that_falls_behind_is_told_so_in_band() {
    let tiny = EventBus::new("job", "crawl", 10_000, 2);
    let mut srv = StreamServer::new(Arc::clone(&tiny), "127.0.0.1:0", None, None)
        .unwrap()
        .start()
        .unwrap();
    let c = Consumer::attach(&srv.url(), "/events?heartbeat=0", &[]);
    c.wait_for(1, T);
    thread::sleep(Duration::from_millis(200));
    for i in 0..50 {
        tiny.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let lines = c.wait_for(3, T);
    let gaps: Vec<Value> = lines
        .iter()
        .filter(|l| l.contains("stream.gap"))
        .map(|l| parse(l))
        .collect();
    assert!(!gaps.is_empty(), "{lines:?}");
    assert!(gaps[0]["data"]["lost"].as_u64().unwrap() > 0);
    assert!(gaps[0]["data"]["hint"]
        .as_str()
        .unwrap()
        .contains("on disk is complete"));
    srv.stop(Duration::from_millis(500));
}

#[test]
fn an_idle_run_still_writes_something() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(&srv.url(), "/events?heartbeat=1", &[]);
    let lines = c.wait_for(2, Duration::from_secs(4));
    assert_eq!(parse(&lines[1])["kind"], "stream.heartbeat");
}

#[test]
fn the_stream_ends_when_the_run_does_and_ends_its_body_properly() {
    let b = bus();
    let mut srv = server(&b);
    let mut c = Consumer::attach(&srv.url(), "/events", &[]);
    c.wait_for(1, T);
    b.publish("run.stop", json!({"stopped_because": "completed"}));
    srv.stop(Duration::from_secs(1));
    // Some(true): the terminating zero-length chunk arrived, not a hang-up.
    assert_eq!(c.join(T), Some(true));
    let lines = c.wait_for(0, Duration::ZERO);
    assert_eq!(parse(lines.last().unwrap())["kind"], "run.stop");
}

#[test]
fn a_consumer_that_vanishes_is_not_left_subscribed() {
    let b = bus();
    let srv = server(&b);
    let addr = srv.url().trim_start_matches("http://").to_string();
    for _ in 0..5 {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(b"GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
    }
    let deadline = Instant::now() + T;
    while b.subscribers() > 0 && Instant::now() < deadline {
        b.publish("crawl.file", json!({"url": "u"}));
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(b.subscribers(), 0);
}

#[test]
fn curl_sees_a_finished_run_as_a_success() {
    if std::process::Command::new("curl")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: needs curl");
        return;
    }
    let b = bus();
    let mut srv = server(&b);
    let child = std::process::Command::new("curl")
        .args(["-sN", &format!("{}/events", srv.url())])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(500));
    b.publish("run.stop", json!({"stopped_because": "completed"}));
    thread::sleep(Duration::from_millis(200));
    srv.stop(Duration::from_secs(1));
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert!(String::from_utf8_lossy(&out.stdout).contains("run.stop"));
}

#[test]
fn sse_is_available_for_anything_that_speaks_it() {
    let b = bus();
    let srv = server(&b);
    let c = Consumer::attach(&srv.url(), "/events", &[("Accept", "text/event-stream")]);
    c.wait_for(1, T);
    b.publish("crawl.file", json!({"url": "http://x.onion/a"}));
    let lines = c.wait_for(5, T);
    assert!(lines.iter().any(|l| l.starts_with("data: ")), "{lines:?}");
    assert!(lines.iter().any(|l| l == "id: 1"), "{lines:?}");
}

#[test]
fn sse_resumes_from_last_event_id() {
    let b = bus();
    let srv = server(&b);
    for i in 0..3 {
        b.publish("crawl.file", json!({"url": format!("u{i}")}));
    }
    let c = Consumer::attach(
        &srv.url(),
        "/events",
        &[("Accept", "text/event-stream"), ("Last-Event-ID", "2")],
    );
    let lines = c.wait_for(5, T);
    assert!(lines.contains(&"id: 3".to_string()) && !lines.contains(&"id: 2".to_string()));
}

// ----------------------------------------------------------------- the small endpoints

#[test]
fn health_is_a_liveness_check() {
    let srv = server(&bus());
    assert_eq!(
        get(&srv.url(), "/health"),
        (200, json!({"ok": true, "run": "job-7"}))
    );
}

#[test]
fn json_answers_are_indented_as_the_reference_writes_them() {
    let srv = server(&bus());
    let r = request(&srv.url(), "/health", &[]);
    assert_eq!(r.header("Content-Type"), Some("application/json"));
    assert_eq!(r.body(), b"{\n  \"ok\": true,\n  \"run\": \"job-7\"\n}\n");
}

#[test]
fn schema_documents_every_kind_the_run_can_publish() {
    let srv = server(&bus());
    let (_, payload) = get(&srv.url(), "/schema");
    let kinds: Vec<&str> = payload["kinds"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(kinds, KINDS.iter().map(|(k, _)| *k).collect::<Vec<_>>());
    assert_eq!(
        payload["envelope"],
        json!(["seq", "ts", "run", "mode", "kind", "data"])
    );
}

#[test]
fn status_carries_the_stream_and_the_run() {
    let b = bus();
    let srv = server(&b);
    b.publish("crawl.file", json!({"url": "u"}));
    let (_, payload) = get(&srv.url(), "/status");
    assert_eq!(payload["stream"]["kinds"], json!({"crawl.file": 1}));
    assert_eq!(payload["run"]["out_dir"], "/tmp/c");
}

#[test]
fn status_answers_even_when_the_run_cannot_describe_itself() {
    let broken: eventstream::server::StatusFn =
        Box::new(|| Err("RuntimeError: mid-collapse".to_string()));
    let srv = StreamServer::new(bus(), "127.0.0.1:0", None, Some(broken))
        .unwrap()
        .start()
        .unwrap();
    let (_, payload) = get(&srv.url(), "/status");
    assert!(payload["run"]["error"]
        .as_str()
        .unwrap()
        .contains("mid-collapse"));
}

#[test]
fn the_root_tells_a_human_what_to_type() {
    let srv = server(&bus());
    let r = request(&srv.url(), "/", &[]);
    let body = String::from_utf8(r.body()).unwrap();
    assert!(body.contains("/events") && body.contains("curl -sN"));
    assert!(body.starts_with("OnionAccelerator event stream (API v1), run job-7, mode crawl."));
}

#[test]
fn an_unknown_endpoint_says_what_does_exist() {
    let srv = server(&bus());
    let (code, payload) = get(&srv.url(), "/evens");
    assert_eq!(code, 404);
    assert!(payload["detail"].as_str().unwrap().contains("/events"));
}

#[test]
fn a_bad_query_is_refused_with_the_reason() {
    let srv = server(&bus());
    let (code, payload) = get(&srv.url(), "/events?match=(");
    assert_eq!(code, 400);
    assert!(payload["detail"].as_str().unwrap().contains("regex"));
}

#[test]
fn the_small_endpoints_keep_the_connection_alive() {
    let srv = server(&bus());
    let addr = srv.url().trim_start_matches("http://").to_string();
    let mut s = TcpStream::connect(&addr).unwrap();
    s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\nGET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut all = String::new();
    s.read_to_string(&mut all).unwrap();
    assert_eq!(all.matches("HTTP/1.1 200 OK").count(), 2, "{all}");
}

#[test]
fn a_method_other_than_get_is_not_implemented() {
    let srv = server(&bus());
    let addr = srv.url().trim_start_matches("http://").to_string();
    let mut s = TcpStream::connect(&addr).unwrap();
    s.write_all(b"POST /events HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
        .unwrap();
    let mut all = String::new();
    s.read_to_string(&mut all).unwrap();
    assert!(
        all.starts_with("HTTP/1.1 501 Unsupported method ('POST')\r\n"),
        "{all}"
    );
    assert!(
        all.contains("<p>Message: Unsupported method ('POST').</p>"),
        "{all}"
    );
}

// ----------------------------------------------------------------- access

#[test]
fn a_token_is_required_once_one_is_set() {
    let srv = StreamServer::new(bus(), "127.0.0.1:0", Some("s3cret".into()), None)
        .unwrap()
        .start()
        .unwrap();
    let r = request(&srv.url(), "/status", &[]);
    assert_eq!(r.status, 401);
    assert_eq!(
        r.header("WWW-Authenticate"),
        Some("Bearer realm=\"eventstream\"")
    );
    assert!(r.json()["detail"].as_str().unwrap().contains("Bearer"));
    assert_eq!(
        request(&srv.url(), "/status", &[("Authorization", "Bearer s3cret")]).status,
        200
    );
    assert_eq!(get(&srv.url(), "/status?token=s3cret").0, 200);
    assert_eq!(get(&srv.url(), "/status?token=wrong").0, 401);
    assert_eq!(get(&srv.url(), "/status?token=s%C3%A9").0, 401);
}

#[test]
fn binding_off_loopback_without_a_token_is_refused() {
    let err = StreamServer::new(bus(), "0.0.0.0:8787", None, None)
        .err()
        .unwrap();
    assert!(err.contains("refusing to bind"), "{err}");
    assert!(StreamServer::new(bus(), "0.0.0.0:8787", Some("t".into()), None).is_ok());
}

#[test]
fn a_request_for_someone_else_s_host_is_refused() {
    let srv = server(&bus());
    assert_eq!(
        request(&srv.url(), "/health", &[("Host", "evil.example.com")]).status,
        403
    );
    assert_eq!(
        request(&srv.url(), "/health", &[("Host", "localhost")]).status,
        200
    );
    assert_eq!(
        request(&srv.url(), "/health", &[("Host", "[::1]:9")]).status,
        200
    );
}

// ----------------------------------------------------------------- addresses

#[test]
fn a_bind_can_be_written_the_obvious_ways() {
    for (value, host, port) in [
        ("127.0.0.1:8787", "127.0.0.1", 8787),
        ("8787", "127.0.0.1", 8787),
        ("[::1]:9", "::1", 9),
        ("0.0.0.0:80", "0.0.0.0", 80),
        ("", "127.0.0.1", 8787),
    ] {
        assert_eq!(
            parse_bind(value).unwrap(),
            (host.to_string(), port),
            "{value:?}"
        );
    }
}

#[test]
fn a_bind_that_is_not_one_says_so() {
    for value in ["nonsense", "127.0.0.1:port", "127.0.0.1:99999", "::1"] {
        assert!(parse_bind(value).is_err(), "{value:?}");
    }
    assert_eq!(
        parse_bind("nonsense").unwrap_err(),
        "not a bind address: 'nonsense' (try 127.0.0.1:8787)"
    );
    assert_eq!(
        parse_bind("127.0.0.1:port").unwrap_err(),
        "not a port: 'port'"
    );
}

#[test]
fn loopback_is_recognised_however_it_is_spelled() {
    for h in [
        "127.0.0.1",
        "127.0.0.5",
        "::1",
        "localhost",
        "::ffff:127.0.0.1",
    ] {
        assert!(is_loopback(h), "{h}");
    }
    for h in ["0.0.0.0", "10.0.0.1", "example.com"] {
        assert!(!is_loopback(h), "{h}");
    }
}

#[test]
fn port_zero_picks_one_and_says_which() {
    let srv = StreamServer::new(bus(), "127.0.0.1:0", None, None)
        .unwrap()
        .start()
        .unwrap();
    assert!(srv.port() > 0 && srv.url().contains(&srv.port().to_string()));
}

#[test]
fn waiting_for_a_consumer_returns_once_one_attaches() {
    let srv = StreamServer::new(bus(), "127.0.0.1:0", None, None)
        .unwrap()
        .start()
        .unwrap();
    assert!(!srv.wait_for_consumer(Some(Duration::from_millis(50))));
    let _c = Consumer::attach(&srv.url(), "/events", &[]);
    assert!(srv.wait_for_consumer(Some(T)));
}
