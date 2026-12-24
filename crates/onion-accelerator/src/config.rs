//! Every tunable of the reference's GLOBAL CONFIG, FARM, TREE and STREAM blocks, under
//! the same names. The reasoning behind each number lives next to it in
//! `OnionAccelerator.py`; the short form is kept here.

use std::time::Duration;

// ================== GLOBAL CONFIG ==================
pub const MAX_WORKERS: usize = 20; // e.g. ports 5000..5019
pub const BASE_PORT: u16 = 5000;
pub const CHUNK_SIZE: usize = 1024 * 64; // 64 KB
pub const MIN_PARTIAL_CHUNK_SIZE: u64 = 1024 * 1024; // 1 MB: don't split a file finer than this
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20); // connect

/// Connect and read budgets for anything that moves a file body, kept apart because one
/// number cannot serve both: the read half bounds a stalled circuit per socket read, not
/// the whole transfer, so it must be generous enough for a server that thinks for as long
/// as the file is big before its first byte.
pub const TRANSFER_TIMEOUT: (Duration, Duration) = (REQUEST_TIMEOUT, Duration::from_secs(20 * 6));
pub const USERAGENTS_FILE: &str = "UserAgents.tsv";
pub const URLS_FILE: &str = "URLs.txt";

pub const DOWNLOAD_DIR: &str = "downloads";
pub const PARTIAL_DOWNLOAD_DIR: &str = "partials";
pub const LOGS_DIR: &str = "logs";
pub const DEFAULT_RETRIES: usize = 3;

// Speedtest.
pub const MAX_SPEEDTEST_BYTES: usize = 5 * 1024 * 1024; // 5 MB
pub const SPEEDTEST_CHUNK_SIZE: usize = 1024 * 64;

/// External proxy list (--external): fetched fresh every run, never persisted.
pub const EXTERNAL_PROXIES_URL: &str =
    "https://raw.githubusercontent.com/euphoria95/external-tor-proxies/refs/heads/main/proxies.txt";
pub const MAX_EXTERNAL_PROXIES: usize = 100; // hard cap on threads/proxies for external mode
pub const CONNECTIVITY_TIMEOUT: Duration = Duration::from_secs(15); // per-proxy liveness check

/// The URL hit to confirm a candidate external proxy is alive. Empty means "fall back to
/// a random target URL", which leaks that target to every candidate; --test-url overrides.
pub const PROXY_TEST_URL: &str = ""; // e.g. "http://your-own-service.onion/ping"

// =========== NATIVE TOR FARM (--farm) ============
// SAFETY: farm operations act ONLY on instances whose name matches FARM_RE and is not in
// FARM_RESERVED, so a stray --farm destroy can never stop or purge a user's own
// relay/client instances (e.g. "relay2", "torclient").
pub const TOR_INSTANCE_PREFIX: &str = "oa";
pub const FARM_RE: &str = r"^oa\d+$";
pub const FARM_RESERVED: [&str; 3] = ["default", "relay2", "torclient"];
pub const TOR_INSTANCES_DIR: &str = "/etc/tor/instances";
pub const TOR_LIB_DIR: &str = "/var/lib/tor-instances";
pub const TOR_RUN_DIR: &str = "/run/tor-instances";
pub const BOOTSTRAP_TIMEOUT: u64 = 120; // seconds to wait for each instance to reach 100%
pub const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(300); // per-port liveness probe
/// Gap between restarting one farm instance and the next when '--farm up' applies a
/// changed torrc: the pool is never cold all at once.
pub const FARM_RESTART_STAGGER: Duration = Duration::from_secs(2);

/// --farm-tune: torrc lines appended to every farm instance, as (line, why) pairs.
/// "{mem}" is filled in by `farm::farm_mem_budget`.
pub const FARM_TUNE_SAFE: [(&str, &str); 4] = [
    (
        "DormantClientTimeout 7 days",
        "§4.4 Safe: the default 24 h put the whole farm to sleep between runs",
    ),
    (
        "DormantCanceledByStartup 1",
        "§4.4 Safe: a farm brought up on purpose is never dormant at start",
    ),
    (
        "CircuitsAvailableTimeout 21600",
        "§5.2 Safe: keep predicted onion circuits built through gaps between jobs",
    ),
    (
        "MaxMemInQueues {mem} MB",
        "§10.2 Safe: N instances must not each budget for the whole host's RAM",
    ),
];
pub const FARM_TUNE_AGGRESSIVE_EXTRA: [(&str, &str); 1] = [(
    "MaxCircuitDirtiness 1800",
    "§5 Trade-off: reuse a circuit for 30 min, not 10; more linkable, fewer builds",
)];
/// The profile names, in the reference's dict order (they are argparse choices).
pub const FARM_TUNE_NAMES: [&str; 3] = ["off", "onion", "onion-aggressive"];
pub const FARM_TUNE_HEADER: &str = "# --farm-tune ";

/// FARM_TUNE_PROFILES[tune]: the (line, why) pairs a profile appends.
pub fn farm_tune_profile(tune: &str) -> Vec<(&'static str, &'static str)> {
    match tune {
        "onion" => FARM_TUNE_SAFE.to_vec(),
        "onion-aggressive" => FARM_TUNE_SAFE
            .iter()
            .chain(FARM_TUNE_AGGRESSIVE_EXTRA.iter())
            .copied()
            .collect(),
        _ => Vec::new(),
    }
}

/// FARM_TUNE_SOCKS_FLAGS[tune]: ExtendedErrors is a SocksPort flag, not an option.
pub fn farm_tune_socks_flags(tune: &str) -> &'static str {
    match tune {
        "onion" | "onion-aggressive" => " ExtendedErrors",
        _ => "",
    }
}

/// Tor's ExtendedErrors SOCKS replies, for the download modes' log lines.
pub const TOR_SOCKS_REPLIES: [(u8, &str); 8] = [
    (0xF0, "onion descriptor not found"),
    (0xF1, "onion descriptor invalid"),
    (0xF2, "onion introduction failed"),
    (0xF3, "onion rendezvous failed"),
    (0xF4, "onion client authorization missing"),
    (0xF5, "onion client authorization wrong"),
    (0xF6, "invalid onion address"),
    (0xF7, "onion introduction timed out"),
];

// =========== REMOTE ARCHIVE TREE (--mode tree) ===========
/// rvtree's subcommands, mirrored: --url has to know where rvtree expects its URL.
pub const TREE_SUBCOMMANDS: [&str; 3] = ["list", "extract", "probe"];
pub const TREE_CIRCUITS_PER_ENDPOINT: usize = 1;
pub const TREE_HEDGE: usize = 3; // copies of a small range raced across endpoints
pub const LOCAL_TOR_SOCKS: &str = "127.0.0.1:9150"; // a personal Tor client, used when no farm is up

// =========== STREAMING API (--stream) ===========
pub const STREAM_BIND: &str = "127.0.0.1:8787";
pub const STREAM_BUFFER: usize = 10000;
pub const STREAM_BODY_BYTES: usize = 64 * 1024;
/// How long a run waits at the end for consumers to read what it just published. Bounded:
/// the JSONL on disk is complete, so a wedged grep must not hold the process open.
pub const STREAM_DRAIN: Duration = Duration::from_secs(5);
/// Ceiling on what the replay ring may hold when --stream-bodies is on.
pub const STREAM_BODY_RING_BYTES: usize = 64 * 1024 * 1024;

// =========== CRAWL ===========
// crawler/config.py's values, which build_parser() falls back to when the crawler cannot
// be imported. They are the defaults the flags show until the crawler is ported.
pub const CRAWLS_DIR: &str = "crawls";
pub const DEFAULT_CIRCUITS_PER_ENDPOINT: usize = 2;
pub const DEFAULT_PER_HOST: usize = 8;
pub const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;
pub const CONNECT_TIMEOUT: f64 = 90.0;
pub const READ_TIMEOUT: f64 = 180.0;
pub const TOTAL_TIMEOUT: f64 = 300.0;
