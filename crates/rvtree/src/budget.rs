//! Ceilings on what an archive may make this program do.
//!
//! Every count, length and offset in an archive is a number chosen by whoever wrote it,
//! and for this tool that is the other side. So each kind of cost has a limit here,
//! checked *before* the cost is paid, and running into one is an ordinary error that
//! names the flag which raises it.
//!
//! The limits are for the archive as a whole: one budget travels with the entity, and
//! every reader made from it, including the parallel walkers, draws on the same one.

use crate::error::{Error, Result};
use crate::util::{hb, thousands};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const MIB: u64 = 1024 * 1024;

/// An honest two-hour listing over Tor made 7,540 requests.
pub const DEFAULT_MAX_REQUESTS: u64 = 250_000;
/// One header, index or directory. A zip of a million files has a central directory of
/// about 120 MiB.
pub const DEFAULT_MAX_METADATA: u64 = 256 * MIB;
/// A bound on memory and not only on patience: a 7z header of N empty names compresses to
/// almost nothing and becomes N entries.
pub const DEFAULT_MAX_ENTRIES: u64 = 2_000_000;
/// Decompressed bytes: of one extracted member, and of one xz block held in memory.
pub const DEFAULT_MAX_OUTPUT: u64 = 1024 * MIB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_requests: u64,
    pub max_metadata: u64,
    pub max_entries: u64,
    pub max_output: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_requests: DEFAULT_MAX_REQUESTS,
            max_metadata: DEFAULT_MAX_METADATA,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_output: DEFAULT_MAX_OUTPUT,
        }
    }
}

#[derive(Debug, Default)]
struct Spent {
    requests: u64,
    fetched: u64,
    /// Set for the length of one extraction whose cost cannot be known beforehand.
    max_fetch: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Budget {
    limits: Limits,
    spent: Mutex<Spent>,
    entries: AtomicU64,
}

/// `collect()`, for a parallel walker, that stops at the entry limit while collecting.
pub fn gather<T>(budget: &Budget, items: impl Iterator<Item = Result<T>>) -> Result<Vec<T>> {
    let mut out = Vec::new();
    for item in items {
        out.push(item?);
        if out.len() % 4096 == 0 {
            budget.count(out.len() as u64, "entries")?;
        }
    }
    Ok(out)
}

fn exceeded(what: String, flag: &str) -> Error {
    Error::Budget(format!("{what}. If this archive is trusted, raise {flag}."))
}

impl Budget {
    pub fn new(limits: Limits) -> Arc<Budget> {
        Arc::new(Budget {
            limits,
            ..Budget::default()
        })
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Called before each range request, with the number of bytes it will ask for.
    pub fn request(&self, length: u64) -> Result<()> {
        let (over, dear) = {
            let mut s = self.spent.lock().unwrap_or_else(|e| e.into_inner());
            s.requests += 1;
            s.fetched = s.fetched.saturating_add(length);
            (
                s.requests > self.limits.max_requests,
                s.max_fetch.filter(|&max| s.fetched > max),
            )
        };
        if over {
            return Err(exceeded(
                format!(
                    "reading this archive has taken more than {} requests",
                    thousands(self.limits.max_requests)
                ),
                "--max-requests",
            ));
        }
        match dear {
            Some(max) => Err(exceeded(
                format!(
                    "reaching this member takes more than {} of downloading",
                    hb(max)
                ),
                "--max-fetch",
            )),
            None => Ok(()),
        }
    }

    /// Start counting downloaded bytes against `limit` from here on.
    pub fn limit_fetch(&self, limit: Option<u64>) {
        let mut s = self.spent.lock().unwrap_or_else(|e| e.into_inner());
        s.fetched = 0;
        s.max_fetch = limit;
    }

    /// One more entry handed to the caller.
    pub fn entry(&self) -> Result<()> {
        let n = self.entries.fetch_add(1, Ordering::Relaxed) + 1;
        self.count(n, "entries")
    }

    pub fn metadata(&self, length: u64, what: &str) -> Result<()> {
        if length > self.limits.max_metadata {
            return Err(exceeded(
                format!(
                    "{what} is declared as {}, over the {} allowed for one header",
                    hb(length),
                    hb(self.limits.max_metadata)
                ),
                "--max-metadata",
            ));
        }
        Ok(())
    }

    pub fn count(&self, n: u64, what: &str) -> Result<()> {
        if n > self.limits.max_entries {
            return Err(exceeded(
                format!(
                    "this archive claims more than {} {what}",
                    thousands(self.limits.max_entries)
                ),
                "--max-entries",
            ));
        }
        Ok(())
    }

    pub fn output(&self, length: u64, what: &str) -> Result<()> {
        if length > self.limits.max_output {
            return Err(exceeded(
                format!(
                    "{what} unpacks to {} or more, over the limit of {}",
                    hb(length),
                    hb(self.limits.max_output)
                ),
                "--max-output",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(r: Result<()>) -> String {
        match r {
            Err(Error::Budget(m)) => m,
            other => panic!("expected a limit, got {other:?}"),
        }
    }

    #[test]
    fn each_limit_names_its_flag() {
        let b = Budget::new(Limits {
            max_requests: 2,
            max_metadata: MIB,
            max_entries: 1000,
            max_output: MIB,
        });
        assert!(b.metadata(MIB, "one header").is_ok());
        assert_eq!(
            message(b.metadata(1 << 30, "one tar header")),
            "one tar header is declared as 1.0 GiB, over the 1.0 MiB allowed for one header. \
             If this archive is trusted, raise --max-metadata."
        );
        assert_eq!(
            message(b.count(1001, "entries")),
            "this archive claims more than 1,000 entries. If this archive is trusted, raise \
             --max-entries."
        );
        assert!(message(b.output(2 * MIB, "'a'")).ends_with("raise --max-output."));
        assert!(b.request(1).is_ok() && b.request(1).is_ok());
        assert!(message(b.request(1)).ends_with("raise --max-requests."));
    }

    #[test]
    fn fetching_is_counted_from_when_the_limit_is_set() {
        let b = Budget::default();
        b.request(10 * MIB).unwrap();
        b.limit_fetch(Some(MIB));
        b.request(MIB).unwrap();
        assert!(message(b.request(1)).contains("more than 1.0 MiB of downloading"));
        b.limit_fetch(None);
        b.request(100 * MIB).unwrap();
    }
}
