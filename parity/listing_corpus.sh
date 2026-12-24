#!/usr/bin/env bash
# Differential parity for the crawler's listing layer: every listing fixture, and every
# page in listing_corpus/, read by every profile on both sides.
#
#   parity/listing_corpus.sh            build the driver, compare every case
#   LISTING_DRIVER=/path/to/listing_driver   use a built one
#
# No network: the pages are files, read with the URL they would have been served at.
# This is where the port's HTML parser (html5ever) and the reference's (lxml) meet;
# a difference here is either fixed or listed in docs/development.md.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
if [ -z "${LISTING_DRIVER:-}" ]; then
    (cd "$ROOT" && cargo build --release --quiet -p crawler --example listing_driver) || exit 1
    LISTING_DRIVER="$ROOT/target/release/examples/listing_driver"
fi
WORK=$(mktemp -d)

# What both programs are built from must be the same files, or the comparison means little.
same() { diff -r -x __init__.py -x __pycache__ -x README.md "$REF/$1" "$ROOT/$2" || { echo "FAIL  $2 differs from the reference's $1"; exit 1; }; }
same crawler/listing/templates data/templates
same index/packs data/packs
same UserAgents.tsv data/UserAgents.tsv
same tests/fixtures/listings tests/listings

python3 - "$REF" "$HERE/listing_corpus" >"$WORK/cases.json" <<'EOF'
import json, os, sys
repo, corpus = sys.argv[1], sys.argv[2]
fix = os.path.join(repo, "tests", "fixtures", "listings")
TYPES = {".html": "text/html", ".json": "application/json", ".xml": "application/xml",
         ".txt": "text/plain"}
SPECIAL = {
    "tiny_file_manager.html": ["http://examplexyz.onion/index.php?p=files"],
    "filemanager_encoded.html": ["http://examplexyz.onion/r/filemanager/TOK/dumps%2Fraw"],
    "alist_api.json": ["http://examplexyz.onion/api/fs/list"],
}
cases = []
for directory in (fix, corpus):
    for name in sorted(os.listdir(directory)):
        path = os.path.join(directory, name)
        ext = os.path.splitext(name)[1]
        if not os.path.isfile(path) or ext not in TYPES:
            continue
        urls = SPECIAL.get(name, ["http://examplexyz.onion/files/", "http://examplexyz.onion/files"])
        for url in urls:
            status = 207 if "propfind" in name else 200
            cases.append({"file": path, "url": url, "content_type": TYPES[ext],
                          "status": status, "headers": {"Server": "nginx/1.24.0"}})
        if ext == ".html":   # the same page, served with no content type at all
            cases.append({"file": path, "url": "http://examplexyz.onion/files/",
                          "content_type": "", "status": 200, "headers": {}})
json.dump(cases, sys.stdout)
EOF

python3 "$HERE/listing_driver.py" "$WORK/cases.json" >"$WORK/py.jsonl" || { echo "listing_corpus: the reference failed"; exit 1; }
"$LISTING_DRIVER" "$WORK/cases.json" >"$WORK/rs.jsonl" || { echo "listing_corpus: the port failed"; exit 1; }

python3 - "$WORK/py.jsonl" "$WORK/rs.jsonl" <<'EOF'
import json, sys
# The reference suggests its own script's name as the next command.
py = [json.loads(l.replace("python3 OnionAccelerator.py", "onion-accelerator")) for l in open(sys.argv[1])]
rs = [json.loads(l) for l in open(sys.argv[2])]
passed = failed = known = 0
# Differences the port keeps on purpose, each listed in docs/development.md. A case that
# differs only under one of these paths is reported, and does not fail the run.
KNOWN = {
    ("table_no_tbody.html", ".reads.tiny-file-manager"):
        "html5ever inserts <tbody> into a bare table, as a browser does; lxml does not",
}
def walk(a, b, path, out):
    if type(a) is not type(b) and not (isinstance(a, (int, float)) and isinstance(b, (int, float))):
        out.append(f"{path}: py={json.dumps(a)[:160]} rs={json.dumps(b)[:160]}"); return
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                out.append(f"{path}.{k}: only on {'py' if k in a else 'rs'}"); continue
            walk(a[k], b[k], f"{path}.{k}", out)
    elif isinstance(a, list):
        if len(a) != len(b):
            out.append(f"{path}: {len(a)} item(s) on py, {len(b)} on rs")
        for i, (x, y) in enumerate(zip(a, b)):
            walk(x, y, f"{path}[{i}]", out)
    elif a != b:
        out.append(f"{path}: py={json.dumps(a)[:160]} rs={json.dumps(b)[:160]}")
for p, r in zip(py, rs):
    diffs = []
    walk(p, r, "", diffs)
    name = p["case"].split(" @ ")[0]
    excused = [d for d in diffs
               if any(name == f and d.startswith(prefix) for (f, prefix) in KNOWN)]
    if diffs and len(excused) == len(diffs):
        known += 1
        reason = next(r for (f, prefix), r in KNOWN.items() if f == name)
        print(f"KNOWN {p['case']}: {reason}")
        continue
    if diffs:
        failed += 1
        print(f"FAIL  {p['case']}")
        for d in diffs[:6]:
            print(f"      {d}")
    else:
        passed += 1
if len(py) != len(rs):
    failed += 1
    print(f"FAIL  {len(py)} case(s) on py, {len(rs)} on rs")
print(f"listing corpus: {passed} passed, {known} known difference(s), {failed} failed")
sys.exit(1 if failed else 0)
EOF
code=$?
[ $code -eq 0 ] && rm -rf "$WORK" || echo "artifacts kept in $WORK"
exit $code
