//! XZ block index parsing and block-level random access.
//!
//! The XZ container ends with an Index listing every block's compressed and uncompressed
//! extent. Reading it costs two small range requests and turns a multi-block `.xz` into
//! a randomly-accessible stream. A stream written by single-threaded `xz` has exactly one
//! block and no random access at all; that case is detected and reported instead.

use crate::budget::Budget;
use crate::error::{Error, Result};
use crate::fileio::{pread_metadata, FileLike, Position, ReadAt};
use crate::progress;
use crate::util::{hb, thousands};
use log::{debug, info};
use sha2::Digest;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;

pub const XZ_MAGIC: &[u8] = b"\xfd7zXZ\x00";
const FOOTER_MAGIC: &[u8] = b"YZ";
const STREAM_HEADER_SIZE: u64 = 12;
const STREAM_FOOTER_SIZE: u64 = 12;
const CHECK_CRC32: u8 = 0x01;
const CHECK_SHA256: u8 = 0x0a;
/// Stream padding is read this much at a time.
const PADDING_WINDOW: u64 = 64 * 1024;
/// Plaintext kept for reuse, and compressed blocks prefetched, each at most this much.
const CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// Check size in bytes, indexed by the check-type id in the stream flags.
const CHECK_SIZES: [u64; 16] = [0, 4, 4, 4, 8, 8, 8, 16, 16, 16, 32, 32, 32, 64, 64, 64];

fn xz_err(msg: impl Into<String>) -> Error {
    Error::Xz(msg.into())
}

pub fn read_uvarint(buf: &[u8], mut pos: usize) -> Result<(u64, usize)> {
    let mut value: u64 = 0;
    for i in 0..9 {
        let Some(&byte) = buf.get(pos) else {
            return Err(xz_err("truncated varint"));
        };
        pos += 1;
        value |= ((byte & 0x7f) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
    }
    Err(xz_err("overlong varint"))
}

#[derive(Debug, Clone)]
pub struct Block {
    pub index: usize,
    /// Absolute offset of the block header in the file.
    pub comp_offset: u64,
    /// Block header + compressed data + check, without padding.
    pub unpadded_size: u64,
    /// Offset of this block's output in the decoded stream.
    pub uncomp_offset: u64,
    pub uncomp_size: u64,
    pub check_size: u64,
    pub check_type: u8,
}

/// The block map of an `.xz` file, read from its trailing Index record(s).
#[derive(Debug, Clone)]
pub struct XzIndex {
    pub blocks: Vec<Block>,
    pub streams: usize,
    pub check_type: u8,
}

fn pad4(n: u64) -> u64 {
    n.saturating_add(3) & !3
}

/// A sum of sizes the archive declares, which may not fit.
fn total(sizes: impl Iterator<Item = u64>) -> u64 {
    sizes.fold(0, u64::saturating_add)
}

impl XzIndex {
    pub fn uncompressed_size(&self) -> u64 {
        total(self.blocks.iter().map(|b| b.uncomp_size))
    }

    pub fn compressed_size(&self) -> u64 {
        total(self.blocks.iter().map(|b| pad4(b.unpadded_size)))
    }

    pub fn seekable(&self) -> bool {
        self.blocks.len() > 1
    }

    pub fn find(&self, offset: u64) -> Option<&Block> {
        let i = self
            .blocks
            .partition_point(|b| b.uncomp_offset.saturating_add(b.uncomp_size) <= offset);
        self.blocks.get(i).filter(|b| {
            b.uncomp_offset <= offset && offset < b.uncomp_offset.saturating_add(b.uncomp_size)
        })
    }
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Walk the file backwards collecting every stream's Index.
///
/// Concatenated `.xz` streams are legal and common, so this keeps stepping back over
/// stream padding until it reaches the start of the file.
pub fn read_index(fp: &dyn ReadAt) -> Result<XzIndex> {
    let size = fp.size();
    let budget = fp.budget();
    if read(fp, 0, 6)? != XZ_MAGIC {
        return Err(xz_err("not an xz stream"));
    }
    let mut blocks: Vec<Block> = Vec::new();
    let mut streams = 0;
    let mut check_type = 0u8;
    let mut end = size;

    while end > 0 {
        end = strip_padding(fp, end)?;
        if end == 0 {
            break;
        }
        if end < STREAM_HEADER_SIZE + STREAM_FOOTER_SIZE {
            return Err(xz_err(
                "xz stream footer not found (truncated or not an xz file?)",
            ));
        }
        let footer = read(fp, end - STREAM_FOOTER_SIZE, STREAM_FOOTER_SIZE)?;
        if footer.len() < 12 || &footer[10..12] != FOOTER_MAGIC {
            return Err(xz_err(
                "xz stream footer not found (truncated or not an xz file?)",
            ));
        }
        let stored_crc = u32le(&footer[0..4]);
        let backward = u32le(&footer[4..8]) as u64;
        if crc32fast::hash(&footer[4..10]) != stored_crc {
            return Err(xz_err("corrupt xz stream footer (CRC mismatch)"));
        }
        check_type = footer[9] & 0x0f;
        let check_size = CHECK_SIZES[check_type as usize];

        let index_size = (backward + 1) * 4;
        let Some(index_start) = end.checked_sub(STREAM_FOOTER_SIZE + index_size) else {
            return Err(xz_err("xz index extends before start of file"));
        };
        let raw = read(fp, index_start, index_size)?;
        let records = parse_index_record(&raw, &budget)?;
        budget.count((blocks.len() + records.len()) as u64, "xz blocks")?;

        // The stream is: header | blocks | index | footer.
        let payload = total(records.iter().map(|(u, _)| pad4(*u)));
        let Some(stream_start) =
            index_start.checked_sub(payload.saturating_add(STREAM_HEADER_SIZE))
        else {
            return Err(xz_err("xz stream extends before start of file"));
        };
        let mut comp = stream_start + STREAM_HEADER_SIZE;
        let mut local = Vec::with_capacity(records.len());
        for (unpadded, uncomp_size) in records {
            local.push(Block {
                index: 0,
                comp_offset: comp,
                unpadded_size: unpadded,
                uncomp_offset: 0,
                uncomp_size,
                check_size,
                check_type,
            });
            comp += pad4(unpadded);
        }
        local.append(&mut blocks);
        blocks = local;
        streams += 1;
        end = stream_start;
    }

    // Renumber and re-base uncompressed offsets across the concatenated streams.
    let mut running = 0;
    for (i, b) in blocks.iter_mut().enumerate() {
        b.index = i;
        b.uncomp_offset = running;
        running = running.saturating_add(b.uncomp_size);
    }
    let index = XzIndex {
        blocks,
        streams,
        check_type,
    };
    info!(
        "xz index: {} block(s) in {streams} stream(s), {} uncompressed, random access {}",
        index.blocks.len(),
        hb(index.uncompressed_size()),
        if index.seekable() {
            "yes"
        } else {
            "NO (single block)"
        }
    );
    Ok(index)
}

fn read(fp: &dyn ReadAt, offset: u64, length: u64) -> Result<Vec<u8>> {
    pread_metadata(fp, offset, length, "the xz index")
}

/// Step back over stream padding: zero bytes, in multiples of four.
fn strip_padding(fp: &dyn ReadAt, mut end: u64) -> Result<u64> {
    if end < 4 || read(fp, end - 4, 4)? != [0; 4] {
        return Ok(end); // the ordinary case costs one small read
    }
    while end >= 4 {
        let window = end.min(PADDING_WINDOW);
        let blob = read(fp, end - window, window)?;
        if blob.len() as u64 != window {
            return Err(xz_err("short read in the xz stream padding"));
        }
        let kept = blob.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1) as u64;
        end -= (window - kept) / 4 * 4;
        if kept > 0 {
            break;
        }
    }
    Ok(end)
}

fn parse_index_record(raw: &[u8], budget: &Budget) -> Result<Vec<(u64, u64)>> {
    if raw.first() != Some(&0) || raw.len() < 8 {
        return Err(xz_err("xz index indicator missing"));
    }
    let stored = u32le(&raw[raw.len() - 4..]);
    if crc32fast::hash(&raw[..raw.len() - 4]) != stored {
        return Err(xz_err("corrupt xz index (CRC mismatch)"));
    }
    let (count, mut pos) = read_uvarint(raw, 1)?;
    budget.count(count, "xz blocks")?;
    let mut records = Vec::new();
    for _ in 0..count {
        let (unpadded, p) = read_uvarint(raw, pos)?;
        let (uncomp, p) = read_uvarint(raw, p)?;
        pos = p;
        records.push((unpadded, uncomp));
    }
    Ok(records)
}

/// The filter chain of a block header, as the raw decoder wants it, with no more
/// dictionary than `out_size` bytes of output can use.
pub fn parse_block_header(raw: &[u8], out_size: u64) -> Result<(usize, liblzma::stream::Filters)> {
    if raw.is_empty() || raw[0] == 0 {
        return Err(xz_err("expected a block header, found an index indicator"));
    }
    let header_size = (raw[0] as usize + 1) * 4;
    if raw.len() < header_size {
        return Err(xz_err("truncated block header"));
    }
    let header = &raw[..header_size];
    if crc32fast::hash(&header[..header_size - 4]) != u32le(&header[header_size - 4..]) {
        return Err(xz_err("corrupt block header (CRC mismatch)"));
    }
    let flags = header[1];
    let n_filters = (flags & 0x03) as usize + 1;
    let mut pos = 2;
    if flags & 0x40 != 0 {
        pos = read_uvarint(header, pos)?.1;
    }
    if flags & 0x80 != 0 {
        pos = read_uvarint(header, pos)?.1;
    }
    let mut filters = liblzma::stream::Filters::new();
    for _ in 0..n_filters {
        let (fid, p) = read_uvarint(header, pos)?;
        let (prop_len, p) = read_uvarint(header, p)?;
        let next = p.saturating_add(prop_len as usize);
        let props = header.get(p..next).unwrap_or(&[]);
        pos = next;
        add_filter(&mut filters, fid, props, out_size)?;
    }
    Ok((header_size, filters))
}

fn add_filter(
    filters: &mut liblzma::stream::Filters,
    fid: u64,
    props: &[u8],
    out_size: u64,
) -> Result<()> {
    let bad = |what: &str| xz_err(format!("bad {what} properties"));
    match fid {
        0x21 => {
            let props = super::bounded::fit_lzma2(props, out_size).ok_or_else(|| bad("LZMA2"))?;
            filters.lzma2_properties(&props).map_err(|_| bad("LZMA2"))?;
        }
        0x03 => {
            if props.len() != 1 {
                return Err(bad("delta"));
            }
            filters.delta_properties(props).map_err(|_| bad("delta"))?;
        }
        0x04..=0x0b => {
            let r = match fid {
                0x04 => filters.x86_properties(props),
                0x05 => filters.powerpc_properties(props),
                0x06 => filters.ia64_properties(props),
                0x07 => filters.arm_properties(props),
                0x08 => filters.arm_thumb_properties(props),
                0x09 => filters.sparc_properties(props),
                0x0a => filters.arm64_properties(props),
                _ => filters.riscv_properties(props),
            };
            r.map_err(|_| bad("BCJ"))?;
        }
        _ => return Err(xz_err(format!("unsupported xz filter id 0x{fid:02x}"))),
    }
    Ok(())
}

/// Run a raw liblzma decoder over `input`, stopping after `max_out` bytes of output if
/// given. Input that ends early yields what decoded, as `LZMADecompressor` does.
pub fn raw_decode(
    filters: &liblzma::stream::Filters,
    input: &[u8],
    max_out: Option<usize>,
) -> Result<Vec<u8>> {
    raw_decode_to(filters, input, max_out).map(|(out, _)| out)
}

/// `raw_decode`, also saying whether the decoder reached its end marker.
fn raw_decode_to(
    filters: &liblzma::stream::Filters,
    input: &[u8],
    max_out: Option<usize>,
) -> Result<(Vec<u8>, bool)> {
    let mut stream = liblzma::stream::Stream::new_raw_decoder(filters)
        .map_err(|e| Error::Parser(format!("Invalid or unsupported options: {e}")))?;
    let mut out: Vec<u8> = Vec::with_capacity(max_out.unwrap_or(input.len() * 4).min(64 << 20));
    let mut consumed = 0usize;
    let mut ended = false;
    loop {
        if max_out.is_some_and(|m| out.len() >= m) {
            break;
        }
        if out.len() == out.capacity() {
            let grow = out.capacity().max(64 * 1024);
            let grow = match max_out {
                Some(m) => grow.min(m - out.len()),
                None => grow,
            };
            out.reserve_exact(grow);
        }
        let before_in = stream.total_in();
        let before_out = stream.total_out();
        let status = stream
            .process_vec(&input[consumed..], &mut out, liblzma::stream::Action::Run)
            .map_err(|e| Error::Parser(format!("Corrupt input data: {e}")))?;
        consumed += (stream.total_in() - before_in) as usize;
        if status == liblzma::stream::Status::StreamEnd {
            ended = true;
            break;
        }
        let progressed = stream.total_in() != before_in || stream.total_out() != before_out;
        if !progressed && out.len() < out.capacity() {
            break; // input exhausted
        }
    }
    if let Some(m) = max_out {
        out.truncate(m);
    }
    Ok((out, ended))
}

/// Decode the leading `max_length` plaintext bytes from a truncated block.
pub fn decode_block_prefix(raw_prefix: &[u8], max_length: usize) -> Result<Vec<u8>> {
    let (header_size, filters) = parse_block_header(raw_prefix, max_length as u64)?;
    raw_decode(&filters, &raw_prefix[header_size..], Some(max_length))
}

/// Decode one block from its raw bytes (header + payload + check).
///
/// The index says how long the plaintext is, and that is enforced both ways: never produce
/// more, and never pass off less as the whole block, because the offsets of everything
/// after it are computed from that number. The caller has checked the number itself.
pub fn decode_block(raw: &[u8], block: &Block) -> Result<Vec<u8>> {
    let n = block.index + 1;
    if (raw.len() as u64) < block.unpadded_size {
        return Err(xz_err(format!("xz block {n} is cut short")));
    }
    let (header_size, filters) = parse_block_header(raw, block.uncomp_size)?;
    let end = block
        .unpadded_size
        .checked_sub(block.check_size)
        .map(|e| e as usize)
        .filter(|&e| e >= header_size)
        .ok_or_else(|| xz_err(format!("xz block {n} is cut short")))?;
    let out = if block.uncomp_size > 0 {
        // Room for one byte too many is what tells an honest block from a longer one.
        let room = block.uncomp_size as usize + 1;
        let (out, ended) = raw_decode_to(&filters, &raw[header_size..end], Some(room))?;
        if (out.len() as u64) < block.uncomp_size {
            return Err(xz_err(format!(
                "xz block {n} holds {} bytes, not the {} the index declares",
                thousands(out.len() as u64),
                thousands(block.uncomp_size)
            )));
        }
        if !ended || out.len() as u64 > block.uncomp_size {
            return Err(xz_err(format!(
                "xz block {n} does not end where the index says"
            )));
        }
        out
    } else {
        Vec::new()
    };
    let check = &raw[end..block.unpadded_size as usize];
    // The same two the reference checks. CRC64, the default, it cannot afford to.
    let mismatch = match block.check_type {
        CHECK_CRC32 if crc32fast::hash(&out).to_le_bytes() != check => "CRC32",
        CHECK_SHA256 if sha2::Sha256::digest(&out).as_slice() != check => "SHA-256",
        _ => return Ok(out),
    };
    Err(xz_err(format!(
        "xz block {n} is corrupt ({mismatch} mismatch)"
    )))
}

/// Seekable, read-only view of the *decompressed* contents of an `.xz` file.
///
/// Only the blocks actually touched are fetched. Decoded plaintext is kept in a small
/// LRU so a forward walk stays cheap without holding a 100 GB stream in memory, and the
/// next few blocks' compressed bytes are prefetched on other lanes while one decodes.
pub struct XzBlockFile {
    source: Arc<dyn ReadAt>,
    budget: Arc<Budget>,
    pub index: Arc<XzIndex>,
    raw_cache: HashMap<usize, Vec<u8>>,
    size: u64,
    pos: Position,
    cache: HashMap<usize, Arc<Vec<u8>>>,
    order: Vec<usize>,
    cache_blocks: usize,
    prefetch: usize,
    pending: HashMap<usize, mpsc::Receiver<Result<Vec<u8>>>>,
    pub blocks_decoded: usize,
}

impl XzBlockFile {
    pub fn new(
        source: Arc<dyn ReadAt>,
        index: Arc<XzIndex>,
        prefetch: usize,
        raw_cache: HashMap<usize, Vec<u8>>,
    ) -> XzBlockFile {
        let size = index.uncompressed_size();
        XzBlockFile {
            budget: source.budget(),
            source,
            index,
            raw_cache,
            size,
            pos: Position::default(),
            cache: HashMap::new(),
            order: Vec::new(),
            cache_blocks: 3,
            prefetch,
            pending: HashMap::new(),
            blocks_decoded: 0,
        }
    }

    fn raw_block(&self, block: &Block) -> Result<Vec<u8>> {
        if let Some(raw) = self.raw_cache.get(&block.index) {
            return Ok(raw.clone());
        }
        self.source.pread(block.comp_offset, block.unpadded_size)
    }

    fn plaintext(&mut self, block: &Block) -> Result<Arc<Vec<u8>>> {
        if let Some(cached) = self.cache.get(&block.index).cloned() {
            self.touch(block.index);
            return Ok(cached);
        }
        // Both halves of a block are held whole, so both are held to the limit.
        self.budget
            .output(block.uncomp_size.max(block.unpadded_size), "one xz block")?;
        let started = Instant::now();
        let prefetched = self
            .pending
            .remove(&block.index)
            .and_then(|rx| rx.recv().ok())
            .and_then(|r| r.ok());
        let was_prefetched = prefetched.is_some();
        let raw = match prefetched {
            Some(raw) => raw,
            None => self.raw_block(block)?,
        };
        let fetched = Instant::now();
        let plain = Arc::new(decode_block(&raw, block)?);
        self.blocks_decoded += 1;
        progress::get().block(block.index, self.index.blocks.len());
        debug!(
            "block {}/{}: {} {} in {:.2}s, decoded to {} in {:.2}s",
            block.index + 1,
            self.index.blocks.len(),
            hb(raw.len() as u64),
            if was_prefetched {
                "prefetched"
            } else {
                "fetched"
            },
            (fetched - started).as_secs_f64(),
            hb(plain.len() as u64),
            fetched.elapsed().as_secs_f64()
        );
        self.cache.insert(block.index, plain.clone());
        self.touch(block.index);
        while self.order.len() > self.cache_blocks
            || (self.order.len() > 1
                && self.cache.values().map(|p| p.len() as u64).sum::<u64>() > CACHE_BYTES)
        {
            let evict = self.order.remove(0);
            self.cache.remove(&evict);
        }
        self.schedule_prefetch(block.index);
        Ok(plain)
    }

    fn touch(&mut self, idx: usize) {
        self.order.retain(|&i| i != idx);
        self.order.push(idx);
    }

    /// Pull the next few blocks' compressed bytes in parallel. Network is the
    /// bottleneck, not decompression, so only the fetch is farmed out.
    fn schedule_prefetch(&mut self, current: usize) {
        if self.prefetch == 0 {
            return;
        }
        let last = (current + 1 + self.prefetch).min(self.index.blocks.len());
        let mut queued = Vec::new();
        for i in current + 1..last {
            if self.cache.contains_key(&i) || self.pending.contains_key(&i) {
                continue;
            }
            let block = self.index.blocks[i].clone();
            if block.unpadded_size.saturating_mul(self.prefetch as u64) > CACHE_BYTES {
                break; // that many at once would be held in memory together
            }
            let (tx, rx) = mpsc::channel();
            if let Some(raw) = self.raw_cache.get(&i) {
                let _ = tx.send(Ok(raw.clone()));
            } else {
                let source = self.source.clone();
                let spawned = std::thread::Builder::new()
                    .name("rv-prefetch".into())
                    .spawn(move || {
                        let _ = tx.send(source.pread(block.comp_offset, block.unpadded_size));
                    });
                if spawned.is_err() {
                    continue;
                }
            }
            self.pending.insert(i, rx);
            queued.push((i + 1).to_string());
        }
        if !queued.is_empty() {
            debug!("prefetching block(s) {}", queued.join(", "));
        }
    }

    /// Drop the prefetch machinery while leaving the stream readable.
    pub fn release(&mut self) {
        self.prefetch = 0;
        self.pending.clear();
    }
}

impl FileLike for XzBlockFile {
    fn budget(&self) -> Arc<Budget> {
        self.budget.clone()
    }

    fn read(&mut self, n: u64) -> Result<Vec<u8>> {
        let mut pos = self.pos.get();
        if pos >= self.size {
            return Ok(Vec::new());
        }
        let mut remaining = n.min(self.size - pos);
        self.budget.metadata(remaining, "one header")?;
        let mut out = Vec::with_capacity(remaining as usize);
        while remaining > 0 {
            let Some(block) = self.index.find(pos).cloned() else {
                break;
            };
            let plain = self.plaintext(&block)?;
            let off = (pos - block.uncomp_offset) as usize;
            if off >= plain.len() {
                break;
            }
            let take = (remaining as usize).min(plain.len() - off);
            out.extend_from_slice(&plain[off..off + take]);
            pos += take as u64;
            remaining -= take as u64;
        }
        self.pos.set(pos);
        Ok(out)
    }

    fn seek(&mut self, pos: u64) {
        self.pos.set(pos);
    }

    fn tell(&self) -> u64 {
        self.pos.get()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn position_handle(&self) -> Option<Arc<AtomicU64>> {
        Some(self.pos.handle())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fileio::MemFile;

    fn xz(data: &[u8]) -> Vec<u8> {
        use liblzma::stream::{Action, Check, Status, Stream};
        let mut stream = Stream::new_easy_encoder(1, Check::Crc64).unwrap();
        let mut out = Vec::with_capacity(data.len() + 1024);
        stream.process_vec(data, &mut out, Action::Run).unwrap();
        loop {
            out.reserve(64 * 1024);
            if stream.process_vec(&[], &mut out, Action::Finish).unwrap() == Status::StreamEnd {
                break;
            }
        }
        out
    }

    /// Several single-block streams back to back, with stream padding between them:
    /// legal xz, and a multi-block index without needing the threaded encoder.
    fn concatenated(data: &[u8], piece: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in data.chunks(piece) {
            out.extend(xz(chunk));
            out.extend([0u8; 4]);
        }
        out
    }

    #[test]
    fn index_and_block_access() {
        let data: Vec<u8> = (0..600_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let packed = concatenated(&data, 256 * 1024);
        let mem = Arc::new(MemFile::new(packed));
        let index = read_index(mem.as_ref()).unwrap();
        assert!(index.seekable());
        assert_eq!(index.streams, 10);
        assert_eq!(index.uncompressed_size(), data.len() as u64);
        let mut f = XzBlockFile::new(mem, Arc::new(index), 1, HashMap::new());
        f.seek(300_000);
        assert_eq!(f.read(1000).unwrap(), &data[300_000..301_000]);
        f.seek(0);
        assert_eq!(f.read_all().unwrap(), data);
    }

    #[test]
    fn single_block_is_not_seekable() {
        let packed = xz(b"hello world");
        let index = read_index(&MemFile::new(packed)).unwrap();
        assert!(!index.seekable());
        assert_eq!(index.uncompressed_size(), 11);
    }
}
