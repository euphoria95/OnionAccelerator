"""Write the inputs for parity/crawl_report_parity.sh: three report specs and a damaged journal.

Usage: crawl_report_specs.py OUTDIR

The strings are chosen to be the ones a crawl of a hostile target can put into a record: quotes,
backslashes, control characters, percent-encoding, U+2028 and U+2029, astral characters,
combining marks, a right-to-left override, zero-width space, and the case-folding cases where
Python's str.lower(), Rust's to_lowercase() and a per-character lower could disagree.
No lone surrogates: the reference cannot write one (UnicodeEncodeError), and Rust strings cannot hold one.
"""

from __future__ import annotations

import json
import os
import sys

HOST = "http://h.onion"
PUB = HOST + "/pub/"

NASTY_NAMES = [
    "Ünïcödé dir/",
    'say "hi"/',
    "back\\slash/",
    "tab\there/",
    "nl\nname/",
    "cr\rname/",
    "ctrl\u0001\u001f\u007f/",
    "U+2028\u2028and\u2029/",
    "zero\u200bwidth/",
    "rtl\u202eoverride/",
    "combining e\u0301/",
    "astral 😀𝔘💩/",
    "ΑΣ/",
    "ασ/",
    "ΑΣ Β/",
    "İstanbul/",
    "ß/",
    "ǅ/",
    "percent%2Fenc%25/",
    "space here/",
    "#hash?query=1&x=2/",
    "Zed/",
    "zed/",
]

NASTY_FILES = [
    ("a%2Fb%25c%20d.bin", 1280),
    ("tab\there.txt", -1),
    ("nl\nname.txt", 0),
    ("ctrl\u0001\u001f\u007f.bin", 1048576),
    ("U+2028\u2028and\u2029.txt", 1023),
    ("astral😀𝔘💩.bin", 2**40),
    ("ΑΣ.txt", None),
    ("ασ.txt", None),
    ("Σ", None),
    ("İstanbul.txt", 5),
    ("ß.txt", 7),
    ("e\u0301.txt", 9),
    ("B.txt", 2048),
    ("a.txt", None),
    ("quote\"and\\back.txt", 3),
]


def entry(url, name, is_dir=False, size=None, mtime=None, download=None, request=None):
    out = {"url": url, "name": name, "is_dir": is_dir, "size_bytes": size, "mtime_text": mtime}
    if download is not None:
        out["download_url"] = download
    if request is not None:
        out["request"] = request
    return out


def listing(dirs, files, confidence, *, is_index=True, title="Index of /pub", generator="Apache/2.4 (Ünï)",
            profile="anchors"):
    return {"base_url": PUB, "directories": dirs, "files": files, "is_index": is_index,
            "confidence": confidence, "title": title, "generator": generator, "profile": profile}


def job(url, depth, parent=None, attempt=0, request=None):
    out = {"url": url, "depth": depth, "parent": parent, "attempt": attempt}
    if request is not None:
        out["request"] = request
    return out


def nasty_spec() -> dict:
    ops = [{"op": "count", "requests": 3, "bytes_fetched": 4096, "retries": 1, "rotations": 2}]
    dirs = [entry(PUB + name, name.rstrip("/"), is_dir=True) for name in NASTY_NAMES]
    files = [entry(PUB + name, name, size=size, mtime="2026-01-02 03:04" if size else "")
             for name, size in NASTY_FILES]
    ops.append({
        "op": "listing",
        "job": job(PUB, 0),
        "listing": listing(dirs, files, 0.125,
                           title="Index of /pub — “quoted” ✓ \u2028",
                           generator="Apache/2.4 (Ünï \"x\")"),
        "record": {"url": PUB, "status": 200, "bytes": 1234, "endpoint": None,
                   "final_url": PUB, "content_type": "text/html; charset=utf-8",
                   "endpoint_note": "kept in place"},
    })
    # Confidence values that round differently by their binary value.
    for i, conf in enumerate([0.375, 0.005, 0.015, 0.835, 1e-07, 0.999, 2.675, 0.0, 1.0, 0.5, -0.001]):
        child = PUB + f"c{i}/"
        ops.append({
            "op": "listing",
            "job": job(child, 1, parent=PUB, attempt=i % 3),
            "listing": listing([entry(child + "x/", "x", is_dir=True)], [], conf,
                               title=None, generator=None, profile=None),
            "record": {"url": child, "status": 200, "bytes": i, "endpoint": "http://h.onion/api/"
                       if i % 2 else None},
        })
    ops.append({
        "op": "skipped",
        "job": job(PUB + "page.html", 1, parent=PUB),
        "listing": listing([], [], 0.1, is_index=False, title="A page", profile=None),
        "record": {"url": PUB + "page.html", "status": 200, "content_type": "text/html"},
    })
    ops.append({
        "op": "leaf",
        "job": job(PUB + "leaf/", 2, parent=PUB),
        "record": {"final_url": PUB + "leaf.txt", "bytes": 42, "status": 200,
                   "content_type": "text/plain", "endpoint": "http://h.onion/api/"},
    })
    ops.append({
        "op": "leaf",
        "job": job(PUB + "trail%2Fslash", 2, parent=PUB),
        "record": {"bytes": 0, "status": None},
    })
    ops.append({
        "op": "failure",
        "job": job(PUB + "retry/", 1, parent=PUB, attempt=1),
        "record": {"url": PUB + "retry/", "error": 'HTTP 503 "busy"\n', "status": 503},
        "final": False,
    })
    ops.append({
        "op": "failure",
        "job": job(PUB + "gone/", 1, parent=PUB, attempt=3),
        "record": {"url": PUB + "gone/"},
        "final": True,
    })
    ops.append({"op": "file", "entry": entry(PUB + "a.bin", "a.bin", size=3), "parent": PUB,
                "depth": 1, "endpoint": None, "status": None, "content_type": None})
    ops.append({"op": "file", "entry": entry(PUB + "a.bin", "a.bin", size=3), "parent": PUB,
                "depth": 1, "endpoint": None, "status": None, "content_type": None})
    ops.append({"op": "file", "entry": entry(PUB + "b.bin", "b.bin", size=4,
                                             download="http://h.onion/raw/b.bin"),
                "parent": PUB, "depth": 1, "endpoint": "http://h.onion/api/", "status": 206,
                "content_type": "application/octet-stream"})
    ops.append({"op": "file", "entry": entry(PUB + "c.bin", "c.bin", size=None, download=""),
                "parent": None, "depth": 0, "endpoint": None, "status": 404, "content_type": None})
    ops.append({"op": "file", "entry": entry(PUB + "c.bin/", "c.bin", size=None),
                "parent": None, "depth": 0, "endpoint": None, "status": None, "content_type": None})
    ops.append({"op": "page", "url": PUB + "é/", "body": "é" * 50, "status": 200,
                "content_type": "text/html", "depth": 1, "parent": PUB})
    ops.append({"op": "page", "url": PUB + "emoji/", "body": "😀😀😀", "status": None,
                "content_type": None, "depth": 1, "parent": None})
    ops.append({"op": "page", "url": PUB + "short/", "body": "short ✓", "status": 404,
                "content_type": None, "depth": 2, "parent": PUB})
    ops.append({"op": "emit", "kind": "crawl.progress",
                "data": {"directories": 1, "files": 2, "note": "tab\tquote\"\u2028"}})
    ops.append({"op": "journal_add", "url": PUB + "Ünïcödé dir/", "depth": 1, "parent": PUB,
                "request": None})
    ops.append({"op": "journal_add", "url": PUB + "api/", "depth": 1, "parent": PUB,
                "request": {"url": HOST + "/api/fs/list", "method": "POST",
                            "headers": [["Content-Type", "application/json"]],
                            "body": "{\"path\": \"/ü\"}", "profile": "alist", "path": "/ü",
                            "endpoint": True}})
    ops.append({"op": "journal_done", "url": PUB + "Ünïcödé dir/"})
    ops.append({"op": "totals"})
    ops.append({"op": "file_urls"})
    ops.append({"op": "finalize",
                "layers": {"0": {"queued": 1, "done": 1, "failed": 0},
                           "2": {"queued": 4, "done": 3, "failed": 1},
                           "10": {"queued": 0, "done": 0, "failed": 0}},
                "endpoints": [{"endpoint": "127.0.0.1:9050", "requests": 5, "dead": False}],
                "config": {"order": "bfs", "max_depth": None, "include": None,
                           "tags": ["ü", "\u2028", "quote\""]},
                "stopped_because": "completed"})
    return {"open": {"job_id": "nasty ✓", "seeds": [PUB, HOST + "/other/"], "sink": "record",
                     "stream_bodies": True, "stream_body_bytes": 65},
            "ops": ops}


def budget_spec() -> dict:
    """A run that stopped on its budget with nothing abandoned: the reason is kept as it is."""
    ops = [
        {"op": "listing", "job": job(PUB, 0),
         "listing": listing([entry(PUB + "d/", "d", is_dir=True)], [entry(PUB + "f.bin", "f.bin", size=9)],
                            0.75),
         "record": {"url": PUB, "status": 200}},
        {"op": "failure", "job": job(PUB + "d/", 1, parent=PUB, attempt=0),
         "record": {"url": PUB + "d/", "error": "retry"}, "final": False},
        {"op": "count", "requests": 2, "bytes_fetched": 9, "retries": 1, "rotations": 0},
        {"op": "file_urls"},
        {"op": "finalize", "layers": {"0": {"queued": 1, "done": 1, "failed": 0}},
         "endpoints": [], "config": {"max_pages": 2}, "stopped_because": "max_pages (2) reached"},
    ]
    return {"open": {"job_id": "budget", "seeds": [PUB], "sink": "none"}, "ops": ops}


def failing_spec() -> dict:
    """A sink that refuses some records, and a final failure, so the drain is "incomplete"."""
    ops = [
        {"op": "listing", "job": job(PUB, 0),
         "listing": listing([entry(PUB + "boom/", "boom", is_dir=True)],
                            [entry(PUB + "ok.bin", "ok.bin", size=1), entry(PUB + "boom.bin", "boom.bin", size=2)],
                            0.5),
         "record": {"url": PUB, "status": 200}},
        {"op": "listing", "job": job(PUB + "boom/", 1, parent=PUB),
         "listing": listing([], [], 0.9), "record": {"url": PUB + "boom/"}},
        {"op": "listing", "job": job(PUB + "after/", 1, parent=PUB),
         "listing": listing([], [entry(PUB + "after/z.bin", "z.bin", size=3)], 0.9),
         "record": {"url": PUB + "after/"}},
        {"op": "emit", "kind": "crawl.progress", "data": {"n": 1}},
        {"op": "emit", "kind": "crawl.progress", "data": {"n": "boom"}},
        {"op": "failure", "job": job(PUB + "dead/", 1, parent=PUB, attempt=3),
         "record": {"url": PUB + "dead/", "error": "gave up"}, "final": True},
        {"op": "finalize", "layers": {"0": {"queued": 1, "done": 1, "failed": 0}},
         "endpoints": [], "config": {}, "stopped_because": "completed"},
    ]
    return {"open": {"job_id": "failing", "seeds": [PUB], "sink": "fail"}, "ops": ops}


DAMAGED = (
    b'{"k": "add", "url": "http://h.onion/a/", "depth": 1, "parent": null, "request": null}\n'
    b"not json\n"
    b'{"k": "add", "url": "http://h.onion/a/", "depth": 9, "parent": null, "request": null}\n'
    b'{"k": "done", "url": "http://h.onion/a/"}\r\n'
    b"\r"
    b'{"k": "add", "url": "http://h.onion/b\xe2\x80\xa8c/", "depth": "2", "parent": "http://h.onion/", '
    b'"request": {"url": "http://h.onion/api", "method": "", "headers": [["A", "1"], ["B", 2]], '
    b'"body": "", "profile": null, "path": null, "endpoint": 0}}\n'
    b'{"k": "add", "url": "http://h.onion/c/", "depth": null, "parent": null, "request": false}\n'
    b'{"k": "add", "url": "http://h.onion/x/", "depth": 1, "parent": null, "request": null}\n'
    b'{"k": "bogus", "url": "http://h.onion/y/"}\n'
    b'{"url": "http://h.onion/z/"}\n'
    b"   \n"
    b'{"k": "add", "url": "http://h.onion/d/"'
)

INVALID_UTF8 = b'{"k": "add", "url": "http://h.onion/\xff/", "depth": 1}\n'

# Known differences, checked by the script rather than compared. The reference's load() raises
# AttributeError on a line that is valid JSON but not an object; it admits a non-string url and
# fails later, in restore(). The port counts both as damage and keeps the rest of the journal.
NON_OBJECT = (
    b"[1, 2]\n"
    b'{"k": "add", "url": "http://h.onion/ok/", "depth": 1, "parent": null, "request": null}\n'
)
NON_STRING_URL = (
    b'{"k": "add", "url": 7}\n'
    b'{"k": "add", "url": "http://h.onion/ok/", "depth": 1, "parent": null, "request": null}\n'
)


def main() -> None:
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)
    for name, spec in [("nasty", nasty_spec()), ("budget", budget_spec()), ("failing", failing_spec())]:
        with open(os.path.join(out, f"{name}.json"), "w", encoding="utf-8") as fh:
            json.dump(spec, fh, ensure_ascii=False, indent=1)
            fh.write("\n")
    damaged = os.path.join(out, "damaged")
    os.makedirs(damaged, exist_ok=True)
    with open(os.path.join(damaged, "frontier.jsonl"), "wb") as fh:
        fh.write(DAMAGED)
    for name, body in [("invalid_utf8", INVALID_UTF8), ("non_object", NON_OBJECT),
                       ("non_string_url", NON_STRING_URL)]:
        directory = os.path.join(out, name)
        os.makedirs(directory, exist_ok=True)
        with open(os.path.join(directory, "frontier.jsonl"), "wb") as fh:
            fh.write(body)


if __name__ == "__main__":
    main()
