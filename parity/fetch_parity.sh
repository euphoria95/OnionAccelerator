#!/usr/bin/env bash
# Differential parity for the crawler's fetcher: the same odd responses, served by one local
# origin, fetched by the reference's AsyncFetcher and by the port's Fetcher, both over plain
# TCP (the proxy is not part of what this checks; the pool tests cover it).
#
#   parity/fetch_parity.sh          build the port's driver, run both sides, compare
#   FETCH_DRIVER=/path/to/fetch_driver   use a built one
#   FETCH_PARITY_KEEP=1                  keep the two raw outputs for inspection
#
# Nothing leaves 127.0.0.1: the origin is started here on an ephemeral port and stopped on exit.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
if [ -z "${FETCH_DRIVER:-}" ]; then
    (cd "$ROOT" && cargo build --quiet -p crawler --example fetch_driver) || exit 1
    FETCH_DRIVER="$ROOT/target/debug/examples/fetch_driver"
fi

WORK=$(mktemp -d)
SERVER_PID=""
cleanup() {
    [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null
    if [ -n "${FETCH_PARITY_KEEP:-}" ]; then echo "fetch_parity: kept $WORK"; else rm -rf "$WORK"; fi
}
trap cleanup EXIT

python3 -I "$HERE/fetch_server.py" "$WORK/port" &
SERVER_PID=$!
for _ in $(seq 1 100); do [ -s "$WORK/port" ] && break; sleep 0.05; done
[ -s "$WORK/port" ] || { echo "fetch_parity: the origin did not start"; exit 1; }
BASE="http://127.0.0.1:$(cat "$WORK/port")"
CASES="$HERE/fetch_cases.tsv"

curl -s "$BASE/reset" >/dev/null
python3 -I "$HERE/fetch_driver.py" "$REF" "$BASE" "$CASES" >"$WORK/py.jsonl" 2>"$WORK/py.err" \
    || { echo "fetch_parity: the reference failed"; cat "$WORK/py.err"; exit 1; }
curl -s "$BASE/reset" >/dev/null
"$FETCH_DRIVER" "$BASE" "$CASES" >"$WORK/rs.jsonl" 2>"$WORK/rs.err" \
    || { echo "fetch_parity: the port failed"; cat "$WORK/rs.err"; exit 1; }

python3 -I "$HERE/fetch_compare.py" "$WORK/py.jsonl" "$WORK/rs.jsonl"
