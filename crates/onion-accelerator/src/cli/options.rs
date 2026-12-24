// The argument table of OnionAccelerator.py's build_parser(), in declaration order --
// which argparse's "ambiguous option ... could match" list is printed in. Generated
// once from the Python parser, maintained by hand since.

use super::{Action, Default, Opt, Ty};

pub const GROUPS: [(&str, Option<&str>); 3] = [
    ("options", None),
    ("crawl mode", Some("Options for --mode crawl (ignored by the other modes).")),
    ("streaming API", Some("Mirror a running crawl, tree listing or detection to an external process (ignored by the download modes).")),
];

pub const OPTIONS: &[Opt] = &[
    Opt {
        flags: &["-h", "--help"],
        dest: "help",
        action: Action::Help,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "show this help message and exit",
        group: 0,
    },
    Opt {
        flags: &["--mode"],
        dest: "mode",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &["multi", "partial", "speedtest", "tree", "crawl", "index"],
        metavar: None,
        help: "Mode: multi, partial, speedtest, tree, crawl, or index. 'index' keeps what \
            crawls and archive walks found in one searchable, scored, diffable store: \
            '--mode index ACTION ...' (see --full-help index). 'tree' lists/extracts \
            members of a huge remote archive over the proxy pool without downloading it; \
            everything after '--' is passed to rvtree. 'crawl' recursively harvests \
            'Index of /' open directories starting from the seed URLs. Mutually exclusive \
            with --farm.",
        group: 0,
    },
    Opt {
        flags: &["--index"],
        dest: "index",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: Some("PATH"),
        help: "The index file for --mode index (default: $ONIONACCELERATOR_INDEX, else \
            ~/.local/share/onionaccelerator/index.db). Created 0600 in a 0700 directory.",
        group: 0,
    },
    Opt {
        flags: &["--full-help"],
        dest: "full_help",
        action: Action::FullHelp,
        ty: Ty::Str,
        optional_value: true,
        konst: None,
        default: Default::None,
        choices: &[
            "multi",
            "partial",
            "speedtest",
            "tree",
            "crawl",
            "index",
            "farm",
        ],
        metavar: Some("MODE"),
        help: "Print the long-form per-mode reference and exit. Give a mode name (multi, \
            partial, speedtest, tree, crawl, index, farm) to print just that section.",
        group: 0,
    },
    Opt {
        flags: &["--url"],
        dest: "url",
        action: Action::Append,
        ty: Ty::Url,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: Some("URL"),
        help: "A target URL, given here instead of in URLs.txt. Repeat it for several. When \
            --url is given at least once it replaces the file entirely: URLs.txt is not \
            read and need not exist. Under --mode tree it becomes rvtree's URL argument, \
            so '--url X -- extract p' runs 'extract X p'.",
        group: 0,
    },
    Opt {
        flags: &["--farm"],
        dest: "farm",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &["up", "status", "down", "destroy", "run"],
        metavar: None,
        help: "Manage a farm of Tor instances (no Docker): 'up' creates/starts/bootstraps \
            instances, 'status' reports them, 'down' stops them, 'destroy' purges them, and \
            'run' (process backend) is 'up' that stays in the foreground, restarts what dies \
            and stops cleanly on SIGTERM, for a container or a user service. Only ever \
            touches farm-owned 'oaNN' instances. Mutually exclusive with --mode.",
        group: 0,
    },
    Opt {
        flags: &["--farm-backend"],
        dest: "farm_backend",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &["systemd", "process"],
        metavar: None,
        help: "How the farm runs. 'systemd': tor-instance-create + tor@NN units, needs root, \
            Debian/Ubuntu (what --farm always was). 'process': plain 'tor -f' children \
            under ~/.local/state/onionaccelerator/farm, any Linux or macOS user with a tor \
            binary, health read from tor's control socket. Default: process unless run as \
            root.",
        group: 0,
    },
    Opt {
        flags: &["--count"],
        dest: "count",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(20),
        choices: &[],
        metavar: None,
        help: "Number of farm instances for '--farm up' (default 20).",
        group: 0,
    },
    Opt {
        flags: &["--base-port"],
        dest: "base_port",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(5000),
        choices: &[],
        metavar: None,
        help: "First SOCKS port for the farm (default 5000); instance NN binds base_port+NN.",
        group: 0,
    },
    Opt {
        flags: &["--bootstrap-timeout"],
        dest: "bootstrap_timeout",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(120),
        choices: &[],
        metavar: None,
        help: "Seconds to wait for each instance to bootstrap on '--farm up' (default 120).",
        group: 0,
    },
    Opt {
        flags: &["--farm-tune"],
        dest: "farm_tune",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &["off", "onion", "onion-aggressive"],
        metavar: None,
        help: "torrc tuning for '--farm up' (default off). 'onion' adds ExtendedErrors, so a \
            crawl can tell a dead onion from a dead circuit, no dormancy and warm \
            circuits between jobs, and a per-instance memory cap -- all rated Safe. \
            'onion-aggressive' adds MaxCircuitDirtiness 1800, a linkability trade-off. \
            Instances whose torrc changes are reloaded, or restarted one at a time if \
            their SocksPort line changed.",
        group: 0,
    },
    Opt {
        flags: &["--retries"],
        dest: "retries",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(3),
        choices: &[],
        metavar: None,
        help: "Attempts per piece (--mode multi and partial) or per request (crawl and tree) \
            before giving up. A piece that runs out of attempts stops that file but \
            leaves it resumable.",
        group: 0,
    },
    Opt {
        flags: &["--piece-size"],
        dest: "piece_size",
        action: Action::Store,
        ty: Ty::PieceSize,
        optional_value: false,
        konst: None,
        default: Default::Int(4194304),
        choices: &[],
        metavar: Some("SIZE"),
        help: "Size of one download piece (default 4M; bytes, or 512K, 4M, 64M; 64K to 256M). \
            Lanes pull pieces from a shared queue, so a fast lane does more of them; each \
            lane holds one piece in memory.",
        group: 0,
    },
    Opt {
        flags: &["--fresh"],
        dest: "fresh",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help:
            "Discard any partial download (the .oa-state journal and .oa-part file beside it) and \
            start each file over. Without it, rerunning the same command resumes.",
        group: 0,
    },
    Opt {
        flags: &["--preserve-path"],
        dest: "preserve_path",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Mirror each URL's remote directory tree under downloads/<host>/ instead of \
            flattening every download to its basename. Use this for a crawl manifest: an \
            open directory routinely holds a README.txt or Thumbs.db in every \
            subdirectory, and the flat layout silently keeps only the last one. '--mode \
            crawl --download' always preserves paths.",
        group: 0,
    },
    Opt {
        flags: &["--external"],
        dest: "external",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Fetch ip:port SOCKS5 proxies from the external list instead of local Docker \
            Tor instances. The list is re-fetched every run (never persisted), capped at \
            100 proxies, and connectivity-checked.",
        group: 0,
    },
    Opt {
        flags: &["--test-url"],
        dest: "test_url",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "URL used only to verify external-proxy liveness (overrides the PROXY_TEST_URL \
            config constant). Point it at an endpoint you control/trust so real target \
            URLs are never revealed to proxies that get discarded. If unset, a random one \
            of your own targets is used instead.",
        group: 0,
    },
    Opt {
        flags: &["--socks"],
        dest: "socks",
        action: Action::Store,
        ty: Ty::SocksList,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Comma-separated 'host:port' SOCKS5 endpoints to crawl through, e.g. \
            '127.0.0.1:9050,127.0.0.1:9052'. Overrides farm discovery and --external. Use \
            this to point the crawler at Tor daemons this script does not manage; the \
            --farm tooling never touches them.",
        group: 1,
    },
    Opt {
        flags: &["--max-depth"],
        dest: "max_depth",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "How many directory levels below each seed to crawl. Default: unlimited -- \
            crawl the whole tree, which is the point of the mode. Seeds are depth 0; pass \
            a positive integer to cap it.",
        group: 1,
    },
    Opt {
        flags: &["--order"],
        dest: "order",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::Str("bfs"),
        choices: &["bfs", "dfs"],
        metavar: None,
        help: "Traversal order: breadth-first (default) maps the whole tree shallow-first; \
            depth-first finishes branches.",
        group: 1,
    },
    Opt {
        flags: &["--switch-after"],
        dest: "switch_after",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Switch traversal order once N directories have been listed. Maps the shape of \
            the tree breadth-first, then dives.",
        group: 1,
    },
    Opt {
        flags: &["--workers"],
        dest: "workers",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Concurrent workers (default: one per circuit). Capped at the circuit count -- \
            extra workers would only queue.",
        group: 1,
    },
    Opt {
        flags: &["--circuits-per-endpoint"],
        dest: "circuits_per_endpoint",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(2),
        choices: &[],
        metavar: None,
        help: "Isolated Tor circuits to open per SOCKS endpoint (default 2). Each gets its \
            own SOCKS credential, which is what makes them separate circuits rather than \
            one shared one.",
        group: 1,
    },
    Opt {
        flags: &["--per-host"],
        dest: "per_host",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(8),
        choices: &[],
        metavar: None,
        help: "Maximum concurrent requests against any single target host (default 8). Onion \
            services are usually one small process; past this they start refusing \
            connections.",
        group: 1,
    },
    Opt {
        flags: &["--max-pages"],
        dest: "max_pages",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Stop after listing this many directories. Default: unlimited -- list every \
            directory under the seeds.",
        group: 1,
    },
    Opt {
        flags: &["--time-budget"],
        dest: "time_budget",
        action: Action::Store,
        ty: Ty::Float,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Stop after this many seconds and write the report.",
        group: 1,
    },
    Opt {
        flags: &["--max-page-bytes"],
        dest: "max_page_bytes",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(16777216),
        choices: &[],
        metavar: None,
        help: "Abandon a body larger than this instead of parsing it and record the fetch as \
            a failure (default 16 MiB). One directory of a leaked fileshare can be \
            thousands of rows, so raise this rather than lose its subtree.",
        group: 1,
    },
    Opt {
        flags: &["--connect-timeout"],
        dest: "connect_timeout",
        action: Action::Store,
        ty: Ty::Float,
        optional_value: false,
        konst: None,
        default: Default::Float(90.0),
        choices: &[],
        metavar: None,
        help: "Seconds to establish a connection, including the Tor rendezvous (default 90). \
            Raise it for a slow onion: a rendezvous that needs longer than this is \
            reported as a dead host when it is only a distant one.",
        group: 1,
    },
    Opt {
        flags: &["--read-timeout"],
        dest: "read_timeout",
        action: Action::Store,
        ty: Ty::Float,
        optional_value: false,
        konst: None,
        default: Default::Float(180.0),
        choices: &[],
        metavar: None,
        help: "Seconds the server may go silent mid-response before the fetch is abandoned \
            (default 180). This is the one to raise on a slow target: set below its \
            normal response time, every listing times out and each miss costs a whole \
            subtree.",
        group: 1,
    },
    Opt {
        flags: &["--total-timeout"],
        dest: "total_timeout",
        action: Action::Store,
        ty: Ty::Float,
        optional_value: false,
        konst: None,
        default: Default::Float(300.0),
        choices: &[],
        metavar: None,
        help: "Seconds for one whole request, connect and read together (default 300). Keep \
            it above --connect-timeout plus --read-timeout or it caps them both.",
        group: 1,
    },
    Opt {
        flags: &["--resume"],
        dest: "resume",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: Some("JOB_DIR"),
        help: "Continue a previous crawl from its output directory, e.g. \
            crawls/20260908_110133_bfiyq8. Its frontier journal is replayed first: \
            directories it finished are not fetched again, and the ones it discovered but \
            never reached are queued, along with any subtree it gave up on. Use it when a \
            target goes offline mid-crawl -- without it a restart re-walks the same \
            shallow layers and never gets deeper. The new run writes its own journal, so \
            resume from the newest directory each time.",
        group: 1,
    },
    Opt {
        flags: &["--include"],
        dest: "include",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Only crawl directory URLs matching this regex.",
        group: 1,
    },
    Opt {
        flags: &["--exclude"],
        dest: "exclude",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: None,
        help: "Never crawl directory URLs matching this regex.",
        group: 1,
    },
    Opt {
        flags: &["--allow-offsite"],
        dest: "allow_offsite",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Follow links off the seed hosts. Off by default: on Tor this is how a \
            directory walk becomes an unbounded crawl.",
        group: 1,
    },
    Opt {
        flags: &["--download"],
        dest: "download",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "After crawling, download every discovered file through the same proxies, \
            mirroring the remote directory tree under downloads/<host>/.",
        group: 1,
    },
    Opt {
        flags: &["--profile"],
        dest: "profile",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: Some("NAME"),
        help: "Read every page with this listing template instead of detecting one per host. \
            Required for API-driven targets (AList, WebDAV, h5ai): it is what lets the \
            seed itself be requested in the target's own scheme. See --list-profiles and \
            --detect.",
        group: 1,
    },
    Opt {
        flags: &["--list-profiles"],
        dest: "list_profiles",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Print the listing templates that are available and exit. 'verified' ones are \
            pinned by a fixture in the test suite; 'unverified' ones were written from \
            documented request shapes and want checking against a live target.",
        group: 1,
    },
    Opt {
        flags: &["--detect"],
        dest: "detect",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Fetch each seed once, report which templates match it and what each one reads \
            out of it, and print the --profile command to crawl with. Does not crawl. \
            Cheap enough to be the first thing you run against an unknown target.",
        group: 1,
    },
    Opt {
        flags: &["--templates"],
        dest: "templates",
        action: Action::Append,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: Some("DIR"),
        help: "Load extra listing templates from this directory (repeat for several). A \
            template of the same name replaces the built-in one -- which is how a \
            target-specific profile stays out of the repository.",
        group: 1,
    },
    Opt {
        flags: &["--stream"],
        dest: "stream",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: true,
        konst: Some("127.0.0.1:8787"),
        default: Default::None,
        choices: &[],
        metavar: Some("HOST:PORT"),
        help: "Serve this run's findings as newline-delimited JSON while it runs, for an \
            external script to grep or index. Default bind 127.0.0.1:8787; a bare port \
            works, and port 0 picks a free one and logs it. Attach with: curl -sN \
            'http://127.0.0.1:8787/events'. See also /status, /schema and /health.",
        group: 2,
    },
    Opt {
        flags: &["--stream-token"],
        dest: "stream_token",
        action: Action::Store,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::None,
        choices: &[],
        metavar: Some("TOKEN"),
        help: "Require this bearer token on every stream request. Mandatory for any bind \
            that is not loopback -- the stream carries target URLs and file names.",
        group: 2,
    },
    Opt {
        flags: &["--stream-buffer"],
        dest: "stream_buffer",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(10000),
        choices: &[],
        metavar: Some("N"),
        help: "Events kept for replay, so a consumer that attaches late or reconnects can \
            ask for what it missed with ?since=SEQ (default 10000).",
        group: 2,
    },
    Opt {
        flags: &["--stream-bodies"],
        dest: "stream_bodies",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Also publish the text of each fetched page, truncated, for hunts that must \
            match inside a listing rather than in its file names. Crawl mode only. Never \
            written to disk.",
        group: 2,
    },
    Opt {
        flags: &["--stream-body-bytes"],
        dest: "stream_body_bytes",
        action: Action::Store,
        ty: Ty::Int,
        optional_value: false,
        konst: None,
        default: Default::Int(65536),
        choices: &[],
        metavar: Some("N"),
        help: "How much of each body --stream-bodies publishes (default 65536). The event \
            says whether it was truncated.",
        group: 2,
    },
    Opt {
        flags: &["--stream-wait"],
        dest: "stream_wait",
        action: Action::StoreTrue,
        ty: Ty::Str,
        optional_value: false,
        konst: None,
        default: Default::False,
        choices: &[],
        metavar: None,
        help: "Do not start the run until a consumer has attached to /events. Use it when \
            the keyword index has to see the first finding, not the first one after it \
            woke up.",
        group: 2,
    },
];

pub const DESCRIPTION: &str =
    "OnionAccelerator: multi/partial download with Tor proxies, plus speedtest & \
            availability check, and a native Tor-instance farm.";
pub const EPILOG: &str =
    "Run --full-help for the per-mode reference: what each mode does, which of \
            these flags actually reach it, and worked examples. --full-help MODE narrows \
            it to one.";
