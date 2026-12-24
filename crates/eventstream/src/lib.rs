//! Live event streaming for a run in progress: the Rust port of `eventstream/`.
//!
//! A crawl of an open directory over Tor takes hours, and everything it learns is written
//! to disk where nobody can read it until it stops. This is the other half: the run
//! publishes each fact as it learns it, and an external process reads them as they
//! happen.
//!
//! ```text
//! onion-accelerator --mode crawl --url http://example.onion/ --stream &
//! curl -sN 'http://127.0.0.1:8787/events?kinds=crawl.file&match=(?i)passw'
//! ```
//!
//! Three pieces, with a deliberately narrow seam between them: [`EventBus`] (the
//! sequence, the replay ring and the fan-out; it is itself an `rvtree::Sink`), the
//! [`Selector`] a consumer asked for, and the [`StreamServer`] that serves both.

pub mod bus;
pub mod filters;
pub mod server;

pub use bus::*;
pub use filters::{Selector, SelectorError};
pub use server::{is_loopback, parse_bind, StreamServer, API_VERSION, DEFAULT_BIND};
