"""Compare the reference's and the port's fetch records, case by case.

    python3 -I fetch_compare.py <py.jsonl> <rs.jsonl>

The verdict, status, final URL, content type, byte count, body and headers must match exactly.
The error's class (the text before its first colon) must match too, since the verdict depends on
it. The error's wording may differ; those cases are counted and listed, not failed. A case listed
in KNOWN is a difference the port keeps on purpose; it is reported as known and does not fail.
"""

import json
import sys

FIELDS = ["verdict", "status", "final_url", "content_type", "bytes", "body", "headers"]

# Differences the port keeps on purpose, each also listed in docs/development.md.
KNOWN = {
    "/echo?after=keepalive-silent": "aiohttp reuses a pooled connection the server closed without "
                     "saying so, and a POST cannot be retried, so it fails with "
                     "ServerDisconnectedError; ureq checks a pooled connection before reuse and "
                     "opens a new one, so the same request succeeds",
    "/enc/gzip-short-junk": "stray bytes after the end of the data: aiohttp refuses the body, and "
                     "the directory is lost; the port has the whole listing and keeps it",
    "/enc/deflate-junk": "as gzip-short-junk",
    "/cs/cp437": "cp437 has no WHATWG counterpart; the port decodes it as UTF-8",
}


# Fields that cannot be compared exactly. For /huge the byte count is how much the read loop had
# taken when it passed the cap, and that depends on the size of each socket read; the check is
# that both sides passed the cap.
CAP = 65_536
IGNORE = {"/huge": {"bytes"}}


def echo_order(record):
    """For the echo route, compare the headers the server saw as a set, and say when only their
    order differs. aiohttp writes Content-Length before Content-Type on a body request; ureq
    writes it after the caller's headers. The same headers reach the server either way."""
    try:
        doc = json.loads(record["body"]) if record["body"] else None
    except (TypeError, ValueError):
        return None
    if not isinstance(doc, dict) or "headers" not in doc:
        return None
    return doc


def short(value):
    text = json.dumps(value, ensure_ascii=False)
    return text if len(text) <= 160 else text[:157] + "..."


def main():
    py = [json.loads(line) for line in open(sys.argv[1], encoding="utf-8")]
    rs = [json.loads(line) for line in open(sys.argv[2], encoding="utf-8")]
    if len(py) != len(rs):
        print(f"FAIL: {len(py)} case(s) on the reference, {len(rs)} on the port")
        return 1
    same = known = failed = wording = 0
    for a, b in zip(py, rs):
        if a["path"] != b["path"] or a["method"] != b["method"]:
            print(f"FAIL: case order differs at {a['case']}")
            failed += 1
            continue
        label = f"{a['method']} {a['path']}"
        skip = set(IGNORE.get(a["path"], set()))
        doc_a, doc_b = echo_order(a), echo_order(b)
        if doc_a is not None and doc_b is not None:
            # Compare what the server saw as a set; report an order-only difference separately.
            if doc_a["headers"] != doc_b["headers"] and sorted(doc_a["headers"]) == sorted(doc_b["headers"]):
                print(f"order    {label}: wire order differs: py={[h[0] for h in doc_a['headers']]} "
                      f"rs={[h[0] for h in doc_b['headers']]}")
            doc_a = dict(doc_a, headers=sorted(doc_a["headers"]))
            doc_b = dict(doc_b, headers=sorted(doc_b["headers"]))
            a = dict(a, body=json.dumps(doc_a, sort_keys=True))
            b = dict(b, body=json.dumps(doc_b, sort_keys=True))
        diffs = [f for f in FIELDS if f not in skip and a[f] != b[f]]
        # A Retry-After date is relative to now, so the two sides, run a moment apart, may differ
        # by a second or two; anything more is a difference.
        ra_a, ra_b = a.get("retry_after"), b.get("retry_after")
        if (ra_a is None) != (ra_b is None) or (ra_a is not None and abs(ra_a - ra_b) > 5):
            diffs.append("retry_after")
        if a["path"] in IGNORE and not (a["bytes"] > CAP and b["bytes"] > CAP):
            diffs.append("bytes (not past the cap on both sides)")
        if (a["error"] or "").split(":")[0] != (b["error"] or "").split(":")[0]:
            diffs.append("error-class")
        if not diffs:
            same += 1
            if a["error"] != b["error"]:
                wording += 1
                print(f"wording  {label}: py={short(a['error'])} rs={short(b['error'])}")
            continue
        tag = "known" if a["path"] in KNOWN else "FAIL"
        if tag == "known":
            known += 1
        else:
            failed += 1
        print(f"{tag:<8} {label}: {', '.join(diffs)}")
        for field in diffs:
            if field == "error-class":
                print(f"           error: py={short(a['error'])} rs={short(b['error'])}")
            elif field in a:
                print(f"           {field}: py={short(a[field])} rs={short(b[field])}")
            else:
                print(f"           {field}")
        if tag == "known":
            print(f"           why: {KNOWN[a['path']]}")
    print(f"{len(py)} case(s): {same} same, {known} known difference(s), {failed} failing, "
          f"{wording} with only the error's wording different")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
