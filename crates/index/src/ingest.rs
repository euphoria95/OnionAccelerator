//! Records and events -> rows. One ingester for the offline and the live path: index/ingest.py.
//!
//! The stream's contract is that an event's `data` is byte-for-byte the record the run wrote
//! to disk, so a crawl directory read back is the same sequence of (kind, data) a consumer
//! would have seen. [`Ingester::apply`] is the only door in; [`ingest_dir`] and
//! [`ingest_ndjson`] are two readers feeding it, and `live` is a third.
//!
//! Idempotent by construction, including for an old run ingested again after a newer one has
//! moved every entry's last_run forward. "Was this entry already seen in run N?" is answered
//! by the presence segments in entry_versions, not by last_run.
//!
//! Hostile input is the normal case. A record that is not an object, has the wrong types, a
//! path with a NUL or over MAX_PATH characters, or a negative size is *skipped and counted*,
//! never raised: one bad line must not cost the other million. A negative size is not a size,
//! so it becomes unknown rather than discarding the entry.

use crate::rules::RuleSet;
use crate::store::{abspath, Index};
use pycompat::{unquote, urlsplit};
use rusqlite::{params, Connection, OptionalExtension, Params, Row};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Longest path an entry may have, in characters.
pub const MAX_PATH: usize = 4096;
/// Longest JSONL line taken, in bytes, newline included. Longer ones are records that are not.
pub const MAX_LINE: usize = 1 << 20;
/// Custody records are named `<file>.oa.json`, beside the download they describe.
pub const CUSTODY_SUFFIX: &str = ".oa.json";
/// Writes per commit when nothing else says: a million rows is then two hundred commits.
pub const DEFAULT_BATCH: usize = 5000;

/// What one ingest did. `entries_new` is what the index did not have before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub job_id: Option<String>,
    /// New to the index.
    pub entries_new: i64,
    /// Already in the index: a re-ingest, or a repeat in one run.
    pub entries_seen: i64,
    /// Records that were not usable.
    pub skipped: i64,
    pub hits: i64,
    pub custody: i64,
}

/// What stops an ingest. A missing or non-directory path and a file that is not usable are
/// the reference's FileNotFoundError, NotADirectoryError and ValueError; an OS error reading
/// the input and a database error are the ones it lets escape.
#[derive(Debug)]
pub enum IngestError {
    NotFound(String),
    NotADirectory(String),
    Invalid(String),
    Io(io::Error),
    Db(rusqlite::Error),
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IngestError::NotFound(p) => write!(f, "{p} does not exist"),
            IngestError::NotADirectory(p) => {
                write!(f, "{p} is not a directory; tree output needs --archive-url")
            }
            IngestError::Invalid(m) => f.write_str(m),
            IngestError::Io(e) => write!(f, "{}", pycompat::py_os_error(e)),
            IngestError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for IngestError {}

impl From<io::Error> for IngestError {
    fn from(e: io::Error) -> IngestError {
        if e.kind() == io::ErrorKind::NotFound {
            return IngestError::NotFound(e.to_string());
        }
        IngestError::Io(e)
    }
}

impl From<rusqlite::Error> for IngestError {
    fn from(e: rusqlite::Error) -> IngestError {
        IngestError::Db(e)
    }
}

/// Why one record was not taken: a ValueError in the reference, which is skipped and counted,
/// or a database error, which stops the ingest.
enum Step {
    Invalid,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for Step {
    fn from(e: rusqlite::Error) -> Step {
        Step::Db(e)
    }
}

/// The archive a tree walk is inside, as the ndjson's entries name it.
#[derive(Clone)]
struct Container {
    url: String,
    host: String,
    /// The archive's path in the index: its URL path, its query, and a '!'.
    path: String,
}

/// One run as this ingester knows it: its row, the times it has been seen with, and the
/// archive it is walking, if it is a tree walk.
struct Run {
    row: i64,
    first: Option<String>,
    last: Option<String>,
    stopped: Option<String>,
    container: Option<Container>,
}

/// Records and events, written as rows. Holds the state a run needs between records; `flush`
/// writes it out and commits.
pub struct Ingester<'a> {
    ix: &'a Index,
    /// None only for the custody-only ingester `fetch` uses, which never scores a path.
    rules: Option<&'a RuleSet>,
    batch: usize,
    pub summary: Summary,
    runs: HashMap<String, Run>,
    targets: HashMap<String, i64>,
    /// (run row, target id) -> the target's last run before this one, memoised.
    covered: HashMap<(i64, i64), Option<i64>>,
    pending: usize,
}

impl<'a> Ingester<'a> {
    pub fn new(ix: &'a Index, rules: &'a RuleSet) -> Ingester<'a> {
        Ingester::with_rules(ix, Some(rules))
    }

    /// An ingester for custody records alone: nothing it is given is scored.
    pub fn custody_only(ix: &'a Index) -> Ingester<'a> {
        Ingester::with_rules(ix, None)
    }

    fn with_rules(ix: &'a Index, rules: Option<&'a RuleSet>) -> Ingester<'a> {
        Ingester {
            ix,
            rules,
            batch: DEFAULT_BATCH,
            summary: Summary::default(),
            runs: HashMap::new(),
            targets: HashMap::new(),
            covered: HashMap::new(),
            pending: 0,
        }
    }

    /// Commit every this many writes. Only the tests change it.
    pub fn with_batch(mut self, batch: usize) -> Ingester<'a> {
        self.batch = batch.max(1);
        self
    }

    /// Take one event. `Ok(false)` if it was not something the index records, or was not
    /// usable; `Err` only for a database error, which is the index's own failure.
    pub fn apply(&mut self, job_id: &str, kind: &str, data: &Value) -> rusqlite::Result<bool> {
        let Value::Object(rec) = data else {
            return Ok(false);
        };
        if job_id.is_empty() {
            return Ok(false);
        }
        self.ix.begin()?;
        let outcome = match kind {
            "crawl.dir" | "crawl.file" => self.crawl_record(job_id, kind, rec),
            "tree.open" | "tree.entry" | "tree.done" => self.tree_event(job_id, kind, rec),
            "run.start" => self.run_start(job_id, rec),
            "run.stop" => self.run_stop(job_id, rec),
            "download.done" => self.custody(rec),
            _ => return Ok(false),
        };
        match outcome {
            Ok(taken) => Ok(taken),
            Err(Step::Invalid) => Ok(false),
            Err(Step::Db(e)) => Err(e),
        }
    }

    // -------------------------------------------------------------- runs and targets

    /// The run `job_id` names, loaded from the index or created in it.
    fn run_mut(&mut self, job_id: &str, mode: &str, source: &str) -> rusqlite::Result<&mut Run> {
        if !self.runs.contains_key(job_id) {
            let found = self
                .ix
                .conn
                .query_row(
                    "SELECT id, started_at, finished_at, stopped_because FROM runs WHERE job_id=?1",
                    [job_id],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    },
                )
                .optional()?;
            let run = match found {
                Some((row, first, last, stopped)) => Run {
                    row,
                    first,
                    last,
                    stopped,
                    container: None,
                },
                None => {
                    self.ix.conn.execute(
                        "INSERT INTO runs(job_id, mode, source) VALUES (?1,?2,?3)",
                        params![job_id, mode, source],
                    )?;
                    Run {
                        row: self.ix.conn.last_insert_rowid(),
                        first: None,
                        last: None,
                        stopped: None,
                        container: None,
                    }
                }
            };
            self.runs.insert(job_id.to_string(), run);
        }
        Ok(self.runs.get_mut(job_id).expect("inserted above"))
    }

    fn target(&mut self, host: &str) -> rusqlite::Result<i64> {
        if let Some(&tid) = self.targets.get(host) {
            return Ok(tid);
        }
        let existing: Option<i64> = self
            .ix
            .conn
            .query_row("SELECT id FROM targets WHERE host=?1", [host], |r| r.get(0))
            .optional()?;
        let tid = match existing {
            Some(tid) => tid,
            None => {
                self.ix
                    .conn
                    .execute("INSERT INTO targets(host) VALUES (?1)", [host])?;
                self.ix.conn.last_insert_rowid()
            }
        };
        self.targets.insert(host.to_string(), tid);
        Ok(tid)
    }

    /// Register that run `run` covered target `tid`; return the target's run before it.
    fn covered(&mut self, run: i64, tid: i64) -> rusqlite::Result<Option<i64>> {
        if let Some(prev) = self.covered.get(&(run, tid)) {
            return Ok(*prev);
        }
        let prev: Option<i64> = self.ix.conn.query_row(
            "SELECT MAX(run_id) FROM run_targets WHERE target_id=?1 AND run_id<?2",
            params![tid, run],
            |r| r.get(0),
        )?;
        self.ix.conn.execute(
            "INSERT OR IGNORE INTO run_targets(run_id, target_id) VALUES (?1,?2)",
            params![run, tid],
        )?;
        self.covered.insert((run, tid), prev);
        Ok(prev)
    }

    // -------------------------------------------------------------- run events

    fn run_start(&mut self, job_id: &str, rec: &Map<String, Value>) -> Result<bool, Step> {
        match rec.get("mode").and_then(Value::as_str) {
            Some(mode @ ("crawl" | "tree")) => {
                self.run_mut(job_id, mode, mode)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn run_stop(&mut self, job_id: &str, rec: &Map<String, Value>) -> Result<bool, Step> {
        // The run may be known only from the index, as a run an earlier ingest made.
        if !self.runs.contains_key(job_id) {
            let known = self
                .ix
                .conn
                .query_row("SELECT 1 FROM runs WHERE job_id=?1", [job_id], |_| Ok(()))
                .optional()?;
            if known.is_none() {
                return Ok(false);
            }
        }
        let run = self.run_mut(job_id, "crawl", "crawl")?;
        if let Some(reason) = str_of(rec.get("stopped_because")).filter(|r| !r.is_empty()) {
            run.stopped = Some(truncate(reason, 100));
        }
        Ok(true)
    }

    // -------------------------------------------------------------- crawl

    fn crawl_record(
        &mut self,
        job_id: &str,
        kind: &str,
        rec: &Map<String, Value>,
    ) -> Result<bool, Step> {
        let is_file = kind == "crawl.file";
        let url = if is_file {
            str_of(rec.get("url")).ok_or(Step::Invalid)?
        } else {
            match str_of(rec.get("final_url")) {
                Some(u) => u,
                None => str_of(rec.get("url")).ok_or(Step::Invalid)?,
            }
        };
        // A file's own path, else the one its URL gives; a directory's is its URL's. The URL
        // is only read when the record has no usable path of its own, as the reference does.
        let path = if is_file {
            match clean_path(rec.get("path")) {
                Some(p) => Some(p),
                None => clean_str(&url_path(url)?),
            }
        } else {
            clean_str(&url_path(url)?)
        };
        let host = if is_file {
            text(rec.get("host"), 255).or_else(|| host_of(url))
        } else {
            host_of(url)
        };
        let (name, fetch, size, mtime, entry_kind) = if is_file {
            let name = match text(rec.get("name"), 255) {
                Some(n) => n,
                None => {
                    let p = path.as_deref().ok_or(Step::Invalid)?;
                    p.rsplit('/').next().unwrap_or("").to_string()
                }
            };
            let fetch = text(rec.get("download_url"), 2000).unwrap_or_else(|| url.to_string());
            (
                name,
                fetch,
                size_of(rec.get("size_bytes")),
                text(rec.get("mtime_text"), 100),
                "file",
            )
        } else {
            // A directory is named by its last segment; the root is "/".
            let p = path.as_deref().ok_or(Step::Invalid)?;
            let name = match p.rsplit('/').next().unwrap_or("") {
                "" => "/".to_string(),
                last => last.to_string(),
            };
            (name, url.to_string(), None, None, "dir")
        };
        let when = str_of(rec.get("discovered_at"));
        let (Some(path), Some(host)) = (path, host) else {
            return Err(Step::Invalid);
        };
        let run = self.run_mut(job_id, "crawl", "crawl")?;
        stamp(run, when);
        let row = run.row;
        self.entry(
            row,
            &host,
            &path,
            &name,
            size,
            mtime.as_deref(),
            entry_kind,
            "crawl",
            &truncate(&fetch, 2000),
        )?;
        Ok(true)
    }

    // -------------------------------------------------------------- tree

    fn tree_event(
        &mut self,
        job_id: &str,
        kind: &str,
        rec: &Map<String, Value>,
    ) -> Result<bool, Step> {
        let row = self.run_mut(job_id, "tree", "tree")?.row;
        match kind {
            "tree.open" => {
                // A file manager serves every archive from one path and names it in the query,
                // so the query is part of the archive's identity here.
                let url = str_of(rec.get("url")).ok_or(Step::Invalid)?;
                let host = host_of(url).ok_or(Step::Invalid)?;
                let parts = urlsplit(url).map_err(|_| Step::Invalid)?;
                let mut base = url_path(url)?;
                if !parts.query.is_empty() {
                    base.push('?');
                    base.push_str(&parts.query);
                }
                let archive = format!("{base}!");
                let run = self.run_mut(job_id, "tree", "tree")?;
                run.container = Some(Container {
                    url: url.to_string(),
                    host: host.clone(),
                    path: archive.clone(),
                });
                stamp(run, str_of(rec.get("at")));
                // The archive's own root, so a later walk can tell "the archive was re-walked"
                // from "the archive was never looked at": removals are only believed for the
                // first.
                let name = match base.rsplit('/').next().unwrap_or("") {
                    "" => base.clone(),
                    last => last.to_string(),
                };
                self.entry(
                    row,
                    &host,
                    &archive,
                    &name,
                    None,
                    None,
                    "dir",
                    "tree",
                    &truncate(url, 2000),
                )?;
                Ok(true)
            }
            "tree.done" => {
                let run = self.run_mut(job_id, "tree", "tree")?;
                stamp(run, str_of(rec.get("at")));
                Ok(true)
            }
            _ => {
                let container = self
                    .run_mut(job_id, "tree", "tree")?
                    .container
                    .clone()
                    .ok_or(Step::Invalid)?;
                let member = member_path(rec.get("path")).ok_or(Step::Invalid)?;
                let kind_name = str_of(rec.get("kind")).unwrap_or("file");
                let name = member.rsplit('/').next().unwrap_or("").to_string();
                let size = size_of(rec.get("size"));
                let mtime = iso(rec.get("mtime"));
                self.entry(
                    row,
                    &container.host,
                    &format!("{}/{}", container.path, member),
                    &name,
                    size,
                    mtime.as_deref(),
                    &truncate(kind_name, 20),
                    "tree",
                    &truncate(&container.url, 2000),
                )?;
                Ok(true)
            }
        }
    }

    // -------------------------------------------------------------- the upsert

    #[allow(clippy::too_many_arguments)]
    fn entry(
        &mut self,
        run: i64,
        host: &str,
        path: &str,
        name: &str,
        size: Option<i64>,
        mtime: Option<&str>,
        kind: &str,
        source: &str,
        fetch_url: &str,
    ) -> rusqlite::Result<()> {
        let tid = self.target(host)?;
        let prev = self.covered(run, tid)?;
        let conn = &self.ix.conn;
        let row: Option<(i64, i64)> = one(
            conn,
            "SELECT id, last_run FROM entries WHERE target_id=?1 AND path=?2",
            params![tid, path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
        match row {
            None => {
                exec(
                    conn,
                    "INSERT INTO entries(target_id, path, name, size, mtime_text, kind, source, \
                     fetch_url, first_run, last_run) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)",
                    params![tid, path, name, size, mtime, kind, source, fetch_url, run],
                )?;
                let eid = conn.last_insert_rowid();
                exec(conn,
                    "INSERT INTO entry_versions(entry_id, run_id, size, last_run) VALUES (?1,?2,?3,?2)",
                    params![eid, run, size],
                )?;
                let hits = self.rules.map(|r| r.score_path(path)).unwrap_or_default();
                for hit in &hits {
                    exec(
                        conn,
                        "INSERT INTO hits(entry_id, rule, score, reason, span_start, span_end) \
                         VALUES (?1,?2,?3,?4,?5,?6)",
                        params![
                            eid,
                            hit.rule,
                            hit.score,
                            hit.reason,
                            hit.start as i64,
                            hit.end as i64
                        ],
                    )?;
                }
                self.summary.hits += hits.len() as i64;
                self.summary.entries_new += 1;
            }
            Some((eid, last)) => {
                let seen: Option<i64> = one(conn,
                        "SELECT 1 FROM entry_versions WHERE entry_id=?1 AND run_id<=?2 AND last_run>=?2 \
                         LIMIT 1",
                        params![eid, run],
                        |r| r.get(0),
                    )
                    .optional()?;
                if seen.is_some() {
                    self.summary.entries_seen += 1;
                    return Ok(());
                }
                // Only the newest sighting may change what the entry says about itself; a run
                // ingested late must not overwrite a newer one's size with an older one's.
                if run >= last {
                    exec(
                        conn,
                        "UPDATE entries SET first_run=MIN(first_run, ?1), last_run=?1, size=?2, \
                         mtime_text=?3, name=?4, kind=?5, source=?6, fetch_url=?7 WHERE id=?8",
                        params![run, size, mtime, name, kind, source, fetch_url, eid],
                    )?;
                } else {
                    exec(
                        conn,
                        "UPDATE entries SET first_run=MIN(first_run, ?1) WHERE id=?2",
                        params![run, eid],
                    )?;
                }
                let extended = match prev {
                    Some(prev) => exec(
                        conn,
                        "UPDATE entry_versions SET last_run=?1 WHERE entry_id=?2 AND last_run=?3 \
                             AND size IS ?4",
                        params![run, eid, prev, size],
                    )? > 0,
                    None => false,
                };
                if !extended {
                    exec(conn,
                        "INSERT INTO entry_versions(entry_id, run_id, size, last_run) VALUES (?1,?2,?3,?2)",
                        params![eid, run, size],
                    )?;
                }
                self.summary.entries_seen += 1;
            }
        }
        self.pending += 1;
        if self.pending >= self.batch {
            self.flush()?;
        }
        Ok(())
    }

    // -------------------------------------------------------------- custody

    fn custody(&mut self, rec: &Map<String, Value>) -> Result<bool, Step> {
        let url = str_of(rec.get("url"));
        let sha = str_of(rec.get("sha256"));
        let job = str_of(rec.get("job_id"));
        let (Some(url), Some(sha), Some(job)) = (url, sha, job) else {
            return Err(Step::Invalid);
        };
        if sha.chars().count() != 64 || job.is_empty() {
            return Err(Step::Invalid);
        }
        let changed = exec(
            &self.ix.conn,
            "INSERT OR IGNORE INTO downloads(entry_id, url, sha256, size, etag, last_modified, \
             job_id, custody_json) VALUES (NULL,?1,?2,?3,?4,?5,?6,?7)",
            params![
                truncate(url, 2000),
                sha,
                size_of(rec.get("size")),
                text(rec.get("etag"), 300),
                text(rec.get("last_modified"), 300),
                job,
                pyjson_sorted(&Value::Object(rec.clone())),
            ],
        )?;
        self.summary.custody += changed as i64;
        self.pending += 1;
        Ok(true)
    }

    // -------------------------------------------------------------- commit

    /// Write run times and stop reasons, link downloads to entries, and commit.
    pub fn flush(&mut self) -> rusqlite::Result<()> {
        for run in self.runs.values() {
            self.ix.conn.execute(
                "UPDATE runs SET \
                 started_at = CASE WHEN started_at IS NULL OR (?1 IS NOT NULL AND ?1 < started_at) \
                 THEN ?1 ELSE started_at END, \
                 finished_at = CASE WHEN finished_at IS NULL OR (?2 IS NOT NULL AND ?2 > finished_at) \
                 THEN ?2 ELSE finished_at END, \
                 stopped_because = COALESCE(?3, stopped_because) WHERE id=?4",
                params![run.first, run.last, run.stopped, run.row],
            )?;
        }
        self.ix.conn.execute(
            "UPDATE downloads SET entry_id=(SELECT e.id FROM entries e WHERE e.fetch_url=\
             downloads.url AND e.kind='file' ORDER BY e.id LIMIT 1) WHERE entry_id IS NULL",
            [],
        )?;
        self.ix.commit()?;
        self.pending = 0;
        Ok(())
    }
}

/// `execute` with the statement kept for the next row: there may be millions.
fn exec(conn: &Connection, sql: &str, params: impl Params) -> rusqlite::Result<usize> {
    conn.prepare_cached(sql)?.execute(params)
}

/// `query_row`, likewise.
fn one<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.prepare_cached(sql)?.query_row(params, read)
}

// ---------------------------------------------------------------------- the values

/// `data.get(key)` as a string, if it is one.
fn str_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// Characters, not bytes: the reference's `value[:limit]` counts code points.
fn truncate(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

/// `_text`: a non-empty string, cut to `limit` characters.
fn text(v: Option<&Value>, limit: usize) -> Option<String> {
    str_of(v)
        .filter(|s| !s.is_empty())
        .map(|s| truncate(s, limit))
}

/// `_size`: a non-negative integer that is not a bool. Anything else is unknown.
fn size_of(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().filter(|n| *n >= 0),
        _ => None,
    }
}

/// `_iso`: a POSIX time as `YYYY-mm-dd HH:MM:SS` UTC, or unknown. The time is the archive's
/// claim, so it may be anything: outside the years the C library has, it is unknown.
fn iso(v: Option<&Value>) -> Option<String> {
    // The first second of year -2147481748 and the last of year 2147483647.
    const YEARS: std::ops::RangeInclusive<i64> = -67_768_040_609_740_800..=67_767_976_233_532_799;
    let Some(Value::Number(n)) = v else {
        return None;
    };
    let secs = match n.as_i64() {
        Some(i) => i,
        // Saturates, which is out of range as well.
        None => n.as_f64()?.floor() as i64,
    };
    if !YEARS.contains(&secs) {
        return None;
    }
    let (y, mo, d, hh, mi, ss) = rvtree::util::utc_parts(secs);
    Some(format!("{y}-{mo:02}-{d:02} {hh:02}:{mi:02}:{ss:02}"))
}

/// `_host_of`: the lower-cased host of a URL, or None.
fn host_of(url: &str) -> Option<String> {
    urlsplit(url).ok()?.hostname().filter(|h| !h.is_empty())
}

/// `url_path`: the decoded path of a URL as '/a/b', root '/'. Decoded before the split, as
/// the crawler does, so an encoded separator is a level and not a character in a name.
fn url_path(url: &str) -> Result<String, Step> {
    let decoded = unquote(&urlsplit(url).map_err(|_| Step::Invalid)?.path);
    let segments: Vec<&str> = decoded.split('/').filter(|s| !s.is_empty()).collect();
    Ok(format!("/{}", segments.join("/")))
}

/// `_clean_path` on text: absolute, no NUL, not over MAX_PATH characters.
fn clean_str(raw: &str) -> Option<String> {
    (raw.starts_with('/') && !raw.contains('\0') && raw.chars().count() <= MAX_PATH)
        .then(|| raw.to_string())
}

/// `_clean_path` on a record's field.
fn clean_path(v: Option<&Value>) -> Option<String> {
    str_of(v).and_then(clean_str)
}

/// `member_path`: an archive member's name as a safe relative path, or None.
///
/// '..' and '.' segments are dropped, not resolved: the name is data about what the archive
/// claims, and what matters here is that it can never read as a location outside the
/// archive in anything built from it.
pub fn member_path(v: Option<&Value>) -> Option<String> {
    let member = str_of(v)?;
    if member.contains('\0') {
        return None;
    }
    let slashed = member.replace('\\', "/");
    let parts: Vec<&str> = slashed
        .split('/')
        .filter(|p| !matches!(*p, "" | "." | ".."))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// `_stamp`: widen the run's first and last times to take `when`. Compared as text, which is
/// the order the timestamps are written in.
fn stamp(run: &mut Run, when: Option<&str>) {
    let Some(when) = when.filter(|w| !w.is_empty()) else {
        return;
    };
    if run.first.as_deref().is_none_or(|f| when < f) {
        run.first = Some(when.to_string());
    }
    if run.last.as_deref().is_none_or(|l| when > l) {
        run.last = Some(when.to_string());
    }
}

/// `json.dumps(value, sort_keys=True, separators=(",", ":"))`: the custody record as stored.
fn pyjson_sorted(v: &Value) -> String {
    rvtree::pyjson::compact(&sorted_keys(v))
}

fn sorted_keys(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted_keys(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------- the readers

/// Each line of a JSONL file, the way the reference reads it: a blank line is nothing at
/// all; a line over MAX_LINE bytes, or one that is not a JSON value, is `None`.
///
/// Read a line at a time with its length capped, so a file of a million lines, or one line
/// of a gigabyte, never sits in memory.
pub fn for_each_record<E: From<io::Error>>(
    path: &Path,
    mut f: impl FnMut(Option<Value>) -> Result<(), E>,
) -> Result<(), E> {
    let mut reader = BufReader::with_capacity(1 << 16, File::open(path)?);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        let mut total = 0usize;
        let mut meaningful = false;
        loop {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                break;
            }
            let (take, ends) = match buf.iter().position(|&b| b == b'\n') {
                Some(i) => (i + 1, true),
                None => (buf.len(), false),
            };
            let chunk = &buf[..take];
            total += take;
            meaningful |= chunk.iter().any(|b| !is_py_space(*b));
            if line.len() <= MAX_LINE {
                let room = MAX_LINE + 1 - line.len();
                line.extend_from_slice(&chunk[..take.min(room)]);
            }
            reader.consume(take);
            if ends {
                break;
            }
        }
        if total == 0 {
            return Ok(());
        }
        if !meaningful {
            continue;
        }
        let rec = if total > MAX_LINE {
            None
        } else {
            parse_line(&line)
        };
        f(rec)?;
    }
}

/// `bytes.strip()`'s whitespace.
fn is_py_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// `json.loads` of one line. A UTF-8 byte-order mark is allowed, as `json.loads` allows it.
fn parse_line(line: &[u8]) -> Option<Value> {
    let bytes = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
    serde_json::from_slice(bytes).ok()
}

/// Every file under `root` named as a custody record, depth first, in the order `os.walk`
/// gives them: a directory's own records, then each subdirectory in name order. The order is
/// what decides which of two identical downloads' records is kept, so it is kept.
fn walk_custody<E: From<io::Error>>(
    dir: &Path,
    f: &mut impl FnMut(&Path) -> Result<(), E>,
) -> Result<(), E> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    let mut dirs: Vec<OsString> = Vec::new();
    let mut files: Vec<OsString> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        // os.walk asks is_dir(), which follows a link; the link itself is not descended into.
        if fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    for name in &files {
        if name.as_encoded_bytes().ends_with(CUSTODY_SUFFIX.as_bytes()) {
            f(&dir.join(name))?;
        }
    }
    for name in &dirs {
        let sub = dir.join(name);
        let is_link = fs::symlink_metadata(&sub).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link {
            walk_custody(&sub, f)?;
        }
    }
    Ok(())
}

/// `stats.json` as a JSON object, or an empty one if it is missing or not one.
fn read_stats(path: &Path) -> Map<String, Value> {
    if !path.is_file() {
        return Map::new();
    }
    match fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// A crawl output directory (and any custody records under it) into the index.
pub fn ingest_dir(ix: &Index, path: &str, rules: &RuleSet) -> Result<Summary, IngestError> {
    ingest_dir_with(Ingester::new(ix, rules), path)
}

fn ingest_dir_with(mut ing: Ingester<'_>, path: &str) -> Result<Summary, IngestError> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(IngestError::NotFound(path.to_string()));
    }
    if !p.is_dir() {
        return Err(IngestError::NotADirectory(path.to_string()));
    }
    let stats = read_stats(&p.join("stats.json"));
    let listing = p.join("listing.jsonl");
    let dirs = p.join("dirs.jsonl");
    let is_crawl = listing.is_file() || dirs.is_file();
    let job_id = match str_of(stats.get("job_id")).filter(|j| !j.is_empty()) {
        Some(job) => job.to_string(),
        None => abspath(path).rsplit('/').next().unwrap_or("").to_string(),
    };
    if is_crawl {
        ing.run_mut(&job_id, "crawl", "crawl")?;
        for (file, kind) in [(&dirs, "crawl.dir"), (&listing, "crawl.file")] {
            if file.is_file() {
                for_each_record(file, |rec| -> Result<(), IngestError> {
                    match rec {
                        Some(rec) if ing.apply(&job_id, kind, &rec)? => {}
                        _ => ing.summary.skipped += 1,
                    }
                    Ok(())
                })?;
            }
        }
        let reason = stats.get("stopped_because").cloned().unwrap_or(Value::Null);
        ing.apply(&job_id, "run.stop", &json!({ "stopped_because": reason }))?;
    }
    walk_custody(p, &mut |custody| -> Result<(), IngestError> {
        let rec = fs::read(custody)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        match rec {
            None => ing.summary.skipped += 1,
            Some(rec) => {
                let job = match &rec {
                    Value::Object(m) => str_of(m.get("job_id")).unwrap_or(""),
                    _ => "",
                };
                if !ing.apply(job, "download.done", &rec)? {
                    ing.summary.skipped += 1;
                }
            }
        }
        Ok(())
    })?;
    ing.flush()?;
    ing.summary.job_id = is_crawl.then_some(job_id);
    Ok(ing.summary)
}

/// `rvtree -f ndjson` output for one archive. rvtree does not say which archive it walked,
/// so the caller must.
#[allow(clippy::too_many_arguments)]
pub fn ingest_ndjson(
    ix: &Index,
    path: &str,
    archive_url: &str,
    job_id: Option<&str>,
    rules: &RuleSet,
    at: Option<&str>,
    stopped_because: Option<&str>,
) -> Result<Summary, IngestError> {
    if archive_url.is_empty() || host_of(archive_url).is_none() {
        return Err(IngestError::Invalid(
            "tree output needs the archive it came from (archive URL)".into(),
        ));
    }
    let meta = fs::metadata(path)?;
    // Identical bytes at a new time are a new walk; the same walk again is the same job.
    let job = match job_id.filter(|j| !j.is_empty()) {
        Some(job) => job.to_string(),
        None => {
            let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
            let digest =
                Sha256::digest(format!("{archive_url}|{mtime_ns}|{}", meta.len()).as_bytes());
            format!("tree-{}", &hex(&digest)[..12])
        }
    };
    let mut ing = Ingester::new(ix, rules);
    ing.apply(&job, "run.start", &json!({ "mode": "tree" }))?;
    ing.apply(&job, "tree.open", &json!({ "url": archive_url, "at": at }))?;
    for_each_record(Path::new(path), |rec| -> Result<(), IngestError> {
        match rec {
            Some(rec) if ing.apply(&job, "tree.entry", &rec)? => {}
            _ => ing.summary.skipped += 1,
        }
        Ok(())
    })?;
    ing.apply(&job, "tree.done", &json!({ "url": archive_url, "at": at }))?;
    ing.apply(
        &job,
        "run.stop",
        &json!({ "stopped_because": stopped_because }),
    )?;
    ing.flush()?;
    ing.summary.job_id = Some(job);
    Ok(ing.summary)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_as_pythons_strftime_writes_it_or_is_unknown() {
        let iso = |v: Value| iso(Some(&v));
        for (time, want) in [
            (json!(0), Some("1970-01-01 00:00:00")),
            (json!(1.9), Some("1970-01-01 00:00:01")),
            (json!(-0.5), Some("1969-12-31 23:59:59")),
            (json!(-30641760000i64), Some("999-01-01 00:00:00")),
            (json!(-62167219201i64), Some("-1-12-31 23:59:59")),
            (json!(1e16), Some("316889355-01-25 17:46:40")),
            (
                json!(67_767_976_233_532_799i64),
                Some("2147483647-12-31 23:59:59"),
            ),
            (json!(67_767_976_233_532_800i64), None),
            (
                json!(-67_768_040_609_740_800i64),
                Some("-2147481748-01-01 00:00:00"),
            ),
            (json!(-67_768_040_609_740_801i64), None),
            (json!(1e17), None),
            (json!(i64::MAX), None),
            (json!(u64::MAX), None),
            (json!(true), None),
            (json!("0"), None),
        ] {
            assert_eq!(iso(time.clone()).as_deref(), want, "{time}");
        }
    }
}
