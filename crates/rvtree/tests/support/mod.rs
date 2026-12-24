//! rvtree's own test helpers: the binary under test. The servers live in the
//! `test-support` crate, shared with onion-accelerator's tests.

#![allow(dead_code)] // each test binary uses a different part of this module

use std::process::{Command, Output};

#[allow(unused_imports)] // cli.rs only needs the binary helpers
pub use test_support::*;

/// `rvtree ARGS...` as a subprocess, so stdout and the exit code are the real ones.
pub fn rvtree(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rvtree"))
        .args(args)
        .output()
        .expect("running the rvtree binary")
}

pub fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// `rvtree list URL --proxy none -f json`, parsed.
pub fn list_json(url: &str, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["list", url, "--proxy", "none", "-f", "json"];
    args.extend_from_slice(extra);
    let out = rvtree(&args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "rvtree {args:?} failed: {}",
        stderr(&out)
    );
    serde_json::from_slice(&out.stdout).expect("json output")
}
