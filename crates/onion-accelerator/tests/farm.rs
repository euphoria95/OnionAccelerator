//! --farm and --farm-tune: the torrc each instance runs, how '--farm up' applies a new one,
//! and the guard that keeps the farm off every Tor instance it does not own.
//! Port of tests/test_farm_tune.py.
//!
//! Offline: nothing here starts tor or calls systemctl. The farm is driven against a
//! fake host that records every privileged command it would have run, which is the
//! property that matters on a machine where the same systemd stack runs a real relay.

use onion_accelerator::config::{
    farm_tune_profile, FARM_RESERVED, FARM_RESTART_STAGGER, FARM_TUNE_NAMES, TOR_INSTANCES_DIR,
};
use onion_accelerator::farm::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// What the farm rendered before --farm-tune existed. "off" must reproduce it exactly.
const LEGACY_TORRC: &str =
    "# MANAGED BY OnionAccelerator (--farm). Regenerated on every 'up'; edits are lost.\n\
# Farm instance oa03: client-only SOCKS proxy, no relay descriptor published.\n\
SocksPort 127.0.0.1:5003\n\
ClientOnly 1\n\
AvoidDiskWrites 1\n\
SafeLogging 1\n\
Log notice file /var/lib/tor-instances/oa03/notices.log\n";

fn options(torrc: &str) -> Vec<&str> {
    torrc
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

// ----------------------------------------------------------------- rendering

#[test]
fn off_renders_the_legacy_torrc_exactly() {
    assert_eq!(render_torrc("oa03", 5003, "off", 1), LEGACY_TORRC);
    assert_eq!(render_torrc("oa03", 5003, "off", 20), LEGACY_TORRC);
}

#[test]
fn a_profile_adds_its_lines_and_extended_errors() {
    for tune in ["onion", "onion-aggressive"] {
        let torrc = render_torrc("oa03", 5003, tune, 20);
        let opts = options(&torrc);
        assert!(opts.contains(&"SocksPort 127.0.0.1:5003 ExtendedErrors"));
        assert_eq!(opts[1..5], options(LEGACY_TORRC)[1..5]);
        for (line, _) in farm_tune_profile(tune) {
            let line = line.replace("{mem}", &farm_mem_budget(20).to_string());
            assert!(opts.contains(&line.as_str()), "{tune}: {line}");
        }
        assert_eq!(farm_tune_of(&torrc), tune);
    }
}

#[test]
fn only_the_aggressive_profile_carries_the_trade_off() {
    assert!(!options(&render_torrc("oa00", 5000, "onion", 1)).contains(&"MaxCircuitDirtiness 1800"));
    assert!(options(&render_torrc("oa00", 5000, "onion-aggressive", 1))
        .contains(&"MaxCircuitDirtiness 1800"));
}

#[test]
fn farm_tune_of_an_untuned_torrc_is_off() {
    assert_eq!(farm_tune_of(LEGACY_TORRC), "off");
    assert_eq!(farm_tune_of(""), "off");
}

#[test]
fn the_memory_budget_splits_the_host_and_stays_in_bounds() {
    let sixteen_gib = Some(16 * 1024);
    assert_eq!(farm_mem_budget_for(sixteen_gib, 20), 409);
    assert_eq!(farm_mem_budget_for(sixteen_gib, 1), 1024);
    assert_eq!(farm_mem_budget_for(sixteen_gib, 100), 256);
    assert_eq!(farm_mem_budget_for(sixteen_gib, 0), 1024);
    assert_eq!(
        farm_mem_budget_for(None, 4),
        1024,
        "unknown RAM counts as 8 GiB"
    );
}

/// Every option name and value is one this tor understands. Runs only `tor
/// --verify-config` on a temp torrc: no daemon starts.
#[test]
fn tor_accepts_every_profile() {
    if !SystemHost.which("tor") {
        eprintln!("skipped: tor is not installed");
        return;
    }
    for tune in FARM_TUNE_NAMES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("torrc");
        std::fs::write(&path, render_torrc("oa03", 5003, tune, 20)).unwrap();
        let out = std::process::Command::new("tor")
            .args(["--verify-config", "-f"])
            .arg(&path)
            .arg("--DataDirectory")
            .arg(dir.path().join("d"))
            .args(["--Log", "notice stderr"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{tune}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!stdout.contains("[warn]"), "{tune}: {stdout}");
    }
}

// ----------------------------------------------------------------- applying

#[test]
fn an_unchanged_torrc_needs_nothing() {
    let t = render_torrc("oa00", 5000, "onion", 20);
    assert_eq!(torrc_apply_action(&t, &t), None);
}

#[test]
fn an_option_change_is_a_reload() {
    let old = render_torrc("oa00", 5000, "onion", 20);
    let new = render_torrc("oa00", 5000, "onion-aggressive", 20);
    assert_eq!(torrc_apply_action(&old, &new), Some("reload"));
}

#[test]
fn a_socks_flag_change_is_a_restart() {
    let old = render_torrc("oa00", 5000, "off", 20);
    let new = render_torrc("oa00", 5000, "onion", 20);
    assert_eq!(torrc_apply_action(&old, &new), Some("restart"));
    assert_eq!(torrc_apply_action(&new, &old), Some("restart"));
}

/// Stands in for sudo/systemctl/tor-instance-create and records what was asked.
struct FakeHost {
    commands: RefCell<Vec<Vec<String>>>,
    written: RefCell<HashMap<String, String>>,
    sleeps: RefCell<Vec<Duration>>,
    torrcs: HashMap<String, String>,
    active: HashSet<String>,
    on_disk: Vec<String>,
}

impl FakeHost {
    fn new(torrcs: &[(&str, String)], active: &[&str]) -> FakeHost {
        FakeHost {
            commands: RefCell::new(Vec::new()),
            written: RefCell::new(HashMap::new()),
            sleeps: RefCell::new(Vec::new()),
            torrcs: torrcs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            active: active.iter().map(|s| s.to_string()).collect(),
            on_disk: Vec::new(),
        }
    }

    /// The unit names `systemctl VERB` was run on.
    fn actions(&self, verb: &str) -> Vec<String> {
        self.commands
            .borrow()
            .iter()
            .filter(|c| c.len() >= 2 && c[0] == "systemctl" && c[1] == verb)
            .map(|c| c.last().unwrap().clone())
            .collect()
    }
}

impl Host for FakeHost {
    fn run(&self, cmd: &[&str], _check: bool) -> Result<String, String> {
        self.commands
            .borrow_mut()
            .push(cmd.iter().map(|s| s.to_string()).collect());
        Ok(match cmd {
            ["systemctl", "is-active", unit] => {
                let name = unit.trim_start_matches("tor@");
                if self.active.contains(name) {
                    "active\n"
                } else {
                    "inactive\n"
                }
                .to_string()
            }
            // Every instance bootstraps at once, so wait_bootstrap returns immediately.
            ["tail", ..] => "Oct 29 [notice] Bootstrapped 100% (done): Done\n".to_string(),
            _ => String::new(),
        })
    }
    fn write_root_file(&self, path: &str, content: &str) -> Result<(), String> {
        self.written
            .borrow_mut()
            .insert(path.to_string(), content.to_string());
        Ok(())
    }
    fn read_file(&self, path: &str) -> Result<String, bool> {
        let name = path
            .trim_start_matches(TOR_INSTANCES_DIR)
            .trim_start_matches('/')
            .trim_end_matches("/torrc");
        Ok(self.torrcs.get(name).cloned().unwrap_or_default())
    }
    fn is_dir(&self, _path: &str) -> bool {
        true
    }
    fn exists(&self, _path: &str) -> bool {
        true
    }
    fn list_dir(&self, _path: &str) -> Vec<String> {
        self.on_disk.clone()
    }
    fn which(&self, _tool: &str) -> bool {
        true
    }
    fn is_linux(&self) -> bool {
        true
    }
    fn tor_modules(&self) -> String {
        "pow: yes\n".into()
    }
    fn port_open(&self, _host: &str, _port: u16) -> bool {
        true
    }
    fn sleep(&self, d: Duration) {
        self.sleeps.borrow_mut().push(d);
    }
}

#[test]
fn farm_up_restarts_running_instances_one_at_a_time() {
    let names: Vec<String> = (0..3).map(farm_instance_name).collect();
    let torrcs: Vec<(&str, String)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), render_torrc(n, 5000 + i as u16, "off", 1)))
        .collect();
    let active: Vec<&str> = names.iter().map(String::as_str).collect();
    let host = FakeHost::new(&torrcs, &active);
    farm_up(&host, 3, 5000, 120, "onion").unwrap();

    let units: Vec<String> = names.iter().map(|n| format!("tor@{n}")).collect();
    assert_eq!(host.actions("restart"), units);
    assert!(host.actions("reload").is_empty());
    // Staggered: a gap before every restart but the first.
    assert_eq!(*host.sleeps.borrow(), vec![FARM_RESTART_STAGGER; 2]);
    for (i, n) in names.iter().enumerate() {
        let path = format!("{TOR_INSTANCES_DIR}/{n}/torrc");
        assert_eq!(
            host.written.borrow()[&path],
            render_torrc(n, 5000 + i as u16, "onion", 3)
        );
    }
}

#[test]
fn farm_up_reloads_when_only_options_changed() {
    let host = FakeHost::new(
        &[("oa00", render_torrc("oa00", 5000, "onion", 1))],
        &["oa00"],
    );
    farm_up(&host, 1, 5000, 120, "onion-aggressive").unwrap();
    assert_eq!(host.actions("reload"), ["tor@oa00"]);
    assert!(host.actions("restart").is_empty());
}

#[test]
fn farm_up_leaves_an_unchanged_running_farm_alone() {
    let legacy = LEGACY_TORRC.replace("oa03", "oa00").replace("5003", "5000");
    let host = FakeHost::new(&[("oa00", legacy)], &["oa00"]);
    farm_up(&host, 1, 5000, 120, "off").unwrap();
    assert!(host.actions("restart").is_empty() && host.actions("reload").is_empty());
}

#[test]
fn farm_up_does_not_restart_what_enable_now_just_started() {
    let host = FakeHost::new(&[("oa00", LEGACY_TORRC.to_string())], &[]);
    farm_up(&host, 1, 5000, 120, "onion").unwrap();
    assert_eq!(host.actions("enable"), ["tor@oa00"]);
    assert!(host.actions("restart").is_empty());
}

#[test]
fn farm_up_only_ever_names_farm_instances() {
    let host = FakeHost::new(&[], &[]);
    farm_up(&host, 4, 5000, 120, "onion").unwrap();
    let touched: HashSet<String> = host
        .commands
        .borrow()
        .iter()
        .filter(|c| c[0] == "systemctl")
        .map(|c| c.last().unwrap().trim_start_matches("tor@").to_string())
        .collect();
    let re = regex::Regex::new(r"^oa\d+$").unwrap();
    assert!(
        !touched.is_empty() && touched.iter().all(|n| re.is_match(n)),
        "{touched:?}"
    );
    assert!(FARM_RESERVED.iter().all(|r| !touched.contains(*r)));
}

// ----------------------------------------------------------------- the guard

#[test]
fn the_guard_refuses_everything_that_is_not_a_farm_instance() {
    for name in [
        "default",
        "relay2",
        "torclient",
        "oa",
        "oa1x",
        "xoa01",
        "OA01",
        "oa01 ",
        "../oa01",
        "",
    ] {
        assert!(assert_farm_name(name).is_err(), "{name:?} must be refused");
    }
    for name in ["oa00", "oa07", "oa19", "oa123"] {
        assert_eq!(assert_farm_name(name), Ok(name));
    }
}

#[test]
fn down_and_destroy_never_touch_a_non_farm_instance_on_disk() {
    let mut host = FakeHost::new(&[], &[]);
    host.on_disk = [
        "oa00",
        "relay2",
        "torclient",
        "default",
        "oa01",
        "oab",
        "notes",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    farm_down(&host).unwrap();
    farm_destroy(&host).unwrap();
    for cmd in host.commands.borrow().iter() {
        let target = cmd.last().unwrap();
        assert!(
            !["relay2", "torclient", "default", "oab", "notes"]
                .iter()
                .any(|n| target.ends_with(n)),
            "touched a non-farm instance: {cmd:?}"
        );
    }
    let removed: Vec<String> = host
        .commands
        .borrow()
        .iter()
        .filter(|c| c[0] == "rm")
        .map(|c| c.last().unwrap().clone())
        .collect();
    assert_eq!(
        removed.len(),
        8,
        "three directories and the unit's .defaults for each of oa00 and oa01: {removed:?}"
    );
    assert!(removed.contains(&"/run/tor-instances/oa01.defaults".to_string()));
}

/// An ordinary Debian user has no sbin on PATH, and tor-instance-create lives there; sudo finds it.
#[test]
fn a_tool_in_sbin_is_found_without_it_on_path() {
    let dir = tempfile::tempdir().unwrap();
    let (bin, sbin) = (dir.path().join("bin"), dir.path().join("sbin"));
    for d in [&bin, &sbin] {
        std::fs::create_dir(d).unwrap();
    }
    let tool = sbin.join("tor-instance-create");
    std::fs::write(&tool, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(!on_path("tor-instance-create", bin.as_os_str(), &[]));
    assert!(on_path(
        "tor-instance-create",
        bin.as_os_str(),
        &[sbin.to_str().unwrap()]
    ));
    let path = with_sbin(bin.as_os_str());
    assert_eq!(
        std::env::split_paths(&path).next().unwrap(),
        bin,
        "the user's own PATH comes first"
    );
    assert!(std::env::split_paths(&path).any(|d| d == std::path::Path::new("/usr/sbin")));
}
