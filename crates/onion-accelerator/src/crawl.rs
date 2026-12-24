//! Crawl mode, `--detect` and `--list-profiles`: the reference's crawl_mode, detect_mode
//! and list_profiles_mode around the `crawler` crate.

use crate::cli::argparse::Value as Opt;
use crate::cli::Args;
use crate::config::{DOWNLOAD_DIR, URLS_FILE};
use crate::download::{multi_download_mode, Plan};
use crate::engine::Sink as EngineSink;
use crate::farm_process;
use crate::interrupt;
use crate::logging::job_id;
use crate::proxies::user_agents;
use crawler::config::{CRAWLS_DIR, STATS_FILE, URLS_FILE as CRAWL_URLS_FILE};
use crawler::crawl::{crawl, detect_targets, Interrupts, RunOptions, Stopper};
use crawler::job::Sink;
use crawler::listing::{describe, detect::Finding, load_profiles, render, ListingEngine};
use crawler::CrawlConfig;
use eventstream::server::StatusFn;
use eventstream::{EventBus, RUN_STOP};
use log::{debug, error, info, warn};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// The `--templates` directories, in the order given.
pub fn templates(args: &Args) -> Vec<String> {
    args.list("templates")
        .map(<[String]>::to_vec)
        .unwrap_or_default()
}

/// `--list-profiles`: print the listing templates and exit. Reachable without a target
/// and without touching the network.
pub fn list_profiles_mode(args: &Args) -> i32 {
    let profiles = match load_profiles(&templates(args)) {
        Ok(p) => p,
        Err(e) => {
            error!("Cannot load listing templates: {e}");
            return 1;
        }
    };
    println!("{}", describe(&profiles));
    println!(
        "\n{} template(s). Crawl with --profile NAME, or run --detect against a target to be \
         told which one fits.",
        profiles.len()
    );
    0
}

// ------------------------------------------------------------ the command line's values

/// Python's `shlex.quote`: a word of safe characters goes bare; anything else goes in single
/// quotes, with each quote written as `'"'"'`. Used where a line of advice has to be pasted
/// into a shell and survive it.
pub fn shell_quote(word: &str) -> String {
    if word.is_empty() {
        return "''".into();
    }
    let safe = word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || "@%+=:,./-".contains(c));
    if safe {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

/// Python's `os.path.abspath`: the working directory joined on, then normalised.
pub fn abspath(path: &str) -> String {
    if path.starts_with('/') {
        return pycompat::normpath(path);
    }
    let cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    pycompat::normpath(&format!("{cwd}/{path}"))
}

/// Where this job's crawl artefacts go. One definition, because /status hands this path to a
/// consumer as the thing to reconcile a gap against.
pub fn crawl_out_dir() -> String {
    format!("{CRAWLS_DIR}/{}", job_id())
}

/// An integer option as the reference's argparse gives it: `None` when it was not given.
fn int_opt(args: &Args, dest: &str) -> Option<i64> {
    match args.get(dest) {
        Some(Opt::Int(n)) => Some(*n),
        _ => None,
    }
}

fn float_or(args: &Args, dest: &str, default: f64) -> f64 {
    match args.get(dest) {
        Some(Opt::Float(f)) => *f,
        _ => default,
    }
}

/// `--max-depth` below zero admits nothing at all, not even the seeds. The reference would
/// log a rejection per seed and finish with nothing crawled; refusing it up front is the
/// same outcome said once.
pub fn max_depth_error(args: &Args) -> Option<String> {
    match int_opt(args, "max_depth") {
        Some(n) if n < 0 => Some("--max-depth must be 0 or more".into()),
        _ => None,
    }
}

/// The run's configuration from the command line: `CrawlConfig` in `crawl_mode`.
///
/// Err is the reference's message for a bad --include or --exclude pattern.
pub fn crawl_config(args: &Args, urls: &[String], out_dir: &str) -> Result<CrawlConfig, String> {
    let include = CrawlConfig::compile_filter(args.str("include"))
        .map_err(|e| format!("Bad --include/--exclude regex: {e}"))?;
    let exclude = CrawlConfig::compile_filter(args.str("exclude"))
        .map_err(|e| format!("Bad --include/--exclude regex: {e}"))?;
    let mut config = CrawlConfig::new(urls.to_vec());
    config.max_depth = int_opt(args, "max_depth").map(|n| n.max(0) as usize);
    config.order = args.str("order").unwrap_or("bfs").to_string();
    // The reference treats 0 as "use one per circuit" and a negative count as one worker.
    config.workers = int_opt(args, "workers").map(|n| if n < 0 { 1 } else { n as usize });
    config.circuits_per_endpoint = args.int("circuits_per_endpoint").max(0) as usize;
    config.per_host = args.int("per_host").max(0) as usize;
    config.retries = args.int("retries").max(0) as usize;
    // Zero means "none", as in the reference, where a falsy number is no number. A negative page
    // budget stops at the first directory, as the reference does: it is always reached.
    // A negative switch point is never reached, so it is no switch at all.
    config.max_pages = int_opt(args, "max_pages")
        .filter(|n| *n != 0)
        .map(|n| n.max(1) as usize);
    config.time_budget = match args.get("time_budget") {
        Some(Opt::Float(f)) => Some(*f),
        _ => None,
    };
    config.max_page_bytes = args.int("max_page_bytes").max(0) as usize;
    config.connect_timeout = float_or(args, "connect_timeout", config.connect_timeout);
    config.read_timeout = float_or(args, "read_timeout", config.read_timeout);
    config.total_timeout = float_or(args, "total_timeout", config.total_timeout);
    config.allow_offsite = args.flag("allow_offsite");
    config.include = include;
    config.exclude = exclude;
    config.switch_after = int_opt(args, "switch_after")
        .filter(|n| *n > 0)
        .map(|n| n as usize);
    config.download = args.flag("download");
    config.resume = args.str("resume").map(String::from);
    config.profile = args.str("profile").map(String::from);
    config.templates = templates(args);
    config.stream_bodies = args.flag("stream_bodies");
    config.stream_body_bytes = args.int("stream_body_bytes").max(0) as usize;
    config.out_dir = out_dir.to_string();
    config.job_id = job_id().to_string();
    Ok(config)
}

/// The configuration `--detect` runs with: the seeds and the fetch settings, nothing about
/// where a crawl's files would go.
fn detect_config(args: &Args, urls: &[String]) -> CrawlConfig {
    let mut config = CrawlConfig::new(urls.to_vec());
    config.circuits_per_endpoint = args.int("circuits_per_endpoint").max(0) as usize;
    config.max_page_bytes = args.int("max_page_bytes").max(0) as usize;
    config.connect_timeout = float_or(args, "connect_timeout", config.connect_timeout);
    config.read_timeout = float_or(args, "read_timeout", config.read_timeout);
    config.total_timeout = float_or(args, "total_timeout", config.total_timeout);
    config.allow_offsite = args.flag("allow_offsite");
    config.profile = args.str("profile").map(String::from);
    config.templates = templates(args);
    config.job_id = job_id().to_string();
    config
}

// ------------------------------------------------------------ the event stream's hooks

/// The crawler's sink: every record is published as it is written, unchanged.
fn crawler_sink(bus: &Arc<EventBus>) -> Sink {
    let bus = Arc::clone(bus);
    Arc::new(move |kind: &str, data: &Value| -> Result<(), String> {
        bus.publish(kind, data.clone());
        Ok(())
    })
}

/// The download engine's sink, which cannot fail.
fn engine_sink(bus: &Arc<EventBus>) -> EngineSink {
    let bus = Arc::clone(bus);
    Arc::new(move |kind: &str, data: &Value| {
        bus.publish(kind, data.clone());
    })
}

/// `/status` for a crawl: where its artefacts are going, so a consumer that sees a gap knows which
/// files to reconcile against.
pub fn status(urls: Vec<String>, endpoints: usize, download: bool) -> StatusFn {
    Box::new(move || -> Result<Value, String> {
        Ok(json!({
            "job_id": job_id(),
            "seeds": urls,
            "endpoints": endpoints,
            "out_dir": abspath(&crawl_out_dir()),
            "download": download,
        }))
    })
}

/// How a held run hears a signal: through the binary's one handler.
fn interrupts() -> Interrupts {
    // Installed here as well as in main, so a run that is driven from a library still listens.
    interrupt::install();
    Arc::new(|stop: Stopper| -> Box<dyn Send> {
        Box::new(interrupt::hold(move |sig: i32| stop(sig)))
    })
}

fn run_options(
    proxies: &[String],
    sink: Option<Sink>,
    interrupts: Option<Interrupts>,
) -> RunOptions {
    RunOptions {
        endpoints: proxies.to_vec(),
        user_agents: user_agents(),
        direct: false,
        sink,
        interrupts,
    }
}

// ------------------------------------------------------------ the modes

/// `--detect`: one request per seed, then say what the target is. Returns an exit code.
pub fn detect_mode(
    urls: &[String],
    proxies: &[String],
    args: &Args,
    sink: Option<&Arc<EventBus>>,
) -> i32 {
    let config = detect_config(args, urls);
    // Built before the fetch, so an unknown --profile is refused without a request.
    let engine = match ListingEngine::build(
        config.profile.as_deref(),
        &config.templates,
        config.allow_offsite,
    ) {
        Ok(e) => e,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };
    let options = run_options(proxies, None, None);
    let results = match detect_targets(&engine, &config, &options) {
        Ok(r) => r,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };

    // The command --detect prints has to be one that runs. A profile loaded from --templates
    // does not exist without it, so the flag has to travel with the advice.
    let extra_flags: String = config
        .templates
        .iter()
        .map(|d| format!(" --templates {}", shell_quote(d)))
        .collect();

    let mut matched = 0usize;
    for (seed, findings) in &results {
        println!();
        println!("{}", render(findings, seed, &extra_flags));
        let usable = findings.iter().any(Finding::usable);
        matched += usize::from(usable);
        if let Some(bus) = sink {
            bus.publish(
                "detect.result",
                json!({
                    "seed": seed,
                    "usable": usable,
                    "findings": findings.iter().map(finding_record).collect::<Vec<_>>(),
                }),
            );
        }
    }
    if let Some(bus) = sink {
        bus.publish(
            RUN_STOP,
            json!({"mode": "detect", "seeds": results.len(), "matched": matched,
                   "stopped_because": "finished"}),
        );
    }
    if matched > 0 {
        0
    } else {
        1
    }
}

/// One profile's verdict, as a `detect.result` finding.
fn finding_record(f: &Finding) -> Value {
    json!({
        "profile": f.profile.name,
        "score": crawler::report::py_round(f.score, 3),
        "entries": f.entries,
        "directories": f.directories,
        "files": f.files,
        "is_index": f.is_index,
        "usable": f.usable(),
        "probed": f.probed,
        "error": f.error,
    })
}

/// Run one crawl, then optionally download everything it found. Returns an exit code.
pub fn crawl_mode(
    urls: &[String],
    proxies: &[String],
    args: &Args,
    sink: Option<&Arc<EventBus>>,
) -> i32 {
    let out_dir = crawl_out_dir();
    let config = match crawl_config(args, urls, &out_dir) {
        Ok(c) => c,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };

    // Without a consumer the crawler takes its path with no sink at all: no call per record.
    let options = run_options(proxies, sink.map(crawler_sink), Some(interrupts()));
    let (stats, file_urls) = match crawl(&config, &options) {
        Ok(done) => done,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };
    // Where an endpoint is an instance of the process farm, its tor can say how many circuits
    // it held. Best effort: it is telemetry, and never costs the run its exit code.
    if let Err(e) = farm_process::annotate_stats(&Path::new(&out_dir).join(STATS_FILE), proxies) {
        debug!("no circuit counts for stats.json: {e}");
    }

    let mut downloaded = 0usize;
    let code = manifest_and_download(
        args,
        &out_dir,
        proxies,
        &stats,
        &file_urls,
        sink,
        &mut downloaded,
    );
    // Held until the run is entirely over, download included: a consumer told the run ended
    // while the job is still working cannot tell a finished run from one that died.
    if let Some(bus) = sink {
        bus.publish(
            RUN_STOP,
            json!({
                "mode": "crawl",
                "out_dir": abspath(&out_dir),
                "stopped_because": stats["stopped_because"],
                "totals": stats["totals"],
                "elapsed_s": stats["elapsed_s"],
                "files": file_urls.len(),
                "downloaded": downloaded,
            }),
        );
    }
    code
}

/// What crawl mode does once the crawl has written its report: point at the manifest, and with
/// --download, fetch what it found.
fn manifest_and_download(
    args: &Args,
    out_dir: &str,
    proxies: &[String],
    stats: &Value,
    file_urls: &[String],
    sink: Option<&Arc<EventBus>>,
    downloaded: &mut usize,
) -> i32 {
    info!(
        "Crawl manifest: {} ({} file URL(s) in {CRAWL_URLS_FILE})",
        abspath(out_dir),
        file_urls.len()
    );

    if !args.flag("download") {
        if !file_urls.is_empty() {
            // --preserve-path is not optional advice here: a crawl manifest addresses a whole
            // tree, and without it every same-named file lands on one path.
            info!(
                "Feed them to a download run with: cp {} {URLS_FILE} && onion-accelerator \
                 --mode multi --preserve-path",
                Path::new(out_dir).join(CRAWL_URLS_FILE).display()
            );
        }
        let directories = stats
            .pointer("/totals/directories")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return if directories > 0 { 0 } else { 1 };
    }

    if file_urls.is_empty() {
        warn!("--download was given but the crawl found no files.");
        return 0;
    }

    // A separate, sequential phase on purpose: the download stack is threads over the same Tor
    // daemons, and running it alongside the crawl would put two load patterns on them at once.
    info!(
        "Downloading {} discovered file(s) into {DOWNLOAD_DIR}/ ...",
        file_urls.len()
    );
    let plan = Plan {
        retries: args.int("retries").max(0) as usize,
        preserve_path: true,
        piece_size: args.int("piece_size").max(0) as u64,
        fresh: args.flag("fresh"),
        circuits_per_endpoint: args.int("circuits_per_endpoint").max(1) as usize,
        sink: sink.map(engine_sink),
        job_id: Some(job_id().to_string()),
    };
    multi_download_mode(file_urls, proxies, &plan);
    *downloaded = file_urls.len();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_matches_python_shlex() {
        for (word, quoted) in [
            ("", "''"),
            ("templates/x.toml", "templates/x.toml"),
            ("a b", "'a b'"),
            ("it's", "'it'\"'\"'s'"),
            ("$HOME;rm", "'$HOME;rm'"),
            ("a-b_c@d%e+f=g:h,i", "a-b_c@d%e+f=g:h,i"),
        ] {
            assert_eq!(shell_quote(word), quoted, "{word:?}");
        }
    }

    #[test]
    fn abspath_joins_the_working_directory_and_normalises() {
        let cwd = std::env::current_dir().unwrap();
        let joined = abspath("crawls/./x/../y");
        assert_eq!(joined, format!("{}/crawls/y", cwd.display()));
        assert_eq!(abspath("/a//b/"), "/a/b");
    }

    #[test]
    fn the_crawl_output_directory_is_under_the_crawls_directory_and_the_job() {
        assert!(crawl_out_dir().starts_with("crawls/"));
    }
}
