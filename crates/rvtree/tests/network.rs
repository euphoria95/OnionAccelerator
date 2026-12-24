//! Opt-in only: a listing through your own Tor client against a URL you choose.
//!
//!     RVTREE_NETWORK_URL=http://example.onion/archive.zip \
//!     RVTREE_NETWORK_PROXY=socks5h://127.0.0.1:9150 \
//!         cargo test --test network -- --ignored
//!
//! No URL is bundled, on purpose: the suite must never reach out on its own, and a
//! fixed benchmark target would identify whoever runs it.

mod support;

use support::*;

#[test]
#[ignore = "reaches the network through Tor; set RVTREE_NETWORK_URL to run"]
fn lists_a_real_archive_through_tor() {
    let Ok(url) = std::env::var("RVTREE_NETWORK_URL") else {
        eprintln!("RVTREE_NETWORK_URL is not set; nothing to do");
        return;
    };
    let proxy =
        std::env::var("RVTREE_NETWORK_PROXY").unwrap_or_else(|_| "socks5h://127.0.0.1:9150".into());
    let out = rvtree(&["list", &url, "--proxy", &proxy, "-f", "json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["meta"]["entries"].as_u64().unwrap() > 0);
}
