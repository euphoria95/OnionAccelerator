# Development

OnionAccelerator was a Python program first. The Rust in this repository was ported from it part
by part, and each part was compared with the original until the two gave the same results. The
Python is on the branch [`python`](https://github.com/euphoria95/OnionAccelerator/tree/python);
below it is "the reference". Files on disk are the same in both, so either program goes on with
a download, a crawl, a farm or an index that the other began.

| Crate | What it is | In the reference |
|---|---|---|
| `crates/onion-accelerator` | the program: command line, download engine and modes, farm | `OnionAccelerator.py`, `oacore/` |
| `crates/rvtree` | `--mode tree`: remote archives, and the pooled transport under it | `remote_viewer/rvtree` |
| `crates/crawler` | `--mode crawl`, `--detect`, reading listings | `crawler/` |
| `crates/index` | `--mode index` | `index/` |
| `crates/eventstream` | `--stream` | `eventstream/` |
| `crates/pycompat` | Python's `urllib.parse`, `posixpath` and `repr`, tested on vectors made by CPython | |
| `crates/test-support` | local servers for the tests | |

`data/` holds what is compiled in: listing templates, rule packs, User-Agent strings.

## Tests

```
tests/make_fixtures.sh            # once: the archives the tests read; needs 7z, xz, python3
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

Every test server binds 127.0.0.1: nothing touches Tor or the network. `tests/stubtor.py` stands
in for tor.

## Comparison with the reference

```
git worktree add reference python          # or set OA_REFERENCE to a checkout of it
reference/remote_viewer/tests/make_fixtures.sh
pip install -e "reference[dev]"
parity/oa_parity.sh                        # and the others below
```

| Harness | Compares | Result, 2026-12-24 |
|---|---|---|
| `rvtree_parity.sh` | remote archives | 179 passed, 0 failed |
| `oa_parity.sh` | the program: command line, downloads, tree, stream, engine, farm, crawl | 178 passed, 0 failed |
| `listing_corpus.sh` | reading listings | 58 passed, 3 known, 0 failed |
| `fetch_parity.sh` | one page fetch against odd servers | 128 identical, 4 known, 0 failed; 7 with only the error's wording different |
| `crawl_report_parity.sh` | crawl reports and resume | 76 passed, 0 failed |
| `rules_parity.sh` | index rules, search, diff, export | no difference in 10,000 paths, 12,956 patterns, 904 requests; 32 patterns refused on purpose |
| `index_parity.sh` | `--mode index` | 54 steps, each by Python, by Rust and by turns on one file; 0 failed |

Use Python 3.14 for these: that is the version ported from, and an older one is itself
different: `re` has no `\z`, `\B` does not match an empty string, and aiohttp does not offer
zstd in `Accept-Encoding`.

## Field test

2026-12-24, on four pairs of AWS machines against our own onion services: the static x86_64 file
next to Python v2, both over the same tor instances and in turns. "Time" is the median of
Rust/Python over the pairs; below 1.00 Rust was faster.

| Test | Result | Time |
|---|---|---|
| Downloads with a lane stopped or slowed, the server restarted, or the program killed | 48 of 48 files right, 8 of them started by one program and finished by the other | |
| 1000 MiB downloads | 34 pairs, all right | 1.02 |
| 5000 MiB downloads | 8 pairs in turns, all right; 4 more at the same moment, all right | 1.14 in turns, 0.93 at the same moment |
| Listing zip, 7z, rar, tar and tar.xz | 20 pairs, all right | 0.97 |
| Extracting a member from each | 20 pairs, all right | 0.87 |
| Crawl, resume and download of a 318-file site | same listing; each program finishes the other's crawl | |
| Index: import, search, diff, export, fetch | same results | |
| Rootless farm of 34 real tor instances | start, health, kill, restart, removal right; nothing left behind | |
| Four hours of downloads, listings and extractions under `--farm run` | 49 of 49 rounds right, no retries, twice (before and after the fix below); the `--farm run` process held 15-22 MB | |

- **Found and fixed:** a copy of a small range that lost its race was dropped half read,
  and its connection with it: about 475 connections for a tar listing where Python opens 8. The
  archive rows are from after the fix. Nine tar listings side by side, against Python's time: 1.02
  before it, 0.97 after.
- **5000 MiB:** the 8 pairs in turns missed the target of at most 1.10, with pairs from 0.68 to
  1.59. Four rounds with both programs downloading at the same moment, on swapped tor instances,
  gave 0.85-0.94. No cause was found in the program; all 12 together have a median of 0.98 and a
  geometric mean of 1.03.
- Single runs over Tor vary by a third either way, sometimes more, so differences of a few percent mean nothing here.
- Neither program replaces a tor process that is frozen but alive; both report it as not healthy.

## Release tests

2026-12-24, the static files on AWS machines with each distribution's own tor, against our own
onion services.

| Test | Result |
|---|---|
| Every mode over a rootless farm, Debian 13 on ARM and Ubuntu 26.04 on x86_64 | 39 of 39 checks on each |
| Downloads, archives, crawl and index on Alpine, Arch, openSUSE Tumbleweed and Rocky 9 (containers, x86_64) | all right; archives, crawl and index with the build before the last two fixes |
| The same modes with the program held to 256 MB of memory, no swap | 24 of 24 |
| Root farm under systemd: Debian 12 and 13, Ubuntu 22.04, 24.04 (x86_64), 26.04 | right, and other tor instances untouched; twice, on 22.04 and 24.04, one port of four did not reach the test site, and all four did later |
| The same farm after a reboot, on those six machines | 4 of 4 instances back by themselves |
| 30 GB download through `kill -9`, a server outage, a 150 s network cut, a power cut and a full disk | right SHA-256; resumed each time; at most 216 MB of memory |
| Docker image on x86_64 and ARM | right |
| Listing a zip on an onion with a strict proof-of-work defence, both programs at once | 2 of 21 failed, against 5 of 21 for Python |
| Listing and extracting from a RAR over Tor, four pairs at once | all right; median time against Python 0.99 to list, 0.97 to extract |

Found and fixed: a lost wake-up in the vendored ureq that made a SOCKS connection time out under
load (29 of 179 stress runs before, 0 of 177 after), `tor-instance-create` not found in
`/usr/sbin`, a file left in `/run` by `--farm destroy`, a root-owned `logs/` after `sudo`, a
first request that was never retried, and an ARM image with the x86_64 file.

## One static file

```
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
./build-static.sh                 # dist/onion-accelerator-linux-{x86_64,aarch64}, SHA256SUMS
./build-static.sh test            # every Rust test, built the same way
docker build -t onionaccelerator .    # the rootless farm as a container, without Python
```

The file needs nothing where it runs: no libc, Python or data file. Templates, rule packs, help
and certificates are inside. Only `tor` comes from outside, for `--farm`, and `unrar` or `7z` for
compressed RAR members. It is about 13 MB, 11 MB for ARM.

The C parts (SQLite, liblzma, bzip2, ring) are compiled by `zig cc`, so one x86_64 machine builds
both. The static build uses mimalloc: with musl's own allocator an index import took half as long
again. With it, 3.5 s against 3.2 s for the ordinary build.

`parity/bare_machine.sh` runs every mode of that file in a container made from `scratch`, with
no network but its own loopback: 41 checks, on both processors (`bare_machine.sh aarch64` uses an
emulator). To compare the static file with the Python, set `OA_RS` to it.
`.github/workflows/ci.yml` does all of this on every push, ARM on an ARM machine.

## rvtree

Lists and extracts from very large remote archives (zip, tar, tar.xz, 7z, RAR4/RAR5)
over HTTP Range requests through Tor, without downloading them. Same command line,
output and exit codes as the Python `rvtree`: see [tree](modes/tree.md) for what it
does and why.

```
cargo build --release
target/release/rvtree list  http://example.onion/big.tar.xz
target/release/rvtree list  http://example.onion/big.7z -f json --endpoints 127.0.0.1:9050,127.0.0.1:9052
target/release/rvtree extract http://example.onion/big.zip docs/readme.txt -o readme.txt
target/release/rvtree probe http://example.onion/big.rar
```

The toolchain is pinned in `rust-toolchain.toml` (1.93). liblzma and bzip2 are compiled
in, so a C compiler is needed but no system libraries. Extracting a *compressed* RAR
member runs `unrar` or `7z`, as the Python does: on an archive that holds only regular files,
in a private directory, with a time limit and a limit on the size of what it writes.

Every size and count in an archive was written by whoever made it, so what believing one can
cost is bounded: see "limits" in `rvtree list --help`. Reaching a limit exits 3 and names the
flag that raises it.

### Tests

```
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The integration tests (`crates/rvtree/tests/`) run against the fixtures in
`tests/fixtures/` through Rust ports of the reference suite's range, gate,
TLS and SOCKS5 test servers. Every server binds 127.0.0.1: nothing touches Tor or the
network. RAR extraction tests skip themselves when neither `unrar` nor `7z` is on PATH.

One test does use the network, and it is opt-in. No URL is bundled:

```
RVTREE_NETWORK_URL=http://example.onion/archive.zip \
RVTREE_NETWORK_PROXY=socks5h://127.0.0.1:9150 \
    cargo test --test network -- --ignored
```

### Parity

```
parity/rvtree_parity.sh          # builds the release binary, then compares
RVTREE_RS=path/to/rvtree parity/rvtree_parity.sh
parity/rvtree_parity.sh list probe errors   # only those parts; they can run side by side
```

The harness runs the Python reference and the Rust binary over the same fixtures and
servers, the reference's own `rangeserver.py`, `gateserver.py` and `socks5server.py`,
and compares them case by case. Every case also asserts the reference's own exit code,
so a broken setup cannot pass by failing the same way on both sides.

| Cases | Compared | Result |
|---|---|---|
| `list`: 16 fixtures × tree / long / json / ndjson | stdout, exit code, stderr summary | 64 / 64 identical |
| `probe`: every archive, plus `--multirange` | stdout, exit code | identical |
| Refusals and errors: single block, 404, `--limit`, `--limit-blocks`, wrong `--archive-type`, `socks5://`, ignored ranges, proof-of-work gate with and without ranges or a spool | stdout, exit code, message | identical |
| `extract`: every file member of 9 archives, plus `--max-fetch` | output bytes, exit code | identical |
| Pooled through two SOCKS5 servers, 5 formats | stdout; requests within 10%; connections per endpoint within one | identical output; 2 connections per endpoint |
| Damaged archives: 96 copies of 8 fixtures with a few bytes changed, each listed and extracted from (`HOSTILE_ROUNDS`, `HOSTILE_SEED` for more or others) | output, exit code, no panic | identical |
| **Total** | | **179 passed, 0 failed** |

Byte and request counts match exactly with `--proxy none`, because the Rust port
replays Python's `tarfile` and `zipfile` read sequences rather than its own. Through
the pool they vary by a few requests between runs of *either* implementation, since races are
decided by timing: a small range is asked for on several circuits at once, and a larger one
that is heading for over three times what its peers needed gets a second copy on an idle
circuit. A count over the budget is therefore settled by the sum of five runs.

### Deliberate differences

- **Help text** is rendered by clap. Flags, defaults and modes are the same, but the
  prose and layout are not byte-identical.
- **A closed stdout** (`rvtree list ... | head`) ends with `rvtree: Broken pipe` and
  exit 1. The Python prints a `BrokenPipeError` traceback and exits 120.
- **`--ca-bundle` with the server's own self-signed certificate** works in both, but the
  Rust port has to allow it explicitly: WebPKI refuses a CA certificate presented as an
  end entity, and OpenSSL does not. The host name is still checked.
- **7z with a BCJ filter** is refused as an unsupported codec in both, to keep parity.
  liblzma has the filter, so supporting it is a small follow-up.
- **The first request of a pooled run is retried** on new circuits, three times like any
  other. The reference races three copies once and exits when all of them time out, which a
  defended or busy onion can cause. A 404, a failed gate or a certificate error is still final.

## onion-accelerator

The main program: `--mode multi`, `partial`, `speedtest`, `tree`, `crawl` and `index`,
`--detect`, `--external`, and the `--farm` manager. Same command line, log lines, files and exit codes as
`OnionAccelerator.py`; see the [README](../README.md) for what each mode does.

```
cargo build --release
target/release/onion-accelerator --mode multi --url http://example.onion/a.iso
target/release/onion-accelerator --mode tree --url http://example.onion/big.7z -- list -f json
sudo target/release/onion-accelerator --farm up --count 8 --farm-tune onion
target/release/onion-accelerator --full-help partial
```

`--mode tree` calls the rvtree crate in-process with a pooled transport over the
discovered endpoints, as the Python calls `rvtree.cli.main`, and with `--stream` it
publishes each archive member to the event stream as it is walked. `--list-profiles`
reads the templates through the crawler crate.

### Tests

`crates/onion-accelerator/tests/` ports `tests/test_cli.py`, `test_size_probe.py`,
`test_download_integrity.py`, `test_local_paths.py` and `test_farm_tune.py`, and adds
multi/partial/tree end to end through local SOCKS5 servers. The servers are in
`crates/test-support`, shared with rvtree's tests. The farm runs against a recording fake
host: no test calls systemctl, sudo or `tor-instance-create`; the one that runs `tor`
at all is `tor --verify-config` on a temp torrc, skipped if tor is not installed.

### Parity

```
parity/oa_parity.sh
parity/oa_parity.sh cli download          # only those parts: cli download tree stream engine farm crawl
```

The reference needs requests, tqdm and **PySocks** (requests' socks5h support) on
`PYTHONPATH`; the harness says so and stops if they are missing. The engine and farm parts
need pytest too. Parts share nothing, so they can run side by side. Without `--socks` the
download modes look for a farm, so the harness drives them in-process -- `parity/oa_driver.py` and
`examples/oa_driver.rs` take the same JSON spec -- with an explicit list of local SOCKS5
servers. Tree mode goes through the real CLI, with `--base-port` on a SOCKS pair the
harness starts. Nothing reaches a farm, a Tor client or the network.

| Cases | Compared | Result |
|---|---|---|
| Command line: usage errors, missing / empty `URLs.txt`, dead `--socks`, `--piece-size`, `--farm` with nothing to act on, `--full-help` whole and per topic, `--list-profiles` | exit code, the `error:` message, stdout (for `--full-help`, all but line breaks and the few changed sentences) | 72 / 72 |
| multi: flat, `--preserve-path`, collisions, error pages, 404-with-file, gzip / deflate bodies, a truncated body, a dead proxy first | every file written (path, sha256, mode), custody records included, and the log | 5 / 5 |
| partial: two files, sequential fallback, ranges ignored, an error page | files, the log | 4 / 4 |
| speedtest, with a dead proxy and a 404 | the log | 1 / 1 |
| Size ladder: HEAD 405, Range 501, ranges ignored, redirect, Content-Disposition, 404, gzip, unreachable | size, reachability, source, error | 1 / 1 (9 URLs) |
| `--mode tree` over a discovered SOCKS pair: 6 archives × tree / json, and connection flags after `--` | stdout, the program's lines on stderr, exit code | 13 / 13 |
| `--stream --stream-wait`: tree on 4 archives, multi, partial; a consumer attached to `/events` on each side | every event, in order, and the exit code | 6 / 6 |
| Engine: the reference's 37 tests, and 7 on handing a transfer over | the tests' own assertions | 3 / 3 runs |
| Rootless farm, a stand-in for tor: up, already up, retune by restart and by reload, status, down, destroy, a directory that is not ours, a tor stuck at 40%, `run` with an instance killed, a farm started by one program and run by the other | the log, exit codes, torrc bytes, pids, what is left behind | 7 / 7 |
| Rootless farm: the reference's 39 tests | the tests' own assertions | 1 / 1 run |
| Crawl: whole job directories, one worker (exact) and many (as sets); refusals, `--detect`, `--stream`, `--download`, kill -9 and resume by either program, a damaged journal, Ctrl-C, `--time-budget` | every file of the job, the log, stdout, exit code, the requests the site saw | 62 / 62 |
| Crawl: 36 of the reference's own tests in three files; those that reach into Python objects are left out, with the reasons in the script | the tests' own assertions | 3 / 3 files |
| **Total** | | **178 passed, 0 failed** |

Logs are compared after taking out what cannot be equal: the job id, which proxy or lane a
worker happened to draw, the clock, measured speeds, and the wording of transport errors (PySocks
and urllib3's versus ureq's). The program's own messages -- an error page refused, a bad
status -- are kept and must match. Concurrent modes' log lines are compared as sorted
sets. rvtree's `bytes_fetched` / `requests` move with hedging on both sides and are
printed side by side rather than required equal. The stream cases (`parity/oa_stream.py`)
take out timestamps, uptimes and the job id, and the hello line's cursor: under
`--stream-wait` the run publishes `run.start` the moment a consumer subscribes, so whether
the hello counts it is a race on both sides.

A lane that now and then read an end of file where a response should begin, about once in a
thousand runs under load, was ureq losing the signal of its connecting thread: the request then
went out only after the whole connect timeout, 20 s, when the proxy had given the connection up.
Fixed in `vendor/ureq`. With the machine overloaded it had spoilt 29 of 179 runs.

### The download engine

`src/engine.rs` is `oacore/engine.py`: pieces on isolated circuits, a journal beside the
file, and work stealing between lanes. `.oa-part`, `.oa-state` and `.oa.json` are the same
bytes the Python writes, so either program finishes a transfer the other began.

The reference's own `tests/test_download_engine.py` is run against it, unchanged.
`parity/engine_shim` puts a stand-in where `oacore.engine` is, and the stand-in drives
`examples/engine_driver` in JSON lines; `parity/test_engine_interop.py` adds the hand-over in
both directions and compares journals, records and events. The 2 GiB memory test is part of
it and needs that much room in the temporary directory.

### The rootless farm

`src/farm_process.rs` is `oacore/farm_process.py` and `src/torcontrol.rs` is
`oacore/torcontrol.py`: plain `tor -f` children under the user's state directory, health read
from tor's control socket. Files and markers are the same, so either program manages a farm
the other started. The guards are the reference's: `oaNN` names only, real directories with
our marker only, and no signal to a pid whose command line is not our own torrc's.

No test starts a real tor. `parity/engine_shim` swaps the farm in for the reference's tests as
it does the engine, through `examples/farm_driver`.

### Deliberate differences

- **`--farm up` refuses an instance directory that is a link**, and ports past 65535, with an
  error; the reference writes through the one and ends in a traceback on the other.
- **`--farm run` leaves an instance alone while its process is still starting.** The reference
  goes by the pidfile only, and would start a second copy of a tor slow to write it.
- **The command line is parsed by a port of argparse's `parse_known_args`**, not by clap:
  unique prefixes (`--mod tree`), the "ambiguous option ... could match" list, leftovers
  passed to rvtree, and argparse's error wording are what a user sees, and the harness
  checks them. `--help` is rendered from the same option table but is not byte-identical
  to argparse's. `--full-help` differs in the program's name and in what was said of Python packages.
- **The User-Agent list is built in.** Without a `UserAgents.tsv` in the working directory the
  reference warns and falls back to two strings; the port uses `data/UserAgents.tsv`.
- **`--farm` finds `tor-instance-create` in `/usr/sbin`** when an ordinary user's `PATH` lacks
  it, as on Debian. The reference says the `tor` package is missing.
- **`--farm destroy` on systemd also removes `/run/tor-instances/oaNN.defaults`**, which the
  `tor@` unit writes and the reference leaves until the next boot.
- **A `logs/` made through `sudo` belongs to the user who ran it.** The reference leaves it to
  root, and the next run as that user in the same directory cannot start.
- **Progress meters** are a single stderr line, not tqdm's, and are drawn only on a
  terminal.
- **Ctrl-C** exits 130. The reference's behaviour depends on which thread takes the
  interrupt.
- **An internal failure** (a farm command that exits non-zero, a refused non-farm
  instance name) is a logged error and exit 1, not a traceback.

## eventstream

`--stream [HOST:PORT]` serves a run's findings as they happen: `GET /events` is an
endless NDJSON body (or SSE, for `Accept: text/event-stream`), filtered on the server by
`since=`, `kinds=`, `match=` and `shape=`, with `/status`, `/schema` and `/health` beside
it. Same wire format, endpoints, error bodies and opsec as `eventstream/`: loopback by
default, a non-loopback bind refused without `--stream-token`, the token compared in
constant time, and a Host check against DNS rebinding.

```
target/release/onion-accelerator --mode tree --url http://example.onion/big.7z --stream -- list &
curl -sN 'http://127.0.0.1:8787/events?kinds=tree.entry&shape=line'
```

The bus implements `rvtree::Sink`, so tree mode publishes through the hook rvtree
already had. The server is one thread per connection on a std listener -- the footprint
of the reference's `ThreadingHTTPServer` -- with chunked bodies flushed per line and a
terminating chunk when the run ends, so `curl` exits 0 on a finished run.

`crates/eventstream/tests/` ports `tests/test_stream_bus.py` and
`test_stream_server.py` (73 tests, over real sockets).

## crawler: the listing layer

`crates/crawler` holds the half of the crawler that decides what a fetched page means:
the template registry, profile validation, the five strategies (`anchors`, `rows`,
`json`, `xml`, `manifest`), navigation over the four addressing schemes (`href`, `query`,
`encoded`, `api`), per-host profile selection, and `--detect`'s ranking and report, with
`urlnorm` and `indexparse` beside them.

`build.rs` compiles in the templates of `data/templates/`.
Template errors use the reference's wording, since a template author reads them.

`crates/crawler/tests/` ports `test_indexparse.py`, `test_profiles.py`,
`test_detect.py`, `test_navigate.py` (all but its two frontier cases) and
`test_manifest.py`, against the pages in `tests/listings/`.

### Parity

```
parity/listing_corpus.sh
LISTING_DRIVER=path/to/listing_driver parity/listing_corpus.sh
```

Every page in `tests/listings/` and in `parity/listing_corpus/` (deliberately
broken markup: unclosed tags, nested anchors, scripts inside links, a bare table, XHTML
with `<base>`, odd JSON rows, a namespace-less PROPFIND, a decorated tree dump) is read
at two URLs, and the HTML ones once more with no content type. For each, both sides
report the profile ranking, the profile a fresh engine picks, what **every one of the 26
profiles** reads out of the page (entries, URLs, sizes, dates, next requests, request
identities), the structural `parse_index` reading, and the `--detect` report.

| Cases | Result |
|---|---|
| 25 pages, 61 cases (page × URL × content type), each read by all 26 profiles | 58 identical, 3 known differences, 0 failed |

### Deliberate differences

- **HTML is parsed by html5ever** (through `scraper`), not libxml2. html5ever builds the
  tree a browser builds; lxml does not always. On every fixture and every corpus page the
  two read the same, with one exception: a `<table>` with rows directly inside it gets a
  `<tbody>` from html5ever, as in a browser, and none from lxml. A selector that names
  `tbody` (Tiny File Manager's `table#main-table tbody tr`) therefore finds rows in such a
  table in Rust and none in Python. On a real Tiny File Manager page, which has its
  `<tbody>`, both read the same. The corpus records this case as known rather than
  failed.
- **Parsing runs with scripting off**, so a `<noscript>` block is markup, as lxml reads it.

## crawler: the engine

The other half of `crates/crawler`: the frontier, the circuit pool, the fetcher, the report
and `--resume`, on threads instead of asyncio. A job directory has the same files with the
same lines, so either program resumes a crawl the other began.

```
parity/oa_parity.sh crawl          # about two minutes
parity/fetch_parity.sh
parity/crawl_report_parity.sh
```

### Deliberate differences

- **A damaged journal is resumed.** The reference stops on a line that is not UTF-8 or not an
  object, such as one a full disk cut inside a character.
- **A disk write that fails** is logged, that job is a final failure, and the crawl goes on and
  still writes `stats.json`. `--resume` without a journal is an error, not a traceback.
- **A negative `--max-depth`** is a usage error. The reference rejects every seed.
- **A `--include`/`--exclude` pattern that backtracks past the engine's limit** keeps the
  directory out, with a warning, where Python would go on for hours.
- **Fetching:** a few stray bytes after compressed data do not cost the page; a pooled connection
  the server closed is replaced before use, for a POST too; old charsets a browser does not know
  (cp437, cp850, EBCDIC) are read as UTF-8, and cp932, cp949 and gb2312 as their near relatives.
- **A transport error's wording** after the class name is ureq's, and saved header names are lower case.

## index

`crates/index` is `--mode index`: a SQLite file of what crawls and archive walks found, scored by
rules, searched, compared and exported. Same schema, so either program goes on with a file the
other wrote. Rule patterns are Python's `re` dialect, parsed as Python parses it and translated.

```
parity/rules_parity.sh
parity/index_parity.sh
cargo test --release -p index --test scale -- --ignored --nocapture    # a million entries
```

A path is tried on all rules at once by a pass that may let too many through and never too few,
and only those go to the exact engine. 50,000 entries take 3.1 s; the reference takes 9.3.

Not compared with the reference: `live`, and `fetch` without `--dry-run`. They have tests of
their own.

### Deliberate differences

- **A size of 2^63 or more is unknown.** In the reference one such record stops the ingest.
- **Refused in a rule:** `\N{name}`, surrogate escapes, group names that are not ASCII, repeat counts
  too large to build, and a conditional on a group set later inside a repeat. A pattern that
  backtracks past the engine's limit is no hit, with a warning.
- **Skipped:** records with NaN or Infinity, nested deeper than 128, or with a lone surrogate escape.
- **A database or file error** is one line and exit 1, not a traceback.

## Vendored crates

### ureq

`vendor/ureq` is ureq 2.12.1 with four changes. The first: upstream returns every finished connection to
its pool under a key with no proxy, but looks connections up by the proxy, so through a
proxy nothing is ever reused. Over Tor every range request would then pay for a new
SOCKS connection and circuit stream. The second: every wait on a server ends at the request's
deadline or the read timeout, whichever comes first; upstream waits for ever on a server that
falls silent on a reused connection. The third: header values that are not ASCII can be read.
The fourth: a SOCKS proxy that answers at once is not waited for until the connect timeout.
`vendor/ureq/PATCHED.md` describes them. For the first,
`tests/pooled.rs` and `tests/transport.rs` both fail without it. The copy is wired in
through `[patch.crates-io]`; remove both once an upstream 2.x release has the fix.

### socks

`vendor/socks` is socks 0.3.4, ureq's SOCKS client, with one change: a reply code it has
no name for is reported as `0xNN: Unknown error` (PySocks' wording) instead of a bare
`unknown error`. Tor's ExtendedErrors replies, 0xF0-0xF7, say why an onion failed --
descriptor gone, introduction failed -- and without the code the log cannot say so.
`vendor/socks/PATCHED.md` describes it; `tests/downloads.rs` `a_tor_onion_refusal_is_named`
fails without it.
