//! Selective fetch: hand the best hits to the download engine, and archive members to rvtree.
//! index/fetch.py.
//!
//! `select` is the question -- which entries score at least N, are files, and have not been
//! downloaded -- and [`run`] is the act. The act is injected through [`Engine`]: this module
//! does not link the download engine or rvtree, so the index stays dependency-light and
//! testable without a network. The program's binary supplies the real ones.
//!
//! A hit inside an archive is never downloaded whole: the archive is far larger than the
//! member, and rvtree reads the member with range requests. [`extract_dest`] decides where it
//! lands, and a member name is hostile input -- a path of '../../x' or an absolute path must
//! not leave the output directory -- so every component is sanitised and the result checked.

use crate::ingest::Ingester;
use crate::store::Index;
use pycompat::py_repr;
use rusqlite::{params, params_from_iter};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

/// A path component's longest length, in characters.
pub const MAX_COMPONENT: usize = 120;

/// One entry the fetch would take. For a member of an archive, `container_url` and `member`
/// are set and `url` is the archive's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub entry_id: i64,
    pub host: String,
    pub path: String,
    pub url: String,
    pub size: Option<i64>,
    pub score: i64,
    pub kind: String,
    pub source: String,
    pub container_url: Option<String>,
    pub member: Option<String>,
}

/// One URL's outcome from the download engine.
#[derive(Clone, Debug, Default)]
pub struct FetchResult {
    pub url: String,
    pub ok: bool,
    pub reason: Option<String>,
    /// The engine's custody record for the file, when it made one.
    pub custody: Option<Value>,
}

/// The program's download engine and extractor, handed to [`run`].
pub trait Engine {
    /// One result per URL. `preserve_path` mirrors each URL's directories under its host.
    fn download(&self, urls: &[String], preserve_path: bool) -> Result<Vec<FetchResult>, String>;
    /// Extract one member of `archive_url` to `dest`, bounded by `max_fetch_mib`.
    fn extract(
        &self,
        archive_url: &str,
        member: &str,
        dest: &Path,
        max_fetch_mib: i64,
    ) -> Result<bool, String>;
    /// Where extracted members land.
    fn out_dir(&self) -> String;
}

/// A fetch that could not finish: the engine's own error (a RuntimeError in the reference),
/// or what the reference lets escape as a ValueError or OSError.
#[derive(Debug)]
pub enum FetchError {
    Engine(String),
    Invalid(String),
    Io(io::Error),
    Db(rusqlite::Error),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Engine(m) | FetchError::Invalid(m) => f.write_str(m),
            FetchError::Io(e) => f.write_str(&pycompat::py_os_error(e)),
            FetchError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<io::Error> for FetchError {
    fn from(e: io::Error) -> FetchError {
        FetchError::Io(e)
    }
}

impl From<rusqlite::Error> for FetchError {
    fn from(e: rusqlite::Error) -> FetchError {
        FetchError::Db(e)
    }
}

/// What a fetch chose, and what came of it.
#[derive(Clone, Debug, Default)]
pub struct FetchSummary {
    pub selected: Vec<Candidate>,
    pub dry_run: bool,
    pub ok: i64,
    pub failed: i64,
    pub failures: Vec<String>,
}

/// The knobs `run` takes from the command line.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub min_score: i64,
    pub host: Option<String>,
    pub limit: Option<i64>,
    pub again: bool,
    pub dry_run: bool,
    pub max_fetch_mib: i64,
    /// The job the custody records are filed under; `fetch-<local time>` if None.
    pub job_id: Option<String>,
}

/// Files scoring at least `min_score`, best first, one per thing that would be fetched.
///
/// `limit` of None or 0 is no limit, as the reference's `if limit and ...` reads it.
pub fn select(
    ix: &Index,
    min_score: i64,
    host: Option<&str>,
    limit: Option<i64>,
    again: bool,
) -> rusqlite::Result<Vec<Candidate>> {
    let mut sql = String::from(
        "SELECT e.id, t.host, e.path, e.fetch_url, e.size, m.best, e.kind, e.source \
         FROM (SELECT entry_id, MAX(score) AS best FROM hits GROUP BY entry_id \
         HAVING best >= ?) m JOIN entries e ON e.id = m.entry_id \
         JOIN targets t ON t.id = e.target_id WHERE e.kind = 'file'",
    );
    let mut args: Vec<rusqlite::types::Value> = vec![min_score.into()];
    if let Some(host) = host.filter(|h| !h.is_empty()) {
        sql += " AND t.host = ?";
        args.push(host.to_string().into());
    }
    if !again {
        sql += " AND NOT EXISTS (SELECT 1 FROM downloads d WHERE d.entry_id = e.id)";
    }
    sql += " ORDER BY m.best DESC, t.host, e.path";
    let mut stmt = ix.conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;
    let mut chosen: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    for row in rows {
        let (eid, h, path, url, size, best, kind, source) = row?;
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            continue;
        };
        let (container_url, member) = match path.split_once("!/") {
            Some((_, member)) if source == "tree" => (Some(url.clone()), Some(member.to_string())),
            _ => (None, None),
        };
        // Two browse paths, one download URL: fetched once.
        let key = (url.clone(), member.clone());
        if !seen.insert(key) {
            continue;
        }
        chosen.push(Candidate {
            entry_id: eid,
            host: h,
            path,
            url,
            size,
            score: best,
            kind,
            source,
            container_url,
            member,
        });
        if limit.is_some_and(|l| l != 0 && chosen.len() as i64 >= l) {
            break;
        }
    }
    Ok(chosen)
}

/// `_component`: one path component, with what a file system will not take replaced.
fn component(text: &str) -> String {
    let replaced: String = text
        .chars()
        .map(|c| {
            if (c as u32) < 0x20
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    replaced
        .trim_matches(|c| c == '.' || c == ' ')
        .chars()
        .take(MAX_COMPONENT)
        .collect()
}

/// `_segments`: the safe components of a '/' or '\'-separated name.
fn segments(text: &str) -> Vec<String> {
    text.replace('\\', "/")
        .split('/')
        .filter(|p| !matches!(*p, "" | "." | ".."))
        .map(component)
        .filter(|p| !p.is_empty())
        .collect()
}

/// `os.path.join(base, *parts)` for parts that are non-empty and relative.
fn join(base: &str, parts: &[String]) -> String {
    let mut out = base.to_string();
    for part in parts {
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

/// `os.path.realpath`: every symbolic link resolved, the names that do not exist kept as
/// written. Used to check containment, so a link inside the output directory that points out
/// of it is caught.
pub fn realpath(path: &str) -> String {
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    let (resolved, _) = joinrealpath(String::new(), path, &mut seen);
    pycompat::normpath(&absolute(&resolved))
}

fn absolute(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        format!("{}/{path}", cwd.to_string_lossy())
    }
}

/// `posixpath.split`: the head without its trailing slashes (unless it is all slashes), and
/// the tail.
fn split_path(path: &str) -> (String, String) {
    let i = path.rfind('/').map_or(0, |i| i + 1);
    let (head, tail) = (&path[..i], &path[i..]);
    let head = if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/')
    } else {
        head
    };
    (head.to_string(), tail.to_string())
}

/// `posixpath._joinrealpath`. Returns the resolved path and whether it resolved cleanly.
fn joinrealpath(
    start: String,
    rest: &str,
    seen: &mut HashMap<String, Option<String>>,
) -> (String, bool) {
    let mut path = start;
    let mut rest = rest.to_string();
    if let Some(stripped) = rest.strip_prefix('/') {
        rest = stripped.to_string();
        path = "/".to_string();
    }
    while !rest.is_empty() {
        let (name, tail) = match rest.split_once('/') {
            Some((n, t)) => (n.to_string(), t.to_string()),
            None => (rest.clone(), String::new()),
        };
        rest = tail;
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            if path.is_empty() {
                path = "..".to_string();
            } else {
                let (head, last) = split_path(&path);
                path = if last == ".." {
                    join(&head, &["..".into(), "..".into()])
                } else {
                    head
                };
            }
            continue;
        }
        let newpath = join(&path, std::slice::from_ref(&name));
        let is_link = fs::symlink_metadata(&newpath).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link {
            path = newpath;
            continue;
        }
        if let Some(cached) = seen.get(&newpath).cloned() {
            match cached {
                Some(resolved) => {
                    path = resolved;
                    continue;
                }
                // A link that is still being resolved: a loop, left as written.
                None => return (join(&newpath, std::slice::from_ref(&rest)), false),
            }
        }
        seen.insert(newpath.clone(), None);
        let target = fs::read_link(&newpath)
            .map(|t| t.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (resolved, ok) = joinrealpath(path.clone(), &target, seen);
        if !ok {
            return (join(&resolved, std::slice::from_ref(&rest)), false);
        }
        seen.insert(newpath, Some(resolved.clone()));
        path = resolved;
    }
    (path, true)
}

/// Where an extracted member lands: under base/<host>/<archive>.members/<member path>.
///
/// Every component is sanitised, '.' and '..' are dropped, and the result is checked to be
/// inside `base_dir` -- so a hostile archive member name can never write outside the output
/// directory, whatever it says.
pub fn extract_dest(
    base_dir: &str,
    host: &str,
    container_path: &str,
    member: &str,
) -> Result<String, FetchError> {
    let mut parts = vec![{
        let h = component(host);
        if h.is_empty() {
            "unknown-host".to_string()
        } else {
            h
        }
    }];
    let mut archive = segments(
        container_path
            .split_once('!')
            .map_or(container_path, |(a, _)| a),
    );
    if let Some(last) = archive.last_mut() {
        last.push_str(".members");
    }
    if archive.is_empty() {
        archive.push("archive.members".into());
    }
    parts.extend(archive);
    let mut members = segments(member);
    if members.is_empty() {
        members.push("_unnamed".into());
    }
    parts.extend(members);
    let dest = join(base_dir, &parts);
    let root = realpath(base_dir);
    if !realpath(&dest).starts_with(&format!("{root}/")) {
        return Err(FetchError::Invalid(format!(
            "refusing an extraction path outside {base_dir}: {}",
            py_repr(&dest)
        )));
    }
    Ok(dest)
}

/// The SHA-256 of a file, or None if it cannot be read.
fn sha256_of(path: &Path) -> Option<String> {
    let mut fh = fs::File::open(path).ok()?;
    let mut digest = Sha256::new();
    let mut block = vec![0u8; 1 << 20];
    loop {
        let n = fh.read(&mut block).ok()?;
        if n == 0 {
            break;
        }
        digest.update(&block[..n]);
    }
    Some(
        digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// `time.strftime("fetch-%Y%m%d_%H%M%S")` in local time.
fn default_job_id() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as _;
    // SAFETY: localtime_r writes only into the tm it is given.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    let t = &tm;
    format!(
        "fetch-{:04}{:02}{:02}_{:02}{:02}{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}

/// Fetch what [`select`] chooses: files through the engine in one call, archive members
/// through its extractor one at a time, and the custody of each recorded and linked to its
/// entry, so the next fetch does not take it again.
pub fn run(ix: &Index, opts: &RunOptions, engine: &dyn Engine) -> Result<FetchSummary, FetchError> {
    let chosen = select(
        ix,
        opts.min_score,
        opts.host.as_deref(),
        opts.limit,
        opts.again,
    )?;
    let mut summary = FetchSummary {
        selected: chosen.clone(),
        dry_run: opts.dry_run,
        ..FetchSummary::default()
    };
    if opts.dry_run || chosen.is_empty() {
        return Ok(summary);
    }
    let job = opts
        .job_id
        .clone()
        .filter(|j| !j.is_empty())
        .unwrap_or_else(default_job_id);
    // Custody only: nothing here is scored.
    let mut ing = Ingester::custody_only(ix);

    let files: Vec<&Candidate> = chosen
        .iter()
        .filter(|c| c.container_url.is_none())
        .collect();
    if !files.is_empty() {
        let urls: Vec<String> = files.iter().map(|c| c.url.clone()).collect();
        let results = engine.download(&urls, true).map_err(FetchError::Engine)?;
        for res in results {
            if res.ok {
                summary.ok += 1;
                if let Some(custody) = &res.custody {
                    ing.apply(&job, "download.done", custody)?;
                }
            } else {
                summary.failed += 1;
                summary.failures.push(format!(
                    "{}: {}",
                    res.url,
                    res.reason.as_deref().unwrap_or("failed")
                ));
            }
        }
    }

    let out_dir = engine.out_dir();
    for cand in chosen.iter().filter(|c| c.container_url.is_some()) {
        let (Some(container), Some(member)) =
            (cand.container_url.as_deref(), cand.member.as_deref())
        else {
            continue;
        };
        let dest = extract_dest(&out_dir, &cand.host, &cand.path, member)?;
        if let Some(parent) = Path::new(&dest).parent() {
            fs::create_dir_all(parent)?;
        }
        let extracted = engine
            .extract(container, member, Path::new(&dest), opts.max_fetch_mib)
            .map_err(FetchError::Engine)?;
        if extracted {
            summary.ok += 1;
            if let Some(sha) = sha256_of(Path::new(&dest)) {
                let size = fs::metadata(&dest)?.len() as i64;
                ix.begin()?;
                ix.conn.execute(
                    "INSERT OR IGNORE INTO downloads(entry_id, url, sha256, size, job_id, custody_json) \
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        cand.entry_id,
                        format!("{container}!/{member}"),
                        sha,
                        size,
                        job,
                        extract_custody(&dest)
                    ],
                )?;
            }
        } else {
            summary.failed += 1;
            summary
                .failures
                .push(format!("{container} ({member}): extract failed"));
        }
    }
    ing.flush()?;
    Ok(summary)
}

/// The custody an extract leaves: `{"kind": "extract", "path": dest}` as `json.dumps` writes
/// it, with its spaces, since that is what the reference stores.
pub fn extract_custody(dest: &str) -> String {
    rvtree::pyjson::dumps(&json!({"kind": "extract", "path": dest}))
}
