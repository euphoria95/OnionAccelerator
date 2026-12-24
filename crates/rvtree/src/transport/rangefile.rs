//! A seekable file over HTTP Range requests — the substrate the whole tool stands on.
//!
//! [`Blob`] is the remote entity (or the local spool standing in for it): immutable,
//! shared, readable positionally from any thread. [`RangeFile`] is one reader over it,
//! with its own position and its own adaptive readahead buffer, so several walkers can
//! cover one archive at once without fighting over a cursor.

use super::{Headers, Transport};
use crate::budget::Budget;
use crate::error::Result;
use crate::fileio::{FileLike, Position, ReadAt};
use crate::util::hb;
use log::debug;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

pub const INITIAL_READAHEAD: u64 = 128 * 1024;
pub const MIN_READAHEAD: u64 = 16 * 1024;
pub const MAX_READAHEAD: u64 = 4 * 1024 * 1024;

/// How large a readahead may grow when the transport can fetch a range on several lanes
/// at once: exactly to the point where every lane carries one split-sized sub-range.
pub const MAX_READAHEAD_CEILING: u64 = 32 * 1024 * 1024;

enum Body {
    Remote(Transport),
    Spool {
        file: File,
        path: PathBuf,
        keep: bool,
    },
}

/// One remote entity, as far as the parsers are concerned.
pub struct Blob {
    body: Body,
    pub url: String,
    pub size: u64,
    pub headers: Headers,
    budget: Arc<Budget>,
}

impl Blob {
    pub fn remote(
        transport: Transport,
        url: &str,
        size: u64,
        headers: Headers,
        budget: Arc<Budget>,
    ) -> Arc<Blob> {
        Arc::new(Blob {
            body: Body::Remote(transport),
            url: url.to_string(),
            size,
            headers,
            budget,
        })
    }

    pub fn spool(
        file: File,
        path: PathBuf,
        keep: bool,
        url: &str,
        size: u64,
        headers: Headers,
        budget: Arc<Budget>,
    ) -> Arc<Blob> {
        Arc::new(Blob {
            body: Body::Spool { file, path, keep },
            url: url.to_string(),
            size,
            headers,
            budget,
        })
    }

    /// The transport behind a remote entity; `None` for a spool.
    pub fn transport(&self) -> Option<&Transport> {
        match &self.body {
            Body::Remote(t) => Some(t),
            Body::Spool { .. } => None,
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.body, Body::Remote(_))
    }

    /// Final `length` bytes, via an absolute (never suffix) range.
    pub fn read_tail(&self, length: u64) -> Result<Vec<u8>> {
        let start = self.size.saturating_sub(length);
        self.pread(start, self.size - start)
    }
}

impl ReadAt for Blob {
    fn size(&self) -> u64 {
        self.size
    }

    fn budget(&self) -> Arc<Budget> {
        self.budget.clone()
    }

    /// Positional read that bypasses any buffer, for one-shot metadata fetches.
    fn pread(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        match &self.body {
            Body::Remote(t) => {
                let end = offset.saturating_add(length).min(self.size);
                if end <= offset {
                    return Ok(Vec::new());
                }
                self.budget.request(end - offset)?;
                t.get_range(&self.url, offset, end - 1)
            }
            Body::Spool { file, .. } => {
                let want = length.min(self.size.saturating_sub(offset)) as usize;
                let mut buf = vec![0u8; want];
                let mut got = 0;
                while got < want {
                    let n = file.read_at(&mut buf[got..], offset + got as u64)?;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                buf.truncate(got);
                Ok(buf)
            }
        }
    }

    fn pread_many(&self, spans: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        match self.batched(spans) {
            Some(r) => r,
            None => spans
                .iter()
                .map(|&(lo, hi)| self.pread(lo, hi - lo + 1))
                .collect(),
        }
    }
}

impl Blob {
    fn batched(&self, spans: &[(u64, u64)]) -> Option<Result<Vec<Vec<u8>>>> {
        match &self.body {
            Body::Remote(t) if t.batches() => {
                for &(lo, hi) in spans {
                    if let Err(e) = self.budget.request(hi - lo + 1) {
                        return Some(Err(e));
                    }
                }
                Some(t.get_ranges(&self.url, spans))
            }
            _ => None,
        }
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        if let Body::Spool {
            path, keep: false, ..
        } = &self.body
        {
            if std::fs::remove_file(path).is_err() {
                debug!("could not remove spool file {}", path.display());
            }
        }
    }
}

/// `HttpRangeFile`: a file object over a [`Blob`], using absolute byte ranges only.
///
/// The total size is known up front precisely so that a seek from the end can be
/// resolved locally into an absolute range.
pub struct RangeFile {
    pub blob: Arc<Blob>,
    pos: Position,
    buf: Vec<u8>,
    buf_start: u64,
    readahead: u64,
    served_from_buf: u64,
    max_readahead: u64,
}

impl RangeFile {
    pub fn new(blob: Arc<Blob>) -> RangeFile {
        let (lanes, split) = match blob.transport() {
            Some(t) => (t.lanes_hint() as u64, t.min_split()),
            None => (1, super::MIN_SPLIT),
        };
        RangeFile {
            blob,
            pos: Position::default(),
            buf: Vec::new(),
            buf_start: 0,
            readahead: INITIAL_READAHEAD,
            served_from_buf: 0,
            max_readahead: (split * lanes).clamp(MAX_READAHEAD, MAX_READAHEAD_CEILING),
        }
    }

    /// A second reader over the same entity, with its own position and buffer.
    pub fn independent(&self) -> RangeFile {
        RangeFile::new(self.blob.clone())
    }

    fn covers(&self, pos: u64, n: u64) -> bool {
        self.buf_start <= pos && pos + n <= self.buf_start + self.buf.len() as u64
    }

    /// Fetch at least `n` bytes at `pos`, plus readahead.
    ///
    /// Readahead is tuned by how much of the *previous* buffer was actually consumed.
    /// Walking a tar of large members reads 512 bytes and then skips megabytes, so
    /// readahead collapses toward the floor; reading a member's contents consumes the
    /// buffer end to end and readahead grows to amortise the round trip.
    fn fill(&mut self, pos: u64, n: u64) -> Result<()> {
        let have = self.buf.len() as u64;
        let contiguous = have > 0 && pos == self.buf_start + have;
        if have > 0 {
            let used = self.served_from_buf as f64 / have as f64;
            let before = self.readahead;
            if used < 0.25 {
                self.readahead = (self.readahead / 4).max(MIN_READAHEAD);
            } else if contiguous {
                self.readahead = (self.readahead * 2).min(self.max_readahead);
            } else {
                // A seek says nothing about what follows; fall back to the default.
                self.readahead = INITIAL_READAHEAD;
            }
            if self.readahead != before {
                debug!(
                    "readahead {} -> {} ({:.0}% of the last buffer was used)",
                    hb(before),
                    hb(self.readahead),
                    used * 100.0
                );
            }
        }
        self.served_from_buf = 0;
        let span = n.max(self.readahead);
        let end = (pos + span).min(self.blob.size);
        self.buf = self.blob.pread(pos, end - pos)?;
        self.buf_start = pos;
        Ok(())
    }
}

impl FileLike for RangeFile {
    fn read(&mut self, n: u64) -> Result<Vec<u8>> {
        let pos = self.pos.get();
        let size = self.blob.size;
        if pos >= size {
            return Ok(Vec::new());
        }
        let n = n.min(size - pos);
        if n == 0 {
            return Ok(Vec::new());
        }
        // A parser reads a header by asking for the length it declares. Member data is
        // read in pieces far smaller than this.
        self.blob.budget.metadata(n, "one header")?;
        if !self.blob.is_remote() {
            // A spool is a local file; buffering it again would only copy bytes.
            let data = self.blob.pread(pos, n)?;
            self.pos.set(pos + data.len() as u64);
            return Ok(data);
        }
        if !self.covers(pos, n) {
            self.fill(pos, n)?;
        }
        let off = (pos - self.buf_start) as usize;
        let end = (off + n as usize).min(self.buf.len());
        let data = self.buf[off..end].to_vec();
        self.served_from_buf += data.len() as u64;
        self.pos.set(pos + data.len() as u64);
        Ok(data)
    }

    fn seek(&mut self, pos: u64) {
        self.pos.set(pos);
    }

    fn tell(&self) -> u64 {
        self.pos.get()
    }

    fn size(&self) -> u64 {
        self.blob.size
    }

    fn budget(&self) -> Arc<Budget> {
        self.blob.budget.clone()
    }

    fn position_handle(&self) -> Option<Arc<AtomicU64>> {
        Some(self.pos.handle())
    }
}

impl ReadAt for RangeFile {
    fn size(&self) -> u64 {
        self.blob.size
    }

    fn budget(&self) -> Arc<Budget> {
        self.blob.budget.clone()
    }

    fn pread(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        self.blob.pread(offset, length)
    }

    fn pread_many(&self, spans: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        self.blob.pread_many(spans)
    }
}
