//! A test index built row by row, the way the ingester leaves it. The FTS triggers in the
//! schema keep the path index current, so inserting into `entries` is enough for search.

#![allow(dead_code)]

use index::Index;
use rusqlite::params;
use tempfile::TempDir;

pub struct Fixture {
    /// Keeps the directory alive for the index's life.
    pub dir: TempDir,
    pub ix: Index,
}

pub fn open() -> Fixture {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("index.db");
    let ix = Index::open(Some(path.to_str().expect("utf-8 path"))).expect("the index opens");
    Fixture { dir, ix }
}

/// A run, as the ingester records one: `mode` is also its source.
pub fn run(ix: &Index, job_id: &str, mode: &str) -> i64 {
    ix.conn
        .execute(
            "INSERT INTO runs(job_id, mode, source) VALUES (?1, ?2, ?2)",
            params![job_id, mode],
        )
        .expect("insert run");
    ix.conn.last_insert_rowid()
}

/// A run that ended, with the reason it gave.
pub fn finish(ix: &Index, run_id: i64, finished_at: &str, stopped_because: &str) {
    ix.conn
        .execute(
            "UPDATE runs SET finished_at = ?2, stopped_because = ?3 WHERE id = ?1",
            params![run_id, finished_at, stopped_because],
        )
        .expect("finish run");
}

pub fn target(
    ix: &Index,
    host: &str,
    label: Option<&str>,
    grp: Option<&str>,
    victim: Option<&str>,
) -> i64 {
    ix.conn
        .execute(
            "INSERT INTO targets(host, label, grp, victim) VALUES (?1, ?2, ?3, ?4)",
            params![host, label, grp, victim],
        )
        .expect("insert target");
    ix.conn.last_insert_rowid()
}

pub fn run_target(ix: &Index, run_id: i64, target_id: i64) {
    ix.conn
        .execute(
            "INSERT OR IGNORE INTO run_targets(run_id, target_id) VALUES (?1, ?2)",
            params![run_id, target_id],
        )
        .expect("insert run_target");
}

/// An entry seen first and last in the given runs. `name` is the path's last segment.
pub fn entry(
    ix: &Index,
    target_id: i64,
    path: &str,
    size: Option<i64>,
    first_run: i64,
    last_run: i64,
) -> i64 {
    let name = path.rsplit('/').next().unwrap_or(path);
    ix.conn
        .execute(
            "INSERT INTO entries(target_id, path, name, size, kind, source, fetch_url, first_run, \
             last_run) VALUES (?1, ?2, ?3, ?4, 'file', 'crawl', NULL, ?5, ?6)",
            params![target_id, path, name, size, first_run, last_run],
        )
        .expect("insert entry");
    ix.conn.last_insert_rowid()
}

/// What the entry looked like in one run.
pub fn version(ix: &Index, entry_id: i64, run_id: i64, size: Option<i64>, last_run: i64) {
    ix.conn
        .execute(
            "INSERT INTO entry_versions(entry_id, run_id, size, last_run) VALUES (?1, ?2, ?3, ?4)",
            params![entry_id, run_id, size, last_run],
        )
        .expect("insert entry_version");
}

pub fn hit(
    ix: &Index,
    entry_id: i64,
    rule: &str,
    score: i64,
    reason: &str,
    span: Option<(i64, i64)>,
) {
    let (a, b) = match span {
        Some((a, b)) => (Some(a), Some(b)),
        None => (None, None),
    };
    ix.conn
        .execute(
            "INSERT INTO hits(entry_id, rule, score, reason, span_start, span_end) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6)",
            params![entry_id, rule, score, reason, a, b],
        )
        .expect("insert hit");
}

pub const HOST_A: &str = "alpha.test";
pub const HOST_B: &str = "bravo.test";

/// The target's row id for `host`, made if it is new.
pub fn target_for(ix: &Index, host: &str) -> i64 {
    ix.conn
        .execute(
            "INSERT OR IGNORE INTO targets(host) VALUES (?1)",
            params![host],
        )
        .expect("insert target");
    ix.conn
        .query_row(
            "SELECT id FROM targets WHERE host = ?1",
            params![host],
            |r| r.get(0),
        )
        .expect("the target exists")
}

/// One sighting of one path by one run, the way the ingester's upsert records it.
///
/// Eight arguments because they are the ingester's own record fields; a struct would only
/// rename them.
#[allow(clippy::too_many_arguments)]
///
/// A version is extended while the size holds and the previous run covered the target;
/// otherwise a new version starts. An entry already seen by this run is left alone.
pub fn sight(
    ix: &Index,
    tid: i64,
    run_id: i64,
    path: &str,
    name: &str,
    size: Option<i64>,
    kind: &str,
    source: &str,
) {
    let prev: Option<i64> = ix
        .conn
        .query_row(
            "SELECT MAX(run_id) FROM run_targets WHERE target_id = ?1 AND run_id < ?2",
            params![tid, run_id],
            |r| r.get(0),
        )
        .expect("previous run");
    let existing: Option<(i64, i64, i64)> = ix
        .conn
        .query_row(
            "SELECT id, first_run, last_run FROM entries WHERE target_id = ?1 AND path = ?2",
            params![tid, path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((eid, _first, last)) = existing else {
        ix.conn
            .execute(
                "INSERT INTO entries(target_id, path, name, size, kind, source, fetch_url, first_run, \
                 last_run) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?7)",
                params![tid, path, name, size, kind, source, run_id],
            )
            .expect("insert entry");
        let eid = ix.conn.last_insert_rowid();
        version(ix, eid, run_id, size, run_id);
        return;
    };
    let seen: bool = ix
        .conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM entry_versions WHERE entry_id = ?1 AND run_id <= ?2 \
             AND last_run >= ?2)",
            params![eid, run_id],
            |r| r.get(0),
        )
        .expect("seen check");
    if seen {
        return;
    }
    if run_id >= last {
        ix.conn
            .execute(
                "UPDATE entries SET first_run = MIN(first_run, ?2), last_run = ?2, size = ?3, \
                 name = ?4, kind = ?5, source = ?6 WHERE id = ?1",
                params![eid, run_id, size, name, kind, source],
            )
            .expect("update entry");
    } else {
        ix.conn
            .execute(
                "UPDATE entries SET first_run = MIN(first_run, ?2) WHERE id = ?1",
                params![eid, run_id],
            )
            .expect("update entry");
    }
    let extended = match prev {
        Some(p) => ix
            .conn
            .execute(
                "UPDATE entry_versions SET last_run = ?2 WHERE entry_id = ?1 AND last_run = ?3 \
                     AND size IS ?4",
                params![eid, run_id, p, size],
            )
            .expect("extend version")
            > 0,
        None => false,
    };
    if !extended {
        version(ix, eid, run_id, size, run_id);
    }
}

/// A crawl run that listed `dirs` (and the parent of every file) and saw `files`, ending with
/// `stopped` as its stop reason. Returns the run's row id.
pub fn crawl_run(
    ix: &Index,
    job_id: &str,
    host: &str,
    files: &[(&str, i64)],
    dirs: &[&str],
    stopped: &str,
) -> i64 {
    let r = run(ix, job_id, "crawl");
    finish(ix, r, "2026-11-10T00:00:00Z", stopped);
    let tid = target_for(ix, host);
    run_target(ix, r, tid);
    let mut listed: std::collections::BTreeSet<String> = dirs
        .iter()
        .map(|d| {
            let t = d.trim_end_matches('/');
            if t.is_empty() {
                "/".to_string()
            } else {
                t.to_string()
            }
        })
        .collect();
    for (path, _) in files {
        let parent = match path.rfind('/') {
            Some(i) if i > 0 => path[..i].to_string(),
            _ => "/".to_string(),
        };
        listed.insert(parent);
    }
    for d in &listed {
        let name = match d.rsplit('/').next() {
            Some(n) if !n.is_empty() => n,
            _ => "/",
        };
        sight(ix, tid, r, d, name, None, "dir", "crawl");
    }
    for (path, size) in files {
        let name = path.rsplit('/').next().unwrap_or(path);
        sight(ix, tid, r, path, name, Some(*size), "file", "crawl");
    }
    r
}

/// A tree run: one archive walked, its root and its members recorded as the tree mode does.
pub fn tree_run(
    ix: &Index,
    job_id: &str,
    host: &str,
    archive: &str,
    members: &[(&str, i64)],
) -> i64 {
    let r = run(ix, job_id, "tree");
    let tid = target_for(ix, host);
    run_target(ix, r, tid);
    let root = format!("{archive}!");
    let base = archive.rsplit('/').next().unwrap_or(archive);
    sight(ix, tid, r, &root, base, None, "dir", "tree");
    for (member, size) in members {
        let path = format!("{root}/{member}");
        let name = member.rsplit('/').next().unwrap_or(member);
        sight(ix, tid, r, &path, name, Some(*size), "file", "tree");
    }
    r
}
