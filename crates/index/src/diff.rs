//! What changed on a target between two sightings of it. Port of index/diff.py.
//!
//! Finding what is new is easy. The care goes into not claiming a file was *removed* when the
//! later crawl simply never looked where it lived. A crawl that was cut short, or gave up on a
//! directory, has said nothing about that directory's contents.
//!
//! For an entry present at `since` and absent at `until`:
//!
//! * if its parent directory was listed at `until`, the entry is **removed**: the directory was
//!   read and it was not in it. A directory that was itself absent is removed only if the later
//!   run is *complete* (stopped_because == "completed"), otherwise it is **unknown**.
//! * if the parent was not listed at `until`, the entry inherits its parent's verdict: gone with
//!   a removed directory, unknown beside an unknown one.
//! * members of an archive follow the archive: removed if the archive was walked again at
//!   `until`, unknown if it was not.
//!
//! The index sees paths, not intent. A directory renamed from /old to /new is reported as what
//! it is to the index: /old removed, /new added.

use crate::store::Index;
use pycompat::py_repr;
use rusqlite::{params, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// The diff cannot be made. `Refused` carries the reference's words for why; `Db` is a database
/// failure, which is not the user's doing.
#[derive(Debug)]
pub enum DiffError {
    Refused(String),
    Db(rusqlite::Error),
}

impl std::fmt::Display for DiffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiffError::Refused(message) => write!(f, "{message}"),
            DiffError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DiffError {}

impl From<rusqlite::Error> for DiffError {
    fn from(e: rusqlite::Error) -> Self {
        DiffError::Db(e)
    }
}

/// An entry that was added or removed, or that is unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub name: String,
    pub kind: String,
    pub source: String,
    pub size: Option<i64>,
}

/// A file whose size differs between the two sightings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resized {
    pub path: String,
    pub name: String,
    pub kind: String,
    pub source: String,
    pub old_size: Option<i64>,
    pub size: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffResult {
    pub host: String,
    pub since_job: String,
    pub until_job: String,
    pub added: Vec<Change>,
    pub removed: Vec<Change>,
    pub resized: Vec<Resized>,
    pub unknown: Vec<Change>,
    pub warnings: Vec<String>,
}

impl Change {
    /// The reference's dict, keys in its order.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path, "name": self.name, "kind": self.kind, "source": self.source,
            "size": self.size,
        })
    }
}

impl Resized {
    /// The reference's dict, keys in its order.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path, "name": self.name, "kind": self.kind, "source": self.source,
            "size": self.size, "old_size": self.old_size,
        })
    }
}

/// One run that covered the target: its row id, job id and stop reason.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunRow {
    id: i64,
    job: String,
    stopped: Option<String>,
}

/// Every run that covered the target, oldest first.
fn runs_of(ix: &Index, tid: i64) -> rusqlite::Result<Vec<RunRow>> {
    let mut stmt = ix.conn.prepare(
        "SELECT r.id, r.job_id, r.stopped_because FROM run_targets rt JOIN runs r ON r.id=rt.run_id \
         WHERE rt.target_id=? ORDER BY r.id",
    )?;
    let rows = stmt.query_map(params![tid], |r| {
        Ok(RunRow {
            id: r.get(0)?,
            job: r.get(1)?,
            stopped: r.get(2)?,
        })
    })?;
    rows.collect()
}

/// The parent of a path, as the diff judges it. An archive member's parent is its archive's
/// root (`archive!`); the root `/` has none. A path with no `/` is its own parent, as the
/// reference's `rsplit` gives it.
fn parent_of(path: &str, source: &str) -> Option<String> {
    if source == "tree" {
        let archive = path.split_once('!').map_or(path, |(head, _)| head);
        return Some(format!("{archive}!"));
    }
    if path == "/" {
        return None;
    }
    let head = match path.rfind('/') {
        Some(i) => &path[..i],
        None => path,
    };
    Some(if head.is_empty() {
        "/".to_string()
    } else {
        head.to_string()
    })
}

/// The changes on `host` between run `since` and run `until` (job ids). Without `since`, the
/// run before `until`; without `until`, the newest run.
pub fn diff(
    ix: &Index,
    host: &str,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<DiffResult, DiffError> {
    let tid: i64 = match ix
        .conn
        .query_row("SELECT id FROM targets WHERE host=?", params![host], |r| {
            r.get(0)
        })
        .optional()?
    {
        Some(tid) => tid,
        None => {
            return Err(DiffError::Refused(format!(
                "no target {} in the index",
                py_repr(host)
            )))
        }
    };
    let runs = runs_of(ix, tid)?;
    let one_sighting = |what: &str| {
        DiffError::Refused(format!(
            "{host} has only one sighting ({what}); there is nothing to compare it with"
        ))
    };
    if runs.len() < 2 && (since.is_none() || until.is_none()) {
        let first = runs.first().map_or("none", |r| r.job.as_str());
        return Err(one_sighting(first));
    }

    let pick = |name: &str| -> Result<RunRow, DiffError> {
        if let Some(run) = runs.iter().find(|r| r.job == name) {
            return Ok(run.clone());
        }
        let exists: Option<i64> = ix
            .conn
            .query_row("SELECT 1 FROM runs WHERE job_id=?", params![name], |r| {
                r.get(0)
            })
            .optional()?;
        Err(DiffError::Refused(if exists.is_some() {
            format!("run {} did not see {host}", py_repr(name))
        } else {
            format!("no run {} in the index", py_repr(name))
        }))
    };

    let new = match until {
        Some(name) => pick(name)?,
        None => runs.last().cloned().ok_or_else(|| one_sighting("none"))?,
    };
    let old = match since {
        Some(name) => pick(name)?,
        None => match runs.iter().rfind(|r| r.id < new.id) {
            Some(run) => run.clone(),
            None => {
                return Err(DiffError::Refused(format!(
                    "{host} has only one sighting up to {}; nothing to compare",
                    new.job
                )))
            }
        },
    };
    if old.id >= new.id {
        return Err(DiffError::Refused(format!(
            "--since {} is not older than {}",
            old.job, new.job
        )));
    }
    let (a, b) = (old.id, new.id);
    let complete = new.stopped.as_deref() == Some("completed");

    // The SQL is the reference's; the classification below depends on its row order.
    let present = "EXISTS (SELECT 1 FROM entry_versions v WHERE v.entry_id=e.id AND v.run_id<=? \
                   AND v.last_run>=?)";
    let base = "SELECT e.id, e.path, e.name, e.kind, e.source, e.size FROM entries e \
                WHERE e.target_id=? ";
    let change = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, Change)> {
        Ok((
            r.get(0)?,
            Change {
                path: r.get(1)?,
                name: r.get(2)?,
                kind: r.get(3)?,
                source: r.get(4)?,
                size: r.get(5)?,
            },
        ))
    };

    let added = {
        let mut stmt = ix.conn.prepare(&format!(
            "{base}AND {present} AND NOT {present} ORDER BY e.path"
        ))?;
        let rows = stmt.query_map(params![tid, b, b, a, a], change)?;
        rows.map(|r| r.map(|(_, c)| c))
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut resized = Vec::new();
    let candidates = {
        let mut stmt = ix.conn.prepare(&format!(
            "{base}AND {present} AND {present} ORDER BY e.path"
        ))?;
        let rows = stmt.query_map(params![tid, a, a, b, b], change)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let size_at = "SELECT v.size FROM entry_versions v WHERE v.entry_id=? AND v.run_id<=? \
                   AND v.last_run>=? ORDER BY v.run_id DESC LIMIT 1";
    for (id, c) in candidates {
        let old_size: Option<i64> = ix
            .conn
            .query_row(size_at, params![id, a, a], |r| r.get(0))
            .optional()?
            .flatten();
        let new_size: Option<i64> = ix
            .conn
            .query_row(size_at, params![id, b, b], |r| r.get(0))
            .optional()?
            .flatten();
        if old_size != new_size && c.kind == "file" {
            resized.push(Resized {
                path: c.path,
                name: c.name,
                kind: c.kind,
                source: c.source,
                old_size,
                size: new_size,
            });
        }
    }

    let gone = {
        let mut stmt = ix.conn.prepare(&format!(
            "{base}AND {present} AND NOT {present} ORDER BY LENGTH(e.path), e.path"
        ))?;
        let rows = stmt.query_map(params![tid, a, a, b, b], change)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let listed_at_b: HashSet<String> = {
        let mut stmt = ix.conn.prepare(&format!(
            "SELECT e.path FROM entries e WHERE e.target_id=? AND e.kind='dir' AND {present}"
        ))?;
        let rows = stmt.query_map(params![tid, b, b], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let mut verdict: HashMap<String, &'static str> = HashMap::new();
    let mut removed = Vec::new();
    let mut unknown = Vec::new();
    // Shallowest first, so a parent is judged before the entries inside it.
    for (_, c) in gone {
        let parent = parent_of(&c.path, &c.source);
        let listed = parent.as_ref().is_some_and(|p| listed_at_b.contains(p));
        let state: &'static str = if c.source == "tree" || parent.is_none() {
            if listed {
                "removed"
            } else {
                "unknown"
            }
        } else if listed {
            if c.kind == "file" || complete {
                "removed"
            } else {
                "unknown"
            }
        } else {
            let inherited = parent.as_deref().and_then(|p| verdict.get(p).copied());
            inherited.unwrap_or("unknown")
        };
        verdict.insert(c.path.clone(), state);
        if state == "removed" {
            removed.push(c);
        } else {
            unknown.push(c);
        }
    }
    removed.sort_by(|x, y| x.path.cmp(&y.path));
    unknown.sort_by(|x, y| x.path.cmp(&y.path));

    let mut warnings = Vec::new();
    if !complete {
        let reason = match new.stopped.as_deref() {
            Some(s) if !s.is_empty() => s,
            _ => "unknown",
        };
        warnings.push(format!(
            "run {} stopped because {reason}, not 'completed': directories it did not list are \
             reported as unknown, not removed",
            new.job
        ));
    }

    Ok(DiffResult {
        host: host.to_string(),
        since_job: old.job,
        until_job: new.job,
        added,
        removed,
        resized,
        unknown,
        warnings,
    })
}
