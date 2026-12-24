//! The Rust twin of `parity/crawl_report_driver.py`: the same JSON spec drives
//! `crawler::report::CrawlReport` and `crawler::resume::load`, and must print the same bytes.
//!
//! ```text
//! report_driver write --spec SPEC.json --root DIR   # DIR/crawl, DIR/events.txt, DIR/log.txt
//! report_driver load  --dir JOURNAL_DIR --out FILE  # the loaded state as JSON, or the error
//! ```

use crawler::frontier::Journal;
use crawler::job::{Job, Sink};
use crawler::listing::{Entry, Listing, PageRequest};
use crawler::report::{CrawlReport, ReportOptions};
use crawler::resume;
use log::{Level, LevelFilter, Log, Metadata, Record};
use rvtree::pyjson::{dumps_unicode, pretty_unicode};
use serde_json::{json, Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The reference's logger, as "LEVEL message" lines for the crawler's own targets only.
struct Capture {
    file: Mutex<File>,
}

impl Log for Capture {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.target().starts_with("crawler")
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let name = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARNING",
            Level::Info => "INFO",
            Level::Debug | Level::Trace => "DEBUG",
        };
        let mut file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        let _ = writeln!(file, "{name} {}", record.args());
    }

    fn flush(&self) {}
}

fn install_log(path: &Path) {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("log file");
    let _ = log::set_boxed_logger(Box::new(Capture {
        file: Mutex::new(file),
    }));
    log::set_max_level(LevelFilter::Debug);
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} must be a string"))
}

fn opt_text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

fn request_from(v: Option<&Value>) -> Option<PageRequest> {
    let v = v.filter(|x| !x.is_null())?;
    Some(PageRequest {
        url: text(v, "url").to_string(),
        method: opt_text(v, "method").unwrap_or_else(|| "GET".into()),
        headers: v
            .get("headers")
            .and_then(Value::as_array)
            .map(|pairs| {
                pairs
                    .iter()
                    .map(|p| {
                        (
                            p[0].as_str().unwrap().to_string(),
                            p[1].as_str().unwrap().to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        body: opt_text(v, "body"),
        profile: opt_text(v, "profile"),
        path: opt_text(v, "path"),
        endpoint: v.get("endpoint").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn entry_from(v: &Value) -> Entry {
    Entry {
        url: text(v, "url").to_string(),
        name: text(v, "name").to_string(),
        is_dir: v.get("is_dir").and_then(Value::as_bool).unwrap_or(false),
        size_bytes: v.get("size_bytes").and_then(Value::as_i64),
        mtime_text: opt_text(v, "mtime_text"),
        request: request_from(v.get("request")),
        download_url: opt_text(v, "download_url"),
    }
}

fn listing_from(v: &Value) -> Listing {
    let entries = |key: &str| -> Vec<Entry> {
        v.get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().map(entry_from).collect())
            .unwrap_or_default()
    };
    Listing {
        base_url: text(v, "base_url").to_string(),
        directories: entries("directories"),
        files: entries("files"),
        is_index: v["is_index"].as_bool().expect("is_index"),
        confidence: v["confidence"].as_f64().expect("confidence"),
        title: opt_text(v, "title"),
        generator: opt_text(v, "generator"),
        profile: opt_text(v, "profile"),
        more: Vec::new(),
        expandable: v.get("expandable").and_then(Value::as_bool).unwrap_or(true),
    }
}

fn job_from(v: &Value) -> Job {
    Job {
        url: text(v, "url").to_string(),
        depth: v["depth"].as_u64().expect("depth") as usize,
        parent: opt_text(v, "parent"),
        attempt: v.get("attempt").and_then(Value::as_u64).unwrap_or(0) as usize,
        not_before: None,
        request: request_from(v.get("request")),
    }
}

fn map(v: &Value) -> Map<String, Value> {
    v.as_object().expect("a record is an object").clone()
}

fn write_events(events: &Mutex<File>, kind: &str, data: &Value) {
    let mut line = dumps_unicode(&json!({"kind": kind, "data": data}));
    line.push('\n');
    let mut file = events.lock().unwrap_or_else(|p| p.into_inner());
    file.write_all(line.as_bytes()).expect("events");
}

fn write(spec_path: &str, root: &str) {
    let spec: Value =
        serde_json::from_str(&fs::read_to_string(spec_path).expect("spec")).expect("spec json");
    fs::create_dir_all(root).expect("root");
    install_log(&Path::new(root).join("log.txt"));
    let events = Arc::new(Mutex::new(
        File::create(Path::new(root).join("events.txt")).expect("events"),
    ));

    let header = &spec["open"];
    let sink_mode = header
        .get("sink")
        .and_then(Value::as_str)
        .unwrap_or("record")
        .to_string();
    let sink: Option<Sink> = if sink_mode == "none" {
        None
    } else {
        let tap = Arc::clone(&events);
        let fail_on_boom = sink_mode == "fail";
        Some(Arc::new(move |kind: &str, data: &Value| {
            if fail_on_boom && dumps_unicode(data).contains("boom") {
                return Err("consumer choked".to_string());
            }
            write_events(&tap, kind, data);
            Ok(())
        }))
    };
    let report = CrawlReport::open(ReportOptions {
        out_dir: Path::new(root).join("crawl").display().to_string(),
        job_id: text(header, "job_id").to_string(),
        seeds: header["seeds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect(),
        sink,
        stream_bodies: header
            .get("stream_bodies")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stream_body_bytes: header
            .get("stream_body_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(64 * 1024) as usize,
    })
    .expect("open report");

    for op in spec["ops"].as_array().unwrap() {
        match text(op, "op") {
            "count" => {
                let (requests, bytes, retries, rotations) = (
                    op.get("requests").and_then(Value::as_u64).unwrap_or(0),
                    op.get("bytes_fetched").and_then(Value::as_u64).unwrap_or(0),
                    op.get("retries").and_then(Value::as_u64).unwrap_or(0),
                    op.get("rotations").and_then(Value::as_u64).unwrap_or(0),
                );
                report.count(|t| {
                    t.requests += requests;
                    t.bytes_fetched += bytes;
                    t.retries += retries;
                    t.rotations += rotations;
                });
            }
            "listing" => {
                let _ = report.record_listing(
                    &job_from(&op["job"]),
                    &listing_from(&op["listing"]),
                    &map(&op["record"]),
                );
            }
            "skipped" => {
                let _ = report.record_skipped(
                    &job_from(&op["job"]),
                    &listing_from(&op["listing"]),
                    &map(&op["record"]),
                );
            }
            "leaf" => {
                let _ = report.record_leaf(&job_from(&op["job"]), &map(&op["record"]));
            }
            "failure" => report.record_failure(
                &job_from(&op["job"]),
                &map(&op["record"]),
                op["final"].as_bool().expect("final"),
            ),
            "file" => report.record_file(
                &entry_from(&op["entry"]),
                opt_text(op, "parent").as_deref(),
                op["depth"].as_u64().expect("depth") as usize,
                opt_text(op, "endpoint").as_deref(),
                op.get("status").and_then(Value::as_u64).map(|s| s as u16),
                opt_text(op, "content_type").as_deref(),
            ),
            "page" => report.record_page(
                text(op, "url"),
                text(op, "body"),
                op.get("status").and_then(Value::as_u64).map(|s| s as u16),
                opt_text(op, "content_type").as_deref(),
                op["depth"].as_u64().expect("depth") as usize,
                opt_text(op, "parent").as_deref(),
            ),
            "emit" => report.emit(text(op, "kind"), &op["data"]),
            "journal_add" => report.record_admitted(
                text(op, "url"),
                op["depth"].as_u64().expect("depth") as usize,
                opt_text(op, "parent").as_deref(),
                op.get("request").unwrap_or(&Value::Null),
            ),
            "journal_done" => report.record_done(text(op, "url")),
            "totals" => {
                let t = report.totals();
                write_events(
                    &events,
                    "totals",
                    &json!({
                        "directories": t.directories,
                        "files": t.files,
                        "skipped": t.skipped,
                        "bytes_seen": t.bytes_seen,
                        "bytes_fetched": t.bytes_fetched,
                        "requests": t.requests,
                        "retries": t.retries,
                        "rotations": t.rotations,
                        "failures": t.failures,
                        "abandoned": t.abandoned,
                    }),
                );
            }
            "file_urls" => write_events(&events, "file_urls", &json!(report.file_urls())),
            "finalize" => {
                let endpoints = op["endpoints"].as_array().unwrap().clone();
                report
                    .finalize(
                        op["layers"].clone(),
                        endpoints,
                        op["config"].clone(),
                        text(op, "stopped_because"),
                    )
                    .expect("finalize");
            }
            other => panic!("unknown op {other:?}"),
        }
    }
}

fn load_cmd(journal_dir: &str, out: &str) {
    let result = match resume::load(journal_dir) {
        Ok(state) => {
            let mut done: Vec<&String> = state.done.iter().collect();
            done.sort();
            json!({
                "ok": true,
                "describe": resume::describe(&state, journal_dir),
                "admitted": state.admitted.iter().map(|r| Value::Object(r.clone())).collect::<Vec<_>>(),
                "done": done,
                "pending": state.pending().into_iter().map(|r| Value::Object(r.clone())).collect::<Vec<_>>(),
            })
        }
        Err(error) => json!({"ok": false, "error": error}),
    };
    fs::write(out, pretty_unicode(&result) + "\n").expect("write load output");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| -> String {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    match args.get(1).map(String::as_str) {
        Some("write") => write(&arg("--spec"), &arg("--root")),
        Some("load") => {
            let out = arg("--out");
            let dir = Path::new(&out).parent().unwrap_or(Path::new("."));
            install_log(&dir.join("load_log.txt"));
            load_cmd(&arg("--dir"), &out);
        }
        _ => panic!("usage: report_driver write|load ..."),
    }
}
