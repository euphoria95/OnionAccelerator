//! Where the SOCKS5 endpoints of a run come from, and the pool that hands them out.

use crate::config::{
    BASE_PORT, CONNECTIVITY_TIMEOUT, EXTERNAL_PROXIES_URL, LOCAL_TOR_SOCKS, MAX_EXTERNAL_PROXIES,
    MAX_WORKERS, PORT_PROBE_TIMEOUT, PROXY_TEST_URL, REQUEST_TIMEOUT, SPEEDTEST_CHUNK_SIZE,
    USERAGENTS_FILE,
};
use crate::net;
use crate::progress::{Meter, Unit};
use log::{debug, error, info, warn};
use rand::seq::SliceRandom;
use std::collections::HashSet;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

/// The list the reference finds beside itself in a checkout, for a file run anywhere else.
const BUILT_IN_USER_AGENTS: &str = include_str!("../../../data/UserAgents.tsv");

/// `load_user_agents`: the first column of a TSV; the built-in list if there is no such file.
pub fn load_user_agents(path: &str) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| BUILT_IN_USER_AGENTS.to_string());
    let agents: Vec<String> = text
        .lines()
        .map(|line| {
            line.trim()
                .split('\t')
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .filter(|ua| !ua.is_empty())
        .collect();
    if agents.is_empty() {
        return vec!["Mozilla/5.0 (Windows NT 10.0; Win64; x64)".into()];
    }
    agents
}

/// The user agents of this run, from `UserAgents.tsv` in the working directory if there
/// is one.
pub fn user_agents() -> Vec<String> {
    load_user_agents(USERAGENTS_FILE)
}

pub fn random_user_agent(uas: &[String]) -> String {
    uas.choose(&mut rand::thread_rng())
        .cloned()
        .unwrap_or_default()
}

/// `_port_is_open`: a TCP connect to host:port succeeds within `timeout`.
pub fn port_is_open(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|a| TcpStream::connect_timeout(&a, timeout).is_ok())
}

/// `discover_local_socks_ports`: the endpoints of host:base_port.. that accept a connect.
pub fn discover_local_socks_ports(base_port: u16, max_ports: usize, host: &str) -> Vec<String> {
    (0..max_ports)
        .filter_map(|i| {
            let port = base_port.checked_add(u16::try_from(i).ok()?)?;
            port_is_open(host, port, PORT_PROBE_TIMEOUT).then(|| format!("{host}:{port}"))
        })
        .collect()
}

/// `fetch_external_proxies`: 'host:port' lines from the external list. Read fresh on
/// every run and never written to disk. `url` is a parameter so tests never reach out.
pub fn fetch_external_proxies(url: &str) -> Vec<String> {
    info!("Fetching external proxy list from {url}");
    let text = (|| -> Result<String, net::NetError> {
        let agent = net::agent(None, (REQUEST_TIMEOUT, REQUEST_TIMEOUT))?;
        let mut resp = net::send(&agent, "GET", url, None, &[])?;
        if !resp.ok() {
            return Err(resp.status_error(url));
        }
        let mut body = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = resp.read_chunk(&mut buf)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    })();
    let text = match text {
        Ok(t) => t,
        Err(e) => {
            error!("Failed to fetch external proxies: {e}");
            return Vec::new();
        }
    };
    let mut endpoints = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // rsplit on ':' keeps IPv6 hosts (e.g. [::1]:9050) intact.
        match line.rsplit_once(':') {
            Some((host, port))
                if !host.is_empty()
                    && !port.is_empty()
                    && port.bytes().all(|b| b.is_ascii_digit()) =>
            {
                endpoints.push(format!("{host}:{port}"))
            }
            _ => debug!(
                "Skipping malformed proxy line: {}",
                crate::cli::argparse::py_repr(line)
            ),
        }
    }
    info!("Fetched {} candidate proxies.", endpoints.len());
    endpoints
}

/// `verify_proxy`: the proxy fetched at least one byte of `test_url` in time. An empty
/// 200 does not count as a working proxy.
pub fn verify_proxy(proxy: &str, test_url: &str, user_agents: &[String]) -> bool {
    let ua = random_user_agent(user_agents);
    let result = (|| -> Result<bool, net::NetError> {
        let agent = net::agent(Some(proxy), (CONNECTIVITY_TIMEOUT, CONNECTIVITY_TIMEOUT))?;
        let mut resp = net::send(&agent, "GET", test_url, Some(&ua), &[])?;
        if !resp.ok() {
            return Err(resp.status_error(test_url));
        }
        let mut buf = vec![0u8; SPEEDTEST_CHUNK_SIZE];
        Ok(resp.read_chunk(&mut buf)? > 0)
    })();
    match result {
        Ok(ok) => ok,
        Err(e) => {
            debug!("[proxy down] {proxy} via {test_url}: {e}");
            false
        }
    }
}

/// `verify_proxies`: check every candidate in parallel against one URL; keep those that pass.
pub fn verify_proxies(
    candidates: &[String],
    test_url: &str,
    user_agents: &[String],
) -> Vec<String> {
    info!(
        "Verifying connectivity of {} proxies against {test_url} ...",
        candidates.len()
    );
    let working = Mutex::new(Vec::new());
    {
        let meter = Meter::new(
            "Verifying proxies",
            Some(candidates.len() as u64),
            Unit::Items("proxy"),
        );
        std::thread::scope(|s| {
            for c in candidates {
                let (working, counter) = (&working, meter.counter());
                s.spawn(move || {
                    if verify_proxy(c, test_url, user_agents) {
                        working.lock().unwrap().push(c.clone());
                    }
                    counter.adjust(1);
                });
            }
        });
    }
    let working = working.into_inner().unwrap();
    info!(
        "{}/{} proxies passed the connectivity check.",
        working.len(),
        candidates.len()
    );
    working
}

/// `resolve_crawl_endpoints`: SOCKS5 endpoints for the crawler and the download modes.
///
/// `--socks` wins outright and is checked but never second-guessed: it is how one points at a
/// Tor daemon this program does not manage. Then `--external`, a live probe of the farm range,
/// a single local client, and an error. There is no falling back to a fixed port list: a long
/// transfer would spend itself timing out on endpoints that were never there.
pub fn resolve_crawl_endpoints(
    socks: Option<&[String]>,
    external: bool,
    test_url: Option<&str>,
    base_port: u16,
    count: usize,
    urls: &[String],
) -> Vec<String> {
    let open = |endpoint: &str| {
        endpoint.rsplit_once(':').is_some_and(|(host, port)| {
            port.parse()
                .is_ok_and(|port| port_is_open(host, port, PORT_PROBE_TIMEOUT))
        })
    };
    if let Some(socks) = socks {
        let (live, dead): (Vec<String>, Vec<String>) =
            socks.iter().cloned().partition(|endpoint| open(endpoint));
        if !dead.is_empty() {
            warn!(
                "--socks endpoints not accepting connections: {}",
                dead.join(", ")
            );
        }
        if live.is_empty() {
            error!("None of the --socks endpoints are reachable.");
        } else {
            info!(
                "Using {} explicitly configured SOCKS endpoint(s).",
                live.len()
            );
        }
        return live;
    }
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
    if open(LOCAL_TOR_SOCKS) {
        warn!("No farm on 127.0.0.1:{base_port}-{last_port}; falling back to the local Tor client at {LOCAL_TOR_SOCKS}. One daemon still gives you --circuits-per-endpoint isolated circuits, but a farm gives you independent guards too: 'sudo onion-accelerator --farm up --count 8'.");
        return vec![LOCAL_TOR_SOCKS.to_string()];
    }
    error!("No SOCKS5 proxy found: nothing on 127.0.0.1:{base_port}-{last_port} and nothing on {LOCAL_TOR_SOCKS}. Start a farm with 'sudo onion-accelerator --farm up', pass --socks host:port, or pass --external.");
    Vec::new()
}

/// `resolve_proxies`: local farm ports (falling back to the fixed list), or the external
/// list, capped and liveness-checked.
pub fn resolve_proxies(use_external: bool, urls: &[String], test_url: Option<&str>) -> Vec<String> {
    resolve_proxies_from(use_external, urls, test_url, EXTERNAL_PROXIES_URL)
}

pub fn resolve_proxies_from(
    use_external: bool,
    urls: &[String],
    test_url: Option<&str>,
    list_url: &str,
) -> Vec<String> {
    if !use_external {
        let live = discover_local_socks_ports(BASE_PORT, MAX_WORKERS, "127.0.0.1");
        if let (Some(first), Some(last)) = (live.first(), live.last()) {
            let port = |e: &String| {
                e.rsplit_once(':')
                    .map(|(_, p)| p.to_string())
                    .unwrap_or_default()
            };
            info!(
                "Discovered {} live local Tor SOCKS ports ({}-{}).",
                live.len(),
                port(first),
                port(last)
            );
            return live;
        }
        // Nothing listening: a Docker/manual setup that races the probe still gets a
        // chance with the fixed list.
        warn!(
            "No live SOCKS ports found on 127.0.0.1:{BASE_PORT}-{}. Start a farm with '--farm up' or launch your proxies, then retry. Falling back to the fixed port list.",
            BASE_PORT as usize + MAX_WORKERS - 1
        );
        return (0..MAX_WORKERS)
            .map(|i| format!("127.0.0.1:{}", BASE_PORT as usize + i))
            .collect();
    }

    warn!("[SECURITY] --external routes traffic through untrusted third-party proxies fetched from a remote list; this weakens the anonymity guarantees of a local Tor setup.");
    let mut candidates = fetch_external_proxies(list_url);
    if candidates.len() > MAX_EXTERNAL_PROXIES {
        candidates = candidates
            .choose_multiple(&mut rand::thread_rng(), MAX_EXTERNAL_PROXIES)
            .cloned()
            .collect();
        info!("Capped to {MAX_EXTERNAL_PROXIES} candidate proxies.");
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    // Verify against a dedicated test URL so real targets aren't leaked to proxies that
    // fail the check.
    let mut check_url = test_url
        .filter(|u| !u.is_empty())
        .unwrap_or(PROXY_TEST_URL)
        .to_string();
    if check_url.is_empty() {
        check_url = urls
            .choose(&mut rand::thread_rng())
            .cloned()
            .unwrap_or_default();
        warn!("[OPSEC] No --test-url / PROXY_TEST_URL configured; verifying proxies against a random target URL, which reveals it to every candidate proxy. Set a dedicated test URL to avoid this.");
    }
    verify_proxies(&candidates, &check_url, &user_agents())
}

/// `ProxyPool`: endpoints shared across a run. A failed attempt retries on a different
/// live proxy; if every one is parked as dead the pool hands them out anyway, since a
/// stale retry beats giving up, and one that later succeeds is rehabilitated.
pub struct ProxyPool {
    proxies: Vec<String>,
    state: Mutex<(usize, HashSet<String>)>,
}

impl ProxyPool {
    pub fn new(proxies: &[String]) -> ProxyPool {
        ProxyPool {
            proxies: proxies.to_vec(),
            state: Mutex::new((0, HashSet::new())),
        }
    }

    pub fn len(&self) -> usize {
        self.proxies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.proxies.is_empty()
    }

    /// A proxy, preferring live ones and avoiding `exclude` when possible.
    pub fn acquire(&self, exclude: Option<&str>) -> String {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n = self.proxies.len();
        for _ in 0..n {
            let proxy = &self.proxies[st.0 % n];
            st.0 += 1;
            if !st.1.contains(proxy) && Some(proxy.as_str()) != exclude {
                return proxy.clone();
            }
        }
        let proxy = self.proxies[st.0 % n].clone();
        st.0 += 1;
        proxy
    }

    pub fn mark_dead(&self, proxy: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .insert(proxy.to_string());
    }

    pub fn mark_alive(&self, proxy: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .remove(proxy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_file_the_built_in_user_agents_are_used() {
        let agents = load_user_agents("/nonexistent/UserAgents.tsv");
        assert!(agents.len() > 5, "{agents:?}");
        assert!(agents
            .iter()
            .all(|ua| ua.starts_with("Mozilla/5.0 (") && !ua.contains('\t')));
    }

    #[test]
    fn the_pool_rotates_skips_the_dead_and_falls_back() {
        let pool = ProxyPool::new(&["a".into(), "b".into(), "c".into()]);
        assert_eq!(pool.acquire(None), "a");
        assert_eq!(pool.acquire(None), "b");
        pool.mark_dead("c");
        assert_eq!(pool.acquire(None), "a");
        assert_eq!(pool.acquire(Some("b")), "a");
        for p in ["a", "b"] {
            pool.mark_dead(p);
        }
        // everything dead: the next in rotation, rather than nothing
        let got = pool.acquire(None);
        assert!(["a", "b", "c"].contains(&got.as_str()));
        pool.mark_alive("b");
        assert_eq!(pool.acquire(Some("x")), "b");
    }
}
