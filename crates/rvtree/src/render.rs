//! Output renderers.
//!
//! `ndjson` is the streaming one: it emits each entry as it is discovered, so a tree
//! with millions of members stays usable and a run interrupted halfway still leaves
//! something behind. `tree` and `json` necessarily buffer.

use crate::model::{Entry, Kind};
use crate::pyjson;
use crate::util::{human_bytes, thousands, utc_minute};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Write};

const BRANCH: &str = "├── ";
const LAST: &str = "└── ";
const VERT: &str = "│   ";
const BLANK: &str = "    ";

/// A tree this deep is not one anybody reads, and drawing it costs the square of its depth.
const MAX_DEPTH: usize = 200;

/// Control characters, the ones that reorder text on screen, and line separators.
fn is_unsafe(c: char) -> bool {
    matches!(c, '\0'..='\x1f' | '\x7f'..='\u{9f}' | '\u{61c}' | '\u{200e}' | '\u{200f}'
        | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// `text` for a terminal: nothing in it can move the cursor or redraw a line.
///
/// A name in an archive is chosen by whoever made it. Printed raw it could erase the lines
/// above it or draw an entry that is not there.
pub fn safe(text: &str) -> Cow<'_, str> {
    if !text.contains(is_unsafe) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        let _ = match c as u32 {
            _ if !is_unsafe(c) => out.write_char(c),
            n if n < 256 => write!(out, "\\x{n:02x}"),
            n => write!(out, "\\u{n:04x}"),
        };
    }
    Cow::Owned(out)
}

#[derive(Default)]
struct Node {
    name: String,
    // Insertion-ordered, as the Python dict is; sorting happens at render time.
    children: Vec<Node>,
    by_name: HashMap<String, usize>,
    entry: Option<usize>,
}

impl Node {
    fn child(&mut self, name: &str) -> &mut Node {
        if let Some(&i) = self.by_name.get(name) {
            return &mut self.children[i];
        }
        self.by_name.insert(name.to_string(), self.children.len());
        self.children.push(Node {
            name: name.to_string(),
            ..Node::default()
        });
        self.children.last_mut().unwrap()
    }
}

fn build_tree(entries: &[Entry]) -> Node {
    let mut root = Node::default();
    for (i, entry) in entries.iter().enumerate() {
        let path = entry.path.replace('\\', "/");
        let parts: Vec<&str> = path
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect();
        if parts.is_empty() {
            continue;
        }
        let deepest = parts.len().min(MAX_DEPTH) - 1;
        let mut node = &mut root;
        for part in &parts[..deepest] {
            node = node.child(part);
        }
        node = node.child(&parts[deepest..].join("/"));
        node.entry = Some(i);
    }
    root
}

fn is_dir(node: &Node, entries: &[Entry]) -> bool {
    !node.children.is_empty() || node.entry.is_some_and(|i| entries[i].kind == Kind::Dir)
}

fn label(node: &Node, entries: &[Entry], show_size: bool) -> String {
    let name = safe(&node.name);
    if is_dir(node, entries) {
        return format!("{name}/");
    }
    let Some(i) = node.entry else {
        return name.into_owned();
    };
    let entry = &entries[i];
    if entry.kind == Kind::Symlink && !entry.linkname.is_empty() {
        return format!("{name} -> {}", safe(&entry.linkname));
    }
    if show_size {
        return format!("{name}  ({})", human_bytes(entry.size as f64));
    }
    name.into_owned()
}

/// Recursive, and no deeper than `MAX_DEPTH`.
fn render_children(
    node: &Node,
    prefix: &str,
    entries: &[Entry],
    out: &mut dyn Write,
    show_size: bool,
) -> io::Result<()> {
    // Directories first, then files, each alphabetically; stable, as Python's sort is.
    let mut items: Vec<&Node> = node.children.iter().collect();
    items.sort_by_cached_key(|n| (!is_dir(n, entries), n.name.to_lowercase()));
    let count = items.len();
    for (i, child) in items.into_iter().enumerate() {
        let last = i + 1 == count;
        writeln!(
            out,
            "{prefix}{}{}",
            if last { LAST } else { BRANCH },
            label(child, entries, show_size)
        )?;
        if !child.children.is_empty() {
            let deeper = format!("{prefix}{}", if last { BLANK } else { VERT });
            render_children(child, &deeper, entries, out, show_size)?;
        }
    }
    Ok(())
}

pub fn render_tree(entries: &[Entry], out: &mut dyn Write, show_size: bool) -> io::Result<()> {
    let root = build_tree(entries);
    out.write_all(b".\n")?;
    render_children(&root, "", entries, out, show_size)
}

pub fn render_long(entries: &[Entry], out: &mut dyn Write) -> io::Result<()> {
    for entry in entries {
        let when = entry
            .mtime
            .filter(|t| *t != 0.0)
            .and_then(utc_minute)
            .unwrap_or_else(|| "-".repeat(16));
        let suffix = if entry.linkname.is_empty() {
            String::new()
        } else {
            format!(" -> {}", safe(&entry.linkname))
        };
        writeln!(
            out,
            "{} {:>12} {}  {}{}",
            entry.mode_string(),
            thousands(entry.size),
            when,
            safe(&entry.path),
            suffix
        )?;
    }
    Ok(())
}

pub fn render_json(entries: &[Entry], out: &mut dyn Write, meta: Option<Value>) -> io::Result<()> {
    let mut payload = Map::new();
    payload.insert(
        "entries".into(),
        Value::Array(entries.iter().map(Entry::as_dict).collect()),
    );
    if let Some(meta) = meta {
        payload.insert("meta".into(), meta);
    }
    out.write_all(pyjson::pretty(&Value::Object(payload)).as_bytes())?;
    out.write_all(b"\n")
}

/// One compact line per entry, flushed as it is written.
pub fn ndjson_line(entry: &Entry, out: &mut dyn Write) -> io::Result<()> {
    out.write_all(pyjson::compact(&entry.as_dict()).as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<Entry> {
        let mut link = Entry::new("b/link", 0, Kind::Symlink);
        link.linkname = "../a.txt".into();
        vec![
            Entry::new("b/", 0, Kind::Dir),
            Entry::new("a.txt", 2048, Kind::File),
            Entry::new("b/Z.bin", 1, Kind::File),
            link,
            Entry::new("./c/d/e", 5, Kind::File),
        ]
    }

    #[test]
    fn tree_orders_dirs_first_case_insensitively() {
        let mut out = Vec::new();
        render_tree(&entries(), &mut out, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            ".\n├── b/\n│   ├── link -> ../a.txt\n│   └── Z.bin  (1 B)\n├── c/\n│   └── d/\n\
             │       └── e  (5 B)\n└── a.txt  (2.0 KiB)\n"
        );
    }

    #[test]
    fn tree_without_sizes() {
        let mut out = Vec::new();
        render_tree(&[Entry::new("x", 9, Kind::File)], &mut out, false).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), ".\n└── x\n");
    }

    #[test]
    fn long_columns() {
        let mut e = Entry::new("dir/file", 1_234_567, Kind::File);
        e.mode = Some(0o644);
        e.mtime = Some(1_700_000_000.0);
        let mut out = Vec::new();
        render_long(&[e, Entry::new("x", 0, Kind::File)], &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "-rw-r--r--    1,234,567 2023-11-14 22:13  dir/file\n\
             ??????????            0 ----------------  x\n"
        );
    }

    fn drawn(f: impl Fn(&[Entry], &mut dyn Write) -> io::Result<()>, entries: &[Entry]) -> String {
        let mut out = Vec::new();
        f(entries, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_name_cannot_drive_the_terminal() {
        let evil = "docs/\x1b[2J\x1b]0;t\x07\u{202e}gpj.\u{9b}1mexe\r\n";
        let mut link = Entry::new("l", 0, Kind::Symlink);
        link.linkname = evil.into();
        let entries = [Entry::new(evil, 1, Kind::File), link];
        for text in [
            drawn(|e, o| render_tree(e, o, true), &entries),
            drawn(render_long, &entries),
        ] {
            assert!(!text.contains(['\x1b', '\x07', '\u{202e}', '\u{9b}', '\r']));
            assert!(
                text.contains("\\x1b[2J") && text.contains("\\u202egpj"),
                "{text}"
            );
        }
        let plain = "Zażółć gęślą jaźń/文件 (1) – ok.txt";
        assert!(matches!(safe(plain), Cow::Borrowed(p) if p == plain));
    }

    #[test]
    fn a_very_deep_path_is_drawn() {
        let deep = Entry::new(format!("{}f", "d/".repeat(100_000)), 1, Kind::File);
        let text = drawn(|e, o| render_tree(e, o, true), &[deep]);
        assert!(text.len() < 2 << 20 && text.trim_end().ends_with("(1 B)"));
        assert_eq!(text.lines().count(), MAX_DEPTH + 1);
    }

    #[test]
    fn an_impossible_date_is_a_dash() {
        for mtime in [
            2f64.powi(64),
            -(2f64.powi(64)),
            f64::NAN,
            f64::INFINITY,
            253_402_300_800.0,
        ] {
            let mut e = Entry::new("f", 0, Kind::File);
            e.mtime = Some(mtime);
            let text = drawn(render_long, &[e.clone()]);
            assert!(text.contains(&"-".repeat(16)), "{text}");
            let json = drawn(|e, o| render_json(e, o, None), &[e]);
            serde_json::from_str::<Value>(&json).unwrap();
        }
    }
}
