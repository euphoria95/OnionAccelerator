//! `--farm-backend process`: a farm of plain `tor -f` children, no root, no systemd. Port of
//! `oacore/farm_process.py`, over the same files, so either program manages a farm the other
//! started.
//!
//! Each `oaNN` is an ordinary tor with its own DataDirectory under the user's state
//! directory. Health is read from tor itself over its ControlSocket ([`crate::torcontrol`])
//! and not from its log: a log can say 100% about a tor whose control port says otherwise.
//!
//! ```text
//! .oa-farm              the farm's marker; a directory without it is not ours
//! oaNN/.oa-instance     the instance's marker; destroy removes only marked ones
//! oaNN/torrc            regenerated on every 'up'
//! oaNN/data/            tor's DataDirectory
//! oaNN/tor.pid  control.sock  control_auth_cookie  notices.log  tor.stderr
//! ```
//!
//! SAFETY, the rule the systemd backend has and for the same reason: this host may have a
//! relay or a personal client of its own, and nothing here may stop or delete it. An instance
//! is acted on only if its name passes [`assert_farm_name`], it is a real directory (not a
//! link) directly inside the state directory, and it carries our marker; a state directory
//! that was not made by this program is refused, not adopted; and a pid is signalled only
//! after its command line shows it is `tor -f <our torrc>`, because a pidfile outlives its
//! process and pids are reused.

use crate::config::{
    farm_tune_socks_flags, FARM_RESTART_STAGGER, MAX_WORKERS, PORT_PROBE_TIMEOUT,
    TOR_INSTANCE_PREFIX,
};
use crate::farm::{
    assert_farm_name, farm_instance_name, farm_tune_of, torrc_apply_action, tune_block,
    warn_without_pow, FarmError,
};
use crate::progress::{Meter, Unit};
use crate::proxies::port_is_open;
use crate::torcontrol::{BootstrapPhase, Circuit, ControlError, Controller};
use log::{error, info, warn};
use rvtree::pyjson;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const STATE_ENV: &str = "ONIONACCELERATOR_FARM_DIR";
pub const TOR_ENV: &str = "ONIONACCELERATOR_TOR";
pub const STATE_MARKER: &str = ".oa-farm";
pub const INSTANCE_MARKER: &str = ".oa-instance";
/// What a stopping tor gets, at each escalation.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
/// `sun_path` is 108 bytes on Linux and 104 on macOS; keep clear of both.
const MAX_SOCKET_PATH: usize = 100;

type Result<T> = std::result::Result<T, FarmError>;

fn fail<T>(why: impl Into<String>) -> Result<T> {
    Err(FarmError::Failed(why.into()))
}

/// An I/O error, naming what it was about.
fn at(path: &Path) -> impl FnOnce(std::io::Error) -> FarmError + '_ {
    move |e| FarmError::Failed(format!("{}: {e}", path.display()))
}

fn set_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

pub fn farm_state_dir() -> PathBuf {
    let home = || std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let dir = match set_env(STATE_ENV) {
        Some(explicit) => match Path::new(&explicit).strip_prefix("~") {
            Ok(rest) => home().join(rest),
            Err(_) => PathBuf::from(explicit),
        },
        None => set_env("XDG_STATE_HOME")
            .map_or_else(|| home().join(".local/state"), PathBuf::from)
            .join("onionaccelerator/farm"),
    };
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    PathBuf::from(pycompat::parse::normpath(&dir.to_string_lossy()))
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn find_tor() -> Option<PathBuf> {
    if let Some(chosen) = set_env(TOR_ENV) {
        return Some(PathBuf::from(chosen)).filter(|p| executable(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("tor"))
        .find(|p| executable(p))
}

/// The torrc for one process-backend instance.
///
/// Left out on purpose: RunAsDaemon (this program owns the child), ControlPort (a Unix socket
/// needs no network exposure), and any isolation flag (IsolateSOCKSAuth is on by default and
/// the isolation of every lane depends on it).
pub fn render_process_torrc(
    name: &str,
    port: u32,
    inst: &Path,
    tune: &str,
    count: usize,
) -> String {
    let inst = inst.display();
    format!(
        "# MANAGED BY OnionAccelerator (--farm, process backend). Regenerated on every 'up'; edits are lost.\n\
         # Farm instance {name}: client-only SOCKS proxy, no relay descriptor published.\n\
         SocksPort 127.0.0.1:{port}{}\n\
         ClientOnly 1\n\
         AvoidDiskWrites 1\n\
         SafeLogging 1\n\
         DataDirectory {inst}/data\n\
         PidFile {inst}/tor.pid\n\
         Log notice file {inst}/notices.log\n\
         ControlSocket {inst}/control.sock\n\
         CookieAuthentication 1\n\
         CookieAuthFile {inst}/control_auth_cookie\n{}",
        farm_tune_socks_flags(tune),
        tune_block(tune, count),
    )
}

// ----------------------------------------------------------------------- processes

/// What `pid` was started as, or `None` if it is gone, a zombie, or unreadable.
fn cmdline(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let text = String::from_utf8_lossy(&raw).replace('\0', " ");
    Some(text.trim().to_string()).filter(|t| !t.is_empty())
}

/// Is `pid` running `... -f <torrc>`? A recycled pid is somebody else's process.
fn pid_is_ours(pid: i32, torrc: &Path) -> bool {
    cmdline(pid).is_some_and(|c| c.contains(&*torrc.to_string_lossy()))
}

fn signal(pid: i32, sig: i32) -> bool {
    // SAFETY: kill takes no pointers. Callers have checked whose pid it is.
    pid > 0 && unsafe { libc::kill(pid, sig) } == 0
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut fh| fh.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(at(path))
}

/// `mkdir -p`, with 0700 on the last directory only.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        other => other,
    }
}

/// Run a command to its end, or kill it when `limit` is up.
fn output_within(command: &mut Command, limit: Duration) -> std::io::Result<Output> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    match rx.recv_timeout(limit) {
        Ok(done) => done,
        Err(_) => {
            signal(pid, libc::SIGKILL);
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer in {} s", limit.as_secs()),
            ))
        }
    }
}

/// One row of `--farm status`.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub port: u32,
    pub pid: Option<i32>,
    pub listening: bool,
    pub bootstrap: u32,
    pub tag: String,
    pub circuits_built: usize,
    pub circuits: usize,
    pub tune: String,
    pub ok: bool,
}

pub struct ProcessBackend {
    pub state_dir: PathBuf,
    children: HashMap<String, Child>,
}

impl Default for ProcessBackend {
    fn default() -> ProcessBackend {
        ProcessBackend::new(farm_state_dir())
    }
}

impl ProcessBackend {
    pub fn new(state_dir: PathBuf) -> ProcessBackend {
        ProcessBackend {
            state_dir,
            children: HashMap::new(),
        }
    }

    // ------------------------------------------------------------ preflight and paths

    fn tor(&self) -> Result<PathBuf> {
        find_tor().map_or_else(
            || {
                fail(format!(
                    "no tor binary found. Install tor (apt install tor, brew install tor) or \
                     point {TOR_ENV} at one."
                ))
            },
            Ok,
        )
    }

    /// The directory for farm instance `name`; an error for anything not `oaNN`.
    pub fn instance_dir(&self, name: &str) -> Result<PathBuf> {
        Ok(self.state_dir.join(assert_farm_name(name)?))
    }

    fn ensure_state(&self) -> Result<()> {
        let d = &self.state_dir;
        let marker = d.join(STATE_MARKER);
        if d.is_dir() {
            // SAFETY: getuid has no preconditions.
            if fs::metadata(d).map_err(at(d))?.uid() != unsafe { libc::getuid() } {
                return fail(format!(
                    "{} belongs to another user; refusing to use it.",
                    d.display()
                ));
            }
            if !marker.exists() && fs::read_dir(d).map_err(at(d))?.next().is_some() {
                return fail(format!(
                    "{} exists and was not created by --farm (no {STATE_MARKER} marker); \
                     refusing to adopt it. Point {STATE_ENV} at an empty or new directory.",
                    d.display()
                ));
            }
        } else {
            make_private_dir(d).map_err(at(d))?;
        }
        fs::set_permissions(d, fs::Permissions::from_mode(0o700)).map_err(at(d))?;
        touch(&marker)
    }

    fn ensure_instance(&self, inst: &Path) -> Result<()> {
        let sock = inst.join("control.sock");
        if sock.as_os_str().as_bytes().len() > MAX_SOCKET_PATH {
            return fail(format!(
                "{} is too long for a Unix socket; set {STATE_ENV} to a shorter directory.",
                sock.display()
            ));
        }
        if inst.is_symlink() {
            return fail(format!("{} is a link; refusing to use it.", inst.display()));
        }
        make_private_dir(&inst.join("data")).map_err(at(inst))?;
        fs::set_permissions(inst, fs::Permissions::from_mode(0o700)).map_err(at(inst))?;
        touch(&inst.join(INSTANCE_MARKER))
    }

    /// Names of the instances this farm made: `oaNN`, a real directory, our marker.
    pub fn instances(&self) -> Vec<String> {
        if !self.state_dir.join(STATE_MARKER).exists() {
            return Vec::new();
        }
        let mut found: Vec<String> = fs::read_dir(&self.state_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let ours = assert_farm_name(&name).is_ok()
                    && e.file_type().is_ok_and(|t| t.is_dir())
                    && e.path().join(INSTANCE_MARKER).exists();
                ours.then_some(name)
            })
            .collect();
        found.sort();
        found
    }

    fn live_pid(&self, inst: &Path) -> Option<i32> {
        let pid = fs::read_to_string(inst.join("tor.pid")).ok()?;
        let pid = pid.trim().parse::<i32>().ok().filter(|p| *p > 0)?;
        pid_is_ours(pid, &inst.join("torrc")).then_some(pid)
    }

    // ------------------------------------------------------------ one instance

    fn start(&mut self, name: &str, inst: &Path) -> Result<()> {
        let tor = self.tor()?;
        let torrc = inst.join("torrc");
        let mut verify = Command::new(&tor);
        verify.args(["--verify-config", "-f"]).arg(&torrc);
        let check = output_within(&mut verify, Duration::from_secs(60)).map_err(at(&tor))?;
        if !check.status.success() {
            let said = if check.stderr.is_empty() {
                &check.stdout
            } else {
                &check.stderr
            };
            let said: String = String::from_utf8_lossy(said)
                .trim()
                .chars()
                .take(300)
                .collect();
            return fail(format!("[{name}] tor rejected its configuration: {said}"));
        }
        let log = inst.join("tor.stderr");
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log)
            .map_err(at(&log))?;
        let mut command = Command::new(&tor);
        command
            .arg("-f")
            .arg(&torrc)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(at(inst))?)
            .stderr(log);
        // A session of its own: the farm outlives this command, the way the systemd one does,
        // and a Ctrl-C at the terminal does not reach it.
        // SAFETY: setsid is async-signal-safe, and is all that runs between fork and exec.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = command.spawn().map_err(at(&tor))?;
        self.children.insert(name.to_string(), child);
        Ok(())
    }

    /// Has our own child `name` exited? Reaps it, or it stays a zombie. `None`: not ours.
    fn child_exited(&mut self, name: &str) -> Option<bool> {
        let child = self.children.get_mut(name)?;
        Some(!matches!(child.try_wait(), Ok(None)))
    }

    fn gone(&mut self, name: &str, pid: i32) -> bool {
        if self
            .children
            .get(name)
            .is_some_and(|c| c.id() as i32 == pid)
        {
            self.child_exited(name);
        }
        // A zombie still takes signals, but has no command line.
        !signal(pid, 0) || cmdline(pid).is_none()
    }

    fn wait_gone(&mut self, name: &str, pid: i32) -> bool {
        let deadline = Instant::now() + STOP_TIMEOUT;
        while !self.gone(name, pid) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    fn control(inst: &Path) -> std::result::Result<Controller, ControlError> {
        Controller::open(
            &inst.join("control.sock"),
            &inst.join("control_auth_cookie"),
            CONTROL_TIMEOUT,
        )
    }

    /// Ask tor to exit over its control socket; escalate only to a verified pid.
    fn stop(&mut self, name: &str, inst: &Path, pid: i32) {
        let _ = Self::control(inst).and_then(|mut ctl| ctl.shutdown());
        if self.wait_gone(name, pid) {
            return;
        }
        for (sig, label) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGKILL, "SIGKILL")] {
            if !pid_is_ours(pid, &inst.join("torrc")) {
                return;
            }
            warn!("[{name}] still running; sending {label}");
            if !signal(pid, sig) || self.wait_gone(name, pid) {
                return;
            }
        }
    }

    /// tor's own bootstrap phase, or `None` if its control socket cannot be reached.
    fn phase(inst: &Path) -> Option<BootstrapPhase> {
        Self::control(inst).ok()?.bootstrap_phase().ok()
    }

    // ------------------------------------------------------------ the actions

    /// Returns the instances that are up.
    pub fn up(
        &mut self,
        count: usize,
        base_port: u16,
        timeout: u64,
        tune: &str,
    ) -> Result<BTreeSet<String>> {
        let tor = self.tor()?;
        let modules = output_within(
            Command::new(&tor).arg("--list-modules"),
            Duration::from_secs(10),
        );
        warn_without_pow(
            &modules
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default(),
        );
        let last = base_port as i64 + count as i64 - 1;
        if last > 65535 {
            return fail(format!(
                "ports 127.0.0.1:{base_port}-{last} go past 65535. Pick a lower --base-port."
            ));
        }
        // Every port, before anything is created: one held by somebody else (this host's
        // other farm, say) must refuse the whole run and leave no directory behind.
        let plan: Vec<(String, u16)> = (0..count)
            .map(|i| (farm_instance_name(i), base_port + i as u16))
            .collect();
        for (name, port) in &plan {
            let inst = self.instance_dir(name)?;
            if self.live_pid(&inst).is_none()
                && port_is_open("127.0.0.1", *port, PORT_PROBE_TIMEOUT)
            {
                return fail(format!(
                    "[{name}] 127.0.0.1:{port} is already in use by something that is not this \
                     farm's instance. Pick another --base-port."
                ));
            }
        }
        self.ensure_state()?;
        if count > MAX_WORKERS {
            warn!("count={count} exceeds MAX_WORKERS={MAX_WORKERS}; the speedtest will only probe the first {MAX_WORKERS}.");
        }
        info!(
            "Bringing up {count} Tor instance(s) on 127.0.0.1:{base_port}-{last} (process \
             backend, --farm-tune {tune}) under {}",
            self.state_dir.display()
        );
        let mut restarted = 0;
        for (name, port) in &plan {
            let inst = self.instance_dir(name)?;
            let pid = self.live_pid(&inst);
            self.ensure_instance(&inst)?;
            let torrc_path = inst.join("torrc");
            let old = fs::read_to_string(&torrc_path).unwrap_or_default();
            let torrc = render_process_torrc(name, *port as u32, &inst, tune, count);
            write_private(&torrc_path, &torrc)?;
            let Some(pid) = pid else {
                info!("[{name}] starting");
                self.start(name, &inst)?;
                continue;
            };
            match torrc_apply_action(&old, &torrc) {
                Some("restart") => {
                    if restarted > 0 {
                        std::thread::sleep(FARM_RESTART_STAGGER);
                    }
                    restarted += 1;
                    info!("[{name}] SocksPort changed; restarting");
                    self.stop(name, &inst, pid);
                    self.start(name, &inst)?;
                }
                Some(_) => {
                    info!("[{name}] torrc changed; reloading");
                    signal(pid, libc::SIGHUP);
                }
                None => info!("[{name}] already running"),
            }
        }
        let names: Vec<String> = plan.into_iter().map(|(name, _)| name).collect();
        let done = self.wait_bootstrap(&names, timeout)?;
        info!("Farm is up. Run a download mode, e.g. 'onion-accelerator --mode multi'.");
        Ok(done)
    }

    /// Wait until tor reports PROGRESS=100 on every instance, or the time is up.
    ///
    /// A child that has already exited (a port someone else holds, a configuration tor
    /// refused) is reported at once and not after the whole timeout.
    fn wait_bootstrap(&mut self, names: &[String], timeout: u64) -> Result<BTreeSet<String>> {
        info!(
            "Waiting for {} instance(s) to bootstrap (timeout {timeout}s)...",
            names.len()
        );
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let mut pending: BTreeSet<String> = names.iter().cloned().collect();
        let (mut done, mut dead) = (BTreeSet::new(), BTreeMap::new());
        let meter = Meter::new(
            "Bootstrapping",
            Some(names.len() as u64),
            Unit::Items("inst"),
        );
        while !pending.is_empty() && Instant::now() < deadline {
            for name in pending.clone() {
                let inst = self.instance_dir(&name)?;
                if self.child_exited(&name) == Some(true) {
                    pending.remove(&name);
                    dead.insert(name, stderr_tail(&inst));
                    continue;
                }
                let up = Self::phase(&inst).is_some_and(|p| p.progress >= 100)
                    && socks_port(&inst).is_some_and(listening);
                if up {
                    pending.remove(&name);
                    done.insert(name);
                    meter.add(1);
                }
            }
            if !pending.is_empty() {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        drop(meter);
        for (name, tail) in &dead {
            error!("[{name}] tor exited during startup: {tail}");
        }
        if !pending.is_empty() {
            let late: Vec<&str> = pending.iter().map(String::as_str).collect();
            warn!(
                "Timed out waiting on: {}. See their notices.log and tor.stderr under {}.",
                late.join(", "),
                self.state_dir.display()
            );
        }
        info!(
            "{}/{} instance(s) bootstrapped and listening.",
            done.len(),
            names.len()
        );
        Ok(done)
    }

    pub fn status(&self, base_port: u16) -> Result<Vec<Row>> {
        let names = self.instances();
        if names.is_empty() {
            info!("No farm instances found. Create some with '--farm up'.");
            return Ok(Vec::new());
        }
        info!(
            "=== FARM STATUS ({} instance(s), process backend) ===",
            names.len()
        );
        let mut rows = Vec::new();
        for name in names {
            let inst = self.instance_dir(&name)?;
            let index = name[TOR_INSTANCE_PREFIX.len()..].parse().unwrap_or(0u32);
            let port = socks_port(&inst).unwrap_or(base_port as u32 + index);
            let pid = self.live_pid(&inst);
            let listening = listening(port);
            let phase = pid.and_then(|_| Self::phase(&inst));
            let circuits = match phase {
                Some(_) => circuits_of(&inst).unwrap_or_default(),
                None => Vec::new(),
            };
            let built = circuits.iter().filter(|c| c.status == "BUILT").count();
            let torrc = fs::read_to_string(inst.join("torrc")).unwrap_or_default();
            let (progress, tag) = phase.map_or((0, String::new()), |p| (p.progress, p.tag));
            let row = Row {
                port,
                pid,
                listening,
                bootstrap: progress,
                tag,
                circuits_built: built,
                circuits: circuits.len(),
                tune: farm_tune_of(&torrc),
                ok: pid.is_some() && listening && progress >= 100,
                name,
            };
            info!(
                "{} {}: {}, socks=127.0.0.1:{port} ({}), bootstrap={progress}%{}, \
                 circuits={built} built/{}, tune={}",
                if row.ok { "✅" } else { "⚠️" },
                row.name,
                pid.map_or("not running".to_string(), |p| format!("pid {p}")),
                if listening { "listening" } else { "down" },
                if row.tag.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", row.tag)
                },
                row.circuits,
                row.tune,
            );
            rows.push(row);
        }
        Ok(rows)
    }

    /// Returns the instances it stopped.
    pub fn down(&mut self) -> Result<Vec<String>> {
        let names = self.instances();
        if names.is_empty() {
            info!("No farm instances to stop.");
            return Ok(Vec::new());
        }
        let mut stopped = Vec::new();
        for name in names {
            let inst = self.instance_dir(&name)?;
            let Some(pid) = self.live_pid(&inst) else {
                continue;
            };
            info!("[{name}] stopping");
            self.stop(&name, &inst, pid);
            stopped.push(name);
        }
        info!(
            "Stopped {} instance(s). Configs/data kept (use '--farm destroy' to purge).",
            stopped.len()
        );
        Ok(stopped)
    }

    /// Returns the instances it removed.
    pub fn destroy(&mut self) -> Result<Vec<String>> {
        let names = self.instances();
        if names.is_empty() {
            info!("No farm instances to destroy.");
            return Ok(Vec::new());
        }
        warn!(
            "Destroying {} farm instance(s): {}",
            names.len(),
            names.join(", ")
        );
        self.down()?;
        let mut removed = Vec::new();
        for name in names {
            if self.remove_instance(&name)? {
                info!("[{name}] removed");
                removed.push(name);
            }
        }
        // The state directory itself goes only when nothing but our marker is left in it.
        let d = &self.state_dir;
        let left: Vec<_> = fs::read_dir(d).map_err(at(d))?.flatten().collect();
        if left.len() == 1 && left[0].file_name() == STATE_MARKER {
            fs::remove_dir_all(d).map_err(at(d))?;
        }
        Ok(removed)
    }

    /// Remove one instance, after every check that it is ours and where we think it is.
    fn remove_instance(&self, name: &str) -> Result<bool> {
        let inst = self.instance_dir(name)?;
        let root = self.state_dir.canonicalize().map_err(at(&self.state_dir))?;
        let in_place = inst.canonicalize().is_ok_and(|p| p.parent() == Some(&root));
        if inst.is_symlink() || !inst.is_dir() || !in_place || !inst.join(INSTANCE_MARKER).exists()
        {
            warn!("[{name}] is not a directory this farm made; leaving it alone.");
            return Ok(false);
        }
        fs::remove_dir_all(&inst).map_err(at(&inst))?;
        Ok(true)
    }

    // ------------------------------------------------------------ supervising

    /// `up`, then stay in the foreground restarting what dies, until SIGTERM or Ctrl-C.
    ///
    /// For a container's PID 1 or a user service: the farm is exactly as long-lived as this
    /// process, and stops gracefully with it.
    pub fn run(&mut self, count: usize, base_port: u16, timeout: u64, tune: &str) -> Result<()> {
        self.up(count, base_port, timeout, tune)?;
        let asked = StopSignals::install();
        info!("Farm is up and supervised. SIGTERM or Ctrl-C stops it.");
        let mut outcome = Ok(());
        'watch: loop {
            for _ in 0..20 {
                if asked.seen() {
                    break 'watch;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            for name in self.instances() {
                let inst = self.instance_dir(&name)?;
                // One that is still on its way to writing its pidfile is not dead.
                let starting = self.child_exited(&name) == Some(false);
                if !starting && self.live_pid(&inst).is_none() && inst.join("torrc").exists() {
                    warn!("[{name}] is not running; restarting it");
                    outcome = self.start(&name, &inst);
                    if outcome.is_err() {
                        break 'watch;
                    }
                }
            }
        }
        self.down()?;
        outcome
    }
}

/// SIGTERM and SIGINT noted instead of obeyed, until dropped. The process's one signal
/// handler does the noting: see [`crate::interrupt`].
struct StopSignals {
    /// Held for its drop, which unregisters the stopper.
    _hold: crate::interrupt::Hold,
}

static STOP_ASKED: AtomicBool = AtomicBool::new(false);

impl StopSignals {
    fn install() -> StopSignals {
        STOP_ASKED.store(false, Ordering::Relaxed);
        crate::interrupt::install();
        StopSignals {
            _hold: crate::interrupt::hold(|_| STOP_ASKED.store(true, Ordering::Relaxed)),
        }
    }

    fn seen(&self) -> bool {
        STOP_ASKED.load(Ordering::Relaxed)
    }
}

/// Create an empty file, or leave the one there alone.
fn touch(path: &Path) -> Result<()> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .map(drop)
        .map_err(at(path))
}

fn listening(port: u32) -> bool {
    u16::try_from(port).is_ok_and(|p| port_is_open("127.0.0.1", p, PORT_PROBE_TIMEOUT))
}

fn socks_port(inst: &Path) -> Option<u32> {
    static LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?m)^SocksPort 127\.0\.0\.1:(\d+)").expect("a valid pattern")
    });
    let torrc = fs::read_to_string(inst.join("torrc")).ok()?;
    LINE.captures(&torrc)?[1].parse().ok()
}

fn stderr_tail(inst: &Path) -> String {
    let tail = || -> std::io::Result<String> {
        let mut fh = fs::File::open(inst.join("tor.stderr"))?;
        let len = fh.metadata()?.len();
        fh.seek(SeekFrom::Start(len.saturating_sub(300)))?;
        let mut raw = Vec::new();
        fh.read_to_end(&mut raw)?;
        Ok(String::from_utf8_lossy(&raw).trim().to_string())
    };
    tail()
        .ok()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "(no output)".into())
}

fn circuits_of(inst: &Path) -> Option<Vec<Circuit>> {
    ProcessBackend::control(inst).ok()?.circuits().ok()
}

// ----------------------------------------------------------------------- telemetry

/// `{endpoint: {"built": n, "total": n}}` for the endpoints that are this farm's.
///
/// One that is not (a personal client, a systemd instance, an external proxy) has no control
/// socket this program may open, and is simply absent from the answer.
pub fn circuit_counts(endpoints: &[String]) -> Map<String, Value> {
    let backend = ProcessBackend::default();
    let ours: HashMap<String, PathBuf> = backend
        .instances()
        .iter()
        .filter_map(|name| {
            let inst = backend.instance_dir(name).ok()?;
            Some((format!("127.0.0.1:{}", socks_port(&inst)?), inst))
        })
        .collect();
    let mut counts = Map::new();
    for endpoint in endpoints {
        if let Some(circuits) = ours.get(endpoint).and_then(|inst| circuits_of(inst)) {
            let built = circuits.iter().filter(|c| c.status == "BUILT").count();
            counts.insert(
                endpoint.clone(),
                json!({"built": built, "total": circuits.len()}),
            );
        }
    }
    counts
}

/// Add `tor_circuits` to a crawl's stats.json, if any endpoint has a control socket. Returns
/// what it added; the file is left exactly as it was when there is nothing to add.
pub fn annotate_stats(path: &Path, endpoints: &[String]) -> std::io::Result<Map<String, Value>> {
    let counts = circuit_counts(endpoints);
    if counts.is_empty() {
        return Ok(counts);
    }
    let mut stats: Value = serde_json::from_slice(&fs::read(path)?)?;
    stats["tor_circuits"] = Value::Object(counts.clone());
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    fs::write(&tmp, pyjson::pretty(&stats) + "\n")?;
    fs::rename(&tmp, path)?;
    Ok(counts)
}
