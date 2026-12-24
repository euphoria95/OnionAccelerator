//! What changed on a target between two sightings of it. Ported from tests/test_index_diff.py.
//! The index is built with the same rules the ingester uses (see `common::sight`).
//!
//! The hard part of a diff is not finding what is new; it is not claiming a file was removed
//! when the second crawl simply never looked where it lived.

mod common;

use common::{crawl_run, open, tree_run, HOST_A, HOST_B};
use index::diff::{self, DiffError};

fn paths(changes: &[diff::Change]) -> Vec<String> {
    let mut out: Vec<String> = changes.iter().map(|c| c.path.clone()).collect();
    out.sort();
    out
}

fn resized(result: &diff::DiffResult) -> Vec<(String, Option<i64>, Option<i64>)> {
    result
        .resized
        .iter()
        .map(|r| (r.path.clone(), r.old_size, r.size))
        .collect()
}

#[test]
fn added_removed_and_resized() {
    let fx = open();
    crawl_run(
        &fx.ix,
        "run1",
        HOST_A,
        &[("/keep.txt", 5), ("/gone.txt", 6), ("/grown.bin", 100)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/keep.txt", 5), ("/new.txt", 9), ("/grown.bin", 250)],
        &["/"],
        "completed",
    );
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert_eq!(
        (result.since_job.as_str(), result.until_job.as_str()),
        ("run1", "run2")
    );
    assert_eq!(paths(&result.added), vec!["/new.txt"]);
    assert_eq!(paths(&result.removed), vec!["/gone.txt"]);
    assert_eq!(
        resized(&result),
        vec![("/grown.bin".to_string(), Some(100), Some(250))]
    );
    assert!(result.unknown.is_empty() && result.warnings.is_empty());
}

#[test]
fn a_re_uploaded_file_of_a_different_size_is_resized_not_added_and_removed() {
    let fx = open();
    crawl_run(
        &fx.ix,
        "run1",
        HOST_A,
        &[("/pub/report.pdf", 1000)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/pub/report.pdf", 1024)],
        &["/"],
        "completed",
    );
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert!(result.added.is_empty() && result.removed.is_empty());
    assert_eq!(
        resized(&result),
        vec![("/pub/report.pdf".to_string(), Some(1000), Some(1024))]
    );
}

#[test]
fn a_renamed_directory_is_its_old_files_removed_and_its_new_files_added() {
    // The index sees paths, not intent: /old moved to /new is two halves, directories included.
    let fx = open();
    crawl_run(
        &fx.ix,
        "run1",
        HOST_A,
        &[("/old/a.txt", 11), ("/old/b.txt", 22)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/new/a.txt", 11), ("/new/b.txt", 22)],
        &["/"],
        "completed",
    );
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert_eq!(
        paths(&result.removed),
        vec!["/old", "/old/a.txt", "/old/b.txt"]
    );
    assert_eq!(
        paths(&result.added),
        vec!["/new", "/new/a.txt", "/new/b.txt"]
    );
    assert!(result.resized.is_empty());
    let mut removed: Vec<(String, Option<i64>)> = result
        .removed
        .iter()
        .filter(|c| c.kind == "file")
        .map(|c| (c.name.clone(), c.size))
        .collect();
    let mut added: Vec<(String, Option<i64>)> = result
        .added
        .iter()
        .filter(|c| c.kind == "file")
        .map(|c| (c.name.clone(), c.size))
        .collect();
    removed.sort();
    added.sort();
    assert_eq!(
        removed, added,
        "same names and sizes on both sides is the tell for a move"
    );
}

#[test]
fn a_directory_that_was_not_listed_again_makes_its_files_unknown_not_removed() {
    let fx = open();
    crawl_run(
        &fx.ix,
        "run1",
        HOST_A,
        &[("/a/x.txt", 1), ("/b/y.txt", 2)],
        &["/"],
        "completed",
    );
    // Run 2 listed / and /a but never got to /b, and says why it stopped.
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/a/x.txt", 1)],
        &["/", "/a"],
        "max_pages",
    );
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert!(result.removed.is_empty());
    assert_eq!(paths(&result.unknown), vec!["/b", "/b/y.txt"]);
    assert!(
        result.warnings.iter().any(|w| w.contains("max_pages")),
        "{:?}",
        result.warnings
    );
    assert_eq!(
        result.warnings[0],
        "run run2 stopped because max_pages, not 'completed': directories it did not list are \
         reported as unknown, not removed"
    );
}

#[test]
fn a_listed_directory_that_lost_a_file_is_removed_even_after_a_cut_short_crawl() {
    let fx = open();
    crawl_run(
        &fx.ix,
        "run1",
        HOST_A,
        &[("/a/x.txt", 1), ("/a/z.txt", 3)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/a/x.txt", 1)],
        &["/", "/a"],
        "time_budget",
    );
    assert_eq!(
        paths(&diff::diff(&fx.ix, HOST_A, None, None).unwrap().removed),
        vec!["/a/z.txt"]
    );
}

#[test]
fn an_entry_missing_for_one_run_and_back_in_the_next_is_added_again() {
    let fx = open();
    crawl_run(
        &fx.ix,
        "run1",
        HOST_A,
        &[("/a.bin", 10)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/b.bin", 1)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run3",
        HOST_A,
        &[("/a.bin", 10)],
        &["/"],
        "completed",
    );
    let last = diff::diff(&fx.ix, HOST_A, None, None).unwrap(); // run2 -> run3
    assert!(paths(&last.added).contains(&"/a.bin".to_string()));
    let span = diff::diff(&fx.ix, HOST_A, Some("run1"), None).unwrap(); // run1 -> run3
    let moved: Vec<String> = paths(&span.added)
        .into_iter()
        .chain(paths(&span.removed))
        .collect();
    assert!(!moved.contains(&"/a.bin".to_string()));
}

#[test]
fn since_names_the_older_sighting_and_until_the_newer() {
    let fx = open();
    crawl_run(&fx.ix, "run1", HOST_A, &[("/a", 1)], &["/"], "completed");
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/a", 1), ("/b", 1)],
        &["/"],
        "completed",
    );
    crawl_run(
        &fx.ix,
        "run3",
        HOST_A,
        &[("/a", 1), ("/b", 1), ("/c", 1)],
        &["/"],
        "completed",
    );
    assert_eq!(
        paths(
            &diff::diff(&fx.ix, HOST_A, Some("run1"), None)
                .unwrap()
                .added
        ),
        vec!["/b", "/c"]
    );
    assert_eq!(
        paths(
            &diff::diff(&fx.ix, HOST_A, Some("run1"), Some("run2"))
                .unwrap()
                .added
        ),
        vec!["/b"]
    );
    assert_eq!(
        paths(&diff::diff(&fx.ix, HOST_A, None, None).unwrap().added),
        vec!["/c"]
    );
}

#[test]
fn runs_that_did_not_see_the_target_are_not_a_sighting_of_it() {
    let fx = open();
    crawl_run(&fx.ix, "run1", HOST_A, &[("/a", 1)], &["/"], "completed");
    crawl_run(&fx.ix, "other", HOST_B, &[("/z", 1)], &["/"], "completed");
    crawl_run(
        &fx.ix,
        "run2",
        HOST_A,
        &[("/a", 1), ("/b", 1)],
        &["/"],
        "completed",
    );
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert_eq!(
        (result.since_job.as_str(), result.until_job.as_str()),
        ("run1", "run2")
    );
    assert_eq!(paths(&result.added), vec!["/b"]);
}

#[test]
fn one_sighting_has_nothing_to_diff_against() {
    let fx = open();
    crawl_run(&fx.ix, "run1", HOST_A, &[("/a", 1)], &["/"], "completed");
    match diff::diff(&fx.ix, HOST_A, None, None) {
        Err(e) => assert_eq!(
            e.to_string(),
            "alpha.test has only one sighting (run1); there is nothing to compare it with"
        ),
        Ok(_) => panic!("one sighting was compared"),
    }
}

#[test]
fn naming_something_that_is_not_there_says_so() {
    let fx = open();
    let ix = &fx.ix;
    crawl_run(ix, "run1", HOST_A, &[("/a", 1)], &["/"], "completed");
    crawl_run(ix, "run2", HOST_A, &[("/a", 1)], &["/"], "completed");
    crawl_run(ix, "run9", HOST_B, &[("/q", 1)], &["/"], "completed");
    crawl_run(ix, "run10", HOST_B, &[("/q", 1)], &["/"], "completed");
    let cases: [(&str, Option<&str>, Option<&str>, &str); 3] = [
        (
            "nobody.test",
            None,
            None,
            "no target 'nobody.test' in the index",
        ),
        (HOST_A, Some("ghost"), None, "no run 'ghost' in the index"),
        (
            HOST_B,
            Some("run1"),
            None,
            "run 'run1' did not see bravo.test",
        ),
    ];
    for (host, since, until, expected) in cases {
        match diff::diff(ix, host, since, until) {
            Err(e) => assert_eq!(e.to_string(), expected),
            Ok(_) => panic!("{host} was compared"),
        }
    }
}

#[test]
fn an_older_since_than_until_is_refused() {
    let fx = open();
    crawl_run(&fx.ix, "run1", HOST_A, &[("/a", 1)], &["/"], "completed");
    crawl_run(&fx.ix, "run2", HOST_A, &[("/a", 1)], &["/"], "completed");
    match diff::diff(&fx.ix, HOST_A, Some("run2"), Some("run1")) {
        Err(DiffError::Refused(message)) => {
            assert_eq!(message, "--since run2 is not older than run1")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn archive_members_are_removed_only_when_the_archive_was_walked_again() {
    let fx = open();
    let archive = "/d/backup.7z";
    tree_run(&fx.ix, "t1", HOST_A, archive, &[("a.txt", 1), ("b.txt", 2)]);
    tree_run(&fx.ix, "t2", HOST_A, archive, &[("a.txt", 1)]);
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert_eq!(paths(&result.removed), vec!["/d/backup.7z!/b.txt"]);
}

#[test]
fn an_archive_not_walked_again_makes_its_members_unknown() {
    let fx = open();
    tree_run(
        &fx.ix,
        "t1",
        HOST_A,
        "/d/backup.7z",
        &[("a.txt", 1), ("b.txt", 2)],
    );
    // Walked again under another archive: the first one is not listed at the second sighting.
    tree_run(&fx.ix, "t2", HOST_A, "/d/other.7z", &[("c.txt", 3)]);
    let result = diff::diff(&fx.ix, HOST_A, None, None).unwrap();
    assert!(result.removed.is_empty());
    assert_eq!(
        paths(&result.unknown),
        vec![
            "/d/backup.7z!",
            "/d/backup.7z!/a.txt",
            "/d/backup.7z!/b.txt"
        ]
    );
}
