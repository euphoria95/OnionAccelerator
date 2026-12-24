//! Synthetic crawl output and stream events for the index tests: tests/indexfixtures.py.
//!
//! Every record has the shape crawler/report.py writes, so an ingester that passes against
//! these reads a real crawl directory. Every host, organisation and path is synthetic: `*.test`
//! names and short labels that are not valid addresses.

#![allow(dead_code)] // each test binary uses its own subset

use index::Index;
use rusqlite::types::ValueRef;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const HOST_A: &str = "alpha.test";
pub const HOST_B: &str = "bravo.test";
pub const DEFAULT_MTIME: &str = "2025-01-02 03:04";

/// One listed file: path, size (None = unknown), mtime text.
#[derive(Clone, Debug)]
pub struct F {
    pub path: String,
    pub size: Option<i64>,
    pub mtime: String,
}

pub fn f(path: &str, size: Option<i64>) -> F {
    F {
        path: path.into(),
        size,
        mtime: DEFAULT_MTIME.into(),
    }
}

pub fn fm(path: &str, size: Option<i64>, mtime: &str) -> F {
    F {
        path: path.into(),
        size,
        mtime: mtime.into(),
    }
}

/// `discovered_at` for the n-th second after 2026-11-10T00:00:00Z.
pub fn stamp(n: i64) -> String {
    format!(
        "2026-11-{:02}T{:02}:{:02}:{:02}Z",
        10 + n / 86400,
        (n / 3600) % 24,
        (n / 60) % 60,
        n % 60
    )
}

pub fn file_record(host: &str, path: &str, size: Option<i64>) -> Value {
    file_record_at(host, path, size, DEFAULT_MTIME, 0, None)
}

/// A file record with every field the crawler writes; `download_url` is what fetch uses.
pub fn file_record_at(
    host: &str,
    path: &str,
    size: Option<i64>,
    mtime: &str,
    at: i64,
    download_url: Option<&str>,
) -> Value {
    json!({
        "url": format!("http://{host}{path}"),
        "host": host,
        "path": path,
        "name": path.rsplit('/').next().unwrap_or(""),
        "size_bytes": size,
        "mtime_text": mtime,
        "download_url": download_url,
        "depth": 1,
        "parent": null,
        "http_status": null,
        "content_type": null,
        "endpoint": "127.0.0.1:5000",
        "discovered_at": stamp(at),
    })
}

pub fn dir_record(host: &str, path: &str, at: i64) -> Value {
    let url = format!("http://{host}{}/", path.trim_end_matches('/'));
    json!({
        "url": url,
        "final_url": url,
        "status": 200,
        "endpoint": "127.0.0.1:5000",
        "bytes": 1234,
        "depth": 0,
        "parent": null,
        "attempts": 1,
        "n_dirs": 0,
        "n_files": 0,
        "is_index": true,
        "confidence": 0.9,
        "profile": "apache",
        "server": "test",
        "title": format!("Index of {path}"),
        "discovered_at": stamp(at),
    })
}

/// A crawl output directory: `dirs.jsonl`, `listing.jsonl`, `stats.json`. Every directory a
/// file sits in is listed too, as a real crawl would have.
pub fn write_crawl_dir(
    root: &Path,
    job_id: &str,
    host: &str,
    files: &[F],
    extra_files: &[Value],
    stopped_because: &str,
    at: i64,
) -> PathBuf {
    let out = root.join(job_id);
    fs::create_dir_all(&out).unwrap();
    let mut listed: Vec<String> = vec!["/".to_string()];
    for file in files {
        let parent = match file.path.rsplit_once('/') {
            Some(("", _)) | None => "/".to_string(),
            Some((p, _)) => p.to_string(),
        };
        listed.push(parent);
    }
    listed.sort();
    listed.dedup();
    let mut dirs = String::new();
    for (i, d) in listed.iter().enumerate() {
        dirs += &format!("{}\n", dir_record(host, d, at + i as i64));
    }
    fs::write(out.join("dirs.jsonl"), dirs).unwrap();
    let mut listing = String::new();
    for (i, file) in files.iter().enumerate() {
        let rec = file_record_at(
            host,
            &file.path,
            file.size,
            &file.mtime,
            at + 100 + i as i64,
            None,
        );
        listing += &format!("{rec}\n");
    }
    for rec in extra_files {
        listing += &format!("{rec}\n");
    }
    fs::write(out.join("listing.jsonl"), listing).unwrap();
    let stats = json!({
        "job_id": job_id,
        "stopped_because": stopped_because,
        "totals": {"directories": listed.len(), "files": files.len()},
    });
    fs::write(out.join("stats.json"), stats.to_string()).unwrap();
    out
}

/// rvtree `-f ndjson` records: (path, size) or (path, size, kind).
pub fn tree_entries(members: &[(&str, Option<i64>, &str)]) -> Vec<Value> {
    members
        .iter()
        .map(|(path, size, kind)| {
            json!({"path": path, "size": size, "kind": kind, "mtime": 1700000000.0})
        })
        .collect()
}

pub fn write_ndjson(path: &Path, records: &[Value]) -> PathBuf {
    let mut file = fs::File::create(path).unwrap();
    for rec in records {
        writeln!(file, "{rec}").unwrap();
    }
    path.to_path_buf()
}

/// The (kind, data) pairs a live run would have published for a crawl directory: dirs first,
/// then files, then the stop, as a crawl produces them.
pub fn crawl_events(job_dir: &Path) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    for (name, kind) in [("dirs.jsonl", "crawl.dir"), ("listing.jsonl", "crawl.file")] {
        let text = fs::read_to_string(job_dir.join(name)).unwrap();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            events.push((kind.to_string(), serde_json::from_str(line).unwrap()));
        }
    }
    let stats: Value =
        serde_json::from_str(&fs::read_to_string(job_dir.join("stats.json")).unwrap()).unwrap();
    events.push((
        "run.stop".to_string(),
        json!({"mode": "crawl", "stopped_because": stats["stopped_because"], "totals": stats["totals"]}),
    ));
    events
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(r) => json!(r),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => json!(format!("{b:?}")),
    }
}

/// Every row of `sql`, as JSON arrays.
pub fn rows(ix: &Index, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = ix.conn.prepare(sql).unwrap();
    let n = stmt.column_count();
    stmt.query_map([], |r| {
        Ok((0..n)
            .map(|i| cell(r.get_ref(i).unwrap()))
            .collect::<Vec<_>>())
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

/// Rows of `sql` with one parameter.
pub fn rows_with(ix: &Index, sql: &str, param: &str) -> Vec<Vec<Value>> {
    let mut stmt = ix.conn.prepare(sql).unwrap();
    let n = stmt.column_count();
    stmt.query_map([param], |r| {
        Ok((0..n)
            .map(|i| cell(r.get_ref(i).unwrap()))
            .collect::<Vec<_>>())
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

/// Every table as sorted rows, with surrogate ids replaced by natural keys. Two indexes are
/// "row-for-row equal" when this is equal: ids are an accident of insertion order.
pub fn dump(ix: &Index) -> BTreeMap<&'static str, Vec<String>> {
    let mut out: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let put = |out: &mut BTreeMap<&'static str, Vec<String>>, table: &'static str, sql: &str| {
        let mut lines: Vec<String> = rows(ix, sql)
            .iter()
            .map(|r| Value::Array(r.clone()).to_string())
            .collect();
        lines.sort();
        out.insert(table, lines);
    };
    put(
        &mut out,
        "runs",
        "SELECT job_id, mode, source, started_at, finished_at, stopped_because FROM runs",
    );
    put(
        &mut out,
        "targets",
        "SELECT host, label, grp, victim FROM targets",
    );
    put(
        &mut out,
        "run_targets",
        "SELECT r.job_id, t.host FROM run_targets rt JOIN runs r ON r.id=rt.run_id JOIN targets t ON t.id=rt.target_id",
    );
    put(
        &mut out,
        "entries",
        "SELECT t.host, e.path, e.name, e.size, e.mtime_text, e.kind, e.source, e.fetch_url, \
         fr.job_id, lr.job_id FROM entries e JOIN targets t ON t.id=e.target_id \
         JOIN runs fr ON fr.id=e.first_run JOIN runs lr ON lr.id=e.last_run",
    );
    put(
        &mut out,
        "entry_versions",
        "SELECT t.host, e.path, r.job_id, v.size, lr.job_id FROM entry_versions v \
         JOIN entries e ON e.id=v.entry_id JOIN targets t ON t.id=e.target_id \
         JOIN runs r ON r.id=v.run_id JOIN runs lr ON lr.id=v.last_run",
    );
    put(
        &mut out,
        "hits",
        "SELECT t.host, e.path, h.rule, h.score, h.reason, h.span_start, h.span_end FROM hits h \
         JOIN entries e ON e.id=h.entry_id JOIN targets t ON t.id=e.target_id",
    );
    put(
        &mut out,
        "downloads",
        "SELECT t.host, e.path, d.url, d.sha256, d.size, d.etag, d.last_modified, d.job_id, \
         d.custody_json FROM downloads d LEFT JOIN entries e ON e.id=d.entry_id \
         LEFT JOIN targets t ON t.id=e.target_id",
    );
    out
}

/// Turn a `serde_json` object into the map the ingester takes.
pub fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}
