//! Hits out of the index: JSONL for machines, CSV for people. Port of index/export.py.
//!
//! Both carry the same facts per entry: score, where it is, who it is about, which rules fired
//! and why, which runs saw it, and the SHA-256 of anything downloaded. JSONL keeps the hits as
//! a list; CSV flattens them to `rules` and `reasons` columns.
//!
//! CSV cells are defused. A cell beginning with = + - @ (or a tab or carriage return) is a
//! formula to a spreadsheet, and every path in this index was written by the server being
//! investigated. Such cells get an apostrophe in front, which spreadsheets read as "this is
//! text". JSONL is not touched: its consumer is a program.
//!
//! The file is created 0600 and not overwritten without `force`: an export is evidence too.
//!
//! The bytes match the reference's: the JSON keys come out in the same order with the same
//! separators, and the CSV quoting is Python's `csv` module's (QUOTE_MINIMAL, "\n" line ends).

use crate::query::{self, EntryRow, TopHit};
use crate::store::{abspath, Index};
use pycompat::{py_os_error, py_repr};
use rusqlite::params_from_iter;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const FORMATS: [&str; 2] = ["jsonl", "csv"];
pub const CSV_COLUMNS: [&str; 15] = [
    "score",
    "host",
    "label",
    "group",
    "victim",
    "path",
    "size",
    "kind",
    "source",
    "url",
    "rules",
    "reasons",
    "first_run",
    "last_run",
    "sha256",
];
const FORMULA_LEADERS: [char; 6] = ['=', '+', '-', '@', '\t', '\r'];

/// An export that could not be written, with the reference's words for why.
#[derive(Debug)]
pub enum ExportError {
    /// The format name is not one of `FORMATS`.
    UnknownFormat(String),
    /// The file exists and `force` was not given.
    Exists(String),
    /// The file, its directory, or the write failed; the text is Python's OSError text.
    Io(String),
    /// The database failed.
    Db(rusqlite::Error),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportError::UnknownFormat(fmt) => write!(
                f,
                "unknown export format {}; choose from {}",
                py_repr(fmt),
                FORMATS.join(", ")
            ),
            ExportError::Exists(path) => write!(f, "{path} exists; pass --force to overwrite it"),
            ExportError::Io(message) => write!(f, "{message}"),
            ExportError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<rusqlite::Error> for ExportError {
    fn from(e: rusqlite::Error) -> Self {
        ExportError::Db(e)
    }
}

/// One download of an entry, as the export carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Download {
    pub sha256: String,
    pub size: Option<i64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub job_id: String,
}

/// The formula guard: a cell a spreadsheet would run as a formula gets an apostrophe in front.
pub fn defuse(value: &str) -> String {
    if value.starts_with(FORMULA_LEADERS) {
        format!("'{value}")
    } else {
        value.to_string()
    }
}

fn check_format(fmt: &str) -> Result<(), ExportError> {
    if FORMATS.contains(&fmt) {
        Ok(())
    } else {
        Err(ExportError::UnknownFormat(fmt.to_string()))
    }
}

/// Every download of each of `entry_ids`, in id order. Each id has a key, even with none.
/// The ids go to SQLite in chunks of 500, as `query::hits_for` does.
fn downloads_for(ix: &Index, entry_ids: &[i64]) -> rusqlite::Result<HashMap<i64, Vec<Download>>> {
    let mut out: HashMap<i64, Vec<Download>> =
        entry_ids.iter().map(|&id| (id, Vec::new())).collect();
    for chunk in entry_ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT entry_id, sha256, size, etag, last_modified, job_id FROM downloads \
             WHERE entry_id IN ({marks}) ORDER BY id"
        );
        let mut stmt = ix.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Download {
                    sha256: r.get(1)?,
                    size: r.get(2)?,
                    etag: r.get(3)?,
                    last_modified: r.get(4)?,
                    job_id: r.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (entry_id, download) = row?;
            out.entry(entry_id).or_default().push(download);
        }
    }
    Ok(out)
}

/// A JSON string as Python's `json.dumps(ensure_ascii=False)` writes it: quotes and backslashes
/// escaped, control characters below 0x20 escaped, everything else as it is.
fn json_string(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_opt_string(out: &mut String, s: Option<&str>) {
    match s {
        Some(s) => json_string(out, s),
        None => out.push_str("null"),
    }
}

fn json_opt_int(out: &mut String, n: Option<i64>) {
    match n {
        Some(n) => out.push_str(&n.to_string()),
        None => out.push_str("null"),
    }
}

/// One JSONL line for an entry, keys in the reference's order.
fn json_line(out: &mut String, e: &TopHit, downloads: &[Download]) {
    let row: &EntryRow = &e.entry;
    out.push_str("{\"score\": ");
    out.push_str(&e.score.to_string());
    out.push_str(", \"host\": ");
    json_string(out, &row.host);
    out.push_str(", \"label\": ");
    json_opt_string(out, row.label.as_deref());
    out.push_str(", \"group\": ");
    json_opt_string(out, row.group.as_deref());
    out.push_str(", \"victim\": ");
    json_opt_string(out, row.victim.as_deref());
    out.push_str(", \"path\": ");
    json_string(out, &row.path);
    out.push_str(", \"size\": ");
    json_opt_int(out, row.size);
    out.push_str(", \"kind\": ");
    json_string(out, &row.kind);
    out.push_str(", \"source\": ");
    json_string(out, &row.source);
    out.push_str(", \"url\": ");
    json_opt_string(out, row.url.as_deref());
    out.push_str(", \"first_run\": ");
    json_string(out, &row.first_run);
    out.push_str(", \"last_run\": ");
    json_string(out, &row.last_run);
    out.push_str(", \"hits\": [");
    for (i, h) in e.hits.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"rule\": ");
        json_string(out, &h.rule);
        out.push_str(", \"score\": ");
        out.push_str(&h.score.to_string());
        out.push_str(", \"reason\": ");
        json_string(out, &h.reason);
        out.push_str(", \"span\": [");
        json_opt_int(out, h.span.0);
        out.push_str(", ");
        json_opt_int(out, h.span.1);
        out.push_str("]}");
    }
    out.push_str("], \"downloads\": [");
    for (i, d) in downloads.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str("{\"sha256\": ");
        json_string(out, &d.sha256);
        out.push_str(", \"size\": ");
        json_opt_int(out, d.size);
        out.push_str(", \"etag\": ");
        json_opt_string(out, d.etag.as_deref());
        out.push_str(", \"last_modified\": ");
        json_opt_string(out, d.last_modified.as_deref());
        out.push_str(", \"job_id\": ");
        json_string(out, &d.job_id);
        out.push('}');
    }
    out.push_str("]}\n");
}

/// One CSV field, quoted the way Python's `csv` module quotes under QUOTE_MINIMAL: only when it
/// holds the delimiter, the quote character, or a line break, with embedded quotes doubled.
fn csv_field(out: &mut String, value: &str) {
    if value.contains([',', '"', '\n', '\r']) {
        out.push('"');
        out.push_str(&value.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(value);
    }
}

fn csv_row(out: &mut String, cells: &[String]) {
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        csv_field(out, &defuse(cell));
    }
    out.push('\n');
}

/// Write every entry scoring at least `min_score`, best first, to `out`. Returns how many.
/// `host`, when given and not empty, limits the export to that host.
pub fn export_hits<W: Write + ?Sized>(
    ix: &Index,
    fmt: &str,
    out: &mut W,
    min_score: i64,
    host: Option<&str>,
) -> Result<usize, ExportError> {
    check_format(fmt)?;
    let entries = query::top_hits(ix, min_score, 0, host)?;
    let ids: Vec<i64> = entries.iter().map(|e| e.entry.id).collect();
    let mut downloads = downloads_for(ix, &ids)?;
    let mut text = String::new();
    if fmt == "csv" {
        csv_row(
            &mut text,
            &CSV_COLUMNS
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>(),
        );
    }
    for e in &entries {
        let got = downloads.remove(&e.entry.id).unwrap_or_default();
        if fmt == "csv" {
            let row = &e.entry;
            let rules: Vec<&str> = e.hits.iter().map(|h| h.rule.as_str()).collect();
            let reasons: Vec<&str> = e.hits.iter().map(|h| h.reason.as_str()).collect();
            let sha = got.first().map(|d| d.sha256.clone()).unwrap_or_default();
            csv_row(
                &mut text,
                &[
                    e.score.to_string(),
                    row.host.clone(),
                    row.label.clone().unwrap_or_default(),
                    row.group.clone().unwrap_or_default(),
                    row.victim.clone().unwrap_or_default(),
                    row.path.clone(),
                    row.size.map(|n| n.to_string()).unwrap_or_default(),
                    row.kind.clone(),
                    row.source.clone(),
                    row.url.clone().unwrap_or_default(),
                    rules.join("; "),
                    reasons.join("; "),
                    row.first_run.clone(),
                    row.last_run.clone(),
                    sha,
                ],
            );
        } else {
            json_line(&mut text, e, &got);
        }
        if text.len() >= 1 << 16 {
            out.write_all(text.as_bytes())
                .map_err(|e| ExportError::Io(py_os_error(&e)))?;
            text.clear();
        }
    }
    out.write_all(text.as_bytes())
        .map_err(|e| ExportError::Io(py_os_error(&e)))?;
    Ok(entries.len())
}

/// Export to a new 0600 file at `path`. An existing file is an error unless `force`, which
/// truncates it. The parent directory is made, 0700, if it does not exist.
pub fn export_to_path(
    ix: &Index,
    fmt: &str,
    path: &str,
    min_score: i64,
    host: Option<&str>,
    force: bool,
) -> Result<usize, ExportError> {
    check_format(fmt)?;
    let full = abspath(path);
    if let Some(parent) = Path::new(&full).parent() {
        if !parent.is_dir() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ExportError::Io(format!(
                    "{}: {}",
                    py_os_error(&e),
                    py_repr(&parent.to_string_lossy())
                ))
            })?;
            // Only the directory that was made is private, as `os.makedirs` leaves it.
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut opts = OpenOptions::new();
    opts.write(true).mode(0o600);
    if force {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(ExportError::Exists(path.to_string()))
        }
        Err(e) => {
            return Err(ExportError::Io(format!(
                "{}: {}",
                py_os_error(&e),
                py_repr(path)
            )))
        }
    };
    // The mode the file was made with is subject to the umask and, with `force`, to whatever
    // it had before; the reference fchmods it to 0600 either way.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| ExportError::Io(py_os_error(&e)))?;
    let mut writer = BufWriter::new(file);
    let count = export_hits(ix, fmt, &mut writer, min_score, host)?;
    writer
        .flush()
        .map_err(|e| ExportError::Io(py_os_error(&e)))?;
    Ok(count)
}
