//! The stand-in for the reference's tqdm bars: one live line on stderr.
//!
//! Drawn only when stderr is a terminal, and at most ten times a second; elsewhere a
//! meter prints a single summary line when it finishes, so a log captured to a file is
//! not a wall of carriage returns. Log lines go through [`suspended`], which takes the
//! live line down while they print and puts it back after. The layout is not tqdm's and
//! is not part of parity.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
pub enum Unit {
    Bytes,
    Items(&'static str),
}

struct Inner {
    desc: String,
    /// Zero while it is not known.
    total: AtomicU64,
    unit: Unit,
    done: AtomicI64,
    started: Instant,
    last_draw: Mutex<Option<Instant>>,
}

static ACTIVE: Mutex<Option<Arc<Inner>>> = Mutex::new(None);

fn tty() -> bool {
    std::io::stderr().is_terminal()
}

/// tqdm's `unit_scale` rendering: 1.23M, 456k, 789.
fn scaled(n: f64) -> String {
    let mut n = n;
    for suffix in ["", "k", "M", "G", "T"] {
        if n.abs() < 999.5 {
            return if suffix.is_empty() {
                format!("{n:.0}")
            } else {
                format!("{n:.2}{suffix}")
            };
        }
        n /= 1000.0;
    }
    format!("{n:.2}P")
}

impl Inner {
    fn line(&self) -> String {
        let done = self.done.load(Ordering::Relaxed).max(0) as u64;
        let total = Some(self.total.load(Ordering::Relaxed)).filter(|t| *t > 0);
        let secs = self.started.elapsed().as_secs_f64();
        let (count, rate) = match self.unit {
            Unit::Bytes => {
                let rate = if secs > 0.0 { done as f64 / secs } else { 0.0 };
                let count = match total {
                    Some(t) => format!("{}B/{}B", scaled(done as f64), scaled(t as f64)),
                    None => format!("{}B", scaled(done as f64)),
                };
                (count, format!("{}B/s", scaled(rate)))
            }
            Unit::Items(u) => {
                let count = match total {
                    Some(t) => format!("{done}/{t}"),
                    None => done.to_string(),
                };
                (count, u.to_string())
            }
        };
        let pct = match total {
            Some(t) => format!("{:3.0}% ", 100.0 * done as f64 / t as f64),
            _ => String::new(),
        };
        format!("{}: {pct}{count} [{secs:.0}s, {rate}]", self.desc)
    }

    fn draw(&self, force: bool) {
        if !tty() {
            return;
        }
        let mut last = self.last_draw.lock().unwrap_or_else(|e| e.into_inner());
        if !force && last.is_some_and(|t| t.elapsed().as_millis() < 100) {
            return;
        }
        *last = Some(Instant::now());
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K{}", self.line());
        let _ = err.flush();
    }
}

/// One live meter. Finishing (dropping) it prints its final line.
pub struct Meter {
    inner: Arc<Inner>,
}

impl Meter {
    pub fn new(desc: impl Into<String>, total: Option<u64>, unit: Unit) -> Meter {
        let inner = Arc::new(Inner {
            desc: desc.into(),
            total: AtomicU64::new(total.unwrap_or(0)),
            unit,
            done: AtomicI64::new(0),
            started: Instant::now(),
            last_draw: Mutex::new(None),
        });
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(inner.clone());
        inner.draw(true);
        Meter { inner }
    }

    pub fn add(&self, n: u64) {
        add(&self.inner, n as i64);
    }

    /// A handle that can be moved to another thread to count progress.
    pub fn counter(&self) -> Counter {
        Counter {
            inner: self.inner.clone(),
        }
    }
}

/// Adds to a [`Meter`] from any thread.
#[derive(Clone)]
pub struct Counter {
    inner: Arc<Inner>,
}

impl Counter {
    /// Count bytes, or take back those of an attempt that was thrown away.
    pub fn adjust(&self, n: i64) {
        add(&self.inner, n);
    }

    pub fn set_total(&self, total: u64) {
        self.inner.total.store(total, Ordering::Relaxed);
    }
}

fn add(inner: &Arc<Inner>, n: i64) {
    inner.done.fetch_add(n, Ordering::Relaxed);
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if active.as_ref().is_some_and(|a| Arc::ptr_eq(a, inner)) {
        inner.draw(false);
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        let mine = active.as_ref().is_some_and(|a| Arc::ptr_eq(a, &self.inner));
        if mine {
            *active = None;
        }
        drop(active);
        let mut err = std::io::stderr().lock();
        if tty() {
            let _ = writeln!(err, "\r\x1b[2K{}", self.inner.line());
        } else {
            let _ = writeln!(err, "{}", self.inner.line());
        }
    }
}

/// Run `f` (which prints) with the live meter taken down, then redraw it.
pub fn suspended<R>(f: impl FnOnce() -> R) -> R {
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let live = active.is_some() && tty();
    if live {
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
    }
    let r = f();
    if let (true, Some(a)) = (live, active) {
        a.draw(true);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_matches_tqdm() {
        assert_eq!(scaled(789.0), "789");
        assert_eq!(scaled(1234.0), "1.23k");
        assert_eq!(scaled(5_242_880.0), "5.24M");
    }
}
