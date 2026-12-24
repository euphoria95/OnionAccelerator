#!/usr/bin/env bash
# Differential parity: remote_viewer's Python rvtree (the reference) against the Rust
# port, over the reference's own fixtures and test servers. This is the cutover gate.
#
#   parity/rvtree_parity.sh            build the release binary, run every case
#   parity/rvtree_parity.sh PART...    only these: list probe errors extract-7z extract-tar extract-rar pooled damaged
#   RVTREE_RS=/path/to/rvtree ...           use an already built binary
#
# Each run has its own servers and work directory, so parts can run side by side.
#
# Every server binds 127.0.0.1 and every run uses --proxy none or the local SOCKS5 test
# servers: no case touches Tor or the network. Exits 0 when every case matches.
set -u

PARTS=${*:-list probe errors extract-7z extract-tar extract-rar pooled damaged}
for part in $PARTS; do
    case $part in
        list|probe|errors|extract-7z|extract-tar|extract-rar|pooled|damaged) ;;
        *) echo "parity: no part named '$part'" >&2; exit 2 ;;
    esac
done
want() { [[ " $PARTS " == *" $1 "* ]]; }

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
RV="$REF/remote_viewer"
FIX="$RV/tests/fixtures"

if [ -z "${RVTREE_RS:-}" ]; then
    (cd "$ROOT" && cargo build --release --quiet) || exit 1
    RVTREE_RS="$ROOT/target/release/rvtree"
fi
RS=$RVTREE_RS

WORK=$(mktemp -d)
PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null; wait 2>/dev/null' EXIT

# serve KIND: start one server process, print its address once it is listening.
serve() {
    python3 "$HERE/servers.py" "$1" "$FIX" "$WORK/$1.addr" 2>>"$WORK/servers.log" &
    PIDS+=($!)
}
for kind in plain rangeless gate gate_ranges socks; do serve $kind; done
SOCKS_PID=${PIDS[4]}
for kind in plain rangeless gate gate_ranges socks; do
    for _ in $(seq 50); do [ -s "$WORK/$kind.addr" ] && break; sleep 0.1; done
    [ -s "$WORK/$kind.addr" ] || { echo "parity: $kind server did not start"; exit 1; }
done
BASE=$(cat "$WORK/plain.addr"); RANGELESS=$(cat "$WORK/rangeless.addr")
GATE=$(cat "$WORK/gate.addr"); GATE_RANGES=$(cat "$WORK/gate_ranges.addr")
SOCKS=$(cat "$WORK/socks.addr")

cd "$RV" || exit 1
pass=0; fail=0
ok() { pass=$((pass + 1)); }
bad() { fail=$((fail + 1)); echo "FAIL  $*"; }

# run WHO ARGS...: one invocation, into $WORK/WHO.{out,err,code}.
run() {
    local who=$1; shift
    if [ "$who" = py ]; then python3 -m rvtree "$@"; else "$RS" "$@"; fi \
        >"$WORK/$who.out" 2>"$WORK/$who.err"
    echo $? >"$WORK/$who.code"
}

# same LABEL CODE ARGS...: the reference must exit CODE (so a broken setup cannot pass
# by failing identically on both sides), and the port must match its exit code, stdout,
# and last stderr line (the summary, or the error message).
same() {
    local label=$1 want=$2; shift 2
    run py "$@"; run rs "$@"
    if [ "$(cat "$WORK/py.code")" != "$want" ]; then
        bad "$label: reference exited $(cat "$WORK/py.code"), expected $want: $(tail -1 "$WORK/py.err")"
    elif ! cmp -s "$WORK/py.code" "$WORK/rs.code"; then
        bad "$label: exit py=$want rs=$(cat "$WORK/rs.code"): $(tail -1 "$WORK/rs.err")"
    elif ! cmp -s "$WORK/py.out" "$WORK/rs.out"; then
        bad "$label: stdout differs"; diff "$WORK/py.out" "$WORK/rs.out" | head -5
    elif ! cmp -s <(tail -1 "$WORK/py.err") <(tail -1 "$WORK/rs.err"); then
        bad "$label: stderr py='$(tail -1 "$WORK/py.err")' rs='$(tail -1 "$WORK/rs.err")'"
    else
        ok
    fi
}

# The reference's exit code for listing each fixture as is.
list_code() {
    case $1 in
        selfsigned.*|*.tar.gz) echo 1 ;;  # not an archive; gzip has no random access
        *.singleblock.tar.xz) echo 3 ;;   # one xz block: refused without --force
        *) echo 0 ;;
    esac
}

# file_members URL: the reference's file members, one path per line.
file_members() {
    python3 -m rvtree list "$1" --proxy none -f ndjson 2>/dev/null | python3 -c "import sys, json
for e in map(json.loads, sys.stdin):
    if e['kind'] == 'file': print(e['path'])"
}

if want list; then
echo "== list: every fixture x every format"
for f in $(cd "$FIX" && ls | grep -v '^payload$'); do
    for fmt in tree long json ndjson; do
        same "list $f -f $fmt" "$(list_code "$f")" list "$BASE/$f" --proxy none -f "$fmt"
    done
done
fi  # list

if want probe; then
echo "== probe"
for f in $(cd "$FIX" && ls test.*); do
    same "probe $f" 0 probe "$BASE/$f" --proxy none
done
same "probe --multirange" 0 probe "$BASE/test.zip" --proxy none --multirange
fi  # probe

if want errors; then
echo "== refusals and errors"
same "single-block xz --force" 0 list "$BASE/test.singleblock.tar.xz" --proxy none --force
same "404" 1 list "$BASE/missing.zip" --proxy none
same "--limit" 0 list "$BASE/test.tar" --proxy none --limit 3
same "--limit-blocks" 0 list "$BASE/test.multiblock.tar.xz" --proxy none --limit-blocks 2
same "wrong --archive-type" 1 list "$BASE/test.zip" --proxy none --archive-type tar
same "socks5:// refused" 2 list "$BASE/test.zip" --proxy socks5://127.0.0.1:9
# This server advertises Accept-Ranges and then ignores them: an error, not a spool.
same "ranges ignored" 1 list "$RANGELESS/test.zip" --proxy none
same "ranges ignored --spool-temp" 1 list "$RANGELESS/test.zip" --proxy none --spool-temp
same "gate (rangeless)" 3 list "$GATE" --proxy none
same "gate --spool-temp" 0 list "$GATE" --proxy none --spool-temp
same "gate with ranges" 0 list "$GATE_RANGES" --proxy none
fi  # errors

# extract_all ARCHIVE...: every file member, byte for byte.
extract_all() {
local f m pc rc
echo "== extract: every file member of $*"
for f in "$@"; do
    file_members "$BASE/$f" >"$WORK/members"
    [ -s "$WORK/members" ] || bad "extract $f: no members listed"
    while IFS= read -r m; do
        rm -f "$WORK/py.bin" "$WORK/rs.bin"
        python3 -m rvtree extract "$BASE/$f" "$m" --proxy none -q --force -o "$WORK/py.bin" 2>/dev/null; pc=$?
        "$RS" extract "$BASE/$f" "$m" --proxy none -q --force -o "$WORK/rs.bin" 2>/dev/null; rc=$?
        if [ "$pc" = 0 ] && [ "$rc" = 0 ] && cmp -s "$WORK/py.bin" "$WORK/rs.bin"; then
            ok
        else
            bad "extract $f '$m': exit py=$pc rs=$rc"
        fi
    done <"$WORK/members"
done
}
if want extract-7z; then
extract_all test.zip test.7z test.nonsolid.7z
same "extract --max-fetch" 3 extract "$BASE/test.7z" "$(file_members "$BASE/test.7z" | head -1)" \
    --proxy none --max-fetch 1 -o "$WORK/max-fetch.bin"
fi
want extract-tar && extract_all test.tar test.multiblock.tar.xz
want extract-rar && extract_all test.rar4.rar test.rar5.rar test.solid.rar5.rar test.unicode.rar4.rar

if want pooled; then
echo "== pooled through two local SOCKS5 servers"
# Output must match; the request count may differ by hedging luck, within 10%; and
# each endpoint's connections must stay near the reference's (one per lane, reused).
requests() { tail -1 "$WORK/$1.err" | sed -n 's/.* in \([0-9,]*\) requests.*/\1/p' | tr -d ,; }
conns() {
    rm -f "$WORK/socks.addr.stats"
    kill -USR1 "$SOCKS_PID"
    for _ in $(seq 30); do [ -s "$WORK/socks.addr.stats" ] && break; sleep 0.1; done
    python3 -c "import json, sys
print(','.join(str(sum(c.values())) for c in json.load(open(sys.argv[1]))))" "$WORK/socks.addr.stats"
}
LBASE=${BASE/127.0.0.1/localhost}  # resolved by the proxy, as a .onion would be
for f in test.zip test.tar test.multiblock.tar.xz test.rar5.rar test.7z; do
    args=(list "$LBASE/$f" --endpoints "$SOCKS" --circuits-per-endpoint 2 -f long)
    run py "${args[@]}"; pyc=$(conns)
    run rs "${args[@]}"; rsc=$(conns)
    pr=$(requests py); rr=$(requests rs)
    # Racing makes the count vary on both sides. One run over the budget proves nothing, so
    # it is settled by the sum of five.
    if [ -n "$pr" ] && [ -n "$rr" ] && [ $((rr * 10)) -gt $((pr * 11)) ]; then
        for _ in 1 2 3 4; do
            run py "${args[@]}"; pr=$((pr + $(requests py)))
            run rs "${args[@]}"; rr=$((rr + $(requests rs)))
        done
    fi
    if [ "$(cat "$WORK/py.code")" != 0 ] || ! cmp -s "$WORK/py.code" "$WORK/rs.code" ||
        ! cmp -s "$WORK/py.out" "$WORK/rs.out"; then
        bad "pooled $f: exit py=$(cat "$WORK/py.code") rs=$(cat "$WORK/rs.code"), or output differs"
    elif [ -z "$pr" ] || [ -z "$rr" ] || [ $((rr * 10)) -gt $((pr * 11)) ]; then
        bad "pooled $f: requests py=$pr rs=$rr"
    elif ! python3 -c "import sys
p, r = ([int(x) for x in s.split(',')] for s in sys.argv[1:])
sys.exit(any(b > a + 1 for a, b in zip(p, r)))" "$pyc" "$rsc"; then
        bad "pooled $f: connections per endpoint py=$pyc rs=$rsc"
    else
        ok
    fi
    printf '      %-24s requests py=%-4s rs=%-4s connections py=%-5s rs=%s\n' "$f" "$pr" "$rr" "$pyc" "$rsc"
done
fi  # pooled

if want damaged; then
echo "== damaged archives, listed and extracted from"
if python3 "$HERE/rvtree_hostile.py" "$RS" "${HOSTILE_ROUNDS:-12}" "${HOSTILE_SEED:-1}" >"$WORK/hostile.txt" 2>&1; then
    ok
else
    bad "damaged archives"
fi
sed 's/^/      /' "$WORK/hostile.txt"
fi  # damaged

echo
echo "parity: $pass passed, $fail failed"
if [ "$fail" -eq 0 ]; then rm -rf "$WORK"; else echo "artifacts kept in $WORK"; fi
[ "$fail" -eq 0 ]
