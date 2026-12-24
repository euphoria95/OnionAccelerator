//! The download engine behind JSON lines, for `parity/engine_shim`: what lets the
//! reference's own engine tests run against the port.
//!
//!     engine_driver plan SIZE PIECE_SIZE      the piece plan, as [[start, end], ...]
//!     engine_driver serve                     {"new": ...}, then {"download": ...} and
//!                                             {"circuits": true}; an event waits for its ack
//!
//! The process dies with the one that started it, so that killing a test's script kills the
//! transfer it was running.

use onion_accelerator::engine::{plan_pieces, DownloadResult, Downloader, EngineConfig, Options};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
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

fn say(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn config(v: &Value) -> EngineConfig {
    let int = |k: &str| v[k].as_u64().expect("an integer") as usize;
    let secs = |v: &Value| v.as_f64().expect("a number");
    EngineConfig {
        piece_size: int("piece_size") as u64,
        retries: int("retries"),
        timeout: (
            Duration::from_secs_f64(secs(&v["timeout"][0])),
            Duration::from_secs_f64(secs(&v["timeout"][1])),
        ),
        fresh: v["fresh"].as_bool().unwrap_or(false),
        endgame_pieces: int("endgame_pieces"),
        race_factor: secs(&v["race_factor"]),
        race_floor: secs(&v["race_floor"]),
        slow_window: secs(&v["slow_window"]),
        slow_ratio: secs(&v["slow_ratio"]),
        slow_min_lanes: int("slow_min_lanes"),
        slow_max_cancels: int("slow_max_cancels"),
        outage_grace: secs(&v["outage_grace"]),
        drain_grace: secs(&v["drain_grace"]),
        file_mode: int("file_mode") as u32,
        ..EngineConfig::default()
    }
}

fn result(r: &DownloadResult) -> Value {
    json!({
        "url": r.url, "path": r.path.to_string_lossy(), "ok": r.ok, "reason": r.reason,
        "size": r.size, "sha256": r.sha256, "pieces_total": r.pieces_total,
        "pieces_done": r.pieces_done, "pieces_resumed": r.pieces_resumed,
        "pieces_by_lane": r.pieces_by_lane, "restarts": r.restarts, "rotations": r.rotations,
        "slow_cancelled": r.slow_cancelled, "raced": r.raced, "custody": r.custody,
    })
}

/// This process's peak resident memory, in KiB.
fn peak_kib() -> i64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let line = s.lines().find(|l| l.starts_with("VmHWM:"))?;
            line.split_whitespace().nth(1)?.parse().ok()
        })
        .unwrap_or(0)
}

fn serve() {
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    let (commands_in, commands) = channel::<Value>();
    let (acks_in, acks) = channel::<()>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let v: Value = serde_json::from_str(&line).expect("JSON lines");
            let _ = match v.get("ack") {
                Some(_) => acks_in.send(()).map_err(|_| ()),
                None => commands_in.send(v).map_err(|_| ()),
            };
        }
        std::process::exit(0);
    });
    let acks: Arc<Mutex<Receiver<()>>> = Arc::new(Mutex::new(acks));
    let moved = Arc::new(AtomicI64::new(0));
    let mut downloader: Option<Downloader> = None;
    for command in commands {
        if let Some(new) = command.get("new") {
            let strings = |v: &Value| -> Vec<Option<String>> {
                let items = v.as_array().expect("a list");
                items.iter().map(|s| s.as_str().map(String::from)).collect()
            };
            let (acks, moved) = (acks.clone(), moved.clone());
            let d = Downloader::new(
                &strings(&new["endpoints"]),
                Options {
                    circuits_per_endpoint: new["circuits_per_endpoint"].as_u64().unwrap() as usize,
                    user_agents: strings(&new["user_agents"]).into_iter().flatten().collect(),
                    config: config(&new["config"]),
                    sink: (new["sink"] == true).then(|| -> onion_accelerator::engine::Sink {
                        Arc::new(move |kind, data| {
                            let turn = acks.lock().unwrap();
                            say(&json!({"event": kind, "data": data}));
                            let _ = turn.recv();
                        })
                    }),
                    job_id: new["job_id"].as_str().map(String::from),
                    progress: Some(Arc::new(move |n| {
                        moved.fetch_add(n, Ordering::Relaxed);
                    })),
                },
            )
            .expect("a downloader");
            say(&json!({"lane_user_agents": d.lane_user_agents}));
            downloader = Some(d);
            continue;
        }
        let d = downloader.as_ref().expect("new comes first");
        if let Some(items) = command.get("download") {
            let items: Vec<(String, PathBuf)> = items
                .as_array()
                .unwrap()
                .iter()
                .map(|i| (i[0].as_str().unwrap().into(), i[1].as_str().unwrap().into()))
                .collect();
            let results =
                d.download_many(&items, command["file_workers"].as_u64().unwrap() as usize);
            say(&json!({
                "results": results.iter().map(result).collect::<Vec<_>>(),
                "peak_kib": peak_kib(), "progress": moved.swap(0, Ordering::Relaxed),
            }));
        } else {
            let circuits: Vec<usize> = d
                .circuits()
                .iter()
                .map(|c| Arc::as_ptr(c) as usize)
                .collect();
            say(&json!({"circuits": circuits}));
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = log::set_logger(&Stderr).map(|()| log::set_max_level(log::LevelFilter::Info));
    match args.first().map(String::as_str) {
        Some("plan") => {
            let n = |i: usize| args[i].parse().expect("a number");
            println!("{}", json!(plan_pieces(n(1), n(2))));
        }
        Some("serve") => serve(),
        _ => {
            eprintln!("engine_driver: plan SIZE PIECE_SIZE | serve");
            std::process::exit(2);
        }
    }
}
