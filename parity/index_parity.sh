#!/usr/bin/env bash
# Differential parity for `--mode index`: the reference (OnionAccelerator.py --mode index)
# against the Rust port's onion-accelerator binary, on temp-dir databases.
#
#   parity/index_parity.sh            build the release binary, run every case
#   OA_RS=/path/to/onion-accelerator parity/index_parity.sh   use a built one
#   OA_KEEP=1 parity/index_parity.sh  keep the work directory for inspection
#
# Each case is one sequence of steps. It runs three ways:
#   py   every step by the reference, on its own database
#   rs   every step by the Rust binary, on its own database
#   mix  the steps alternate between the two programs on one database, so each program
#        continues on what the other wrote
# A case passes when, step by step, stdout is identical, the exit codes are identical,
# stderr is identical after dropping the reference's "[INFO] Starting" banner and naming
# the work directory, and at the end every table of all three databases is identical.
# The mix run's output at each step must also equal the reference's solo output there.
#
# Never touches a live farm, Tor, or the network: the index actions read databases only.
# The one action that would download (`fetch` without --dry-run) is not run here: its
# endpoint discovery probes 127.0.0.1:5000-5019, where a real farm may be running. Live
# streaming is not covered here either; tests/live.rs covers it against servers it starts.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
PY_OA="$REF/OnionAccelerator.py"

if [ -z "${OA_RS:-}" ]; then
    (cd "$ROOT" && cargo build --release --quiet -p onion-accelerator --bin onion-accelerator) || exit 1
    OA_RS="$ROOT/target/release/onion-accelerator"
fi
python3 -c 'import requests, socks, tqdm' 2>/dev/null || {
    echo "index_parity: the reference needs requests, tqdm and PySocks; put them on PYTHONPATH"
    exit 1
}

WORK=$(mktemp -d)
if [ -z "${OA_KEEP:-}" ]; then trap 'rm -rf "$WORK"' EXIT; fi
export ONIONACCELERATOR_FARM_DIR="$WORK/no-farm" ONIONACCELERATOR_TOR=/nonexistent/tor
export PYTHONDONTWRITEBYTECODE=1
unset ONIONACCELERATOR_SCOPE ONIONACCELERATOR_INDEX

# Fixtures: the reference's own, written to the work directory, then named here.
python3 "$HERE/index_fixtures.py" "$REF" "$WORK/src" > "$WORK/src.env" || exit 1
. "$WORK/src.env"
URL_A="http://$HOST_A/pub/archive.7z"
mkdir -p "$WORK/scopes"
cat > "$WORK/scopes/scope.toml" <<'TOML'
[scope]
organisations = ["Example Corp"]
TOML
cat > "$WORK/scopes/alt.toml" <<'TOML'
[scope]
organisations = ["Example Holdings"]
TOML

pass=0; fail=0; steps=0
ok() { pass=$((pass + 1)); }
bad() { fail=$((fail + 1)); echo "FAIL  $*"; }

SEQ=()
add() { local IFS=$'\x1f'; SEQ+=("$*"); }

# step_run PROG CASEDIR INDEX ARGS...: one step, by one program, into CASEDIR/step-INDEX.*
step_run() {
    local prog=$1 dir=$2 i=$3; shift 3
    local db="$dir/index.db"
    if [ "$prog" = py ]; then
        (cd "$dir" && ONIONACCELERATOR_INDEX="$db" timeout 120 python3 "$PY_OA" --mode index "$@" \
            >"$dir/step-$i.out" 2>"$dir/step-$i.err" </dev/null); echo $? >"$dir/step-$i.rc"
    else
        (cd "$dir" && ONIONACCELERATOR_INDEX="$db" timeout 120 "$OA_RS" --mode index "$@" \
            >"$dir/step-$i.out" 2>"$dir/step-$i.err" </dev/null); echo $? >"$dir/step-$i.rc"
    fi
    # The work directory is named in messages; drop the banner the reference prints. The
    # usage block is argparse's wrapping of the program's name, which differs by name
    # (OnionAccelerator.py, onion-accelerator): keep the error line, with the name made equal.
    # argparse quotes the choices it lists, except in some 3.14 releases: not compared.
    python3 "$HERE/oa_normalise.py" choices "$dir/step-$i.err"
    sed -i -e "s#$dir#<CASE>#g" -e '/^\[INFO\] Starting OnionAccelerator/d' \
        -e '/^usage: /d' -e '/^ \{4,\}/d' -e 's#^OnionAccelerator\.py: error:#PROG: error:#' \
        -e 's#^onion-accelerator: error:#PROG: error:#' "$dir/step-$i.err"
    sed -i -e "s#$dir#<CASE>#g" "$dir/step-$i.out"
}

# play CASE MODE: every recorded step, by py, rs, or alternating for mix.
play() {
    local name=$1 mode=$2 dir="$WORK/run-$1-$2"
    mkdir -p "$dir/out"
    cp "$WORK/scopes/scope.toml" "$dir/scope.toml"
    local i prog argv a
    for ((i = 0; i < ${#SEQ[@]}; i++)); do
        prog=$mode
        if [ "$mode" = mix ]; then if ((i % 2 == 0)); then prog=py; else prog=rs; fi; fi
        local IFS=$'\x1f'
        read -r -a argv <<< "${SEQ[i]}"
        unset IFS
        for a in "${!argv[@]}"; do argv[a]=${argv[a]//@OUT@/$dir/out}; argv[a]=${argv[a]//@SRC@/$SRC}; argv[a]=${argv[a]//@HOST_A@/$HOST_A}; argv[a]=${argv[a]//@HOST_B@/$HOST_B}; argv[a]=${argv[a]//@URL_A@/$URL_A}; argv[a]=${argv[a]//@WORK@/$WORK}; done
        step_run "$prog" "$dir" "$i" "${argv[@]}"
        steps=$((steps + 1))
    done
    python3 "$HERE/index_dump.py" "$dir/index.db" > "$dir/dump.txt" 2>"$dir/dump.err" || true
}

# check CASE: play it three ways, compare everything.
check() {
    local name=$1 n=${#SEQ[@]} i
    play "$name" py; play "$name" rs; play "$name" mix
    local py="$WORK/run-$name-py" rs="$WORK/run-$name-rs" mix="$WORK/run-$name-mix"
    local good=1
    for ((i = 0; i < n; i++)); do
        for pair in "py rs" "py mix"; do
            set -- $pair
            local a="$WORK/run-$name-$1" b="$WORK/run-$name-$2"
            if ! cmp -s "$a/step-$i.out" "$b/step-$i.out"; then
                bad "$name step $i stdout ($1 vs $2): ${SEQ[i]//$'\x1f'/ }"; diff "$a/step-$i.out" "$b/step-$i.out" | head -10; good=0
            fi
            if ! cmp -s "$a/step-$i.err" "$b/step-$i.err"; then
                bad "$name step $i stderr ($1 vs $2): ${SEQ[i]//$'\x1f'/ }"; diff "$a/step-$i.err" "$b/step-$i.err" | head -10; good=0
            fi
            if ! cmp -s "$a/step-$i.rc" "$b/step-$i.rc"; then
                bad "$name step $i exit code ($1 vs $2): $(cat "$a/step-$i.rc") vs $(cat "$b/step-$i.rc")"; good=0
            fi
        done
    done
    if ! cmp -s "$py/dump.txt" "$rs/dump.txt"; then bad "$name: tables after the run differ (py vs rs)"; diff "$py/dump.txt" "$rs/dump.txt" | head -20; good=0; fi
    if ! cmp -s "$py/dump.txt" "$mix/dump.txt"; then bad "$name: tables after the mixed run differ"; diff "$py/dump.txt" "$mix/dump.txt" | head -20; good=0; fi
    [ $good = 1 ] && ok && echo "ok    $name: $n step(s); outputs, codes, stderr and tables match"
    SEQ=()
}

# ------------------------------------------------------------------ cases
# Crawl directories: ingest, scoring, every reading action, the writing ones, export.
add ingest "@SRC@/run-a"
add ingest "@SRC@/run-b" --scope "$WORK/scopes/scope.toml"
add ingest "@SRC@/run-c"
add ingest "@SRC@/run-a"
add runs
add hits --min-score 1 --limit 50
add hits --format json --min-score 50
add hits --explain --min-score 1 --limit 5
add hits --target "$HOST_A" --min-score 10
add search payroll
add search --format json --target "$HOST_A" payroll
add search --fts payroll
add search "/shares/Example Corp"
add target "$HOST_A" --label "Case 12" --group tier-1 --victim "Example Corp"
add target "$HOST_A"
add target nope.test
add diff --target "$HOST_A"
add diff --target "$HOST_A" --since run-a --until run-b --format json
add diff --target "$HOST_B"
add export --format csv --min-score 1
add export --format jsonl --min-score 50 --target "$HOST_A"
add export --format jsonl --out "@OUT@/hits.jsonl" --min-score 1
add export --format jsonl --out "@OUT@/hits.jsonl" --min-score 1
add export --format jsonl --out "@OUT@/hits.jsonl" --min-score 1 --force
add export --format stix
add rescore --scope "$WORK/scopes/alt.toml"
add rescore
add hits --min-score 1 --limit 50
check crawl

# Archive walks: rvtree output needs its archive; a missing path is an error.
add ingest "@SRC@/tree.nd"
add ingest "@SRC@/tree.nd" --archive-url "@URL_A@" --job-id tree1
add ingest "@SRC@/tree.nd" --archive-url "@URL_A@" --job-id tree1
add ingest "@WORK@/does-not-exist"
add search readme
add hits --min-score 1
check tree

# Usage errors: the words argparse uses, exit 2, nothing written.
add fetch --min-score x
add fetch --min-score
add fetch --min-score 5 --m 3
add search x --format xml
add runs extra
add live
add target
add --bogus
add
add export --format stix
add ingest
add fetch --limit x --min-score 5
add hits --min=50 --lim=5 --format=json
add search -- payroll
check usage

# Fetch, dry run only: selection, narrowing, no download, no endpoint discovery.
add ingest "@SRC@/run-a"
add ingest "@SRC@/run-c"
add fetch --min-score 50 --dry-run
add fetch --min-score 50 --target "$HOST_B" --limit 1 --dry-run
add fetch --min-score 0 --again --dry-run
add fetch --min-score 99 --dry-run
check fetch

echo
echo "index_parity: $pass case(s) matched, $fail failed; $steps step(s) run per program"
[ "$fail" = 0 ]
