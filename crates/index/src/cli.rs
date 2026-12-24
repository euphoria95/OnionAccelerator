//! `--mode index`: the actions, their arguments and their output. index/cli.py.
//!
//! The reference parses with argparse and turns every usage error into an exception the
//! caller prints, so the error texts are argparse's, without the usage line: `--mode index
//! <action>: <message>`, exit 2. The parser here reproduces the parts of argparse this command
//! line uses (subcommands, prefix matching of options, `--opt=value`, `--` as the end of the
//! options, choices, int conversion, required arguments, and the order errors are found in).
//! The printed results are the reference's, byte for byte.

use crate::diff;
use crate::diff::{Change, DiffError, Resized};
use crate::export::{self, FORMATS as EXPORT_FORMATS};
use crate::fetch::{self, Engine, RunOptions};
use crate::ingest::{self, IngestError};
use crate::live::{self, FollowOptions, LiveError};
use crate::query;
use crate::query::{EntryRow, QueryError, TopHit};
use crate::rules::{self, RuleError, RuleSet};
use crate::store::{self, Index, IndexStoreError};
use pycompat::{py_int, py_repr};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

pub const ACTIONS: &[&str] = &[
    "ingest", "live", "diff", "search", "hits", "runs", "target", "rescore", "export", "fetch",
];

/// What an action's option takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Flag,
    Str,
    Int,
    Choice(&'static [&'static str]),
}

/// A parsed value.
#[derive(Clone, Debug, PartialEq)]
enum Val {
    None,
    Str(String),
    Int(i64),
    Bool(bool),
    Words(Vec<String>),
}

struct OptSpec {
    flags: &'static str,
    dest: &'static str,
    kind: Kind,
    required: bool,
    default: Val,
}

struct PosSpec {
    dest: &'static str,
    /// What the error names it as: the metavar if there is one, else the destination.
    name: &'static str,
    /// nargs='+': one or more words, not exactly one.
    plus: bool,
}

struct ActionSpec {
    pos: Option<PosSpec>,
    opts: Vec<OptSpec>,
}

const TEXT_JSON: &[&str] = &["text", "json"];

fn opt(flags: &'static str, dest: &'static str, kind: Kind) -> OptSpec {
    OptSpec {
        flags,
        dest,
        kind,
        required: false,
        default: Val::None,
    }
}

fn with_default(mut o: OptSpec, default: Val) -> OptSpec {
    o.default = default;
    o
}

fn required(mut o: OptSpec) -> OptSpec {
    o.required = true;
    o
}

/// The `--scope FILE` every action that scores takes, added first, as argparse's parents are.
fn scope() -> OptSpec {
    opt("--scope", "scope", Kind::Str)
}

/// The declarations, in the order the reference adds them: argparse matches an abbreviated
/// option by the order it was declared in.
fn spec(action: &str) -> ActionSpec {
    match action {
        "ingest" => ActionSpec {
            pos: Some(PosSpec {
                dest: "paths",
                name: "PATH",
                plus: true,
            }),
            opts: vec![
                scope(),
                opt("--archive-url", "archive_url", Kind::Str),
                opt("--job-id", "job_id", Kind::Str),
                opt("--partial", "partial", Kind::Flag),
            ],
        },
        "live" => ActionSpec {
            pos: None,
            opts: vec![
                scope(),
                required(opt("--stream-url", "stream_url", Kind::Str)),
                opt("--token", "token", Kind::Str),
                opt("--reconcile", "reconcile", Kind::Str),
                opt("--follow", "follow", Kind::Flag),
            ],
        },
        "diff" => ActionSpec {
            pos: None,
            opts: vec![
                required(opt("--target", "target", Kind::Str)),
                opt("--since", "since", Kind::Str),
                opt("--until", "until", Kind::Str),
                with_default(
                    opt("--format", "format", Kind::Choice(TEXT_JSON)),
                    Val::Str("text".into()),
                ),
            ],
        },
        "search" => ActionSpec {
            pos: Some(PosSpec {
                dest: "words",
                name: "WORD",
                plus: true,
            }),
            opts: vec![
                opt("--fts", "fts", Kind::Flag),
                with_default(opt("--limit", "limit", Kind::Int), Val::Int(100)),
                opt("--target", "target", Kind::Str),
                with_default(
                    opt("--format", "format", Kind::Choice(TEXT_JSON)),
                    Val::Str("text".into()),
                ),
            ],
        },
        "hits" => ActionSpec {
            pos: None,
            opts: vec![
                with_default(opt("--min-score", "min_score", Kind::Int), Val::Int(1)),
                with_default(opt("--limit", "limit", Kind::Int), Val::Int(100)),
                opt("--target", "target", Kind::Str),
                opt("--explain", "explain", Kind::Flag),
                with_default(
                    opt("--format", "format", Kind::Choice(TEXT_JSON)),
                    Val::Str("text".into()),
                ),
            ],
        },
        "runs" => ActionSpec {
            pos: None,
            opts: vec![],
        },
        "target" => ActionSpec {
            pos: Some(PosSpec {
                dest: "host",
                name: "host",
                plus: false,
            }),
            opts: vec![
                opt("--label", "label", Kind::Str),
                opt("--group", "grp", Kind::Str),
                opt("--victim", "victim", Kind::Str),
            ],
        },
        "rescore" => ActionSpec {
            pos: None,
            opts: vec![scope()],
        },
        "export" => ActionSpec {
            pos: None,
            opts: vec![
                required(opt("--format", "format", Kind::Choice(&EXPORT_FORMATS))),
                with_default(opt("--min-score", "min_score", Kind::Int), Val::Int(1)),
                opt("--target", "target", Kind::Str),
                opt("--out", "out", Kind::Str),
                opt("--force", "force", Kind::Flag),
            ],
        },
        _ => ActionSpec {
            pos: None,
            opts: vec![
                required(opt("--min-score", "min_score", Kind::Int)),
                opt("--target", "target", Kind::Str),
                opt("--limit", "limit", Kind::Int),
                opt("--again", "again", Kind::Flag),
                opt("--dry-run", "dry_run", Kind::Flag),
                with_default(opt("--max-fetch", "max_fetch", Kind::Int), Val::Int(64)),
            ],
        },
    }
}

/// A parse that stops: argparse's message, which the caller prints after `--mode index ACTION:`.
#[derive(Debug)]
struct UsageError(String);

/// The parsed arguments of one action.
struct Args {
    action: String,
    vals: HashMap<&'static str, Val>,
}

impl Args {
    fn str(&self, dest: &str) -> Option<&str> {
        match self.vals.get(dest) {
            Some(Val::Str(s)) => Some(s),
            _ => None,
        }
    }

    fn int(&self, dest: &str) -> Option<i64> {
        match self.vals.get(dest) {
            Some(Val::Int(n)) => Some(*n),
            _ => None,
        }
    }

    fn flag(&self, dest: &str) -> bool {
        matches!(self.vals.get(dest), Some(Val::Bool(true)))
    }

    fn words(&self, dest: &str) -> Vec<String> {
        match self.vals.get(dest) {
            Some(Val::Words(w)) => w.clone(),
            _ => Vec::new(),
        }
    }
}

/// How argparse classifies one token of the command line.
#[derive(Debug, PartialEq)]
enum Token {
    /// A value or a word, not an option.
    Positional,
    /// An option: the name it was given as, and the value after '=' if there was one.
    /// `known` is false for a '-x' that names nothing here, which argparse leaves over.
    Option {
        name: String,
        explicit: Option<String>,
        known: bool,
    },
    /// An abbreviation that begins more than one option.
    Ambiguous(Vec<String>),
}

/// `ArgumentParser._parse_optional`, in its order: a lone '-' or anything not starting with
/// one is a word; an exact name is an option; `--name=value` splits; an abbreviation is the
/// one option it begins (or ambiguous); a negative number is a word; a string with a space in
/// it is a word; anything else starts with '-' and is an option nothing knows.
fn classify(token: &str, names: &[&str]) -> Token {
    if !token.starts_with('-') || token == "-" {
        return Token::Positional;
    }
    if names.contains(&token) {
        return Token::Option {
            name: token.to_string(),
            explicit: None,
            known: true,
        };
    }
    if let Some((flag, value)) = token.split_once('=') {
        if names.contains(&flag) {
            return Token::Option {
                name: flag.to_string(),
                explicit: Some(value.to_string()),
                known: true,
            };
        }
    }
    let prefix = token.split('=').next().unwrap_or(token);
    let matches: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| n.starts_with(prefix))
        .collect();
    match matches.len() {
        0 => {}
        1 => {
            let explicit = token.split_once('=').map(|(_, v)| v.to_string());
            return Token::Option {
                name: matches[0].to_string(),
                explicit,
                known: true,
            };
        }
        _ => return Token::Ambiguous(matches.iter().map(|m| m.to_string()).collect()),
    }
    if is_negative_number(token) || token.contains(' ') {
        return Token::Positional;
    }
    Token::Option {
        name: token.to_string(),
        explicit: None,
        known: false,
    }
}

/// argparse's `^-\d+$|^-\d*\.\d+$`.
fn is_negative_number(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    match rest.split_once('.') {
        Some((int, frac)) => {
            int.bytes().all(|b| b.is_ascii_digit())
                && !frac.is_empty()
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// Parse one action's arguments, the way argparse's subparser does, and return what is left
/// over as well: the top level reports those as unrecognised.
fn parse_action(action: &str, tokens: &[String]) -> Result<(Args, Vec<String>), UsageError> {
    let sp = spec(action);
    let mut vals: HashMap<&'static str, Val> = HashMap::new();
    for o in &sp.opts {
        vals.insert(o.dest, o.default.clone());
    }
    if let Some(p) = &sp.pos {
        vals.insert(p.dest, Val::None);
    }
    let names: Vec<&str> = sp.opts.iter().flat_map(|o| o.flags.split(' ')).collect();

    // Positional strings, in chunks separated by options: argparse hands a '+' positional
    // the first chunk that has any, and every later word is left over.
    let mut chunks: Vec<Vec<String>> = vec![Vec::new()];
    let mut extras: Vec<String> = Vec::new();
    let mut seen_opts: Vec<&'static str> = Vec::new();
    let mut only_positional = false;
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        i += 1;
        if !only_positional && token == "--" {
            only_positional = true;
            continue;
        }
        if only_positional {
            chunks
                .last_mut()
                .expect("one chunk exists")
                .push(token.clone());
            continue;
        }
        let (name, explicit) = match classify(token, &names) {
            Token::Positional => {
                chunks
                    .last_mut()
                    .expect("one chunk exists")
                    .push(token.clone());
                continue;
            }
            Token::Ambiguous(all) => {
                let flag = token.split('=').next().unwrap_or(token);
                return Err(UsageError(format!(
                    "ambiguous option: {flag} could match {}",
                    all.join(", ")
                )));
            }
            Token::Option {
                name,
                explicit,
                known,
            } => {
                if !known {
                    // Left over for the top level, with nothing after it taken as its value.
                    extras.push(token.clone());
                    chunks.push(Vec::new());
                    continue;
                }
                (name, explicit)
            }
        };
        chunks.push(Vec::new());
        let Some(o) = sp
            .opts
            .iter()
            .find(|o| o.flags.split(' ').any(|n| n == name))
        else {
            continue;
        };
        seen_opts.push(o.dest);
        let flag = o.flags.split(' ').next().unwrap_or("");
        let value = match (o.kind, explicit) {
            (Kind::Flag, Some(v)) => {
                return Err(UsageError(format!(
                    "argument {flag}: ignored explicit argument {}",
                    py_repr(&v)
                )));
            }
            (Kind::Flag, None) => Val::Bool(true),
            (_, Some(v)) => convert(o, flag, &v)?,
            (_, None) => match tokens.get(i) {
                Some(next) if next != "--" && classify(next, &names) == Token::Positional => {
                    i += 1;
                    convert(o, flag, next)?
                }
                _ => {
                    return Err(UsageError(format!(
                        "argument {flag}: expected one argument"
                    )))
                }
            },
        };
        vals.insert(o.dest, value);
    }

    // The positional, from the first chunk that has words.
    match &sp.pos {
        Some(p) if p.plus => {
            let first = chunks.iter().position(|c| !c.is_empty());
            if let Some(idx) = first {
                vals.insert(p.dest, Val::Words(chunks[idx].clone()));
                for (j, c) in chunks.iter().enumerate() {
                    if j != idx {
                        extras.extend(c.iter().cloned());
                    }
                }
            }
        }
        Some(p) => {
            let mut all = chunks.iter().flatten();
            if let Some(word) = all.next() {
                vals.insert(p.dest, Val::Str(word.clone()));
            }
            extras.extend(all.cloned());
        }
        None => {
            for c in &chunks {
                extras.extend(c.iter().cloned());
            }
        }
    }

    // Anything required and not given, positional first, as argparse lists them.
    let mut missing: Vec<&str> = Vec::new();
    if let Some(p) = &sp.pos {
        if vals.get(p.dest).is_none_or(|v| *v == Val::None) {
            missing.push(p.name);
        }
    }
    for o in &sp.opts {
        if o.required && !seen_opts.contains(&o.dest) {
            missing.push(o.flags.split(' ').next().unwrap_or(""));
        }
    }
    if !missing.is_empty() {
        return Err(UsageError(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        )));
    }
    Ok((
        Args {
            action: action.to_string(),
            vals,
        },
        extras,
    ))
}

fn convert(o: &OptSpec, name: &str, value: &str) -> Result<Val, UsageError> {
    match o.kind {
        Kind::Int => match py_int(value) {
            Some(n) => Ok(Val::Int(n)),
            None => Err(UsageError(format!(
                "argument {name}: invalid int value: {}",
                py_repr(value)
            ))),
        },
        Kind::Choice(choices) => {
            if choices.contains(&value) {
                Ok(Val::Str(value.to_string()))
            } else {
                let listed: Vec<String> = choices.iter().map(|c| py_repr(c)).collect();
                Err(UsageError(format!(
                    "argument {name}: invalid choice: {} (choose from {})",
                    py_repr(value),
                    listed.join(", ")
                )))
            }
        }
        Kind::Str | Kind::Flag => Ok(Val::Str(value.to_string())),
    }
}

/// `--mode index` with its arguments: the program's entry point for this mode. Returns the
/// exit code. `hooks` is the program's download engine and extractor; without it `fetch`
/// can only list what it would take.
pub fn main(
    argv: &[String],
    index_path: Option<&str>,
    hooks: Option<&dyn Engine>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(first) = argv.first().filter(|a| ACTIONS.contains(&a.as_str())) else {
        let what = match argv.first() {
            Some(a) => format!("unknown action {}", py_repr(a)),
            None => "no action given".to_string(),
        };
        say(
            err,
            &format!(
                "--mode index: {what}; choose one of: {}",
                ACTIONS.join(", ")
            ),
        );
        return 2;
    };
    let action = first.clone();
    let (args, extras) = match parse_action(&action, &argv[1..]) {
        Ok(parsed) => parsed,
        Err(UsageError(message)) => {
            say(err, &format!("--mode index {action}: {message}"));
            return 2;
        }
    };
    if !extras.is_empty() {
        say(
            err,
            &format!(
                "--mode index {action}: unrecognized arguments: {}",
                extras.join(" ")
            ),
        );
        return 2;
    }

    let path = match index_path.filter(|p| !p.is_empty()) {
        Some(p) => p.to_string(),
        None => store::default_index_path(),
    };
    let ix = match Index::open(Some(&path)) {
        Ok(ix) => ix,
        Err(IndexStoreError(message)) => {
            say(err, &format!("index: {message}"));
            return 1;
        }
    };
    match dispatch(&args, &ix, &path, hooks, out, err) {
        Ok(code) => code,
        Err(Failure::Rules(RuleError(message))) => {
            say(err, &format!("rules: {message}"));
            1
        }
        Err(Failure::Usage(UsageError(message))) => {
            say(err, &format!("--mode index {}: {message}", args.action));
            2
        }
        Err(Failure::Other(message)) => {
            say(err, &message);
            1
        }
    }
}

/// Why an action stopped part-way: the reference's RuleError (exit 1), UsageError (exit 2),
/// or anything else, which the reference lets escape as a traceback (exit 1).
enum Failure {
    Rules(RuleError),
    Usage(UsageError),
    Other(String),
}

impl From<RuleError> for Failure {
    fn from(e: RuleError) -> Failure {
        Failure::Rules(e)
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Failure {
        Failure::Other(e.to_string())
    }
}

fn say(out: &mut dyn Write, text: &str) {
    let _ = writeln!(out, "{text}");
}

/// `os.path.dirname` for the index path, as the reference finds the scope file beside it.
fn dirname(path: &str) -> String {
    let i = path.rfind('/').map_or(0, |i| i + 1);
    let head = &path[..i];
    if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/').to_string()
    } else {
        head.to_string()
    }
}

/// `_rules`: the scope file named, else the environment's, else one beside the index.
fn rules_for(args: &Args, index_path: &str) -> Result<RuleSet, RuleError> {
    let mut path = args
        .str("scope")
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("ONIONACCELERATOR_SCOPE")
                .ok()
                .filter(|s| !s.is_empty())
        });
    if path.is_none() {
        let dir = dirname(index_path);
        let beside = if dir.is_empty() {
            "scope.toml".to_string()
        } else if dir.ends_with('/') {
            format!("{dir}scope.toml")
        } else {
            format!("{dir}/scope.toml")
        };
        if Path::new(&beside).is_file() {
            path = Some(beside);
        }
    }
    rules::load_rules(path.as_deref(), &[])
}

fn dispatch(
    args: &Args,
    ix: &Index,
    path: &str,
    hooks: Option<&dyn Engine>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    match args.action.as_str() {
        "ingest" => ingest_action(args, ix, path, out, err),
        "live" => live_action(args, ix, path, out, err),
        "diff" => diff_action(args, ix, out, err),
        "search" => search_action(args, ix, out),
        "hits" => hits_action(args, ix, out),
        "runs" => runs_action(ix, out),
        "target" => target_action(args, ix, out, err),
        "rescore" => {
            let rules = rules_for(args, path)?;
            let counts = rules::rescore(ix, &rules)?;
            say(
                out,
                &format!(
                    "rescored {} entries: {} hit(s)",
                    counts.entries, counts.hits
                ),
            );
            Ok(0)
        }
        "export" => export_action(args, ix, out, err),
        _ => fetch_action(args, ix, hooks, out, err),
    }
}

fn ingest_action(
    args: &Args,
    ix: &Index,
    path: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    let rules = rules_for(args, path)?;
    let mut status = 0;
    for target in args.words("paths") {
        let result = if Path::new(&target).is_dir() {
            ingest::ingest_dir(ix, &target, &rules)
        } else if Path::new(&target).is_file() {
            match args.str("archive_url").filter(|u| !u.is_empty()) {
                None => {
                    return Err(Failure::Usage(UsageError(format!(
                        "{target} is a file: rvtree output needs --archive-url (rvtree does not say \
                         which archive it walked)"
                    ))));
                }
                Some(url) => ingest::ingest_ndjson(
                    ix,
                    &target,
                    url,
                    args.str("job_id").filter(|j| !j.is_empty()),
                    &rules,
                    None,
                    args.flag("partial").then_some("partial"),
                ),
            }
        } else {
            Err(IngestError::NotFound(target.clone()))
        };
        let s = match result {
            Ok(s) => s,
            Err(IngestError::NotFound(_)) => {
                say(err, &format!("ingest: {target} does not exist"));
                status = 1;
                continue;
            }
            Err(IngestError::Invalid(message)) => {
                return Err(Failure::Usage(UsageError(message)));
            }
            Err(e) => return Err(Failure::Other(format!("ingest: {e}"))),
        };
        let mut line = format!(
            "{}: {} new, {} already known, {} skipped, {} hit(s)",
            s.job_id.clone().unwrap_or_else(|| target.clone()),
            s.entries_new,
            s.entries_seen,
            s.skipped,
            s.hits
        );
        if s.custody > 0 {
            line += &format!(", {} custody record(s)", s.custody);
        }
        say(out, &line);
    }
    Ok(status)
}

fn live_action(
    args: &Args,
    ix: &Index,
    path: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    let rules = rules_for(args, path)?;
    let token = args.str("token").filter(|t| !t.is_empty());
    let mut opts = FollowOptions::new(&rules);
    opts.token = token;
    opts.reconcile = args.str("reconcile");
    opts.keep_following = args.flag("follow");
    opts.poll = Duration::from_secs(3);
    let stream_url = args.str("stream_url").unwrap_or("");
    let summary = match live::follow(ix, stream_url, &opts) {
        Ok(s) => s,
        Err(LiveError::Stream(e)) => {
            say(err, &format!("live: {e}"));
            return Ok(1);
        }
        Err(e) => return Err(Failure::Other(format!("live: {e}"))),
    };
    let runs = if summary.runs.is_empty() {
        "-".to_string()
    } else {
        summary.runs.join(", ")
    };
    say(
        out,
        &format!(
            "indexed {} event(s) from run(s) {runs}; {} gap(s) lost {} event(s), {} mended from the \
             run's directory",
            summary.events,
            summary.gaps,
            summary.lost,
            summary.reconciled.len()
        ),
    );
    Ok(if summary.lost != 0 && summary.reconciled.is_empty() {
        1
    } else {
        0
    })
}

fn diff_action(
    args: &Args,
    ix: &Index,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    let host = args.str("target").unwrap_or("");
    let d = match diff::diff(ix, host, args.str("since"), args.str("until")) {
        Ok(d) => d,
        Err(DiffError::Db(e)) => return Err(e.into()),
        Err(refused) => {
            say(err, &format!("diff: {refused}"));
            return Ok(1);
        }
    };
    if args.str("format") == Some("json") {
        let doc = json!({
            "target": d.host,
            "since": d.since_job,
            "until": d.until_job,
            "added": d.added.iter().map(Change::to_json).collect::<Value>(),
            "removed": d.removed.iter().map(Change::to_json).collect::<Value>(),
            "resized": d.resized.iter().map(Resized::to_json).collect::<Value>(),
            "unknown": d.unknown.iter().map(Change::to_json).collect::<Value>(),
            "warnings": d.warnings,
        });
        say(out, &pyjson(&doc));
        return Ok(0);
    }
    say(
        out,
        &format!("{}: {} -> {}", d.host, d.since_job, d.until_job),
    );
    for e in &d.added {
        say(
            out,
            &format!("+ {}  {}  {}", e.path, e.kind, int_or(e.size, "")),
        );
    }
    for e in &d.removed {
        say(out, &format!("- {}  {}", e.path, e.kind));
    }
    for e in &d.resized {
        let (old, new) = (int_or(e.old_size, "None"), int_or(e.size, "None"));
        say(out, &format!("~ {}  {old} -> {new}", e.path));
    }
    for e in &d.unknown {
        say(
            out,
            &format!("? {}  (not re-listed: unknown, not removed)", e.path),
        );
    }
    for w in &d.warnings {
        say(out, &format!("note: {w}"));
    }
    say(
        out,
        &format!(
            "{} added, {} removed, {} resized, {} unknown",
            d.added.len(),
            d.removed.len(),
            d.resized.len(),
            d.unknown.len()
        ),
    );
    Ok(0)
}

fn search_action(args: &Args, ix: &Index, out: &mut dyn Write) -> Result<i32, Failure> {
    let words = args.words("words").join(" ");
    let host = args.str("target").filter(|h| !h.is_empty());
    let rows = match query::search(
        ix,
        &words,
        args.int("limit").unwrap_or(100),
        host,
        args.flag("fts"),
    ) {
        Ok(rows) => rows,
        Err(QueryError::Db(e)) => return Err(e.into()),
        Err(refused) => {
            return Err(Failure::Usage(UsageError(format!("search: {refused}"))));
        }
    };
    if args.str("format") == Some("json") {
        say(out, &pyjson(&rows.iter().map(EntryRow::to_json).collect()));
        return Ok(0);
    }
    for r in &rows {
        say(
            out,
            &format!("{}{}  {}  {}", r.host, r.path, r.kind, int_or(r.size, "")),
        );
    }
    Ok(0)
}

fn hits_action(args: &Args, ix: &Index, out: &mut dyn Write) -> Result<i32, Failure> {
    let rows = query::top_hits(
        ix,
        args.int("min_score").unwrap_or(1),
        args.int("limit").unwrap_or(100),
        args.str("target").filter(|h| !h.is_empty()),
    )?;
    if args.str("format") == Some("json") {
        say(out, &pyjson(&rows.iter().map(TopHit::to_json).collect()));
        return Ok(0);
    }
    for r in &rows {
        let rules: Vec<&str> = r.hits.iter().map(|h| h.rule.as_str()).collect();
        say(
            out,
            &format!(
                "{:>3}  {}{}  [{}]",
                r.score,
                r.entry.host,
                r.entry.path,
                rules.join(", ")
            ),
        );
        if args.flag("explain") {
            for h in &r.hits {
                let matched = slice_chars(&r.entry.path, h.span);
                say(
                    out,
                    &format!(
                        "       {:>3} {}: {}  (matched {})",
                        h.score,
                        h.rule,
                        h.reason,
                        py_repr(&matched)
                    ),
                );
            }
        }
    }
    Ok(0)
}

fn runs_action(ix: &Index, out: &mut dyn Write) -> Result<i32, Failure> {
    let mut stmt = ix.conn.prepare(
        "SELECT r.job_id, r.mode, r.started_at, r.finished_at, r.stopped_because, \
         (SELECT COUNT(*) FROM run_targets rt WHERE rt.run_id=r.id) FROM runs r ORDER BY r.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    let mut lines = Vec::new();
    for row in rows {
        let (job, mode, started, finished, why, n) = row?;
        lines.push(format!(
            "{job}  {mode}  {} .. {}  {}  {n} target(s)",
            or_else(started, "-"),
            or_else(finished, "-"),
            or_else(why, "no stop reason")
        ));
    }
    for line in lines {
        say(out, &line);
    }
    Ok(0)
}

fn target_action(
    args: &Args,
    ix: &Index,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    let host = args.str("host").unwrap_or("");
    let row: Option<i64> = ix
        .conn
        .query_row("SELECT id FROM targets WHERE host=?1", [host], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some(id) = row else {
        say(
            err,
            &format!("target: no target {} in the index", py_repr(host)),
        );
        return Ok(1);
    };
    let changes: Vec<(&str, &str)> = [("label", "label"), ("grp", "grp"), ("victim", "victim")]
        .iter()
        .filter_map(|(col, dest)| args.str(dest).map(|v| (*col, v)))
        .collect();
    if !changes.is_empty() {
        let sets: Vec<String> = changes.iter().map(|(col, _)| format!("{col}=?")).collect();
        let mut values: Vec<rusqlite::types::Value> = changes
            .iter()
            .map(|(_, v)| (*v).to_string().into())
            .collect();
        values.push(id.into());
        ix.conn.execute(
            &format!("UPDATE targets SET {} WHERE id=?", sets.join(", ")),
            rusqlite::params_from_iter(values),
        )?;
        ix.commit()?;
    }
    let (label, grp, victim): (Option<String>, Option<String>, Option<String>) =
        ix.conn.query_row(
            "SELECT label, grp, victim FROM targets WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
    say(
        out,
        &format!(
            "{host}  label={}  group={}  victim={}",
            or_else(label, "-"),
            or_else(grp, "-"),
            or_else(victim, "-")
        ),
    );
    Ok(0)
}

fn export_action(
    args: &Args,
    ix: &Index,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    let fmt = args.str("format").unwrap_or("jsonl");
    let min_score = args.int("min_score").unwrap_or(1);
    let host = args.str("target").filter(|h| !h.is_empty());
    match args.str("out").filter(|o| !o.is_empty()) {
        Some(file) => {
            match export::export_to_path(ix, fmt, file, min_score, host, args.flag("force")) {
                Ok(n) => {
                    say(
                        err,
                        &format!(
                            "wrote {n} entr{} to {file}",
                            if n == 1 { "y" } else { "ies" }
                        ),
                    );
                    Ok(0)
                }
                Err(message) => {
                    say(err, &format!("export: {message}"));
                    Ok(1)
                }
            }
        }
        None => match export::export_hits(ix, fmt, out, min_score, host) {
            Ok(_) => Ok(0),
            Err(message) => {
                say(err, &format!("export: {message}"));
                Ok(1)
            }
        },
    }
}

fn fetch_action(
    args: &Args,
    ix: &Index,
    hooks: Option<&dyn Engine>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Failure> {
    let min_score = args.int("min_score").unwrap_or(0);
    let host = args
        .str("target")
        .filter(|h| !h.is_empty())
        .map(str::to_string);
    let limit = args.int("limit");
    let again = args.flag("again");
    if args.flag("dry_run") {
        let chosen = fetch::select(ix, min_score, host.as_deref(), limit, again)?;
        for c in &chosen {
            let how = if c.container_url.is_some() {
                "extract from"
            } else {
                "download"
            };
            say(
                out,
                &format!(
                    "would fetch  {:>3}  {}{}  ({how} {})",
                    c.score, c.host, c.path, c.url
                ),
            );
        }
        say(out, &format!("{} would be fetched", chosen.len()));
        return Ok(0);
    }
    let Some(engine) = hooks else {
        say(
            err,
            "fetch: needs the program's download engine and proxies; run it as \
             'onion-accelerator --mode index fetch ...'",
        );
        return Ok(1);
    };
    let opts = RunOptions {
        min_score,
        host,
        limit,
        again,
        dry_run: false,
        max_fetch_mib: args.int("max_fetch").unwrap_or(64),
        job_id: None,
    };
    let summary = match fetch::run(ix, &opts, engine) {
        Ok(s) => s,
        Err(fetch::FetchError::Engine(message)) => {
            say(err, &format!("fetch: {message}"));
            return Ok(1);
        }
        Err(e) => {
            say(err, &format!("fetch: {e}"));
            return Ok(1);
        }
    };
    say(
        out,
        &format!(
            "selected {}: {} fetched, {} failed",
            summary.selected.len(),
            summary.ok,
            summary.failed
        ),
    );
    for failure in &summary.failures {
        say(err, &format!("fetch: {failure}"));
    }
    Ok(if summary.failed != 0 { 1 } else { 0 })
}

/// An optional number as the reference prints it, `none` standing for None.
fn int_or(n: Option<i64>, none: &str) -> String {
    n.map_or_else(|| none.to_string(), |n| n.to_string())
}

/// `s[a:b]` in characters, for the offsets a hit records. A missing end is an open one.
fn slice_chars(s: &str, (a, b): (Option<i64>, Option<i64>)) -> String {
    let n = s.chars().count() as i64;
    let clamp = |x: i64| if x < 0 { (n + x).max(0) } else { x.min(n) };
    let (a, b) = (a.map_or(0, clamp), b.map_or(n, clamp));
    if a >= b {
        return String::new();
    }
    s.chars().skip(a as usize).take((b - a) as usize).collect()
}

/// `or`: a falsy string (missing or empty) is replaced.
fn or_else(v: Option<String>, otherwise: &str) -> String {
    match v {
        Some(s) if !s.is_empty() => s,
        _ => otherwise.to_string(),
    }
}

/// `json.dumps(value)` with the reference's default separators and ASCII escapes.
fn pyjson(v: &Value) -> String {
    rvtree::pyjson::dumps(v)
}
