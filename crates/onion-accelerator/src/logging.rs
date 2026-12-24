//! The job id and the two log destinations every run has: `[LEVEL] message` on the console
//! from INFO up (stdout, or stderr for the modes whose stdout is their result), and the whole story from DEBUG up in `logs/OnionAccelerator_<job>.log`.
//!
//! The process has one `log` logger, and it is this one. Records from rvtree (tree mode
//! calls it in-process) are handed to rvtree's own logger, so its stderr lines and its
//! `--log-file` look exactly as they do when rvtree runs alone. Everything else that
//! logs through the facade (ureq, rustls) is dropped, as the reference's named logger
//! never sees urllib3's records either.

use crate::config::LOGS_DIR;
use log::{Level, LevelFilter, Log, Metadata, Record};
use rand::Rng;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

static JOB_ID: OnceLock<String> = OnceLock::new();
static FILE: Mutex<Option<File>> = Mutex::new(None);
static LOGGER: Logger = Logger;
/// Console lines go to stderr: `-f ndjson` or an extracted member is read by another program.
static TO_STDERR: AtomicBool = AtomicBool::new(false);

/// This run's id, `YYYYmmdd_HHMMSS_xxxxxx`. Empty before [`setup`].
pub fn job_id() -> &'static str {
    JOB_ID.get().map(String::as_str).unwrap_or("")
}

/// Local time, as `time.strftime` and logging's `asctime` see it.
pub struct LocalTime {
    pub tm: libc::tm,
    pub millis: u32,
}

pub fn local_now() -> LocalTime {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as _;
    // SAFETY: localtime_r writes only into the tm it is given.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    LocalTime {
        tm,
        millis: now.subsec_millis(),
    }
}

impl LocalTime {
    fn date(&self) -> (i32, i32, i32, i32, i32, i32) {
        let t = &self.tm;
        (
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min,
            t.tm_sec,
        )
    }

    /// `%Y%m%d_%H%M%S`
    pub fn compact(&self) -> String {
        let (y, mo, d, h, mi, s) = self.date();
        format!("{y:04}{mo:02}{d:02}_{h:02}{mi:02}{s:02}")
    }

    /// logging's default `asctime`: `%Y-%m-%d %H:%M:%S,mmm`
    pub fn asctime(&self) -> String {
        let (y, mo, d, h, mi, s) = self.date();
        format!(
            "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02},{:03}",
            self.millis
        )
    }
}

/// `generate_job_id`: the timestamp plus six random [a-z0-9].
pub fn generate_job_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    let rnd: String = (0..6)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect();
    format!("{}_{rnd}", local_now().compact())
}

/// The reference's loggers all hang off "OnionAccelerator": this crate, the event stream,
/// the crawler and the index log through the same handlers.
fn ours(target: &str) -> bool {
    ["onion_accelerator", "eventstream", "crawler", "index"]
        .iter()
        .any(|p| target.starts_with(p))
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::Error => "ERROR",
        Level::Warn => "WARNING",
        Level::Info => "INFO",
        Level::Debug | Level::Trace => "DEBUG",
    }
}

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        if metadata.target().starts_with("rvtree") {
            return rvtree::logging::hosted().enabled(metadata);
        }
        ours(metadata.target()) && metadata.level() <= Level::Debug
    }

    fn log(&self, record: &Record) {
        let target = record.target();
        if target.starts_with("rvtree") {
            rvtree::logging::hosted().log(record);
            return;
        }
        if !ours(target) || record.level() > Level::Debug {
            return;
        }
        let name = level_name(record.level());
        if let Some(file) = FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = writeln!(file, "{} [{name}] {}", local_now().asctime(), record.args());
            let _ = file.flush();
        }
        if record.level() <= Level::Info {
            let line = format!("[{name}] {}\n", record.args());
            crate::progress::suspended(|| {
                if TO_STDERR.load(Ordering::Relaxed) {
                    let _ = std::io::stderr().lock().write_all(line.as_bytes());
                    return;
                }
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(line.as_bytes());
                let _ = out.flush();
            });
        }
    }

    fn flush(&self) {}
}

/// Who ran sudo, from the variables it sets; None if this is not root by way of sudo.
fn sudo_user(euid: u32, uid: Option<&str>, gid: Option<&str>) -> Option<(u32, u32)> {
    match (uid?.parse().ok()?, gid?.parse().ok()?) {
        (uid, gid) if euid == 0 && uid != 0 => Some((uid, gid)),
        _ => None,
    }
}

/// `sudo ... --farm up` and then a download in the same directory is the documented order. Left to
/// root, the logs directory the first makes would stop the second from starting.
fn give_to_sudo_user(file: &File) {
    let var = |k| std::env::var(k).ok();
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let (uid, gid) = (var("SUDO_UID"), var("SUDO_GID"));
    if let Some((uid, gid)) = sudo_user(euid, uid.as_deref(), gid.as_deref()) {
        let _ = std::os::unix::fs::fchown(file, Some(uid), Some(gid));
    }
}

/// `setup_logging`: pick the job id, open this job's log file, install the logger.
/// Called once, after the command line has parsed, so `--help` creates nothing.
pub fn setup(to_stderr: bool) -> std::io::Result<()> {
    TO_STDERR.store(to_stderr, Ordering::Relaxed);
    let id = JOB_ID.get_or_init(generate_job_id);
    let new_dir = !Path::new(LOGS_DIR).exists();
    std::fs::create_dir_all(LOGS_DIR)?;
    if new_dir {
        // NOFOLLOW: the directory it is made in is the user's, who could swap a link in.
        if let Ok(dir) = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(LOGS_DIR)
        {
            give_to_sudo_user(&dir);
        }
    }
    let path = Path::new(LOGS_DIR).join(format!("OnionAccelerator_{id}.log"));
    let file = File::options().create(true).append(true).open(&path);
    let file = file.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    give_to_sudo_user(&file);
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    install();
    Ok(())
}

/// Install the process logger without a file or job id: for tests and the parity driver.
pub fn install() {
    let _ = rvtree::logging::hosted();
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Debug);
    }
}

/// Set the job id explicitly (the parity driver uses the reference's).
pub fn set_job_id(id: &str) {
    let _ = JOB_ID.set(id.to_string());
}

#[cfg(test)]
mod tests {
    use super::sudo_user;

    #[test]
    fn only_root_by_way_of_sudo_hands_its_logs_over() {
        assert_eq!(sudo_user(0, Some("1000"), Some("100")), Some((1000, 100)));
        assert_eq!(sudo_user(1000, Some("1000"), Some("100")), None);
        assert_eq!(sudo_user(0, Some("0"), Some("0")), None, "sudo from root");
        assert_eq!(sudo_user(0, None, None), None, "a root login");
        assert_eq!(sudo_user(0, Some("x"), Some("100")), None);
    }
}
