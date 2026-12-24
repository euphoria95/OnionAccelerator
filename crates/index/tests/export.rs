//! Export of hits: the JSONL and CSV halves of tests/test_index_fetch_export.py, plus the file
//! rules (0600, no overwrite without force). The index is built with the ingester's rules.

mod common;

use common::{crawl_run, finish, hit, open, target_for, HOST_A, HOST_B};
use index::export::{self, ExportError};
use index::Index;
use std::os::unix::fs::PermissionsExt;

/// Three hosts' worth of hits: one key on HOST_A with a download, one payroll file, and one
/// entry on HOST_B that scores below the usual cut.
fn populated() -> common::Fixture {
    let fx = open();
    let ix = &fx.ix;
    crawl_run(
        ix,
        "run1",
        HOST_A,
        &[("/it/id_rsa", 1700), ("/hr/payroll_2024.xlsx", 40)],
        &["/"],
        "completed",
    );
    let r2 = crawl_run(
        ix,
        "run2",
        HOST_B,
        &[("/misc/notes.txt", 3)],
        &["/"],
        "completed",
    );
    finish(ix, r2, "2026-11-11T00:00:00Z", "completed");
    ix.conn
        .execute(
            "UPDATE targets SET label='Case 12', grp='tier-1', victim='Example Corp' WHERE host=?1",
            [HOST_A],
        )
        .unwrap();
    let key: i64 = ix
        .conn
        .query_row("SELECT id FROM entries WHERE path='/it/id_rsa'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let payroll: i64 = ix
        .conn
        .query_row(
            "SELECT id FROM entries WHERE path='/hr/payroll_2024.xlsx'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let notes: i64 = ix
        .conn
        .query_row(
            "SELECT id FROM entries WHERE path='/misc/notes.txt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    hit(
        ix,
        key,
        "credentials:ssh-private-key",
        90,
        "an SSH private key",
        Some((9, 15)),
    );
    hit(ix, payroll, "hr:payroll", 70, "payroll file", Some((4, 11)));
    hit(ix, payroll, "finance:x", 55, "a finance word", None);
    hit(ix, notes, "mail:notes", 5, "notes", None);
    ix.conn
        .execute(
            "INSERT INTO downloads(entry_id, url, sha256, size, etag, last_modified, job_id, \
             custody_json) VALUES (?1, 'http://alpha.test/it/id_rsa', ?2, 1700, 'e1', NULL, \
             'dl-1', '{}')",
            rusqlite::params![key, "cd".repeat(32)],
        )
        .unwrap();
    fx
}

fn export_text(ix: &Index, fmt: &str, min_score: i64, host: Option<&str>) -> (usize, String) {
    let mut buf = Vec::new();
    let count = export::export_hits(ix, fmt, &mut buf, min_score, host).unwrap();
    (count, String::from_utf8(buf).unwrap())
}

#[test]
fn jsonl_has_one_object_per_entry_in_the_reference_order_and_key_order() {
    let fx = populated();
    let (count, text) = export_text(&fx.ix, "jsonl", 5, None);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(count, lines.len());
    assert_eq!(count, 3, "{text}");
    let key = lines
        .iter()
        .find(|l| l.contains("\"path\": \"/it/id_rsa\""))
        .unwrap();
    assert!(key.starts_with(
        "{\"score\": 90, \"host\": \"alpha.test\", \"label\": \"Case 12\", \"group\": \"tier-1\", \
         \"victim\": \"Example Corp\", \"path\": \"/it/id_rsa\", \"size\": 1700, \"kind\": \"file\", \
         \"source\": \"crawl\", \"url\": null, \"first_run\": \"run1\", \"last_run\": \"run1\", \
         \"hits\": [{\"rule\": \"credentials:ssh-private-key\", \"score\": 90, \"reason\": \"an SSH \
         private key\", \"span\": [9, 15]}], \"downloads\": [{\"sha256\": \""
    ), "{key}");
    assert!(key.ends_with("\", \"size\": 1700, \"etag\": \"e1\", \"last_modified\": null, \"job_id\": \"dl-1\"}]}"), "{key}");
}

#[test]
fn a_download_appears_in_the_export_with_its_hash() {
    let fx = populated();
    let (_, text) = export_text(&fx.ix, "jsonl", 90, None);
    let key = text.lines().find(|l| l.contains("\"/it/id_rsa\"")).unwrap();
    assert!(
        key.contains(&format!("\"sha256\": \"{}\"", "cd".repeat(32))),
        "{key}"
    );
}

#[test]
fn export_filters_by_score_and_host_and_refuses_an_unknown_format() {
    let fx = populated();
    let (_, only_b) = export_text(&fx.ix, "jsonl", 1, Some(HOST_B));
    assert!(
        only_b
            .lines()
            .all(|l| l.contains("\"host\": \"bravo.test\"")),
        "{only_b}"
    );
    let (_, empty_host) = export_text(&fx.ix, "jsonl", 1, Some(""));
    assert_eq!(
        empty_host.lines().count(),
        export_text(&fx.ix, "jsonl", 1, None).0
    );
    let (count, _) = export_text(&fx.ix, "jsonl", 60, None);
    assert_eq!(count, 2, "only scores of 60 and above");
    let mut sink = Vec::new();
    match export::export_hits(&fx.ix, "stix", &mut sink, 1, None) {
        Err(e @ ExportError::UnknownFormat(_)) => assert_eq!(
            e.to_string(),
            "unknown export format 'stix'; choose from jsonl, csv"
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn csv_is_flat_with_the_reference_columns_and_quotes_awkward_paths() {
    let fx = open();
    let r = crawl_run(&fx.ix, "run1", HOST_A, &[], &["/"], "completed");
    let awkward = "/it/payroll \"Q3\", final\nline two.xlsx";
    let tid = target_for(&fx.ix, HOST_A);
    common::sight(
        &fx.ix,
        tid,
        r,
        awkward,
        "payroll \"Q3\", final\nline two.xlsx",
        Some(5),
        "file",
        "crawl",
    );
    let id: i64 = fx
        .ix
        .conn
        .query_row("SELECT id FROM entries WHERE path=?1", [awkward], |r| {
            r.get(0)
        })
        .unwrap();
    hit(&fx.ix, id, "hr:payroll", 70, "payroll \"file\"", None);
    let (_, text) = export_text(&fx.ix, "csv", 1, None);
    let mut lines = text.split('\n');
    assert_eq!(
        lines.next().unwrap(),
        "score,host,label,group,victim,path,size,kind,source,url,rules,reasons,first_run,last_run,sha256"
    );
    assert_eq!(
        lines.next().unwrap(),
        "70,alpha.test,,,,\"/it/payroll \"\"Q3\"\", final",
        "the newline splits the row, so the quoted field carries its own line break"
    );
    assert_eq!(
        lines.next().unwrap(),
        "line two.xlsx\",5,file,crawl,,hr:payroll,\"payroll \"\"file\"\"\",run1,run1,"
    );
}

#[test]
fn csv_cells_that_a_spreadsheet_would_run_as_formulas_are_defused() {
    for lead in ["=", "+", "-", "@", "\t", "\r"] {
        let evil = format!("{lead}HYPERLINK(\"http://x.test\",\"id_rsa\")");
        assert_eq!(export::defuse(&evil), format!("'{evil}"), "{lead:?}");
    }
    assert_eq!(export::defuse("plain"), "plain");
    assert_eq!(export::defuse(""), "");
}

#[test]
fn csv_defuses_a_label_and_leaves_ordinary_text_and_sizes_alone() {
    let fx = populated();
    fx.ix
        .conn
        .execute("UPDATE targets SET label='=cmd|x' WHERE host=?1", [HOST_A])
        .unwrap();
    let (_, text) = export_text(&fx.ix, "csv", 1, None);
    let row = text.lines().find(|l| l.contains(",/it/id_rsa,")).unwrap();
    assert!(row.starts_with("90,alpha.test,'=cmd|x,"), "{row}");
    let plain = text
        .lines()
        .find(|l| l.contains(",/hr/payroll_2024.xlsx,"))
        .unwrap();
    assert!(plain.contains(",40,file,crawl,,"), "{plain}");
}

#[test]
fn an_export_to_a_file_is_private_and_will_not_overwrite_without_force() {
    let fx = populated();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out").join("hits.jsonl");
    let out_str = out.to_string_lossy().into_owned();
    export::export_to_path(&fx.ix, "jsonl", &out_str, 50, None, false).unwrap();
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(out.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let before = std::fs::read(&out).unwrap();
    match export::export_to_path(&fx.ix, "jsonl", &out_str, 50, None, false) {
        Err(e) => assert_eq!(
            e.to_string(),
            format!("{out_str} exists; pass --force to overwrite it")
        ),
        Ok(_) => panic!("overwrote without force"),
    }
    assert_eq!(std::fs::read(&out).unwrap(), before);
    export::export_to_path(&fx.ix, "jsonl", &out_str, 50, None, true).unwrap();
    assert_eq!(
        std::fs::read(&out).unwrap(),
        before,
        "force writes the same bytes again"
    );
}

#[test]
fn a_forced_overwrite_makes_the_file_private_again() {
    let fx = populated();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("hits.csv");
    std::fs::write(&out, b"old\n").unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644)).unwrap();
    export::export_to_path(&fx.ix, "csv", out.to_str().unwrap(), 1, None, true).unwrap();
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(std::fs::read_to_string(&out)
        .unwrap()
        .starts_with("score,host,"));
}

#[test]
fn an_unknown_format_is_refused_before_anything_is_created() {
    let fx = populated();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("never").join("x.xml");
    match export::export_to_path(&fx.ix, "xml", out.to_str().unwrap(), 1, None, false) {
        Err(ExportError::UnknownFormat(f)) => assert_eq!(f, "xml"),
        other => panic!("{other:?}"),
    }
    assert!(!out.parent().unwrap().exists());
}
