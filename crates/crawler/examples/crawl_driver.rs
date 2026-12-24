//! The crawl engine behind JSON lines, for `parity/engine_shim/rust_crawler.py`: what
//! lets the reference's own crawl tests (tests/test_crawl_local.py, test_detect.py,
//! test_stream_crawl.py, test_socks_transport.py) run against the port.
//!
//!     crawl_driver < REQUEST.json
//!
//! One request per process, one JSON line:
//!
//!     {"op": "crawl",  "config": {...}, "endpoints": [...], "user_agents": [...],
//!      "direct": bool, "sink": bool}                      -> crawler::crawl::crawl
//!     {"op": "detect", "config": {...}, "endpoints": [...], "user_agents": [...],
//!      "direct": bool}                                    -> crawler::crawl::detect_targets
//!     {"op": "resume", "job_dir": "..."}                  -> crawler::resume::load
//!
//! With "sink": true, every record the crawl writes comes back first as `{"event": KIND,
//! "data": RECORD}`, and the crawl waits for `{"ack": true}` (or `{"ack": false, "error":
//! TEXT}`, which the crawl logs and carries on from) before it continues, so a consumer sees
//! the disk as it is at that moment. The last line is `{"result": ...}`, or `{"error": TEXT,
//! "kind": "value" | "file"}` where the reference would have raised ValueError or
//! FileNotFoundError.

use crawler::config::CrawlConfig;
use crawler::crawl::{crawl, detect_targets, RunOptions};
use crawler::job::Sink;
use crawler::listing::detect::Finding;
use crawler::listing::ListingEngine;
use crawler::resume;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Stdin, Write};
use std::sync::{Arc, Mutex};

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

type Failure = (&'static str, String);

fn send(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// One line from the parent. Empty input is the parent going away, which is an error here.
fn receive(input: &mut BufReader<Stdin>) -> Result<Value, String> {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => Err("the parent closed the driver's input".into()),
        Ok(_) => serde_json::from_str(&line).map_err(|e| format!("bad line from the parent: {e}")),
    }
}

fn text(v: &Value, key: &str) -> Result<String, String> {
    v[key]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{key}: a string is needed"))
}

fn text_or_none(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::to_string)
}

fn number(v: &Value, key: &str) -> Result<f64, String> {
    v[key]
        .as_f64()
        .ok_or_else(|| format!("{key}: a number is needed"))
}

fn count(v: &Value, key: &str) -> Result<usize, String> {
    v[key]
        .as_u64()
        .map(|n| n as usize)
        .ok_or_else(|| format!("{key}: an integer is needed"))
}

fn optional_count(v: &Value, key: &str) -> Result<Option<usize>, String> {
    if v[key].is_null() {
        Ok(None)
    } else {
        count(v, key).map(Some)
    }
}

fn strings(v: &Value, key: &str) -> Result<Vec<String>, String> {
    match v[key].as_array() {
        None if v[key].is_null() => Ok(Vec::new()),
        None => Err(format!("{key}: a list is needed")),
        Some(items) => items
            .iter()
            .map(|s| {
                s.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{key}: strings"))
            })
            .collect(),
    }
}

/// The config as the reference's CrawlConfig fields, read back from its JSON form.
fn config(c: &Value) -> Result<CrawlConfig, String> {
    let include = CrawlConfig::compile_filter(text_or_none(c, "include").as_deref())?;
    let exclude = CrawlConfig::compile_filter(text_or_none(c, "exclude").as_deref())?;
    let mut cfg = CrawlConfig::new(strings(c, "seeds")?);
    cfg.max_depth = optional_count(c, "max_depth")?;
    cfg.order = text(c, "order")?;
    cfg.workers = optional_count(c, "workers")?;
    cfg.circuits_per_endpoint = count(c, "circuits_per_endpoint")?;
    cfg.per_host = count(c, "per_host")?;
    cfg.retries = count(c, "retries")?;
    cfg.max_pages = optional_count(c, "max_pages")?;
    cfg.time_budget = if c["time_budget"].is_null() {
        None
    } else {
        Some(number(c, "time_budget")?)
    };
    cfg.max_page_bytes = count(c, "max_page_bytes")?;
    cfg.connect_timeout = number(c, "connect_timeout")?;
    cfg.read_timeout = number(c, "read_timeout")?;
    cfg.total_timeout = number(c, "total_timeout")?;
    cfg.allow_offsite = c["allow_offsite"].as_bool().unwrap_or(false);
    cfg.include = include;
    cfg.exclude = exclude;
    cfg.switch_after = optional_count(c, "switch_after")?;
    cfg.download = c["download"].as_bool().unwrap_or(false);
    cfg.resume = text_or_none(c, "resume");
    cfg.profile = text_or_none(c, "profile");
    cfg.templates = strings(c, "templates")?;
    cfg.stream_bodies = c["stream_bodies"].as_bool().unwrap_or(false);
    cfg.stream_body_bytes = count(c, "stream_body_bytes")?;
    cfg.out_dir = text(c, "out_dir")?;
    cfg.job_id = text(c, "job_id")?;
    Ok(cfg)
}

fn options(req: &Value, sink: Option<Sink>) -> Result<RunOptions, String> {
    Ok(RunOptions {
        endpoints: strings(req, "endpoints")?,
        user_agents: strings(req, "user_agents")?,
        direct: req["direct"].as_bool().unwrap_or(false),
        sink,
        // The driver never interrupts a crawl: SIGINT is exercised by the CLI cases.
        interrupts: None,
    })
}

/// The sink a crawl writes through: one event at a time, each acknowledged by the parent.
fn sink_over(input: Arc<Mutex<BufReader<Stdin>>>) -> Sink {
    Arc::new(move |kind: &str, data: &Value| {
        let mut input = input.lock().unwrap_or_else(|p| p.into_inner());
        send(&json!({"event": kind, "data": data}));
        let ack = receive(&mut input)?;
        if ack["ack"].as_bool() == Some(true) {
            Ok(())
        } else {
            Err(ack["error"]
                .as_str()
                .unwrap_or("the consumer refused the record")
                .to_string())
        }
    })
}

fn run_crawl(req: &Value, input: Arc<Mutex<BufReader<Stdin>>>) -> Result<Value, Failure> {
    let cfg = config(&req["config"]).map_err(|e| ("value", e))?;
    let sink = req["sink"]
        .as_bool()
        .unwrap_or(false)
        .then(|| sink_over(input));
    let opts = options(req, sink).map_err(|e| ("value", e))?;
    let (stats, file_urls) = crawl(&cfg, &opts).map_err(|e| (kind_of(&e), e))?;
    Ok(json!({"stats": stats, "file_urls": file_urls}))
}

fn run_detect(req: &Value) -> Result<Value, Failure> {
    let cfg = config(&req["config"]).map_err(|e| ("value", e))?;
    let engine = ListingEngine::build(cfg.profile.as_deref(), &cfg.templates, cfg.allow_offsite)
        .map_err(|e| ("value", e))?;
    let opts = options(req, None).map_err(|e| ("value", e))?;
    let results = detect_targets(&engine, &cfg, &opts).map_err(|e| (kind_of(&e), e))?;
    Ok(Value::Array(
        results
            .iter()
            .map(|(seed, findings)| {
                json!({"seed": seed,
                       "findings": findings.iter().map(finding).collect::<Vec<_>>()})
            })
            .collect(),
    ))
}

fn finding(f: &Finding) -> Value {
    json!({"profile": f.profile.name, "score": f.score, "entries": f.entries,
           "directories": f.directories, "files": f.files, "sample": f.sample,
           "probed": f.probed, "error": f.error, "is_index": f.is_index,
           "usable": f.usable()})
}

fn run_resume(req: &Value) -> Result<Value, Failure> {
    let dir = text(req, "job_dir").map_err(|e| ("value", e))?;
    let state = resume::load(&dir).map_err(|e| ("file", e))?;
    let admitted: Vec<Value> = state
        .admitted
        .iter()
        .map(|m| Value::Object(m.clone()))
        .collect();
    let pending: Vec<Value> = state
        .pending()
        .into_iter()
        .map(|m| Value::Object(m.clone()))
        .collect();
    let mut done: Vec<&String> = state.done.iter().collect();
    done.sort();
    let mut out = Map::new();
    out.insert("admitted".into(), Value::Array(admitted));
    out.insert("done".into(), json!(done));
    out.insert("pending".into(), Value::Array(pending));
    Ok(Value::Object(out))
}

/// A refused crawl is a FileNotFoundError when it is about a missing journal, else a ValueError.
fn kind_of(error: &str) -> &'static str {
    if error.contains("frontier journal") {
        "file"
    } else {
        "value"
    }
}

fn main() {
    let _ = log::set_logger(&Stderr).map(|()| log::set_max_level(log::LevelFilter::Info));
    let input = Arc::new(Mutex::new(BufReader::new(std::io::stdin())));
    let request = {
        let mut guard = input.lock().unwrap_or_else(|p| p.into_inner());
        receive(&mut guard)
    };
    let request = match request {
        Ok(r) => r,
        Err(e) => {
            send(&json!({"error": e, "kind": "value"}));
            return;
        }
    };
    let outcome = match request["op"].as_str() {
        Some("crawl") => run_crawl(&request, input.clone()),
        Some("detect") => run_detect(&request),
        Some("resume") => run_resume(&request),
        other => Err(("value", format!("crawl_driver: no such op {other:?}"))),
    };
    match outcome {
        Ok(result) => send(&json!({"result": result})),
        Err((kind, error)) => send(&json!({"error": error, "kind": kind})),
    }
}
