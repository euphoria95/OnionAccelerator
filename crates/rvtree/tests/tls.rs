//! TLS against the self-signed certificate an onion service typically presents. Ported
//! from remote_viewer's test_tls.py.

mod support;

use std::sync::atomic::Ordering;
use support::*;

fn tls_server() -> RangeServer {
    RangeServer::with(RangeOptions {
        tls: Some(self_signed_tls()),
        ..Default::default()
    })
}

#[test]
fn self_signed_certificate_is_accepted_by_default() {
    let srv = tls_server();
    assert!(srv.url("test.zip").starts_with("https://"));
    let v = list_json(&srv.url("test.zip"), &[]);
    assert_eq!(v["meta"]["entries"], 14);
}

#[test]
fn ca_bundle_env_vars_cannot_re_enable_verification() {
    let srv = tls_server();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rvtree"))
        .args(["list", &srv.url("test.zip"), "--proxy", "none"])
        .env("SSL_CERT_FILE", "/nonexistent.pem")
        .env("REQUESTS_CA_BUNDLE", "/nonexistent.pem")
        .env("CURL_CA_BUNDLE", "/nonexistent.pem")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn self_signed_certificate_is_refused_when_verifying() {
    let srv = tls_server();
    let out = rvtree(&[
        "list",
        &srv.url("test.zip"),
        "--proxy",
        "none",
        "--verify-tls",
    ]);
    assert_eq!(out.status.code(), Some(1));
    // A message, not a traceback or a panic.
    let err = stderr(&out);
    assert!(err.starts_with("rvtree: "), "{err}");
    assert!(
        err.to_lowercase().contains("certificate") || err.to_lowercase().contains("tls"),
        "{err}"
    );
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn certificate_rejection_is_not_retried() {
    let srv = tls_server();
    let out = rvtree(&[
        "list",
        &srv.url("test.zip"),
        "--proxy",
        "none",
        "--verify-tls",
        "--circuits",
        "1",
        "--retries",
        "3",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        srv.http.connections.load(Ordering::SeqCst),
        1,
        "a bad certificate was retried"
    );
}

#[test]
fn a_ca_bundle_verifies_the_certificate_that_signed_it() {
    let srv = tls_server();
    let crt = fixture("selfsigned.crt");
    let v = list_json(
        &srv.url("test.zip"),
        &["--ca-bundle", crt.to_str().unwrap()],
    );
    assert_eq!(v["meta"]["entries"], 14);
}

#[test]
fn a_ca_bundle_that_did_not_sign_it_is_refused() {
    let srv = tls_server();
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.pem");
    // Any well-formed certificate other than the server's own will do: use a public root.
    let roots = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
    ];
    let Some(bundle) = roots.iter().find(|p| std::path::Path::new(p).exists()) else {
        eprintln!("skipping: no system CA bundle to use as the wrong bundle");
        return;
    };
    std::fs::copy(bundle, &other).unwrap();
    let out = rvtree(&[
        "list",
        &srv.url("test.zip"),
        "--proxy",
        "none",
        "--ca-bundle",
        other.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[test]
fn a_pinned_certificate_must_still_name_the_host() {
    // The fixture certificate names IP 127.0.0.1 only; reached as "localhost" it must
    // fail, bundle or no bundle.
    let srv = tls_server();
    let crt = fixture("selfsigned.crt");
    let url = srv.url("test.zip").replace("127.0.0.1", "localhost");
    let out = rvtree(&[
        "list",
        &url,
        "--proxy",
        "none",
        "--ca-bundle",
        crt.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}
