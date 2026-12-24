//! The command line: the option table, `--help`, and `main()`'s validation order.

pub mod argparse;
mod options;

use crate::config::URLS_FILE;
use crate::{
    crawl, download, farm, farm_process, fullhelp, logging, proxies, pytextwrap, speedtest, stream,
    tree,
};
use argparse::{parse_known_args, Stop, Value};
use log::{error, info, warn};
use serde_json::json;
use std::collections::HashMap;

pub use options::{DESCRIPTION, EPILOG, GROUPS, OPTIONS};

/// The program name in usage lines and errors.
pub const PROG: &str = "onion-accelerator";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Help,
    Store,
    StoreTrue,
    Append,
    FullHelp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ty {
    Str,
    Int,
    Float,
    Url,
    SocksList,
    PieceSize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Default {
    None,
    False,
    Int(i64),
    Float(f64),
    Str(&'static str),
}

/// One argparse action.
pub struct Opt {
    pub flags: &'static [&'static str],
    pub dest: &'static str,
    pub action: Action,
    pub ty: Ty,
    /// `nargs='?'`: takes a value only if the next token is not an option.
    pub optional_value: bool,
    /// The value of a bare `nargs='?'` option.
    pub konst: Option<&'static str>,
    pub default: Default,
    pub choices: &'static [&'static str],
    pub metavar: Option<&'static str>,
    pub help: &'static str,
    /// Index into [`GROUPS`].
    pub group: usize,
}

/// The parsed namespace: every dest, given or defaulted.
#[derive(Debug, Clone)]
pub struct Args {
    values: HashMap<&'static str, Value>,
}

impl Args {
    fn from_values(mut values: HashMap<&'static str, Value>) -> Args {
        for opt in OPTIONS {
            if opt.action == Action::Help || values.contains_key(opt.dest) {
                continue;
            }
            let v = match opt.default {
                Default::None => continue,
                Default::False => Value::Bool(false),
                Default::Int(n) => Value::Int(n),
                Default::Float(f) => Value::Float(f),
                Default::Str(s) => Value::Str(s.to_string()),
            };
            values.insert(opt.dest, v);
        }
        Args { values }
    }

    pub fn get(&self, dest: &str) -> Option<&Value> {
        self.values.get(dest)
    }

    pub fn str(&self, dest: &str) -> Option<&str> {
        match self.values.get(dest) {
            Some(Value::Str(s)) => Some(s),
            _ => None,
        }
    }

    pub fn int(&self, dest: &str) -> i64 {
        match self.values.get(dest) {
            Some(Value::Int(n)) => *n,
            _ => 0,
        }
    }

    pub fn flag(&self, dest: &str) -> bool {
        matches!(self.values.get(dest), Some(Value::Bool(true)))
    }

    pub fn list(&self, dest: &str) -> Option<&[String]> {
        match self.values.get(dest) {
            Some(Value::List(l)) => Some(l),
            _ => None,
        }
    }

    /// A Python truthiness test of a string option: absent and "" are both false.
    pub fn truthy(&self, dest: &str) -> bool {
        self.str(dest).is_some_and(|s| !s.is_empty())
    }
}

/// `parse_known_args` plus main()'s removal of one '--'.
pub fn parse(argv: &[String]) -> Result<(Args, Vec<String>), Stop> {
    let (values, mut rv_args) = parse_known_args(OPTIONS, argv)?;
    // argparse only consumes '--' when it has positionals to feed; this parser has none,
    // so the separator survives into the leftovers and would reach rvtree as a mode name.
    if let Some(i) = rv_args.iter().position(|a| a == "--") {
        rv_args.remove(i);
    }
    Ok((Args::from_values(values), rv_args))
}

fn metavar(opt: &Opt) -> String {
    if let Some(m) = opt.metavar {
        return m.to_string();
    }
    if !opt.choices.is_empty() {
        return format!("{{{}}}", opt.choices.join(","));
    }
    opt.dest.to_uppercase()
}

fn invocation(opt: &Opt, with_all_flags: bool) -> String {
    let flags = if with_all_flags {
        opt.flags.join(", ")
    } else {
        opt.flags.last().unwrap_or(&"").to_string()
    };
    match opt.action {
        Action::Help | Action::StoreTrue => flags,
        _ if opt.optional_value || opt.action == Action::FullHelp => {
            format!("{flags} [{}]", metavar(opt))
        }
        _ => format!("{flags} {}", metavar(opt)),
    }
}

fn width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(80)
        .saturating_sub(2)
        .max(40)
}

/// The usage line(s), argparse-style.
pub fn usage() -> String {
    let prefix = format!("usage: {PROG} ");
    let parts: Vec<String> = OPTIONS
        .iter()
        .map(|o| {
            let first = if o.action == Action::Help {
                "-h".to_string()
            } else {
                invocation(o, false)
            };
            format!("[{first}]")
        })
        .collect();
    // Whole groups per line, as argparse packs them: a flag is never split at a hyphen.
    let indent = " ".repeat(prefix.len());
    let mut lines = vec![prefix.clone()];
    for part in parts {
        let line = lines.last_mut().expect("one line at least");
        let fresh = line.len() == prefix.len();
        if !fresh && line.len() + 1 + part.len() > width() {
            lines.push(format!("{indent}{part}"));
        } else {
            if !fresh {
                line.push(' ');
            }
            line.push_str(&part);
        }
    }
    lines.join("\n")
}

/// `--help`, laid out like argparse's (but not byte-identical to it).
pub fn format_help() -> String {
    let w = width();
    let col = 24;
    let mut out = vec![
        usage(),
        String::new(),
        pytextwrap::fill(DESCRIPTION, w, "", ""),
        String::new(),
    ];
    for (gi, (title, description)) in GROUPS.iter().enumerate() {
        out.push(format!("{title}:"));
        if let Some(d) = description {
            out.push(pytextwrap::fill(d, w, "  ", "  "));
            out.push(String::new());
        }
        for opt in OPTIONS.iter().filter(|o| o.group == gi) {
            let inv = format!("  {}", invocation(opt, true));
            let pad = " ".repeat(col);
            if inv.len() <= col - 2 {
                let first = format!("{inv:<col$}");
                out.push(pytextwrap::fill(opt.help, w, &first, &pad));
            } else {
                out.push(inv);
                out.push(pytextwrap::fill(opt.help, w, &pad, &pad));
            }
        }
        out.push(String::new());
    }
    out.push(pytextwrap::fill(EPILOG, w, "", ""));
    format!("{}\n", out.join("\n"))
}

/// argparse's `parser.error`: usage and message on stderr, exit 2.
fn usage_error(message: &str) -> i32 {
    eprintln!("{}", usage());
    eprintln!("{PROG}: error: {message}");
    2
}

/// `resolve_urls`: --url if given, otherwise every non-blank line of URLs.txt. `Err`
/// carries the exit code: 1 with no file, 0 for an empty one (nothing to do).
pub fn resolve_urls(args: &Args) -> Result<Vec<String>, i32> {
    if let Some(urls) = args.list("url") {
        return Ok(urls.to_vec());
    }
    if !std::path::Path::new(URLS_FILE).exists() {
        error!("{URLS_FILE} not found. Pass targets with --url instead, e.g. --url https://example.onion/file.bin");
        return Err(1);
    }
    let text = match std::fs::read_to_string(URLS_FILE) {
        Ok(t) => t,
        Err(e) => {
            error!("{URLS_FILE}: {e}");
            return Err(1);
        }
    };
    let urls: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    if urls.is_empty() {
        warn!("{URLS_FILE} is empty. Nothing to do.");
        return Err(0);
    }
    Ok(urls)
}

/// `inject_tree_url`: put --url where rvtree expects its URL, the positional after the
/// subcommand (extract takes URL *then* PATH, so this is an insert, not an append).
/// `Err` is a usage error message.
pub fn inject_tree_url(args: &Args, rv_args: &[String]) -> Result<Vec<String>, String> {
    let Some(urls) = args.list("url") else {
        return Ok(rv_args.to_vec());
    };
    if urls.len() > 1 {
        return Err(format!(
            "--mode tree reads one archive per run; --url was given {} times",
            urls.len()
        ));
    }
    if let Some(inline) = tree::rv_target_urls(rv_args).first() {
        return Err(format!(
            "URL given twice: --url {} and {inline} after '--'",
            urls[0]
        ));
    }
    let url = urls[0].clone();
    let Some(sub) = rv_args.first() else {
        return Ok(vec!["list".into(), url]);
    };
    if !crate::config::TREE_SUBCOMMANDS.contains(&sub.as_str()) {
        return Err(format!(
            "--mode tree: the first argument after '--' must be one of {}, not {}",
            crate::config::TREE_SUBCOMMANDS.join(", "),
            argparse::py_repr(sub)
        ));
    }
    let mut out = vec![sub.clone(), url];
    out.extend_from_slice(&rv_args[1..]);
    Ok(out)
}

fn port(n: i64) -> Result<u16, i32> {
    u16::try_from(n).map_err(|_| {
        error!("port must be 0-65535: {n}");
        1
    })
}

/// The program. Returns the exit code.
pub fn main(argv: &[String]) -> i32 {
    // Parsing comes before logging so that --help and --full-help create no log file.
    let (args, rv_args) = match parse(argv) {
        Ok(p) => p,
        Err(Stop::Usage(m)) => return usage_error(&m),
        Err(Stop::Help) => {
            print!("{}", format_help());
            return 0;
        }
        Err(Stop::FullHelp(topic)) => {
            print!("{}", fullhelp::render(topic.as_deref()));
            return 0;
        }
    };

    let result_on_stdout = matches!(args.str("mode"), Some("tree" | "index"));
    if let Err(e) = logging::setup(result_on_stdout) {
        eprintln!("{PROG}: cannot open the log file: {e}");
        return 1;
    }
    info!(
        "Starting OnionAccelerator with job_id={}",
        logging::job_id()
    );

    let mode = args.str("mode").map(str::to_string);
    let farm_action = args.str("farm").map(str::to_string);

    // tree hands its leftovers to rvtree and index hands them to its own action parser;
    // anywhere else a stray argument is a typo.
    if !rv_args.is_empty() && !matches!(mode.as_deref(), Some("tree" | "index")) {
        return usage_error(&format!("unrecognized arguments: {}", rv_args.join(" ")));
    }
    // A question about this program, not about a target: before the mode check.
    if args.flag("list_profiles") {
        return crawl::list_profiles_mode(&args);
    }
    if farm_action.is_some() == mode.is_some() {
        return usage_error("specify exactly one of --farm or --mode");
    }
    if farm_action.is_some() && args.list("url").is_some() {
        return usage_error("--url has no meaning for --farm; it manages proxies, not targets");
    }
    if farm_action.is_some() && args.truthy("stream") {
        return usage_error(
            "--stream has nothing to publish for --farm: it manages Tor daemons and discovers \
             nothing. It applies to --mode crawl, --mode tree and --detect.",
        );
    }
    let backend = farm::select_backend(args.str("farm_backend")).to_string();
    if args.truthy("farm_backend") && farm_action.is_none() {
        return usage_error("--farm-backend only applies to --farm.");
    }
    if farm_action.as_deref() == Some("run") && backend != "process" {
        return usage_error(
            "--farm run needs the process backend: the systemd backend is supervised by systemd \
             itself. Pass --farm-backend process.",
        );
    }
    if args.truthy("farm_tune") && farm_action.as_deref() != Some("up") {
        return usage_error(
            "--farm-tune only applies to '--farm up', which is what writes the torrc; \
             '--farm status' shows the profile each instance runs.",
        );
    }

    let retries = args.int("retries").max(0) as usize;
    let count = args.int("count").max(0) as usize;
    let base_port = match port(args.int("base_port")) {
        Ok(p) => p,
        Err(code) => return code,
    };

    if let Some(action) = farm_action {
        let tune = args.str("farm_tune").unwrap_or("off");
        let timeout = args.int("bootstrap_timeout").max(0) as u64;
        let done = if backend == "process" {
            let mut farm = farm_process::ProcessBackend::default();
            match action.as_str() {
                "up" => farm.up(count, base_port, timeout, tune).map(drop),
                "status" => farm.status(base_port).map(drop),
                "down" => farm.down().map(drop),
                "destroy" => farm.destroy().map(drop),
                _ => farm.run(count, base_port, timeout, tune),
            }
            .map_err(|e| match e {
                farm::FarmError::Failed(m) => {
                    farm::FarmError::Failed(format!("--farm {action}: {m}"))
                }
                exit => exit,
            })
        } else {
            farm::run_farm_action(&farm::SystemHost, &action, count, base_port, timeout, tune)
        };
        match done {
            Ok(()) => {}
            Err(farm::FarmError::Exit(code)) => return code,
            Err(farm::FarmError::Failed(m)) => {
                error!("{m}");
                return 1;
            }
        }
        info!("OnionAccelerator farm action finished.");
        return 0;
    }
    let mode = mode.expect("checked above: --mode or --farm");

    if mode == "index" {
        if args.truthy("stream") {
            return usage_error(
                "--stream has nothing to publish in --mode index: it consumes what other runs \
                 publish. To index a run live, start it with --stream and run '--mode index live \
                 --stream-url URL'.",
            );
        }
        let socks = args.list("socks");
        let hooks = crate::index_mode::IndexHooks::new(
            args.flag("external"),
            args.str("test_url"),
            socks,
            base_port,
            count,
            retries,
            args.int("piece_size") as u64,
            args.flag("fresh"),
            args.int("circuits_per_endpoint").max(1) as usize,
        );
        let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
        let code = index::cli::main(
            &rv_args,
            args.str("index"),
            Some(&hooks),
            &mut out,
            &mut err,
        );
        let _ = std::io::Write::flush(&mut out);
        return code;
    }

    // Tree mode takes its target from --url or the passed-through arguments, never from
    // URLs.txt, and the URL is injected before endpoint resolution so --external still
    // has a liveness target to fall back on.
    if mode == "tree" {
        let rv_args = match inject_tree_url(&args, &rv_args) {
            Ok(a) => a,
            Err(m) => return usage_error(&m),
        };
        if rv_args.is_empty() {
            return usage_error(
                "--mode tree needs a target: either --url, e.g. --mode tree --url \
                 https://example.onion/backup.rar, or rvtree arguments after '--', e.g. -- \
                 list https://example.onion/b.rar",
            );
        }
        let proxies = tree::resolve_tree_endpoints(
            args.flag("external"),
            args.str("test_url"),
            base_port,
            count,
            &tree::tree_urls(&rv_args),
        );
        if proxies.is_empty() {
            return 1;
        }
        let target = {
            let named = tree::rv_target_urls(&rv_args);
            if named.is_empty() {
                tree::tree_urls(&rv_args)
            } else {
                named
            }
        };
        let code = match stream::streaming(&args, "tree", json!(target), None, |sink| {
            tree::tree_mode(&rv_args, &proxies, retries, sink)
        }) {
            Ok(code) => code,
            Err(code) => return code,
        };
        info!("OnionAccelerator tree mode finished (exit {code}).");
        return code;
    }

    if args.truthy("stream") && mode == "speedtest" {
        return usage_error(
            "--stream has nothing to publish in --mode speedtest: it measures proxies and finds \
             and fetches nothing. It applies to --mode crawl, --mode tree, --mode multi, --mode \
             partial and --detect.",
        );
    }

    let urls = match resolve_urls(&args) {
        Ok(u) => u,
        Err(code) => return code,
    };
    let source = if args.list("url").is_some() {
        "--url"
    } else {
        URLS_FILE
    };
    info!(
        "Mode={mode}, total URLs={} (from {source}), job_id={}",
        urls.len(),
        logging::job_id()
    );

    let external = args.flag("external");
    if mode == "crawl" {
        // The crawl resolves its own endpoints: --socks may override, and its fallback ladder
        // differs from the download modes' (see proxies::resolve_crawl_endpoints).
        if !args.flag("detect") {
            if let Some(message) = crawl::max_depth_error(&args) {
                return usage_error(&message);
            }
        }
        let proxies = proxies::resolve_crawl_endpoints(
            args.list("socks"),
            external,
            args.str("test_url"),
            base_port,
            count,
            &urls,
        );
        if proxies.is_empty() {
            error!("No usable proxies available. Aborting.");
            return 1;
        }
        info!(
            "Using {} SOCKS endpoint(s) x {} circuit(s).",
            proxies.len(),
            args.int("circuits_per_endpoint")
        );
        if args.flag("detect") {
            let code = match stream::streaming(&args, "detect", json!(urls), None, |bus| {
                crawl::detect_mode(&urls, &proxies, &args, bus)
            }) {
                Ok(code) => code,
                Err(code) => return code,
            };
            info!("OnionAccelerator detection finished (exit {code}).");
            return code;
        }
        // /status answers with where this run's artefacts are going, so a consumer that sees a
        // gap knows which files to reconcile against.
        let status = crawl::status(urls.clone(), proxies.len(), args.flag("download"));
        let code = match stream::streaming(&args, "crawl", json!(urls), Some(status), |bus| {
            crawl::crawl_mode(&urls, &proxies, &args, bus)
        }) {
            Ok(code) => code,
            Err(code) => return code,
        };
        info!("OnionAccelerator crawl mode finished (exit {code}).");
        return code;
    }

    if mode == "multi" || mode == "partial" {
        let proxies = proxies::resolve_crawl_endpoints(
            args.list("socks"),
            external,
            args.str("test_url"),
            base_port,
            count,
            &urls,
        );
        if proxies.is_empty() {
            error!("No usable proxies available. Aborting.");
            return 1;
        }
        let circuits = args.int("circuits_per_endpoint");
        info!(
            "Using {} SOCKS endpoint(s) x {circuits} circuit(s).",
            proxies.len()
        );
        let plan = download::Plan {
            retries,
            preserve_path: args.flag("preserve_path"),
            piece_size: args.int("piece_size") as u64,
            fresh: args.flag("fresh"),
            circuits_per_endpoint: circuits.max(1) as usize,
            sink: None,
            job_id: Some(logging::job_id().to_string()),
        };
        let results = match stream::streaming(&args, &mode, json!(urls), None, |bus| {
            let sink = bus.cloned().map(|bus| -> crate::engine::Sink {
                std::sync::Arc::new(move |kind, data| {
                    bus.publish(kind, data.clone());
                })
            });
            let plan = download::Plan { sink, ..plan };
            if mode == "multi" {
                download::multi_download_mode(&urls, &proxies, &plan)
            } else {
                download::partial_download_mode(&urls, &proxies, &plan)
            }
        }) {
            Ok(results) => results,
            Err(code) => return code,
        };
        let failed = results.iter().filter(|r| !r.ok).count();
        if failed > 0 {
            error!(
                "OnionAccelerator finished with {failed} of {} file(s) incomplete.",
                results.len()
            );
            return 1;
        }
        info!("OnionAccelerator finished successfully.");
        return 0;
    }

    let proxies = proxies::resolve_proxies(external, &urls, args.str("test_url"));
    if proxies.is_empty() {
        error!("No usable proxies available. Aborting.");
        return 1;
    }
    info!(
        "Using {} proxies ({}).",
        proxies.len(),
        if external {
            "external list"
        } else {
            "local docker"
        }
    );
    if mode == "speedtest" {
        speedtest::speedtest_mode(&urls, &proxies);
    }
    info!("OnionAccelerator finished successfully.");
    0
}
