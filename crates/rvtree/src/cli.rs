//! Command line front-end.

use crate::archive::{self, Archive, ListOptions};
use crate::budget::{self, Budget, Limits, MIB};
use crate::error::{Error, Result};
use crate::fileio::ReadAt;
use crate::formats::{detect, rar};
use crate::logging;
use crate::model::Entry;
use crate::progress::{self, Reporter};
use crate::render;
use crate::sink::{self, Sink, EVENT_DONE, EVENT_ENTRY, EVENT_OPEN};
use crate::transport::probe::probe;
use crate::transport::{
    load_user_agents, PoolOptions, Transport, Verify, DEFAULT_PROXY, DEFAULT_UA,
};
use crate::util::{hb, human_bytes, now_iso, thousands};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const DESCRIPTION: &str = "List or extract from very large remote archives over Tor, without \
downloading them. Each supported format keeps its metadata somewhere a handful of HTTP Range \
requests can reach, so a 100 GB archive costs kilobytes to read.";

/// What each return value of `run` means, written down once so the help text and the
/// README quote the same wording.
pub const EXIT_CODES: [(i32, &str); 6] = [
    (0, "success"),
    (1, "the archive or the transfer failed — unreachable, unreadable, unparseable"),
    (2, "bad arguments, or a proxy setting that would leak the target hostname"),
    (
        3,
        "refused pending your decision — a limit reached, an output file that\n       exists, a single-block .xz, a server with no\n       ranges, \
         or an extraction over --max-fetch. Re-run with --force,\n       --spool, or a higher --max-fetch",
    ),
    (4, "encrypted headers: the file list itself needs the password"),
    (130, "interrupted (Ctrl-C)"),
];

/// The modes, in the order the reference lists them.
pub const MODES: [(&str, &str); 3] = [
    ("list", "list the archive's file tree"),
    ("extract", "write one member's bytes"),
    ("probe", "report server capabilities and archive shape"),
];

const EXAMPLES: &str = "\
Examples
  rvtree probe   https://example.onion/backup.tar.xz
      Start here. About 65 KiB, and it says whether the job ahead is cheap.

  rvtree list    https://example.onion/backup.tar.xz
  rvtree list    https://example.onion/big.tar.xz -f ndjson > tree.ndjson
      ndjson streams entries as they are found, so an interrupted run keeps what
      it had.

  rvtree list    https://example.onion/big.tar.xz --limit-blocks 4
      Sample a huge archive by reading only its first four xz blocks.

  rvtree extract https://example.onion/backup.tar.xz etc/hosts -o hosts
  rvtree list    http://127.0.0.1:8000/a.zip --proxy none
      Direct connection, no Tor — for local testing.

  rvtree list    https://example.onion/big.tar.xz -v
  rvtree list    https://example.onion/big.tar.xz -vv --log-file rv.log
      Show the pipeline while it runs; -vv adds one line per range request.
";

fn after_help() -> String {
    let codes: String = EXIT_CODES
        .iter()
        .map(|(code, text)| format!("  {code:<4} {text}\n"))
        .collect();
    format!("{EXAMPLES}\nExit codes\n{codes}")
}

#[derive(Parser, Debug)]
#[command(
    name = "rvtree",
    version,
    about = DESCRIPTION,
    after_help = after_help(),
    disable_help_subcommand = true,
    arg_required_else_help = false
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// list the archive's file tree
    #[command(
        after_help = "Examples\n  rvtree list https://example.onion/backup.tar.xz\n  \
        rvtree list https://example.onion/big.tar.xz -f ndjson > tree.ndjson\n  \
        rvtree list https://example.onion/big.tar.xz --limit-blocks 4 -v\n"
    )]
    List(ListArgs),
    /// write one member's bytes
    #[command(
        after_help = "Examples\n  rvtree extract https://example.onion/backup.tar.xz etc/hosts -o hosts\n  \
        rvtree extract https://example.onion/backup.7z big.iso --max-fetch 512\n"
    )]
    Extract(ExtractArgs),
    /// report server capabilities and archive shape
    #[command(
        after_help = "Examples\n  rvtree probe https://example.onion/backup.tar.xz --multirange\n"
    )]
    Probe(ProbeArgs),
    /// show this reference, or one mode's options
    Help {
        /// list | extract | probe
        #[arg(value_name = "MODE", value_parser = ["list", "extract", "probe"])]
        topic: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Shape {
    Tree,
    Long,
    Json,
    Ndjson,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum When {
    Auto,
    Always,
    Never,
}

impl When {
    fn as_str(self) -> &'static str {
        match self {
            When::Auto => "auto",
            When::Always => "always",
            When::Never => "never",
        }
    }
}

#[derive(Args, Debug, Clone)]
struct Common {
    /// SOCKS proxy (default: socks5h://127.0.0.1:9150). Use 'none' for a direct
    /// connection. socks5:// is refused because it resolves DNS locally.
    #[arg(long, value_name = "URL", default_value = DEFAULT_PROXY, help_heading = "connection options")]
    proxy: String,
    /// Number of isolated Tor circuits to fetch over (default: 4). Measured gain flattens past ~6.
    #[arg(
        long,
        value_name = "N",
        default_value_t = 4,
        help_heading = "connection options"
    )]
    circuits: usize,
    /// Comma-separated SOCKS5 endpoints, host:port[,host:port...]. Each is treated as an
    /// independent Tor daemon and gets its own circuits. Overrides --proxy.
    #[arg(long, value_name = "LIST", help_heading = "connection options")]
    endpoints: Option<String>,
    /// Read endpoints from this file, one per line; blank lines and # comments are skipped.
    #[arg(long, value_name = "PATH", help_heading = "connection options")]
    endpoint_file: Option<PathBuf>,
    /// Circuits to open on each endpoint (default: 1). Total lanes is this times the number of endpoints.
    #[arg(
        long,
        value_name = "N",
        default_value_t = 1,
        help_heading = "connection options"
    )]
    circuits_per_endpoint: usize,
    /// Copies of a small (under 64 KiB) range to race across endpoints, keeping the first
    /// answer (default: 3; 1 disables). Bulk reads are never duplicated.
    #[arg(
        long,
        value_name = "N",
        default_value_t = 3,
        help_heading = "connection options"
    )]
    hedge: usize,
    /// Walk a RAR or plain tar header chain with this many walkers at once (default: one
    /// per lane; 1 walks serially).
    #[arg(long, value_name = "N", help_heading = "connection options")]
    walkers: Option<usize>,
    /// Tab-separated file whose first column is a User-Agent. One is pinned per endpoint.
    #[arg(long, value_name = "PATH", help_heading = "connection options")]
    user_agents: Option<String>,
    /// Per-request read timeout (default: 120)
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 120,
        help_heading = "connection options"
    )]
    timeout: u64,
    /// Retries per range request (default: 3)
    #[arg(
        long,
        value_name = "N",
        default_value_t = 3,
        help_heading = "connection options"
    )]
    retries: usize,

    /// Verify TLS certificates. Off by default: an onion address already authenticates
    /// the service. Worth passing for clearnet hosts, where the exit node is untrusted.
    #[arg(long, help_heading = "tls options")]
    verify_tls: bool,
    /// Verify TLS against this CA bundle, for a private or self-signed CA (implies --verify-tls)
    #[arg(long, value_name = "PATH", help_heading = "tls options")]
    ca_bundle: Option<PathBuf>,

    /// Force the archive format instead of detecting it: auto | zip | 7z | tar | xz |
    /// tar.xz | rar (default: auto). Unrelated to -f/--format, which is the output shape.
    #[arg(
        long,
        value_name = "TYPE",
        default_value = "auto",
        value_parser = ["auto", "zip", "7z", "tar", "xz", "tar.xz", "rar"],
        help_heading = "format options"
    )]
    archive_type: String,

    /// Range requests in one run (default: 250000)
    #[arg(
        long,
        value_name = "N",
        default_value_t = budget::DEFAULT_MAX_REQUESTS,
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "limits"
    )]
    max_requests: u64,
    /// Size of any single header, index or directory (default: 256 MiB)
    #[arg(
        long,
        value_name = "MiB",
        default_value_t = budget::DEFAULT_MAX_METADATA / MIB,
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "limits"
    )]
    max_metadata: u64,
    /// Members in one archive (default: 2000000)
    #[arg(
        long,
        value_name = "N",
        default_value_t = budget::DEFAULT_MAX_ENTRIES,
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "limits"
    )]
    max_entries: u64,
    /// Decompressed size of an extracted member, and of any one xz block (default: 1024 MiB)
    #[arg(
        long,
        value_name = "MiB",
        default_value_t = budget::DEFAULT_MAX_OUTPUT / MIB,
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "limits"
    )]
    max_output: u64,

    /// If the server refuses byte ranges, stream the whole entity to FILE and read the
    /// archive from there. FILE is kept, and an existing one of the right size is reused.
    #[arg(long, value_name = "FILE", help_heading = "rangeless servers")]
    spool: Option<PathBuf>,
    /// Same as --spool, into a temporary file that is deleted afterwards.
    #[arg(long, help_heading = "rangeless servers")]
    spool_temp: bool,

    /// Suppress the summary line and the progress bar
    #[arg(short, long, help_heading = "diagnostics")]
    quiet: bool,
    /// Say what is happening, on stderr. -v names each stage; -vv adds one line per range request.
    #[arg(short, long, action = clap::ArgAction::Count, help_heading = "diagnostics")]
    verbose: u8,
    /// Everything -vv shows, plus timings and thread names.
    #[arg(long, help_heading = "diagnostics")]
    debug: bool,
    /// Live progress bar on stderr (default: auto, which draws one for a terminal).
    #[arg(long, value_enum, default_value_t = When::Auto, help_heading = "diagnostics")]
    progress: When,
    /// Also write the full debug log here, whatever -v says.
    #[arg(long, value_name = "PATH", help_heading = "diagnostics")]
    log_file: Option<String>,
}

#[derive(Args, Debug)]
struct ListArgs {
    /// URL of the remote archive
    #[arg(value_name = "URL")]
    url: String,
    /// Output shape: tree | long | json | ndjson (default: tree). ndjson streams entries as they are found.
    #[arg(short = 'f', long = "format", value_name = "SHAPE", value_enum, default_value_t = Shape::Tree)]
    format: Shape,
    /// Stop after this many entries
    #[arg(long, value_name = "N")]
    limit: Option<u64>,
    /// Only read the first N xz blocks
    #[arg(long, value_name = "N")]
    limit_blocks: Option<usize>,
    /// Proceed even when the archive has no random access (single-block .xz)
    #[arg(long)]
    force: bool,
    /// Omit sizes from tree output
    #[arg(long)]
    no_size: bool,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct ExtractArgs {
    /// URL of the remote archive
    #[arg(value_name = "URL")]
    url: String,
    /// Member path inside the archive
    #[arg(value_name = "PATH")]
    path: String,
    /// Write here instead of stdout
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Download more than --max-fetch, and replace the output file if it exists
    #[arg(long)]
    force: bool,
    /// Refuse an extraction that would download more than this (default: 64 MiB)
    #[arg(long, value_name = "MiB", default_value_t = 64)]
    max_fetch: u64,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Debug)]
struct ProbeArgs {
    /// URL of the remote archive
    #[arg(value_name = "URL")]
    url: String,
    /// Also test multipart/byteranges
    #[arg(long)]
    multirange: bool,
    #[command(flatten)]
    common: Common,
}

/// Endpoints from --endpoints and --endpoint-file, in the order given.
fn endpoints(c: &Common) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    if let Some(list) = &c.endpoints {
        out.extend(
            list.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
        );
    }
    if let Some(path) = &c.endpoint_file {
        let text = std::fs::read_to_string(path)?;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if !line.is_empty() {
                out.push(line.to_string());
            }
        }
    }
    Ok(out)
}

fn verify_of(c: &Common) -> Verify {
    match (&c.ca_bundle, c.verify_tls) {
        (Some(p), _) => Verify::CaBundle(p.clone()),
        (None, true) => Verify::On,
        (None, false) => Verify::Off,
    }
}

/// Pick a transport: pooled when endpoints were named, the single-proxy one otherwise.
fn build_transport(c: &Common) -> Result<Transport> {
    let verify = verify_of(c);
    let timeout = (Duration::from_secs(60), Duration::from_secs(c.timeout));
    let eps = endpoints(c)?;
    if eps.is_empty() {
        return Transport::classic(
            Some(&c.proxy),
            c.circuits,
            DEFAULT_UA,
            timeout,
            c.retries,
            verify,
        );
    }
    let user_agents = match &c.user_agents {
        Some(path) => Some(load_user_agents(path)?),
        None => None,
    };
    Transport::pooled(PoolOptions {
        endpoints: eps,
        circuits_per_endpoint: c.circuits_per_endpoint,
        user_agents,
        timeout,
        retries: c.retries,
        verify,
        hedge: c.hedge,
        ..Default::default()
    })
}

/// Would this run write payload to the same terminal the bar wants?
fn payload_goes_to_terminal(cmd: &Command) -> bool {
    if !std::io::stdout().is_terminal() {
        return false;
    }
    match cmd {
        Command::Probe(_) => true,
        Command::List(a) => a.format == Shape::Ndjson,
        Command::Extract(a) => a.output.is_none(),
        Command::Help { .. } => false,
    }
}

fn common(cmd: &Command) -> Option<&Common> {
    match cmd {
        Command::List(a) => Some(&a.common),
        Command::Extract(a) => Some(&a.common),
        Command::Probe(a) => Some(&a.common),
        Command::Help { .. } => None,
    }
}

/// Run one rvtree invocation and return its exit code.
///
/// `transport` lets an embedder — OnionAccelerator's `--mode tree` — hand in a transport
/// built over its own proxy fleet. `sink` receives each member as it is walked, so a
/// listing that takes an hour can be grepped while it runs. Stdout is unaffected: a sink
/// is an addition to the chosen `--format`, never a replacement for it.
pub fn run<I, T>(argv: I, transport: Option<Transport>, sink: Option<&dyn Sink>) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = match Cli::try_parse_from(argv) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return match e.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
                _ => 2,
            };
        }
    };
    let Some(cmd) = cli.command else {
        let _ = Cli::command().write_help(&mut std::io::stderr());
        return 2;
    };
    if let Command::Help { topic } = &cmd {
        let mut root = Cli::command();
        let help = match topic {
            Some(t) => root
                .find_subcommand_mut(t)
                .map(|c| c.render_help().to_string())
                .unwrap_or_default(),
            None => root.render_help().to_string(),
        };
        print!("{help}");
        return 0;
    }
    let c = common(&cmd)
        .expect("every mode but help has common options")
        .clone();

    let when = if payload_goes_to_terminal(&cmd) && c.progress == When::Auto {
        "never"
    } else {
        c.progress.as_str()
    };
    let reporter = progress::make(when, c.quiet);
    let _active = progress::activate(reporter.clone());
    if let Err(e) = logging::setup(c.verbose, c.quiet, c.debug, c.log_file.as_deref()) {
        log::error!("{e}");
        return 2;
    }
    let transport = match transport {
        Some(t) => t,
        None => match build_transport(&c) {
            Ok(t) => t,
            Err(e) => {
                log::error!("{e}");
                return 2;
            }
        },
    };
    reporter.attach(&transport);
    let result = match &cmd {
        Command::List(a) => cmd_list(a, &transport, &reporter, sink),
        Command::Extract(a) => cmd_extract(a, &transport, &reporter),
        Command::Probe(a) => cmd_probe(a, &transport),
        Command::Help { .. } => Ok(0),
    };
    reporter.close();
    match result {
        Ok(code) => code,
        Err(e) => {
            log::error!("{e}");
            e.exit_code()
        }
    }
}

fn open(url: &str, c: &Common, transport: &Transport) -> Result<Archive> {
    let fmt = (c.archive_type != "auto").then_some(c.archive_type.as_str());
    archive::open_archive(
        transport,
        url,
        fmt,
        c.spool.as_deref(),
        c.spool.is_some() || c.spool_temp,
        Budget::new(Limits {
            max_requests: c.max_requests,
            max_metadata: c.max_metadata.saturating_mul(MIB),
            max_entries: c.max_entries,
            max_output: c.max_output.saturating_mul(MIB),
        }),
    )
}

fn walkers(c: &Common, transport: &Transport) -> usize {
    match c.walkers {
        Some(n) => n.max(1),
        None => transport.lanes_hint().max(1),
    }
}

fn io(e: std::io::Error) -> Error {
    Error::Io(e)
}

fn cmd_list(
    a: &ListArgs,
    transport: &Transport,
    reporter: &Arc<Reporter>,
    sink: Option<&dyn Sink>,
) -> Result<i32> {
    let mut arc = open(&a.url, &a.common, transport)?;
    let fmt = arc.fmt.clone();
    let size = arc.size();
    if let Some(s) = sink {
        // Published before the walk starts: opening over Tor is itself minutes of work,
        // and a consumer that hears the format and size knows the run got that far.
        sink::publish(
            s,
            EVENT_OPEN,
            &json!({
                "url": a.url,
                "format": fmt,
                "format_name": detect::describe(&fmt),
                "size": size,
                "at": now_iso(),
            }),
        );
    }
    let opts = ListOptions {
        force: a.force,
        circuits: a.common.circuits,
        limit: a.limit,
        limit_blocks: a.limit_blocks,
        segments: walkers(&a.common, transport),
    };
    let listing = archive::list_archive(&mut arc, &opts)?;
    let walk_source = listing.walk_source;
    let mut started = false;
    let mut entries = listing.entries;
    // Count entries as they stream past, announcing the walk when it truly starts: the
    // stream is lazy, so the work begins on the first pull, not when listing returned.
    let mut pull = || -> Option<Result<Entry>> {
        if !started {
            started = true;
            reporter.stage("walk", detect::describe(&fmt));
            if let Some((pos, total)) = &walk_source {
                let pos = pos.clone();
                reporter.track_bytes(
                    Box::new(move || pos.load(std::sync::atomic::Ordering::Relaxed)),
                    *total,
                );
            }
        }
        let item = entries.next()?;
        if let Ok(e) = &item {
            reporter.entry();
            if let Some(s) = sink {
                sink::publish(s, EVENT_ENTRY, &e.as_dict());
            }
        }
        Some(item)
    };

    let stdout = std::io::stdout();
    let (count, total) = if a.format == Shape::Ndjson {
        let mut out = stdout.lock();
        let mut count = 0u64;
        while let Some(item) = pull() {
            render::ndjson_line(&item?, &mut out).map_err(io)?;
            count += 1;
        }
        (count, None)
    } else {
        let mut items = Vec::new();
        while let Some(item) = pull() {
            items.push(item?);
        }
        let count = items.len() as u64;
        let total: u64 = items.iter().map(|e| e.size).sum();
        // Nothing may reach stdout while the bar owns the bottom of the terminal.
        reporter.close();
        let shape = match a.format {
            Shape::Tree => "tree",
            Shape::Long => "long",
            Shape::Json => "json",
            Shape::Ndjson => "ndjson",
        };
        reporter.stage("render", shape);
        let mut out = std::io::BufWriter::new(stdout.lock());
        match a.format {
            Shape::Tree => render::render_tree(&items, &mut out, !a.no_size),
            Shape::Long => render::render_long(&items, &mut out),
            _ => render::render_json(
                &items,
                &mut out,
                Some(json!({
                    "url": a.url,
                    "format": fmt,
                    "entries": count,
                    "total_size": total,
                    "bytes_fetched": transport.bytes_fetched(),
                    "requests": transport.requests_made(),
                })),
            ),
        }
        .and_then(|()| out.flush())
        .map_err(io)?;
        (count, Some(total))
    };
    reporter.close();

    if let Some(s) = sink {
        sink::publish(
            s,
            EVENT_DONE,
            &json!({
                "url": a.url,
                "format": fmt,
                "entries": count,
                "total_size": total,
                "bytes_fetched": transport.bytes_fetched(),
                "requests": transport.requests_made(),
                "at": now_iso(),
            }),
        );
    }
    if !a.common.quiet && a.format != Shape::Json {
        let fetched = transport.bytes_fetched();
        let pct = if size > 0 {
            fetched as f64 / size as f64 * 100.0
        } else {
            0.0
        };
        let uncompressed = total
            .map(|t| format!(", {} uncompressed", hb(t)))
            .unwrap_or_default();
        eprintln!(
            "\n{}: {} entries{uncompressed} | fetched {} of {} ({pct:.3}%) in {} requests",
            detect::describe(&fmt),
            thousands(count),
            hb(fetched),
            hb(size),
            transport.requests_made()
        );
    }
    Ok(0)
}

/// Where `-o` points. The name appears only once the member is whole and checked.
struct Output {
    path: PathBuf,
    /// A device or a pipe has no "already there" and cannot be renamed over.
    special: bool,
    exists: bool,
}

impl Output {
    fn new(path: &Path) -> Output {
        let special = path.starts_with("/dev") || (path.exists() && !path.is_file());
        Output {
            path: path.to_path_buf(),
            special,
            exists: !special && path.symlink_metadata().is_ok(),
        }
    }

    fn write(&self, copy: &mut dyn FnMut(&mut dyn Write) -> Result<()>) -> Result<()> {
        if self.special {
            let mut file = std::fs::OpenOptions::new().write(true).open(&self.path)?;
            return copy(&mut file);
        }
        let mut partial = self.path.clone().into_os_string();
        partial.push(format!(".{}.partial", std::process::id()));
        let mut file = std::fs::File::create_new(&partial)?;
        let done = copy(&mut file).and_then(|()| Ok(std::fs::rename(&partial, &self.path)?));
        if done.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        done
    }
}

fn cmd_extract(a: &ExtractArgs, transport: &Transport, reporter: &Arc<Reporter>) -> Result<i32> {
    let target = a.output.as_deref().map(Output::new);
    if let Some(target) = target.as_ref().filter(|t| t.exists && !a.force) {
        log::error!(
            "{} already exists. Re-run with --force to replace it.",
            target.path.display()
        );
        return Ok(3);
    }
    let mut arc = open(&a.url, &a.common, transport)?;
    reporter.stage("locate", &a.path);
    let cost = archive::extraction_cost(&mut arc, &a.path)?;
    if cost > a.max_fetch.saturating_mul(MIB) && !a.force {
        log::error!(
            "extracting {} requires downloading {}, over the {} MiB limit. Re-run with --force or raise --max-fetch.",
            crate::util::py_repr(&a.path),
            hb(cost),
            a.max_fetch
        );
        return Ok(3);
    }
    // The only bar with an exact denominator: the cost is known before a byte moves.
    let baseline = transport.bytes_fetched();
    reporter.stage("fetch", &if cost > 0 { hb(cost) } else { String::new() });
    if cost > 0 {
        let t = transport.clone();
        reporter.track_bytes(
            Box::new(move || (t.bytes_fetched() + t.bytes_inflight()).saturating_sub(baseline)),
            cost,
        );
    }
    if !a.force {
        // The price of a member of a .tar.xz is only found out by walking to it. The others
        // were gated above, and what is left to them is a header or two.
        let limit = a.max_fetch.saturating_mul(MIB);
        let slack = if cost > 0 { MIB } else { 0 };
        arc.blob
            .budget()
            .limit_fetch(Some(limit.saturating_add(slack)));
    }
    let mut size = 0u64;
    let mut copy = |out: &mut dyn Write| -> Result<()> {
        archive::extract_to(&mut arc, &a.path, a.common.circuits, &mut |block| {
            size += block.len() as u64;
            out.write_all(block).map_err(io)
        })?;
        out.flush().map_err(io)
    };
    match &target {
        None => copy(&mut std::io::stdout().lock())?,
        Some(target) => match target.write(&mut copy) {
            Err(Error::Io(e)) => {
                log::error!("could not write {}: {e}", target.path.display());
                return Ok(1);
            }
            other => other?,
        },
    }
    reporter.close();

    if cost > 0 && !a.common.quiet && size > 0 && cost > size.saturating_mul(2) {
        let place = if arc.fmt == detect::SEVENZIP {
            "a solid 7z folder"
        } else {
            "a solid block"
        };
        eprintln!(
            "note: {} is in {place}, so extracting {} required {} of downloading",
            crate::util::py_repr(&a.path),
            hb(size),
            hb(cost)
        );
    }
    if let (Some(target), false) = (&target, a.common.quiet) {
        eprintln!(
            "wrote {} to {} (fetched {})",
            hb(size),
            target.path.display(),
            hb(transport.bytes_fetched())
        );
    }
    Ok(0)
}

fn cmd_probe(a: &ProbeArgs, transport: &Transport) -> Result<i32> {
    let caps = probe(transport, &a.url, a.multirange)?;
    let mut out = std::io::stdout().lock();
    let mut line = |s: String| -> Result<()> { writeln!(out, "{s}").map_err(io) };
    line(format!("url            {}", caps.url))?;
    line(format!(
        "size           {} bytes ({})",
        thousands(caps.size),
        hb(caps.size)
    ))?;
    if caps.gated {
        line("gate           proof-of-work — solved; the size above is the real entity".into())?;
    }
    let ranges = if caps.accepts_ranges {
        "yes"
    } else {
        "NO — only --spool can read this archive, at a full download"
    };
    line(format!("accept-ranges  {ranges}"))?;
    if a.multirange {
        line(format!(
            "multi-range    {}",
            if caps.multirange {
                "yes"
            } else {
                "no (single ranges only)"
            }
        ))?;
    }
    let dash = |v: &Option<String>| {
        v.clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".into())
    };
    line(format!(
        "server         {}",
        render::safe(&dash(&caps.server))
    ))?;
    line(format!(
        "content-type   {}",
        render::safe(&dash(&caps.content_type))
    ))?;
    line(format!(
        "etag           {}",
        render::safe(&dash(&caps.etag))
    ))?;
    line(format!(
        "last-modified  {}",
        render::safe(&dash(&caps.last_modified))
    ))?;
    if crate::util::url_scheme(&caps.url) == "https" {
        let state = if transport.verify().enabled() {
            "verified"
        } else {
            "not verified (default; --verify-tls to enforce)"
        };
        line(format!("tls            {state}"))?;
    }
    if caps.accepts_ranges || a.common.spool.is_some() || a.common.spool_temp {
        match probe_shape(a, transport) {
            Ok(lines) => {
                for l in lines {
                    line(l)?;
                }
            }
            Err(e) => line(format!(
                "format         could not determine ({})",
                render::safe(&e.to_string())
            ))?,
        }
    }
    line(format!(
        "fetched        {} in {} requests",
        hb(transport.bytes_fetched()),
        transport.requests_made()
    ))?;
    Ok(0)
}

/// The format line plus the two shape reports, gathered first so that a failure part way
/// through reports itself the way the reference's `except` around all three did.
fn probe_shape(a: &ProbeArgs, transport: &Transport) -> Result<Vec<String>> {
    let mut arc = open(&a.url, &a.common, transport)?;
    let mut lines = Vec::new();
    let via = arc
        .detection
        .as_ref()
        .map(|d| format!(" via {}", d.via))
        .unwrap_or_default();
    lines.push(format!(
        "format         {} ({}){via}",
        arc.fmt,
        detect::describe(&arc.fmt)
    ));
    if let Some(index) = &arc.xz_index {
        lines.push(format!(
            "xz blocks      {} in {} stream(s)",
            index.blocks.len(),
            index.streams
        ));
        let u = index.uncompressed_size();
        lines.push(format!("uncompressed   {} bytes ({})", thousands(u), hb(u)));
        if index.seekable() {
            let avg = u as f64 / index.blocks.len() as f64;
            lines.push(format!(
                "random access  yes — {} granularity",
                human_bytes(avg)
            ));
        } else {
            lines
                .push("random access  NO — single block, listing requires the whole stream".into());
        }
    }
    if arc.fmt == detect::RAR {
        let info: rar::RarInfo = arc.rarinfo()?;
        lines.push(format!(
            "rar headers    RAR {}",
            if info.version == 5 { "5.0" } else { "4.x" }
        ));
        if info.base_offset > 0 {
            lines.push(format!(
                "sfx stub       {} ahead of the signature",
                hb(info.base_offset)
            ));
        }
        lines.push(if info.solid {
            "solid          yes — a member can only be reached through those before it".into()
        } else {
            "solid          no".into()
        });
        lines.push(if info.volume {
            let number = info
                .volume_number
                .map(|n| format!(" {n}"))
                .unwrap_or_default();
            format!("volume         yes{number} — split members need the other volumes too")
        } else {
            "volume         no".into()
        });
    }
    Ok(lines)
}

/// The binary's entry point: `run` with the process arguments, and Ctrl-C mapped to 130.
pub fn main() -> ! {
    let _ = ctrlc::set_handler(|| {
        progress::get().close();
        eprintln!("rvtree: interrupted");
        std::process::exit(130);
    });
    let code = run(std::env::args_os(), None, None);
    std::process::exit(code)
}
