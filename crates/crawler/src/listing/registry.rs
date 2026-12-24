//! Finding, loading and validating templates: crawler/listing/registry.py.
//!
//! The built-in templates are the reference's own files, compiled in (see build.rs);
//! `--templates DIR` adds more. Load errors are fatal by design: a template that fails to
//! parse is a rule that silently stopped applying.

use super::profile::{Profile, TemplateError};
use super::strategies;
use log::{info, warn};
use pycompat::py_repr;
use serde_json::{Map, Value};
use std::path::Path;

/// Where the reference keeps its built-in templates, for the messages that name it.
/// How a built-in template is named in messages; the files are in `data/templates/`.
pub const BUILTIN_DIR: &str = "built-in";
pub const TEMPLATE_SUFFIX: &str = ".toml";

/// The profile every target falls back to: the structural reader, no match rules.
pub const FALLBACK: &str = "generic-structural";

/// (file name, contents) of every built-in template, in file-name order.
pub static BUILTIN: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/builtin_templates.rs"));

/// A parsed TOML document as the JSON-shaped value the profile code reads.
fn toml_to_json(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::from(i),
        toml::Value::Float(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => {
            Value::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect())
        }
    }
}

/// `str(OSError)`: `[Errno 2] No such file or directory: 'path'`.
fn os_error(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(code) => {
            let text = e.to_string();
            let strerror = text
                .strip_suffix(&format!(" (os error {code})"))
                .unwrap_or(&text);
            format!("[Errno {code}] {strerror}: {}", py_repr(path))
        }
        None => e.to_string(),
    }
}

/// Every built-in template plus everything in `extra_dirs`, best-first; ties break on
/// name so two runs never disagree about which of two equal profiles was tried first.
pub fn load_profiles(extra_dirs: &[String]) -> Result<Vec<Profile>, TemplateError> {
    let mut profiles: Vec<Profile> = Vec::new();
    let add = |profile: Profile, profiles: &mut Vec<Profile>| {
        if let Some(existing) = profiles.iter_mut().find(|p| p.name == profile.name) {
            info!("template {} overrides {}", profile.source, existing.source);
            *existing = profile;
        } else {
            profiles.push(profile);
        }
    };
    for (name, text) in BUILTIN {
        if name.starts_with(['.', '_']) || !name.ends_with(TEMPLATE_SUFFIX) {
            continue;
        }
        let path = format!("{BUILTIN_DIR}/{name}");
        add(load_text(text, &path, name)?, &mut profiles);
    }
    for dir in extra_dirs {
        for profile in load_dir(dir)? {
            add(profile, &mut profiles);
        }
    }
    if !profiles.iter().any(|p| p.name == FALLBACK) {
        return Err(TemplateError(format!(
            "the {} template is missing from {BUILTIN_DIR}; without it a target no profile \
             matches cannot be crawled at all",
            py_repr(FALLBACK)
        )));
    }
    profiles.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(profiles)
}

/// Every template in one directory, in filename order.
pub fn load_dir(directory: &str) -> Result<Vec<Profile>, TemplateError> {
    if !Path::new(directory).is_dir() {
        warn!("template directory does not exist: {directory}");
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .map_err(|e| {
            TemplateError(format!(
                "{directory}: cannot be read: {}",
                os_error(&e, directory)
            ))
        })?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut loaded = Vec::new();
    for name in names {
        if name.starts_with(['.', '_']) || !name.ends_with(TEMPLATE_SUFFIX) {
            continue;
        }
        loaded.push(load_file(
            &Path::new(directory).join(&name).to_string_lossy(),
        )?);
    }
    Ok(loaded)
}

/// One template file, parsed, validated, and checked against its strategy.
pub fn load_file(path: &str) -> Result<Profile, TemplateError> {
    let text = std::fs::read(path)
        .map_err(|e| TemplateError(format!("{path}: cannot be read: {}", os_error(&e, path))))?;
    let text = String::from_utf8(text)
        .map_err(|e| TemplateError(format!("{path}: not valid TOML: {e}")))?;
    let source = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    load_text(&text, path, &source)
}

fn load_text(text: &str, path: &str, source: &str) -> Result<Profile, TemplateError> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        TemplateError(format!("{path}: not valid TOML: {}", e.message()))
    })?;
    let data: Map<String, Value> = match toml_to_json(toml::Value::Table(table)) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let profile = Profile::from_dict(&data, source)?;
    check_strategy(&profile, source)?;
    Ok(profile)
}

/// The strategy exists, and every option it was given is one it takes.
fn check_strategy(profile: &Profile, source: &str) -> Result<(), TemplateError> {
    let Some(strategy) = strategies::get(&profile.extract.strategy) else {
        return Err(TemplateError(format!(
            "{source}: unknown [extract].strategy {} (have: {})",
            py_repr(&profile.extract.strategy),
            strategies::names().join(", ")
        )));
    };
    let mut unknown: Vec<&str> = profile
        .extract
        .options
        .keys()
        .map(String::as_str)
        .filter(|k| !strategy.options.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        let mut allowed = strategy.options.to_vec();
        allowed.sort_unstable();
        return Err(TemplateError(format!(
            "{source}: [extract] option(s) {} are not taken by the {} strategy (allowed: {})",
            unknown.join(", "),
            py_repr(strategy.name),
            allowed.join(", ")
        )));
    }
    Ok(())
}

pub fn find<'a>(profiles: &'a [Profile], name: &str) -> Option<&'a Profile> {
    profiles.iter().find(|p| p.name == name)
}

fn ljust(s: &str, width: usize) -> String {
    let n = s.chars().count();
    format!("{s}{}", " ".repeat(width.saturating_sub(n)))
}

/// The table `--list-profiles` prints.
pub fn describe(profiles: &[Profile]) -> String {
    let width = profiles
        .iter()
        .map(|p| p.name.chars().count())
        .max()
        .unwrap_or(4);
    let mut lines = vec![format!(
        "{}  PRI  STATUS      STRATEGY   TITLE",
        ljust("PROFILE", width)
    )];
    for p in profiles {
        lines.push(format!(
            "{}  {:>3}  {}  {}  {}",
            ljust(&p.name, width),
            p.priority,
            ljust(&p.status, 10),
            ljust(&p.extract.strategy, 9),
            p.title
        ));
    }
    lines.join("\n")
}
