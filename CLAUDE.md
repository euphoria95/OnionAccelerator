# OnionAccelerator

Rust program for discovering and downloading files over pools of Tor SOCKS5 circuits. Used for
defensive threat-intelligence work on leak sites. It was ported from Python; that version is on
the branch `python` and is the reference the port is compared with. docs/development.md has
the crates, the tests and the deliberate differences.

## Layout
- crates/onion-accelerator/  command line, download engine and modes, farm, --full-help
- crates/rvtree/             remote archive list/extract over HTTP Range; pooled transport
- crates/crawler/            open-directory crawler, listing parsers
- crates/index/              persistent SQLite index: ingest, rule packs, diff, fetch, export
- crates/eventstream/        live NDJSON stream
- data/                      compiled in: listing templates, rule packs, User-Agents
- tests/                     shared test material; parity/ comparison with the Python version
- vendor/                    patched ureq and socks, see their PATCHED.md
- docs/                      one page per mode

## Commands
- tests/make_fixtures.sh                    # once; needs 7z, xz, python3
- cargo test --workspace
- cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings
- parity/oa_parity.sh [cli download tree stream engine farm crawl]   # needs reference/, see docs/development.md
- ./build-static.sh                         # the released files; needs zig
- Tests that need the network are `#[ignore]`d. Never run them unless asked.

## Hard rules
- Never contact a real onion service, leak site or external proxy list.
  Use the local servers in crates/test-support and parity/.
- Never write a real onion address, organisation name or hostname into code,
  fixtures, logs, commit messages or PR text. Use synthetic names.
- URLs.txt, *.jsonl, rv.log, crawls/, downloads/, partials/ are local evidence.
  Do not open them, quote them or commit them.
- Do not run --farm (system changes) or --external (third-party proxies).
- TLS verification is off by default on purpose: an onion address authenticates
  the peer. Do not change that default.

## Invariants
- Rule packs and tests use synthetic names only (*.test hosts, "Example Corp").
- No test may write the real index: set ONIONACCELERATOR_INDEX to a temp path.
- A stream event's `data` is byte-identical to the record written to disk.
- Files on disk (.oa-part, .oa-state, .oa.json, crawls/, the index, the farm directory) stay
  readable by both programs unless a change says otherwise in CHANGELOG.md.
- The farm touches only instances named oaNN, and the process backend only ones it made itself
  (marker files, real directories inside its state directory, a pid whose command line is its
  own tor). No test may reach the real state directory or a real tor: set
  ONIONACCELERATOR_FARM_DIR, and ONIONACCELERATOR_TOR to tests/stubtor.py.
- A hostile URL or archive member name can never write outside the output directory.
- Numbers read from an archive are claims: check them against a limit before allocating.
- A flag change updates the mode's page under docs/ and --full-help in the same commit.

## Style
- Comments explain why. Keep them when moving code.
- No new dependency without asking.

## Workflow
- Plan first and wait for approval. Write the failing test first.
- Small commits. Finish with tests, clippy and the comparisons green, and a PR description:
  changed, skipped, why.
