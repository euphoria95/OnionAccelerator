//! Walking a tar archive that lives behind a seekable, range-backed file.
//!
//! A tar has no index, so the only way to enumerate it is to follow the chain of
//! 512-byte headers, skipping over each member's data. The reference delegated this to
//! the stdlib's `tarfile`, which made `tarfile` the definition of what a listing says —
//! names, kinds, how pax and GNU continuation records combine — and also of *which reads
//! it issues*, since every seek and read on a range-backed file is a potential request.
//! This module reproduces both: the parsing rules, and the exact read sequence.

use super::bounded::{self, Pieces, Sink};
use super::segment::{locate, Kind as SegKind, MIN_SEGMENTED_SIZE};
use crate::budget::Budget;
use crate::error::{Error, Result};
use crate::fileio::{FileLike, ReadAt};
use crate::model::{Entry, Kind, Locator};
use log::{debug, warn};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{mpsc, Arc};

pub const BLOCK: u64 = 512;
pub const USTAR_MAGICS: [&[u8]; 2] = [b"ustar\x00", b"ustar "];

/// A real member has two or three: a pax header, a long name, a long link.
const MAX_CHAINED: u32 = 100;

const AREGTYPE: u8 = 0;
const LNKTYPE: u8 = b'1';
const SYMTYPE: u8 = b'2';
const DIRTYPE: u8 = b'5';
const GNUTYPE_LONGNAME: u8 = b'L';
const GNUTYPE_LONGLINK: u8 = b'K';
const GNUTYPE_SPARSE: u8 = b'S';
const XHDTYPE: u8 = b'x';
const XGLTYPE: u8 = b'g';
const SOLARIS_XHDTYPE: u8 = b'X';

const SUPPORTED: &[u8] = b"0\x0012567 34LKS";
const REGULAR: &[u8] = b"0\x007S";

fn supported(t: u8) -> bool {
    t != b' ' && SUPPORTED.contains(&t)
}

fn regular(t: u8) -> bool {
    REGULAR.contains(&t)
}

/// One header as `tarfile.TarInfo` holds it.
#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub linkname: String,
    pub size: i64,
    pub mtime: f64,
    pub mode: i64,
    pub typeflag: u8,
    /// Offset of the first header belonging to this member (a pax or GNU record, if any).
    pub offset: u64,
    pub offset_data: u64,
    /// The stored pieces of a sparse member: (offset, length).
    pub sparse: Option<Vec<(i64, i64)>>,
    /// An old GNU sparse header's own fields, until `proc_sparse` has used them:
    /// whether the map continues, and the size with the holes in.
    sparse_header: Option<(bool, i64)>,
}

impl Member {
    fn isdir(&self) -> bool {
        self.typeflag == DIRTYPE
    }

    fn isreg(&self) -> bool {
        regular(self.typeflag)
    }

    pub fn to_entry(&self) -> Entry {
        let kind = if self.isdir() {
            Kind::Dir
        } else if self.typeflag == SYMTYPE {
            Kind::Symlink
        } else if self.typeflag == LNKTYPE {
            Kind::Hardlink
        } else if self.isreg() {
            Kind::File
        } else {
            Kind::Other
        };
        let size = self.size.max(0) as u64;
        Entry {
            path: self.name.clone(),
            size,
            csize: None,
            mtime: Some(self.mtime),
            mode: Some(self.mode.max(0) as u64),
            kind,
            linkname: self.linkname.clone(),
            locator: Locator::Tar {
                offset: self.offset_data,
                size,
                sparse: self
                    .sparse
                    .as_ref()
                    .filter(|map| !map.is_empty())
                    .map(|map| Arc::new(map.clone())),
            },
        }
    }
}

/// `tarfile`'s header exception hierarchy, as `next()` dispatches on it.
enum HeaderError {
    Empty,
    Truncated,
    Eof,
    Invalid(String),
    Subsequent(String),
}

/// Why reading the next member failed: the archive (a `tarfile.TarError`), or something
/// underneath it — a transport failure, a decoder error — that must not be swallowed.
pub enum TarError {
    Read(String),
    Other(Error),
}

impl From<Error> for TarError {
    fn from(e: Error) -> TarError {
        TarError::Other(e)
    }
}

enum Fail {
    Header(HeaderError),
    Other(Error),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        Fail::Other(e)
    }
}

impl From<HeaderError> for Fail {
    fn from(e: HeaderError) -> Fail {
        Fail::Header(e)
    }
}

fn nts(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// A number field: octal text, or GNU's base-256 when the high bit is set.
fn nti(s: &[u8]) -> std::result::Result<i64, HeaderError> {
    if s[0] == 0o200 || s[0] == 0o377 {
        let mut n: i128 = 0;
        for &b in &s[1..] {
            n = (n << 8) + b as i128;
        }
        if s[0] == 0o377 {
            n -= 256i128.pow((s.len() - 1) as u32);
        }
        return Ok(n.clamp(i64::MIN as i128, i64::MAX as i128) as i64);
    }
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    let text = std::str::from_utf8(&s[..end])
        .map_err(|_| HeaderError::Invalid("invalid header".into()))?;
    if !text.is_ascii() {
        return Err(HeaderError::Invalid("invalid header".into()));
    }
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    if text.is_empty() {
        return Ok(0);
    }
    i64::from_str_radix(text, 8).map_err(|_| HeaderError::Invalid("invalid header".into()))
}

fn calc_chksums(buf: &[u8]) -> (i64, i64) {
    let mut unsigned: i64 = 256;
    let mut signed: i64 = 256;
    for (i, &b) in buf.iter().enumerate() {
        if (148..156).contains(&i) {
            continue;
        }
        unsigned += b as i64;
        signed += b as i8 as i64;
    }
    (unsigned, signed)
}

fn block(count: i64) -> std::result::Result<u64, HeaderError> {
    if count < 0 {
        return Err(HeaderError::Invalid("invalid offset".into()));
    }
    let count = count as u64;
    Ok(count.div_ceil(BLOCK) * BLOCK)
}

/// One (offset, length) pair of an old GNU sparse map, or `None` if it is not one.
fn sparse_struct(buf: &[u8], at: usize) -> Option<(i64, i64)> {
    Some((
        nti(&buf[at..at + 12]).ok()?,
        nti(&buf[at + 12..at + 24]).ok()?,
    ))
}

/// Pair up a flat list of numbers, dropping an odd one at the end.
fn pairs(numbers: &[i64]) -> Vec<(i64, i64)> {
    numbers.chunks_exact(2).map(|p| (p[0], p[1])).collect()
}

fn number(raw: &[u8]) -> Option<i64> {
    std::str::from_utf8(raw).ok()?.trim().parse().ok()
}

fn frombuf(buf: &[u8], dircheck: bool) -> std::result::Result<Member, HeaderError> {
    if buf.is_empty() {
        return Err(HeaderError::Empty);
    }
    if buf.len() as u64 != BLOCK {
        return Err(HeaderError::Truncated);
    }
    if buf.iter().all(|&b| b == 0) {
        return Err(HeaderError::Eof);
    }
    let chksum = nti(&buf[148..156])?;
    let (u, s) = calc_chksums(buf);
    if chksum != u && chksum != s {
        return Err(HeaderError::Invalid("bad checksum".into()));
    }
    let mut m = Member {
        name: nts(&buf[0..100]),
        mode: nti(&buf[100..108])?,
        size: 0,
        mtime: 0.0,
        typeflag: buf[156],
        linkname: nts(&buf[157..257]),
        offset: 0,
        offset_data: 0,
        sparse: None,
        sparse_header: None,
    };
    nti(&buf[108..116])?; // uid
    nti(&buf[116..124])?; // gid
    m.size = nti(&buf[124..136])?;
    m.mtime = nti(&buf[136..148])? as f64;
    nti(&buf[329..337])?; // devmajor
    nti(&buf[337..345])?; // devminor
    let prefix = nts(&buf[345..500]);

    // Old V7 tar represents a directory as a regular file with a trailing slash.
    if dircheck && m.typeflag == AREGTYPE && m.name.ends_with('/') {
        m.typeflag = DIRTYPE;
    }
    if m.typeflag == GNUTYPE_SPARSE {
        let isextended = buf[482] != 0;
        let origsize = nti(&buf[483..495])?;
        let mut map = Vec::new();
        for at in (386..482).step_by(24) {
            match sparse_struct(buf, at) {
                Some(piece) => map.push(piece),
                None => break,
            }
        }
        m.sparse = Some(map);
        m.sparse_header = Some((isextended, origsize));
    }
    if m.isdir() {
        m.name = m.name.trim_end_matches('/').to_string();
    }
    if !prefix.is_empty()
        && ![GNUTYPE_LONGNAME, GNUTYPE_LONGLINK, GNUTYPE_SPARSE].contains(&m.typeflag)
    {
        m.name = format!("{prefix}/{}", m.name);
    }
    Ok(m)
}

/// `tarfile.TarFile` opened `r:` over a file object, reading only.
pub struct TarReader {
    f: Box<dyn FileLike>,
    /// Where the next header is expected.
    pub offset: u64,
    pax_headers: BTreeMap<String, String>,
    firstmember: Option<Member>,
    budget: Arc<Budget>,
    /// Bytes read since the last member: its extended headers and its sparse map can
    /// each be of any length, and it is what they come to together that is limited.
    header_bytes: u64,
    /// Headers in a row that only describe the next one.
    chained: u32,
}

impl TarReader {
    /// Open at the file's current position, reading the first member eagerly as
    /// `TarFile.__init__` does. A first header that will not parse is an error here.
    pub fn open(f: Box<dyn FileLike>) -> std::result::Result<TarReader, TarError> {
        let offset = f.tell();
        let budget = f.budget();
        let mut t = TarReader {
            f,
            budget,
            header_bytes: 0,
            chained: 0,
            offset,
            pax_headers: BTreeMap::new(),
            firstmember: None,
        };
        t.firstmember = t.read_next()?;
        Ok(t)
    }

    pub fn into_inner(self) -> Box<dyn FileLike> {
        self.f
    }

    pub fn file(&mut self) -> &mut (dyn FileLike + 'static) {
        self.f.as_mut()
    }

    fn read(&mut self, n: u64) -> Result<Vec<u8>> {
        self.budget
            .metadata(self.header_bytes.saturating_add(n), "one tar header")?;
        let data = self.f.read(n)?;
        self.header_bytes += data.len() as u64;
        Ok(data)
    }

    /// The next member, or `None` at the end of the archive.
    pub fn next_member(&mut self) -> std::result::Result<Option<Member>, TarError> {
        self.header_bytes = 0;
        self.chained = 0;
        if let Some(m) = self.firstmember.take() {
            return Ok(Some(m));
        }
        self.read_next()
    }

    fn read_next(&mut self) -> std::result::Result<Option<Member>, TarError> {
        // Advance the file pointer, proving the byte before the header exists.
        if self.offset != self.f.tell() {
            if self.offset == 0 {
                return Ok(None);
            }
            self.f.seek(self.offset - 1);
            if self.read(1)?.is_empty() {
                return Err(TarError::Read("unexpected end of data".into()));
            }
        }
        match self.fromtarfile(true) {
            Ok(m) => Ok(Some(m)),
            Err(Fail::Other(e)) => Err(TarError::Other(e)),
            Err(Fail::Header(h)) => {
                let at_start = self.offset == 0;
                match h {
                    HeaderError::Eof => Ok(None),
                    HeaderError::Subsequent(msg) => Err(TarError::Read(msg)),
                    HeaderError::Empty if at_start => Err(TarError::Read("empty file".into())),
                    HeaderError::Truncated if at_start => {
                        Err(TarError::Read("truncated header".into()))
                    }
                    HeaderError::Invalid(msg) if at_start => Err(TarError::Read(msg)),
                    _ => Ok(None),
                }
            }
        }
    }

    fn fromtarfile(&mut self, dircheck: bool) -> std::result::Result<Member, Fail> {
        let buf = self.read(BLOCK)?;
        let mut m = frombuf(&buf, dircheck)?;
        m.offset = self.f.tell() - BLOCK;
        self.proc_member(m)
    }

    fn subsequent(&mut self) -> std::result::Result<Member, Fail> {
        // Each one is a level of recursion. The reference has Python's own limit on that;
        // here it would be the end of the stack, and of the process.
        self.chained += 1;
        if self.chained > MAX_CHAINED {
            return Err(Fail::Other(Error::parser(
                "too many headers in a row before one member",
            )));
        }
        match self.fromtarfile(false) {
            Err(Fail::Header(h)) => {
                let msg = match h {
                    HeaderError::Empty => "empty header".to_string(),
                    HeaderError::Truncated => "truncated header".to_string(),
                    HeaderError::Eof => "end of file header".to_string(),
                    HeaderError::Invalid(m) | HeaderError::Subsequent(m) => m,
                };
                Err(Fail::Header(HeaderError::Subsequent(msg)))
            }
            other => other,
        }
    }

    fn proc_member(&mut self, m: Member) -> std::result::Result<Member, Fail> {
        match m.typeflag {
            GNUTYPE_LONGNAME | GNUTYPE_LONGLINK => {
                self.budget
                    .metadata(m.size.max(0) as u64, "one tar header")?;
                self.proc_gnulong(m)
            }
            GNUTYPE_SPARSE => self.proc_sparse(m),
            XHDTYPE | XGLTYPE | SOLARIS_XHDTYPE => {
                self.budget
                    .metadata(m.size.max(0) as u64, "one tar header")?;
                self.proc_pax(m)
            }
            _ => self.proc_builtin(m),
        }
    }

    fn proc_builtin(&mut self, mut m: Member) -> std::result::Result<Member, Fail> {
        m.offset_data = self.f.tell();
        let mut offset = m.offset_data;
        if m.isreg() || !supported(m.typeflag) {
            offset += block(m.size)?;
        }
        self.offset = offset;
        let globals = self.pax_headers.clone();
        apply_pax_info(&mut m, &globals);
        if m.isdir() {
            m.name = m.name.trim_end_matches('/').to_string();
        }
        Ok(m)
    }

    fn proc_gnulong(&mut self, m: Member) -> std::result::Result<Member, Fail> {
        let buf = self.read(block(m.size)?)?;
        let mut next = self.subsequent()?;
        next.offset = m.offset;
        if m.typeflag == GNUTYPE_LONGNAME {
            next.name = nts(&buf);
        } else {
            next.linkname = nts(&buf);
        }
        if next.isdir() {
            if let Some(stripped) = next.name.strip_suffix('/') {
                next.name = stripped.to_string();
            }
        }
        Ok(next)
    }

    fn proc_sparse(&mut self, mut m: Member) -> std::result::Result<Member, Fail> {
        let (mut isextended, origsize) = m.sparse_header.take().unwrap_or((false, m.size));
        let mut map = m.sparse.take().unwrap_or_default();
        while isextended {
            let buf = self.read(BLOCK)?;
            if (buf.len() as u64) < BLOCK {
                return Err(bad_map());
            }
            for at in (0..504).step_by(24) {
                match sparse_struct(&buf, at) {
                    Some((offset, length)) if offset != 0 && length != 0 => {
                        map.push((offset, length))
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            isextended = buf[504] != 0;
        }
        m.sparse = Some(map);
        m.offset_data = self.f.tell();
        self.offset = m.offset_data + block(m.size)?;
        m.size = origsize;
        Ok(m)
    }

    fn proc_pax(&mut self, m: Member) -> std::result::Result<Member, Fail> {
        let buf = self.read(block(m.size)?)?;
        let mut headers = self.pax_headers.clone();
        let mut raw: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let invalid = || Fail::Header(HeaderError::Invalid("invalid header".into()));
        let mut pos = 0usize;
        while pos < buf.len() && buf[pos] != 0 {
            // "%d %s=%s\n": the length counts the whole record, itself included.
            let digits = buf[pos..]
                .iter()
                .take(21)
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits == 0 || digits > 20 || buf.get(pos + digits) != Some(&b' ') {
                return Err(invalid());
            }
            let length: usize = std::str::from_utf8(&buf[pos..pos + digits])
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid)?;
            if length < 5 || pos + length > buf.len() {
                return Err(invalid());
            }
            let value_end = pos + length - 1;
            let record = &buf[pos + digits + 1..value_end];
            let eq = record.iter().position(|&b| b == b'=');
            let Some(eq) = eq.filter(|&e| e > 0) else {
                return Err(invalid());
            };
            if buf[value_end] != b'\n' {
                return Err(invalid());
            }
            raw.push((record[..eq].to_vec(), record[eq + 1..].to_vec()));
            pos += length;
        }
        for (k, v) in &raw {
            headers.insert(
                String::from_utf8_lossy(k).into_owned(),
                String::from_utf8_lossy(v).into_owned(),
            );
        }
        if m.typeflag == XGLTYPE {
            self.pax_headers = headers.clone();
        }

        let mut next = self.subsequent()?;

        if let Some(map) = headers.get("GNU.sparse.map") {
            // GNU sparse 0.1: the map in one value.
            let numbers: Option<Vec<i64>> = map.split(',').map(|x| number(x.as_bytes())).collect();
            next.sparse = Some(pairs(&numbers.ok_or_else(bad_map)?));
        } else if headers.contains_key("GNU.sparse.size") {
            // GNU sparse 0.0: the map as repeated records.
            let column = |name: &[u8]| -> Option<Vec<i64>> {
                raw.iter()
                    .filter(|(k, _)| k == name)
                    .map(|(_, v)| number(v))
                    .collect()
            };
            let offsets = column(b"GNU.sparse.offset").ok_or_else(invalid)?;
            let lengths = column(b"GNU.sparse.numbytes").ok_or_else(invalid)?;
            next.sparse = Some(offsets.into_iter().zip(lengths).collect());
        } else if headers.get("GNU.sparse.major").map(String::as_str) == Some("1")
            && headers.get("GNU.sparse.minor").map(String::as_str) == Some("0")
        {
            next.sparse = Some(self.sparse_map_1_0()?);
            next.offset_data = self.f.tell();
        }

        if m.typeflag == XHDTYPE || m.typeflag == SOLARIS_XHDTYPE {
            apply_pax_info(&mut next, &headers);
            if let Some(size) = headers.get("size") {
                // The size replaced here is the stored one, map included, so it counts
                // from the header and not from where a sparse map ended.
                let mut offset = next.offset + BLOCK;
                if next.isreg() || !supported(next.typeflag) {
                    offset += block(number(size.as_bytes()).unwrap_or(0))?;
                }
                self.offset = offset;
            }
            next.offset = m.offset;
        }
        Ok(next)
    }
}

impl TarReader {
    /// GNU sparse 1.0 keeps its map at the front of the data area: a count of pieces, then
    /// that many pairs, one number to a line, padded to a block.
    fn sparse_map_1_0(&mut self) -> std::result::Result<Vec<(i64, i64)>, Fail> {
        let mut buf = self.read(BLOCK)?;
        let mut pos = 0;
        let mut numbers: Vec<i64> = Vec::new();
        let mut want: Option<u64> = None;
        while want.is_none_or(|w| (numbers.len() as u64) < w) {
            let Some(len) = buf[pos..].iter().position(|&b| b == b'\n') else {
                buf.drain(..pos);
                pos = 0;
                let more = self.read(BLOCK)?;
                // No number is a block long, so a line that is still open is not one.
                if more.is_empty() || buf.len() as u64 > BLOCK {
                    return Err(bad_map());
                }
                buf.extend_from_slice(&more);
                continue;
            };
            let n = number(&buf[pos..pos + len]).ok_or_else(bad_map)?;
            pos += len + 1;
            if want.is_none() {
                let pieces = n.max(0) as u64;
                self.budget.count(pieces, "pieces in one sparse file")?;
                want = Some(pieces * 2);
            } else {
                numbers.push(n);
            }
        }
        Ok(pairs(&numbers))
    }
}

/// Not one of `tarfile`'s own errors in the reference but whatever `int()` or an index
/// raised, which it does not treat as a damaged tail: the listing stops and says so.
fn bad_map() -> Fail {
    Fail::Other(Error::parser("a sparse member's map does not add up"))
}

/// Replace fields with supplemental information from a pax header.
fn apply_pax_info(m: &mut Member, headers: &BTreeMap<String, String>) {
    for (k, v) in headers {
        match k.as_str() {
            "GNU.sparse.name" => m.name = v.clone(),
            "GNU.sparse.size" | "GNU.sparse.realsize" => {
                m.size = v.trim().parse().unwrap_or(m.size)
            }
            "path" => m.name = v.trim_end_matches('/').to_string(),
            "linkpath" => m.linkname = v.clone(),
            "size" => m.size = v.trim().parse().unwrap_or(0),
            "mtime" => m.mtime = v.trim().parse().unwrap_or(0.0),
            _ => {}
        }
    }
}

/// A lazy walk over a tar header chain, optionally bounded to one stretch of it.
///
/// `start` and `stop` bound the walk, which is what lets several walkers cover an
/// archive at once. Seeking before opening keeps member offsets absolute.
pub struct TarWalk {
    source: Option<Box<dyn FileLike>>,
    tf: Option<TarReader>,
    limit: Option<u64>,
    stop: Option<u64>,
    count: u64,
    /// Where the walk stopped: the offset the next walker would have to start from.
    pub cursor: u64,
    done: bool,
}

impl TarWalk {
    pub fn new(
        mut f: Box<dyn FileLike>,
        limit: Option<u64>,
        start: Option<u64>,
        stop: Option<u64>,
    ) -> TarWalk {
        if let Some(s) = start {
            f.seek(s);
        }
        let cursor = start.unwrap_or(0);
        TarWalk {
            source: Some(f),
            tf: None,
            limit,
            stop,
            count: 0,
            cursor,
            done: false,
        }
    }

    /// Give the file back, e.g. to read a member after locating it.
    pub fn into_inner(self) -> Option<Box<dyn FileLike>> {
        match self.tf {
            Some(tf) => Some(tf.into_inner()),
            None => self.source,
        }
    }

    pub fn file(&mut self) -> Option<&mut (dyn FileLike + 'static)> {
        match &mut self.tf {
            Some(tf) => Some(tf.file()),
            None => self.source.as_deref_mut(),
        }
    }
}

impl Iterator for TarWalk {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        if self.done {
            return None;
        }
        if self.tf.is_none() {
            let f = self.source.take()?;
            match TarReader::open(f) {
                Ok(tf) => self.tf = Some(tf),
                Err(e) => {
                    self.done = true;
                    return Some(Err(match e {
                        TarError::Read(msg) => Error::Parser(msg),
                        TarError::Other(e) => e,
                    }));
                }
            }
        }
        let tf = self.tf.as_mut().unwrap();
        let member = match tf.next_member() {
            Ok(Some(m)) => m,
            // A truncated or damaged tail should not discard what was already read.
            Ok(None) | Err(TarError::Read(_)) => {
                debug!("tar walk finished after {} entries", self.count);
                self.done = true;
                return None;
            }
            Err(TarError::Other(e)) => {
                self.done = true;
                return Some(Err(e));
            }
        };
        // Bound on the member's own header offset, not on the reader's: opening reads
        // the first member eagerly, so the reader is already past it.
        if self.stop.is_some_and(|stop| member.offset >= stop) {
            self.cursor = member.offset;
            self.done = true;
            return None;
        }
        self.count += 1;
        self.cursor = tf.offset;
        if self.limit.is_some_and(|l| self.count >= l) {
            self.done = true;
        }
        Some(Ok(member.to_entry()))
    }
}

type Segment = (Vec<Entry>, Option<u64>, Box<dyn FileLike>);

/// A finished segment walk: its entries and stop offset, and the reader handed back.
type Walked = (Result<(Vec<Entry>, u64)>, Box<dyn FileLike>);

/// One bounded stretch of the chain, plus the offset the walk stopped at.
fn walk_segment(f: Box<dyn FileLike>, start: u64, stop: Option<u64>) -> Walked {
    let budget = f.budget();
    let mut walk = TarWalk::new(f, None, Some(start), stop);
    let entries = crate::budget::gather(&budget, walk.by_ref());
    let cursor = walk.cursor;
    let f = walk
        .into_inner()
        .expect("a walk always gives its reader back");
    (entries.map(|e| (e, cursor)), f)
}

/// Walk the header chain with several walkers at once.
///
/// Same scheme as the RAR walker, and safe for the same reason: walker 0 starts at
/// offset zero, which is right by construction, and every later walker's entries are
/// used only once the walker before it has arrived at exactly the offset it began from.
/// `independent` makes a second reader with its own position, or `None` when the source
/// cannot (a spool), which keeps the walk serial.
pub fn walk_parallel(
    fp: Box<dyn FileLike>,
    probe: Arc<dyn ReadAt>,
    independent: &dyn Fn() -> Option<Box<dyn FileLike>>,
    limit: Option<u64>,
    segments: usize,
) -> Result<Box<dyn Iterator<Item = Result<Entry>> + Send>> {
    let size = fp.size();
    if segments < 2 || size < MIN_SEGMENTED_SIZE {
        return Ok(Box::new(TarWalk::new(fp, limit, None, None)));
    }
    let starts = locate(probe.as_ref(), SegKind::Tar, 0, size, segments)?;
    let views: Vec<Option<Box<dyn FileLike>>> = starts[1..].iter().map(|_| independent()).collect();
    if starts.len() < 2 || views.iter().any(Option::is_none) {
        return Ok(Box::new(TarWalk::new(fp, limit, None, None)));
    }
    let mut readers: Vec<Box<dyn FileLike>> = vec![fp];
    readers.extend(views.into_iter().flatten());
    let bounds: Vec<(u64, Option<u64>)> = (0..starts.len())
        .map(|i| (starts[i], starts.get(i + 1).copied()))
        .collect();
    let mut receivers = VecDeque::new();
    for (i, reader) in readers.into_iter().enumerate() {
        let (start, stop) = bounds[i];
        let (tx, rx) = mpsc::channel::<Result<Segment>>();
        std::thread::Builder::new()
            .name("rv-walk".into())
            .spawn(move || {
                let (r, f) = walk_segment(reader, start, stop);
                let out = match r {
                    Ok((entries, at)) => Ok((entries, Some(at), f)),
                    Err(e) if i == 0 => Err(e),
                    Err(e) => {
                        debug!("segment at {start} did not parse ({e}); it will be re-walked");
                        Ok((Vec::new(), None, f))
                    }
                };
                let _ = tx.send(out);
            })
            .map_err(Error::Io)?;
        receivers.push_back(rx);
    }
    Ok(Box::new(TarSegments {
        starts,
        bounds,
        receivers,
        index: 0,
        frontier: 0,
        buffer: VecDeque::new(),
        yielded: 0,
        limit: limit.filter(|l| *l > 0),
        done: false,
    }))
}

struct TarSegments {
    starts: Vec<u64>,
    bounds: Vec<(u64, Option<u64>)>,
    receivers: VecDeque<mpsc::Receiver<Result<Segment>>>,
    index: usize,
    frontier: u64,
    buffer: VecDeque<Entry>,
    yielded: u64,
    limit: Option<u64>,
    done: bool,
}

impl TarSegments {
    fn next_segment(&mut self) -> Result<bool> {
        let Some(rx) = self.receivers.pop_front() else {
            return Ok(false);
        };
        let i = self.index;
        self.index += 1;
        let (mut entries, mut exit_at, reader) = rx
            .recv()
            .map_err(|_| Error::archive("a segment walker exited without reporting"))??;
        if i == 0 {
            self.frontier = self.starts[0];
        } else {
            if self.frontier < self.starts[i] {
                debug!("chain ended at {}, before segment {i}", self.frontier);
                self.receivers.clear();
                return Ok(false);
            }
            if self.frontier != self.starts[i] || exit_at.is_none() {
                warn!(
                    "segment {i} started at {} but the chain arrives at {}; that boundary was not \
                     a real header, re-walking serially",
                    self.starts[i], self.frontier
                );
                let (r, _) = walk_segment(reader, self.frontier, self.bounds[i].1);
                let (e, at) = r?;
                entries = e;
                exit_at = Some(at);
            }
        }
        self.frontier = exit_at.unwrap_or(self.frontier);
        self.buffer.extend(entries);
        Ok(true)
    }
}

impl Iterator for TarSegments {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        loop {
            if self.done {
                return None;
            }
            if let Some(e) = self.buffer.pop_front() {
                self.yielded += 1;
                if self.limit.is_some_and(|l| self.yielded >= l) {
                    self.done = true;
                }
                return Some(Ok(e));
            }
            match self.next_segment() {
                Ok(true) => {}
                Ok(false) => {
                    self.done = true;
                    return None;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// One member's bytes, with the holes of a sparse one filled in. `fetch` reads the archive
/// (or the stream inside the .xz) positionally, `step` bytes at most.
pub fn read_member(
    mut fetch: impl FnMut(u64, u64) -> Result<Vec<u8>>,
    step: u64,
    locator: &Locator,
    sink: Sink,
) -> Result<()> {
    let Locator::Tar {
        offset,
        size,
        sparse,
    } = locator
    else {
        return Err(Error::archive("not a tar member"));
    };
    let (mut offset, size) = (*offset, *size);
    let mut stored = |offset: u64, length: u64, sink: Sink| {
        let mut pieces = Pieces::new(&mut fetch, offset, length, step);
        bounded::copy(&mut pieces, length, "this member", sink)
    };
    let Some(map) = sparse else {
        return stored(offset, size, sink);
    };
    let mut at = 0u64;
    for &(start, length) in map.iter() {
        if length == 0 {
            continue; // how GNU tar pads the map, and marks its end
        }
        let piece = u64::try_from(start).ok().zip(u64::try_from(length).ok());
        let Some((start, length)) = piece.filter(|&(s, n)| s >= at && s + n <= size) else {
            return Err(Error::parser("a sparse member's map does not add up"));
        };
        bounded::zeros(start - at, sink)?;
        stored(offset, length, sink)?;
        offset += length;
        at = start + length;
    }
    bounded::zeros(size - at, sink)
}

/// A header found in an isolated chunk: (absolute offset, name, size, typeflag).
pub type Found = (u64, String, u64, char);

/// Find tar headers in an isolated chunk, without knowing the entry chain.
///
/// Validates the ustar magic *and* the header checksum, which makes false positives
/// vanishingly unlikely. Used for segment boundaries and cost estimates, not listing.
pub fn scan_headers(plain: &[u8], base: u64) -> Vec<Found> {
    let mut found = Vec::new();
    if plain.len() < BLOCK as usize {
        return found;
    }
    let mut off = 0usize;
    while off + BLOCK as usize <= plain.len() {
        let h = &plain[off..off + BLOCK as usize];
        off += BLOCK as usize;
        if !USTAR_MAGICS.contains(&&h[257..263]) {
            continue;
        }
        let field = |r: std::ops::Range<usize>| -> Option<u64> {
            let raw = h[r].split(|&b| b == 0).next().unwrap_or(&[]);
            let text = std::str::from_utf8(raw).ok()?.trim();
            if text.is_empty() {
                return Some(0);
            }
            u64::from_str_radix(text, 8).ok()
        };
        let Some(want) = field(148..156) else {
            continue;
        };
        // The checksum is computed with its own field treated as eight spaces.
        let sum: u64 = h[..148].iter().map(|&b| b as u64).sum::<u64>()
            + 256
            + h[156..].iter().map(|&b| b as u64).sum::<u64>();
        if sum != want {
            continue;
        }
        let name_raw = h[0..100].split(|&b| b == 0).next().unwrap_or(&[]);
        let name = String::from_utf8_lossy(name_raw).into_owned();
        let size = field(124..136).unwrap_or(0);
        let typeflag = if h[156] != 0 { h[156] as char } else { '0' };
        found.push((base + (off as u64 - BLOCK), name, size, typeflag));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fileio::MemFile;

    fn header(name: &str, size: u64, typeflag: u8) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"14616000000\0");
        h[156] = typeflag;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u64 = h.iter().map(|&b| b as u64).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    fn archive(members: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data, t) in members {
            out.extend(header(name, data.len() as u64, *t));
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend(vec![0u8; 1024]);
        out
    }

    #[test]
    fn walks_members() {
        let tar = archive(&[
            ("d/", b"", b'5'),
            ("d/a.txt", b"hello", b'0'),
            ("d/l", b"", b'2'),
        ]);
        let walk = TarWalk::new(Box::new(MemFile::new(tar)), None, None, None);
        let entries: Vec<Entry> = walk.map(|e| e.unwrap()).collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, "d");
        assert_eq!(entries[0].kind, Kind::Dir);
        assert_eq!(entries[1].size, 5);
        assert_eq!(
            entries[1].locator,
            Locator::Tar {
                offset: 1024,
                size: 5,
                sparse: None
            }
        );
        assert_eq!(entries[2].kind, Kind::Symlink);
        assert_eq!(entries[1].mode, Some(0o644));
    }

    #[test]
    fn pax_and_longname_override() {
        let pax_body = b"29 path=a/very/long/name.bin\n";
        let mut tar = archive(&[("././@PaxHeader", pax_body, b'x'), ("short", b"xy", b'0')]);
        let walk = TarWalk::new(Box::new(MemFile::new(tar.clone())), None, None, None);
        let e: Vec<Entry> = walk.map(|e| e.unwrap()).collect();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].path, "a/very/long/name.bin");
        tar = archive(&[
            ("././@LongLink", b"gnu/long/name\0", b'L'),
            ("trunc", b"z", b'0'),
        ]);
        let walk = TarWalk::new(Box::new(MemFile::new(tar)), None, None, None);
        let e: Vec<Entry> = walk.map(|e| e.unwrap()).collect();
        assert_eq!(e[0].path, "gnu/long/name");
    }

    #[test]
    fn garbage_is_a_parser_error_at_offset_zero() {
        let walk = TarWalk::new(Box::new(MemFile::new(vec![7u8; 2048])), None, None, None);
        let first = walk.into_iter().next().unwrap();
        assert!(matches!(first, Err(Error::Parser(m)) if m == "invalid header"));
        let empty = TarWalk::new(Box::new(MemFile::new(Vec::new())), None, None, None)
            .next()
            .unwrap();
        assert!(matches!(empty, Err(Error::Parser(m)) if m == "empty file"));
    }

    #[test]
    fn scan_finds_aligned_headers() {
        let tar = archive(&[("a", b"1", b'0'), ("b", b"22", b'0')]);
        let found = scan_headers(&tar, 0);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].0, 1024);
        assert_eq!(found[1].1, "b");
    }

    /// A header block, and after it as much of `filler` as anyone cares to read.
    struct Endless {
        head: Vec<u8>,
        filler: &'static [u8],
        pos: u64,
        read: Arc<std::sync::atomic::AtomicU64>,
        budget: Arc<Budget>,
    }

    impl FileLike for Endless {
        fn read(&mut self, n: u64) -> Result<Vec<u8>> {
            assert!(n <= 4 << 20, "asked for {n} bytes at once");
            let out: Vec<u8> = (self.pos..self.pos + n)
                .map(|i| match self.head.get(i as usize) {
                    Some(&b) => b,
                    None => self.filler[(i as usize - self.head.len()) % self.filler.len()],
                })
                .collect();
            self.pos += n;
            self.read.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            Ok(out)
        }
        fn seek(&mut self, pos: u64) {
            self.pos = pos;
        }
        fn tell(&self) -> u64 {
            self.pos
        }
        fn size(&self) -> u64 {
            1 << 40
        }
        fn budget(&self) -> Arc<Budget> {
            self.budget.clone()
        }
    }

    /// List it under a 2 MiB header limit; what came out first, and how much was read.
    fn list_endless(head: Vec<u8>, filler: &'static [u8]) -> (Option<Result<Entry>>, u64) {
        let read = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let f = Endless {
            head,
            filler,
            pos: 0,
            read: read.clone(),
            budget: Budget::new(crate::budget::Limits {
                max_metadata: 2 << 20,
                ..Default::default()
            }),
        };
        let first = TarWalk::new(Box::new(f), None, None, None).next();
        (first, read.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn assert_limited(result: Option<Result<Entry>>, flag: &str) {
        match result {
            Some(Err(Error::Budget(m))) => assert!(m.contains(flag), "{m}"),
            other => panic!("expected a limit, got {other:?}"),
        }
    }

    #[test]
    fn a_gigabyte_header_is_refused_before_it_is_read() {
        for kind in [b'x', b'g', b'X', b'L', b'K'] {
            let (first, read) = list_endless(header("h", 1 << 30, kind), b"1");
            assert_limited(first, "--max-metadata");
            assert_eq!(read, BLOCK);
        }
    }

    #[test]
    fn a_sparse_map_without_end_is_stopped() {
        let pax: &[u8] = b"22 GNU.sparse.major=1\n22 GNU.sparse.minor=0\n";
        let mut head = header("p", pax.len() as u64, b'x');
        head.extend_from_slice(pax);
        head.resize(1024, 0);
        head.extend(header("s", 1 << 30, b'0'));
        head.extend_from_slice(b"1999999\n");
        let (first, read) = list_endless(head, b"0\n");
        assert_limited(first, "--max-metadata");
        assert!(read <= 2 << 20);

        // The old format chains blocks for as long as each says there is another.
        let mut head = header("s", 1 << 30, b'S');
        head[482] = 1;
        head[148..156].copy_from_slice(b"        ");
        let sum: u64 = head.iter().map(|&b| b as u64).sum();
        head[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let (first, read) = list_endless(head, b"1");
        assert_limited(first, "--max-metadata");
        assert!(read <= 2 << 20);
    }

    #[test]
    fn a_long_chain_of_headers_counts_together() {
        // Each record is allowed on its own: only the total gives it away.
        let mut block = header("h", 1 << 20, b'x');
        block.resize(512 + (1 << 20), 0);
        let filler: &'static [u8] = Box::leak(block.clone().into_boxed_slice());
        let (first, _) = list_endless(block, filler);
        assert_limited(first, "--max-metadata");
    }

    #[test]
    fn headers_that_only_announce_headers_do_not_exhaust_the_stack() {
        let block = header("h", 0, b'x');
        let filler: &'static [u8] = Box::leak(block.clone().into_boxed_slice());
        let (first, _) = list_endless(block, filler);
        assert!(matches!(first, Some(Err(Error::Parser(m))) if m.contains("in a row")));
    }

    #[test]
    fn sparse_maps_are_kept_in_every_format() {
        let list = |tar: Vec<u8>| -> Vec<Entry> {
            TarWalk::new(Box::new(MemFile::new(tar)), None, None, None)
                .map(|e| e.unwrap())
                .collect()
        };
        let map = |e: &Entry| match &e.locator {
            Locator::Tar { offset, sparse, .. } => {
                (*offset, sparse.as_ref().map(|m| m.as_ref().clone()))
            }
            other => panic!("{other:?}"),
        };
        let v01: &[u8] = b"22 GNU.sparse.major=0\n22 GNU.sparse.minor=1\n\
                           27 GNU.sparse.map=0,2,10,3\n23 GNU.sparse.size=100\n";
        let e = list(archive(&[("p", v01, b'x'), ("s", b"abcde", b'0')]));
        assert_eq!(e[0].size, 100);
        assert_eq!(map(&e[0]), (1536, Some(vec![(0, 2), (10, 3)])));

        let v00: &[u8] = b"23 GNU.sparse.size=100\n23 GNU.sparse.offset=0\n\
                           25 GNU.sparse.numbytes=2\n24 GNU.sparse.offset=10\n\
                           25 GNU.sparse.numbytes=3\n";
        let e = list(archive(&[("p", v00, b'x'), ("s", b"abcde", b'0')]));
        assert_eq!(map(&e[0]), (1536, Some(vec![(0, 2), (10, 3)])));

        let v10: &[u8] = b"22 GNU.sparse.major=1\n22 GNU.sparse.minor=0\n\
                           27 GNU.sparse.realsize=100\n";
        let mut body = b"2\n0\n2\n10\n3\n".to_vec();
        body.resize(512, 0);
        body.extend_from_slice(b"abcde");
        let e = list(archive(&[
            ("p", v10, b'x'),
            ("s", &body, b'0'),
            ("after", b"x", b'0'),
        ]));
        assert_eq!(e[0].size, 100);
        assert_eq!(map(&e[0]), (2048, Some(vec![(0, 2), (10, 3)])));
        assert_eq!(e[1].path, "after");
    }
}
