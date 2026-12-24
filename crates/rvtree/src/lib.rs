//! rvtree: list and extract from very large remote archives over Tor, without
//! downloading them.
//!
//! Every supported format keeps its metadata somewhere a handful of HTTP Range requests
//! can reach, so a 100 GB archive costs kilobytes to read. This crate is the Rust port
//! of the Python `remote_viewer/rvtree` package, and its output is meant to be
//! byte-identical to it: see `parity/` for the harness that checks.

pub mod archive;
pub mod budget;
pub mod cli;
pub mod error;
pub mod fileio;
pub mod formats;
pub mod logging;
pub mod model;
pub mod progress;
pub mod pyjson;
pub mod render;
pub mod sink;
pub mod transport;
pub mod util;

pub use cli::run;
pub use error::{Error, Result};
pub use model::{Entry, Kind};
pub use sink::Sink;
pub use transport::Transport;
