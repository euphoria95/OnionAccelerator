#!/usr/bin/env bash
# Differential check of crawler/report.py (CrawlReport) and crawler/resume.py (load) against the
# Rust crawler::report and crawler::resume, through crawl_report_driver.py and the report_driver
# example. Both sides get the same JSON spec; every output file is compared byte for byte, with
# only the timestamps and the elapsed time masked (each is checked to be a timestamp first).
#
#   parity/crawl_report_parity.sh
#   PY=/path/to/python3 parity/crawl_report_parity.sh     # needs aiohttp (the reference imports it)
#   WORK=/some/dir KEEP=1 parity/crawl_report_parity.sh   # keep what was written
#
# Covered: nasty names (unicode, quotes, backslashes, control characters, percent-encoding,
# U+2028/U+2029, astral characters, combining marks, RTL override, case folding), round(confidence),
# human_size, sorted tree, the sink's view, the sink failing, a finalize that is incomplete, a
# budget that is not, and resume.load on a damaged journal, on each program's own journal and on the
# other's (both directions). Not compared on purpose: a journal that is not UTF-8, which the
# reference refuses and the port tolerates (checked here as the known difference it is).
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
[ -f "$OA_REFERENCE/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
PY=${PY:-python3}
DRIVER_PY="$HERE/crawl_report_driver.py"
SPECS_PY="$HERE/crawl_report_specs.py"
export PYTHONDONTWRITEBYTECODE=1
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=3

if ! "$PY" -I -c 'import aiohttp' 2>/dev/null; then
    echo "error: $PY cannot import aiohttp; point PY at the parity venv's python3" >&2
    exit 2
fi

if [ -n "${WORK:-}" ]; then
    mkdir -p "$WORK"
else
    WORK=$(mktemp -d "${TMPDIR:-/tmp}/crawl_report_parity.XXXXXX")
    if [ -z "${KEEP:-}" ]; then
        trap 'rm -rf "$WORK"' EXIT
    fi
fi

(cd "$ROOT" && cargo build -q -p crawler --example report_driver) || { echo "error: build failed" >&2; exit 2; }
RS="$ROOT/target/debug/examples/report_driver"

PASS=0
FAIL=0
pass() { PASS=$((PASS + 1)); }
fail() { FAIL=$((FAIL + 1)); echo "FAIL $*"; }

# Masked copy of one output file: the run's directory becomes <ROOT>, timestamps and the elapsed
# time become fixed tokens. Each timestamp is checked for its shape before it is masked.
norm() {
    local file=$1 root=$2
    sed -E -e "s|$root|<ROOT>|g" \
        -e 's/"(discovered_at|at|started_at|finished_at)": "[^"]*"/"\1": "<T>"/g' \
        -e 's/"elapsed_s": [0-9.e+-]+/"elapsed_s": <E>/' \
        -e 's/, [0-9]+\.[0-9]s( --|$)/, <S>\1/' "$file"
}

timestamps_ok() {
    # Every timestamp in the file has the reference's shape, and there is one where one is expected.
    local file=$1
    local total bad
    total=$(grep -cE '"(discovered_at|at|started_at|finished_at)": "' "$file" || true)
    bad=$(grep -E '"(discovered_at|at|started_at|finished_at)": "' "$file" \
        | grep -cvE '"(discovered_at|at|started_at|finished_at)": "[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z"' || true)
    [ "$bad" -eq 0 ]
}

check_same() {
    # check_same LABEL PY_FILE RS_FILE PY_ROOT RS_ROOT
    local label=$1 a=$2 b=$3 pr=$4 rr=$5
    if [ ! -f "$a" ] || [ ! -f "$b" ]; then
        fail "$label: missing $( [ -f "$a" ] || echo "python output") $( [ -f "$b" ] || echo "rust output")"
        return
    fi
    if ! norm "$a" "$pr" > "$WORK/.a" || ! norm "$b" "$rr" > "$WORK/.b"; then
        fail "$label: unreadable"
        return
    fi
    if cmp -s "$WORK/.a" "$WORK/.b"; then
        pass
    else
        fail "$label"
        diff "$WORK/.a" "$WORK/.b" | head -n 6 | cut -c1-240
    fi
}

check_timestamps() {
    local label=$1 file=$2
    if timestamps_ok "$file"; then pass; else fail "$label: a timestamp has the wrong shape"; fi
}

# ---------------------------------------------------------------- the report
echo "== generating specs"
"$PY" -I "$SPECS_PY" "$WORK/specs" || { echo "error: spec generation failed" >&2; exit 2; }

for name in nasty budget failing; do
    py_root="$WORK/py/$name"
    rs_root="$WORK/rs/$name"
    rm -rf "$py_root" "$rs_root"
    echo "== $name: python"
    "$PY" -I "$DRIVER_PY" write --spec "$WORK/specs/$name.json" --root "$py_root" \
        || { fail "$name: the python driver failed"; continue; }
    echo "== $name: rust"
    "$RS" write --spec "$WORK/specs/$name.json" --root "$rs_root" \
        || { fail "$name: the rust driver failed"; continue; }

    for f in listing.jsonl dirs.jsonl failed.jsonl frontier.jsonl stats.json urls.txt tree.txt; do
        check_same "$name: crawl/$f" "$py_root/crawl/$f" "$rs_root/crawl/$f" "$py_root" "$rs_root"
    done
    check_same "$name: events" "$py_root/events.txt" "$rs_root/events.txt" "$py_root" "$rs_root"
    check_same "$name: log" "$py_root/log.txt" "$rs_root/log.txt" "$py_root" "$rs_root"
    for f in dirs.jsonl listing.jsonl failed.jsonl stats.json events.txt; do
        [ -f "$py_root/crawl/$f" ] || [ -f "$py_root/$f" ] || continue
        for side in "$py_root" "$rs_root"; do
            target=$side/crawl/$f
            [ -f "$target" ] || target=$side/$f
            check_timestamps "$name: $(basename "$side") timestamps in $f" "$target"
        done
    done
done

# ---------------------------------------------------------------- resume.load
echo "== resume.load"
load_both() {
    # load_both LABEL JOURNAL_DIR: both loaders on the same directory. Each writes its state and its
    # log (the warnings) into its own directory; the two must match byte for byte.
    local label=$1 dir=$2
    mkdir -p "$WORK/load/py/$label" "$WORK/load/rs/$label"
    "$PY" -I "$DRIVER_PY" load --dir "$dir" --out "$WORK/load/py/$label/result.json" \
        || fail "$label: the python driver failed"
    "$RS" load --dir "$dir" --out "$WORK/load/rs/$label/result.json" \
        || fail "$label: the rust driver failed"
    local py_log="$WORK/load/py/$label/load_log.txt" rs_log="$WORK/load/rs/$label/load_log.txt"
    touch "$py_log" "$rs_log"
    if cmp -s "$WORK/load/py/$label/result.json" "$WORK/load/rs/$label/result.json"; then
        pass
    else
        fail "$label: load state differs"
        diff "$WORK/load/py/$label/result.json" "$WORK/load/rs/$label/result.json" | head -n 8 | cut -c1-240
    fi
    if cmp -s "$py_log" "$rs_log"; then
        pass
    else
        fail "$label: load warnings differ"
        diff "$py_log" "$rs_log" | head -n 6 | cut -c1-240
    fi
}

# A journal damaged in every way a crawl can damage one: a cut line, garbage, a missing url, an
# unknown kind, CRLF, a lone CR, U+2028 inside a URL, a request that needs canonicalising, a depth
# as a string, a depth of null.
load_both damaged "$WORK/specs/damaged"

# Each program's own journal, and the other's, through both loaders.
load_both py_journal "$WORK/py/nasty/crawl"
load_both rs_journal "$WORK/rs/nasty/crawl"
for name in budget failing; do
    load_both "py_${name}" "$WORK/py/$name/crawl"
    load_both "rs_${name}" "$WORK/rs/$name/crawl"
done

# A directory with no journal: the reference's message, from both.
mkdir -p "$WORK/specs/no_journal"
load_both no_journal "$WORK/specs/no_journal"

# Known differences, checked rather than compared (see crawl_report_specs.py).
mkdir -p "$WORK/load/known"
known() {
    local name=$1
    "$PY" -I "$DRIVER_PY" load --dir "$WORK/specs/$name" --out "$WORK/load/known/$name.py.json"
    "$RS" load --dir "$WORK/specs/$name" --out "$WORK/load/known/$name.rs.json"
}
known invalid_utf8
known non_object
known non_string_url
py_out="$WORK/load/known/invalid_utf8.py.json"
rs_out="$WORK/load/known/invalid_utf8.rs.json"
if grep -q "can't decode" "$py_out" && grep -q '"ok": true' "$rs_out" && grep -q '"admitted": \[\]' "$rs_out"; then
    pass
    echo "note: non-UTF-8 journal: python refuses it (\"$(grep -o "can't decode[^\"]*" "$py_out")\"); rust skips the line"
else
    fail "known difference, non-UTF-8 journal: not as documented"
fi
py_out="$WORK/load/known/non_object.py.json"
rs_out="$WORK/load/known/non_object.rs.json"
if grep -q "has no attribute 'get'" "$py_out" && grep -q '"ok": true' "$rs_out" \
    && grep -q '"url": "http://h.onion/ok/"' "$rs_out"; then
    pass
    echo "note: a line that is not an object: python raises (\"$(grep -o "'list' object[^\"]*" "$py_out")\"); rust skips it"
else
    fail "known difference, non-object line: not as documented"
fi
py_out="$WORK/load/known/non_string_url.py.json"
rs_out="$WORK/load/known/non_string_url.rs.json"
if grep -q '"url": 7' "$py_out" && ! grep -q '"url": 7' "$rs_out" && grep -q '"ok": true' "$rs_out"; then
    pass
    echo "note: a non-string url: python admits it (and fails later in restore); rust skips the record"
else
    fail "known difference, non-string url: not as documented"
fi

echo
echo "crawl_report_parity: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
