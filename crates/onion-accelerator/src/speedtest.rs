//! `--mode speedtest`: measure every proxy against the first URL, then check every URL is
//! reachable and estimate how long each would take at the average speed.

use crate::config::{MAX_SPEEDTEST_BYTES, REQUEST_TIMEOUT, SPEEDTEST_CHUNK_SIZE};
use crate::net;
use crate::proxies::{random_user_agent, user_agents};
use crate::sizeprobe::probe_remote_size;
use log::{error, info, warn};
use rand::seq::SliceRandom;
use std::time::Instant;

/// One proxy's result.
#[derive(Clone, Debug, Default)]
pub struct SpeedResult {
    pub proxy: String,
    pub success: bool,
    pub downloaded_bytes: u64,
    pub speed_bps: f64,
    pub error: Option<String>,
}

/// `test_proxy_speed`: up to 5 MB of `url` through `proxy`, timed from the request.
pub fn test_proxy_speed(url: &str, proxy: &str, ua: &str) -> SpeedResult {
    let mut result = SpeedResult {
        proxy: proxy.to_string(),
        ..SpeedResult::default()
    };
    let start = Instant::now();
    let downloaded = (|| -> Result<u64, net::NetError> {
        let agent = net::agent(Some(proxy), (REQUEST_TIMEOUT, REQUEST_TIMEOUT))?;
        let mut resp = net::send(&agent, "GET", url, Some(ua), &[])?;
        if !resp.ok() {
            return Err(resp.status_error(url));
        }
        let mut buf = vec![0u8; SPEEDTEST_CHUNK_SIZE];
        let mut downloaded = 0u64;
        loop {
            let n = resp.read_chunk(&mut buf)?;
            if n == 0 {
                break;
            }
            downloaded += n as u64;
            if downloaded >= MAX_SPEEDTEST_BYTES as u64 {
                break;
            }
        }
        Ok(downloaded)
    })();
    match downloaded {
        Ok(d) => {
            let elapsed = start.elapsed().as_secs_f64().max(0.0001);
            result.downloaded_bytes = d;
            result.speed_bps = d as f64 / elapsed;
            result.success = true;
        }
        Err(e) => result.error = Some(e.message),
    }
    result
}

/// `check_url_availability`: (available, size, eta_seconds). Available means some probe
/// got an answer, not that HEAD succeeded: a server that answers 405 to HEAD but serves
/// the file is available.
pub fn check_url_availability(
    url: &str,
    proxy: &str,
    ua: Option<&str>,
    speed_bps: Option<f64>,
) -> (bool, Option<u64>, Option<f64>) {
    let probe = probe_remote_size(url, Some(proxy), ua);
    if !probe.reachable {
        error!(
            "URL not available: {url}, err={}",
            probe.error.as_deref().unwrap_or("None")
        );
        return (false, None, None);
    }
    let Some(size) = probe.size else {
        info!("URL available but no size info: {url}");
        return (true, None, None);
    };
    let eta = speed_bps.filter(|s| *s > 0.0).map(|s| size as f64 / s);
    (true, Some(size), eta)
}

/// `speedtest_mode`
pub fn speedtest_mode(urls: &[String], proxies: &[String]) {
    let Some(test_url) = urls.first() else {
        warn!("No URLs for speedtest.");
        return;
    };
    info!("[Speedtest] Testing first URL: {test_url}");
    let uas = user_agents();
    let results: Vec<SpeedResult> = std::thread::scope(|s| {
        let handles: Vec<_> = proxies
            .iter()
            .map(|proxy| {
                let uas = &uas;
                s.spawn(move || {
                    let ua = random_user_agent(uas);
                    info!("Testing proxy={proxy} ...");
                    test_proxy_speed(test_url, proxy, &ua)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("speed test thread"))
            .collect()
    });

    let mut speeds = Vec::new();
    info!("\n=== SPEEDTEST SUMMARY ===");
    for r in &results {
        if r.success {
            speeds.push(r.speed_bps);
            info!(
                "✅ Proxy {} => downloaded={} B, speed={:.2} KB/s",
                r.proxy,
                r.downloaded_bytes,
                r.speed_bps / 1024.0
            );
        } else {
            error!(
                "❌ Proxy {} => err={}",
                r.proxy,
                r.error.as_deref().unwrap_or("None")
            );
        }
    }
    info!("[DONE] Speedtest for proxies.\n");

    let avg = if speeds.is_empty() {
        warn!("[WARN] No successful proxies => no average speed.");
        None
    } else {
        let avg = speeds.iter().sum::<f64>() / speeds.len() as f64;
        info!(
            "[INFO] Average speed among working proxies: {:.2} KB/s",
            avg / 1024.0
        );
        Some(avg)
    };

    // A random working proxy for each availability check, not always the first.
    let working: Vec<&String> = results
        .iter()
        .filter(|r| r.success)
        .map(|r| &r.proxy)
        .collect();
    info!("[INFO] Checking availability for all URLs, computing ETA if possible:");
    for u in urls {
        let proxy = working
            .choose(&mut rand::thread_rng())
            .map(|p| p.as_str())
            .unwrap_or(proxies[0].as_str());
        let ua = random_user_agent(&uas);
        let (ok, size, eta) = check_url_availability(u, proxy, Some(&ua), avg);
        if !ok {
            error!("❌ Unavailable: {u}");
            continue;
        }
        match (size, eta) {
            (Some(size), Some(eta)) if eta != 0.0 => {
                info!("✅ {u}, size={size} B, ETA ~ {eta:.2} s")
            }
            (Some(size), _) => info!("✅ {u}, size={size} B, no ETA (no speed?)."),
            (None, _) => info!("✅ {u}, no size => no ETA."),
        }
    }
    info!("[DONE] Speedtest + availability check.\n");
}
