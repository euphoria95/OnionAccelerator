//! The long-form, per-mode reference behind `--full-help [MODE]`.
//!
//! The argument parser says what each flag is; this says which mode reads it, what it
//! does there, and what a working command line looks like. Port of `fullhelp.py`: the
//! content is in [`data`], and the output is byte-identical to the reference's.

mod data;

use crate::pytextwrap;
pub use data::{COMMON, EXIT_CODES, FARM, FARM_SUMMARY, MODES, SECTIONS, SYNOPSIS, WIDTH};

/// One mode's (or the farm's) block of the reference.
pub struct Section {
    pub what: &'static [&'static str],
    /// (flag spelling, description)
    pub flags: &'static [(&'static str, &'static str)],
    /// (command, comment); an empty comment prints no comment line.
    pub examples: &'static [(&'static str, &'static str)],
    pub notes: &'static [&'static str],
}

/// What `--full-help` accepts: the modes, plus "farm".
pub fn topics() -> Vec<&'static str> {
    MODES.iter().map(|(m, _)| *m).chain(["farm"]).collect()
}

fn para(text: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    pytextwrap::fill(text, WIDTH, &pad, &pad)
}

/// A flag and its description as a hanging-indent block.
fn flag(name: &str, text: &str, indent: usize, hang: usize) -> String {
    let pad = " ".repeat(indent);
    let body_pad = format!("{pad}{}", " ".repeat(hang));
    let body = pytextwrap::fill(text, WIDTH, &body_pad, &body_pad);
    format!("{pad}{name}\n{body}")
}

fn example(command: &str, comment: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let mut lines = Vec::new();
    if !comment.is_empty() {
        lines.push(format!("{pad}# {comment}"));
    }
    lines.extend(command.lines().map(|l| format!("{pad}{l}")));
    lines.join("\n")
}

fn heading(text: &str) -> String {
    format!("{text}\n{}", "-".repeat(text.chars().count()))
}

fn block(title: &str, s: &Section) -> String {
    let mut out = vec![heading(title), String::new()];
    for paragraph in s.what {
        out.push(para(paragraph, 0));
        out.push(String::new());
    }
    if !s.flags.is_empty() {
        out.push("Arguments".into());
        out.push(String::new());
        for (name, text) in s.flags {
            out.push(flag(name, text, 2, 4));
            out.push(String::new());
        }
    }
    if !s.examples.is_empty() {
        out.push("Examples".into());
        out.push(String::new());
        for (command, comment) in s.examples {
            out.push(example(command, comment, 2));
            out.push(String::new());
        }
    }
    for note in s.notes {
        out.push(para(note, 0));
        out.push(String::new());
    }
    out.join("\n")
}

fn summary(mode: &str) -> &'static str {
    MODES
        .iter()
        .find(|(m, _)| *m == mode)
        .map(|(_, s)| *s)
        .unwrap_or("")
}

fn mode_block(mode: &str) -> String {
    let section = &SECTIONS
        .iter()
        .find(|(m, _)| *m == mode)
        .expect("known mode")
        .1;
    block(&format!("--mode {mode}  --  {}", summary(mode)), section)
}

fn farm_block() -> String {
    block(&format!("--farm  --  {FARM_SUMMARY}"), &FARM)
}

fn common_block() -> String {
    let mut out = vec![heading("Common to every mode"), String::new()];
    for (title, paragraphs) in COMMON {
        out.push(format!("  {title}"));
        for paragraph in paragraphs {
            out.push(para(paragraph, 4));
        }
        out.push(String::new());
    }
    out.join("\n")
}

fn exit_codes_block() -> String {
    let mut out = vec![heading("Exit codes"), String::new()];
    for (code, text) in EXIT_CODES {
        out.push(flag(
            &code.to_string(),
            &text.split('\n').collect::<Vec<_>>().join(" "),
            2,
            4,
        ));
        out.push(String::new());
    }
    out.join("\n")
}

/// The reference, whole (`None`) or for one topic. Unknown names are the caller's to
/// reject: the CLI validates against [`topics`] first.
pub fn render(topic: Option<&str>) -> String {
    let parts = match topic {
        Some("farm") => vec![farm_block(), common_block(), exit_codes_block()],
        Some(mode) => vec![mode_block(mode), common_block(), exit_codes_block()],
        None => {
            let mut parts = vec![SYNOPSIS.to_string(), String::new()];
            parts.extend(MODES.iter().map(|(m, _)| mode_block(m)));
            parts.extend([farm_block(), common_block(), exit_codes_block()]);
            parts
        }
    };
    format!("{}\n", parts.join("\n").trim_end())
}
