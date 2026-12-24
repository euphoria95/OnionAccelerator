//! The index file: a private SQLite database in WAL mode, migrated on open. index/store.py.
//!
//! It records every path a leak site listed and what each matched, so it is evidence and is
//! treated as such: created 0600, in a directory made 0700 if it had to be made, *before*
//! SQLite sees it. SQLite gives the WAL and shared-memory files the main file's permissions,
//! so the order matters. A directory that already existed is the user's own and is left
//! alone; a file that already existed with looser permissions is tightened, with a warning.
//!
//! A file that is not an SQLite database, or one written by a newer version, is refused
//! before anything is changed.

use log::warn;
use pycompat::py_os_error;
use rusqlite::{Connection, OpenFlags};
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SQLITE_MAGIC: &[u8] = b"SQLite format 3\x00";

/// The schema, a migration a file. The text is the reference's to the byte: SQLite keeps it
/// in the database, and two programs that share one should find the same words there. What
/// each table is for is written down in index/store.py.
const MIGRATIONS: &[(i64, &str)] = &[(1, include_str!("schema/0001.sql"))];

pub const SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// The index cannot be opened, and says why, in the reference's words. Nothing was changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexStoreError(pub String);

impl std::fmt::Display for IndexStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IndexStoreError {}

/// Where the index lives when nobody says: `$ONIONACCELERATOR_INDEX`, else the user's data
/// directory, outside any repository.
pub fn default_index_path() -> String {
    default_index_path_in(|name| std::env::var(name).ok())
}

/// [`default_index_path`] for a given environment.
pub fn default_index_path_in(env: impl Fn(&str) -> Option<String>) -> String {
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    let home = env("HOME");
    if let Some(explicit) = set("ONIONACCELERATOR_INDEX") {
        return abspath(&expanduser(&explicit, home.as_deref()));
    }
    let base = set("XDG_DATA_HOME").unwrap_or_else(|| {
        format!(
            "{}/.local/share",
            expanduser("~", home.as_deref()).trim_end_matches('/')
        )
    });
    format!("{}/onionaccelerator/index.db", base.trim_end_matches('/'))
}

/// `os.path.expanduser`, for the calling user's own `~` only.
fn expanduser(path: &str, home: Option<&str>) -> String {
    match (path.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            let joined = format!("{}{rest}", home.trim_end_matches('/'));
            if joined.is_empty() {
                "/".into()
            } else {
                joined
            }
        }
        _ => path.to_string(),
    }
}

/// `os.path.abspath`: absolute and tidied, without asking the disk about links.
pub fn abspath(path: &str) -> String {
    if path.starts_with('/') {
        return pycompat::normpath(path);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    pycompat::normpath(&format!("{}/{path}", cwd.to_string_lossy()))
}

/// Now, in UTC to the second: the stamp every record carries.
pub fn now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = rvtree::util::utc_parts(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn is_sqlite(path: &str) -> Result<bool, IndexStoreError> {
    let mut head = Vec::new();
    fs::File::open(path)
        .and_then(|fh| fh.take(16).read_to_end(&mut head))
        .map_err(|e| {
            IndexStoreError(format!(
                "cannot read {path}: {}: {}",
                py_os_error(&e),
                pycompat::py_repr(path)
            ))
        })?;
    Ok(head.is_empty() || head == SQLITE_MAGIC)
}

/// The newest migration the file records, read without being able to change it.
fn recorded_version(path: &str) -> i64 {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|conn| newest_migration(&conn))
        .unwrap_or(0)
}

fn newest_migration(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )
}

/// An open index.
///
/// The reference's sqlite3 module opens a transaction by itself before the first change and
/// holds it until `commit()`. SQLite on its own commits every statement, which over a million
/// rows is a million disk syncs, so writers here say so: [`Index::begin`] before a batch,
/// [`Index::commit`] after it. What is still open when the index is dropped is committed, as
/// the reference's `close()` does.
pub struct Index {
    pub conn: Connection,
    pub path: String,
}

impl Index {
    pub fn open(path: Option<&str>) -> Result<Index, IndexStoreError> {
        let path = match path.filter(|p| !p.is_empty()) {
            Some(p) => abspath(p),
            None => abspath(&default_index_path()),
        };
        let cannot =
            |e: std::io::Error| IndexStoreError(format!("cannot open {path}: {}", py_os_error(&e)));
        if let Some(parent) = Path::new(&path).parent().filter(|p| !p.is_dir()) {
            DirBuilder::new()
                .recursive(true)
                .mode(0o777)
                .create(parent)
                .and_then(|()| fs::set_permissions(parent, Permissions::from_mode(0o700)))
                .map_err(cannot)?;
        }
        if Path::new(&path).exists() {
            if !is_sqlite(&path)? {
                return Err(IndexStoreError(format!(
                    "{path} exists and is not an SQLite database; refusing to use or overwrite \
                     it. Choose another --index."
                )));
            }
            let recorded = recorded_version(&path);
            if recorded > SCHEMA_VERSION {
                return Err(IndexStoreError(format!(
                    "{path} was written by a newer OnionAccelerator (schema {recorded}, this one \
                     understands {SCHEMA_VERSION}); upgrade rather than open it."
                )));
            }
            let mode = fs::metadata(&path).map_err(cannot)?.permissions().mode();
            if mode & 0o077 != 0 {
                warn!("tightening {path} to 0600: it was readable by other users");
                fs::set_permissions(&path, Permissions::from_mode(0o600)).map_err(cannot)?;
            }
        } else {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(cannot)?;
        }
        // No CREATE: the file is there, private, and SQLite is not to make another.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)
            .map_err(|e| IndexStoreError(format!("cannot open {path}: {e}")))?;
        prepare(&conn)
            .map_err(|e| IndexStoreError(format!("{path} is not a usable index: {e}")))?;
        Ok(Index { conn, path })
    }

    pub fn version(&self) -> rusqlite::Result<i64> {
        newest_migration(&self.conn)
    }

    /// Open a transaction, unless one is open already.
    pub fn begin(&self) -> rusqlite::Result<()> {
        if self.conn.is_autocommit() {
            self.conn.execute_batch("BEGIN")?;
        }
        Ok(())
    }

    /// Commit the open transaction, if there is one.
    pub fn commit(&self) -> rusqlite::Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("COMMIT")?;
        }
        Ok(())
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        let _ = self.commit();
    }
}

fn prepare(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL;")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at \
         TEXT NOT NULL)",
    )?;
    let have = newest_migration(conn)?;
    for (version, script) in MIGRATIONS.iter().filter(|(v, _)| *v > have) {
        // One transaction per migration: a failure leaves the schema at the version before
        // it, never half of one.
        let applied = conn.execute_batch(&format!(
            "BEGIN;\n{script}\nINSERT INTO schema_migrations(version, applied_at) VALUES \
             ({version}, '{}');\nCOMMIT;",
            now()
        ));
        if applied.is_err() && !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        applied?;
    }
    Ok(())
}
