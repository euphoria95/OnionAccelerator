//! tests/test_index_scale.py: a million entries ingest, and a path search stays under a second.
//! Ignored by default: run once in release, `cargo test -p index --release --test scale --
//! --ignored --nocapture`.

mod support;

use index::ingest::Ingester;
use index::query;
use index::rules::load_rules;
use index::store::Index;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;
use support::file_record;

const N: i64 = 1_000_000;

/// Deterministic, varied, and entirely invented: depth, names and sizes all differ.
fn synthetic(i: i64) -> serde_json::Value {
    const WORDS: [&str; 16] = [
        "alpha", "bravo", "delta", "echo", "foxtrot", "gamma", "kilo", "lima", "oscar", "papa",
        "romeo", "sierra", "tango", "victor", "xray", "zulu",
    ];
    const EXTS: [&str; 8] = [
        ".txt", ".bin", ".dat", ".log", ".csv", ".zip", ".pdf", ".cfg",
    ];
    let d1 = WORDS[(i % 16) as usize];
    let d2 = WORDS[((i / 16) % 16) as usize];
    let d3 = WORDS[((i / 256) % 16) as usize];
    let path = format!(
        "/{d1}/{d2}/{d3}/{}/file{i}{}",
        i / 4096,
        EXTS[(i % 8) as usize]
    );
    file_record("scale.test", &path, Some((i * 37) % 100_000))
}

#[test]
#[ignore = "a million entries: run once in release"]
fn a_million_entries_ingest_and_a_path_search_is_fast() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("scale").join("index.db");
    let ix = Index::open(Some(path.to_str().unwrap())).unwrap();
    let rules = load_rules(None, &[]).unwrap();
    let mut ing = Ingester::new(&ix, &rules);

    let started = Instant::now();
    for i in 0..N {
        ing.apply("scale-run", "crawl.file", &synthetic(i)).unwrap();
    }
    // A handful of needles in the haystack, so the search has something to find.
    for i in 0..5 {
        ing.apply(
            "scale-run",
            "crawl.file",
            &file_record(
                "scale.test",
                &format!("/hr/needle_payroll_{i}.xlsx"),
                Some(1),
            ),
        )
        .unwrap();
    }
    ing.apply(
        "scale-run",
        "run.stop",
        &json!({"mode": "crawl", "stopped_because": "completed"}),
    )
    .unwrap();
    ing.flush().unwrap();
    let ingest_seconds = started.elapsed().as_secs_f64();
    assert!(
        ingest_seconds < 1800.0,
        "{N} entries took {ingest_seconds:.0}s to ingest"
    );

    let count: i64 = ix
        .conn
        .query_row("SELECT COUNT(*) FROM entries WHERE kind='file'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, N + 5);

    for (pattern, expect) in [("needle_payroll_3", 1usize), ("needle*", 5), ("payroll", 5)] {
        let t0 = Instant::now();
        let found = query::search(&ix, pattern, 1000, None, false).unwrap();
        let took = t0.elapsed().as_secs_f64();
        assert_eq!(found.len(), expect, "{pattern}");
        assert!(
            took < 1.0,
            "search {pattern:?} took {took:.2}s over {N} entries"
        );
    }

    let t0 = Instant::now();
    query::top_hits(&ix, 50, 20, None).unwrap();
    assert!(t0.elapsed().as_secs_f64() < 1.0);

    // A file this size has been through hundreds of WAL checkpoints; it must still be exactly
    // as private as the empty one was.
    let mode = std::fs::metadata(&ix.path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600);
    let mib = std::fs::metadata(&ix.path).unwrap().len() as f64 / (1u64 << 20) as f64;
    println!(
        "\n{N} entries: ingest {ingest_seconds:.0}s ({:.0}/s), db {mib:.0} MiB",
        N as f64 / ingest_seconds
    );
}
