//! Extraction against ground truth: every member must come back as the payload file it
//! was archived from, byte for byte. Ported from remote_viewer's test_extract.py.

mod support;

use support::*;

fn payload(path: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(path)).unwrap()
}

fn have_rar_helper() -> bool {
    rvtree::util::which("unrar").is_some() || rvtree::util::which("7z").is_some()
}

/// `rvtree extract URL PATH --proxy none ARGS...` into a temp file: (exit code, bytes).
fn extract(url: &str, path: &str, args: &[&str]) -> (Option<i32>, Vec<u8>, String) {
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("out");
    let out_s = out_path.to_str().unwrap();
    let mut argv = vec!["extract", url, path, "--proxy", "none", "-o", out_s];
    argv.extend_from_slice(args);
    let out = rvtree(&argv);
    let data = std::fs::read(&out_path).unwrap_or_default();
    (out.status.code(), data, stderr(&out))
}

const MEMBERS: [&str; 3] = [
    "payload/file_3.txt",
    "payload/sub/small.bin",
    "payload/sub/deep/note.md",
];

#[test]
fn extract_round_trips_every_format() {
    let srv = RangeServer::new();
    let mut archives = vec![
        "test.zip",
        "test.tar",
        "test.multiblock.tar.xz",
        "test.7z",
        "test.nonsolid.7z",
    ];
    if have_rar_helper() {
        archives.extend(["test.rar4.rar", "test.rar5.rar", "test.solid.rar5.rar"]);
    } else {
        eprintln!("skipping RAR: neither unrar nor 7z on PATH");
    }
    for name in archives {
        for m in MEMBERS {
            let (code, data, err) = extract(&srv.url(name), m, &["--force"]);
            assert_eq!(code, Some(0), "{name} {m}: {err}");
            assert!(
                data == payload(m),
                "{name} {m}: {} bytes, wrong content",
                data.len()
            );
        }
    }
}

#[test]
fn extract_to_stdout_is_the_same_bytes() {
    let srv = RangeServer::new();
    let out = rvtree(&[
        "extract",
        &srv.url("test.tar"),
        "payload/sub/deep/note.md",
        "--proxy",
        "none",
    ]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, payload("payload/sub/deep/note.md"));
}

#[test]
fn extract_only_fetches_the_member_for_zip() {
    let srv = RangeServer::new();
    let (code, data, _) = extract(&srv.url("test.zip"), "payload/sub/small.bin", &[]);
    assert_eq!(code, Some(0));
    assert_eq!(data, payload("payload/sub/small.bin"));
    // The central directory, one local header and a 100-byte member: no bulk ranges.
    let reqs = srv.requests();
    assert!(reqs.len() <= 8, "{reqs:?}");
}

#[test]
fn stored_rar_members_need_no_helper() {
    // small.bin is stored, not compressed: read directly and checked against its CRC.
    let srv = RangeServer::new();
    let (code, data, err) = extract(&srv.url("test.rar5.rar"), "payload/sub/small.bin", &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(data, payload("payload/sub/small.bin"));
}

#[test]
fn solid_7z_extraction_cost_is_refused_over_max_fetch() {
    let srv = RangeServer::new();
    let (code, data, err) = extract(
        &srv.url("test.7z"),
        "payload/file_3.txt",
        &["--max-fetch", "1"],
    );
    assert_eq!(code, Some(3), "{err}");
    assert!(data.is_empty());
    assert!(
        err.contains("--force") || err.contains("--max-fetch"),
        "{err}"
    );
}

#[test]
fn nonsolid_7z_extraction_is_cheap() {
    let srv = RangeServer::new();
    let (code, data, err) = extract(
        &srv.url("test.nonsolid.7z"),
        "payload/sub/deep/note.md",
        &["--max-fetch", "1"],
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(data, payload("payload/sub/deep/note.md"));
}

#[test]
fn missing_member_fails_cleanly() {
    let srv = RangeServer::new();
    for name in ["test.zip", "test.tar", "test.7z", "test.rar5.rar"] {
        let (code, _, err) = extract(&srv.url(name), "payload/nope.txt", &[]);
        assert_eq!(code, Some(1), "{name}: {err}");
        assert!(err.starts_with("rvtree: "), "{name}: {err}");
        assert!(err.contains("nope.txt"), "{name}: {err}");
    }
}

#[test]
fn a_directory_is_not_a_regular_file() {
    let srv = RangeServer::new();
    let (code, _, err) = extract(&srv.url("test.rar5.rar"), "payload/sub", &[]);
    assert_eq!(code, Some(1), "{err}");
}

#[test]
fn single_block_xz_extraction_is_bounded_by_max_fetch_not_refused() {
    // As in the reference, the single-block refusal belongs to listing; extraction is
    // governed by --max-fetch like every other expensive member.
    let srv = RangeServer::new();
    let (code, data, err) = extract(
        &srv.url("test.singleblock.tar.xz"),
        "payload/sub/small.bin",
        &[],
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(data, payload("payload/sub/small.bin"));
}

#[test]
fn a_flipped_byte_in_a_7z_member_is_noticed_and_leaves_no_file() {
    let mut data = std::fs::read(fixture("test.nonsolid.7z")).unwrap();
    // Packed data follows the 32-byte signature header, first member first: 3 MB of file_1.txt.
    // Only the member is damaged, so that the header is read and the member's own check decides.
    data[32 + 1_500_000] ^= 1;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("member");
    std::fs::write(dir.path().join("bad.7z"), &data).unwrap();
    let server = RangeServer::with(RangeOptions {
        root: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    let url = server.url("bad.7z");
    let r = rvtree(&[
        "extract",
        &url,
        "payload/file_1.txt",
        "--proxy",
        "none",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(r.status.code(), Some(1), "{}", stderr(&r));
    let said = stderr(&r); // by the decoder, or by the checksum if the decoder got through
    assert!(
        said.contains("compressed data is damaged") || said.contains("CRC mismatch"),
        "{said}"
    );
    assert!(!out.exists());
}
