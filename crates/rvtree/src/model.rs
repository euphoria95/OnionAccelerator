//! Archive entry model shared by every format parser.

use serde_json::{Map, Value};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Dir => "dir",
            Kind::Symlink => "symlink",
            Kind::Hardlink => "hardlink",
            Kind::Other => "other",
        }
    }
}

/// Where a RAR member's bytes are, and what is needed to get them back out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RarLocator {
    pub offset: u64,
    pub csize: u64,
    pub size: u64,
    pub method: u64,
    pub solid: bool,
    pub split: bool,
    pub crypt: bool,
    pub crc: Option<u32>,
    /// The member's own header: offset and length, for copying into a synthetic archive.
    pub hdr: (u64, u64),
}

/// Format-specific locator used by the extractors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Locator {
    #[default]
    None,
    /// Offset of the member's data in the (decoded) tar stream.
    Tar {
        offset: u64,
        size: u64,
        /// Where the stored pieces of a sparse member belong, as (offset, length). As
        /// declared: nothing has checked that they add up.
        sparse: Option<Arc<Vec<(i64, i64)>>>,
    },
    Zip {
        name: String,
        header_offset: u64,
    },
    SevenZip {
        folder: usize,
        offset: u64,
        size: u64,
        crc: Option<u32>,
    },
    Rar(RarLocator),
}

/// One member of a remote archive.
///
/// `size` is always the uncompressed size. `csize` is only set by formats that track a
/// per-member compressed size (zip and RAR do, 7z and tar do not).
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub csize: Option<u64>,
    pub mtime: Option<f64>,
    pub mode: Option<u64>,
    pub kind: Kind,
    pub linkname: String,
    pub locator: Locator,
}

impl Entry {
    pub fn new(path: impl Into<String>, size: u64, kind: Kind) -> Entry {
        Entry {
            path: path.into(),
            size,
            csize: None,
            mtime: None,
            mode: None,
            kind,
            linkname: String::new(),
            locator: Locator::None,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    /// `stat.filemode`, with the type taken from `kind` rather than from the mode bits.
    pub fn mode_string(&self) -> String {
        let Some(mode) = self.mode else {
            return "?".repeat(10);
        };
        let kind = match self.kind {
            Kind::Dir => 'd',
            Kind::Symlink => 'l',
            _ => '-',
        };
        let m = mode & 0o7777;
        let mut s = String::with_capacity(10);
        s.push(kind);
        let triad =
            |s: &mut String, r: u64, w: u64, x: u64, special: u64, set: char, unset: char| {
                s.push(if m & r != 0 { 'r' } else { '-' });
                s.push(if m & w != 0 { 'w' } else { '-' });
                s.push(match (m & x != 0, m & special != 0) {
                    (true, true) => set,
                    (false, true) => unset,
                    (true, false) => 'x',
                    (false, false) => '-',
                });
            };
        triad(&mut s, 0o400, 0o200, 0o100, 0o4000, 's', 'S');
        triad(&mut s, 0o040, 0o020, 0o010, 0o2000, 's', 'S');
        triad(&mut s, 0o004, 0o002, 0o001, 0o1000, 't', 'T');
        s
    }

    /// One entry as the object every JSON shape emits.
    ///
    /// This is the wire format: `-f json`, `-f ndjson` and the live event stream all
    /// describe a member the same way, and the way to guarantee that is for all three to
    /// call this.
    pub fn as_dict(&self) -> Value {
        let mut d = Map::new();
        d.insert("path".into(), Value::from(self.path.clone()));
        d.insert("size".into(), Value::from(self.size));
        d.insert("kind".into(), Value::from(self.kind.as_str()));
        if let Some(c) = self.csize {
            d.insert("csize".into(), Value::from(c));
        }
        // NaN is not JSON.
        if let Some(t) = self.mtime.filter(|t| t.is_finite()) {
            d.insert("mtime".into(), Value::from(t));
        }
        if let Some(m) = self.mode {
            d.insert("mode".into(), Value::from(m));
        }
        if !self.linkname.is_empty() {
            d.insert("linkname".into(), Value::from(self.linkname.clone()));
        }
        Value::Object(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_string_matches_filemode() {
        let mut e = Entry::new("a", 0, Kind::File);
        assert_eq!(e.mode_string(), "??????????");
        e.mode = Some(0o100644);
        assert_eq!(e.mode_string(), "-rw-r--r--");
        e.kind = Kind::Dir;
        e.mode = Some(0o755);
        assert_eq!(e.mode_string(), "drwxr-xr-x");
        e.kind = Kind::File;
        e.mode = Some(0o4755);
        assert_eq!(e.mode_string(), "-rwsr-xr-x");
        e.mode = Some(0o1644);
        assert_eq!(e.mode_string(), "-rw-r--r-T");
    }

    #[test]
    fn as_dict_omits_unset_fields() {
        let mut e = Entry::new("d/x", 5, Kind::File);
        assert_eq!(
            crate::pyjson::compact(&e.as_dict()),
            r#"{"path":"d/x","size":5,"kind":"file"}"#
        );
        e.csize = Some(3);
        e.mtime = Some(1.5);
        e.mode = Some(420);
        e.linkname = "t".into();
        assert_eq!(
            crate::pyjson::compact(&e.as_dict()),
            r#"{"path":"d/x","size":5,"kind":"file","csize":3,"mtime":1.5,"mode":420,"linkname":"t"}"#
        );
    }
}
