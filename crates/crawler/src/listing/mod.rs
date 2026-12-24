//! Reading a listing: the scraping half of the crawler, with no crawl in it.
//! crawler/listing/.
//!
//! The engine (frontier, pool, fetcher, report) moves bytes; this decides what they
//! mean. Adding support for a target is a TOML file in `templates/`, not a patch here.

pub mod detect;
pub mod dom;
pub mod engine;
pub mod model;
pub mod navigate;
pub mod page;
pub mod profile;
pub mod registry;
pub mod rowtext;
pub mod strategies;

pub use detect::{detect, rank, render, Finding};
pub use engine::ListingEngine;
pub use model::{Entry, Listing, PageRequest};
pub use page::Page;
pub use profile::{Profile, TemplateError};
pub use registry::{describe, load_profiles, FALLBACK};
