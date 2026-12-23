"""The long-form reference printed by ``OnionAccelerator.py --full-help [MODE]``.

Plain ``--help`` is argparse's: one flat ``options:`` block that never says which of the
twenty-odd flags belong to which mode, and reflows every carefully written sentence into
the same paragraph. This module is the other half — per mode, what it does, which flags
actually reach it, what their defaults are and why, and what it costs to get them wrong.

It is deliberately import-free: ``--full-help`` must work on a machine with neither
aiohttp nor the vendored rvtree installed, which is exactly the machine whose user is
reading it. Nothing here imports from OnionAccelerator either, so the drift tests in
tests/test_cli.py can compare the two without a cycle.

The structure mirrors remote_viewer/rvtree/cli.py, which had this idea first: MODES and
EXIT_CODES are exported constants so the tests assert against a source of truth rather
than against a string somebody typed twice.
"""

from __future__ import annotations

import textwrap

# Everything is rendered to this width. Not the terminal's: this is a reference meant to
# be paged and pasted, and prose that reflows to 210 columns on a wide terminal is prose
# nobody finishes a line of.
WIDTH = 96

# mode -> one-line summary. The source of truth for --mode's own help and for the tests
# that check every mode has a section.
MODES = {
    "multi": "download many URLs at once, in resumable pieces, over every circuit",
    "partial": "download one URL at a time, every circuit working on it, resumable",
    "speedtest": "measure every proxy and check the URLs are reachable",
    "tree": "list or extract members of a huge remote archive without downloading it",
    "crawl": "walk an open directory recursively and write a manifest of every file",
    "index": "keep every listing in one searchable, scored index; diff it; fetch the hits",
}

EXIT_CODES = (
    (0, "Success. For crawl, at least one directory was listed."),
    (1, "Failure: no usable proxies, no URLs.txt and no --url, an unimportable\n"
        "optional package (aiohttp for crawl, rvtree for tree), a bad\n"
        "--include/--exclude regex, a crawl that listed no directory at all, or a\n"
        "multi/partial run that left a file incomplete (it stays resumable)."),
    (2, "Usage error from argparse: an unknown flag, a bad --mode/--farm\n"
        "combination, or a --url with no scheme."),
)


# --------------------------------------------------------------------------- content

_URL_FLAG = (
    "--url URL",
    "A target URL, given on the command line instead of read from URLs.txt. "
    "Repeat it for several. When --url is given at least once it replaces the "
    "file entirely -- URLs.txt is not read and need not exist.",
)

_STREAM_FLAGS = [
    ("--stream [HOST:PORT]",
     "Serve what this run finds, as it finds it, as newline-delimited JSON over HTTP, "
     "for an external script to grep or index. The runs this program is for take hours; "
     "this is what makes their findings searchable during the run rather than after it. "
     "Default bind 127.0.0.1:8787. A bare port works, and port 0 picks a free one and "
     "logs which. Attach with \"curl -sN 'http://127.0.0.1:8787/events'\". "
     "Also serves /status, /schema and /health."),
    ("/events parameters",
     "since=SEQ replays what you missed and then follows. kinds=A,B narrows by kind, "
     "and a family prefix works: 'crawl' takes every crawl.* kind. match=REGEX filters "
     "server-side, against the whole line. shape=ndjson|line, where line emits only the "
     "URL or path, for piping. heartbeat=SECONDS. Every line carries seq, ts, run, mode, "
     "kind and data -- and data is byte-for-byte the record the run writes to disk, so "
     "an index built from the stream cannot disagree with the evidence in the crawl "
     "directory."),
    ("--stream-token TOKEN",
     "Require this bearer token, sent as 'Authorization: Bearer TOKEN' or ?token=. "
     "Mandatory for any bind that is not loopback: the stream carries the target's URLs "
     "and file names, and binding it to an interface without one is refused rather than "
     "warned about. Prefer a loopback bind and an SSH tunnel."),
    ("--stream-buffer N",
     "How many events are kept for replay (default 10000). A consumer that attaches "
     "late, or reconnects after a dropped socket, asks for what it missed with "
     "?since=SEQ; anything older than the buffer is reported as a gap rather than "
     "silently skipped."),
    ("--stream-bodies",
     "Also publish the text of each fetched page, truncated to --stream-body-bytes "
     "(default 65536), for a hunt that has to match inside a listing rather than in its "
     "file names. Crawl mode only, and never written to disk."),
    ("--stream-wait",
     "Hold the run until a consumer has attached to /events, so the keyword index sees "
     "the first finding rather than the first one after it woke up."),
]

_PROXY_FLAGS = [
    ("--external",
     "Fetch ip:port SOCKS5 proxies from the public list instead of using local Tor. "
     "The list is re-fetched every run and never written to disk, capped at 100, and "
     "connectivity-checked before any work starts. It routes your traffic through "
     "untrusted third parties, which is weaker than a local Tor setup, and the script "
     "says so every time."),
    ("--test-url URL",
     "The URL used to verify --external proxy liveness, overriding the PROXY_TEST_URL "
     "constant. Point it at an endpoint you control. With neither set, a random one of "
     "your real targets is used and is thereby revealed to every candidate proxy, "
     "including the ones that fail and are discarded. Only read when --external is on."),
]

_RETRY_FLAG = (
    "--retries N",
    "Attempts per piece before giving up on the file (default 3). Each retry goes to a "
    "different endpoint and a new circuit, so a dead one costs one attempt, not the "
    "file. A piece that runs out stops that file but deletes nothing: the pieces already "
    "in flight get ten seconds to finish, and rerunning the same command resumes.",
)

_PIECE_FLAGS = [
    ("--piece-size SIZE",
     "How big one piece is (default 4M; bytes, or 512K, 4M, 64M; between 64K and 256M). "
     "Lanes pull pieces from a shared queue, so a fast circuit simply does more of "
     "them. Each lane holds one whole piece in memory while it fetches it, so memory is "
     "lanes x piece size, never the file size. Smaller pieces rebalance faster and lose "
     "less to a failure; larger ones mean fewer requests."),
    ("--fresh",
     "Discard any partial download -- the <name>.oa-state journal and <name>.oa-part "
     "file beside the target -- and start every file over. Without it, rerunning the "
     "same command resumes, and a journal that no longer fits the file (a different "
     "size, piece size or ETag) is discarded on its own."),
]

_LANE_FLAGS = [
    ("--socks LIST",
     "Comma-separated host:port SOCKS5 endpoints, e.g. '127.0.0.1:9050,127.0.0.1:9052'. "
     "Overrides farm discovery and --external, and is how you point a transfer at Tor "
     "daemons this script does not manage."),
    ("--circuits-per-endpoint N",
     "Lanes per SOCKS endpoint (default 2). Each lane has its own SOCKS credential, so "
     "its own Tor circuit, and its own User-Agent for as long as it lives."),
]

_DOWNLOAD_STREAM_FLAG = (
    "--stream [HOST:PORT]",
    "Publish the transfer as it happens: download.start, download.piece (one per "
    "finished piece), download.done and download.fail, with the same bind, token and "
    "replay behaviour as crawl and tree (see 'crawl'). A piece event is the journal "
    "line written for it and download.done is the <name>.oa.json custody record, "
    "byte for byte.",
)

_PRESERVE_FLAG = (
    "--preserve-path",
    "Mirror each URL's remote directory tree under downloads/<host>/ instead of "
    "flattening every file to its basename. Use it for anything that came out of a "
    "crawl: an open directory routinely holds a README.txt or Thumbs.db in every "
    "subdirectory, and the flat layout silently keeps only the last one.",
)

_FARM_RANGE_FLAGS = [
    ("--base-port PORT",
     "First port of the local farm range to probe (default 5000)."),
    ("--count N",
     "How many ports of that range to probe (default 20). Together with --base-port "
     "this is the window the endpoint probe looks at; ports outside it are ignored."),
]

SECTIONS = {
    "multi": {
        "what": [
            "Downloads many targets at once over a shared set of lanes -- one lane is one "
            "isolated Tor circuit with its own User-Agent -- with progress aggregated "
            "into a single bar. A file larger than --piece-size is cut into pieces that "
            "any free lane takes next, which is what lets a fast circuit do more of the "
            "work and a stalled one be abandoned.",
            "Files land in downloads/<host>/, one subdirectory per hostname, so two URLs "
            "from different hosts that share a filename never overwrite each other. "
            "Within one host they still can -- that is what --preserve-path is for.",
            "While a file is in flight it is <name>.oa-part, preallocated, with every "
            "piece written at its offset, beside <name>.oa-state, a journal of the pieces "
            "finished and their SHA-256. Kill the run -- even with SIGKILL -- and run the "
            "same command again: it re-verifies what it had by hash and fetches only the "
            "rest. When a file completes the pieces are gone and <name>.oa.json remains: "
            "URL, size, ETag and Last-Modified, the whole-file SHA-256, start and finish "
            "times, the lanes used and the job id.",
            "The ETag (or Last-Modified) the size probe saw goes out as If-Range on every "
            "piece, so a file that changes mid-transfer is never spliced from two "
            "versions: the server answers 200 with the new entity, or a piece's own "
            "validators stop matching, and that file starts over from zero once. If it "
            "changes again it fails.",
            "A piece running far below the median lane for 20 seconds is cancelled, "
            "requeued, and its lane moved to a new circuit; among the last few pieces, one "
            "running late (twice the median finished piece, never before a second) is raced "
            "on a second lane and the first to finish wins. A file whose size cannot be "
            "found, or that fits in one piece, is a single GET with nothing to resume, "
            "so a failure leaves nothing behind.",
        ],
        "flags": [
            _URL_FLAG,
            _RETRY_FLAG,
            _PRESERVE_FLAG,
        ] + _PIECE_FLAGS + _LANE_FLAGS + [_DOWNLOAD_STREAM_FLAG] + _PROXY_FLAGS,
        "examples": [
            ("python3 OnionAccelerator.py --mode multi --url https://example.onion/a.iso",
             "one file, no URLs.txt needed"),
            ("python3 OnionAccelerator.py --mode multi",
             "every line of URLs.txt"),
            ("python3 OnionAccelerator.py --mode multi --preserve-path --retries 5",
             "a crawl manifest, paths kept"),
            ("python3 OnionAccelerator.py --mode multi --url https://example.onion/a.iso --fresh",
             "ignore any partial download of it and start over"),
        ],
    },
    "partial": {
        "what": [
            "Downloads one file at a time with every lane working on it, as pieces of "
            "--piece-size pulled from a shared queue into partials/<host>/. There is no "
            "merge pass: each piece is written at its offset into one preallocated file, "
            "so memory is lanes x piece size however big the file is. A failed piece is "
            "retried on a different endpoint and a new circuit, not the one that just "
            "died, and an interrupted run resumes from its journal -- see 'multi' for the "
            "journal, the custody record and what happens when the file changes under it.",
            "The size is established by a ladder of four probes, none of which transfers a "
            "payload: a HEAD; then the size= parameter of that same response's "
            "Content-Disposition; then the total in the Content-Range of a one-byte "
            "'Range: bytes=0-0' GET; and finally a plain streamed GET aborted the moment "
            "its headers arrive. A server that withholds Content-Length therefore no "
            "longer costs you the parallelism.",
            "If all four fail, the download falls back to a single sequential GET. So does "
            "a response that arrives under a Content-Encoding: the length it advertises "
            "describes the compressed transfer rather than the file, so it cannot be "
            "split into ranges safely. A server that answers ranged requests with 200 "
            "gets one restart and then the same single GET.",
        ],
        "flags": [
            _URL_FLAG,
            _RETRY_FLAG,
            _PRESERVE_FLAG,
        ] + _PIECE_FLAGS + _LANE_FLAGS + [_DOWNLOAD_STREAM_FLAG] + _PROXY_FLAGS,
        "examples": [
            ("python3 OnionAccelerator.py --mode partial --url https://example.onion/big.iso",
             "one big file, in pieces; run it again to resume"),
            ("python3 OnionAccelerator.py --mode partial --piece-size 16M --circuits-per-endpoint 4",
             "fewer, larger pieces over more lanes"),
            ("python3 OnionAccelerator.py --mode partial",
             "every line of URLs.txt"),
        ],
    },
    "speedtest": {
        "what": [
            "Tests every SOCKS5 port in parallel and prints a per-port summary of speed "
            "and failures. The transfer target is the first URL; the remaining ones are "
            "then checked for availability through a randomly chosen working port, rather "
            "than always through the first.",
            "Run it after '--farm up' and before a long download: it is the cheapest way "
            "to find out that four of your twenty instances never bootstrapped.",
        ],
        "flags": [
            _URL_FLAG,
        ] + _PROXY_FLAGS,
        "examples": [
            ("python3 OnionAccelerator.py --mode speedtest --url https://example.onion/1MB.bin",
             "measure against one known file"),
            ("python3 OnionAccelerator.py --mode speedtest --external",
             "grade the public proxy list"),
        ],
    },
    "tree": {
        "what": [
            "Lists or extracts members of a huge remote archive (.rar, .tar, .zip, .7z, "
            ".tar.xz) using HTTP Range requests, without downloading it. A 100 GB archive "
            "costs kilobytes to read, because every supported format keeps its metadata "
            "somewhere a handful of range requests can reach.",
            "The work is done by the vendored rvtree package, driven over the same "
            "host:port SOCKS5 pool the download modes use. Everything after '--' is passed "
            "to rvtree untouched, so its full list / extract / probe surface is available "
            "with no flags here to keep in sync. Run '-- --help' to see it.",
            "Why the farm matters here: rvtree's own default is one Tor daemon with "
            "several credential-isolated circuits, which is one guard and one "
            "single-threaded crypto path, so the circuits queue behind each other. This "
            "mode replaces that with independent daemons -- round-robin lanes with "
            "failover, size-aware range splitting, small header reads hedged across two "
            "or three different daemons with the first answer winning, and parallel "
            "segmented walking for RAR and plain tar.",
            "With no farm up it falls back to the local Tor client on 127.0.0.1:9150, "
            "warns that this is a single daemon, and suggests bringing a farm up. It "
            "works; it is also the thing that made it slow in the first place.",
        ],
        "flags": [
            ("--url URL",
             "The archive URL, injected as rvtree's positional argument so you do not "
             "have to remember where it goes. '--url X -- extract etc/hosts -o h' becomes "
             "'extract X etc/hosts -o h'. With no '--' block at all it defaults to "
             "'list X'. Giving the URL both ways, or giving more than one, is an error: "
             "rvtree reads one archive per run."),
            ("-- ARGS...",
             "Everything after the separator goes to rvtree verbatim: a subcommand (list, "
             "extract or probe), the archive URL if you did not pass --url, and whatever "
             "flags that subcommand takes. '-v' traces the pipeline, '-vv' logs one line "
             "per range request."),
            _RETRY_FLAG,
        ] + _STREAM_FLAGS + _PROXY_FLAGS + _FARM_RANGE_FLAGS,
        "examples": [
            ("python3 OnionAccelerator.py --mode tree --url https://example.onion/backup.rar",
             "what is in it, and what did it cost"),
            ("python3 OnionAccelerator.py --mode tree -- probe https://example.onion/b.tar.xz",
             "server capabilities first, ~65 KiB"),
            ("python3 OnionAccelerator.py --mode tree --url https://example.onion/b.rar \\\n"
             "    -- extract etc/hosts -o hosts",
             "pull one member out"),
            ("python3 OnionAccelerator.py --mode tree --url https://example.onion/big.tar.xz \\\n"
             "    -- list -f ndjson > tree.ndjson",
             "stream it, so an interrupt keeps what it had"),
            ("python3 OnionAccelerator.py --mode tree --url https://example.onion/leak.7z \\\n"
             "    --stream &\ncurl -sN "
             "'http://127.0.0.1:8787/events?kinds=tree.entry&match=(?i)[.]pst$'",
             "grep a 2 GB archive's members as they are walked"),
            ("python3 OnionAccelerator.py --mode tree -- --help",
             "rvtree's own reference"),
        ],
        "notes": [
            "rvtree writes its own full debug log to logs/rvtree_<job_id>.log every run, "
            "and its exit code is passed straight through -- so 3, 4 and 130 come from "
            "rvtree and are documented in its help, not in the table below.",
            "An archive can lie about its own sizes, so rvtree stops at --max-output (1 GiB "
            "per extracted member), --max-metadata, --max-entries, --max-requests and "
            "--max-fetch (64 MiB per extraction), and names the flag that raises the one it "
            "reached. 'extract -o' keeps an existing file unless --force. All go after '--'.",
        ],
    },
    "crawl": {
        "what": [
            "The one mode that discovers URLs instead of consuming a list of them. It "
            "walks an 'Index of /' open directory recursively from each seed and writes a "
            "manifest of every file it finds.",
            "The listing parser is server-agnostic: it reads every <a href> on the page "
            "and discards junk structurally rather than by matching templates. Anything "
            "that does not resolve strictly below the directory being listed is "
            "navigation, which kills '../', '/', 'Parent Directory' and every breadcrumb "
            "on every server without matching a word of link text. Apache, nginx, "
            "lighttpd, Caddy, hand-rolled templates and nginx's JSON autoindex all come "
            "out as the same directories/files split.",
            "It also walks the file managers leak sites run, which serve a whole tree from "
            "one route and encode the path into it -- /r/filemanager/TOK/dumps%2Fraw/x -- "
            "rather than serving the tree at its own paths. Every scope, parent and "
            "dedup test reads the path through one function that decodes before splitting "
            "on '/', so a folded separator is not mistaken for a directory literally "
            "named 'dumps/raw' and written off as off-tree.",
            "Where a target's listing is not links at all -- a path in ?p=, a JSON API "
            "behind a JavaScript shell, a WebDAV collection, an S3 bucket, or the target's "
            "own published 'tree' dump -- a listing template says so, and the crawler asks "
            "for each directory the way that target expects, up to and including a POST "
            "whose body names the directory. Run --detect against an unknown target to be "
            "told which template fits and what to pass; --list-profiles shows them all.",
            "Concurrency is circuits, not just threads. Each endpoint is opened "
            "--circuits-per-endpoint times and each circuit gets its own SOCKS "
            "username/password, which is what makes them separate Tor circuits rather "
            "than one shared one. Lanes go round-robin across daemons; a failing endpoint "
            "is parked after three consecutive failures, a dropped circuit is rotated "
            "rather than retried into the same hole, timeouts and 429/502/503/504 back "
            "off exponentially with full jitter, and 401/403/404/410 are recorded once "
            "and never retried.",
        ],
        "flags": [
            ("--url URL",
             "A seed open-directory URL, repeatable, in place of URLs.txt. Every seed is "
             "depth 0."),
            ("--socks LIST",
             "Comma-separated host:port SOCKS5 endpoints to crawl through, e.g. "
             "'127.0.0.1:9050,127.0.0.1:9052'. Overrides farm discovery and --external. "
             "This is how you point the crawler at Tor daemons this script does not "
             "manage; the --farm tooling never touches them."),
            ("--max-depth N",
             "Directory levels below each seed. Default: unlimited -- harvesting a whole "
             "open directory is the point of the mode. A finite tree terminates on its "
             "own, because deduplication means it cannot recurse into itself; a symlink "
             "loop does not, because it produces a genuinely new URL at every level. "
             "Those runs need --max-depth, --max-pages or --time-budget to end."),
            ("--order {bfs,dfs}",
             "Traversal order. bfs (default) maps the whole tree shallow-first; dfs "
             "finishes branches."),
            ("--switch-after N",
             "Flip from --order to the other one once N directories have been listed. "
             "Maps the shape of the tree breadth-first, then dives. It re-orders work "
             "that is already queued, which a priority queue could not."),
            ("--workers N",
             "Concurrent workers. Default: one per circuit, and capped at the circuit "
             "count -- extra workers would only queue."),
            ("--circuits-per-endpoint N",
             "Isolated circuits per SOCKS endpoint (default 2). Raise it when you have "
             "few daemons and a host that tolerates load."),
            ("--per-host N",
             "Concurrent requests against any one target host (default 8). An onion "
             "service is usually one small process; past this it starts refusing "
             "connections."),
            ("--max-pages N",
             "Stop after listing this many directories. Default: unlimited."),
            ("--time-budget SECONDS",
             "Stop after this many seconds and write the report. Every stop is clean: "
             "the report is streamed and flushed per line, so even Ctrl-C leaves a valid "
             "manifest, complete as far as it got."),
            ("--max-page-bytes N",
             "Abandon a body larger than this instead of parsing it, recording the fetch "
             "as a failure (default 16 MiB). One directory of a leaked fileshare can be "
             "thousands of rows, so raise this rather than lose its subtree."),
            ("--connect-timeout SECONDS",
             "Seconds to establish a connection, including the Tor rendezvous "
             "(default 90). A rendezvous slower than this is reported as a dead host "
             "when it is only a distant one."),
            ("--read-timeout SECONDS",
             "Seconds the server may go silent mid-response before the fetch is "
             "abandoned (default 180). This is the one to raise on a slow target: the "
             "same tree served by one mirror answers in 5s and by another in 60s, and a "
             "read window below the target's normal response time abandons listings that "
             "were merely slow -- each miss costing a whole subtree."),
            ("--total-timeout SECONDS",
             "Seconds for one whole request, connect and read together (default 300). "
             "Keep it above --connect-timeout plus --read-timeout, or it caps both."),
            ("--resume JOB_DIR",
             "Continue a previous crawl from its output directory. Its frontier journal "
             "(frontier.jsonl) is replayed before seeding: every directory the old run "
             "settled is marked seen and never fetched again, and everything it had "
             "discovered but not reached -- including the subtrees it gave up on -- is "
             "queued at the depth it was found at. This is what makes a tree larger than "
             "one session's uptime crawlable at all: an onion that dies after an hour "
             "otherwise costs that hour re-walking the layers you already have. The new "
             "run journals the replay into its own directory, so each window is "
             "self-contained -- resume from the newest one, not the first."),
            ("--include REGEX",
             "Only crawl directory URLs matching this regex."),
            ("--exclude REGEX",
             "Never crawl directory URLs matching this regex."),
            ("--allow-offsite",
             "Follow links off the seed hosts. Off by default: on Tor this is how a "
             "directory walk becomes an unbounded crawl."),
            ("--download",
             "After crawling, download every discovered file through the same proxies as "
             "a second, sequential phase -- sequential on purpose, because the download "
             "stack is threads over requests and running it alongside the event loop "
             "would put two unrelated concurrency models on the same daemons at once. "
             "Paths are always preserved under downloads/<host>/, never flattened."),
            ("--detect",
             "Fetch each seed once, report which listing templates match it and what each "
             "one reads out of it, print the --profile command to crawl with, and stop. "
             "One request against thousands: run this first on a target you do not know."),
            ("--profile NAME",
             "Read every page with this template instead of detecting one per host. "
             "Required for API-driven targets (AList, WebDAV, h5ai, FileGator): it is "
             "what lets the seed itself be requested in the target's own scheme, rather "
             "than fetched as a page that has no listing in it."),
            ("--list-profiles",
             "Print the available templates and exit -- name, priority, status, strategy. "
             "'verified' means a fixture in the test suite pins that template against a "
             "real listing; 'unverified' means it was written from documented request "
             "shapes and wants checking against a live target."),
            ("--templates DIR",
             "Load extra templates from DIR (repeatable). One of the same name replaces a "
             "built-in, which is how a profile for one engagement's target stays out of "
             "the repository."),
            _RETRY_FLAG,
        ] + _STREAM_FLAGS + _PROXY_FLAGS + _FARM_RANGE_FLAGS,
        "examples": [
            ("python3 OnionAccelerator.py --mode crawl --url https://example.onion/dumps/",
             "one seed, whole tree"),
            ("python3 OnionAccelerator.py --mode crawl --detect --url https://example.onion/",
             "what is this target, and how is it read?"),
            ("python3 OnionAccelerator.py --mode crawl --url https://example.onion/ \\\n"
             "    --profile tiny-file-manager",
             "a manager whose paths live in ?p="),
            ("python3 OnionAccelerator.py --mode crawl --profile tree-dump \\\n"
             "    --url https://example.onion/List_of_files.txt",
             "read the target's own index: one request, whole tree"),
            ("python3 OnionAccelerator.py --mode crawl --max-depth 2 --max-pages 50",
             "a quick reconnaissance pass"),
            ("python3 OnionAccelerator.py --mode crawl --order bfs --switch-after 200",
             "map the shape, then dive"),
            ("python3 OnionAccelerator.py --mode crawl --include '/(dumps?|leaks)/' \\\n"
             "    --exclude '/thumbs/'",
             "only the dumps, never the thumbnails"),
            ("python3 OnionAccelerator.py --mode crawl --socks 127.0.0.1:9050,127.0.0.1:9052 \\\n"
             "    --circuits-per-endpoint 4",
             "daemons this script does not manage"),
            ("python3 OnionAccelerator.py --mode crawl --url https://example.onion/ --download",
             "map it, then pull it all down"),
            ("python3 OnionAccelerator.py --mode crawl --url https://example.onion/ --stream &\n"
             "curl -sN 'http://127.0.0.1:8787/events?kinds=crawl.file&match=(?i)payroll'",
             "hunt the crawl while it is still running"),
            ("python3 OnionAccelerator.py --mode crawl --url https://example.onion/ \\\n"
             "    --stream --stream-wait &\n"
             "python3 contrib/streamhunt.py --keywords scope.txt --out hits.jsonl",
             "an indexer that must not miss the first finding"),
        ],
        "notes": [
            "Reading a page and crawling it are separate: the engine moves bytes, and a "
            "listing template decides what they mean. A template is a small TOML file "
            "saying how to recognise a target, where its rows are, and how a child "
            "directory is addressed -- a path, a query parameter, an escaped segment, or "
            "a field in an API request. Targets nothing matches are read structurally, "
            "exactly as before templates existed.",
            "Output lands in crawls/<job_id>/ : listing.jsonl (one record per file), "
            "dirs.jsonl (one per directory, where is_index=false marks a page that was "
            "read and refused by the confidence guard), failed.jsonl, stats.json, "
            "tree.txt for eyeballing, and urls.txt -- bare file URLs ready to feed back "
            "in with 'cp crawls/<job_id>/urls.txt URLs.txt'.",
            "The periodic progress line's per-endpoint balance "
            "(127.0.0.1:9050=214 127.0.0.1:9052=209/3f) is the one number that says "
            "whether the multi-circuit spread is actually working.",
            "This mode needs aiohttp, aiohttp-socks, beautifulsoup4 and lxml, and Python "
            "3.8+. The other modes run without any of them.",
        ],
    },
    "index": {
        "what": [
            "Keeps what crawls and archive walks found in one SQLite file, so the question "
            "changes from \"what is on this site\" to \"what is new, and what touches us\". "
            "Every path is stored once per target, with the runs that saw it, scored by rule "
            "packs and by your own scope.toml, searchable by the words in the path, and "
            "diffable between two sightings of a target. It makes no network request of its "
            "own except 'live' (to a stream you name) and 'fetch' (through the download "
            "engine, with the same proxy ladder as crawl and tree).",
            "The file is --index, else $ONIONACCELERATOR_INDEX, else "
            "~/.local/share/onionaccelerator/index.db: created 0600 in a 0700 directory "
            "before SQLite sees it, in WAL mode, outside any repository. It is evidence -- "
            "every path a leak site listed -- so treat it as such. A file that is not an "
            "index, or that a newer version wrote, is refused untouched.",
            "Ingest is idempotent: the same run twice, or an old run after a newer one, "
            "changes nothing. An index built live from --stream and one built afterwards "
            "from the same run's directory are row-for-row equal, because a stream event's "
            "data is the record on disk and one code path reads both.",
            "Scoring: rule packs for credential and key material, mail stores, directory-"
            "service dumps, remote-access configs, database dumps, and HR, finance and "
            "legal paths ship in index/packs/*.toml, each rule with a score from 1 to 100, "
            "a reason, and example paths a test runs. Your own terms go in a scope.toml: "
            "organisations, domains, suppliers (searched for as literal text) and regexes. "
            "A hit stores the rule, the reason and the span of the path it matched. An "
            "entry's score is its best hit.",
            "Diff is honest about what it cannot know. A file is reported removed only "
            "when its directory was listed again and it was not in it; a directory the "
            "later crawl never reached (it was cut short, or gave up on it) leaves its "
            "contents unknown, not removed. The index sees paths, not intent: a renamed "
            "directory shows as the old one removed and the new one added, with the same "
            "names and sizes on both sides.",
        ],
        "flags": [
            ("ingest PATH... [--archive-url URL] [--job-id ID] [--partial] [--scope FILE]",
             "A crawl directory (crawls/<job_id>/, read as listing.jsonl, dirs.jsonl and "
             "stats.json, plus any <name>.oa.json custody records beneath it), or a file of "
             "rvtree '-f ndjson' output, which needs --archive-url because rvtree does not "
             "say which archive it walked. --partial marks a walk that was interrupted, so "
             "a later diff does not read its gaps as removals. Runs are ordered by when "
             "they were ingested: ingest oldest first."),
            ("live --stream-url URL [--token T] [--reconcile DIR] [--follow]",
             "Index a run as it happens, from its --stream. Reconnects from the last "
             "sequence number; a different run on the same address is started from its "
             "first event. If this consumer fell behind (stream.gap) the loss is reported "
             "and, when the run's output directory can be read -- named with --reconcile, "
             "or announced by the run's /status -- it is ingested after run.stop to fill "
             "the holes. Exits at run.stop unless --follow."),
            ("diff --target HOST [--since RUN] [--until RUN] [--format text|json]",
             "Added (+), removed (-), resized (~) and unknown (?) between two sightings of "
             "a target. By default the last two. A run that did not see the target is not "
             "a sighting of it."),
            ("search WORD... [--fts] [--limit N] [--target HOST] [--format text|json]",
             "Paths containing every word, read the way the index reads paths: "
             "/Backups/Payroll_2024.xlsx is the words backups, payroll and 2024, and a "
             "trailing * is a prefix. --fts passes the query to SQLite FTS5 as it is "
             "(phrases, OR, NOT)."),
            ("hits [--min-score N] [--limit N] [--target HOST] [--explain] [--format text|json]",
             "The best-scoring entries first. --explain prints every rule, why, and the "
             "part of the path it matched."),
            ("runs", "Every run the index knows, with when it ran and why it stopped."),
            ("target HOST [--label L] [--group G] [--victim V]",
             "Record what you know about a host, or show it. These travel with every hit "
             "in an export."),
            ("rescore [--scope FILE]",
             "Apply the current rule packs and scope to everything already indexed. A term "
             "you removed loses its hits."),
            ("export --format jsonl|csv [--min-score N] [--target HOST] [--out FILE] [--force]",
             "Hits with their rules, runs and download hashes. CSV cells a spreadsheet "
             "would run as a formula (a leading = + - @) are prefixed with an apostrophe, "
             "because every path was written by the server being investigated. --out is "
             "created 0600 and not overwritten without --force."),
            ("fetch --min-score N [--target HOST] [--limit N] [--again] [--dry-run] "
             "[--max-fetch MiB]",
             "Hand every file scoring at least N, best first, to the download engine; a "
             "hit inside an archive goes to rvtree's extract instead, bounded by "
             "--max-fetch (default 64 MiB), never downloading the whole archive. Files "
             "already downloaded are skipped unless --again. --dry-run lists what would be "
             "fetched. Custody records are linked back to the entry. --piece-size, "
             "--retries, --fresh, --socks and --circuits-per-endpoint apply as for the "
             "download modes."),
            ("--index PATH",
             "The index file (see above). Not an action option: it goes before the action."),
            ("--scope FILE",
             "Your scope.toml, for ingest, live and rescore. Default: "
             "$ONIONACCELERATOR_SCOPE, else a scope.toml beside the index file if there is "
             "one."),
        ],
        "examples": [
            ("python3 OnionAccelerator.py --mode index ingest crawls/20261113_103000_ab12cd",
             "index a finished crawl"),
            ("python3 OnionAccelerator.py --mode crawl --url https://example.onion/ --stream &\n"
             "python3 OnionAccelerator.py --mode index live --stream-url http://127.0.0.1:8787",
             "index it as it runs"),
            ("python3 OnionAccelerator.py --mode index ingest tree.ndjson \\\n"
             "    --archive-url https://example.onion/dumps/backup.7z",
             "index an rvtree listing"),
            ("python3 OnionAccelerator.py --mode index diff --target example.onion",
             "what changed since the last crawl of it?"),
            ("python3 OnionAccelerator.py --mode index hits --min-score 60 --explain",
             "what touches us, and why"),
            ("python3 OnionAccelerator.py --mode index search payroll",
             "every path with that word, across every target"),
            ("python3 OnionAccelerator.py --mode index fetch --min-score 85 --dry-run",
             "what would be pulled down"),
            ("python3 OnionAccelerator.py --mode index export --format csv --min-score 60 \\\n"
             "    --out case-12.csv",
             "hand the hits to somebody"),
        ],
        "notes": [
            "scope.toml:  [scope]  organisations = [\"Example Corp\"]  domains = "
            "[\"example.test\"]  suppliers = [\"Widget Supply Ltd\"]  regexes = "
            "['(?i)\\bPO-\\d{6}\\b']   [scope.scores]  organisations = 75.  Defaults are "
            "70, 70, 50 and 60. A [[rule]] table (id, score, regex, reason, optional on = "
            "\"name\") adds a rule of your own.",
            "A regex with a repeat inside an unbounded repeat -- (a+)+ -- is refused when "
            "the file loads: paths come from the server being investigated, and that shape "
            "backtracks exponentially on input built for it. Only the last 1,024 characters "
            "of a path are matched.",
            "Standard library only. Nothing here needs aiohttp, requests or rvtree until "
            "'fetch' runs.",
        ],
    },
}

FARM = {
    "summary": "provision and manage a farm of client-only Tor instances",
    "what": [
        "Not a --mode, and mutually exclusive with one. --farm provisions SOCKS5 proxies, "
        "with no containers required. Each instance is client-only (ClientOnly 1, no "
        "ORPort or DirPort, so it never publishes a relay descriptor) and binds "
        "127.0.0.1:<base-port + NN>, which is exactly where the other modes look for it.",
        "Two backends run the same farm. 'process' (the default unless you are root) "
        "starts plain 'tor -f' children under ~/.local/state/onionaccelerator/farm "
        "(or $ONIONACCELERATOR_FARM_DIR): no root, no systemd, any Linux or macOS user "
        "with a tor binary ($ONIONACCELERATOR_TOR to name one). Every instance has a "
        "private control socket with cookie authentication, and bootstrap progress and "
        "circuit counts are read from tor over it -- not from a log, which can say 100% "
        "about a tor whose control port says otherwise. 'systemd' is the original: "
        "tor-instance-create + tor@<name> units, Debian/Ubuntu, root.",
        "Both are namespaced and stay in their lane: every action is gated by a name "
        "guard that matches ^oa[0-9]+$ and excludes 'default', 'relay2' and 'torclient'. "
        "The process backend adds three more: it refuses a state directory it did not "
        "create, removes only directories carrying its own marker that sit directly "
        "inside the state directory, and signals a pid only after its command line shows "
        "it is tor running that instance's torrc. A stray '--farm destroy' cannot touch "
        "your own relay or client instances.",
        "The systemd backend's 'up', 'down' and 'destroy' need root; the process backend "
        "needs none. 'status' needs none for either.",
    ],
    "flags": [
        ("--farm up",
         "Create, start and wait for each instance to report 'Bootstrapped 100%' with its "
         "SOCKS port listening. A port already held by something that is not this farm "
         "refuses the whole run before anything is created."),
        ("--farm status",
         "Report each instance's state, SOCKS port and bootstrap percentage; with the "
         "process backend also its pid, bootstrap tag and built/total circuits, all "
         "read from tor's control socket."),
        ("--farm down",
         "Stop the farm, keeping configs and data."),
        ("--farm destroy",
         "Stop the farm and purge it entirely. The process backend removes only the "
         "instances it made, and its state directory once nothing else is in it."),
        ("--farm run",
         "Process backend only. Like 'up', but stays in the foreground, restarts an "
         "instance that dies, and stops them all cleanly on SIGTERM or Ctrl-C. For a "
         "container's PID 1 or a user service."),
        ("--farm-backend {systemd,process}",
         "Which backend. Default: process, unless you are root, in which case systemd "
         "(what --farm always was)."),
        ("--count N",
         "How many instances '--farm up' creates (default 20)."),
        ("--base-port PORT",
         "First SOCKS port (default 5000); instance NN binds base_port + NN."),
        ("--bootstrap-timeout SECONDS",
         "How long to wait for each instance to bootstrap on '--farm up' (default 120). "
         "Only read by '--farm up'."),
        ("--farm-tune {off,onion,onion-aggressive}",
         "torrc tuning written by '--farm up' (default off, which is the farm's torrc "
         "unchanged). 'onion' adds ExtendedErrors -- tor then says *why* an onion failed, "
         "which the crawler reads: a missing descriptor or failed introduction backs off "
         "instead of burning a circuit rotation, an invalid address or missing client auth "
         "is dropped at once, and neither counts against the daemon's health -- plus "
         "DormantClientTimeout 7 days and DormantCanceledByStartup 1 (with the 24 h "
         "default the farm went dormant between jobs), CircuitsAvailableTimeout 6 h, and "
         "a MaxMemInQueues that splits half the host's RAM across the instances. The "
         "latency knobs a tuning guide suggests (MaxClientCircuitsPending, SocksTimeout) "
         "were benchmarked against a self-hosted onion and measured no faster, so they are "
         "not in it; see docs/farm.md. 'onion-aggressive' adds MaxCircuitDirtiness 1800, a "
         "linkability trade-off. Instances whose torrc changes are reloaded (SIGHUP, "
         "circuits kept), or restarted two seconds apart when the SocksPort line changed, "
         "which a reload does not apply. '--farm status' shows each instance's profile."),
    ],
    "examples": [
        ("python3 OnionAccelerator.py --farm up --count 20",
         "bring proxies up as an ordinary user"),
        ("python3 OnionAccelerator.py --farm up --count 20 --farm-tune onion",
         "bring them up tuned for onion crawling"),
        ("python3 OnionAccelerator.py --farm status", "check on them"),
        ("python3 OnionAccelerator.py --farm destroy", "tear down when done"),
        ("sudo python3 OnionAccelerator.py --farm up --farm-backend systemd",
         "the systemd stack, as before"),
    ],
}

COMMON = [
    ("Targets",
     ["Every mode but --farm needs at least one URL. Pass them with --url (repeatable), "
      "or leave it off and they are read from URLs.txt in the working directory, one per "
      "line, blank lines ignored. --url wins outright: when it is given the file is not "
      "read at all and need not exist. There is no way to use both in one run, on "
      "purpose -- a half-remembered file left over from the last job is the failure mode "
      "this avoids."]),
    ("Where the proxies come from",
     ["--socks if given (not speedtest), else --external, else a live probe of "
      "127.0.0.1:<base-port> .. <base-port + count - 1>, which is why a farm of any size "
      "just works without editing constants. Multi, partial, tree and crawl then fall "
      "back to the local Tor client on 127.0.0.1:9150 and say so, and stop with an error "
      "when there is none. Speedtest alone still falls back to the fixed twenty-port "
      "list: it exists to find out which of those answer."]),
    ("Output",
     ["downloads/<host>/ for multi, partials/<host>/ for partial, and "
      "crawls/<job_id>/ for crawl manifests. Beside every finished download sits "
      "<name>.oa.json, its custody record; beside an unfinished one, <name>.oa-part and "
      "<name>.oa-state. Add --preserve-path to mirror the remote directory tree "
      "instead of flattening to basenames; --mode crawl --download always does."]),
    ("Logging",
     ["Every run gets a job_id. DEBUG goes to logs/OnionAccelerator_<job_id>.log, INFO to "
      "the console, and tree mode additionally gets logs/rvtree_<job_id>.log. Nothing is "
      "written at import time, so importing this script from a test is free."]),
    ("User-Agents",
     ["Drawn at random from the first column of UserAgents.tsv (tab-separated; later "
      "columns such as usage weights are ignored). Crawl, multi and partial pin one per "
      "circuit for the circuit's lifetime -- a UA that changes per request on a fixed "
      "circuit is itself a fingerprint."]),
]


# --------------------------------------------------------------------------- rendering

def _para(text, indent=0, width=WIDTH):
    pad = " " * indent
    return textwrap.fill(text, width=width, initial_indent=pad, subsequent_indent=pad)


def _flag(name, text, indent=2, hang=4, width=WIDTH):
    """A flag and its description as a hanging-indent block."""
    pad = " " * indent
    body = textwrap.fill(text, width=width,
                         initial_indent=pad + " " * hang,
                         subsequent_indent=pad + " " * hang)
    return f"{pad}{name}\n{body}"


def _example(command, comment, indent=2):
    pad = " " * indent
    lines = [f"{pad}# {comment}"] if comment else []
    lines += [pad + line for line in command.splitlines()]
    return "\n".join(lines)


def _heading(text):
    return f"{text}\n{'-' * len(text)}"


def _block(title, what, flags, examples, notes=()):
    out = [_heading(title), ""]
    for paragraph in what:
        out.append(_para(paragraph))
        out.append("")
    if flags:
        out.append("Arguments")
        out.append("")
        for name, text in flags:
            out.append(_flag(name, text))
            out.append("")
    if examples:
        out.append("Examples")
        out.append("")
        for command, comment in examples:
            out.append(_example(command, comment))
            out.append("")
    for note in notes:
        out.append(_para(note))
        out.append("")
    return "\n".join(out)


def _mode_block(mode):
    section = SECTIONS[mode]
    return _block(f"--mode {mode}  --  {MODES[mode]}",
                  section["what"], section["flags"], section["examples"],
                  section.get("notes", ()))


def _farm_block():
    return _block(f"--farm  --  {FARM['summary']}",
                  FARM["what"], FARM["flags"], FARM["examples"])


def _common_block():
    out = [_heading("Common to every mode"), ""]
    for title, paragraphs in COMMON:
        out.append(f"  {title}")
        for paragraph in paragraphs:
            out.append(_para(paragraph, indent=4))
        out.append("")
    return "\n".join(out)


def _exit_codes_block():
    out = [_heading("Exit codes"), ""]
    for code, text in EXIT_CODES:
        first, *rest = text.split("\n")
        out.append(_flag(str(code), " ".join([first] + rest), indent=2, hang=4))
        out.append("")
    return "\n".join(out)


_SYNOPSIS = """\
OnionAccelerator -- multi/partial download, remote-archive listing and open-directory
crawling over a pool of SOCKS5 proxies (normally Tor), plus a native Tor-instance farm.

  python3 OnionAccelerator.py --mode multi|partial|speedtest [--url URL ...] [OPTIONS]
  python3 OnionAccelerator.py --mode tree [--url URL] [OPTIONS] [-- RVTREE ARGS...]
  python3 OnionAccelerator.py --mode crawl [--url URL ...] [OPTIONS]
  python3 OnionAccelerator.py --mode index ACTION [ACTION OPTIONS] [--index PATH]
  python3 OnionAccelerator.py --farm up|status|down|destroy [OPTIONS]

Exactly one of --mode or --farm is required. '--full-help MODE' narrows this reference to
a single mode."""


def render(mode=None):
    """The reference, whole or for one mode.

    `mode` is a key of MODES, or "farm", or None for everything. Unknown names are the
    caller's problem to reject -- the CLI validates against MODES before calling.
    """
    if mode == "farm":
        return "\n".join([_farm_block(), _common_block(), _exit_codes_block()]).rstrip() + "\n"
    if mode:
        return "\n".join([_mode_block(mode), _common_block(),
                          _exit_codes_block()]).rstrip() + "\n"

    parts = [_SYNOPSIS, ""]
    parts += [_mode_block(name) for name in MODES]
    parts += [_farm_block(), _common_block(), _exit_codes_block()]
    return "\n".join(parts).rstrip() + "\n"


TOPICS = tuple(MODES) + ("farm",)
