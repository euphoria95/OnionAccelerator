//! The command line: --url, --full-help, the parser they hang off, and main()'s
//! validation order. Port of tests/test_cli.py.
//!
//! Parsing is tested in-process; anything that needs main() runs the binary in a temp
//! directory, so the exit code and the files it creates are the real ones. No case here
//! gets as far as looking for proxies.

use onion_accelerator::cli::argparse::{parse_known_args, Stop, Value};
use onion_accelerator::cli::{format_help, inject_tree_url, parse, OPTIONS};
use onion_accelerator::config::{STREAM_BIND, TREE_SUBCOMMANDS};
use onion_accelerator::fullhelp::{self, EXIT_CODES, MODES, WIDTH};
use onion_accelerator::tree::tree_urls;
use std::path::Path;
use std::process::{Command, Output};

fn argv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn inject(a: &[&str]) -> Result<Vec<String>, String> {
    let (args, rv) = parse(&argv(a)).expect("parses");
    inject_tree_url(&args, &rv)
}

/// The binary in `dir`, with `URLs.txt` holding `urls` if given.
fn run_in(dir: &Path, a: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_onion-accelerator"))
        .args(a)
        .current_dir(dir)
        // No case may reach this user's own farm, or start a real tor.
        .env("ONIONACCELERATOR_FARM_DIR", dir.join("farm"))
        .env("ONIONACCELERATOR_TOR", "/nonexistent/tor")
        .output()
        .expect("running the binary")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Every option string, minus the ones argparse supplies.
fn options() -> Vec<&'static str> {
    OPTIONS
        .iter()
        .flat_map(|o| o.flags.iter().copied())
        .filter(|f| *f != "-h" && *f != "--help")
        .collect()
}

// ----------------------------------------------------------------- the parser

#[test]
fn the_parser_still_parses() {
    let (args, rv) = parse(&argv(&[
        "--mode",
        "partial",
        "--retries",
        "7",
        "--preserve-path",
        "--external",
    ]))
    .unwrap();
    assert_eq!(args.str("mode"), Some("partial"));
    assert_eq!(args.int("retries"), 7);
    assert!(args.flag("preserve_path") && args.flag("external"));
    assert!(rv.is_empty());
}

#[test]
fn mode_and_full_help_choices_come_from_the_modes_table() {
    let mode = OPTIONS.iter().find(|o| o.dest == "mode").unwrap();
    assert_eq!(
        mode.choices,
        MODES.iter().map(|(m, _)| *m).collect::<Vec<_>>()
    );
    let topic = OPTIONS.iter().find(|o| o.dest == "full_help").unwrap();
    assert_eq!(topic.choices.to_vec(), fullhelp::topics());
}

#[test]
fn defaults_are_the_references() {
    let (args, _) = parse(&argv(&["--mode", "crawl"])).unwrap();
    for (dest, want) in [
        ("count", Value::Int(20)),
        ("base_port", Value::Int(5000)),
        ("bootstrap_timeout", Value::Int(120)),
        ("retries", Value::Int(3)),
        ("circuits_per_endpoint", Value::Int(2)),
        ("per_host", Value::Int(8)),
        ("max_page_bytes", Value::Int(16 * 1024 * 1024)),
        ("connect_timeout", Value::Float(90.0)),
        ("read_timeout", Value::Float(180.0)),
        ("total_timeout", Value::Float(300.0)),
        ("stream_buffer", Value::Int(10000)),
        ("stream_body_bytes", Value::Int(65536)),
        ("order", Value::Str("bfs".into())),
        ("preserve_path", Value::Bool(false)),
    ] {
        assert_eq!(args.get(dest), Some(&want), "{dest}");
    }
    for absent in [
        "url",
        "farm",
        "farm_tune",
        "test_url",
        "socks",
        "max_depth",
        "stream",
        "templates",
    ] {
        assert_eq!(args.get(absent), None, "{absent}");
    }
}

#[test]
fn a_unique_prefix_is_the_option_and_an_ambiguous_one_is_an_error() {
    let (args, _) = parse(&argv(&["--mod", "tree", "--pres"])).unwrap();
    assert_eq!(args.str("mode"), Some("tree"));
    assert!(args.flag("preserve_path"));
    assert_eq!(
        parse(&argv(&["--m", "multi"])).unwrap_err(),
        Stop::Usage(
            "ambiguous option: --m could match --mode, --max-depth, --max-pages, --max-page-bytes"
                .into()
        )
    );
}

#[test]
fn argparse_wording_for_bad_values() {
    let err = |a: &[&str]| match parse(&argv(a)).unwrap_err() {
        Stop::Usage(m) => m,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        err(&["--mode", "x"]),
        "argument --mode: invalid choice: 'x' (choose from 'multi', 'partial', 'speedtest', 'tree', 'crawl', 'index')"
    );
    assert_eq!(
        err(&["--count", "abc"]),
        "argument --count: invalid int value: 'abc'"
    );
    assert_eq!(
        err(&["--retries", "2.5"]),
        "argument --retries: invalid int value: '2.5'"
    );
    assert_eq!(
        err(&["--time-budget", "soon"]),
        "argument --time-budget: invalid float value: 'soon'"
    );
    assert_eq!(err(&["--mode"]), "argument --mode: expected one argument");
    assert_eq!(
        err(&["--url", "--mode", "multi"]),
        "argument --url: expected one argument"
    );
    assert_eq!(
        err(&["--socks", ",,"]),
        "argument --socks: --socks needs at least one host:port"
    );
    assert_eq!(
        err(&["--socks", "nohost"]),
        "argument --socks: not a host:port SOCKS endpoint: 'nohost'"
    );
    assert_eq!(
        err(&["--preserve-path=1"]),
        "argument --preserve-path: ignored explicit argument '1'"
    );
}

// ----------------------------------------------------------------- --url

#[test]
fn url_is_repeatable_and_keeps_order_and_duplicates() {
    let (args, _) = parse(&argv(&[
        "--mode",
        "multi",
        "--url",
        "http://b.onion/2",
        "--url",
        "http://a.onion/1",
        "--url",
        "http://b.onion/2",
    ]))
    .unwrap();
    assert_eq!(
        args.list("url").unwrap(),
        ["http://b.onion/2", "http://a.onion/1", "http://b.onion/2"]
    );
}

#[test]
fn url_without_a_scheme_is_rejected() {
    for value in ["example.onion/a.iso", "/etc/passwd", ""] {
        match parse(&argv(&["--mode", "multi", "--url", value])) {
            Err(Stop::Usage(m)) => {
                assert!(m.starts_with("argument --url: not a URL, no scheme"), "{m}")
            }
            other => panic!("{value:?}: {other:?}"),
        }
    }
}

#[test]
fn url_is_stripped() {
    let (args, _) = parse(&argv(&["--mode", "multi", "--url", "  http://a.onion/x  "])).unwrap();
    assert_eq!(args.list("url").unwrap(), ["http://a.onion/x"]);
}

#[test]
fn url_before_the_separator_does_not_eat_it() {
    let (args, rv) = parse(&argv(&[
        "--mode",
        "tree",
        "--url",
        "http://a.onion/x",
        "--",
        "list",
        "-f",
        "ndjson",
    ]))
    .unwrap();
    assert_eq!(args.list("url").unwrap(), ["http://a.onion/x"]);
    assert_eq!(rv, ["list", "-f", "ndjson"]);
}

#[test]
fn url_replaces_the_file_and_needs_none() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("URLs.txt"), "http://stale.onion/old\n").unwrap();
    // The only endpoint is a closed port, so the run ends before it asks for anything, and
    // never looks for a farm.
    let out = run_in(
        dir.path(),
        &[
            "--mode",
            "multi",
            "--url",
            "http://127.0.0.1:9/new",
            "--socks",
            "127.0.0.1:9",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let said = stdout(&out);
    assert!(said.contains("total URLs=1 (from --url)"), "{said}");
    assert!(said.contains("None of the --socks endpoints"), "{said}");
}

#[test]
fn missing_file_without_url_exits_one_and_empty_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(dir.path(), &["--mode", "multi"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stdout(&out).contains("[ERROR] URLs.txt not found."),
        "{}",
        stdout(&out)
    );

    std::fs::write(dir.path().join("URLs.txt"), "\n\n   \n").unwrap();
    let out = run_in(dir.path(), &["--mode", "multi"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("[WARNING] URLs.txt is empty. Nothing to do."));
}

// ----------------------------------------------------------------- tree injection

#[test]
fn url_becomes_rvtrees_positional_after_the_subcommand() {
    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["list", "http://a.onion/x.rar"]),
        (&["list"], &["list", "http://a.onion/x.rar"]),
        (
            &["probe", "--multirange"],
            &["probe", "http://a.onion/x.rar", "--multirange"],
        ),
        (
            &["list", "-f", "ndjson"],
            &["list", "http://a.onion/x.rar", "-f", "ndjson"],
        ),
        (
            &["extract", "etc/hosts", "-o", "h"],
            &["extract", "http://a.onion/x.rar", "etc/hosts", "-o", "h"],
        ),
    ];
    for (rv, want) in cases {
        let mut a = vec!["--mode", "tree", "--url", "http://a.onion/x.rar"];
        if !rv.is_empty() {
            a.push("--");
            a.extend_from_slice(rv);
        }
        assert_eq!(inject(&a).unwrap(), *want, "{rv:?}");
    }
}

#[test]
fn an_option_value_that_looks_like_a_url_is_not_a_collision() {
    assert_eq!(
        inject(&[
            "--mode",
            "tree",
            "--url",
            "http://a.onion/x.rar",
            "--",
            "list",
            "--proxy",
            "socks5://127.0.0.1:9050"
        ])
        .unwrap(),
        [
            "list",
            "http://a.onion/x.rar",
            "--proxy",
            "socks5://127.0.0.1:9050"
        ]
    );
}

#[test]
fn the_url_stays_visible_to_the_liveness_target_search() {
    let injected = inject(&["--mode", "tree", "--url", "http://a.onion/x.rar"]).unwrap();
    assert!(tree_urls(&injected).contains(&"http://a.onion/x.rar".to_string()));
}

#[test]
fn ambiguous_tree_invocations_are_usage_errors() {
    for a in [
        &[
            "--mode",
            "tree",
            "--url",
            "http://a.onion/x.rar",
            "--",
            "list",
            "http://b.onion/y",
        ][..],
        &[
            "--mode",
            "tree",
            "--url",
            "http://a.onion/x",
            "--url",
            "http://b.onion/y",
            "--",
            "list",
        ],
        &[
            "--mode",
            "tree",
            "--url",
            "http://a.onion/x",
            "--",
            "-v",
            "list",
        ],
        &[
            "--mode",
            "tree",
            "--url",
            "http://a.onion/x",
            "--",
            "inspect",
        ],
    ] {
        assert!(inject(a).is_err(), "{a:?}");
    }
}

#[test]
fn tree_without_url_leaves_the_passthrough_untouched() {
    assert_eq!(
        inject(&["--mode", "tree", "--", "list", "http://a.onion/x.rar"]).unwrap(),
        ["list", "http://a.onion/x.rar"]
    );
}

#[test]
fn tree_subcommands_match_rvtrees_own_modes() {
    // Each is a subcommand rvtree's parser accepts (it fails on the missing URL, not on
    // the name), and a name it does not have is refused as one.
    for sub in TREE_SUBCOMMANDS {
        let code = rvtree::cli::run(["rvtree", sub, "--help"], None, None);
        assert_eq!(code, 0, "rvtree has no '{sub}'");
    }
    assert_eq!(rvtree::cli::run(["rvtree", "inspect"], None, None), 2);
}

// ----------------------------------------------------------------- --full-help

#[test]
fn every_option_of_the_parser_is_documented() {
    let text = fullhelp::render(None);
    let missing: Vec<&str> = options()
        .into_iter()
        .filter(|f| !text.contains(f))
        .collect();
    assert!(missing.is_empty(), "absent from --full-help: {missing:?}");
}

#[test]
fn every_mode_is_named_with_its_summary_and_has_examples() {
    let text = fullhelp::render(None);
    for (mode, summary) in MODES {
        assert!(text.contains(&format!("--mode {mode}")));
        assert!(text.contains(summary));
        let section = fullhelp::render(Some(mode));
        assert!(section.contains("Examples"));
        assert!(section.contains(&format!("onion-accelerator --mode {mode}")));
    }
}

fn own_section(topic: &str) -> String {
    fullhelp::render(Some(topic))
        .split("Common to every mode")
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn one_topic_shows_only_its_own_section() {
    let crawl = own_section("crawl");
    assert!(crawl.contains("--max-depth"));
    assert!(!crawl.contains("--preserve-path"));
    assert!(!crawl.contains("--mode multi"));
    let farm = own_section("farm");
    for flag in ["--count", "--base-port", "--bootstrap-timeout"] {
        assert!(farm.contains(flag));
    }
    assert!(!farm.contains("--mode crawl"));
}

#[test]
fn the_reference_wraps() {
    for topic in std::iter::once(None).chain(fullhelp::topics().into_iter().map(Some)) {
        let long: Vec<String> = fullhelp::render(topic)
            .lines()
            .filter(|l| l.chars().count() > WIDTH)
            .map(String::from)
            .collect();
        assert!(long.is_empty(), "{topic:?}: {long:?}");
    }
}

#[test]
fn exit_codes_are_documented() {
    let text = fullhelp::render(None);
    let codes = text.split("Exit codes").nth(1).unwrap();
    let flat = codes.split_whitespace().collect::<Vec<_>>().join(" ");
    for (code, description) in EXIT_CODES {
        assert!(
            codes.contains(&format!("  {code}\n")),
            "exit code {code} undocumented"
        );
        assert!(flat.contains(description.split('\n').next().unwrap().trim_end()));
    }
}

#[test]
fn full_help_fires_during_parsing_and_takes_only_a_topic() {
    assert_eq!(
        parse(&argv(&["--full-help"])).unwrap_err(),
        Stop::FullHelp(None)
    );
    assert_eq!(
        parse(&argv(&["--full-help", "tree"])).unwrap_err(),
        Stop::FullHelp(Some("tree".into()))
    );
    // '--full-help --mode crawl' asks for the whole reference, not for crawl's.
    assert_eq!(
        parse(&argv(&["--full-help", "--mode", "crawl"])).unwrap_err(),
        Stop::FullHelp(None)
    );
    assert!(matches!(
        parse(&argv(&["--full-help", "bogus"])).unwrap_err(),
        Stop::Usage(_)
    ));
}

#[test]
fn full_help_and_help_write_nothing_and_exit_zero() {
    let dir = tempfile::tempdir().unwrap();
    for a in [
        &["--full-help"][..],
        &["--full-help", "farm"],
        &["-h"],
        &["--help"],
    ] {
        let out = run_in(dir.path(), a);
        assert_eq!(out.status.code(), Some(0), "{a:?}");
    }
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no log directory, no job id"
    );
    let out = run_in(dir.path(), &["--full-help", "tree"]);
    assert_eq!(stdout(&out), fullhelp::render(Some("tree")));
}

#[test]
fn plain_help_points_at_the_full_reference() {
    assert!(format_help().contains("--full-help"));
}

#[test]
fn full_help_after_the_separator_belongs_to_rvtree() {
    let (args, rv) = parse(&argv(&[
        "--mode",
        "tree",
        "--",
        "list",
        "u://x",
        "--full-help",
    ]))
    .unwrap();
    assert_eq!(args.get("full_help"), None);
    assert_eq!(rv, ["list", "u://x", "--full-help"]);
}

// ----------------------------------------------------------------- main() wiring

#[test]
fn main_refuses_bad_combinations_before_doing_anything() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("URLs.txt"), "http://a.onion/x\n").unwrap();
    for (a, msg) in [
        (
            &["--farm", "status", "--url", "http://a.onion/x"][..],
            "--url has no meaning for --farm",
        ),
        (
            &["--mode", "multi", "--nonsense"],
            "unrecognized arguments: --nonsense",
        ),
        (
            &["--mode", "multi", "--farm", "up"],
            "specify exactly one of --farm or --mode",
        ),
        (&[], "specify exactly one of --farm or --mode"),
        (
            &["--farm", "status", "--stream"],
            "--stream has nothing to publish for --farm",
        ),
        (
            &["--farm", "status", "--farm-tune", "onion"],
            "--farm-tune only applies to '--farm up'",
        ),
        (
            &["--farm", "down", "--farm-tune", "off"],
            "--farm-tune only applies to '--farm up'",
        ),
        (
            &["--farm", "run", "--farm-backend", "systemd"],
            "--farm run needs the process backend",
        ),
        (
            &["--mode", "tree", "--farm-backend", "process"],
            "--farm-backend only applies to --farm.",
        ),
        (
            &["--mode", "index", "--stream"],
            "--stream has nothing to publish in --mode index",
        ),
        (
            &["--mode", "multi", "--piece-size", "1K"],
            "--piece-size must be between 64K and 256M, got 1K",
        ),
        (
            &["--mode", "speedtest", "--stream"],
            "--stream has nothing to publish in --mode speedtest",
        ),
        (&["--mode", "tree"], "--mode tree needs a target"),
    ] {
        let out = run_in(dir.path(), a);
        assert_eq!(out.status.code(), Some(2), "{a:?}: {}", stderr(&out));
        let last = stderr(&out).lines().last().unwrap_or("").to_string();
        assert!(
            last.starts_with("onion-accelerator: error: "),
            "{a:?}: {last}"
        );
        assert!(last.contains(msg), "{a:?}: {last}");
    }
}

#[test]
fn list_profiles_prints_every_template_and_needs_no_target() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(dir.path(), &["--list-profiles"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("PROFILE"), "{text}");
    assert!(text.contains("generic-structural"), "{text}");
    assert!(
        text.contains("26 template(s). Crawl with --profile NAME"),
        "{text}"
    );
    // A broken --templates directory names the file and exits 1.
    std::fs::write(dir.path().join("bad.toml"), "name = \"x\"\n").unwrap();
    let out = run_in(dir.path(), &["--list-profiles", "--templates", "."]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stdout(&out).contains(
            "[ERROR] Cannot load listing templates: bad.toml: an [extract] section is required"
        ),
        "{}",
        stdout(&out)
    );
}

#[test]
fn stream_takes_an_optional_bind() {
    let (args, _) = parse(&argv(&["--mode", "crawl", "--stream"])).unwrap();
    assert_eq!(args.str("stream"), Some(STREAM_BIND));
    let (args, _) = parse(&argv(&["--mode", "crawl", "--stream", "127.0.0.1:9999"])).unwrap();
    assert_eq!(args.str("stream"), Some("127.0.0.1:9999"));
    let (args, rv) = parse(&argv(&[
        "--mode",
        "tree",
        "--stream",
        "--stream-wait",
        "--",
        "list",
        "http://a.onion/x.rar",
    ]))
    .unwrap();
    assert_eq!(args.str("stream"), Some(STREAM_BIND));
    assert!(args.flag("stream_wait"));
    assert_eq!(rv, ["list", "http://a.onion/x.rar"]);
}

#[test]
fn leftovers_keep_their_order_around_options() {
    let (values, extras) = parse_known_args(
        OPTIONS,
        &argv(&[
            "list", "--bogus", "x", "--mode", "tree", "--", "--mode", "y",
        ]),
    )
    .unwrap();
    assert_eq!(values.get("mode"), Some(&Value::Str("tree".into())));
    assert_eq!(extras, ["list", "--bogus", "x", "--", "--mode", "y"]);
}

#[test]
fn piece_sizes_are_bytes_or_have_a_suffix() {
    use onion_accelerator::cli::argparse::parse_piece_size;
    for (text, size) in [
        ("65536", 65536),
        ("64k", 65536),
        ("1.5M", 1_572_864),
        (" 4 MiB ", 4 << 20),
        ("0.25g", 256 << 20),
    ] {
        assert_eq!(parse_piece_size(text), Ok(size), "{text}");
    }
    for text in ["", "M", "4MM", "-4M", "0x10", "1e6", "65535", "257M"] {
        assert!(parse_piece_size(text).is_err(), "{text}");
    }
}
