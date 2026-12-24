//! Format dispatch: turn a remote URL into a listing, or into one extracted member.

use crate::budget::Budget;
use crate::error::{Error, Result};
use crate::fileio::{FileLike, ReadAt};
use crate::formats::bounded::{Sink, PIECE, STEP};
use crate::formats::detect::{self, Detection};
use crate::formats::{rar, sevenzip, tar, xz, zip};
use crate::model::{Entry, Kind, Locator};
use crate::progress;
use crate::transport::probe::{probe, Capabilities};
use crate::transport::rangefile::{Blob, RangeFile};
use crate::transport::{spool, Transport};
use crate::util::{basename, hb, hex_spaced, human_bytes, human_duration, py_repr};
use log::info;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Enough compressed input to yield the ~1 KiB of plaintext needed to spot a tar
/// header, and small enough to stay cheap on an archive with no random access at all.
const SNIFF_PREFIX: u64 = 64 * 1024;

/// Raised instead of quietly starting a transfer that has no shortcut: a stream written
/// by single-threaded `xz` is one block, so the last tar header can only be reached by
/// decompressing everything before it.
fn single_block(compressed: u64, uncompressed: u64, throughput: f64) -> Error {
    let secs = compressed as f64 / throughput.max(1.0);
    Error::Refused(format!(
        "this .xz has a single block, so it cannot be read out of order: listing it means \
         streaming all {} of compressed data ({} uncompressed).\nAt the observed {}/s that is \
         about {}.\nRe-run with --force to do it anyway.",
        hb(compressed),
        hb(uncompressed),
        human_bytes(throughput),
        human_duration(secs)
    ))
}

/// Raised when the server will only serve the entity whole, from byte zero. A decision
/// with a price on it, so it is offered rather than taken.
fn rangeless(size: u64, throughput: f64, gated: bool) -> Error {
    let secs = size as f64 / throughput.max(1.0);
    let why = if gated {
        "it is behind a proof-of-work gate, and the URL that gate grants serves the file in one stream"
    } else {
        "it does not support partial content"
    };
    Error::Refused(format!(
        "this server will not serve byte ranges: {why}.\nNothing can be read out of order, so \
         listing this archive means transferring all {} of it — about {} at the observed {}/s, \
         with no resume if it breaks.\nRe-run with --spool FILE to do it anyway and keep the \
         download, or --spool-temp to throw it away afterwards.",
        hb(size),
        human_duration(secs),
        human_bytes(throughput)
    ))
}

/// What a progress display should sample for a walk: a position and its total.
pub type WalkSource = (Arc<AtomicU64>, u64);

/// An opened remote archive plus everything already learned about it.
pub struct Archive {
    pub blob: Arc<Blob>,
    pub transport: Transport,
    pub fmt: String,
    pub detection: Option<Detection>,
    pub xz_index: Option<Arc<xz::XzIndex>>,
    raw_blocks: HashMap<usize, Vec<u8>>,
    sevenzip: Option<sevenzip::SevenZipArchive>,
    rar: Option<rar::RarInfo>,
    rar_members: HashMap<String, (Option<Entry>, Vec<Entry>)>,
    zip: Option<Vec<zip::ZipInfo>>,
    tar_members: HashMap<String, Option<Entry>>,
}

impl Archive {
    pub fn url(&self) -> &str {
        &self.blob.url
    }

    pub fn size(&self) -> u64 {
        self.blob.size
    }

    fn reader(&self) -> Arc<dyn ReadAt> {
        self.blob.clone()
    }

    /// Parse the 7z header once and reuse it; listing and extraction both need it.
    pub fn sevenzip(&mut self) -> Result<&sevenzip::SevenZipArchive> {
        if self.sevenzip.is_none() {
            self.sevenzip = Some(sevenzip::read_archive(self.blob.as_ref())?);
        }
        Ok(self.sevenzip.as_ref().unwrap())
    }

    /// Read the zip central directory once.
    fn zip(&mut self) -> Result<&[zip::ZipInfo]> {
        if self.zip.is_none() {
            let infos = zip::read_infolist(&mut RangeFile::new(self.blob.clone()))?;
            self.zip = Some(infos);
        }
        Ok(self.zip.as_deref().unwrap_or_default())
    }

    /// Locate a member of a plain tar, cached for the same reason as `rar_member`.
    fn tar_member(&mut self, path: &str) -> Result<Option<Entry>> {
        if !self.tar_members.contains_key(path) {
            let source = Box::new(RangeFile::new(self.blob.clone()));
            let found = find_in(&mut tar::TarWalk::new(source, None, None, None), path)?;
            self.tar_members.insert(path.to_string(), found);
        }
        Ok(self.tar_members[path].clone())
    }

    /// Read the RAR signature and main header once; two small reads.
    pub fn rarinfo(&mut self) -> Result<rar::RarInfo> {
        if self.rar.is_none() {
            self.rar = Some(rar::read_info(&self.reader())?);
        }
        Ok(self.rar.clone().unwrap())
    }

    /// Locate a member and its solid run, cached: `extraction_cost` asks for the same
    /// member immediately before `extract` does.
    fn rar_member(&mut self, path: &str) -> Result<(Option<Entry>, Vec<Entry>)> {
        if !self.rar_members.contains_key(path) {
            let info = self.rarinfo()?;
            let found = rar::find_member(&self.reader(), path, &info)?;
            self.rar_members.insert(path.to_string(), found);
        }
        Ok(self.rar_members[path].clone())
    }

    /// What the server (or failing that the URL) calls this file.
    fn entity_name(&self) -> String {
        if let Some(d) = &self.detection {
            if !d.filename.is_empty() {
                return d.filename.clone();
            }
        }
        basename(self.url().split('?').next().unwrap_or("")).to_string()
    }

    fn explain(&self) -> String {
        match &self.detection {
            Some(d) => detect::explain_unsupported(d, self.size()),
            None => detect::explain_unsupported(
                &Detection {
                    fmt: self.fmt.clone(),
                    via: "--archive-type".into(),
                    filename: String::new(),
                    head: Vec::new(),
                    content_type: String::new(),
                },
                self.size(),
            ),
        }
    }

    /// Say which piece of evidence was wrong, rather than letting the parser's error out.
    fn misparsed(&self, exc: &str) -> Error {
        let det = self.detection.as_ref();
        let head = det
            .map(|d| hex_spaced(&d.head[..d.head.len().min(16)]))
            .unwrap_or_default();
        let head = if head.is_empty() {
            "(nothing)".to_string()
        } else {
            head
        };
        if det.is_some_and(|d| d.via.starts_with("magic bytes")) {
            return Error::Archive(format!(
                "this is a {} by its magic bytes, but parsing it failed: {exc}. The archive is \
                 probably truncated or damaged.",
                detect::describe(&self.fmt)
            ));
        }
        let chosen = match det {
            Some(d) => format!("identified as {} from {}", self.fmt, d.via),
            None => format!("parsed as {}", self.fmt),
        };
        Error::Archive(format!(
            "{chosen}, but it does not parse as one: {exc}\nThe bytes start with {head}, which is \
             not {}. Pass --archive-type to name the right parser.",
            detect::describe(&self.fmt)
        ))
    }

    fn guard(&self, e: Error) -> Error {
        match e {
            Error::Parser(msg) => self.misparsed(&msg),
            other => other,
        }
    }

    fn xz_stream(
        &self,
        index: Arc<xz::XzIndex>,
        circuits: usize,
        limit_blocks: Option<usize>,
    ) -> xz::XzBlockFile {
        let index = match limit_blocks.filter(|n| *n > 0) {
            Some(n) => Arc::new(xz::XzIndex {
                blocks: index.blocks.iter().take(n).cloned().collect(),
                streams: index.streams,
                check_type: index.check_type,
            }),
            None => index,
        };
        xz::XzBlockFile::new(
            self.reader(),
            index,
            circuits.saturating_sub(1),
            self.raw_blocks.clone(),
        )
    }

    fn index(&mut self) -> Result<Arc<xz::XzIndex>> {
        if self.xz_index.is_none() {
            self.xz_index = Some(Arc::new(xz::read_index(self.blob.as_ref())?));
        }
        Ok(self.xz_index.clone().unwrap())
    }
}

/// Open a URL and identify what it holds, without over-fetching.
///
/// `fmt` forces a parser and skips detection. `allow_spool` is the caller saying it
/// accepts a whole download if the server refuses ranges; `spool_to` names where.
pub fn open_archive(
    transport: &Transport,
    url: &str,
    fmt: Option<&str>,
    spool_to: Option<&Path>,
    allow_spool: bool,
    budget: Arc<Budget>,
) -> Result<Archive> {
    let bar = progress::get();
    bar.stage("probe", url);
    let caps = probe(transport, url, false)?;
    let blob = if caps.accepts_ranges {
        // The probe already learned size and headers, so the reader starts warm.
        Blob::remote(
            transport.clone(),
            url,
            caps.size,
            caps.headers.clone(),
            budget,
        )
    } else {
        spooled(transport, url, &caps, spool_to, allow_spool, budget)?
    };

    bar.stage("detect", &hb(blob.size));
    let det = detect::identify(blob.as_ref(), url, Some(&blob.headers), fmt)?;
    let mut arc = Archive {
        blob,
        transport: transport.clone(),
        fmt: det.fmt.clone(),
        detection: Some(det),
        xz_index: None,
        raw_blocks: HashMap::new(),
        sevenzip: None,
        rar: None,
        rar_members: HashMap::new(),
        zip: None,
        tar_members: HashMap::new(),
    };
    if arc.fmt == detect::XZ || arc.fmt == detect::TAR_XZ {
        bar.stage("index", "reading the xz block index");
        arc.xz_index = Some(Arc::new(xz::read_index(arc.blob.as_ref())?));
        if arc.fmt == detect::XZ && fmt.is_none_or(|f| f == "auto") {
            bar.stage("sniff", "is there a tar inside?");
            sniff_tar_in_xz(&mut arc)?;
        }
    }
    Ok(arc)
}

fn spooled(
    transport: &Transport,
    url: &str,
    caps: &Capabilities,
    spool_to: Option<&Path>,
    allow_spool: bool,
    budget: Arc<Budget>,
) -> Result<Arc<Blob>> {
    if !allow_spool {
        return Err(rangeless(caps.size, transport.throughput(), caps.gated));
    }
    info!(
        "{url} serves no ranges; spooling all {} to disk in one stream",
        hb(caps.size)
    );
    let bar = progress::get();
    bar.stage(
        "spool",
        &format!("{}, no ranges — one pass, no resume", hb(caps.size)),
    );
    let written = Arc::new(AtomicU64::new(0));
    let polled = written.clone();
    bar.track_bytes(Box::new(move || polled.load(Ordering::Relaxed)), caps.size);
    spool::spool(
        transport,
        url,
        spool_to,
        Some(caps.size),
        Some(caps.headers.clone()),
        budget,
        &mut |n| written.store(n, Ordering::Relaxed),
    )
}

/// Decide whether an .xz holds a tar by decoding a bounded prefix of its first block.
/// Only a prefix: on a single-block archive the first block is the entire file.
fn sniff_tar_in_xz(arc: &mut Archive) -> Result<()> {
    let first = arc
        .xz_index
        .as_ref()
        .and_then(|i| i.blocks.first().cloned());
    if let Some(first) = first {
        let span = first.unpadded_size.min(SNIFF_PREFIX);
        let prefix = arc.blob.pread(first.comp_offset, span)?;
        if span == first.unpadded_size {
            arc.raw_blocks.insert(first.index, prefix.clone());
        }
        let head = xz::decode_block_prefix(&prefix, 1024).unwrap_or_default();
        if head
            .get(257..263)
            .is_some_and(|m| tar::USTAR_MAGICS.contains(&m))
        {
            info!("block 0 decodes to a tar header: this is a tar.xz");
            set_fmt(arc, detect::TAR_XZ, "magic bytes");
            return Ok(());
        }
        if !head.is_empty() {
            info!("block 0 decoded and holds no tar header: a plain .xz stream");
            return Ok(());
        }
    }
    // Nothing was learned from the bytes. A name saying tar.xz is the only evidence left,
    // and the tar walker will fail loudly if it is wrong.
    let filename = arc
        .detection
        .as_ref()
        .map(|d| d.filename.clone())
        .unwrap_or_default();
    if detect::from_name(&filename) == detect::TAR_XZ {
        set_fmt(
            arc,
            detect::TAR_XZ,
            "filename (the first block would not decode)",
        );
    }
    Ok(())
}

fn set_fmt(arc: &mut Archive, fmt: &str, via: &str) {
    arc.fmt = fmt.to_string();
    if let Some(d) = arc.detection.as_mut() {
        d.fmt = fmt.to_string();
        d.via = via.to_string();
    }
}

pub type Entries<'a> = Box<dyn Iterator<Item = Result<Entry>> + Send + 'a>;

/// What `list_archive` hands back: the lazy entry stream, plus what a progress display
/// should sample while it runs (set only for the formats that are walked as a stream).
pub struct Listing<'a> {
    pub entries: Entries<'a>,
    pub walk_source: Option<WalkSource>,
}

/// Wrap an entry stream so a parser rejecting the bytes becomes an explanation. Lazy,
/// because the walkers are: the failure usually lands on the first `next()`.
struct Guarded<'a> {
    inner: Entries<'a>,
    arc: &'a Archive,
}

impl Iterator for Guarded<'_> {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        // Also where entries are counted, once each, whichever walker produced them.
        self.inner.next().map(|r| {
            r.and_then(|entry| self.arc.blob.budget().entry().map(|()| entry))
                .map_err(|e| self.arc.guard(e))
        })
    }
}

/// Defer an eager read until the stream is first pulled, as a generator would.
struct Deferred<'a> {
    make: Option<Box<dyn FnOnce() -> Result<Vec<Entry>> + Send + 'a>>,
    items: std::vec::IntoIter<Entry>,
}

impl Iterator for Deferred<'_> {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        if let Some(make) = self.make.take() {
            match make() {
                Ok(v) => self.items = v.into_iter(),
                Err(e) => return Some(Err(e)),
            }
        }
        self.items.next().map(Ok)
    }
}

pub struct ListOptions {
    pub force: bool,
    pub circuits: usize,
    pub limit: Option<u64>,
    pub limit_blocks: Option<usize>,
    pub segments: usize,
}

/// Stream the archive's entries, so a huge tree stays lazy.
///
/// `segments` only reaches the two formats that have to be *walked* — RAR and plain
/// tar — whose cost is one round trip per member.
pub fn list_archive<'a>(arc: &'a mut Archive, opts: &ListOptions) -> Result<Listing<'a>> {
    let fmt = arc.fmt.clone();
    let guarded =
        |arc: &'a Archive, inner: Entries<'a>| -> Entries<'a> { Box::new(Guarded { inner, arc }) };

    if fmt == detect::ZIP {
        let blob = arc.blob.clone();
        let deferred = Deferred {
            make: Some(Box::new(move || zip::walk(&mut RangeFile::new(blob)))),
            items: Vec::new().into_iter(),
        };
        let arc: &'a Archive = arc;
        return Ok(Listing {
            entries: guarded(arc, Box::new(deferred)),
            walk_source: None,
        });
    }
    if fmt == detect::SEVENZIP {
        let entries = arc.sevenzip()?.entries.clone();
        let arc: &'a Archive = arc;
        return Ok(Listing {
            entries: guarded(arc, Box::new(entries.into_iter().map(Ok))),
            walk_source: None,
        });
    }
    if fmt == detect::RAR {
        let info = arc.rarinfo()?;
        let reader = arc.reader();
        let arc: &'a Archive = arc;
        // No stream position to sample: the RAR walker drives its own positional reads
        // and publishes its offsets itself.
        let inner: Entries<'a> = if opts.segments > 1 {
            rar::walk_parallel(reader, info, opts.limit, opts.segments).map_err(|e| arc.guard(e))?
        } else {
            Box::new(rar::RarWalk::new(reader, info, opts.limit))
        };
        return Ok(Listing {
            entries: guarded(arc, inner),
            walk_source: None,
        });
    }
    if fmt == detect::TAR {
        let source = RangeFile::new(arc.blob.clone());
        let arc: &'a Archive = arc;
        if opts.segments > 1 {
            // Deliberately no walk source: several walkers hold several positions, and
            // sampling one of them would draw a bar that runs backwards.
            let blob = arc.blob.clone();
            let independent = move || -> Option<Box<dyn FileLike>> {
                blob.is_remote()
                    .then(|| Box::new(RangeFile::new(blob.clone())) as Box<dyn FileLike>)
            };
            let inner = tar::walk_parallel(
                Box::new(source),
                arc.reader(),
                &independent,
                opts.limit,
                opts.segments,
            )
            .map_err(|e| arc.guard(e))?;
            return Ok(Listing {
                entries: guarded(arc, inner),
                walk_source: None,
            });
        }
        let handle = source.position_handle().map(|h| (h, arc.size()));
        let walk = tar::TarWalk::new(Box::new(source), opts.limit, None, None);
        return Ok(Listing {
            entries: guarded(arc, Box::new(walk)),
            walk_source: handle,
        });
    }
    if fmt == detect::TAR_XZ || fmt == detect::XZ {
        let index = arc.index()?;
        if !index.seekable() && !opts.force {
            return Err(single_block(
                index.compressed_size(),
                index.uncompressed_size(),
                arc.transport.throughput(),
            ));
        }
        if fmt == detect::XZ {
            // Not a tar, so the stream is one decompressed file with no inner tree.
            let mut name = arc.entity_name();
            if name.is_empty() {
                name = "stream".into();
            }
            if let Some(stripped) = name.strip_suffix(".xz") {
                name = stripped.to_string();
            }
            let entry = Entry::new(name, index.uncompressed_size(), Kind::File);
            return Ok(Listing {
                entries: Box::new(std::iter::once(Ok(entry))),
                walk_source: None,
            });
        }
        let stream = arc.xz_stream(index, opts.circuits, opts.limit_blocks);
        let handle = stream.position_handle().map(|h| (h, stream.size()));
        let arc: &'a Archive = arc;
        let walk = tar::TarWalk::new(Box::new(stream), opts.limit, None, None);
        return Ok(Listing {
            entries: guarded(arc, Box::new(walk)),
            walk_source: handle,
        });
    }
    Err(Error::Archive(arc.explain()))
}

/// One member's bytes, a bounded piece at a time, touching as little as possible.
///
/// No more than `--max-output` is ever produced. Checksums, where the format has them, are
/// only known to be right once this returns, so a caller writing to disk must not keep the
/// file unless it does.
pub fn extract_to(arc: &mut Archive, path: &str, circuits: usize, sink: Sink) -> Result<()> {
    let budget = arc.blob.budget();
    let what = py_repr(path);
    let mut written = 0u64;
    let mut metered = |block: &[u8]| {
        written += block.len() as u64;
        budget.output(written, &what)?;
        sink(block)
    };
    member(arc, path, circuits, &mut metered).map_err(|e| arc.guard(e))
}

/// `extract_to` in one piece, for a caller that wants the bytes in memory.
pub fn extract(arc: &mut Archive, path: &str, circuits: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    extract_to(arc, path, circuits, &mut |block| {
        out.extend_from_slice(block);
        Ok(())
    })?;
    Ok(out)
}

/// The entry, if it has bytes to extract. In zip and 7z a link's bytes are its target.
fn regular(entry: Option<Entry>, path: &str, allow_link: bool) -> Result<Entry> {
    let Some(entry) = entry else {
        return Err(Error::archive(format!(
            "{} not found in archive",
            py_repr(path)
        )));
    };
    if entry.kind != Kind::File && (entry.kind == Kind::Dir || !allow_link) {
        return Err(Error::archive(format!(
            "{} is a {}, not a regular file",
            py_repr(path),
            entry.kind.as_str()
        )));
    }
    Ok(entry)
}

fn member(arc: &mut Archive, path: &str, circuits: usize, sink: Sink) -> Result<()> {
    let blob = arc.blob.clone();
    let budget = blob.budget();
    let what = py_repr(path);
    match arc.fmt.as_str() {
        detect::ZIP => {
            let info = zip::find(arc.zip()?, path)?;
            regular(Some(info.to_entry()), path, true)?;
            budget.output(info.file_size, &what)?;
            zip::read_member(blob.as_ref(), info, sink)
        }
        detect::SEVENZIP => {
            let parsed = arc.sevenzip()?;
            let found = parsed.entries.iter().find(|e| e.path == path).cloned();
            let entry = regular(found, path, true)?;
            budget.output(entry.size, &what)?;
            sevenzip::read_member(blob.as_ref(), parsed, &entry, sink)
        }
        detect::RAR => {
            let (entry, run) = arc.rar_member(path)?;
            let entry = regular(entry, path, false)?;
            budget.output(entry.size, &what)?;
            let info = arc.rarinfo()?;
            rar::read_member(blob.as_ref(), &entry, &info, &run, sink)
        }
        detect::TAR => {
            let entry = regular(arc.tar_member(path)?, path, false)?;
            budget.output(entry.size, &what)?;
            tar::read_member(|at, n| blob.pread(at, n), PIECE, &entry.locator, sink)
        }
        detect::TAR_XZ => {
            let index = arc.index()?;
            let stream = arc.xz_stream(index, circuits, None);
            let mut walk = tar::TarWalk::new(Box::new(stream), None, None, None);
            let found = find_in(&mut walk, path)?;
            let entry = regular(found, path, false)?;
            budget.output(entry.size, &what)?;
            let stream = walk.file().expect("the walk holds its reader");
            let fetch = |at, n| {
                stream.seek(at);
                stream.read(n)
            };
            tar::read_member(fetch, STEP as u64, &entry.locator, sink)
        }
        detect::XZ => Err(Error::archive(
            "this .xz is a single compressed stream, not an archive, so it has no members to \
             extract; download the URL and decompress it instead",
        )),
        _ => Err(Error::Archive(arc.explain())),
    }
}

fn find_in(walk: &mut tar::TarWalk, path: &str) -> Result<Option<Entry>> {
    for entry in walk {
        let entry = entry?;
        if entry.path == path {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// Compressed bytes an extraction would pull down, or 0 if that cannot be known yet.
///
/// The formats that need this most are the solid ones: one small file in a solid 7z folder
/// drags in the whole folder, and a solid RAR member needs every member back to the last
/// fresh dictionary. A `.tar.xz` in several blocks is the one that cannot say: which blocks
/// the walk crosses is only found out by walking, so `Budget::limit_fetch` holds that one
/// to the limit as it goes.
pub fn extraction_cost(arc: &mut Archive, path: &str) -> Result<u64> {
    if !arc.blob.is_remote() {
        return Ok(0); // already here
    }
    cost(arc, path).map_err(|e| arc.guard(e))
}

fn cost(arc: &mut Archive, path: &str) -> Result<u64> {
    let total = |sizes: &mut dyn Iterator<Item = u64>| sizes.fold(0, u64::saturating_add);
    Ok(match arc.fmt.as_str() {
        detect::RAR => {
            let (_, run) = arc.rar_member(path)?;
            total(&mut run.iter().map(|e| match &e.locator {
                Locator::Rar(l) => l.csize,
                _ => 0,
            }))
        }
        detect::ZIP => zip::find(arc.zip()?, path)?.compress_size,
        detect::TAR => match arc.tar_member(path)? {
            None => 0,
            Some(entry) => match &entry.locator {
                Locator::Tar {
                    sparse: Some(map), ..
                } => total(&mut map.iter().map(|&(_, n)| n.max(0) as u64)),
                _ => entry.size,
            },
        },
        detect::TAR_XZ => match &arc.xz_index {
            Some(index) if !index.seekable() => index.compressed_size(),
            _ => 0,
        },
        detect::SEVENZIP => {
            let parsed = arc.sevenzip()?;
            let folder = parsed.entries.iter().find_map(|e| match e.locator {
                Locator::SevenZip { folder, .. } if e.path == path => Some(folder),
                _ => None,
            });
            folder.map_or(0, |f| parsed.folders[f].packed_size())
        }
        _ => 0,
    })
}
