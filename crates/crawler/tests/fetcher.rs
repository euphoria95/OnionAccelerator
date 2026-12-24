//! Ports of the fetcher checks in tests/test_socks_transport.py and tests/test_crawl_local.py:
//! the verdict of each kind of answer, redirects, body handling, and the transport failures
//! that Tor produces. The servers are local: an HTTP origin, a raw TCP server for the failures
//! HTTP cannot produce, and a SOCKS5 server standing in for a Tor daemon.

use crawler::fetcher::{backoff_delay, FetchResult, Fetcher, Verdict};
use crawler::job::Job;
use crawler::listing::PageRequest;
use crawler::proxypool::{CrawlPool, PoolOptions};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use test_support::{
    dead_port, read_one_request, HttpServer, RawServer, Request, Response, Socks5Server,
};

const PAGE: &str = "<html><body><a href=\"x/\">x/</a></body></html>";

fn options(endpoints: Vec<String>, direct: bool, read: Duration, total: Duration) -> PoolOptions {
    PoolOptions {
        endpoints,
        circuits_per_endpoint: 1,
        user_agents: vec!["Mozilla/5.0 (fetch test)".into()],
        connect_timeout: Duration::from_secs(5),
        read_timeout: read,
        total_timeout: total,
        direct,
    }
}

/// A fetcher whose lanes dial the targets directly.
fn direct_fetcher(max_page_bytes: usize) -> (Fetcher, Arc<CrawlPool>) {
    let pool = CrawlPool::create(options(
        vec!["127.0.0.1:19050".into()],
        true,
        Duration::from_secs(5),
        Duration::from_secs(10),
    ))
    .expect("pool");
    (Fetcher::new(pool.clone(), max_page_bytes), pool)
}

/// A fetcher whose one lane dials through `proxy`, a SOCKS5 server.
fn socks_fetcher(
    proxy: &Socks5Server,
    read: Duration,
    total: Duration,
) -> (Fetcher, Arc<CrawlPool>) {
    let pool = CrawlPool::create(options(vec![proxy.address()], false, read, total)).expect("pool");
    (Fetcher::new(pool.clone(), 1 << 20), pool)
}

fn get(fetcher: &Fetcher, url: &str) -> FetchResult {
    fetcher.fetch(&Job::new(url, 0), None).expect("lane")
}

fn fetch_with(fetcher: &Fetcher, request: PageRequest) -> FetchResult {
    let job = Job {
        request: Some(request.clone()),
        ..Job::new(&request.url, 0)
    };
    fetcher.fetch(&job, None).expect("lane")
}

fn request(url: &str, method: &str, body: Option<&str>) -> PageRequest {
    PageRequest {
        method: method.into(),
        body: body.map(String::from),
        ..PageRequest::get(url)
    }
}

/// An origin whose handler answers from `route`.
fn origin(route: impl Fn(&Request) -> Response + Send + Sync + 'static) -> HttpServer {
    HttpServer::start(Arc::new(move |r: &Request| route(r)), None)
}

fn html(body: &str) -> Response {
    Response::new(200)
        .header("Content-Type", "text/html; charset=utf-8")
        .body(body.as_bytes().to_vec())
}

// ---------------------------------------------------------------- a page, end to end

#[test]
fn a_page_is_read_through_the_proxy_on_the_lanes_own_circuit() {
    let srv = origin(|_| html(PAGE).header("Server", "test-origin"));
    let proxy = Socks5Server::new();
    let (fetcher, pool) = socks_fetcher(&proxy, Duration::from_secs(5), Duration::from_secs(10));
    let url = format!("{}/", srv.base());
    let result = get(&fetcher, &url);

    assert_eq!(result.verdict, Verdict::Ok, "{:?}", result.error);
    assert_eq!(result.status, Some(200));
    assert_eq!(result.final_url.as_deref(), Some(url.as_str()));
    assert_eq!(result.content_type, "text/html");
    assert_eq!(result.body.as_deref(), Some(PAGE));
    assert_eq!(result.nbytes, PAGE.len() as u64);
    assert_eq!(result.endpoint.as_deref(), Some(proxy.address().as_str()));
    assert!(result
        .headers
        .iter()
        .any(|(k, v)| k == "server" && v == "test-origin"));
    // The request went through the daemon, on a credential of its own.
    assert!(proxy
        .targets
        .lock()
        .unwrap()
        .iter()
        .any(|t| t.starts_with("127.0.0.1:")));
    let creds = proxy.credentials();
    assert!(!creds.contains_key("<anonymous>"));
    assert!(creds.keys().all(|c| c.starts_with("oa0:")), "{creds:?}");
    assert_eq!(pool.stats()[0]["requests"], serde_json::Value::from(1));
}

#[test]
fn the_record_has_the_fields_the_reference_writes() {
    let srv = origin(|_| html(PAGE));
    let (fetcher, _) = direct_fetcher(1 << 20);
    let result = get(&fetcher, &format!("{}/", srv.base()));
    let record = result.as_record();
    let keys: Vec<&str> = record.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "url",
            "final_url",
            "status",
            "content_type",
            "bytes",
            "elapsed_ms",
            "verdict",
            "error",
            "endpoint"
        ]
    );
    assert_eq!(record["verdict"], serde_json::Value::from("ok"));
}

// ---------------------------------------------------------------- tor's refusals

#[test]
fn extended_errors_decide_the_verdict() {
    // Tor's ExtendedErrors codes survive the transport and steer the retry policy.
    let table = [
        (0xF0u8, Verdict::Retry), // descriptor not found: back off, a circuit will not help
        (0xF2, Verdict::Retry),   // introduction failed
        (0xF7, Verdict::Retry),   // introduction timed out
        (0xF3, Verdict::Rotate),  // rendezvous failed: the one a fresh circuit can fix
        (0xF1, Verdict::Drop),    // descriptor invalid
        (0xF4, Verdict::Drop),    // client authorization missing
        (0xF6, Verdict::Drop),    // invalid onion address
    ];
    for (code, verdict) in table {
        let proxy = Socks5Server::refusing(code);
        let (fetcher, pool) =
            socks_fetcher(&proxy, Duration::from_secs(5), Duration::from_secs(10));
        let result = get(&fetcher, &format!("http://{}.test/", "a".repeat(56)));
        assert_eq!(
            result.verdict, verdict,
            "code {code:#x}: {:?}",
            result.error
        );
        assert_eq!(result.socks_reply, Some(code));
        assert!(
            result.error.as_deref().unwrap_or("").contains("(tor: "),
            "{:?}",
            result.error
        );
        // The daemon answered, so a refusal from the onion's side is not the endpoint's fault: a
        // dead target must not be able to park a healthy daemon.
        assert_eq!(pool.streak(&proxy.address()), Some(0));
        assert_eq!(pool.stats()[0]["failures"], serde_json::Value::from(0));
        // A DROP code is an answer from the far end, so it counts as a request the endpoint served.
        let expect = if verdict == Verdict::Drop { 1 } else { 0 };
        assert_eq!(
            pool.stats()[0]["requests"],
            serde_json::Value::from(expect),
            "code {code:#x}"
        );
    }
}

#[test]
fn a_plain_socks_refusal_rotates_and_counts_against_the_endpoint() {
    // Without ExtendedErrors tor says 'host unreachable' for every onion failure. That must rotate
    // and blame the endpoint, not fall through as unclassified.
    let proxy = Socks5Server::refusing(0x04);
    let (fetcher, pool) = socks_fetcher(&proxy, Duration::from_secs(5), Duration::from_secs(10));
    let result = get(&fetcher, "http://127.0.0.1:1/");
    assert_eq!(result.verdict, Verdict::Rotate);
    assert_eq!(result.socks_reply, None);
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or("")
            .starts_with("ProxyError: "),
        "{:?}",
        result.error
    );
    assert_eq!(pool.stats()[0]["failures"], serde_json::Value::from(1));
}

#[test]
fn a_daemon_that_cannot_be_reached_rotates() {
    let port = dead_port();
    let pool = CrawlPool::create(options(
        vec![format!("127.0.0.1:{port}")],
        false,
        Duration::from_secs(5),
        Duration::from_secs(10),
    ))
    .unwrap();
    let fetcher = Fetcher::new(pool.clone(), 1 << 20);
    let result = get(&fetcher, "http://127.0.0.1:1/");
    assert_eq!(result.verdict, Verdict::Rotate);
    assert_eq!(pool.stats()[0]["failures"], serde_json::Value::from(1));
}

// ---------------------------------------------------------------- statuses

#[test]
fn statuses_are_sorted_into_the_reference_verdicts() {
    let srv = origin(|r| match r.path() {
        "/503" => Response::error(503),
        "/429" => Response::error(429).header("Retry-After", "7"),
        "/500" => Response::error(500),
        "/404" => Response::error(404),
        "/418" => Response::error(418),
        "/204" => Response::new(204),
        _ => Response::new(200),
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let base = srv.base();

    let r = get(&fetcher, &format!("{base}/503"));
    assert_eq!((r.verdict, r.status), (Verdict::Retry, Some(503)));
    assert_eq!(r.error.as_deref(), Some("HTTP 503"));
    assert_eq!(r.retry_budget, None);

    let r = get(&fetcher, &format!("{base}/429"));
    assert_eq!(r.verdict, Verdict::Retry);
    assert_eq!(r.retry_after, Some(7.0));

    let r = get(&fetcher, &format!("{base}/500"));
    assert_eq!(
        (r.verdict, r.retry_budget),
        (Verdict::Retry, Some(1)),
        "an unknown 5xx gets one more try"
    );

    let r = get(&fetcher, &format!("{base}/404"));
    assert_eq!((r.verdict, r.status), (Verdict::Drop, Some(404)));

    let r = get(&fetcher, &format!("{base}/418"));
    assert_eq!(r.verdict, Verdict::Drop, "any other 4xx is permanent");

    let r = get(&fetcher, &format!("{base}/204"));
    assert_eq!(
        (r.verdict, r.status),
        (Verdict::Leaf, Some(204)),
        "no body and no type: not a listing"
    );
}

#[test]
fn retry_after_accepts_an_http_date() {
    let srv =
        origin(|_| Response::error(503).header("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT"));
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.verdict, Verdict::Retry);
    assert_eq!(
        r.retry_after,
        Some(0.0),
        "a date in the past is no wait at all"
    );
}

// ---------------------------------------------------------------- content

#[test]
fn a_file_is_a_leaf_and_its_body_is_never_read() {
    let srv = origin(|_| {
        Response::new(200)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", "1234")
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/f.bin", srv.base()));
    assert_eq!(r.verdict, Verdict::Leaf);
    assert_eq!(
        r.nbytes, 1234,
        "the declared length, since nothing was read"
    );
    assert_eq!(r.body, None);
    assert_eq!(r.error, None);
}

#[test]
fn a_page_over_the_cap_is_dropped_with_the_cap_named() {
    let big = "x".repeat(5000);
    let srv = origin(move |_| html(&big));
    let (fetcher, _) = direct_fetcher(100);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.verdict, Verdict::Drop);
    assert_eq!(
        r.error.as_deref(),
        Some("page over --max-page-bytes (100); raise it to read this directory")
    );
    assert!(r.nbytes > 100);
}

#[test]
fn charsets_decode_as_declared() {
    let srv = origin(|_| {
        Response::new(200)
            .header("Content-Type", "text/html; charset=ISO-8859-1")
            .body(vec![b'c', b'a', b'f', 0xE9])
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.body.as_deref(), Some("caf\u{e9}"));
}

#[test]
fn an_unknown_charset_falls_back_to_utf8() {
    let srv = origin(|_| {
        Response::new(200)
            .header("Content-Type", "text/html; charset=no-such-charset")
            .body("caf\u{e9}".as_bytes().to_vec())
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.body.as_deref(), Some("caf\u{e9}"));
}

#[test]
fn a_gzipped_body_is_decoded() {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(PAGE.as_bytes()).unwrap();
    let packed = enc.finish().unwrap();
    let srv = origin(move |_| {
        Response::new(200)
            .header("Content-Type", "text/html")
            .header("Content-Encoding", "gzip")
            .body(packed.clone())
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.verdict, Verdict::Ok, "{:?}", r.error);
    assert_eq!(r.body.as_deref(), Some(PAGE));
    assert_eq!(r.nbytes, PAGE.len() as u64, "bytes count what was decoded");
}

#[test]
fn a_brotli_body_retries_because_no_brotli_is_built_in() {
    // The reference has no brotli decoder in this environment; its response fails while its head
    // is parsed, as a client response error, which is a retry.
    let srv = origin(|_| {
        Response::new(200)
            .header("Content-Type", "text/html")
            .header("Content-Encoding", "br")
            .body(b"not brotli".to_vec())
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.verdict, Verdict::Retry);
    assert!(
        r.error.as_deref().unwrap_or("").starts_with(
            "ClientResponseError: 400, message='Can not decode content-encoding: brotli (br)"
        ),
        "{:?}",
        r.error
    );
}

#[test]
fn a_chunked_body_is_read_whole() {
    let srv = origin(|_| {
        let mut r = html(PAGE);
        r.chunked = true;
        r
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.body.as_deref(), Some(PAGE));
}

#[test]
fn an_http10_reply_without_a_length_runs_to_the_close() {
    let raw = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\nhello there");
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", raw.base()));
    assert_eq!(r.verdict, Verdict::Ok, "{:?}", r.error);
    assert_eq!(r.body.as_deref(), Some("hello there"));
}

// ---------------------------------------------------------------- redirects

#[test]
fn a_same_host_redirect_is_followed_and_the_final_url_is_recorded() {
    let srv = origin(|r| match r.path() {
        "/old/" => Response::new(301).header("Location", "/new/"),
        _ => html(PAGE),
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/old/", srv.base()));
    assert_eq!(r.verdict, Verdict::Ok, "{:?}", r.error);
    assert_eq!(r.final_url, Some(format!("{}/new/", srv.base())));
}

#[test]
fn an_off_host_redirect_is_dropped_and_never_followed() {
    let other = origin(|_| html(PAGE));
    let target = format!("{}/x/", other.base());
    let srv = origin(move |_| Response::new(302).header("Location", target.clone()));
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.verdict, Verdict::Drop);
    assert_eq!(r.error.as_deref(), Some("off-host redirect"));
    assert!(r
        .final_url
        .as_deref()
        .unwrap_or("")
        .starts_with(&other.base()));
}

#[test]
fn a_redirect_keeps_the_method_and_the_body() {
    // A 307 that turned a PROPFIND or a POST into a GET would fetch the wrong thing and report
    // success, so the method and body are re-sent with the redirect.
    let srv = origin(|r| match r.path() {
        "/r" => Response::new(307).header("Location", "/echo"),
        _ => html(&format!(
            "{} {}",
            r.method,
            String::from_utf8_lossy(&r.body)
        )),
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = fetch_with(
        &fetcher,
        request(&format!("{}/r", srv.base()), "POST", Some("which=dir")),
    );
    assert_eq!(r.verdict, Verdict::Ok, "{:?}", r.error);
    assert_eq!(r.body.as_deref(), Some("POST which=dir"));
}

#[test]
fn a_redirect_without_a_location_is_dropped() {
    let srv = origin(|_| Response::new(301));
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    assert_eq!(r.verdict, Verdict::Drop);
    assert_eq!(r.error.as_deref(), Some("redirect without Location"));
}

#[test]
fn a_sixth_redirect_is_refused() {
    let srv = origin(|r| {
        let n: usize = r.path().trim_start_matches("/h").parse().unwrap_or(0);
        Response::new(302).header("Location", format!("/h{}", n + 1))
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/h0", srv.base()));
    assert_eq!(r.verdict, Verdict::Drop);
    assert_eq!(r.error.as_deref(), Some("more than 5 redirects"));
}

// ---------------------------------------------------------------- the transport

#[test]
fn a_request_the_server_closes_before_answering_is_sent_again_when_idempotent() {
    // aiohttp retries an idempotent request once when the server had closed the connection.
    let raw = RawServer::start(|mut sock, index| {
        // Read the request first: closing with it unread would reset the connection, not close it.
        let _ = read_one_request(&sock);
        if index == 0 {
            return; // closed before any answer
        }
        let _ = sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\n\r\nok",
        );
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", raw.base()));
    assert_eq!(r.verdict, Verdict::Ok, "{:?}", r.error);
    assert_eq!(raw.connections.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn a_non_idempotent_request_the_server_closes_is_not_sent_again() {
    let raw = RawServer::start(|sock, _| {
        let _ = read_one_request(&sock); // read it, then close without answering
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = fetch_with(
        &fetcher,
        request(&format!("{}/", raw.base()), "PROPFIND", None),
    );
    assert_eq!(r.verdict, Verdict::Rotate);
    assert!(
        r.error
            .as_deref()
            .unwrap_or("")
            .starts_with("ServerDisconnectedError"),
        "{:?}",
        r.error
    );
    assert_eq!(raw.connections.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn a_body_cut_short_rotates() {
    let raw = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 100\r\n\r\nshort",
        );
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", raw.base()));
    assert_eq!(r.verdict, Verdict::Rotate);
    assert_eq!(
        r.error.as_deref(),
        Some("ClientPayloadError: Response payload is not completed")
    );
}

#[test]
fn a_silent_server_times_out_and_is_retried() {
    let raw = RawServer::start(|sock, _| {
        let _ = read_one_request(&sock);
        std::thread::sleep(Duration::from_secs(3));
    });
    let pool = CrawlPool::create(options(
        vec!["127.0.0.1:19050".into()],
        true,
        Duration::from_millis(300),
        Duration::from_secs(10),
    ))
    .unwrap();
    let fetcher = Fetcher::new(pool, 1 << 20);
    let started = Instant::now();
    let r = get(&fetcher, &format!("{}/", raw.base()));
    assert_eq!(r.verdict, Verdict::Retry, "{:?}", r.error);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the read timeout, not the server, ended it"
    );
}

#[test]
fn a_trickle_cannot_hold_a_lane_past_the_total_timeout() {
    // One byte every 100 ms, forever: the read timeout never fires, so the total must.
    let raw = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n");
        for _ in 0..600 {
            if sock.write_all(b" ").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let pool = CrawlPool::create(options(
        vec!["127.0.0.1:19050".into()],
        true,
        Duration::from_secs(5),
        Duration::from_secs(2),
    ))
    .unwrap();
    let fetcher = Fetcher::new(pool, 1 << 30);
    let started = Instant::now();
    let r = get(&fetcher, &format!("{}/", raw.base()));
    let took = started.elapsed();
    assert_eq!(r.verdict, Verdict::Retry, "{:?}", r.error);
    assert!(took < Duration::from_secs(8), "held the lane for {took:?}");
}

#[test]
fn a_head_that_trickles_cannot_hold_a_lane_past_the_total_timeout_either() {
    let raw = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nX-Pad: ");
        for _ in 0..600 {
            if sock.write_all(b"a").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let pool = CrawlPool::create(options(
        vec!["127.0.0.1:19050".into()],
        true,
        Duration::from_secs(5),
        Duration::from_secs(2),
    ))
    .unwrap();
    let started = Instant::now();
    let r = get(&Fetcher::new(pool, 1 << 30), &format!("{}/", raw.base()));
    let took = started.elapsed();
    assert_eq!(r.verdict, Verdict::Retry, "{:?}", r.error);
    assert_eq!(r.error.as_deref(), Some("TimeoutError:"));
    assert!(took < Duration::from_secs(8), "held the lane for {took:?}");
}

#[test]
fn a_plain_get_sends_the_reference_headers() {
    let srv = origin(|r| {
        let mut lines: Vec<String> = Vec::new();
        for name in [
            "accept",
            "accept-language",
            "accept-encoding",
            "connection",
            "user-agent",
        ] {
            lines.push(format!("{name}={}", r.header(name).unwrap_or("-")));
        }
        html(&lines.join("\n"))
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = get(&fetcher, &format!("{}/", srv.base()));
    let body = r.body.unwrap();
    assert!(
        body.contains("accept=text/html,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8"),
        "{body}"
    );
    assert!(body.contains("accept-language=en-US,en;q=0.9"), "{body}");
    assert!(
        body.contains("accept-encoding=gzip, deflate, zstd"),
        "{body}"
    );
    assert!(body.contains("connection=keep-alive"), "{body}");
    assert!(
        body.contains("user-agent=Mozilla/5.0 (fetch test)"),
        "{body}"
    );
}

#[test]
fn a_propfind_carries_its_body_and_a_default_text_type() {
    let srv = origin(|r| {
        html(&format!(
            "{} {} {} {}",
            r.method,
            r.header("content-type").unwrap_or("-"),
            r.header("content-length").unwrap_or("-"),
            String::from_utf8_lossy(&r.body)
        ))
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = fetch_with(
        &fetcher,
        request(&format!("{}/d/", srv.base()), "PROPFIND", Some("<q/>")),
    );
    assert_eq!(
        r.body.as_deref(),
        Some("PROPFIND text/plain; charset=utf-8 4 <q/>")
    );
}

#[test]
fn an_empty_bodied_propfind_says_its_length() {
    let srv = origin(|r| {
        html(&format!(
            "{} {}",
            r.method,
            r.header("content-length").unwrap_or("-")
        ))
    });
    let (fetcher, _) = direct_fetcher(1 << 20);
    let r = fetch_with(
        &fetcher,
        request(&format!("{}/d/", srv.base()), "PROPFIND", None),
    );
    assert_eq!(r.body.as_deref(), Some("PROPFIND 0"));
}

// ---------------------------------------------------------------- backoff and the record

#[test]
fn a_server_answer_is_the_backoff_when_it_gave_one() {
    assert_eq!(backoff_delay(0, Some(12.0)), 12.0);
    assert_eq!(backoff_delay(0, Some(10_000.0)), 300.0);
}

#[test]
fn a_connection_refused_by_the_host_rotates() {
    let (fetcher, _) = direct_fetcher(1 << 20);
    let port = dead_port();
    let r = get(&fetcher, &format!("http://127.0.0.1:{port}/"));
    assert_eq!(r.verdict, Verdict::Rotate);
    assert!(
        r.error
            .as_deref()
            .unwrap_or("")
            .starts_with("ClientConnectorError"),
        "{:?}",
        r.error
    );
}
