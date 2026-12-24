//! Listings against ground truth: the `payload/` tree every fixture archive was built
//! from. Ported from remote_viewer's test_listing.py, which checks the same archives
//! against GNU tar, zipinfo, 7z and unrar.

mod support;

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use support::*;

/// path -> size of every regular file under payload/, as the archives name them.
fn payload_files() -> BTreeMap<String, u64> {
    fn walk(dir: &Path, rel: &str, out: &mut BTreeMap<String, u64>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{rel}/{}", e.file_name().to_string_lossy());
            let meta = std::fs::symlink_metadata(e.path()).unwrap();
            if meta.is_dir() {
                walk(&e.path(), &name, out);
            } else if meta.is_file() {
                out.insert(name, meta.len());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(&fixtures().join("payload"), "payload", &mut out);
    out
}

fn files_of(v: &Value) -> BTreeMap<String, u64> {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "file")
        .map(|e| {
            (
                e["path"].as_str().unwrap().to_string(),
                e["size"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn entry<'a>(v: &'a Value, path: &str) -> &'a Value {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"].as_str().unwrap().trim_end_matches('/') == path)
        .unwrap_or_else(|| panic!("{path} not listed"))
}

#[test]
fn every_format_lists_the_payload_it_was_built_from() {
    let srv = RangeServer::new();
    let truth = payload_files();
    for name in [
        "test.tar",
        "test.multiblock.tar.xz",
        "test.zip",
        "test.rar4.rar",
        "test.rar5.rar",
        "test.solid.rar5.rar",
    ] {
        let v = list_json(&srv.url(name), &[]);
        assert_eq!(files_of(&v), truth, "{name}");
        let link = entry(&v, "payload/sub/link.txt");
        assert_eq!(link["kind"], "symlink", "{name}");
    }
}

#[test]
fn seven_zip_stores_the_symlink_target_as_a_file() {
    // `7z a` without -snl follows the link; the archive holds file_1's bytes.
    let srv = RangeServer::new();
    let mut truth = payload_files();
    truth.insert("payload/sub/link.txt".into(), truth["payload/file_1.txt"]);
    for name in ["test.7z", "test.nonsolid.7z"] {
        let v = list_json(&srv.url(name), &[]);
        assert_eq!(files_of(&v), truth, "{name}");
        assert_eq!(entry(&v, "payload/sub/deep")["kind"], "dir");
    }
}

#[test]
fn symlink_targets_are_preserved() {
    let srv = RangeServer::new();
    for name in ["test.tar", "test.rar4.rar", "test.rar5.rar"] {
        let v = list_json(&srv.url(name), &[]);
        assert_eq!(
            entry(&v, "payload/sub/link.txt")["linkname"],
            "../file_1.txt",
            "{name}"
        );
    }
}

#[test]
fn format_is_detected_from_magic_not_extension() {
    let dir = tempfile::tempdir().unwrap();
    for (from, to) in [
        ("test.zip", "archive.bin"),
        ("test.rar5.rar", "archive.tar"),
        ("test.7z", "noext"),
    ] {
        std::fs::copy(fixture(from), dir.path().join(to)).unwrap();
    }
    let srv = RangeServer::with(RangeOptions {
        root: Some(dir.path().into()),
        ..Default::default()
    });
    for (name, format) in [
        ("archive.bin", "zip"),
        ("archive.tar", "rar"),
        ("noext", "7z"),
    ] {
        let v = list_json(&srv.url(name), &[]);
        assert_eq!(v["meta"]["format"], format, "{name}");
        assert_eq!(v["meta"]["entries"], 14, "{name}");
    }
    let out = rvtree(&["probe", &srv.url("archive.tar"), "--proxy", "none"]);
    assert!(stdout(&out).contains("via magic bytes"), "{}", stdout(&out));
}

#[test]
fn rar4_unicode_name_decodes() {
    let srv = RangeServer::new();
    let v = list_json(&srv.url("test.unicode.rar4.rar"), &[]);
    let paths: Vec<&str> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        ["\u{fc}n\u{ef}code/na\u{ef}ve \u{2014} \u{2605}.txt"]
    );
}

#[test]
fn rar_volume_members_are_listed_without_chasing_siblings() {
    let srv = RangeServer::new();
    for name in ["test.multivol.rar4.rar", "test.multivol.rar5.rar"] {
        let v = list_json(&srv.url(name), &[]);
        assert_eq!(v["meta"]["entries"], 3, "{name}");
        assert!(srv.requests().len() < 50);
    }
}

#[test]
fn listing_stays_cheap() {
    let srv = RangeServer::new();
    for (name, budget) in [
        ("test.zip", 0.01),
        ("test.7z", 0.01),
        ("test.rar5.rar", 0.10),
        ("test.tar", 0.10),
    ] {
        let v = list_json(&srv.url(name), &[]);
        let size = std::fs::metadata(fixture(name)).unwrap().len() as f64;
        let fetched = v["meta"]["bytes_fetched"].as_f64().unwrap();
        assert!(fetched / size < budget, "{name}: {fetched} of {size} bytes");
    }
}

#[test]
fn tar_xz_only_reads_blocks_holding_headers() {
    let srv = RangeServer::new();
    let v = list_json(&srv.url("test.multiblock.tar.xz"), &[]);
    assert_eq!(files_of(&v), payload_files());
    // 31 blocks of ~1 MiB, and the eight 4 MiB members leave most without a header.
    let size = std::fs::metadata(fixture("test.multiblock.tar.xz"))
        .unwrap()
        .len();
    let limited = list_json(&srv.url("test.multiblock.tar.xz"), &["--limit-blocks", "2"]);
    assert!(limited["meta"]["bytes_fetched"].as_u64().unwrap() < size / 10);
    assert!(limited["meta"]["entries"].as_u64().unwrap() < 14);
}

#[test]
fn sizes_match_between_tar_and_tar_xz() {
    let srv = RangeServer::new();
    let a = list_json(&srv.url("test.tar"), &[]);
    let b = list_json(&srv.url("test.multiblock.tar.xz"), &[]);
    assert_eq!(a["entries"], b["entries"]);
}

#[test]
fn single_block_xz_refuses_without_force() {
    let srv = RangeServer::new();
    let url = srv.url("test.singleblock.tar.xz");
    let out = rvtree(&["list", &url, "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    // Detected before any bulk fetch.
    let total: usize = srv.requests().len();
    assert!(total < 10, "{:?}", srv.requests());

    let forced = list_json(&url, &["--force"]);
    assert_eq!(files_of(&forced), payload_files());
}

#[test]
fn gzip_is_recognised_and_refused() {
    let srv = RangeServer::new();
    let out = rvtree(&["list", &srv.url("test.tar.gz"), "--proxy", "none"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("gzip"), "{}", stderr(&out));
}

#[test]
fn every_output_format_renders() {
    let srv = RangeServer::new();
    let url = srv.url("test.tar");
    let tree = stdout(&rvtree(&["list", &url, "--proxy", "none"]));
    assert!(tree.contains("file_1.txt  (3.9 MiB)"), "{tree}");
    assert!(tree.contains("link.txt -> ../file_1.txt"), "{tree}");
    let long = stdout(&rvtree(&["list", &url, "--proxy", "none", "-f", "long"]));
    assert!(
        long.lines()
            .any(|l| l.starts_with("-rw") && l.contains("4,052,632")),
        "{long}"
    );
    let nd = stdout(&rvtree(&["list", &url, "--proxy", "none", "-f", "ndjson"]));
    assert_eq!(nd.lines().count(), 14);
    for line in nd.lines() {
        let e: Value = serde_json::from_str(line).unwrap();
        assert!(e["path"].is_string() && e["size"].is_u64() && e["kind"].is_string());
    }
}
