//! Diagnostics on stderr, in the reference's three shapes.
//!
//! Errors keep the `rvtree: message` shape; `-v` stage lines are bare; everything else
//! says which module it came from. `--debug` (and every line of `--log-file`) adds the
//! time since start and the thread name. Console output goes through the progress
//! reporter so that a log line never lands on top of a live bar.

use crate::progress;
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, Once, RwLock};
use std::time::Instant;

struct Config {
    console: LevelFilter,
    debug: bool,
    file: Option<Mutex<File>>,
}

static CONFIG: RwLock<Option<Config>> = RwLock::new(None);
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);
static INSTALL: Once = Once::new();
/// Set by a host program that owns the process-wide logger (see [`hosted`]).
static HOSTED: AtomicBool = AtomicBool::new(false);

struct Logger;

static LOGGER: Logger = Logger;

/// `rvtree::transport::pooled` -> `transport.pooled`, as the Python logger names read.
fn short(target: &str) -> String {
    let t = target.strip_prefix("rvtree::").unwrap_or(target);
    t.replace("::", ".")
}

fn format_debug(record: &Record) -> String {
    let mut head = format!(
        "{:7.3}s {:<16} ",
        STARTED.elapsed().as_secs_f64(),
        short(record.target())
    );
    let thread = std::thread::current();
    if let Some(name) = thread.name().filter(|n| *n != "main") {
        head.push_str(&format!("[{name}] "));
    }
    format!("{head}{}", safe_lines(&record.args().to_string()))
}

fn format_console(record: &Record) -> String {
    let message = safe_lines(&record.args().to_string());
    if record.level() <= Level::Warn {
        return format!("rvtree: {message}");
    }
    if record.target() == "rvtree::stage" {
        return message;
    }
    format!("{:<16} {message}", short(record.target()))
}

/// Messages quote archive members and server headers; see `render::safe`.
fn safe_lines(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').map(crate::render::safe).collect();
    lines.join("\n")
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner());
        match cfg.as_ref() {
            Some(c) => metadata.level() <= c.console || c.file.is_some(),
            None => metadata.level() <= Level::Warn,
        }
    }

    fn log(&self, record: &Record) {
        // Only this crate's own records: dependencies log through the same facade.
        // RVTREE_LOG_DEPS lets theirs through too, for debugging the HTTP stack.
        if !record.target().starts_with("rvtree") && std::env::var_os("RVTREE_LOG_DEPS").is_none() {
            return;
        }
        let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner());
        let (console, debug) = match cfg.as_ref() {
            Some(c) => (c.console, c.debug),
            None => (LevelFilter::Warn, false),
        };
        if record.level() <= console {
            let line = if debug {
                format_debug(record)
            } else {
                format_console(record)
            };
            progress::get().suspended(|| {
                let _ = writeln!(std::io::stderr().lock(), "{line}");
            });
        }
        if let Some(file) = cfg.as_ref().and_then(|c| c.file.as_ref()) {
            let mut fh = file.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(fh, "{}", format_debug(record));
        }
    }

    fn flush(&self) {}
}

/// For a program that embeds rvtree and installs its own `log` logger: that logger
/// hands every record whose target starts with `rvtree` to the one returned here, so
/// rvtree's console and `--log-file` output stay exactly as they are standalone.
///
/// Once called, [`setup`] never lowers the global max level: the host's own log file
/// may want records that rvtree's console does not.
pub fn hosted() -> &'static dyn Log {
    HOSTED.store(true, Ordering::SeqCst);
    &LOGGER
}

/// Configure logging for one run. Safe to call repeatedly: an embedding caller (and the
/// test suite) runs many invocations in one process.
pub fn setup(verbose: u8, quiet: bool, debug: bool, log_file: Option<&str>) -> std::io::Result<()> {
    INSTALL.call_once(|| {
        LazyLock::force(&STARTED);
        let _ = log::set_logger(&LOGGER);
    });
    let console = if debug || verbose >= 2 {
        LevelFilter::Debug
    } else if verbose == 1 {
        LevelFilter::Info
    } else if quiet {
        LevelFilter::Error
    } else {
        LevelFilter::Warn
    };
    let file = match log_file {
        // Always the full story, whatever the console was asked for: this is the file
        // to attach to a bug report.
        Some(path) => Some(Mutex::new(File::create(path)?)),
        None => None,
    };
    let max = if file.is_some() {
        LevelFilter::Debug
    } else {
        console
    };
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = Some(Config {
        console,
        debug,
        file,
    });
    if HOSTED.load(Ordering::SeqCst) {
        log::set_max_level(max.max(log::max_level()));
    } else {
        log::set_max_level(max);
    }
    Ok(())
}
