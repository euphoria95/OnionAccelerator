#!/usr/bin/env bash
# Every mode of the static file, on a machine that has nothing else: a container made from
# `scratch` holding that one file, with no network but its own loopback. The test servers run in
# a second container that shares that loopback. Nothing here can reach this host's tor or farm.
#
#   ./build-static.sh && parity/bare_machine.sh           this machine's processor
#   parity/bare_machine.sh aarch64      the other one, in an emulator (qemu-user, in a
#                                            container of its own)
#
# Needs docker, and the archives of remote_viewer/tests/make_fixtures.sh.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
ARCH=${1:-$(uname -m)}
FILE=$ROOT/dist/onion-accelerator-linux-$ARCH
[ -x "$FILE" ] || { echo "bare_machine: no $FILE; run ./build-static.sh"; exit 2; }
[ -s "$REF/remote_viewer/tests/fixtures/test.zip" ] ||
    { echo "bare_machine: no archives; run remote_viewer/tests/make_fixtures.sh"; exit 2; }

WORK=$(mktemp -d)
SERVERS=oa-bare-$$
IMAGE=oa-bare-machine:$ARCH
trap 'docker rm -f "$SERVERS" >/dev/null 2>&1; [ -n "${OA_KEEP:-}" ] && echo "kept $WORK" || rm -rf "$WORK"' EXIT

mkdir "$WORK/image" "$WORK/run" "$WORK/addr"
cp "$FILE" "$WORK/image/oa"
if [ "$ARCH" = "$(uname -m)" ]; then
    printf 'FROM scratch\nCOPY oa /oa\nENTRYPOINT ["/oa"]\n'
else
    printf 'FROM debian:trixie-slim\n'
    printf 'RUN apt-get update && apt-get install -y --no-install-recommends qemu-user && rm -rf /var/lib/apt/lists/*\n'
    printf 'COPY oa /oa\nENTRYPOINT ["qemu-%s", "/oa"]\n' "$ARCH"
fi >"$WORK/image/Dockerfile"
docker build -q -t "$IMAGE" "$WORK/image" >/dev/null || exit 1

AS=(--user "$(id -u):$(id -g)")
docker run -d --name "$SERVERS" --network none "${AS[@]}" -e PYTHONDONTWRITEBYTECODE=1 \
    -v "$REF:/repo:ro" -v "$HERE:/parity:ro" -e OA_REFERENCE=/repo -v "$WORK/addr:/addr" python:3.13-slim sh -c '
    s=/parity/oa_servers.py
    python3 $s files /repo/remote_viewer/tests/fixtures /addr/files &
    python3 $s socks_pair 5000 /addr/socks &
    python3 $s crawl tree /addr/site /addr/requests 0 &
    wait' >/dev/null || exit 1
for a in files socks site; do
    for _ in $(seq 100); do [ -s "$WORK/addr/$a" ] && break; sleep 0.1; done
    [ -s "$WORK/addr/$a" ] || { echo "bare_machine: $a did not start"; docker logs "$SERVERS"; exit 1; }
done
FILES=$(cat "$WORK/addr/files"); SITE=$(cat "$WORK/addr/site")
# 5000 and 5001 of the containers' own loopback, not of this host's: where speedtest looks.
TOR=(--base-port 5000 --count 2)
SOCKS=(--socks "127.0.0.1:5000,127.0.0.1:5001")

pass=0; fail=0
bad() { fail=$((fail + 1)); echo "FAIL  $*"; tail -n 5 "$WORK/err" "$WORK/out" | sed 's/^/      /'; }
# oa CODE LABEL ARGS...: the program must exit CODE.
oa() {
    local want=$1 label=$2 code; shift 2
    timeout 120 docker run --rm --read-only --network "container:$SERVERS" "${AS[@]}" \
        -v "$WORK/run:/run/oa" -w /run/oa "$IMAGE" "$@" >"$WORK/out" 2>"$WORK/err"
    code=$?
    if [ "$code" = "$want" ]; then pass=$((pass + 1)); else bad "$label: exit $code, expected $want"; fi
}
# holds LABEL COMMAND...: the command must succeed.
holds() { local label=$1; shift; if "$@"; then pass=$((pass + 1)); else bad "$label"; fi; }
said() { grep -qE -- "$1" "$WORK/out" "$WORK/err"; }
same_as_fixture() { cmp -s "$(find "$WORK/run/downloads" "$WORK/run/partials" -name "$1" 2>/dev/null | head -1)" "$REF/remote_viewer/tests/fixtures/$1"; }

oa 0 "full help" --full-help
oa 0 "templates" --list-profiles
holds "templates are inside" said "template\(s\)"

oa 0 "multi" --mode multi "${TOR[@]}" --url "$FILES/test.zip" --url "$FILES/test.7z"
holds "multi: test.zip is right" same_as_fixture test.zip
holds "multi: test.7z is right" same_as_fixture test.7z
oa 0 "partial" --mode partial --piece-size 65536 "${TOR[@]}" --url "$FILES/test.tar"
holds "partial: test.tar is right" same_as_fixture test.tar
oa 0 "speedtest" --mode speedtest --url "$FILES/test.zip"
holds "speedtest: a proxy was measured" said "MB/s|KB/s"
holds "speedtest: the file is available" said "✅ http.*size=[1-9]"

for f in test.zip test.7z test.tar test.multiblock.tar.xz test.rar4.rar test.rar5.rar; do
    oa 0 "tree $f" --mode tree "${TOR[@]}" --url "$FILES/$f" -- list -f ndjson
    holds "tree $f: members" said '"kind": ?"file"'
done
member=$(python3 -c 'import sys, zipfile
print(next(i.filename for i in zipfile.ZipFile(sys.argv[1]).infolist() if i.file_size and i.filename.isascii()))' \
    "$REF/remote_viewer/tests/fixtures/test.zip")
oa 0 "tree extract" --mode tree "${TOR[@]}" --url "$FILES/test.zip" -- extract "$member" -o member.bin
holds "tree extract: the bytes" python3 -c 'import sys, zipfile
sys.exit(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]) != open(sys.argv[3], "rb").read())' \
    "$REF/remote_viewer/tests/fixtures/test.zip" "$member" "$WORK/run/member.bin"

oa 0 "detect" --mode crawl --detect "${SOCKS[@]}" --url "$SITE/"
oa 0 "crawl" --mode crawl "${SOCKS[@]}" --url "$SITE/" --max-pages 4 --workers 1
job=$(ls "$WORK/run/crawls" | head -1)
oa 0 "crawl --resume --download" --mode crawl "${SOCKS[@]}" --url "$SITE/" --resume "crawls/$job" --download
later=$(ls "$WORK/run/crawls" | grep -vx "$job")
holds "resume read what was left, and nothing twice" python3 -c 'import json, sys
first, second = ({json.loads(line)["url"] for line in open(f"{d}/dirs.jsonl")} for d in sys.argv[1:])
sys.exit(not (first and second and not first & second))' \
    "$WORK/run/crawls/$job" "$WORK/run/crawls/$later"
holds "crawl downloaded" test -n "$(find "$WORK/run/crawls" "$WORK/run/downloads" -name "*.oa.json" -newer "$WORK/run/member.bin")"

IX=(--mode index --index /run/oa/ix/index.db "${SOCKS[@]}")
mkdir "$WORK/run/ix"
for j in "$WORK"/run/crawls/*; do oa 0 "index ingest" "${IX[@]}" ingest "crawls/$(basename "$j")"; done
oa 0 "index runs" "${IX[@]}" runs
oa 0 "index rescore: the rules are inside" "${IX[@]}" rescore
oa 0 "index hits" "${IX[@]}" hits --min-score 1
oa 0 "index export" "${IX[@]}" export --format csv --min-score 1
oa 0 "index fetch" "${IX[@]}" fetch --min-score 1 --limit 2 --again

oa 0 "farm status" --farm status --farm-backend process
oa 1 "farm up without tor" --farm up --farm-backend process --count 1 --base-port 5900
holds "farm up says tor is missing" said "tor"
holds "nothing crashed" bash -c '! grep -rqi "panicked" "$1"/run/logs' - "$WORK"

echo "bare machine, $ARCH: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
