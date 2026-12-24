//! The types the crawl engine's parts hand to each other: one directory to fetch, and
//! where findings go.

use crate::listing::PageRequest;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a live consumer of a crawl looks like from in here: `sink(kind, record)`.
///
/// It must not block. The record is the one written to disk, unchanged. Err is a consumer
/// that choked on this record; it costs the run a log line and nothing else.
pub type Sink = Arc<dyn Fn(&str, &Value) -> Result<(), String> + Send + Sync>;

/// One directory to fetch.
///
/// `request` is how to ask for it. It is None for the overwhelmingly common case, a plain
/// GET of `url`, and carries a method, headers and a body for the targets that serve their
/// listings from an API.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub url: String,
    pub depth: usize,
    pub parent: Option<String>,
    pub attempt: usize,
    /// Not runnable before this. None is "now".
    pub not_before: Option<Instant>,
    pub request: Option<PageRequest>,
}

impl Job {
    pub fn new(url: &str, depth: usize) -> Job {
        Job {
            url: url.to_string(),
            depth,
            parent: None,
            attempt: 0,
            not_before: None,
            request: None,
        }
    }

    /// The request to send. Always there, so the fetcher has no special case.
    pub fn fetch(&self) -> PageRequest {
        self.request
            .clone()
            .unwrap_or_else(|| PageRequest::get(&self.url))
    }

    /// The same job, one attempt later, not runnable until `delay` from now.
    pub fn retry(&self, delay: Duration) -> Job {
        Job {
            attempt: self.attempt + 1,
            not_before: Some(Instant::now() + delay),
            ..self.clone()
        }
    }
}
