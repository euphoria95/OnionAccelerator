//! `--mode tree`: rvtree over the proxy pool, called in-process.
//!
//! The point of the integration is the network layer: rvtree's pooled transport takes
//! the same `host:port` endpoints the download modes use, so a `--farm` of independent
//! Tor daemons gives a listing real parallelism. rvtree alone defaults to one daemon.

use crate::config::{
    LOCAL_TOR_SOCKS, LOGS_DIR, PORT_PROBE_TIMEOUT, TRANSFER_TIMEOUT, TREE_CIRCUITS_PER_ENDPOINT,
    TREE_HEDGE,
};
use crate::logging::job_id;
use crate::proxies::{
    discover_local_socks_ports, load_user_agents, port_is_open, resolve_proxies, user_agents,
};
use eventstream::EventBus;
use log::{error, info, warn};
use rvtree::transport::{PoolOptions, Transport, Verify};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Every token that looks like a URL. Only the last-resort target for the external-proxy
/// liveness check: it happily returns the value of rvtree's own `--proxy socks5://...`.
pub fn tree_urls(rv_args: &[String]) -> Vec<String> {
    rv_args
        .iter()
        .filter(|a| a.contains("://"))
        .cloned()
        .collect()
}

/// The URLs rvtree would read as its positional target, skipping option values.
///
/// A boolean flag ('-v') makes this under-detect, since the URL after it sits in what
/// looks like a value slot. That is the safe direction: rvtree then gets an extra
/// positional and says so, while over-detecting would reject a good command line.
pub fn rv_target_urls(rv_args: &[String]) -> Vec<String> {
    let mut urls = Vec::new();
    let mut previous: Option<&str> = None;
    for arg in rv_args.iter().skip(1) {
        let is_option = arg.starts_with('-');
        let in_value_slot =
            previous.is_some_and(|p| p.starts_with('-') && p != "--" && !p.contains('='));
        if !is_option && !in_value_slot && arg.contains("://") {
            urls.push(arg.clone());
        }
        previous = Some(arg);
    }
    urls
}

/// SOCKS endpoints for tree mode: a farm, else the local Tor client, else nothing.
///
/// Not `resolve_proxies`' local branch: falling back to the fixed 20-port list would
/// hand the transport twenty dead endpoints to time out on one at a time.
pub fn resolve_tree_endpoints(
    external: bool,
    test_url: Option<&str>,
    base_port: u16,
    count: usize,
    urls: &[String],
) -> Vec<String> {
    if external {
        return resolve_proxies(true, urls, test_url);
    }
    let live = discover_local_socks_ports(base_port, count, "127.0.0.1");
    if let (Some(first), Some(last)) = (live.first(), live.last()) {
        info!(
            "Discovered {} live local Tor SOCKS port(s) ({first} - {last}).",
            live.len()
        );
        return live;
    }
    let last_port = base_port as i64 + count as i64 - 1;
    let (host, port) = LOCAL_TOR_SOCKS.rsplit_once(':').expect("host:port");
    if port_is_open(host, port.parse().expect("port"), PORT_PROBE_TIMEOUT) {
        warn!(
            "No farm on 127.0.0.1:{base_port}-{last_port}; falling back to the local Tor client at {LOCAL_TOR_SOCKS}. That is a single daemon, so the listing runs one request at a time. For real parallelism start a farm first: 'sudo onion-accelerator --farm up --count 8'."
        );
        return vec![LOCAL_TOR_SOCKS.to_string()];
    }
    error!(
        "No SOCKS5 proxy found: nothing on 127.0.0.1:{base_port}-{last_port} and nothing on {LOCAL_TOR_SOCKS}. Start a farm with 'sudo onion-accelerator --farm up', or pass --external."
    );
    Vec::new()
}

/// The value of `--name value` or `--name=value` among rvtree's arguments; the last one wins.
fn value_of<'a>(rv_args: &'a [String], name: &str) -> Option<&'a str> {
    let mut found = None;
    let mut args = rv_args.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        if arg == name {
            found = args.next().map(String::as_str);
        } else if let Some(v) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            found = Some(v);
        }
    }
    found
}

/// The transport the connection flags among rvtree's arguments ask for.
///
/// rvtree reads them when it builds its own transport. Here it is handed one, so whatever is
/// not picked up at this point is accepted and does nothing. A value that does not parse is
/// left for rvtree, which refuses it by name.
fn transport_options(rv_args: &[String], proxies: &[String], retries: usize) -> PoolOptions {
    for name in ["--proxy", "--endpoints", "--endpoint-file", "--circuits"] {
        if value_of(rv_args, name).is_some() {
            warn!(
                "{name} has no effect under --mode tree, which uses the farm (see --base-port, \
                 --count and --external)."
            );
        }
    }
    let number = |name| value_of(rv_args, name).and_then(|v| v.parse::<usize>().ok());
    let verify = match value_of(rv_args, "--ca-bundle") {
        Some(path) => Verify::CaBundle(path.into()),
        None if rv_args.iter().any(|a| a == "--verify-tls") => Verify::On,
        None => Verify::Off, // onion services are their own authentication
    };
    PoolOptions {
        endpoints: proxies.to_vec(),
        circuits_per_endpoint: number("--circuits-per-endpoint")
            .unwrap_or(TREE_CIRCUITS_PER_ENDPOINT),
        user_agents: Some(match value_of(rv_args, "--user-agents") {
            Some(path) => load_user_agents(path),
            None => user_agents(),
        }),
        timeout: (
            TRANSFER_TIMEOUT.0,
            number("--timeout").map_or(TRANSFER_TIMEOUT.1, |s| Duration::from_secs(s as u64)),
        ),
        retries: number("--retries").unwrap_or(retries),
        verify,
        hedge: number("--hedge").unwrap_or(TREE_HEDGE),
        ..Default::default()
    }
}

/// One rvtree invocation over `proxies`. Returns rvtree's exit code.
pub fn tree_mode(
    rv_args: &[String],
    proxies: &[String],
    retries: usize,
    sink: Option<&Arc<EventBus>>,
) -> i32 {
    let mut rv_args = rv_args.to_vec();
    if !rv_args.iter().any(|a| a == "--log-file") {
        // rvtree writes its own full debug log; point it at this job so the run is
        // recoverable the way every other mode's is.
        let _ = std::fs::create_dir_all(LOGS_DIR);
        rv_args.push("--log-file".into());
        rv_args.push(format!("{LOGS_DIR}/rvtree_{}.log", job_id()));
    }
    let transport = match Transport::pooled(transport_options(&rv_args, proxies, retries)) {
        Ok(t) => t,
        Err(e) => {
            error!("Could not build the pooled transport: {e}");
            return 1;
        }
    };
    info!(
        "rvtree over {} lane(s): {}",
        transport.lanes(),
        rv_args.join(" ")
    );
    let argv: Vec<String> = std::iter::once("rvtree".to_string())
        .chain(rv_args)
        .collect();
    let walked = transport.clone();
    let code = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rvtree::cli::run(
            argv,
            Some(transport),
            sink.map(|b| &**b as &dyn rvtree::Sink),
        )
    })) {
        Ok(code) => code,
        Err(p) => {
            let what = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            error!("rvtree failed: {what}");
            1
        }
    };
    if let Some(bus) = sink {
        bus.publish(
            "run.stop",
            json!({"mode": "tree", "exit_code": code,
                   "stopped_because": if code == 0 { "finished" } else { "failed" },
                   "bytes_fetched": walked.bytes_fetched(),
                   "requests": walked.requests_made()}),
        );
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_option_value_that_looks_like_a_url_is_not_a_target() {
        assert!(rv_target_urls(&v(&["list", "--proxy", "socks5://127.0.0.1:9050"])).is_empty());
        assert_eq!(
            rv_target_urls(&v(&["list", "http://a.onion/x.rar", "-f", "json"])),
            ["http://a.onion/x.rar"]
        );
        assert_eq!(
            rv_target_urls(&v(&["list", "--proxy=socks5h://h:1", "http://a/x"])),
            ["http://a/x"]
        );
    }

    #[test]
    fn connection_flags_after_the_separator_reach_the_transport() {
        let proxies = v(&["127.0.0.1:1"]);
        let o = transport_options(&v(&["list", "http://a/x"]), &proxies, 7);
        assert_eq!(
            (o.hedge, o.circuits_per_endpoint, o.retries),
            (TREE_HEDGE, 1, 7)
        );
        assert_eq!(o.timeout, TRANSFER_TIMEOUT);
        assert!(matches!(o.verify, Verify::Off));

        let args = v(&[
            "list",
            "http://a/x",
            "--hedge=1",
            "--circuits-per-endpoint",
            "4",
            "--timeout",
            "9",
            "--retries",
            "0",
            "--verify-tls",
        ]);
        let o = transport_options(&args, &proxies, 7);
        assert_eq!((o.hedge, o.circuits_per_endpoint, o.retries), (1, 4, 0));
        assert_eq!(o.timeout.1, Duration::from_secs(9));
        assert!(matches!(o.verify, Verify::On));
        let o = transport_options(&v(&["list", "--ca-bundle", "ca.pem"]), &proxies, 7);
        assert!(matches!(o.verify, Verify::CaBundle(p) if p.to_string_lossy() == "ca.pem"));
    }
}
