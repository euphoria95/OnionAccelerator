//! `--mode multi` and `--mode partial`: URLs in, files out.
//!
//! Both run on [`crate::engine`]. What distinguishes them is only how many files are in
//! flight: multi runs many at once over the shared lanes, partial runs one at a time with
//! every lane on it.

use crate::config::{DOWNLOAD_DIR, PARTIAL_DOWNLOAD_DIR};
use crate::engine::{
    DownloadResult, Downloader, EngineConfig, Options, Sink, DEFAULT_PIECE_SIZE,
    EVENT_DOWNLOAD_START,
};
use crate::net;
use crate::paths::{extension, url_path, url_to_local_path, warn_on_path_collisions};
use crate::progress::{Counter, Meter, Unit};
use crate::proxies::user_agents;
use log::{error, info, warn};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

/// A download is an ordinary file, created at the process umask: `0666 & ~umask`. The
/// temp file it is staged in would otherwise keep `mkstemp`'s 0600. Sampled once; reading
/// the umask means setting it, so `main` forces this before any thread starts.
pub static DOWNLOAD_MODE: LazyLock<u32> = LazyLock::new(|| {
    // SAFETY: umask only swaps the process mask; it is restored on the next line.
    let mask = unsafe { libc::umask(0) };
    unsafe { libc::umask(mask) };
    0o666 & !(mask as u32)
});

/// Markup content types, and the target extensions for which markup is a plausible answer.
const MARKUP_TYPES: [&str; 2] = ["text/html", "application/xhtml+xml"];
const MARKUP_EXTENSIONS: [&str; 10] = [
    "", ".html", ".htm", ".xhtml", ".shtml", ".php", ".asp", ".aspx", ".jsp", ".cgi",
];

/// `_error_page_reason`: why this body is a server error page and not the requested file.
///
/// The status line cannot decide it: these file managers answer 404 while sending the
/// complete file, and 200 with a "not available" page in place of a 166 MB CAD model.
/// The content type against the target's extension can: a `.zip` answered with markup is
/// an error page on any server, whatever the status claims.
pub fn error_page_reason(url: &str, content_type: &str) -> Option<String> {
    let ctype = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !MARKUP_TYPES.contains(&ctype.as_str()) {
        return None;
    }
    let ext = extension(&url_path(url)).to_lowercase();
    if MARKUP_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    Some(format!(
        "server sent {ctype} for a '{ext}' target -- an error page, not the file"
    ))
}

/// `_check_response`: refuse unless the response carries the requested file.
pub fn check_answer(url: &str, status: u16, content_type: Option<&str>) -> Result<(), String> {
    let ctype = content_type.unwrap_or("");
    if let Some(reason) = error_page_reason(url, ctype) {
        return Err(format!("HTTP {status}: {reason}"));
    }
    if status >= 400 {
        if ctype.is_empty() {
            // A bad status with nothing to identify the body is just a bad status.
            return Err(net::status_error(status, url));
        }
        // A body that survived the check above is the file, mislabelled. Say so once,
        // loudly, because "downloaded 404s" is otherwise indistinguishable from a bug.
        warn!(
            "HTTP {status} for {url}, but the body is {ctype} and not an error page -- keeping it."
        );
    }
    Ok(())
}

/// What the two modes take from the command line.
#[derive(Clone)]
pub struct Plan {
    pub retries: usize,
    /// Mirror each URL's directories under the host instead of flattening to the basename.
    pub preserve_path: bool,
    pub piece_size: u64,
    pub fresh: bool,
    pub circuits_per_endpoint: usize,
    pub sink: Option<Sink>,
    pub job_id: Option<String>,
}

impl Default for Plan {
    fn default() -> Plan {
        Plan {
            retries: crate::config::DEFAULT_RETRIES,
            preserve_path: false,
            piece_size: DEFAULT_PIECE_SIZE,
            fresh: false,
            circuits_per_endpoint: 1,
            sink: None,
            job_id: None,
        }
    }
}

fn downloader(
    proxies: &[String],
    plan: &Plan,
    counter: Counter,
    sink: Option<Sink>,
) -> Result<Downloader, String> {
    let endpoints: Vec<Option<String>> = proxies.iter().cloned().map(Some).collect();
    let options = Options {
        circuits_per_endpoint: plan.circuits_per_endpoint,
        user_agents: user_agents(),
        config: EngineConfig {
            piece_size: plan.piece_size,
            retries: plan.retries,
            fresh: plan.fresh,
            file_mode: *DOWNLOAD_MODE,
            ..EngineConfig::default()
        },
        sink,
        job_id: plan.job_id.clone(),
        progress: Some(Arc::new(move |n| counter.adjust(n))),
    };
    Downloader::new(&endpoints, options).map_err(|e| e.to_string())
}

/// Every URL failed for one reason that no lane is to blame for (an unusable proxy address).
fn all_failed(urls: &[String], why: &str) -> Vec<DownloadResult> {
    error!("Could not set up the download lanes: {why}");
    urls.iter()
        .map(|url| DownloadResult {
            url: url.clone(),
            reason: Some(why.to_string()),
            ..DownloadResult::default()
        })
        .collect()
}

fn summarise(name: &str, results: &[DownloadResult]) {
    let failed: Vec<_> = results.iter().filter(|r| !r.ok).collect();
    info!(
        "{name}: {} of {} file(s) complete{}",
        results.len() - failed.len(),
        results.len(),
        if failed.is_empty() {
            String::new()
        } else {
            format!(", {} failed", failed.len())
        }
    );
    for r in failed {
        let mut state = r.path.clone().into_os_string();
        state.push(".oa-state");
        warn!(
            "[FAIL] {}: {}{}",
            r.url,
            r.reason.as_deref().unwrap_or(""),
            if PathBuf::from(state).exists() {
                "  (partial; rerun the same command to resume)"
            } else {
                ""
            }
        );
    }
}

/// `--mode multi`: every URL, many at once, over lanes shared by all of them.
///
/// A file that exhausts its retries is left resumable rather than deleted, and the run
/// carries on with the rest. One result per URL, in order.
pub fn multi_download_mode(
    urls: &[String],
    proxies: &[String],
    plan: &Plan,
) -> Vec<DownloadResult> {
    info!(
        "multi_download_mode: {} URLs, {} endpoint(s) x {} circuit(s), retries={}",
        urls.len(),
        proxies.len(),
        plan.circuits_per_endpoint,
        plan.retries
    );
    warn_on_path_collisions(urls, plan.preserve_path, DOWNLOAD_DIR);
    let items: Vec<(String, PathBuf)> = urls
        .iter()
        .map(|url| {
            let path = url_to_local_path(url, DOWNLOAD_DIR, plan.preserve_path);
            (url.clone(), path)
        })
        .collect();
    let meter = Meter::new("Multi-Download", None, Unit::Bytes);
    let results = match downloader(proxies, plan, meter.counter(), plan.sink.clone()) {
        Ok(d) => d.download_many(&items, d.lanes()),
        Err(why) => all_failed(urls, &why),
    };
    drop(meter);
    summarise("multi_download_mode", &results);
    results
}

/// `--mode partial`: the URLs one after another, every lane working on the current file.
pub fn partial_download_mode(
    urls: &[String],
    proxies: &[String],
    plan: &Plan,
) -> Vec<DownloadResult> {
    info!(
        "partial_download_mode: {} URLs, {} endpoint(s) x {} circuit(s), retries={}",
        urls.len(),
        proxies.len(),
        plan.circuits_per_endpoint,
        plan.retries
    );
    warn_on_path_collisions(urls, plan.preserve_path, PARTIAL_DOWNLOAD_DIR);
    let mut results = Vec::new();
    for (i, url) in urls.iter().enumerate() {
        info!("\n[{}/{}] Partial: {url}", i + 1, urls.len());
        let out = url_to_local_path(url, PARTIAL_DOWNLOAD_DIR, plan.preserve_path);
        let name = out
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let meter = Meter::new(format!("Partial: {name}"), None, Unit::Bytes);
        let (counter, publish) = (meter.counter(), plan.sink.clone());
        let sink: Sink = Arc::new(move |kind: &str, data: &Value| {
            // The size is only known once the probe has run; the start event carries it.
            if let (EVENT_DOWNLOAD_START, Some(size)) = (kind, data["size"].as_u64()) {
                counter.set_total(size);
            }
            if let Some(publish) = &publish {
                publish(kind, data);
            }
        });
        match downloader(proxies, plan, meter.counter(), Some(sink)) {
            Ok(d) => results.push(d.download(url, &out)),
            Err(why) => results.extend(all_failed(std::slice::from_ref(url), &why)),
        }
    }
    summarise("partial_download_mode", &results);
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_for_a_binary_target_is_an_error_page() {
        assert!(error_page_reason("http://h/a/B.STEP", "text/html; charset=utf-8").is_some());
        assert!(error_page_reason("http://h/a.zip?x=1", "application/xhtml+xml").is_some());
        assert_eq!(
            error_page_reason("http://h/a.zip", "TEXT/HTML").unwrap(),
            "server sent text/html for a '.zip' target -- an error page, not the file"
        );
    }

    #[test]
    fn markup_is_allowed_where_markup_is_plausible() {
        for url in [
            "http://h/",
            "http://h/index.php",
            "http://h/a/page.HTM",
            "http://h/dir/noext",
        ] {
            assert!(error_page_reason(url, "text/html").is_none(), "{url}");
        }
        assert!(error_page_reason("http://h/a.zip", "text/plain").is_none());
        assert!(error_page_reason("http://h/a.zip", "").is_none());
    }
}
