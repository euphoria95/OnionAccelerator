//! The two file shapes every parser reads through.
//!
//! [`FileLike`] is a Python file object: `read(n)` returns *up to* `n` bytes, `seek`
//! clamps at zero, `tell` is free. The tar walker and the zip reader are written against
//! it so that they issue exactly the seek/read sequence the stdlib's `tarfile` and
//! `zipfile` do — which is what decides the range requests a listing costs.
//!
//! [`ReadAt`] is the positional read the hand-rolled parsers (RAR, 7z, xz, detection)
//! drive themselves, bypassing any buffer.

use crate::budget::Budget;
use crate::error::Result;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub trait ReadAt: Send + Sync {
    fn size(&self) -> u64;
    /// Up to `length` bytes at `offset`; short only at end of file.
    fn pread(&self, offset: u64, length: u64) -> Result<Vec<u8>>;

    /// The limits travelling with these bytes; a fresh default for a plain file.
    fn budget(&self) -> Arc<Budget> {
        Arc::default()
    }

    /// Several inclusive spans at once. A remote entity whose transport can batch
    /// overrides this to fetch them concurrently; everything else reads them in turn.
    fn pread_many(&self, spans: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        spans
            .iter()
            .map(|&(lo, hi)| self.pread(lo, hi - lo + 1))
            .collect()
    }
}

/// A positional read whose length came out of the archive: refused if it is absurd.
pub fn pread_metadata(fp: &dyn ReadAt, offset: u64, length: u64, what: &str) -> Result<Vec<u8>> {
    fp.budget().metadata(length, what)?;
    fp.pread(offset, length)
}

pub trait FileLike: Send {
    fn read(&mut self, n: u64) -> Result<Vec<u8>>;
    fn seek(&mut self, pos: u64);
    fn tell(&self) -> u64;
    fn size(&self) -> u64;

    /// `read(-1)`: everything from here to the end.
    fn read_all(&mut self) -> Result<Vec<u8>> {
        let n = self.size().saturating_sub(self.tell());
        self.read(n)
    }

    /// The limits travelling with these bytes; a fresh default for a plain file.
    fn budget(&self) -> Arc<Budget> {
        Arc::default()
    }

    /// A handle a progress display can poll for this reader's position, if it has one.
    fn position_handle(&self) -> Option<Arc<AtomicU64>> {
        None
    }
}

/// An in-memory file, for tests and for anything already downloaded.
pub struct MemFile {
    data: Arc<Vec<u8>>,
    pos: u64,
}

impl MemFile {
    pub fn new(data: Vec<u8>) -> MemFile {
        MemFile {
            data: Arc::new(data),
            pos: 0,
        }
    }

    /// A second reader over the same bytes, with its own position.
    pub fn clone_reader(&self) -> MemFile {
        MemFile {
            data: self.data.clone(),
            pos: 0,
        }
    }
}

impl ReadAt for MemFile {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn pread(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
        let len = self.data.len() as u64;
        let start = offset.min(len) as usize;
        let end = offset.saturating_add(length).min(len) as usize;
        Ok(self.data[start..end].to_vec())
    }
}

impl FileLike for MemFile {
    fn read(&mut self, n: u64) -> Result<Vec<u8>> {
        let out = ReadAt::pread(self, self.pos, n)?;
        self.pos += out.len() as u64;
        Ok(out)
    }

    fn seek(&mut self, pos: u64) {
        self.pos = pos;
    }

    fn tell(&self) -> u64 {
        self.pos
    }

    fn size(&self) -> u64 {
        self.data.len() as u64
    }
}

/// Shared position counter, polled by the progress display from another thread.
#[derive(Clone, Default)]
pub struct Position(Arc<AtomicU64>);

impl Position {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, v: u64) {
        self.0.store(v, Ordering::Relaxed);
    }

    pub fn handle(&self) -> Arc<AtomicU64> {
        self.0.clone()
    }
}
