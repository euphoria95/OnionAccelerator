//! A persistent index of what crawls and archive walks have found, scored and diffable:
//! the Rust port of `index/`. Same schema and version as the reference, so either program
//! opens a file the other wrote.

pub mod cli;
pub mod diff;
pub mod export;
pub mod fetch;
pub mod ingest;
pub mod live;
pub mod query;
pub mod rules;
pub mod store;

pub use store::{default_index_path, Index, IndexStoreError};
