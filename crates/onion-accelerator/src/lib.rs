//! OnionAccelerator: multi/partial download, remote-archive listing and open-directory
//! crawling over a pool of SOCKS5 proxies (normally Tor), plus a native Tor-instance farm.
//!
//! The Rust port of `OnionAccelerator.py`. Python stays the reference until the parity
//! harness in `parity/` says otherwise.

pub mod cli;
pub mod config;
pub mod crawl;
pub mod download;
pub mod engine;
pub mod farm;
pub mod farm_process;
pub mod fullhelp;
pub mod index_mode;
pub mod interrupt;
pub mod logging;
pub mod net;
pub mod paths;
pub mod progress;
pub mod proxies;
pub mod pytextwrap;
pub mod sizeprobe;
pub mod speedtest;
pub mod stream;
pub mod torcontrol;
pub mod tree;
