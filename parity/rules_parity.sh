#!/usr/bin/env bash
# Differential parity for index/rules.py: the reference (index/rules.py, run by
# rules_driver.py) against the Rust port (crates/index/examples/rules_driver.rs).
#
#   parity/rules_parity.sh             build the debug examples, run every section
#   RULES_DRIVER=... INDEX_DRIVER=... parity/rules_parity.sh   use built drivers
#   parity/rules_parity.sh paths       only those sections (paths patterns db)
#
# Sections share nothing and run side by side; each prints its own result block:
#   paths     10,000 generated paths (pack examples, mutations, unicode, very long) scored
#             with the shipped packs and a scope file; every hit is compared
#   patterns  about 13,000 generated and handwritten Python regexes (four seeds); each is
#             compiled, its backtracking verdict taken and its match spans compared
#   db        two databases built by the Python ingester (index/ingest.py) from generated
#             crawls and a tree walk; about 450 searches, top-hit lists, diffs and exports
#             are answered by index/ and by the Rust crate on each, and every answer is
#             compared, export bytes included
#
# Deliberate differences are counted, not hidden: a pattern the port refuses on purpose
# (see DELIBERATE in rules_driver.py) is reported as "refused on purpose". Exits 0 when
# no section differs. The reference runs with -I, and touches nothing outside WORK.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
# The Python program it is compared with: branch `python`, in a checkout of its own.
export OA_REFERENCE=${OA_REFERENCE:-$ROOT/reference}
REF=$OA_REFERENCE
[ -f "$REF/OnionAccelerator.py" ] || { echo "no reference: git worktree add reference python (or set OA_REFERENCE)" >&2; exit 2; }
DRIVER_PY="$HERE/rules_driver.py"
PARTS=" ${*:-paths patterns db} "
want() { [[ "$PARTS" == *" $1 "* ]]; }

if [ -z "${RULES_DRIVER:-}" ] || [ -z "${INDEX_DRIVER:-}" ]; then
    (cd "$ROOT" && cargo build -p index --examples --quiet) || exit 1
    RULES_DRIVER="$ROOT/target/debug/examples/rules_driver"
    INDEX_DRIVER="$ROOT/target/debug/examples/index_driver"
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
# Nothing here reads the user's index or a farm, and no test touches Tor or the network.
export ONIONACCELERATOR_INDEX="$WORK/index.db" ONIONACCELERATOR_FARM_DIR="$WORK/no-farm" \
       ONIONACCELERATOR_TOR=/nonexistent/tor PYTHONDONTWRITEBYTECODE=1
PY() { python3 -I "$DRIVER_PY" "$@"; }
PY_DB() { python3 -I "$HERE/index_driver.py" "$@"; }

# A scope file that exercises the operator's terms, literal and regex.
cat > "$WORK/scope.toml" <<'SCOPE'
[scope]
organisations = ["Example Corp", "Acme (UK) Ltd.", "a.b*c", "tab\there", "é#& ~x", "İstanbul", "ſtraße"]
domains = ["example.test", "CORP.test"]
suppliers = ["Widget Supply Ltd", "k"]
regexes = ['(?i)\bPO-\d{6}\b', '(?m)^x$', '\d+\.\d+', '(?a)\w+', '[\s\S]{3}', '(?<=/)v\d$']

[scope.scores]
organisations = 75
suppliers = 45

[[rule]]
id = "mine"
score = 66
regex = "(?i)secret\\s+plan"
reason = "the plan"
positive = ["x"]
on = "name"
SCOPE

section_paths() {
    PY gen-paths "$WORK/paths.json" 5 || return 1
    PY paths "$WORK/paths.json" "$WORK/scope.toml" > "$WORK/paths.py.json" || return 1
    "$RULES_DRIVER" paths "$WORK/paths.json" "$WORK/scope.toml" > "$WORK/paths.rs.json" || return 1
    PY compare paths "$WORK/paths.py.json" "$WORK/paths.rs.json"
}

section_patterns() {
    local rc=0 seed
    for seed in 7 11 12 13; do
        PY gen-patterns "$WORK/pat$seed.json" "$seed" || return 1
        PY patterns "$WORK/pat$seed.json" > "$WORK/pat$seed.py.json" || return 1
        "$RULES_DRIVER" patterns "$WORK/pat$seed.json" > "$WORK/pat$seed.rs.json" || return 1
        echo "seed $seed:"
        PY compare patterns "$WORK/pat$seed.py.json" "$WORK/pat$seed.rs.json" || rc=1
    done
    return $rc
}

section_db() {
    local seed dir rc=0
    for seed in 7 8; do
        dir="$WORK/db$seed"
        mkdir -p "$dir/work" "$dir/py" "$dir/rs"
        PY_DB build "$dir/work/index.db" "$dir/work" "$seed" || return 1
        PY_DB requests "$dir/work/index.db" "$dir/requests.json" "$seed" || return 1
        (cd "$dir/py" && PY_DB run "$dir/work/index.db" "$dir/requests.json") \
            > "$dir/py.json" || return 1
        (cd "$dir/rs" && "$INDEX_DRIVER" "$dir/work/index.db" "$dir/requests.json") \
            > "$dir/rs.json" || return 1
        echo "seed $seed:"
        PY compare db "$dir/py.json" "$dir/rs.json" || rc=1
    done
    return $rc
}

RUNNING=()
for part in paths patterns db; do
    want "$part" || continue
    ( "section_$part" > "$WORK/$part.log" 2>&1; echo $? > "$WORK/$part.rc" ) &
    RUNNING+=("$part")
done
wait

fail=0
for part in "${RUNNING[@]}"; do
    rc=$(cat "$WORK/$part.rc" 2>/dev/null || echo 1)
    echo "== $part: $([ "$rc" = 0 ] && echo PASS || echo FAIL)"
    cat "$WORK/$part.log"
    [ "$rc" = 0 ] || fail=1
done
echo "rules_parity: $([ $fail = 0 ] && echo "every section matches" || echo "DIFFERENCES FOUND")"
exit $fail
