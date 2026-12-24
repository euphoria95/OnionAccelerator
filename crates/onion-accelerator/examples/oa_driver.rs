//! The port's side of `parity/oa_parity.sh`'s in-process cases: the same SPEC as
//! `parity/oa_driver.py`, run against the library.
//!
//!     oa_driver SPEC_JSON
//!
//! SPEC is {"mode": "multi"|"partial"|"speedtest"|"probe", "urls": [...], "proxies":
//! [...], "retries": N, "preserve_path": bool}. "probe" prints one JSON line per URL.

use onion_accelerator::config::DEFAULT_RETRIES;
use onion_accelerator::{download, logging, sizeprobe, speedtest};
use serde_json::{json, Value};

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn main() {
    let _ = *download::DOWNLOAD_MODE;
    let spec: Value =
        serde_json::from_str(&std::env::args().nth(1).expect("SPEC_JSON")).expect("SPEC is JSON");
    logging::setup(false).expect("log file");
    let (urls, proxies) = (strings(&spec["urls"]), strings(&spec["proxies"]));
    let retries = spec["retries"]
        .as_u64()
        .map(|r| r as usize)
        .unwrap_or(DEFAULT_RETRIES);
    let plan = download::Plan {
        retries,
        preserve_path: spec["preserve_path"].as_bool().unwrap_or(false),
        ..download::Plan::default()
    };
    match spec["mode"].as_str().unwrap_or("") {
        "multi" => drop(download::multi_download_mode(&urls, &proxies, &plan)),
        "partial" => drop(download::partial_download_mode(&urls, &proxies, &plan)),
        "speedtest" => speedtest::speedtest_mode(&urls, &proxies),
        "probe" => {
            for url in &urls {
                let p = sizeprobe::probe_remote_size(
                    url,
                    Some(&proxies[0]),
                    Some("Mozilla/5.0 (parity)"),
                );
                println!(
                    "{}",
                    json!({"url": url, "size": p.size, "reachable": p.reachable, "source": p.source, "error": p.error})
                );
            }
        }
        other => {
            eprintln!("oa_driver: unknown mode {other:?}");
            std::process::exit(2);
        }
    }
}
