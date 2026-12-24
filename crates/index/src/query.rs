//! Reading the index: path search and the best hits. Port of index/query.py.
//!
//! The SQL is the reference's, word for word, so the row order and the limits are the same.
//! Two Python truthiness rules are kept on purpose: an empty host means "no host filter",
//! and a `limit` of 0 means "no limit" for `top_hits`.

use crate::rules::pyre;
use crate::store::Index;
use rusqlite::types::Value;
use rusqlite::{params_from_iter, ErrorCode, Row};
use std::collections::HashMap;
use std::sync::OnceLock;

/// A search the index could not run, or a database failure that is not the user's search.
#[derive(Debug)]
pub enum QueryError {
    /// The full-text engine rejected the search text. The message is the engine's own, as
    /// Python's `sqlite3` gives it.
    Cannot(String),
    /// The database itself failed, which is not a problem with what was searched for.
    Db(rusqlite::Error),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryError::Cannot(message) => write!(f, "cannot run that search ({message})"),
            QueryError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for QueryError {}

/// One entry, as a search returns it: the same fields the reference's dict has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryRow {
    pub id: i64,
    pub host: String,
    pub path: String,
    pub size: Option<i64>,
    pub kind: String,
    pub source: String,
    pub url: Option<String>,
    /// The job id of the run that first saw the entry, and of the one that last did.
    pub first_run: String,
    pub last_run: String,
    pub label: Option<String>,
    pub group: Option<String>,
    pub victim: Option<String>,
}

/// One hit on an entry. The span is character offsets into the path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HitRow {
    pub rule: String,
    pub score: i64,
    pub reason: String,
    pub span: (Option<i64>, Option<i64>),
}

/// An entry with its best score and all of its hits, highest-scoring first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopHit {
    pub entry: EntryRow,
    pub score: i64,
    pub hits: Vec<HitRow>,
}

impl EntryRow {
    /// The reference's dict, keys in its order.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id, "host": self.host, "path": self.path, "size": self.size,
            "kind": self.kind, "source": self.source, "url": self.url,
            "first_run": self.first_run, "last_run": self.last_run, "label": self.label,
            "group": self.group, "victim": self.victim,
        })
    }
}

impl TopHit {
    /// The reference's dict: the entry's, then its score and hits.
    pub fn to_json(&self) -> serde_json::Value {
        let mut out = self.entry.to_json();
        out["score"] = self.score.into();
        out["hits"] = self
            .hits
            .iter()
            .map(|h| {
                serde_json::json!({
                    "rule": h.rule, "score": h.score, "reason": h.reason,
                    "span": [h.span.0, h.span.1],
                })
            })
            .collect();
        out
    }
}

const ENTRY_COLUMNS: &str = "e.id, t.host, e.path, e.size, e.kind, e.source, e.fetch_url, \
     fr.job_id, lr.job_id, t.label, t.grp, t.victim";
const ENTRY_JOINS: &str =
    "JOIN targets t ON t.id = e.target_id JOIN runs fr ON fr.id = e.first_run \
     JOIN runs lr ON lr.id = e.last_run";

fn entry_row(r: &Row<'_>) -> rusqlite::Result<EntryRow> {
    Ok(EntryRow {
        id: r.get(0)?,
        host: r.get(1)?,
        path: r.get(2)?,
        size: r.get(3)?,
        kind: r.get(4)?,
        source: r.get(5)?,
        url: r.get(6)?,
        first_run: r.get(7)?,
        last_run: r.get(8)?,
        label: r.get(9)?,
        group: r.get(10)?,
        victim: r.get(11)?,
    })
}

/// Python's `[^\W_]+\*?`: a run of letters and numbers, with a `*` directly after it kept.
/// Letters and numbers are the Unicode categories L and N, which is what Python's `\w` means
/// once `_` is taken out. Rust's `is_alphabetic` is wider (it takes in combining marks), so
/// it would split and join words differently from the reference.
fn word_pattern() -> &'static fancy_regex::Regex {
    static WORD: OnceLock<fancy_regex::Regex> = OnceLock::new();
    // A fixed pattern that compiles; nothing from the user goes into it.
    WORD.get_or_init(|| fancy_regex::Regex::new(r"[\p{L}\p{N}]+\*?").expect("a fixed pattern"))
}

/// What the user typed, as an FTS5 query: every word must be in the path.
///
/// The index tokenises paths on anything that is not a letter or digit, so /Backups/Payroll_2024
/// is the words backups, payroll and 2024, and the search must read its input the same way.
/// Pasted into FTS5 as it is, a path is a syntax error ('-' is an operator there, '/' and '.'
/// are not allowed). Each word is quoted, so nothing typed can be an operator. A trailing `*`
/// makes a prefix.
pub fn plain_query(text: &str) -> String {
    word_pattern()
        .find_iter(text)
        // The pattern cannot fail on a text, so an Err is only a backtrack limit, which a
        // pattern this simple never reaches. Skipping it keeps the search going.
        .filter_map(|m| m.ok())
        .map(|m| {
            let word = m.as_str();
            match word.strip_suffix('*') {
                Some(base) => format!("\"{base}\"*"),
                None => format!("\"{word}\""),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The operational failures Python's `sqlite3` reports as `OperationalError`. Those are the
/// ones the reference turns into a `QueryError`; the rest are database errors.
fn is_operational(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Unknown
            | ErrorCode::PermissionDenied
            | ErrorCode::OperationAborted
            | ErrorCode::OperationInterrupted
            | ErrorCode::SystemIoFailure
            | ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::ReadOnly
            | ErrorCode::DiskFull
            | ErrorCode::CannotOpen
            | ErrorCode::FileLockingProtocolFailed
            | ErrorCode::SchemaChanged
    )
}

fn classify(e: rusqlite::Error) -> QueryError {
    match &e {
        rusqlite::Error::SqliteFailure(err, message) if is_operational(err.code) => {
            QueryError::Cannot(message.clone().unwrap_or_else(|| err.to_string()))
        }
        _ => QueryError::Db(e),
    }
}

/// Entries whose path contains every word of `pattern`; a trailing `*` makes a prefix.
///
/// With `raw` the pattern is FTS5 syntax as it is (a "phrase", AND / OR / NOT, NEAR), and one
/// that does not parse is a `QueryError::Cannot`. Results come in entry-id order, at most
/// `limit` of them. The reference's default limit is 1000.
pub fn search(
    ix: &Index,
    pattern: &str,
    limit: i64,
    host: Option<&str>,
    raw: bool,
) -> Result<Vec<EntryRow>, QueryError> {
    let query = if raw {
        pattern.to_string()
    } else {
        plain_query(pattern)
    };
    // Python's `not query.strip()`: nothing but whitespace, or nothing at all, finds nothing.
    if query.chars().all(pyre::is_py_space) {
        return Ok(Vec::new());
    }
    let mut sql = format!(
        "SELECT {ENTRY_COLUMNS} FROM entries_fts JOIN entries e ON e.id = entries_fts.rowid \
         {ENTRY_JOINS} WHERE entries_fts MATCH ?"
    );
    let mut args = vec![Value::Text(query)];
    if let Some(host) = host.filter(|h| !h.is_empty()) {
        sql.push_str(" AND t.host = ?");
        args.push(Value::Text(host.to_string()));
    }
    sql.push_str(" ORDER BY e.id LIMIT ?");
    args.push(Value::Integer(limit));
    let run = || -> rusqlite::Result<Vec<EntryRow>> {
        let mut stmt = ix.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), entry_row)?;
        rows.collect()
    };
    run().map_err(classify)
}

/// The hits of each of `entry_ids`, best first. Every id has a key, even with no hits.
/// The ids go to SQLite in chunks of 500, which is under its bound-parameter limit.
pub fn hits_for(ix: &Index, entry_ids: &[i64]) -> rusqlite::Result<HashMap<i64, Vec<HitRow>>> {
    let mut out: HashMap<i64, Vec<HitRow>> = entry_ids.iter().map(|&id| (id, Vec::new())).collect();
    for chunk in entry_ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT entry_id, rule, score, reason, span_start, span_end FROM hits \
             WHERE entry_id IN ({marks}) ORDER BY score DESC, rule"
        );
        let mut stmt = ix.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                HitRow {
                    rule: r.get(1)?,
                    score: r.get(2)?,
                    reason: r.get(3)?,
                    span: (r.get(4)?, r.get(5)?),
                },
            ))
        })?;
        for row in rows {
            let (entry_id, hit) = row?;
            out.entry(entry_id).or_default().push(hit);
        }
    }
    Ok(out)
}

/// Entries by their best hit, highest first, ties by host and then path. Only entries whose
/// best score is at least `min_score`. `limit` 0 means no limit, as it does in the reference.
pub fn top_hits(
    ix: &Index,
    min_score: i64,
    limit: i64,
    host: Option<&str>,
) -> rusqlite::Result<Vec<TopHit>> {
    let mut sql = format!(
        "SELECT {ENTRY_COLUMNS}, m.best FROM (SELECT entry_id, MAX(score) AS best FROM hits \
         GROUP BY entry_id HAVING best >= ?) m JOIN entries e ON e.id = m.entry_id {ENTRY_JOINS}"
    );
    let mut args = vec![Value::Integer(min_score)];
    if let Some(host) = host.filter(|h| !h.is_empty()) {
        sql.push_str(" WHERE t.host = ?");
        args.push(Value::Text(host.to_string()));
    }
    sql.push_str(" ORDER BY m.best DESC, t.host, e.path");
    if limit != 0 {
        sql.push_str(" LIMIT ?");
        args.push(Value::Integer(limit));
    }
    let rows: Vec<(EntryRow, i64)> = {
        let mut stmt = ix.conn.prepare(&sql)?;
        let mapped = stmt.query_map(params_from_iter(args.iter()), |r| {
            Ok((entry_row(r)?, r.get::<_, i64>(12)?))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let ids: Vec<i64> = rows.iter().map(|(entry, _)| entry.id).collect();
    let mut by_id = hits_for(ix, &ids)?;
    Ok(rows
        .into_iter()
        .map(|(entry, score)| {
            let hits = by_id.remove(&entry.id).unwrap_or_default();
            TopHit { entry, score, hits }
        })
        .collect())
}
