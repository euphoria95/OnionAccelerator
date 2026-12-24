//! Live progress display, for runs that would otherwise be silent for minutes.
//!
//! Text goes through `log` (`-v`, `-vv`, `--debug`), pushed from wherever a fact is
//! known. The bar here *polls* instead: on a timer it samples the transport's counters,
//! the walker's position and an entry tally, which keeps the cost on the hot path — one
//! call per entry, per xz block, per RAR header — down to an atomic store.
//!
//! Everything is written to stderr. stdout carries payload and must stay byte-identical
//! whether or not a bar is drawn.

use crate::transport::Transport;
use crate::util::{hb, human_bytes, thousands};
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const REDRAW_INTERVAL: Duration = Duration::from_millis(125);
const PLAIN_INTERVAL: Duration = Duration::from_secs(2);
const RATE_WINDOW: f64 = 4.0;
const MIN_TWO_LINE_WIDTH: usize = 60;
const BAR_CELLS: usize = 22;

type Poll = Box<dyn Fn() -> u64 + Send + Sync>;

struct State {
    stage: String,
    detail: String,
    poll: Option<Poll>,
    unit: &'static str,
    painted: usize,
    last_plain: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
    started: Instant,
}

/// Stage and progress display on stderr; safe to call from any thread. Disabled
/// instances answer every method and do nothing, so callers never branch.
pub struct Reporter {
    enabled: AtomicBool,
    ansi: bool,
    color: bool,
    interval: Duration,
    state: Mutex<State>,
    transport: RwLock<Option<Transport>>,
    pos: AtomicU64,
    high: AtomicU64,
    total: AtomicU64,
    block: AtomicI64,
    blocks: AtomicU64,
    entries: AtomicU64,
    stop: (Mutex<bool>, Condvar),
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn dumb() -> bool {
    std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false)
}

fn term_width() -> usize {
    terminal_size::terminal_size_of(std::io::stderr())
        .map(|(w, _)| w.0 as usize)
        .unwrap_or(80)
        .min(100)
}

fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 3600 {
        return format!("{}:{:02}", s / 60, s % 60);
    }
    format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

fn clip(text: &str, width: usize) -> String {
    let len = text.chars().count();
    if width <= 1 || len <= width {
        return text.to_string();
    }
    let keep: String = text.chars().take((width - 2).max(1)).collect();
    format!("{keep}…")
}

impl Reporter {
    pub fn new(enabled: bool, ansi: bool) -> Reporter {
        Reporter {
            enabled: AtomicBool::new(enabled),
            ansi,
            color: ansi && std::env::var_os("NO_COLOR").is_none(),
            interval: if ansi {
                REDRAW_INTERVAL
            } else {
                PLAIN_INTERVAL
            },
            state: Mutex::new(State {
                stage: String::new(),
                detail: String::new(),
                poll: None,
                unit: "bytes",
                painted: 0,
                last_plain: None,
                samples: VecDeque::new(),
                started: Instant::now(),
            }),
            transport: RwLock::new(None),
            pos: AtomicU64::new(0),
            high: AtomicU64::new(0),
            total: AtomicU64::new(0),
            block: AtomicI64::new(-1),
            blocks: AtomicU64::new(0),
            entries: AtomicU64::new(0),
            stop: (Mutex::new(false), Condvar::new()),
            thread: Mutex::new(None),
        }
    }

    pub fn disabled() -> Reporter {
        Reporter::new(false, false)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // -- what the rest of the crate calls --------------------------------------

    /// Read bytes, requests and throughput from the transport's own counters.
    pub fn attach(&self, transport: &Transport) {
        *self.transport.write().unwrap_or_else(|e| e.into_inner()) = Some(transport.clone());
    }

    /// Announce a pipeline step. Logged at INFO *and* shown on the bar.
    pub fn stage(&self, name: &str, detail: &str) {
        if detail.is_empty() {
            log::info!(target: "rvtree::stage", "{name}");
        } else {
            log::info!(target: "rvtree::stage", "{name:<15} {detail}");
        }
        let mut st = self.lock();
        st.stage = name.to_string();
        st.detail = detail.to_string();
        st.poll = None;
        self.pos.store(0, Ordering::Relaxed);
        self.high.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.block.store(-1, Ordering::Relaxed);
        self.blocks.store(0, Ordering::Relaxed);
    }

    /// Follow anything that can answer "how far" without doing I/O. The no-I/O rule is
    /// the important one: a poll that touched the network would turn a cosmetic bar
    /// into real Tor traffic.
    pub fn track_bytes(&self, poll: Poll, total: u64) {
        let mut st = self.lock();
        st.poll = Some(poll);
        st.unit = "bytes";
        self.total.store(total, Ordering::Relaxed);
    }

    /// Push a position, for walkers whose progress is not a stream's `tell()`.
    pub fn position(&self, pos: u64, total: u64) {
        self.pos.store(pos, Ordering::Relaxed);
        self.high.fetch_max(pos, Ordering::Relaxed);
        if total > 0 {
            self.total.store(total, Ordering::Relaxed);
        }
    }

    pub fn block(&self, index: usize, count: usize) {
        self.block.store(index as i64, Ordering::Relaxed);
        self.blocks.store(count as u64, Ordering::Relaxed);
    }

    pub fn entry(&self) {
        self.entries.fetch_add(1, Ordering::Relaxed);
    }

    // -- lifecycle -------------------------------------------------------------

    pub fn start(self: &Arc<Self>) {
        if !self.is_enabled() {
            return;
        }
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        self.lock().started = Instant::now();
        let me = self.clone();
        *slot = std::thread::Builder::new()
            .name("rvtree-progress".into())
            .spawn(move || me.run())
            .ok();
    }

    /// Stop and leave the cursor on a clean line, whatever happens next.
    pub fn close(&self) {
        {
            let (lock, cv) = &self.stop;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = thread {
            let _ = t.join();
        }
        let mut st = self.lock();
        self.erase(&mut st);
        self.enabled.store(false, Ordering::Relaxed);
    }

    /// Clear the bar for the duration of `f`, so a log line lands on an empty row.
    pub fn suspended<R>(&self, f: impl FnOnce() -> R) -> R {
        let mut st = self.lock();
        self.erase(&mut st);
        f()
    }

    // -- rendering -------------------------------------------------------------

    fn run(&self) {
        let (lock, cv) = &self.stop;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let (guard, _) = cv
                .wait_timeout(stopped, self.interval)
                .unwrap_or_else(|e| e.into_inner());
            stopped = guard;
            if *stopped {
                return;
            }
            drop(stopped);
            self.draw();
            stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    fn draw(&self) {
        let mut st = self.lock();
        if !self.is_enabled() {
            return;
        }
        if let Some(poll) = &st.poll {
            let pos = poll();
            self.pos.store(pos, Ordering::Relaxed);
            // tar seeks backwards for continuation records; only the high-water mark is
            // shown, because a bar that goes into reverse looks like a bug.
            self.high.fetch_max(pos, Ordering::Relaxed);
        }
        let lines = self.compose(&mut st, term_width());
        if self.ansi {
            self.paint(&mut st, &lines);
        } else {
            let now = Instant::now();
            if st.last_plain.is_none_or(|t| now - t >= PLAIN_INTERVAL) {
                st.last_plain = Some(now);
                let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
                self.write(&text);
            }
        }
    }

    fn compose(&self, st: &mut State, width: usize) -> Vec<String> {
        let head = self.head(st);
        let tail = self.tail(st);
        if !self.ansi || width < MIN_TWO_LINE_WIDTH {
            return vec![clip(&format!("{head}  {}", tail.trim()), width)];
        }
        vec![
            self.emphasise(&clip(&head, width)),
            self.dim(&clip(&tail, width)),
        ]
    }

    fn emphasise(&self, line: &str) -> String {
        if !self.color {
            return line.to_string();
        }
        match line.split_once("  ") {
            Some((name, rest)) => format!("\x1b[1m{name}\x1b[0m  {rest}"),
            None => format!("\x1b[1m{line}\x1b[0m"),
        }
    }

    fn dim(&self, text: &str) -> String {
        if self.color {
            format!("\x1b[2m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn fraction(&self) -> Option<f64> {
        let total = self.total.load(Ordering::Relaxed);
        if total > 0 {
            return Some((self.high.load(Ordering::Relaxed) as f64 / total as f64).min(1.0));
        }
        let blocks = self.blocks.load(Ordering::Relaxed);
        if blocks > 0 {
            let block = self.block.load(Ordering::Relaxed);
            return Some(((block + 1) as f64 / blocks as f64).min(1.0));
        }
        None
    }

    fn head(&self, st: &State) -> String {
        let mut bits = vec![if st.stage.is_empty() {
            "working".to_string()
        } else {
            st.stage.clone()
        }];
        let blocks = self.blocks.load(Ordering::Relaxed);
        if blocks > 0 {
            bits.push(format!(
                "block {}/{}",
                self.block.load(Ordering::Relaxed) + 1,
                blocks
            ));
        } else if !st.detail.is_empty() {
            bits.push(st.detail.clone());
        }
        let total = self.total.load(Ordering::Relaxed);
        if total > 0 && st.unit == "bytes" {
            bits.push(format!(
                "{} / {}",
                hb(self.high.load(Ordering::Relaxed)),
                hb(total)
            ));
        }
        let line = bits.join("  ");
        match self.fraction() {
            None => format!("{line}  {}", self.marquee(st)),
            Some(f) => format!("{line}  {} {:3.0}%", self.bar(f), f * 100.0),
        }
    }

    fn tail(&self, st: &mut State) -> String {
        let mut parts = Vec::new();
        let transport = self
            .transport
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(t) = &transport {
            let fetched = t.bytes_fetched() + t.bytes_inflight();
            parts.push(format!("{} fetched", hb(fetched)));
            parts.push(format!("{} req", t.requests_made()));
            if let Some(rate) = self.rate(st, t, fetched) {
                parts.push(format!("{}/s", human_bytes(rate)));
            }
        }
        let entries = self.entries.load(Ordering::Relaxed);
        if entries > 0 {
            parts.push(format!("{} entries", thousands(entries)));
        }
        let elapsed = st.started.elapsed().as_secs_f64();
        parts.push(clock(elapsed));
        if let Some(f) = self.fraction() {
            if f > 0.02 && elapsed > 2.0 {
                parts.push(format!("ETA {}", clock(elapsed * (1.0 - f) / f)));
            }
        }
        format!("  {}", parts.join(" · "))
    }

    /// Bytes per second over the last few seconds, not over the whole run.
    fn rate(&self, st: &mut State, t: &Transport, fetched: u64) -> Option<f64> {
        let now = Instant::now();
        st.samples.push_back((now, fetched));
        while st.samples.len() > 1 && (now - st.samples[0].0).as_secs_f64() > RATE_WINDOW {
            st.samples.pop_front();
        }
        let (first_t, first_bytes) = st.samples[0];
        let span = (now - first_t).as_secs_f64();
        if span < 0.5 {
            return (t.bytes_fetched() > 0).then(|| t.throughput());
        }
        Some(fetched.saturating_sub(first_bytes) as f64 / span)
    }

    fn bar(&self, frac: f64) -> String {
        let filled = (frac * BAR_CELLS as f64).round() as usize;
        format!("[{}{}]", "█".repeat(filled), "░".repeat(BAR_CELLS - filled))
    }

    fn marquee(&self, st: &State) -> String {
        let span = BAR_CELLS - 3;
        let at = (st.started.elapsed().as_secs_f64() * 8.0) as usize % (2 * span);
        let at = if at < span { at } else { 2 * span - at };
        format!("[{}{}{}]", "░".repeat(at), "███", "░".repeat(span - at))
    }

    fn paint(&self, st: &mut State, lines: &[String]) {
        let mut buf = String::new();
        if st.painted > 0 {
            buf.push_str(&format!("\x1b[{}A", st.painted));
        }
        for line in lines {
            buf.push_str("\r\x1b[2K");
            buf.push_str(line);
            buf.push('\n');
        }
        st.painted = lines.len();
        self.write(&buf);
    }

    fn erase(&self, st: &mut State) {
        if st.painted == 0 {
            return;
        }
        let n = st.painted;
        st.painted = 0;
        self.write(&format!("\x1b[{n}A{}\x1b[{n}A", "\r\x1b[2K\n".repeat(n)));
    }

    fn write(&self, text: &str) {
        let mut err = std::io::stderr().lock();
        if err
            .write_all(text.as_bytes())
            .and_then(|()| err.flush())
            .is_err()
        {
            self.enabled.store(false, Ordering::Relaxed);
        }
    }
}

// The reporter is process-global rather than threaded through every parser, for the
// same reason `log` is: one job per process, and a dozen signatures would otherwise need
// a new parameter to carry it.
static ACTIVE: RwLock<Option<Arc<Reporter>>> = RwLock::new(None);
static NULL: std::sync::LazyLock<Arc<Reporter>> =
    std::sync::LazyLock::new(|| Arc::new(Reporter::disabled()));

/// The reporter for this run, or a disabled one when nothing is active.
pub fn get() -> Arc<Reporter> {
    ACTIVE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| NULL.clone())
}

/// Build the reporter the CLI flags ask for. `auto` draws only into a real terminal.
pub fn make(when: &str, quiet: bool) -> Arc<Reporter> {
    let interactive = std::io::stderr().is_terminal() && !dumb();
    let enabled = if quiet || when == "never" {
        false
    } else if when == "always" {
        true
    } else {
        interactive
    };
    Arc::new(Reporter::new(enabled, interactive))
}

/// Make `reporter` the active one until the guard drops.
pub struct Active {
    reporter: Arc<Reporter>,
    previous: Option<Arc<Reporter>>,
}

pub fn activate(reporter: Arc<Reporter>) -> Active {
    let previous = ACTIVE
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .replace(reporter.clone());
    reporter.start();
    Active { reporter, previous }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.reporter.close();
        *ACTIVE.write().unwrap_or_else(|e| e.into_inner()) = self.previous.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_and_clip() {
        assert_eq!(clock(5.0), "0:05");
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(clip("abcdef", 4), "ab…");
        assert_eq!(clip("abc", 10), "abc");
    }

    #[test]
    fn disabled_reporter_is_inert() {
        let r = Reporter::disabled();
        r.stage("walk", "x");
        r.entry();
        r.position(5, 10);
        r.close();
        assert!(!r.is_enabled());
    }
}
