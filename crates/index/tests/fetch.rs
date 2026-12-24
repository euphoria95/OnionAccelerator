//! The fetch half of tests/test_index_fetch_export.py: selection, the act of fetching through
//! an injected engine, and where extracted members may land. Export is ported with the rest
//! of the reading side.
//!
//! The engine is a recorder: nothing here reaches a network.

mod support;

use index::fetch::{extract_dest, run, select, Engine, FetchResult, RunOptions};
use index::ingest::{ingest_dir, ingest_ndjson, Ingester};
use index::rules::load_rules;
use index::store::Index;
use serde_json::json;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use support::*;

const ARCHIVE: &str = "http://alpha.test/dumps/backup.7z";

/// Stands in for the engine and for rvtree: records calls, returns scripted results.
#[derive(Default)]
struct Recorder {
    fail: Vec<String>,
    downloads: RefCell<Vec<(Vec<String>, bool)>>,
    extracts: RefCell<Vec<(String, String, PathBuf, i64)>>,
    out: String,
}

impl Recorder {
    fn new(fail: &[&str]) -> Recorder {
        Recorder {
            fail: fail.iter().map(|s| s.to_string()).collect(),
            out: String::new(),
            ..Recorder::default()
        }
    }
}

impl Engine for Recorder {
    fn download(&self, urls: &[String], preserve_path: bool) -> Result<Vec<FetchResult>, String> {
        self.downloads
            .borrow_mut()
            .push((urls.to_vec(), preserve_path));
        Ok(urls
            .iter()
            .map(|url| {
                let ok = !self.fail.contains(url);
                FetchResult {
                    url: url.clone(),
                    ok,
                    reason: (!ok).then(|| "refused".to_string()),
                    custody: ok.then(|| {
                        json!({"kind": "custody", "job_id": "dl-9", "url": url, "size": 7,
                               "sha256": "cd".repeat(32), "etag": "\"e\"", "last_modified": null})
                    }),
                }
            })
            .collect())
    }

    fn extract(
        &self,
        archive_url: &str,
        member: &str,
        dest: &Path,
        max_fetch_mib: i64,
    ) -> Result<bool, String> {
        self.extracts.borrow_mut().push((
            archive_url.to_string(),
            member.to_string(),
            dest.to_path_buf(),
            max_fetch_mib,
        ));
        if self.fail.iter().any(|f| f == archive_url) {
            return Ok(false);
        }
        // What rvtree would write: the member's bytes, in the destination.
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(dest, b"member bytes").unwrap();
        Ok(true)
    }

    fn out_dir(&self) -> String {
        self.out.clone()
    }
}

fn populated(dir: &Path) -> Index {
    let ix = Index::open(Some(dir.join("idx").join("index.db").to_str().unwrap())).unwrap();
    let rules = load_rules(None, &[]).unwrap();
    ingest_dir(
        &ix,
        write_crawl_dir(
            dir,
            "run1",
            HOST_A,
            &[
                f("/it/id_rsa", Some(1700)),
                f("/hr/payroll_2024.xlsx", Some(5000)),
                f("/pub/holiday.jpg", Some(9)),
                f("/mail/archive.pst", Some(99)),
            ],
            &[],
            "completed",
            0,
        )
        .to_str()
        .unwrap(),
        &rules,
    )
    .unwrap();
    ingest_dir(
        &ix,
        write_crawl_dir(
            dir,
            "run2",
            HOST_B,
            &[f("/vpn/client.ovpn", Some(300))],
            &[],
            "completed",
            1000,
        )
        .to_str()
        .unwrap(),
        &rules,
    )
    .unwrap();
    let nd = write_ndjson(
        &dir.join("t.nd"),
        &tree_entries(&[
            ("db/prod_dump.sql", Some(77), "file"),
            ("docs/readme.txt", Some(3), "file"),
        ]),
    );
    ingest_ndjson(
        &ix,
        nd.to_str().unwrap(),
        ARCHIVE,
        Some("tree1"),
        &rules,
        None,
        None,
    )
    .unwrap();
    ix
}

fn paths(chosen: &[index::fetch::Candidate]) -> Vec<String> {
    chosen.iter().map(|c| c.path.clone()).collect()
}

fn opts(min_score: i64) -> RunOptions {
    RunOptions {
        min_score,
        max_fetch_mib: 64,
        job_id: Some("fetch-test".into()),
        ..RunOptions::default()
    }
}

// ----------------------------------------------------------------------- selection

#[test]
fn selection_is_files_at_or_above_the_score_best_first() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let chosen = select(&ix, 50, None, None, false).unwrap();
    let scores: Vec<i64> = chosen.iter().map(|c| c.score).collect();
    let mut sorted = scores.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(scores, sorted);
    let p = paths(&chosen);
    assert!(p.contains(&"/it/id_rsa".to_string()) && !p.contains(&"/pub/holiday.jpg".to_string()));
    assert!(
        chosen.iter().all(|c| c.kind == "file"),
        "a directory cannot be fetched"
    );
}

#[test]
fn a_higher_threshold_selects_fewer() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let low: Vec<String> = paths(&select(&ix, 1, None, None, false).unwrap());
    let high: Vec<String> = paths(&select(&ix, 90, None, None, false).unwrap());
    assert!(high.len() < low.len());
    assert!(high.iter().all(|p| low.contains(p)));
    assert!(high.contains(&"/it/id_rsa".to_string()));
}

#[test]
fn selection_can_be_narrowed_to_a_target_and_a_count() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let only_b = select(&ix, 1, Some(HOST_B), None, false).unwrap();
    assert!(only_b.iter().all(|c| c.host == HOST_B));
    assert_eq!(paths(&only_b), vec!["/vpn/client.ovpn"]);
    assert_eq!(select(&ix, 1, None, Some(2), false).unwrap().len(), 2);
    assert_eq!(
        select(&ix, 1, None, Some(0), false).unwrap().len(),
        select(&ix, 1, None, None, false).unwrap().len(),
        "a limit of 0 is no limit"
    );
}

#[test]
fn an_entry_already_downloaded_is_not_fetched_again_unless_asked() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    {
        let rules = load_rules(None, &[]).unwrap();
        let mut ing = Ingester::new(&ix, &rules);
        ing.apply(
            "dl-1",
            "download.done",
            &json!({"kind": "custody", "job_id": "dl-1", "size": 1700,
                    "url": format!("http://{HOST_A}/it/id_rsa"), "sha256": "ab".repeat(32)}),
        )
        .unwrap();
        ing.flush().unwrap();
    }
    assert!(!paths(&select(&ix, 1, None, None, false).unwrap()).contains(&"/it/id_rsa".to_string()));
    assert!(paths(&select(&ix, 1, None, None, true).unwrap()).contains(&"/it/id_rsa".to_string()));
}

#[test]
fn an_archive_member_is_selected_as_an_extract_of_its_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let chosen = select(&ix, 1, None, None, false).unwrap();
    let member = chosen
        .iter()
        .find(|c| c.path.ends_with("prod_dump.sql"))
        .unwrap();
    assert_eq!(member.source, "tree");
    assert_eq!(member.container_url.as_deref(), Some(ARCHIVE));
    assert_eq!(member.member.as_deref(), Some("db/prod_dump.sql"));
}

#[test]
fn two_entries_with_one_fetch_url_are_fetched_once() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = Index::open(Some(
        tmp.path().join("idx").join("index.db").to_str().unwrap(),
    ))
    .unwrap();
    let twin = vec![
        file_record_at(
            HOST_A,
            "/view/id_rsa",
            Some(1),
            DEFAULT_MTIME,
            0,
            Some(&format!("http://{HOST_A}/get?f=1")),
        ),
        file_record_at(
            HOST_A,
            "/other/id_rsa",
            Some(1),
            DEFAULT_MTIME,
            0,
            Some(&format!("http://{HOST_A}/get?f=1")),
        ),
    ];
    ingest_dir(
        &ix,
        write_crawl_dir(tmp.path(), "run1", HOST_A, &[], &twin, "completed", 0)
            .to_str()
            .unwrap(),
        &load_rules(None, &[]).unwrap(),
    )
    .unwrap();
    let urls: Vec<String> = select(&ix, 1, None, None, false)
        .unwrap()
        .into_iter()
        .map(|c| c.url)
        .collect();
    assert_eq!(urls, vec![format!("http://{HOST_A}/get?f=1")]);
}

// ----------------------------------------------------------------------- running it

#[test]
fn a_dry_run_selects_and_calls_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let rec = Recorder::new(&[]);
    let plan = run(
        &ix,
        &RunOptions {
            dry_run: true,
            ..opts(50)
        },
        &rec,
    )
    .unwrap();
    assert!(plan.dry_run && !plan.selected.is_empty());
    assert!(rec.downloads.borrow().is_empty() && rec.extracts.borrow().is_empty());
}

#[test]
fn files_go_to_the_engine_in_one_call_and_archive_members_to_extract() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let mut rec = Recorder::new(&[]);
    rec.out = tmp.path().join("dl").to_str().unwrap().to_string();
    let summary = run(
        &ix,
        &RunOptions {
            max_fetch_mib: 256,
            ..opts(50)
        },
        &rec,
    )
    .unwrap();
    let downloads = rec.downloads.borrow();
    assert_eq!(downloads.len(), 1);
    let (urls, preserve) = &downloads[0];
    assert!(urls.contains(&format!("http://{HOST_A}/it/id_rsa")));
    assert!(urls.contains(&format!("http://{HOST_B}/vpn/client.ovpn")));
    assert!(*preserve, "fetch always preserves the path");
    let extracts: Vec<(String, i64)> = rec
        .extracts
        .borrow()
        .iter()
        .map(|e| (e.1.clone(), e.3))
        .collect();
    assert_eq!(extracts, vec![("db/prod_dump.sql".to_string(), 256)]);
    assert_eq!(summary.ok as usize, urls.len() + 1);
    assert_eq!(summary.failed, 0);
}

#[test]
fn custody_is_recorded_and_linked_so_the_entry_is_not_fetched_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let mut rec = Recorder::new(&[]);
    rec.out = tmp.path().join("dl").to_str().unwrap().to_string();
    run(&ix, &opts(50), &rec).unwrap();
    let linked = rows(
        &ix,
        "SELECT e.path, d.sha256, d.job_id FROM downloads d JOIN entries e ON e.id=d.entry_id ORDER BY e.path",
    );
    assert!(
        linked.contains(&vec![
            json!("/it/id_rsa"),
            json!("cd".repeat(32)),
            json!("dl-9")
        ]),
        "{linked:?}"
    );
    let again = Recorder::new(&[]);
    run(&ix, &opts(50), &again).unwrap();
    let fetched: Vec<String> = again
        .downloads
        .borrow()
        .iter()
        .flat_map(|(u, _)| u.clone())
        .collect();
    assert!(!fetched.contains(&format!("http://{HOST_A}/it/id_rsa")));
}

#[test]
fn a_failure_is_counted_and_does_not_stop_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let ix = populated(tmp.path());
    let rec = Recorder::new(&[&format!("http://{HOST_A}/it/id_rsa"), ARCHIVE]);
    let mut rec = rec;
    rec.out = tmp.path().join("dl").to_str().unwrap().to_string();
    let summary = run(&ix, &opts(50), &rec).unwrap();
    assert_eq!(summary.failed, 2);
    assert!(summary.ok >= 1);
    assert!(summary
        .failures
        .iter()
        .any(|f| f.starts_with(&format!("http://{HOST_A}/it/id_rsa"))));
}

#[test]
fn extract_destinations_stay_inside_the_output_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("dl");
    let base_s = base.to_str().unwrap();
    let real_base = index::fetch::realpath(base_s);
    for member in [
        "../../etc/passwd",
        "/abs/path",
        "a/../../b",
        "a\\..\\..\\b",
        "x\u{0}y",
        "..",
        ".",
        "",
        "C:/windows/x",
    ] {
        let member = if member.is_empty() { "empty" } else { member };
        let dest = extract_dest(base_s, HOST_A, "/dumps/backup.7z", member).unwrap();
        let real = index::fetch::realpath(&dest);
        assert!(
            real == real_base || real.starts_with(&format!("{real_base}/")),
            "{member:?} -> {dest} ({real})"
        );
        assert!(dest.split('/').map(str::len).max().unwrap() <= 255);
    }
    let long = format!("a/{}", "b".repeat(400));
    let dest = extract_dest(base_s, HOST_A, "/dumps/backup.7z", &long).unwrap();
    assert!(dest.split('/').map(str::len).max().unwrap() <= 255);
}

#[test]
fn an_archive_url_with_a_hostile_path_cannot_escape_either() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("dl");
    let base_s = base.to_str().unwrap();
    let dest = extract_dest(base_s, "evil.test", "/../../outside/x.7z", "m.txt").unwrap();
    assert!(
        index::fetch::realpath(&dest).starts_with(&format!("{}/", index::fetch::realpath(base_s)))
    );
}

#[test]
fn a_symlink_inside_the_output_directory_that_points_out_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("dl");
    std::fs::create_dir_all(&base).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, base.join("evil.test")).unwrap();
    let err = extract_dest(base.to_str().unwrap(), "evil.test", "/x/a.7z", "m.txt").unwrap_err();
    assert!(
        err.to_string().contains("refusing an extraction path"),
        "{err}"
    );
}
