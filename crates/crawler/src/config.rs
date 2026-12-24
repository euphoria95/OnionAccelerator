//! Tunables and the run configuration for crawl mode: crawler/config.py.

use fancy_regex::Regex;
use std::time::Duration;

// ---------------------------------------------------------------- output layout

pub const CRAWLS_DIR: &str = "crawls";
pub const LISTING_FILE: &str = "listing.jsonl";
pub const DIRS_FILE: &str = "dirs.jsonl";
pub const FAILED_FILE: &str = "failed.jsonl";
/// The frontier's write-ahead journal: what `--resume` replays.
pub const FRONTIER_FILE: &str = "frontier.jsonl";
pub const STATS_FILE: &str = "stats.json";
pub const TREE_FILE: &str = "tree.txt";
pub const URLS_FILE: &str = "urls.txt";

// ---------------------------------------------------------------- network

/// Onion services are slow, and the slowest are not dead; each budget is set above the
/// observed worst case rather than at it.
pub const CONNECT_TIMEOUT: f64 = 90.0;
pub const READ_TIMEOUT: f64 = 180.0;
pub const TOTAL_TIMEOUT: f64 = 300.0;

/// Past this a body is abandoned and the fetch recorded as a failure, the cap named.
pub const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;
pub const READ_CHUNK: usize = 64 * 1024;

pub const BACKOFF_BASE: f64 = 2.0;
pub const BACKOFF_CAP: f64 = 60.0;
/// A Retry-After past this is the server saying "not today": the job is dropped.
pub const MAX_RETRY_AFTER: f64 = 300.0;

/// Consecutive failures on one endpoint before it is parked as dead.
pub const ENDPOINT_DEATH_STREAK: u32 = 3;

// ---------------------------------------------------------------- concurrency

pub const DEFAULT_CIRCUITS_PER_ENDPOINT: usize = 2;
pub const DEFAULT_PER_HOST: usize = 8;
pub const DEFAULT_MAX_DEPTH: Option<usize> = None;
pub const LANE_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// How often the run logs a progress line, and publishes crawl.progress.
pub const STATS_INTERVAL: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- streaming

pub const STREAM_BODY_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------- parsing

/// Below this a page is not treated as a directory index and is not expanded.
pub const INDEX_CONFIDENCE_THRESHOLD: f64 = 0.5;

/// Link text no directory entry ever legitimately has: a secondary net behind the
/// structural rules.
pub const JUNK_LINK_TEXT: &[&str] = &[
    "name",
    "last modified",
    "size",
    "description",
    "date",
    "type",
    "parent directory",
    "parent",
    "up",
    "..",
    "../",
    "\u{2191}",
    "back",
    "sort by name",
    "sort by date",
    "sort by size",
];

pub const ORDER_BFS: &str = "bfs";
pub const ORDER_DFS: &str = "dfs";

/// One crawl run's parameters. Built once from the CLI, then read-only.
#[derive(Clone, Debug)]
pub struct CrawlConfig {
    pub seeds: Vec<String>,
    pub max_depth: Option<usize>,
    pub order: String,
    pub workers: Option<usize>,
    pub circuits_per_endpoint: usize,
    pub per_host: usize,
    pub retries: usize,
    pub max_pages: Option<usize>,
    pub time_budget: Option<f64>,
    pub max_page_bytes: usize,
    pub connect_timeout: f64,
    pub read_timeout: f64,
    pub total_timeout: f64,
    pub allow_offsite: bool,
    pub include: Option<Regex>,
    pub exclude: Option<Regex>,
    pub switch_after: Option<usize>,
    pub download: bool,
    pub resume: Option<String>,
    pub profile: Option<String>,
    pub templates: Vec<String>,
    pub stream_bodies: bool,
    pub stream_body_bytes: usize,
    pub out_dir: String,
    pub job_id: String,
}

impl CrawlConfig {
    pub fn new(seeds: Vec<String>) -> CrawlConfig {
        CrawlConfig {
            seeds,
            max_depth: DEFAULT_MAX_DEPTH,
            order: ORDER_BFS.into(),
            workers: None,
            circuits_per_endpoint: DEFAULT_CIRCUITS_PER_ENDPOINT,
            per_host: DEFAULT_PER_HOST,
            retries: 3,
            max_pages: None,
            time_budget: None,
            max_page_bytes: MAX_PAGE_BYTES,
            connect_timeout: CONNECT_TIMEOUT,
            read_timeout: READ_TIMEOUT,
            total_timeout: TOTAL_TIMEOUT,
            allow_offsite: false,
            include: None,
            exclude: None,
            switch_after: None,
            download: false,
            resume: None,
            profile: None,
            templates: Vec::new(),
            stream_bodies: false,
            stream_body_bytes: STREAM_BODY_BYTES,
            out_dir: String::new(),
            job_id: String::new(),
        }
    }

    /// Compile a --include/--exclude regex, or None if it wasn't given.
    pub fn compile_filter(pattern: Option<&str>) -> Result<Option<Regex>, String> {
        match pattern.filter(|p| !p.is_empty()) {
            None => Ok(None),
            Some(p) => Regex::new(p).map(Some).map_err(|e| e.to_string()),
        }
    }
}
