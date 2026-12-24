//! The rootless farm and the control-port client behind JSON lines, for
//! `parity/engine_shim`: what lets the reference's own farm tests run against the port.
//!
//! Each line on stdin is {"op": ..., "env": {...}, ...}; the answer is {"ok": ...} or
//! {"error": message, "kind": "farm" | "name" | "control", "code": n}. The process dies with
//! the one that started it; the instances it started do not, as the farm's never do.

use onion_accelerator::farm::{assert_farm_name, FarmError};
use onion_accelerator::farm_process::*;
use onion_accelerator::torcontrol::{ControlError, Controller};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

struct Stderr;

impl log::Log for Stderr {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        if r.level() <= log::Level::Info {
            eprintln!("[{}] {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

fn farm(e: FarmError) -> Value {
    let message = match e {
        FarmError::Failed(m) => m,
        FarmError::Exit(code) => format!("exit {code}"),
    };
    json!({"error": message, "kind": "farm"})
}

fn control(e: ControlError) -> Value {
    json!({"error": e.message, "kind": "control", "code": e.code})
}

fn answer(farm_: &mut Option<ProcessBackend>, v: &Value) -> Result<Value, Value> {
    let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let int = |k: &str| v[k].as_u64().unwrap_or(0);
    let endpoints = || -> Vec<String> {
        let items = v["endpoints"].as_array().cloned().unwrap_or_default();
        items
            .iter()
            .filter_map(|e| e.as_str().map(String::from))
            .collect()
    };
    let op = text("op");
    if let Some(command) = op.strip_prefix("control.") {
        let mut ctl = Controller::open(
            Path::new(&text("socket")),
            Path::new(&text("cookie")),
            Duration::from_secs_f64(v["timeout"].as_f64().unwrap_or(5.0)),
        )
        .map_err(control)?;
        return match command {
            "open" => Ok(json!(null)),
            "getinfo" => ctl.getinfo(&text("key")).map(|s| json!(s)),
            "newnym" => ctl.newnym().map(|()| json!(null)),
            "shutdown" => ctl.shutdown().map(|()| json!(null)),
            "bootstrap_phase" => ctl.bootstrap_phase().map(|p| {
                json!({"progress": p.progress, "tag": p.tag, "summary": p.summary,
                       "severity": p.severity})
            }),
            _ => ctl.circuits().map(|all| {
                all.iter()
                    .map(|c| {
                        json!({"id": c.id, "status": c.status, "path": c.path,
                               "fields": c.fields})
                    })
                    .collect()
            }),
        }
        .map_err(control);
    }
    match op.as_str() {
        "state_dir" => return Ok(json!(farm_state_dir())),
        "find_tor" => return Ok(json!(find_tor())),
        "torrc" => {
            return Ok(json!(render_process_torrc(
                &text("name"),
                int("port") as u32,
                Path::new(&text("inst")),
                &text("tune"),
                int("count") as usize,
            )))
        }
        "circuit_counts" => return Ok(Value::Object(circuit_counts(&endpoints()))),
        "annotate_stats" => {
            return annotate_stats(Path::new(&text("path")), &endpoints())
                .map(Value::Object)
                .map_err(|e| json!({"error": e.to_string(), "kind": "farm"}))
        }
        "new" => {
            *farm_ = Some(match v["dir"].as_str() {
                Some(dir) => ProcessBackend::new(PathBuf::from(dir)),
                None => ProcessBackend::default(),
            });
            return Ok(json!(farm_.as_ref().map(|f| &f.state_dir)));
        }
        _ => {}
    }
    let f = farm_.as_mut().expect("new comes first");
    let (count, port) = (int("count") as usize, int("base_port") as u16);
    match op.as_str() {
        "instance_dir" => {
            assert_farm_name(&text("name")).map_err(|e| {
                let mut v = farm(e);
                v["kind"] = json!("name");
                v
            })?;
            f.instance_dir(&text("name")).map(|p| json!(p))
        }
        "instances" => Ok(json!(f.instances())),
        "up" => f
            .up(count, port, int("timeout"), &text("tune"))
            .map(|d| json!(d)),
        "down" => f.down().map(|d| json!(d)),
        "destroy" => f.destroy().map(|d| json!(d)),
        "run" => f
            .run(count, port, int("timeout"), &text("tune"))
            .map(|()| json!(null)),
        "status" => f.status(port).map(|rows| {
            rows.iter()
                .map(|r| {
                    json!({"name": r.name, "port": r.port, "pid": r.pid,
                           "running": r.pid.is_some(), "listening": r.listening,
                           "bootstrap": r.bootstrap, "tag": r.tag,
                           "circuits_built": r.circuits_built, "circuits": r.circuits,
                           "tune": r.tune, "ok": r.ok})
                })
                .collect()
        }),
        other => panic!("farm_driver: unknown op {other:?}"),
    }
    .map_err(farm)
}

fn main() {
    // SAFETY: no pointers; nothing else is running yet.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    let _ = log::set_logger(&Stderr).map(|()| log::set_max_level(log::LevelFilter::Info));
    let mut backend = None;
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let v: Value = serde_json::from_str(&line).expect("JSON lines");
        for (key, value) in v["env"].as_object().into_iter().flatten() {
            match value.as_str() {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        let reply = match answer(&mut backend, &v) {
            Ok(ok) => json!({ "ok": ok }),
            Err(e) => e,
        };
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{reply}");
        let _ = out.flush();
    }
}
