#!/usr/bin/env bash
# Differential parity: OnionAccelerator.py (the reference) against the Rust port's
# onion-accelerator binary. The cutover gate for the main program.
#
#   parity/oa_parity.sh                 build the release binaries, run every case
#   OA_RS=... OA_DRIVER=... ENGINE_DRIVER=... FARM_DRIVER=... CRAWL_DRIVER=... parity/oa_parity.sh
#                                            use built ones (any that are unset are built)
#   parity/oa_parity.sh cli download     only those parts (cli download tree stream engine farm
#                                             crawl); parts share nothing and may run side by side
#   OA_RS=parity/oa_python_as_rs.sh ... parity/oa_parity.sh crawl
#                                            the reference standing in for the binary: every case
#                                            must pass with both sides the reference
#
# The crawl part runs the reference's own tests for the crawl engine with crawler.crawl and
# crawler.resume swapped for CRAWL_DRIVER (engine_shim/rust_crawler*.py; the reference of the
# driver's protocol is rust_crawler_refdriver.py, for checking the shim before the port exists),
# then the CLI's --mode crawl and --detect, through --socks onto the harness's own origin
# (oa_servers.py crawl) and SOCKS servers, both programs, every output file compared.
#
# Needs the reference's own dependencies, PySocks included (requests' socks5h support):
# if `python3 -c 'import socks'` fails, install it or put it on PYTHONPATH.
#
# Every server binds 127.0.0.1. The download modes are driven in-process (oa_driver.py /
# examples/oa_driver.rs) with explicit proxy lists, because their CLI discovers proxies
# on the fixed 127.0.0.1:5000-5019, where a real farm may be running; tree mode runs
# through the CLI with --base-port on this harness's own SOCKS pair. The farm part runs
# tests/stubtor.py for tor, in state directories of its own. No case touches Tor, a real
# farm, or the network. Exits 0 when every case matches.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
FIX="$REF/remote_viewer/tests/fixtures"
PY_OA="$REF/OnionAccelerator.py"

python3 -c 'import requests, socks, tqdm' 2>/dev/null || {
    echo "oa_parity: the reference needs requests, tqdm and PySocks; put them on PYTHONPATH"
    exit 1
}
[ -f "$FIX/test.zip" ] || { echo "oa_parity: run remote_viewer/tests/make_fixtures.sh first"; exit 1; }
if [ -z "${OA_RS:-}" ] || [ -z "${OA_DRIVER:-}" ] || [ -z "${ENGINE_DRIVER:-}" ] || [ -z "${FARM_DRIVER:-}" ] || [ -z "${CRAWL_DRIVER:-}" ]; then
    (cd "$ROOT" && cargo build --release --quiet -p onion-accelerator --bin onion-accelerator --examples &&
        cargo build --release --quiet -p crawler --example crawl_driver) || exit 1
    OA_RS="${OA_RS:-$ROOT/target/release/onion-accelerator}"
    OA_DRIVER="${OA_DRIVER:-$ROOT/target/release/examples/oa_driver}"
    ENGINE_DRIVER="${ENGINE_DRIVER:-$ROOT/target/release/examples/engine_driver}"
    FARM_DRIVER="${FARM_DRIVER:-$ROOT/target/release/examples/farm_driver}"
    CRAWL_DRIVER="${CRAWL_DRIVER:-$ROOT/target/release/examples/crawl_driver}"
fi

PARTS=" ${*:-cli download tree stream engine farm crawl} "
want() { [[ "$PARTS" == *" $1 "* ]]; }

WORK=$(mktemp -d)
# Whatever a case does with --farm, it cannot reach this user's own or start a real tor.
export ONIONACCELERATOR_FARM_DIR="$WORK/no-farm" ONIONACCELERATOR_TOR=/nonexistent/tor
PIDS=()
trap 'kill "${PIDS[@]}" 2>/dev/null; wait 2>/dev/null' EXIT
pass=0; fail=0
ok() { pass=$((pass + 1)); }
bad() { fail=$((fail + 1)); echo "FAIL  $*"; }

# ------------------------------------------------------------------ the origin's files
ORIGIN="$WORK/origin"
mkdir -p "$ORIGIN"/{a,b,c/d,v1,v2}
python3 - "$ORIGIN" <<'EOF'
import os, random, sys
root = sys.argv[1]
rnd = random.Random(20261029)
def put(rel, n):
    with open(os.path.join(root, rel), "wb") as fh:
        fh.write(bytes(rnd.getrandbits(8) for _ in range(n)))
put("a/one.bin", 200_000); put("b/one.bin", 300_000); put("mid.bin", 1_500_000)
put("big.bin", 3 * 1024 * 1024 + 12_345)
open(os.path.join(root, "c/d/two.txt"), "w").write("hello\n")
for v in ("v1", "v2"):
    open(os.path.join(root, v, "Thumbs.db"), "wb").write(b"same bytes in every copy\n")
EOF

# serve NAME KIND ARG: start one server, its address into $WORK/NAME.addr.
serve() {
    python3 "$HERE/oa_servers.py" "$2" "$3" "$WORK/$1.addr" 2>>"$WORK/servers.log" &
    PIDS+=($!)
}
serve files files "$ORIGIN"
serve norange files_norange "$ORIGIN"
serve fixtures files "$FIX"
serve misc misc -
serve socks socks 2
serve pair socks_pair -
serve p405 probe '{"head_status": 405}'
serve p501 probe '{"head_status": 405, "range_status": 501, "chunked": true}'
serve pignore probe '{"head_status": 405, "ignore_ranges": true}'
serve predir probe '{"redirect": "/real.bin"}'
serve pdisp probe '{"omit_content_length": true, "extra_headers": {"Content-Disposition": "attachment; size=1048576"}}'
for name in files norange fixtures misc socks pair p405 p501 pignore predir pdisp; do
    for _ in $(seq 100); do [ -s "$WORK/$name.addr" ] && break; sleep 0.1; done
    [ -s "$WORK/$name.addr" ] || { echo "oa_parity: $name server did not start"; cat "$WORK/servers.log"; exit 1; }
done

FILES=$(cat "$WORK/files.addr"); FIXS=$(cat "$WORK/fixtures.addr"); MISC=$(cat "$WORK/misc.addr")
NORANGE=$(cat "$WORK/norange.addr")
SOCKS=$(cat "$WORK/socks.addr"); S1=${SOCKS%%,*}; S2=${SOCKS##*,}
PAIR=$(cat "$WORK/pair.addr")
DEAD=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
PROXY_PORTS="${S1##*:},${S2##*:},$DEAD"

# ------------------------------------------------------------------ the command line
want cli && echo "== command line (no network)"
# cli WHO DIR ARGS...: one invocation in DIR, into $WORK/WHO.{out,err,code}.
cli() {
    local who=$1 dir=$2; shift 2
    if [ "$who" = py ]; then
        (cd "$dir" && python3 "$PY_OA" "$@")
    else
        (cd "$dir" && "$OA_RS" "$@")
    fi >"$WORK/$who.out" 2>"$WORK/$who.err"
    echo $? >"$WORK/$who.code"
}
# Both sides start from DIR's contents (URLS: none | empty | one).
same_cli() {
    local want=$1 urls=$2; shift 2
    for who in py rs; do
        rm -rf "$WORK/cwd-$who"; mkdir -p "$WORK/cwd-$who"
        case $urls in
            empty) printf '\n   \n' >"$WORK/cwd-$who/URLs.txt" ;;
            one) echo "http://a.onion/x" >"$WORK/cwd-$who/URLs.txt" ;;
        esac
        cli $who "$WORK/cwd-$who" "$@"
    done
    local pc rc pe re po ro
    pc=$(cat "$WORK/py.code"); rc=$(cat "$WORK/rs.code")
    python3 "$HERE/oa_normalise.py" choices "$WORK/py.err" "$WORK/rs.err"
    pe=$(tail -1 "$WORK/py.err" | sed 's/^[^ ]*: error: /error: /')
    re=$(tail -1 "$WORK/rs.err" | sed 's/^[^ ]*: error: /error: /')
    local as=log; [ "${1:-}" = --full-help ] && [ "$want" = 0 ] && as=full-help
    po=$(python3 "$HERE/oa_normalise.py" $as "$WORK/py.out" "") || po="<normaliser failed>"
    ro=$(python3 "$HERE/oa_normalise.py" $as "$WORK/rs.out" "") || ro="<normaliser failed: rs>"
    if [ "$pc" != "$want" ]; then
        bad "cli [$*]: the reference exited $pc, expected $want: $(tail -1 "$WORK/py.err")"
    elif [ "$pc" != "$rc" ] || [ "$pe" != "$re" ] || [ "$po" != "$ro" ]; then
        bad "cli [$*]: exit py=$pc rs=$rc"
        [ "$pe" != "$re" ] && printf '      py: %s\n      rs: %s\n' "$pe" "$re"
        [ "$po" != "$ro" ] && diff <(echo "$po") <(echo "$ro") | head -6 | sed 's/^/      /'
    else
        ok
    fi
}
if want cli; then
# --templates directories for --list-profiles: one that adds and overrides, one broken.
mkdir -p "$WORK/tpl-ok" "$WORK/tpl-bad"
printf 'name = "mine"\ntitle = "Mine"\npriority = 99\n[extract]\nstrategy = "anchors"\n' >"$WORK/tpl-ok/mine.toml"
printf 'name = "apache-autoindex"\ntitle = "Overridden"\n[extract]\nstrategy = "anchors"\n' >"$WORK/tpl-ok/apache.toml"
printf 'name = "x"\n[extract]\nstrategy = "rows"\nrowz = "tr"\n' >"$WORK/tpl-bad/broken.toml"
while IFS='|' read -r want urls args; do
    [ -z "$want" ] && continue
    eval "set -- $args"
    same_cli "$want" "$urls" "$@"
done <<'EOF'
2|none|--mode x
2|none|--mode
2|none|--mod tree --url http://a/b.zip --farm up
2|none|--count abc --farm status
2|none|--url foo --mode multi
2|none|--url '' --mode multi
2|none|--url /etc/passwd --mode multi
2|none|--farm up --farm-tune bad
2|none|--mode multi --bogus
2|none|--mode multi -- list
2|none|--socks ,, --mode crawl
2|none|--socks a:b --mode crawl
2|one|--stream --mode speedtest
2|none|
2|none|--mode multi --farm up
2|none|--farm up --url http://x/y
2|none|--farm status --farm-tune onion
2|none|--farm down --farm-tune off
2|none|--farm status --stream
2|none|--farm run --farm-backend systemd
2|none|--farm up --farm-backend docker
2|none|--farm-backend process --mode multi
2|none|--farm run --farm-tune onion
1|none|--farm up --count 1
1|none|--farm run --count 1
0|none|--farm status
0|none|--farm down
0|none|--farm destroy
2|none|--mode tree
2|none|--mode tree --url http://a/x.zip --url http://b/y.zip
2|none|--mode tree --url http://a/x.zip -- frob
2|none|--mode tree --url http://a/x.zip -- -v list
2|none|--mode tree --url http://a/x.zip -- list http://c/z.zip
2|none|--full-help bogus
2|none|--retries 2.5 --mode multi
2|none|--retries=x --mode multi
2|none|--m multi
2|none|--s ,
2|none|--time-budget abc --mode crawl
2|none|--preserve-path=1 --mode multi
2|none|--help=x
2|none|--mode=nope
2|none|--farm=up --mode=multi
2|none|--mode multi stray
2|none|--mode multi --piece-size 1K
2|none|--mode multi --piece-size 257M
2|none|--mode multi --piece-size huge
2|none|--mode multi --piece-size 4MM
2|none|--mode index --stream
2|none|--mode index --farm up
1|none|--mode multi --piece-size 1.5m --fresh
1|none|--mode partial --piece-size 65536 --circuits-per-endpoint 3
1|none|--mode multi --url http://127.0.0.1:9/f --socks 127.0.0.1:$DEAD
1|none|--mode partial --url http://127.0.0.1:9/f --socks 127.0.0.1:$DEAD,127.0.0.1:$DEAD --stream 0
2|none|--mode speedtest --url "it's"
1|none|--mode multi
1|none|--mode partial --retries 5
0|empty|--mode multi
0|empty|--mode speedtest
0|none|--full-help
0|none|--full-help multi
0|none|--full-help partial
0|none|--full-help speedtest
0|none|--full-help tree
0|none|--full-help crawl
0|none|--full-help farm
0|none|--full-help index
0|none|--full-help --mode crawl
0|none|--list-profiles
0|none|--list-profiles --templates $WORK/tpl-ok
1|none|--list-profiles --templates $WORK/tpl-bad
0|none|--list-profiles --templates $WORK/no-such-dir --templates $WORK/tpl-ok
EOF

fi

# ------------------------------------------------------------------ download modes
if want download; then
echo "== download modes, in-process, through two local SOCKS5 servers"
# drive LABEL SORT SPEC: run both drivers on SPEC, each in a fresh directory; compare
# the normalised log and every file written.
drive() {
    local label=$1 sort=$2 spec=$3
    for who in py rs; do
        rm -rf "$WORK/run-$who"; mkdir -p "$WORK/run-$who"
        if [ "$who" = py ]; then
            (cd "$WORK/run-$who" && python3 "$HERE/oa_driver.py" "$spec")
        else
            (cd "$WORK/run-$who" && "$OA_DRIVER" "$spec")
        fi >"$WORK/$who.out" 2>"$WORK/$who.err"
        echo $? >"$WORK/$who.code"
        python3 "$HERE/oa_normalise.py" log "$WORK/$who.out" "$PROXY_PORTS" $sort >"$WORK/$who.log" &&
            python3 "$HERE/oa_normalise.py" tree "$WORK/run-$who" >"$WORK/$who.tree" ||
            echo broken >"$WORK/norm.failed"
    done
    if [ -e "$WORK/norm.failed" ]; then
        rm -f "$WORK/norm.failed"; bad "$label: could not normalise the output"
    elif [ ! -s "$WORK/py.log" ]; then
        bad "$label: the reference logged nothing"
    elif [ "$(cat "$WORK/py.code")" != 0 ]; then
        bad "$label: the reference failed: $(tail -2 "$WORK/py.err")"
    elif ! cmp -s "$WORK/py.code" "$WORK/rs.code"; then
        bad "$label: exit py=$(cat "$WORK/py.code") rs=$(cat "$WORK/rs.code"): $(tail -2 "$WORK/rs.err")"
    elif ! cmp -s "$WORK/py.tree" "$WORK/rs.tree"; then
        bad "$label: files differ"; diff "$WORK/py.tree" "$WORK/rs.tree" | head -8 | sed 's/^/      /'
    elif ! cmp -s "$WORK/py.log" "$WORK/rs.log"; then
        bad "$label: log differs"; diff "$WORK/py.log" "$WORK/rs.log" | head -12 | sed 's/^/      /'
    else
        ok
    fi
    printf '      %-40s %s file(s), %s log line(s)\n' "$label" "$(grep -c . "$WORK/py.tree")" "$(grep -c . "$WORK/py.log")"
}
P2="\"$S1\", \"$S2\""
drive "multi, flat" --sort "{\"mode\": \"multi\", \"urls\": [\"$FILES/a/one.bin\", \"$FILES/c/d/two.txt\", \"$FILES/big.bin\"], \"proxies\": [$P2]}"
drive "multi, --preserve-path" --sort "{\"mode\": \"multi\", \"urls\": [\"$FILES/a/one.bin\", \"$FILES/b/one.bin\", \"$FILES/c/d/two.txt\"], \"proxies\": [$P2], \"preserve_path\": true}"
drive "multi, flat collisions" --sort "{\"mode\": \"multi\", \"urls\": [\"$FILES/v1/Thumbs.db\", \"$FILES/v2/Thumbs.db\"], \"proxies\": [$P2]}"
drive "multi, error pages and encodings" --sort "{\"mode\": \"multi\", \"urls\": [\"$MISC/model.STEP\", \"$MISC/note.txt\", \"$MISC/bare404.bin\", \"$MISC/notes.txt\", \"$MISC/deflated.txt\", \"$MISC/trunc.bin\"], \"proxies\": [$P2], \"retries\": 2}"
drive "multi, a dead proxy first" --sort "{\"mode\": \"multi\", \"urls\": [\"$FILES/mid.bin\"], \"proxies\": [\"127.0.0.1:$DEAD\", \"$S1\"]}"
drive "partial, split and single" --sort "{\"mode\": \"partial\", \"urls\": [\"$FILES/big.bin\", \"$FILES/c/d/two.txt\"], \"proxies\": [$P2]}"
drive "partial, no size: sequential" --sort "{\"mode\": \"partial\", \"urls\": [\"$(cat "$WORK/p501.addr")/f.bin\"], \"proxies\": [$P2], \"retries\": 1}"
drive "partial, ranges ignored: refused" --sort "{\"mode\": \"partial\", \"urls\": [\"$NORANGE/big.bin\"], \"proxies\": [$P2], \"retries\": 1}"
drive "partial, an error page" --sort "{\"mode\": \"partial\", \"urls\": [\"$MISC/model.STEP\"], \"proxies\": [$P2], \"retries\": 1}"
drive "speedtest" --sort "{\"mode\": \"speedtest\", \"urls\": [\"$FILES/mid.bin\", \"$MISC/bare404.bin\", \"$(cat "$WORK/p405.addr")/f.bin\"], \"proxies\": [$P2, \"127.0.0.1:$DEAD\"]}"

echo "== size ladder"
PROBES=""
for name in p405 p501 pignore predir pdisp; do PROBES="$PROBES\"$(cat "$WORK/$name.addr")/f.bin\", "; done
drive "probe ladder" "" "{\"mode\": \"probe\", \"urls\": [$PROBES\"$FILES/big.bin\", \"$FILES/absent.bin\", \"$MISC/notes.txt\", \"http://127.0.0.1:$DEAD/x\"], \"proxies\": [\"$S1\"]}"

fi

# ------------------------------------------------------------------ tree mode
if want tree; then
echo "== --mode tree over a discovered SOCKS pair (127.0.0.1:$PAIR-$((PAIR + 1)))"
# stdout is the result alone; the program's own lines are on stderr, next to rvtree's.
tree_log() {
    { cat "$WORK/$1.out"; echo "-- stderr"; grep '^\[' "$WORK/$1.err"; } >"$WORK/$1.both"
    python3 "$HERE/oa_normalise.py" log "$WORK/$1.both" "" >"$WORK/$1.log" ||
        echo "<normaliser failed: $1>" >"$WORK/$1.log"
}
for f in test.zip test.tar test.multiblock.tar.xz test.7z test.rar5.rar test.tar.gz; do
    for shape in tree json; do
        for who in py rs; do
            rm -rf "$WORK/cwd-$who"; mkdir -p "$WORK/cwd-$who"
            cli $who "$WORK/cwd-$who" --mode tree --base-port "$PAIR" --count 2 --url "$FIXS/$f" -- list -f $shape
            tree_log $who
        done
        if ! grep -q "rvtree over 2 lane(s)" "$WORK/py.log"; then
            bad "tree $f -f $shape: the reference did not run over the pair: $(tail -1 "$WORK/py.err")"
        elif ! cmp -s "$WORK/py.code" "$WORK/rs.code" || ! cmp -s "$WORK/py.log" "$WORK/rs.log"; then
            bad "tree $f -f $shape: exit py=$(cat "$WORK/py.code") rs=$(cat "$WORK/rs.code"), or output differs"
            diff "$WORK/py.log" "$WORK/rs.log" | head -8 | sed 's/^/      /'
        else
            ok
        fi
    done
    meta() { grep -oE '"(bytes_fetched|requests)": [0-9]+' "$WORK/$1.out" | sed 's/.*: //' | paste -sd/ -; }
    printf '      %-26s exit %s   json bytes/requests py=%s rs=%s\n' "$f" "$(cat "$WORK/py.code")" "$(meta py)" "$(meta rs)"
done

# Connection flags after `--` reach the transport, or are named as having no effect.
for who in py rs; do
    rm -rf "$WORK/cwd-$who"; mkdir -p "$WORK/cwd-$who"
    cli $who "$WORK/cwd-$who" --mode tree --base-port "$PAIR" --count 2 --url "$FIXS/test.zip" -- \
        list -f ndjson --circuits-per-endpoint 2 --hedge=1 --retries 1 --timeout 30 --circuits 9
    tree_log $who
done
if ! grep -q "rvtree over 4 lane(s)" "$WORK/py.log" || ! grep -q "circuits has no effect" "$WORK/py.log"; then
    bad "tree, connection flags: the reference ignored them: $(tail -1 "$WORK/py.err")"
elif ! cmp -s "$WORK/py.code" "$WORK/rs.code" || ! cmp -s "$WORK/py.log" "$WORK/rs.log"; then
    bad "tree, connection flags: exit py=$(cat "$WORK/py.code") rs=$(cat "$WORK/rs.code"), or output differs"
    diff "$WORK/py.log" "$WORK/rs.log" | head -8 | sed 's/^/      /'
else
    ok
fi

fi

# ------------------------------------------------------------------ --stream
if want stream; then
echo "== --stream: what a consumer attached to /events sees"
# stream_case LABEL ARGS...: both sides under oa_stream.py, events and exit compared.
stream_case() {
    local label=$1; shift
    rm -rf "$WORK/cwd-py" "$WORK/cwd-rs"; mkdir -p "$WORK/cwd-py" "$WORK/cwd-rs"
    python3 "$HERE/oa_stream.py" "$WORK/s-py" "$WORK/cwd-py" python3 "$PY_OA" "$@"
    python3 "$HERE/oa_stream.py" "$WORK/s-rs" "$WORK/cwd-rs" "$OA_RS" "$@"
    if ! grep -q '"kind": "run.start"' "$WORK/s-py.events" 2>/dev/null; then
        bad "$label: the reference streamed nothing (exit $(cat "$WORK/s-py.code" 2>/dev/null))"
    elif ! cmp -s "$WORK/s-py.code" "$WORK/s-rs.code" || ! cmp -s "$WORK/s-py.events" "$WORK/s-rs.events"; then
        bad "$label: exit py=$(cat "$WORK/s-py.code") rs=$(cat "$WORK/s-rs.code"), or the events differ"
        diff "$WORK/s-py.events" "$WORK/s-rs.events" | head -8 | sed 's/^/      /'
    else
        ok
    fi
    printf '      %-40s %s event(s)\n' "$label" "$(grep -c . "$WORK/s-py.events")"
}
for f in test.zip test.7z test.rar5.rar; do
    stream_case "tree $f" --mode tree --base-port "$PAIR" --count 2 --url "$FIXS/$f" \
        --stream 127.0.0.1:0 --stream-wait -- list -f json
done
stream_case "tree, a bare-port bind" --mode tree --base-port "$PAIR" --count 2 \
    --url "$FIXS/test.tar" --stream 0 --stream-wait -- list
# One lane, so that the pieces come in one order.
for mode in multi partial; do
    stream_case "$mode, three pieces and one" --mode $mode --socks "$S1" --circuits-per-endpoint 1 \
        --url "$FILES/mid.bin" --url "$FILES/c/d/two.txt" --piece-size 512K \
        --stream 127.0.0.1:0 --stream-wait
done
fi

# ------------------------------------------------------------------ the engine itself
# pytest_case LABEL ARGS...: with the port in oacore.engine's place (parity/engine_shim).
pytest_case() {
    local label=$1; shift
    if (cd "$REF" && ENGINE_DRIVER="$ENGINE_DRIVER" FARM_DRIVER="$FARM_DRIVER" PYTHONDONTWRITEBYTECODE=1 \
        PYTHONPATH="$HERE/engine_shim:$REF:$REF/tests:$REF/remote_viewer/tests${PYTHONPATH:+:$PYTHONPATH}" \
        python3 -m pytest -q -p no:cacheprovider --basetemp "$WORK/pytest-$label" "$@") >"$WORK/$label.pytest" 2>&1; then
        ok
    else
        bad "$label: $(tail -1 "$WORK/$label.pytest")"
        grep -E "^(FAILED|ERROR|E  )" "$WORK/$label.pytest" | head -12 | sed 's/^/      /'
    fi
    printf '      %-40s %s\n' "$label" "$(tail -1 "$WORK/$label.pytest")"
}
if want engine; then
echo "== the reference's own engine tests, and transfers handed between the two (needs pytest)"
pytest_case engine -m "not slow" tests/test_download_engine.py
pytest_case interop --rootdir "$REF" -c "$REF/pyproject.toml" "$HERE/test_engine_interop.py"
pytest_case memory -m slow tests/test_download_engine.py
fi

# ------------------------------------------------------------------ the rootless farm
if want farm; then
echo "== --farm, process backend, with a stand-in for tor"
FARM_PORT=$(python3 -c 'import socket, random
while True:
    base = random.randint(20000, 59000)
    try:
        for i in range(2):
            with socket.socket() as s: s.bind(("127.0.0.1", base + i))
    except OSError: continue
    print(base); break')
export STUB_TOR_BOOTSTRAP_SECONDS=0.2
# farm WHO STATE ARGS...: one --farm command on STATE, its log appended to $WORK/farm-STATE.log.
farm() {
    local who=$1 state=$2; shift 2
    mkdir -p "$WORK/cwd-$who"
    ONIONACCELERATOR_FARM_DIR="$WORK/$state" ONIONACCELERATOR_TOR="$REF/tests/stubtor.py" \
        cli $who "$WORK/cwd-$who" --farm "$@"
    { echo "-- $* (exit $(cat "$WORK/$who.code"))"; cat "$WORK/$who.out"; } >>"$WORK/farm-$state.log"
}
farm_log() {
    python3 "$HERE/oa_normalise.py" log "$WORK/farm-$1.log" "" | sed -E "s/pid [0-9]+/pid N/; s#$WORK/$1#STATE#"
}
same_farm() {
    if [ "$(farm_log "$2")" = "$(farm_log "$3")" ]; then ok; else
        bad "$1"; diff <(farm_log "$2") <(farm_log "$3") | head -12 | sed 's/^/      /'; fi
    printf '      %-40s %s log line(s)\n' "$1" "$(farm_log "$2" | grep -c .)"
}
UP="up --count 2 --base-port $FARM_PORT --bootstrap-timeout 20"
for who in py rs; do
    farm $who life-$who $UP
    farm $who life-$who status
    farm $who life-$who $UP
    farm $who life-$who $UP --farm-tune onion
    farm $who life-$who $UP --farm-tune onion-aggressive
    sed "s#$WORK/life-$who#STATE#" "$WORK/life-$who"/oa0?/torrc >"$WORK/torrc-$who"
    farm $who life-$who down
    farm $who life-$who status
    farm $who life-$who $UP
    farm $who life-$who destroy
    [ -e "$WORK/life-$who" ] && bad "$who left its state directory behind"
    mkdir "$WORK/foreign-$who"; touch "$WORK/foreign-$who/keep"
    farm $who foreign-$who $UP
    farm $who foreign-$who destroy
    STUB_TOR_STALL_AT=40 farm $who stuck-$who up --count 1 --base-port "$FARM_PORT" --bootstrap-timeout 2
    farm $who stuck-$who status
    farm $who stuck-$who destroy
done
same_farm "farm: up, tune, down, destroy" life-py life-rs
if cmp -s "$WORK/torrc-py" "$WORK/torrc-rs"; then ok; else bad "farm: the torrcs differ"; fi
same_farm "farm: somebody else's directory" foreign-py foreign-rs
same_farm "farm: tor stuck at 40%" stuck-py stuck-rs

# One program's farm in the other's hands: both see the same thing, and either may act on it.
pids() { cat "$WORK/$1"/oa0?/tor.pid 2>/dev/null | paste -sd, -; }
for pair in "py rs" "rs py"; do
    set -- $pair; state=shared-$1
    farm $1 $state $UP; before=$(pids $state)
    for who in py rs; do
        cp "$WORK/farm-$state.log" "$WORK/farm-$state-$who.log"
        farm $who $state status; tail -n +4 "$WORK/$who.out" >"$WORK/seen-$who"
    done
    farm $2 $state $UP; again=$(pids $state)
    farm $2 $state destroy
    if [ -z "$before" ] || [ "$before" != "$again" ]; then
        bad "farm of $1 under $2: instances were replaced ($before, then $again)"
    elif ! cmp -s "$WORK/seen-py" "$WORK/seen-rs"; then
        bad "farm of $1: the two report it differently"; diff "$WORK/seen-py" "$WORK/seen-rs" | sed 's/^/      /'
    elif [ -e "$WORK/$state" ] || kill -0 ${before//,/ } 2>/dev/null; then
        bad "farm of $1: $2 did not take it down"
    else
        ok
    fi
done

# --farm run: an instance that dies comes back, and SIGTERM takes all of it down.
for who in py rs; do
    state=runs-$who; mkdir -p "$WORK/cwd-$who"
    if [ "$who" = py ]; then cmd=(python3 -u "$PY_OA"); else cmd=("$OA_RS"); fi
    (cd "$WORK/cwd-$who" && ONIONACCELERATOR_FARM_DIR="$WORK/$state" \
        ONIONACCELERATOR_TOR="$REF/tests/stubtor.py" exec "${cmd[@]}" --farm run --count 2 \
        --base-port "$FARM_PORT" --bootstrap-timeout 20) >"$WORK/farm-$state.log" 2>"$WORK/farm-$state.err" &
    runner=$!; PIDS+=($runner)
    waits() { for _ in $(seq 100); do grep -q "$1" "$WORK/farm-$state.log" && return; sleep 0.1; done; }
    waits "supervised"
    victim=$(cat "$WORK/$state/oa01/tor.pid"); kill -9 "$victim"
    waits "restarting it"; sleep 1
    [ "$(cat "$WORK/$state/oa01/tor.pid")" != "$victim" ] || bad "farm run, $who: the dead instance did not come back"
    last=$(pids $state)
    kill -TERM $runner; wait $runner; echo "exit $?" >>"$WORK/farm-$state.log"
    kill -0 ${last//,/ } 2>/dev/null && bad "farm run, $who: an instance outlived it"
done
same_farm "farm: run" runs-py runs-rs

pytest_case farm tests/test_farm_process.py
fi

# ------------------------------------------------------------------ the crawl
# Three things. The reference's own tests for the engine, run against the port's driver:
# tests/test_crawl_local.py, test_stream_crawl.py and test_socks_transport.py, with
# crawler.crawl swapped for the port (engine_shim/rust_crawler*.py). The CLI, --mode crawl and
# --detect, through --socks onto this harness's own origin and SOCKS servers, with every output
# file compared. And the windows that must hand off: kill -9 and --resume, crossed between the
# two programs, a damaged journal, a SIGINT. Every case runs both programs on the same origin.
#
# The crawl origin is oa_servers.py's `crawl` kind (sites in oa_servers.py). Its requests are
# counted: a case compares the two programs' request logs as well as their output.
if want crawl; then
echo "== crawl: the reference's engine tests on the port's driver, then the CLI and the hand-offs"
CRAWL="$WORK/crawl"; mkdir -p "$CRAWL/out"
TPLDIR="$CRAWL/templates"; mkdir -p "$TPLDIR"
# The API profile the reference's own test writes, for the api site.
cat >"$TPLDIR/test-api.toml" <<'TOML'
name = "test-api"
title = "The local API test server"
priority = 95
[match]
body_regex = "alist"
[extract]
strategy = "json"
rows = "data.content"
dir_field = "is_dir"
[navigate]
kind = "api"
method = "POST"
url = "{origin}/api/fs/list"
body = '{"path": "/{path}"}'
[navigate.headers]
Content-Type = "application/json"
[download]
url = "{origin}/{path}"
TOML

# Cases the reference's own tests cannot be driven through, each named here with the reason.
# tests/test_detect.py is not run: its 19 tests call the reference's listing layer (ListingEngine,
# rank, render) directly; listing_corpus.sh compares that layer on the same fixtures.
CRAWL_DESELECT=(
  # reads the reference's Crawler._progress directly, with STATS_INTERVAL patched
  --deselect tests/test_stream_crawl.py::test_progress_events_say_the_run_is_still_moving
  # needs a per-endpoint refusal from a custom connector; direct mode dials targets, not endpoints
  --deselect tests/test_crawl_local.py::test_a_dead_endpoint_is_parked_and_the_crawl_still_completes
  # drive the reference's own pool and fetcher objects (AsyncLanePool, AsyncFetcher, Job)
  --deselect tests/test_socks_transport.py::test_every_lane_presents_its_own_credential
  --deselect tests/test_socks_transport.py::test_rotate_replaces_the_credential
  --deselect tests/test_socks_transport.py::test_extended_errors_decide_the_verdict
  --deselect tests/test_socks_transport.py::test_a_plain_socks_refusal_rotates_and_counts_against_the_endpoint
)
PYTEST_FILES=(test_crawl_local test_stream_crawl test_socks_transport)

# Each case writes its verdict lines to $CRAWL/out/LABEL; the parent counts them at the end.
cok() { echo "PASS  $*"; }
cbad() { echo "FAIL  $*"; }
CRAWL_RUNNING=()
# A bare `wait` would also wait for this script's servers, which never exit: wait for ours only.
crawl_wait() { [ ${#CRAWL_RUNNING[@]} -gt 0 ] && wait "${CRAWL_RUNNING[@]}" 2>/dev/null; return 0; }
running_count() {
    local n=0 p q
    for p in $(jobs -rp); do for q in "${CRAWL_RUNNING[@]}"; do [ "$p" = "$q" ] && n=$((n + 1)); done; done
    echo "$n"
}
# pool_case LABEL CMD...: run CMD in the background, at most three at once (the machine is shared).
pool_case() {
    local label=$1; shift
    while [ "$(running_count)" -ge 3 ]; do wait -n "${CRAWL_RUNNING[@]}" 2>/dev/null; done
    ( "$@" ) >"$CRAWL/out/$label" 2>&1 &
    CRAWL_RUNNING+=($!)
}

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }

# site_up DIR SITE PORT: an origin for one run on PORT; its address in DIR/origin.addr.
site_up() {
    rm -f "$1/origin.addr"; : >"$1/requests.log"
    python3 "$HERE/oa_servers.py" crawl "$2" "$1/origin.addr" "$1/requests.log" "$3" 2>>"$1/servers.err" &
    SITE_PID=$!
    for _ in $(seq 100); do [ -s "$1/origin.addr" ] && return 0; sleep 0.1; done
    echo "crawl: the $2 origin did not start"; return 1
}
# the program for SIDE: py is the reference, rs is the binary under test
program() { if [ "$1" = py ]; then PROGRAM=(python3 "$PY_OA"); else PROGRAM=("$OA_RS"); fi; }
# substitute DIR-relative placeholders in one argument
subst() { local a=$1; a=${a//@ORIGIN@/$ORIGIN}; a=${a//@TPL@/$TPLDIR}; a=${a//@REFUSE@/${REFUSE_ADDR:-}}; printf '%s' "$a"; }

# side_run DIR SIDE SITE LOOSE ARGS...: one program, one run, all of it in DIR.
side_run() {
    local dir=$1 side=$2 site=$3 loose=$4; shift 4
    mkdir -p "$dir/cwd"
    site_up "$dir" "$site" "$(free_port)" || return 1
    ORIGIN=$(cat "$dir/origin.addr")
    program "$side"
    local -a args=(); local a
    for a in "$@"; do args+=("$(subst "$a")"); done
    (cd "$dir/cwd" && exec "${PROGRAM[@]}" "${args[@]}") >"$dir/stdout" 2>"$dir/stderr"
    echo $? >"$dir/code"
    kill "$SITE_PID" 2>/dev/null; wait "$SITE_PID" 2>/dev/null
    [ "$side" = rs ] && [ -n "${CRAWL_MUTATE:-}" ] && mutate_run "$dir" "$CRAWL_MUTATE"
    snap "$dir" "$loose"
}

# mutate_side DIR WHO: the port's side of a run, changed when CRAWL_MUTATE is set.
mutate_side() { [ "$2" = rs ] && [ -n "${CRAWL_MUTATE:-}" ] && mutate_run "$1" "$CRAWL_MUTATE"; return 0; }

# mutate_run DIR MODE: a self-check of the comparison. The port's own artefacts of one run are
# changed in one way, and the case that compares them must fail. exit: the exit code is off by
# one. field: one line of its stdout and stderr gains a character, and one record's URL (or a
# stream's first URL) is altered. order: the first and last record of listing.jsonl swap places
# (only an exact compare can see that).
mutate_run() {
    local dir=$1 mode=$2
    case "$mode" in
        exit)
            local f="$dir/code"; [ -f "$f" ] || f="$dir/s.code"
            echo $(( $(cat "$f") + 1 )) >"$f" ;;
        field|order)
            python3 - "$dir/cwd/crawls" "$mode" "$dir" <<'EOF'
import glob, os, sys
root, mode, run = sys.argv[1], sys.argv[2], sys.argv[3]
events = os.path.join(run, "s.events")          # a --stream run's events, when it was one
if mode == "field":
    # One field of the program's own text: the first line of each stream it printed.
    for name in ("stdout", "stderr"):
        path = os.path.join(run, name)
        if os.path.exists(path):
            text = open(path, encoding="utf-8").read()
            open(path, "w", encoding="utf-8").write(text.replace("\n", " X\n", 1) if "\n" in text else text + "X")
if os.path.exists(events):
    lines = open(events, encoding="utf-8").read().splitlines(keepends=True)
    if mode == "field":
        lines = [l.replace("http://", "hxxp://", 1) for l in lines]
    elif len(lines) > 1:
        lines[0], lines[-1] = lines[-1], lines[0]
    open(events, "w", encoding="utf-8").write("".join(lines))
for jobdir in glob.glob(os.path.join(root, "*")):
    for name in ("listing.jsonl", "dirs.jsonl", "failed.jsonl"):
        path = os.path.join(jobdir, name)
        if not os.path.exists(path):
            continue
        lines = open(path, encoding="utf-8").read().splitlines(keepends=True)
        if not lines:
            continue
        if mode == "field":
            lines[0] = lines[0].replace('"url": "http://', '"url": "hxxp://', 1)
        elif len(lines) > 1:
            lines[0], lines[-1] = lines[-1], lines[0]
        open(path, "w", encoding="utf-8").write("".join(lines))
EOF
            ;;
        *) echo "mutate_run: unknown mode $mode" >&2; return 1 ;;
    esac
}

# snap DIR LOOSE: DIR/norm/*, the normalised artefacts of one run. LOOSE=1: the order records
# come in is not compared, only the multiset of lines.
snap() {
    local dir=$1 loose=$2 n="$1/norm" L="" f j i
    [ "$loose" = 1 ] && L=--loose
    rm -rf "$n"; mkdir -p "$n"
    python3 "$HERE/oa_normalise.py" crawl-log "$dir/stdout" "$dir/cwd" "" $L >"$n/stdout"
    python3 "$HERE/oa_normalise.py" crawl-log "$dir/stderr" "$dir/cwd" "" $L >"$n/stderr"
    : >"$n/log"
    # The newest log is this run's: a resumed run's directory also holds the log of the run it
    # resumes, copied in with it.
    f=$(ls -t "$dir"/cwd/logs/*.log 2>/dev/null | head -1)
    [ -n "$f" ] && python3 "$HERE/oa_normalise.py" crawl-log "$f" "$dir/cwd" "" $L >>"$n/log"
    : >"$n/jobs"; i=0
    # Oldest first by modification: a resumed run's job directory is written after the one it
    # resumes, and its name, which sorts by the second it began, cannot say which came first.
    for j in $(ls -d -tr "$dir"/cwd/crawls/*/ 2>/dev/null); do
        [ -d "$j" ] || continue
        i=$((i + 1)); echo "## job $i" >>"$n/jobs"
        python3 "$HERE/oa_normalise.py" crawl-job "$j" "$dir/cwd" "$L" >>"$n/jobs"
    done
    if [ -d "$dir/cwd/downloads" ]; then
        python3 "$HERE/oa_normalise.py" tree "$dir/cwd/downloads" | sed -E 's/127\.0\.0\.1:[0-9]+/127.0.0.1:P/g' >"$n/downloads"
    else
        echo "no downloads/" >"$n/downloads"
    fi
    if [ "$loose" = 1 ]; then sort "$dir/requests.log" >"$n/requests"; else cp "$dir/requests.log" "$n/requests"; fi
}

# compare LABEL PY RS WANT: both runs' artefacts, and the reference's own exit code.
compare() {
    local label=$1 py=$2 rs=$3 want=$4 what pc rc ok=1
    pc=$(cat "$py/code" 2>/dev/null); rc=$(cat "$rs/code" 2>/dev/null)
    if [ "$pc" != "$want" ]; then
        cbad "$label: the reference exited $pc, expected $want: $(tail -1 "$py/stderr" 2>/dev/null)"; return
    fi
    if [ "$pc" != "$rc" ]; then
        cbad "$label: exit py=$pc rs=$rc: $(tail -2 "$rs/stderr" 2>/dev/null | tr '\n' ' ')"; ok=0
    fi
    for what in stdout stderr log jobs downloads requests; do
        if ! cmp -s "$py/norm/$what" "$rs/norm/$what"; then
            cbad "$label: $what differs"; ok=0
            diff "$py/norm/$what" "$rs/norm/$what" | head -8 | sed 's/^/      /'
        fi
    done
    [ $ok = 1 ] && cok "$label"
}

LOOSE_BASE=(--mode crawl --socks "$S1,$S2" --circuits-per-endpoint 2)
EXACT_BASE=(--mode crawl --socks "$S1" --circuits-per-endpoint 1 --workers 1)

# case_both LABEL SITE WANT ARGS...: both programs, loose (several workers and endpoints) and
# exact (one worker, one endpoint, where the order must be exact).
case_both() {
    local label=$1 site=$2 want=$3; shift 3
    local d=$CRAWL/$label
    for who in py rs; do
        side_run "$d/loose-$who" $who "$site" 1 "${LOOSE_BASE[@]}" "$@" >/dev/null
        side_run "$d/exact-$who" $who "$site" 0 "${EXACT_BASE[@]}" "$@" >/dev/null
    done
    compare "$label (loose)" "$d/loose-py" "$d/loose-rs" "$want"
    compare "$label (exact)" "$d/exact-py" "$d/exact-rs" "$want"
}

# case_detect LABEL SITE WANT ARGS...: --detect, both programs, once.
case_detect() {
    local label=$1 site=$2 want=$3; shift 3
    local d=$CRAWL/$label
    for who in py rs; do side_run "$d/$who" $who "$site" 1 --mode crawl --socks "$S1,$S2" "$@" >/dev/null; done
    compare "$label" "$d/py" "$d/rs" "$want"
}

# case_stream LABEL SITE WANT ARGS...: a consumer attached to /events, exact, as oa_stream.py
# does it for tree mode.
case_stream() {
    local label=$1 site=$2 want=$3; shift 3
    local d=$CRAWL/$label who port
    for who in py rs; do
        d=$CRAWL/$label/$who; mkdir -p "$d/cwd"
        port=$(free_port); site_up "$d" "$site" "$port" || return 1
        ORIGIN=$(cat "$d/origin.addr"); program "$who"
        local -a args=(); local a
        for a in "$@"; do args+=("$(subst "$a")"); done
        python3 "$HERE/oa_stream.py" "$d/s" "$d/cwd" "${PROGRAM[@]}" "${args[@]}" "${EXACT_BASE[@]}"
        mutate_side "$d" "$who"
        kill "$SITE_PID" 2>/dev/null; wait "$SITE_PID" 2>/dev/null
        local sc="s#$d/cwd#CWD#g"
        sed -E -e "$sc" -e 's/[0-9]{8}_[0-9]{6}_[a-z0-9]{6}/JOB/g' -e 's/(127\.0\.0\.1|localhost):[0-9]+/\1:P/g' \
            -e 's/"(elapsed_ms|elapsed_s)": [0-9.]+/"\1": N/g' -e 's/"discovered_at": "[^"]*"/"discovered_at": "TIME"/g' \
            "$d/s.events" >"$d/s.norm"
    done
    local pc rc
    pc=$(cat "$CRAWL/$label/py/s.code"); rc=$(cat "$CRAWL/$label/rs/s.code")
    if ! grep -q '"kind": "run.start"' "$CRAWL/$label/py/s.events" 2>/dev/null; then
        cbad "$label: the reference streamed nothing (exit $pc)"
    elif [ "$pc" != "$want" ]; then
        cbad "$label: the reference exited $pc, expected $want"
    elif [ "$pc" != "$rc" ] || ! cmp -s "$CRAWL/$label/py/s.norm" "$CRAWL/$label/rs/s.norm"; then
        cbad "$label: exit py=$pc rs=$rc, or the events differ"
        diff "$CRAWL/$label/py/s.norm" "$CRAWL/$label/rs/s.norm" | head -8 | sed 's/^/      /'
    else
        cok "$label ($(grep -c . "$CRAWL/$label/py/s.norm") event(s))"
    fi
}

# wait_for_request DIR PATTERN: until the origin has logged a request matching PATTERN.
wait_for_request() {
    for _ in $(seq 300); do grep -q "$2" "$1/requests.log" 2>/dev/null && return 0; sleep 0.1; done
    echo "crawl: no request matching $2 in $1"; return 1
}

# ---- the cases that go through the CLI, side by side
# Each line: LABEL SITE WANT FLAGS. FLAGS are passed after the base flags, so they win.
while IFS='|' read -r label site want args; do
    [ -z "$label" ] && continue
    case "$label" in
        c-detect-*|c-stream-detect) continue ;;
    esac
    eval "set -- $args"
    pool_case "$label" case_both "$label" "$site" "$want" "$@"
done <<'CASES'
c-tree-default|tree|0|--url @ORIGIN@/
c-tree-depth2|tree|0|--url @ORIGIN@/ --max-depth 2
c-tree-dfs|tree|0|--url @ORIGIN@/ --order dfs
c-tree-switch|tree|0|--url @ORIGIN@/ --order dfs --switch-after 3
c-tree-maxpages|tree|0|--url @ORIGIN@/ --max-pages 3 --workers 1
c-tree-filters|tree|0|--url @ORIGIN@/ --include 'apache|nginx|offsite|:[0-9]+/$' --exclude deep
c-tree-badregex|tree|1|--url @ORIGIN@/ --include '('
c-tree-offsite|tree|0|--url @ORIGIN@/ --allow-offsite
c-tree-profile-unknown|tree|1|--url @ORIGIN@/ --profile nosuch
c-tree-profile-apache|tree|0|--url @ORIGIN@/ --profile apache-autoindex
c-tree-download|tree|0|--url @ORIGIN@/ --download
c-paged-s3|paged|0|--url @ORIGIN@/?list-type=2 --profile s3-bucket-xml
c-api|api|0|--url @ORIGIN@/ --profile test-api --templates @TPL@
c-api-noprofile|api|1|--url @ORIGIN@/
c-wide|wide|0|--url @ORIGIN@/ --per-host 1
c-chain|chain|0|--url @ORIGIN@/ --max-depth 4
c-charset|charset|0|--url @ORIGIN@/
c-corpus|corpus|0|--url @ORIGIN@/ --max-depth 3
c-retry|retry|0|--url @ORIGIN@/ --retries 3
c-retry-giveup|retry|0|--url @ORIGIN@/ --retries 2
c-max-page-bytes|retry|0|--url @ORIGIN@/ --retries 2 --max-page-bytes 4096
CASES

# A few cases need a SOCKS server that refuses every CONNECT the way tor does.
for code in 0xF0 0xF3 0x04; do
    refuse_case() {
        local label=$1 code=$2
        python3 "$HERE/oa_servers.py" socks_refuse "$code" "$CRAWL/$label.addr" >/dev/null 2>&1 &
        local refuse=$!
        for _ in $(seq 100); do [ -s "$CRAWL/$label.addr" ] && break; sleep 0.1; done
        REFUSE_ADDR=$(cat "$CRAWL/$label.addr")
        case_both "$label" tree 1 --url @ORIGIN@/ --socks @REFUSE@ --retries 2
        kill "$refuse" 2>/dev/null; wait "$refuse" 2>/dev/null
    }
    pool_case "c-refused-$code" refuse_case "c-refused-$code" "$code"
done

# ---- detection and the stream, both programs
pool_case c-detect-match case_detect c-detect-match tree 0 --detect --url @ORIGIN@/
pool_case c-detect-nomatch case_detect c-detect-nomatch landing 1 --detect --url @ORIGIN@/
pool_case c-detect-templates case_detect c-detect-templates api 0 --detect --url @ORIGIN@/ --profile test-api --templates @TPL@
pool_case c-detect-several case_detect c-detect-several tree 0 --detect --url @ORIGIN@/ --url @ORIGIN@/landing/
pool_case c-stream-crawl case_stream c-stream-crawl tree 0 --url @ORIGIN@/ --stream 127.0.0.1:0 --stream-wait --stream-bodies
pool_case c-stream-detect case_stream c-stream-detect tree 0 --detect --url @ORIGIN@/ --stream 127.0.0.1:0 --stream-wait --stream-bodies

# ---- the reference's own engine tests, on the port's driver, with the calls counted
pytest_shim() {
    local f=$1
    [ -x "${CRAWL_DRIVER:-}" ] || { cbad "pytest $f: CRAWL_DRIVER is not an executable"; return; }
    rm -f "$CRAWL/calls-$f"
    (cd "$REF" && CRAWL_DRIVER="$CRAWL_DRIVER" CRAWL_CALLS_LOG="$CRAWL/calls-$f" PYTHONDONTWRITEBYTECODE=1 \
        PYTHONPATH="$HERE/engine_shim:$REF:$REF/tests:$REF/remote_viewer/tests${PYTHONPATH:+:$PYTHONPATH}" \
        python3 -m pytest -q -p no:cacheprovider --basetemp "$CRAWL/bt-$f" "${CRAWL_DESELECT[@]}" "tests/$f.py") \
        >"$CRAWL/pytest-$f.txt" 2>&1
    local rc=$?
    local summary; summary=$(tail -1 "$CRAWL/pytest-$f.txt")
    # A run whose tests never reached the driver must fail: count what crossed the boundary.
    local crawls detects resumes
    crawls=$(grep -c '^crawl$' "$CRAWL/calls-$f" 2>/dev/null); crawls=${crawls:-0}
    detects=$(grep -c '^detect$' "$CRAWL/calls-$f" 2>/dev/null); detects=${detects:-0}
    resumes=$(grep -c '^resume$' "$CRAWL/calls-$f" 2>/dev/null); resumes=${resumes:-0}
    local need_detect=0 need_resume=0
    [ "$f" = test_crawl_local ] && { need_detect=1; need_resume=1; }
    if [ $rc -ne 0 ]; then
        cbad "pytest $f through the port's driver: $summary"
        grep -E "^(FAILED|ERROR)" "$CRAWL/pytest-$f.txt" | head -8 | sed 's/^/      /'
    elif [ "$crawls" -lt 1 ] || { [ $need_detect = 1 ] && [ "$detects" -lt 1 ]; } || { [ $need_resume = 1 ] && [ "$resumes" -lt 1 ]; }; then
        cbad "pytest $f: the driver was not reached (crawl=$crawls detect=$detects resume=$resumes)"
    else
        cok "pytest $f through the driver: $summary (crawl=$crawls detect=$detects resume=$resumes)"
    fi
}
for f in "${PYTEST_FILES[@]}"; do pool_case "pytest-$f" pytest_shim "$f"; done

# ---- the windows that must hand off, and SIGINT: timing-sensitive, so they run alone
crawl_wait
CRAWL_RUNNING=()

# hold_site: one origin per window, on the port the family shares: the journal names it.
# kill_window DIR WHO PORT: a crawl, killed with -9 once its first directory is held.
kill_window() {
    local d=$1 who=$2 port=$3
    mkdir -p "$d/cwd"
    site_up "$d" hold "$port" || return 1
    local srv=$SITE_PID; ORIGIN=$(cat "$d/origin.addr"); program "$who"
    (cd "$d/cwd" && exec "${PROGRAM[@]}" --url "$ORIGIN/" "${EXACT_BASE[@]}") >"$d/stdout" 2>"$d/stderr" &
    local pid=$!
    wait_for_request "$d" "GET /held/" && sleep 1
    kill -9 "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; echo $? >"$d/code"
    mutate_side "$d" "$who"
    kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null
    snap "$d" 0
}
# resume_window DIR WHO PORT JOB: the same program, or the other, picks a crawl up from DIR/cwd.
resume_window() {
    local d=$1 who=$2 port=$3 job=$4
    site_up "$d" hold "$port" || return 1
    local srv=$SITE_PID; ORIGIN=$(cat "$d/origin.addr"); program "$who"
    (cd "$d/cwd" && exec "${PROGRAM[@]}" --url "$ORIGIN/" --resume "$job" "${EXACT_BASE[@]}") >"$d/stdout" 2>"$d/stderr"
    echo $? >"$d/code"
    mutate_side "$d" "$who"
    kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null
    snap "$d" 0
}
kill_family() {
    local K=$CRAWL/kill9 port; port=$(free_port)
    mkdir -p "$K"
    kill_window "$K/py-start" py "$port"
    kill_window "$K/rs-start" rs "$port"
    # Each program resumes its own; then each resumes the other's, from a copy of its window.
    for who in py rs; do
        cp -a "$K/$who-start" "$K/$who-resume"
    done
    cp -a "$K/py-start" "$K/x1-from-py"; cp -a "$K/rs-start" "$K/x2-from-rs"
    local job_py job_rs
    job_py=$(basename "$(ls -d "$K/py-start/cwd/crawls"/*/ | head -1)")
    job_rs=$(basename "$(ls -d "$K/rs-start/cwd/crawls"/*/ | head -1)")
    resume_window "$K/py-resume" py "$port" "crawls/$job_py"
    resume_window "$K/rs-resume" rs "$port" "crawls/$job_rs"
    resume_window "$K/x1-from-py" rs "$port" "crawls/$job_py"
    resume_window "$K/x2-from-rs" py "$port" "crawls/$job_rs"
    compare "kill -9 then --resume: the killed windows (exact)" "$K/py-start" "$K/rs-start" 137
    compare "kill -9 then --resume, same program: py, rs" "$K/py-resume" "$K/rs-resume" 0
    compare "kill -9 by py, resumed by rs (exact)" "$K/py-resume" "$K/x1-from-py" 0
    compare "kill -9 by rs, resumed by py (exact)" "$K/rs-resume" "$K/x2-from-rs" 0
}
kill_family > "$CRAWL/out/z-kill-family" 2>&1

# A journal whose last line was cut short: both programs resume from the same damaged copy.
damaged_journal() {
    local D=$CRAWL/damaged port; port=$(free_port)
    mkdir -p "$D/src/cwd"
    site_up "$D/src" tree "$port" || return 1
    ORIGIN=$(cat "$D/src/origin.addr"); program py
    (cd "$D/src/cwd" && exec "${PROGRAM[@]}" --url "$ORIGIN/" "${EXACT_BASE[@]}") >/dev/null 2>&1
    kill "$SITE_PID" 2>/dev/null; wait "$SITE_PID" 2>/dev/null
    local job; job=$(basename "$(ls -d "$D/src/cwd/crawls"/*/ | head -1)")
    local who
    for who in py rs; do
        mkdir -p "$D/$who"; cp -a "$D/src/cwd" "$D/$who/cwd"
        python3 - "$D/$who/cwd/crawls/$job/frontier.jsonl" <<'EOF'
import sys
path = sys.argv[1]
lines = open(path, "rb").read().splitlines(keepends=True)
# The last record, cut short in the middle of a plain ASCII line: the journal is not
# damaged in any byte a reader could disagree about.
last = lines[-1]
lines[-1] = last[: len(last) // 2]
open(path, "wb").write(b"".join(lines))
EOF
        site_up "$D/$who" tree "$port" || return 1
        ORIGIN=$(cat "$D/$who/origin.addr"); program "$who"
        (cd "$D/$who/cwd" && exec "${PROGRAM[@]}" --url "$ORIGIN/" --resume "crawls/$job" "${EXACT_BASE[@]}") >"$D/$who/stdout" 2>"$D/$who/stderr"
        echo $? >"$D/$who/code"
        mutate_side "$D/$who" "$who"
        kill "$SITE_PID" 2>/dev/null; wait "$SITE_PID" 2>/dev/null
        snap "$D/$who" 0
    done
    compare "a journal with a damaged last line, resumed (exact)" "$D/py" "$D/rs" 0
}
damaged_journal > "$CRAWL/out/z-damaged-journal" 2>&1

# SIGINT mid-crawl: the run stops, and writes every summary file it always writes.
sigint_case() {
    local d=$CRAWL/sigint port; port=$(free_port)
    for who in py rs; do
        local w=$d/$who; mkdir -p "$w/cwd"
        site_up "$w" hold "$port" || return 1
        ORIGIN=$(cat "$w/origin.addr"); program "$who"
        local srv=$SITE_PID
        (cd "$w/cwd" && exec "${PROGRAM[@]}" --url "$ORIGIN/" "${EXACT_BASE[@]}") >"$w/stdout" 2>"$w/stderr" &
        local pid=$!
        wait_for_request "$w" "GET /held/" && sleep 1
        kill -INT "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; echo $? >"$w/code"
        mutate_side "$w" "$who"
        kill "$srv" 2>/dev/null; wait "$srv" 2>/dev/null
        snap "$w" 0
    done
    compare "SIGINT mid-crawl (exact)" "$d/py" "$d/rs" 0
    local n
    for who in py rs; do
        n=$(ls "$d/$who/cwd"/crawls/*/ 2>/dev/null | grep -c -E '^(dirs|failed|frontier|listing)\.jsonl$|^(stats\.json|tree\.txt|urls\.txt)$')
        [ "$n" = 7 ] || cbad "SIGINT, $who: $n of the 7 output files were written"
    done
}
sigint_case > "$CRAWL/out/z-sigint" 2>&1

# --time-budget: the run stops on the clock and says so.
time_budget_case() {
    local d=$CRAWL/time-budget
    for who in py rs; do side_run "$d/exact-$who" $who hold 0 "${EXACT_BASE[@]}" --url @ORIGIN@/ --time-budget 1 >/dev/null; done
    compare "--time-budget 1 (exact)" "$d/exact-py" "$d/exact-rs" 0
}
time_budget_case > "$CRAWL/out/z-time-budget" 2>&1

# --resume on a directory with no journal: the reference's FileNotFoundError, and the same exit.
nojournal_case() {
    local d=$CRAWL/nojournal
    for who in py rs; do
        mkdir -p "$d/$who/cwd/crawls/nojournal"
        site_up "$d/$who" tree "$(free_port)" || return 1
        ORIGIN=$(cat "$d/$who/origin.addr"); program "$who"
        (cd "$d/$who/cwd" && exec "${PROGRAM[@]}" --url "$ORIGIN/" --resume crawls/nojournal "${EXACT_BASE[@]}") >"$d/$who/stdout" 2>"$d/$who/stderr"
        echo $? >"$d/$who/code"
        mutate_side "$d/$who" "$who"
        kill "$SITE_PID" 2>/dev/null; wait "$SITE_PID" 2>/dev/null
    done
    local pc rc
    pc=$(cat "$d/py/code"); rc=$(cat "$d/rs/code")
    if [ "$pc" != 1 ]; then cbad "--resume without a journal: the reference exited $pc, expected 1"
    elif [ "$rc" != "$pc" ]; then cbad "--resume without a journal: exit py=$pc rs=$rc"
    # The reference raises the message as an uncaught traceback on stderr; the port logs it as
    # an ERROR line on stdout. Each side must say it on one of the two, the exit code is the
    # contract.
    elif ! cat "$d/py/stdout" "$d/py/stderr" | grep -q "no frontier journal at crawls/nojournal/frontier.jsonl" ||
         ! cat "$d/rs/stdout" "$d/rs/stderr" | grep -q "no frontier journal at crawls/nojournal/frontier.jsonl"; then
        cbad "--resume without a journal: the message is missing on one side"
    else
        cok "--resume without a journal (exit 1, the message on both)"
    fi
}
nojournal_case > "$CRAWL/out/z-nojournal" 2>&1

crawl_wait
CRAWL_RUNNING=()
# Every case's verdict, counted into the summary.
for f in $(ls "$CRAWL/out" | sort); do
    while IFS= read -r line; do
        case "$line" in
            PASS*) pass=$((pass + 1)); echo "      ${line#PASS  }" ;;
            FAIL*) fail=$((fail + 1)); echo "$line" ;;
        esac
    done <"$CRAWL/out/$f"
done
fi

echo "parity: $pass passed, $fail failed"
if [ "$fail" -gt 0 ]; then
    trap 'kill "${PIDS[@]}" 2>/dev/null; wait 2>/dev/null' EXIT
    echo "artifacts kept in $WORK"
    exit 1
fi
rm -rf "$WORK"
