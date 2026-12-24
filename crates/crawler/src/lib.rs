//! Recursive "Index of /" crawling over a pool of independent Tor circuits: the Rust
//! port of `crawler/`.
//!
//! Two halves, deliberately kept apart. The **engine** (frontier, circuit pool, fetcher,
//! report) moves bytes and knows nothing about what a listing looks like. The **listing
//! layer** ([`listing`]) decides what a fetched page means, driven by templates: one
//! small TOML file per known open-directory logic.

pub mod config;
pub mod crawl;
pub mod fetcher;
pub mod frontier;
pub mod indexparse;
pub mod job;
pub mod listing;
pub mod proxypool;
pub mod pyval;
pub mod report;
pub mod resume;
pub mod urlnorm;

pub use config::CrawlConfig;
pub use indexparse::parse_index;
pub use job::{Job, Sink};
pub use listing::{Entry, Listing, ListingEngine, Page, PageRequest, Profile, TemplateError};
