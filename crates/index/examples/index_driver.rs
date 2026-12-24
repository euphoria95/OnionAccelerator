//! The Rust side of the database section of parity/rules_parity.sh. Answers a list of
//! requests against an index file, and prints the same JSON as index_driver.py.
//!
//!   index_driver <index.db> <requests.json>
//!
//! Each request is {"op": ..., "args": {...}}. The ops are search, plain, top, diff, export
//! and export_file. An export_file request writes its file relative to the working directory,
//! so the parity script runs each side in a directory of its own.

use index::diff;
use index::export;
use index::query::{self, EntryRow, HitRow, TopHit};
use index::Index;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

fn entry_json(e: &EntryRow) -> Value {
    json!({
        "id": e.id, "host": e.host, "path": e.path, "size": e.size, "kind": e.kind,
        "source": e.source, "url": e.url, "first_run": e.first_run, "last_run": e.last_run,
        "label": e.label, "group": e.group, "victim": e.victim,
    })
}

fn hit_json(h: &HitRow) -> Value {
    json!({"rule": h.rule, "score": h.score, "reason": h.reason, "span": [h.span.0, h.span.1]})
}

fn top_json(t: &TopHit) -> Value {
    let mut v = entry_json(&t.entry);
    v["score"] = json!(t.score);
    v["hits"] = Value::Array(t.hits.iter().map(hit_json).collect());
    v
}

fn change_json(c: &diff::Change) -> Value {
    json!({"path": c.path, "name": c.name, "kind": c.kind, "source": c.source, "size": c.size})
}

fn diff_json(r: &diff::DiffResult) -> Value {
    json!({
        "host": r.host, "since_job": r.since_job, "until_job": r.until_job,
        "added": r.added.iter().map(change_json).collect::<Vec<_>>(),
        "removed": r.removed.iter().map(change_json).collect::<Vec<_>>(),
        "resized": r.resized.iter().map(|z| json!({
            "path": z.path, "name": z.name, "kind": z.kind, "source": z.source,
            "old_size": z.old_size, "size": z.size})).collect::<Vec<_>>(),
        "unknown": r.unknown.iter().map(change_json).collect::<Vec<_>>(),
        "warnings": r.warnings,
    })
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn run_one(ix: &Index, request: &Value) -> Value {
    let op = request["op"].as_str().unwrap_or("");
    let args = &request["args"];
    let host = str_arg(args, "host");
    match op {
        "search" => {
            let pattern = str_arg(args, "pattern").unwrap_or("");
            let limit = args["limit"].as_i64().unwrap_or(1000);
            let raw = args["raw"].as_bool().unwrap_or(false);
            match query::search(ix, pattern, limit, host, raw) {
                Ok(rows) => Value::Array(rows.iter().map(entry_json).collect()),
                Err(e) => json!({"error": e.to_string()}),
            }
        }
        "plain" => {
            let text = str_arg(args, "text").unwrap_or("");
            json!(query::plain_query(text))
        }
        "top" => {
            let min_score = args["min_score"].as_i64().unwrap_or(1);
            let limit = args["limit"].as_i64().unwrap_or(100);
            match query::top_hits(ix, min_score, limit, host) {
                Ok(rows) => Value::Array(rows.iter().map(top_json).collect()),
                Err(e) => json!({"error": e.to_string()}),
            }
        }
        "diff" => match diff::diff(
            ix,
            str_arg(args, "host").unwrap_or(""),
            str_arg(args, "since"),
            str_arg(args, "until"),
        ) {
            Ok(r) => diff_json(&r),
            Err(e) => json!({"error": e.to_string()}),
        },
        "export" => {
            let fmt = str_arg(args, "format").unwrap_or("");
            let min_score = args["min_score"].as_i64().unwrap_or(1);
            let mut buf = Vec::new();
            match export::export_hits(ix, fmt, &mut buf, min_score, host) {
                Ok(count) => json!({"count": count, "text": String::from_utf8_lossy(&buf)}),
                Err(e) => json!({"error": e.to_string()}),
            }
        }
        "export_file" => {
            let fmt = str_arg(args, "format").unwrap_or("");
            let path = str_arg(args, "path").unwrap_or("");
            let min_score = args["min_score"].as_i64().unwrap_or(1);
            let force = args["force"].as_bool().unwrap_or(false);
            match export::export_to_path(ix, fmt, path, min_score, host, force) {
                Ok(count) => {
                    let meta = std::fs::metadata(path).expect("the export wrote the file");
                    let text = std::fs::read_to_string(path).expect("the export is UTF-8");
                    json!({"count": count, "mode": meta.permissions().mode() & 0o777, "text": text})
                }
                Err(e) => json!({"error": e.to_string()}),
            }
        }
        other => json!({"error": format!("no such op {other}")}),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (db, requests) = match (args.get(1), args.get(2)) {
        (Some(d), Some(r)) => (d.as_str(), r.as_str()),
        _ => {
            eprintln!("usage: index_driver <index.db> <requests.json>");
            std::process::exit(2);
        }
    };
    let ix = Index::open(Some(db)).expect("the index opens");
    let text = std::fs::read_to_string(requests).expect("reading the requests");
    let list: Vec<Value> = serde_json::from_str(&text).expect("requests are a JSON array");
    let out: Vec<Value> = list.iter().map(|r| run_one(&ix, r)).collect();
    println!(
        "{}",
        serde_json::to_string(&out).expect("results serialise")
    );
}
