//! Every wait on a server has an end. These are the holes in upstream ureq that
//! vendor/ureq/PATCHED.md lists: in each one a hostile or dying server could hold a lane, and
//! with it the whole run, for as long as it liked.

use rvtree::transport::http::{tls_config, Circuit, Failure, Outgoing, Reply, Verify};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::time::Duration;
use test_support::{read_one_request, RawServer};

const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
/// Far past every limit the tests set, so only a wait without an end reaches it.
const HUNG: Duration = Duration::from_secs(20);

fn circuit(read_timeout: Duration) -> Circuit {
    let timeouts = (Duration::from_secs(5), read_timeout);
    let tls = tls_config(&Verify::Off).unwrap();
    Circuit::new(0, None, "test".into(), timeouts, tls).unwrap()
}

fn get(circuit: &Circuit, url: &str, deadline: Option<Duration>) -> Result<Reply, Failure> {
    circuit.exchange(&Outgoing {
        method: "GET",
        url,
        headers: &[],
        body: None,
        deadline,
    })
}

/// Run `work` on a thread of its own and fail, rather than hang, if it does not come back.
fn in_time<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(work()));
    rx.recv_timeout(HUNG).expect("the request never ended")
}

fn timed_out(result: Result<Reply, Failure>) -> bool {
    matches!(result, Err(Failure::Timeout(_)))
}

/// Send `byte` over and over, well inside any read timeout.
fn trickle(mut sock: TcpStream, byte: &[u8]) {
    while sock.write_all(byte).is_ok() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_server_that_falls_silent_on_a_reused_connection() {
    let srv = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(OK);
        let _ = read_one_request(&sock);
        std::thread::sleep(HUNG * 2);
    });
    let url = srv.base();
    assert!(in_time(move || {
        let circuit = circuit(Duration::from_millis(500));
        let mut body = String::new();
        let mut first = get(&circuit, &url, None).unwrap();
        first.body().read_to_string(&mut body).unwrap();
        assert_eq!(body, "ok");
        drop(first);
        timed_out(get(&circuit, &url, None))
    }));
}

#[test]
fn a_silent_server_meets_the_read_timeout_even_with_a_long_deadline() {
    let srv = RawServer::start(|sock, _| {
        let _ = read_one_request(&sock);
        std::thread::sleep(HUNG * 2);
    });
    let url = srv.base();
    assert!(in_time(move || {
        let circuit = circuit(Duration::from_millis(500));
        timed_out(get(&circuit, &url, Some(HUNG * 2)))
    }));
}

#[test]
fn a_trickled_head_meets_the_deadline() {
    let srv = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nX-Pad: ");
        trickle(sock, b"a");
    });
    let url = srv.base();
    assert!(in_time(move || {
        let circuit = circuit(Duration::from_secs(5));
        timed_out(get(&circuit, &url, Some(Duration::from_secs(1))))
    }));
}

#[test]
fn a_trickled_tls_handshake_meets_the_deadline() {
    let srv = RawServer::start(|mut sock, _| {
        let mut hello = [0u8; 256];
        let _ = sock.read(&mut hello);
        // The start of a 16 KiB handshake record that never ends.
        let _ = sock.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]);
        trickle(sock, &[0]);
    });
    let url = srv.base().replace("http://", "https://");
    assert!(in_time(move || {
        let circuit = circuit(Duration::from_secs(5));
        timed_out(get(&circuit, &url, Some(Duration::from_secs(1))))
    }));
}

#[test]
fn a_redirect_target_that_is_not_ascii_is_percent_encoded() {
    let srv = RawServer::start(|mut sock, _| {
        let _ = read_one_request(&sock);
        let _ = sock.write_all(b"HTTP/1.1 302 Found\r\nLocation: /caf\xc3\xa9/\xff\r\n");
        let _ = sock.write_all(b"X-Name: caf\xc3\xa9\r\nContent-Length: 0\r\n\r\n");
    });
    let reply = get(&circuit(Duration::from_secs(5)), &srv.base(), None).unwrap();
    assert_eq!(reply.header("location"), Some("/caf%C3%A9/%FF"));
    assert_eq!(reply.header("x-name"), Some("caf\u{e9}"));
}
