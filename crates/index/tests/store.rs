//! tests/test_index_store.py: where the file lives, who can read it, and what shape it has.

use index::store::{default_index_path_in, SCHEMA_VERSION};
use index::Index;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn mode(path: impl AsRef<Path>) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn chmod(path: impl AsRef<Path>, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn open(path: &Path) -> Index {
    Index::open(path.to_str()).unwrap()
}

fn refused(path: &Path) -> String {
    match Index::open(path.to_str()) {
        Ok(_) => panic!("{} was opened", path.display()),
        Err(e) => e.to_string(),
    }
}

fn text(ix: &Index, sql: &str) -> Vec<String> {
    let mut stmt = ix.conn.prepare(sql).unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn the_default_path_is_the_users_data_directory_unless_the_environment_says() {
    let with = |vars: &'static [(&str, &str)]| {
        default_index_path_in(move |name| {
            let found = vars.iter().find(|(k, _)| *k == name);
            found.map(|(_, v)| v.to_string())
        })
    };
    assert_eq!(
        with(&[("HOME", "/h"), ("XDG_DATA_HOME", "/xdg")]),
        "/xdg/onionaccelerator/index.db"
    );
    assert_eq!(
        with(&[("HOME", "/h"), ("XDG_DATA_HOME", "")]),
        "/h/.local/share/onionaccelerator/index.db"
    );
    assert_eq!(
        with(&[("HOME", "/h"), ("ONIONACCELERATOR_INDEX", "~/a/../mine.db")]),
        "/h/mine.db"
    );
}

#[test]
fn the_file_is_private_from_the_moment_it_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("new/dir/index.db");
    let ix = open(&path);
    ix.conn
        .execute("INSERT INTO targets(host) VALUES ('x.test')", [])
        .unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    for sidecar in ["index.db-wal", "index.db-shm"] {
        assert_eq!(mode(path.with_file_name(sidecar)), 0o600, "{sidecar}");
    }
}

#[test]
fn a_looser_existing_file_is_tightened_and_the_users_directory_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    chmod(tmp.path(), 0o755);
    let path = tmp.path().join("index.db");
    fs::write(&path, b"").unwrap();
    chmod(&path, 0o644);
    drop(open(&path));
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(tmp.path()), 0o755);
}

#[test]
fn wal_foreign_keys_fts5_and_every_table_are_there() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = open(&tmp.path().join("i.db"));
    assert_eq!(text(&ix, "PRAGMA journal_mode"), ["wal"]);
    let on: i64 = ix
        .conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(on, 1);
    assert!(text(
        &ix,
        "SELECT path FROM entries_fts WHERE entries_fts MATCH 'x'"
    )
    .is_empty());
    let tables = text(&ix, "SELECT name FROM sqlite_master WHERE type = 'table'");
    for table in [
        "runs",
        "targets",
        "entries",
        "entry_versions",
        "hits",
        "downloads",
        "run_targets",
        "schema_migrations",
        "entries_fts",
    ] {
        assert!(tables.iter().any(|t| t == table), "{table}");
    }
}

#[test]
fn opening_twice_applies_each_migration_once() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("i.db");
    let applied = |ix: &Index| {
        text(
            ix,
            "SELECT version || ' ' || applied_at FROM schema_migrations",
        )
    };
    let first = applied(&open(&path));
    assert_eq!(first.len() as i64, SCHEMA_VERSION);
    let again = open(&path);
    assert_eq!(applied(&again), first);
    assert_eq!(again.version().unwrap(), SCHEMA_VERSION);
}

#[test]
fn a_newer_database_and_a_file_that_is_none_are_refused_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let newer = tmp.path().join("i.db");
    open(&newer)
        .conn
        .execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (999, 'x')",
            [],
        )
        .unwrap();
    let notes = tmp.path().join("notes.txt");
    fs::write(
        &notes,
        "my notes, not a database, and not mine to touch\n".repeat(30),
    )
    .unwrap();
    chmod(&notes, 0o644);
    for (path, why) in [(&newer, "newer"), (&notes, "not an SQLite database")] {
        let before = fs::read(path).unwrap();
        let said = refused(path);
        assert!(said.contains(why), "{said}");
        assert_eq!(fs::read(path).unwrap(), before);
    }
    assert_eq!(mode(&notes), 0o644);
}

#[test]
fn a_reader_is_not_blocked_by_a_writer_and_dropping_commits() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("i.db");
    let writer = open(&path);
    let add = |host: &str| {
        writer
            .conn
            .execute("INSERT INTO targets(host) VALUES (?1)", [host])
            .unwrap()
    };
    add("a.test");
    writer.begin().unwrap();
    add("b.test");
    assert_eq!(text(&open(&path), "SELECT host FROM targets"), ["a.test"]);
    drop(writer);
    assert_eq!(
        text(&open(&path), "SELECT host FROM targets ORDER BY id"),
        ["a.test", "b.test"]
    );
}
