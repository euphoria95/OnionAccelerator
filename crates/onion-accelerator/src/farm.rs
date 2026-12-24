//! `--farm`: a pool of client-only Tor instances on the native Debian/Ubuntu
//! `tor-instance-create` + systemd `tor@<name>` stack, no Docker.
//!
//! SAFETY: every privileged mutation (config write, systemctl, directory removal) goes
//! through [`assert_farm_name`], which only lets `oaNN` names that are not reserved
//! through. A stray `--farm destroy` cannot touch a user's own relay or client instance.
//!
//! The host is behind [`Host`] so the tests can drive `farm_up` and friends against a
//! recording fake: on a machine that also runs a real relay, no test may call systemctl.

use crate::config::{
    farm_tune_profile, farm_tune_socks_flags, FARM_RE, FARM_RESERVED, FARM_RESTART_STAGGER,
    FARM_TUNE_HEADER, MAX_WORKERS, PORT_PROBE_TIMEOUT, TOR_INSTANCES_DIR, TOR_INSTANCE_PREFIX,
    TOR_LIB_DIR, TOR_RUN_DIR,
};
use crate::progress::{Meter, Unit};
use log::{debug, error, info, warn};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

static FARM_NAME: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(FARM_RE).expect("FARM_RE"));
static BOOTSTRAPPED: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"Bootstrapped (\d+)%").expect("bootstrap pattern"));

/// Why a farm action stopped.
#[derive(Debug, PartialEq)]
pub enum FarmError {
    /// Already explained in the log; exit with this code.
    Exit(i32),
    /// A command or guard failed; log this and exit 1.
    Failed(String),
}

/// Everything the farm does to the machine.
pub trait Host {
    /// Run `cmd`, with sudo in front when not root. Returns stdout and stderr together.
    /// With `check`, a non-zero exit is an error.
    fn run(&self, cmd: &[&str], check: bool) -> Result<String, String>;
    /// Write a root-owned file (via `sudo tee` when not root).
    fn write_root_file(&self, path: &str, content: &str) -> Result<(), String>;
    /// A file's contents if readable as this user; `Err(true)` if permission was denied.
    fn read_file(&self, path: &str) -> Result<String, bool>;
    fn is_dir(&self, path: &str) -> bool;
    fn exists(&self, path: &str) -> bool;
    /// Entry names of a directory; empty if it cannot be read.
    fn list_dir(&self, path: &str) -> Vec<String>;
    fn which(&self, tool: &str) -> bool;
    fn is_linux(&self) -> bool;
    /// `tor --list-modules`, or "" if it cannot run.
    fn tor_modules(&self) -> String;
    fn port_open(&self, host: &str, port: u16) -> bool;
    fn sleep(&self, d: Duration);
}

/// The machine this runs on.
pub struct SystemHost;

/// Where tor-instance-create lives. Debian leaves these off an ordinary user's PATH, while the
/// sudo that runs it has them.
const SBIN: [&str; 2] = ["/usr/sbin", "/sbin"];

/// `tool` is an executable file in a directory of `path` or in one of `more`.
pub fn on_path(tool: &str, path: &OsStr, more: &[&str]) -> bool {
    std::env::split_paths(path)
        .chain(more.iter().map(PathBuf::from))
        .any(|dir| {
            let p = dir.join(tool);
            p.is_file()
                && std::fs::metadata(&p).is_ok_and(|m| {
                    use std::os::unix::fs::PermissionsExt;
                    m.permissions().mode() & 0o111 != 0
                })
        })
}

/// `path` with the sbin directories after it, for root run without a login shell.
pub fn with_sbin(path: &OsStr) -> OsString {
    let dirs = std::env::split_paths(path).chain(SBIN.iter().map(PathBuf::from));
    std::env::join_paths(dirs).unwrap_or_else(|_| path.to_os_string())
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

impl Host for SystemHost {
    fn run(&self, cmd: &[&str], check: bool) -> Result<String, String> {
        let mut full: Vec<&str> = Vec::new();
        if !is_root() {
            full.push("sudo");
        }
        full.extend_from_slice(cmd);
        debug!("exec: {}", full.join(" "));
        let out = Command::new(full[0])
            .args(&full[1..])
            .env(
                "PATH",
                with_sbin(&std::env::var_os("PATH").unwrap_or_default()),
            )
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{}: {e}", full[0]))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        if check && !out.status.success() {
            return Err(format!(
                "Command '{}' returned non-zero exit status {}.",
                full.join(" "),
                out.status.code().unwrap_or(-1)
            ));
        }
        Ok(text)
    }

    fn write_root_file(&self, path: &str, content: &str) -> Result<(), String> {
        if is_root() {
            return std::fs::write(path, content).map_err(|e| format!("{path}: {e}"));
        }
        use std::io::Write;
        let mut child = Command::new("sudo")
            .args(["tee", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("sudo tee {path}: {e}"))?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(content.as_bytes())
            .map_err(|e| format!("sudo tee {path}: {e}"))?;
        let status = child.wait().map_err(|e| format!("sudo tee {path}: {e}"))?;
        if !status.success() {
            return Err(format!(
                "Command 'sudo tee {path}' returned non-zero exit status {}.",
                status.code().unwrap_or(-1)
            ));
        }
        Ok(())
    }

    fn read_file(&self, path: &str) -> Result<String, bool> {
        std::fs::read_to_string(path).map_err(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    }

    fn is_dir(&self, path: &str) -> bool {
        Path::new(path).is_dir()
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn list_dir(&self, path: &str) -> Vec<String> {
        std::fs::read_dir(path)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn which(&self, tool: &str) -> bool {
        on_path(tool, &std::env::var_os("PATH").unwrap_or_default(), &SBIN)
    }

    fn is_linux(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn tor_modules(&self) -> String {
        Command::new("tor")
            .arg("--list-modules")
            .stdin(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn port_open(&self, host: &str, port: u16) -> bool {
        crate::proxies::port_is_open(host, port, PORT_PROBE_TIMEOUT)
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// The guard: only ever mutate instances that belong to the farm.
pub fn assert_farm_name(name: &str) -> Result<&str, FarmError> {
    if FARM_RESERVED.contains(&name) || !FARM_NAME.is_match(name) {
        return Err(FarmError::Failed(format!(
            "Refusing to operate on non-farm Tor instance: {}",
            crate::cli::argparse::py_repr(name)
        )));
    }
    Ok(name)
}

pub fn farm_instance_name(index: usize) -> String {
    format!("{TOR_INSTANCE_PREFIX}{index:02}")
}

fn index_of(name: &str) -> u16 {
    name[TOR_INSTANCE_PREFIX.len()..].parse().unwrap_or(0)
}

/// Abort early, with a clear message, if the native tooling is not there.
pub fn farm_preflight(host: &dyn Host) -> Result<(), FarmError> {
    if !host.is_linux() {
        error!("--farm requires Linux (native tor-instance-create + systemd).");
        return Err(FarmError::Exit(1));
    }
    let missing: Vec<&str> = ["tor-instance-create", "systemctl"]
        .into_iter()
        .filter(|t| !host.which(t))
        .collect();
    if !missing.is_empty() {
        error!(
            "Missing required tool(s): {}. Install the 'tor' package (Debian/Ubuntu).",
            missing.join(", ")
        );
        return Err(FarmError::Exit(1));
    }
    // Onion-service proof-of-work needs tor built with the pow module; without it a
    // defended onion fails as 'introduction failed', which reads like an overloaded target.
    warn_without_pow(&host.tor_modules());
    Ok(())
}

/// Warn if `tor --list-modules` said something and pow was not in it.
pub fn warn_without_pow(modules: &str) {
    if !modules.is_empty() && !modules.contains("pow: yes") {
        warn!("This tor was built without the 'pow' module, so onion services defended by proof-of-work will refuse every connection. Install tor from the Tor Project's own repository (tor >= 0.4.8).");
    }
}

/// The host's RAM in MB, as `os.sysconf` reports it.
pub fn ram_mb() -> Option<u64> {
    // SAFETY: sysconf has no preconditions.
    let (page, pages) = unsafe {
        (
            libc::sysconf(libc::_SC_PAGESIZE),
            libc::sysconf(libc::_SC_PHYS_PAGES),
        )
    };
    (page > 0 && pages > 0).then(|| page as u64 * pages as u64 / (1024 * 1024))
}

/// MaxMemInQueues for one of `count` instances on a host with `ram_mb`: half the host
/// split between them, never under tor's 256 MB floor, never over 1 GB.
pub fn farm_mem_budget_for(ram_mb: Option<u64>, count: usize) -> u64 {
    let ram = ram_mb.unwrap_or(8192);
    (ram / 2 / count.max(1) as u64).clamp(256, 1024)
}

pub fn farm_mem_budget(count: usize) -> u64 {
    farm_mem_budget_for(ram_mb(), count)
}

/// Client-only torrc for a farm instance on 127.0.0.1:`port`. "off" renders exactly the
/// torrc the farm always had, so an existing farm is not restarted by an upgrade.
pub fn render_torrc(name: &str, port: u16, tune: &str, count: usize) -> String {
    let torrc = format!(
        "# MANAGED BY OnionAccelerator (--farm). Regenerated on every 'up'; edits are lost.\n\
         # Farm instance {name}: client-only SOCKS proxy, no relay descriptor published.\n\
         SocksPort 127.0.0.1:{port}{}\n\
         ClientOnly 1\n\
         AvoidDiskWrites 1\n\
         SafeLogging 1\n\
         Log notice file {TOR_LIB_DIR}/{name}/notices.log\n",
        farm_tune_socks_flags(tune)
    );
    torrc + &tune_block(tune, count)
}

/// The lines a --farm-tune profile appends to a torrc ("" for off), comments included. Shared
/// by both backends, so a profile means the same thing wherever the instance runs.
pub fn tune_block(tune: &str, count: usize) -> String {
    if tune == "off" {
        return String::new();
    }
    let mut block = format!("{FARM_TUNE_HEADER}{tune}\n");
    for (line, why) in farm_tune_profile(tune) {
        block.push_str(&format!(
            "# {why}\n{}\n",
            line.replace("{mem}", &farm_mem_budget(count).to_string())
        ));
    }
    block
}

/// The --farm-tune profile a rendered torrc was built with ("off" if none).
pub fn farm_tune_of(torrc: &str) -> String {
    torrc
        .lines()
        .find_map(|l| l.strip_prefix(FARM_TUNE_HEADER))
        .map(|t| t.trim().to_string())
        .unwrap_or_else(|| "off".into())
}

/// The torrc a farm instance is running now, or "" if it has none yet.
fn read_torrc(host: &dyn Host, name: &str) -> String {
    let path = format!("{TOR_INSTANCES_DIR}/{name}/torrc");
    match host.read_file(&path) {
        Ok(t) => t,
        Err(true) => host.run(&["cat", &path], false).unwrap_or_default(),
        Err(false) => String::new(),
    }
}

fn socks_line(torrc: &str) -> &str {
    torrc
        .lines()
        .find(|l| l.starts_with("SocksPort "))
        .unwrap_or("")
}

/// How a running instance picks up `new`: nothing, a reload, or a restart. A reload keeps
/// the warm circuits, but tor keeps a listener's flags across one, so a changed SocksPort
/// line needs the restart.
pub fn torrc_apply_action(old: &str, new: &str) -> Option<&'static str> {
    if old == new {
        return None;
    }
    Some(if socks_line(old) != socks_line(new) {
        "restart"
    } else {
        "reload"
    })
}

/// The newest 'Bootstrapped NN%' in an instance's notices.log.
pub fn bootstrap_percent(host: &dyn Host, name: &str) -> u32 {
    let log = format!("{TOR_LIB_DIR}/{name}/notices.log");
    let out = host
        .run(&["tail", "-n", "200", &log], false)
        .unwrap_or_default();
    out.lines()
        .rev()
        .find_map(|l| BOOTSTRAPPED.captures(l).and_then(|c| c[1].parse().ok()))
        .unwrap_or(0)
}

pub fn systemd_active(host: &dyn Host, name: &str) -> String {
    host.run(&["systemctl", "is-active", &format!("tor@{name}")], false)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Wait until every instance reports 100% and listens, or the timeout passes.
pub fn wait_bootstrap(
    host: &dyn Host,
    names: &[String],
    base_port: u16,
    timeout: u64,
) -> BTreeSet<String> {
    info!(
        "Waiting for {} instance(s) to bootstrap (timeout {timeout}s each)...",
        names.len()
    );
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut pending: BTreeSet<String> = names.iter().cloned().collect();
    let mut done = BTreeSet::new();
    {
        let meter = Meter::new(
            "Bootstrapping",
            Some(names.len() as u64),
            Unit::Items("inst"),
        );
        while !pending.is_empty() && Instant::now() < deadline {
            for name in pending.clone() {
                let port = base_port.saturating_add(index_of(&name));
                if bootstrap_percent(host, &name) >= 100 && host.port_open("127.0.0.1", port) {
                    pending.remove(&name);
                    done.insert(name);
                    meter.add(1);
                }
            }
            if !pending.is_empty() {
                host.sleep(Duration::from_secs(1));
            }
        }
    }
    if !pending.is_empty() {
        warn!(
            "Timed out waiting on: {}. Check 'systemctl status tor@<name>' / their notices.log.",
            pending.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    info!(
        "{}/{} instance(s) bootstrapped and listening.",
        done.len(),
        names.len()
    );
    done
}

fn failed(e: String) -> FarmError {
    FarmError::Failed(e)
}

/// `--farm up`
pub fn farm_up(
    host: &dyn Host,
    count: usize,
    base_port: u16,
    timeout: u64,
    tune: &str,
) -> Result<(), FarmError> {
    farm_preflight(host)?;
    if count > MAX_WORKERS {
        warn!("count={count} exceeds MAX_WORKERS={MAX_WORKERS}; the download modes will only use the first {MAX_WORKERS}.");
    }
    info!(
        "Bringing up {count} Tor instance(s) on 127.0.0.1:{base_port}-{} (--farm-tune {tune})",
        base_port as i64 + count as i64 - 1
    );
    let mut names = Vec::new();
    let mut restarted = 0;
    for i in 0..count {
        let name = farm_instance_name(i);
        let name = assert_farm_name(&name)?.to_string();
        let port = base_port.saturating_add(i as u16);
        let inst_dir = format!("{TOR_INSTANCES_DIR}/{name}");
        if !host.is_dir(&inst_dir) {
            info!("[{name}] creating instance");
            host.run(&["tor-instance-create", &name], true)
                .map_err(failed)?;
        } else {
            info!("[{name}] already exists, refreshing config");
        }
        let torrc = render_torrc(&name, port, tune, count);
        let old = read_torrc(host, &name);
        let was_active = systemd_active(host, &name) == "active";
        host.write_root_file(&format!("{inst_dir}/torrc"), &torrc)
            .map_err(failed)?;
        let unit = format!("tor@{name}");
        host.run(&["systemctl", "enable", "--now", &unit], true)
            .map_err(failed)?;
        // 'enable --now' starts a stopped instance and does nothing to a running one, so a
        // changed torrc on a running instance would otherwise wait for its next reboot.
        let action = if was_active {
            torrc_apply_action(&old, &torrc)
        } else {
            None
        };
        if action == Some("restart") {
            if restarted > 0 {
                host.sleep(FARM_RESTART_STAGGER);
            }
            restarted += 1;
        }
        if let Some(action) = action {
            info!("[{name}] torrc changed; {action}ing to apply it");
            host.run(&["systemctl", action, &unit], true)
                .map_err(failed)?;
        }
        names.push(name);
    }
    wait_bootstrap(host, &names, base_port, timeout);
    info!("Farm is up. Run a download mode, e.g. 'onion-accelerator --mode multi'.");
    Ok(())
}

/// Sorted names of the farm instances (oa*) that exist under /etc/tor/instances.
pub fn farm_instances_on_disk(host: &dyn Host) -> Vec<String> {
    let mut found: Vec<String> = host
        .list_dir(TOR_INSTANCES_DIR)
        .into_iter()
        .filter(|n| {
            n.starts_with(TOR_INSTANCE_PREFIX)
                && FARM_NAME.is_match(n)
                && !FARM_RESERVED.contains(&n.as_str())
        })
        .collect();
    found.sort();
    found
}

/// `--farm status`
pub fn farm_status(host: &dyn Host, base_port: u16) {
    let names = farm_instances_on_disk(host);
    if names.is_empty() {
        info!("No farm instances found. Create some with '--farm up'.");
        return;
    }
    info!("=== FARM STATUS ({} instance(s)) ===", names.len());
    for name in names {
        let port = base_port.saturating_add(index_of(&name));
        let state = systemd_active(host, &name);
        let listening = host.port_open("127.0.0.1", port);
        let pct = bootstrap_percent(host, &name);
        let tune = farm_tune_of(&read_torrc(host, &name));
        let mark = if state == "active" && listening && pct >= 100 {
            "✅"
        } else {
            "⚠️"
        };
        info!(
            "{mark} {name}: systemd={state}, socks=127.0.0.1:{port} ({}), bootstrap={pct}%, tune={tune}",
            if listening { "listening" } else { "down" }
        );
    }
}

/// `--farm down`: stop and disable, keep configs and data.
pub fn farm_down(host: &dyn Host) -> Result<(), FarmError> {
    let names = farm_instances_on_disk(host);
    if names.is_empty() {
        info!("No farm instances to stop.");
        return Ok(());
    }
    for name in &names {
        assert_farm_name(name)?;
        info!("[{name}] stopping");
        let _ = host.run(
            &["systemctl", "disable", "--now", &format!("tor@{name}")],
            false,
        );
    }
    info!(
        "Stopped {} instance(s). Configs/data kept (use '--farm destroy' to purge).",
        names.len()
    );
    Ok(())
}

/// `--farm destroy`: stop, disable, and remove every farm instance's directories.
pub fn farm_destroy(host: &dyn Host) -> Result<(), FarmError> {
    farm_preflight(host)?;
    let names = farm_instances_on_disk(host);
    if names.is_empty() {
        info!("No farm instances to destroy.");
        return Ok(());
    }
    warn!(
        "Destroying {} farm instance(s): {}",
        names.len(),
        names.join(", ")
    );
    for name in &names {
        assert_farm_name(name)?;
        let _ = host.run(
            &["systemctl", "disable", "--now", &format!("tor@{name}")],
            false,
        );
        for d in [
            format!("{TOR_INSTANCES_DIR}/{name}"),
            format!("{TOR_LIB_DIR}/{name}"),
            format!("{TOR_RUN_DIR}/{name}"),
            // Written by the tor@ unit beside its run directory, and left there when it stops.
            format!("{TOR_RUN_DIR}/{name}.defaults"),
        ] {
            if host.exists(&d) {
                let _ = host.run(&["rm", "-rf", &d], false);
            }
        }
        info!("[{name}] removed");
    }
    info!("Farm destroyed. Your own (non-farm) Tor instances were left untouched.");
    Ok(())
}

/// The backend to use: what was asked for, else `process` unless running as root, which is
/// where the systemd stack is usable.
pub fn select_backend(requested: Option<&str>) -> &str {
    requested.unwrap_or(if is_root() { "systemd" } else { "process" })
}

/// The systemd backend's actions.
pub fn run_farm_action(
    host: &dyn Host,
    action: &str,
    count: usize,
    base_port: u16,
    timeout: u64,
    tune: &str,
) -> Result<(), FarmError> {
    match action {
        "up" => farm_up(host, count, base_port, timeout, tune),
        "status" => {
            farm_status(host, base_port);
            Ok(())
        }
        "down" => farm_down(host),
        "destroy" => farm_destroy(host),
        _ => Ok(()),
    }
}
