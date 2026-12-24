//! --farm-backend process: the guards that keep it off everything it did not make.
//!
//! Offline, with tests/stubtor.py standing in for tor (skipped without python3). The life of
//! a farm, and every case of tests/test_farm_process.py, run in parity/oa_parity.sh.

use onion_accelerator::farm::{render_torrc, FarmError};
use onion_accelerator::farm_process::*;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn failed<T: std::fmt::Debug>(r: Result<T, FarmError>) -> String {
    match r.unwrap_err() {
        FarmError::Failed(m) => m,
        other => panic!("{other:?}"),
    }
}

/// A made-up instance, as `up` would leave it with nothing running.
fn instance(state: &Path, name: &str) -> PathBuf {
    let inst = state.join(name);
    std::fs::create_dir_all(inst.join("data")).unwrap();
    std::fs::write(state.join(STATE_MARKER), "").unwrap();
    std::fs::write(inst.join(INSTANCE_MARKER), "").unwrap();
    std::fs::write(inst.join("torrc"), "SocksPort 127.0.0.1:1\n").unwrap();
    inst
}

#[test]
fn only_marked_real_directories_with_farm_names_are_instances() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    instance(&state, "oa00");
    for decoy in ["relay2", "torclient", "default", "oa", "oa1x"] {
        instance(&state, decoy);
    }
    std::fs::create_dir(state.join("oa07")).unwrap(); // no marker
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join(INSTANCE_MARKER), "").unwrap();
    std::fs::write(elsewhere.join("precious"), "x").unwrap();
    symlink(&elsewhere, state.join("oa09")).unwrap();

    let mut farm = ProcessBackend::new(state.clone());
    assert_eq!(farm.instances(), ["oa00"]);
    assert_eq!(farm.destroy().unwrap(), ["oa00"]);
    assert!(elsewhere.join("precious").exists());
    for kept in [
        "relay2",
        "torclient",
        "default",
        "oa",
        "oa1x",
        "oa07",
        "oa09",
    ] {
        assert!(state.join(kept).exists(), "{kept}");
    }
    std::fs::remove_file(state.join(STATE_MARKER)).unwrap();
    assert!(farm.instances().is_empty(), "not a farm's directory");
}

#[test]
fn names_that_are_not_the_farms_have_no_directory() {
    let farm = ProcessBackend::new("/nonexistent".into());
    for name in [
        "relay2",
        "torclient",
        "default",
        "oa",
        "oa1x",
        "tor",
        "../oa00",
        "oa00\n",
        "",
    ] {
        assert!(farm.instance_dir(name).is_err(), "{name:?}");
    }
    assert!(farm.instance_dir("oa00").is_ok());
}

/// A stale pidfile must not let `down` kill whatever now owns that pid.
#[test]
fn a_recycled_pid_is_never_signalled() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let inst = instance(&state, "oa00");
    let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
    for pid in [bystander.id().to_string(), "-1".into(), "0".into()] {
        std::fs::write(inst.join("tor.pid"), format!("{pid}\n")).unwrap();
        assert!(ProcessBackend::new(state.clone())
            .down()
            .unwrap()
            .is_empty());
    }
    ProcessBackend::new(state).destroy().unwrap();
    assert!(bystander.try_wait().unwrap().is_none());
    bystander.kill().unwrap();
    bystander.wait().unwrap();
}

#[test]
fn both_backends_tune_alike_and_isolation_is_never_switched_off() {
    for tune in ["off", "onion", "onion-aggressive"] {
        let process = render_process_torrc("oa03", 5003, Path::new("/x/oa03"), tune, 4);
        for line in render_torrc("oa03", 5003, tune, 4).lines() {
            if !line.starts_with('#') && !line.starts_with("Log ") {
                assert!(process.lines().any(|l| l == line), "{tune}: {line}");
            }
        }
        assert!(!process.contains("NoIsolateSOCKSAuth"));
        assert!(!process.contains("ControlPort"));
    }
}

/// The real tor, if there is one, accepts the torrc. It only parses it: nothing starts.
#[test]
fn tor_accepts_the_torrc() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    for tune in ["off", "onion", "onion-aggressive"] {
        let torrc = dir.path().join("torrc");
        std::fs::write(
            &torrc,
            render_process_torrc("oa03", 5003, dir.path(), tune, 4),
        )
        .unwrap();
        let Ok(out) = Command::new("tor")
            .args(["--verify-config", "-f"])
            .arg(&torrc)
            .output()
        else {
            eprintln!("skipped: no tor");
            return;
        };
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{tune}: {said}");
    }
}

fn binary(state: &Path, tor: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_onion-accelerator"))
        .args(args)
        .current_dir(state.parent().unwrap())
        .env("ONIONACCELERATOR_FARM_DIR", state)
        .env("ONIONACCELERATOR_TOR", tor)
        .env("STUB_TOR_BOOTSTRAP_SECONDS", "0.1")
        .output()
        .unwrap()
}

#[test]
fn a_farm_comes_up_is_seen_and_leaves_nothing() {
    let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/stubtor.py");
    let python = Command::new("python3").arg("--version").output().is_ok();
    // SAFETY: geteuid has no preconditions.
    if !python || !stub.exists() || unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: needs python3, the reference's tests and an ordinary user");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port().to_string();
    let up = ["--farm", "up", "--count", "1", "--base-port", &port];
    let held = binary(&state, &stub, &up);
    assert_eq!(held.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&held.stdout).contains("already in use"));
    assert!(!state.exists(), "a refused run left a directory behind");
    drop(free);

    assert!(binary(&state, &stub, &up).status.success());
    let status = binary(&state, &stub, &["--farm", "status"]);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(status.contains("✅ oa00: pid "), "{status}");
    assert!(status.contains("circuits=3 built/4"), "{status}");
    let mode = std::fs::metadata(&state).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    let gone = binary(&state, &stub, &["--farm", "destroy"]);
    assert!(gone.status.success() && !state.exists());
}

#[test]
fn a_link_is_not_an_instance_to_write_into() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let target = dir.path().join("target");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(state.join(STATE_MARKER), "").unwrap();
    symlink(&target, state.join("oa00")).unwrap();
    let out = binary(
        &state,
        Path::new("/bin/true"),
        &["--farm", "up", "--count", "1", "--base-port", "1"],
    );
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(said.contains("is a link; refusing"), "{said}");
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    let mut nobody = ProcessBackend::new("/proc/nope".into());
    assert!(!failed(nobody.up(0, 65000, 1, "off")).is_empty());
}
