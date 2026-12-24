//! 7z metadata reader.
//!
//! A 7z archive keeps its header at the *end*, located by a 32-byte signature header at
//! offset 0. The header is normally itself LZMA-compressed (`kEncodedHeader`), so
//! listing an archive takes three small reads: signature, encoded header, packed header
//! stream. Reference: `DOC/7zFormat.txt` from the 7-Zip sources.

use super::bounded::{self, Pieces, Sink};
use crate::budget::Budget;
use crate::error::{Error, Result};
use crate::fileio::{pread_metadata, ReadAt};
use crate::model::{Entry, Kind, Locator};
use crate::util::{hb, py_repr, thousands};
use log::{debug, info};
use std::io::{self, BufRead, BufReader, Read};
use std::sync::Arc;

pub const SIGNATURE: &[u8] = b"7z\xbc\xaf\x27\x1c";
const SIGNATURE_HEADER_SIZE: u64 = 32;

const K_END: u8 = 0x00;
const K_HEADER: u8 = 0x01;
const K_ARCHIVE_PROPERTIES: u8 = 0x02;
const K_ADDITIONAL_STREAMS_INFO: u8 = 0x03;
const K_MAIN_STREAMS_INFO: u8 = 0x04;
const K_FILES_INFO: u8 = 0x05;
const K_PACK_INFO: u8 = 0x06;
const K_UNPACK_INFO: u8 = 0x07;
const K_SUBSTREAMS_INFO: u8 = 0x08;
const K_SIZE: u8 = 0x09;
const K_CRC: u8 = 0x0A;
const K_FOLDER: u8 = 0x0B;
const K_CODERS_UNPACK_SIZE: u8 = 0x0C;
const K_NUM_UNPACK_STREAM: u8 = 0x0D;
const K_EMPTY_STREAM: u8 = 0x0E;
const K_EMPTY_FILE: u8 = 0x0F;
const K_ANTI: u8 = 0x10;
const K_NAME: u8 = 0x11;
const K_MTIME: u8 = 0x14;
const K_WIN_ATTRIBUTES: u8 = 0x15;
const K_ENCODED_HEADER: u8 = 0x17;

const CODEC_COPY: &[u8] = b"\x00";
const CODEC_DELTA: &[u8] = b"\x03";
const CODEC_LZMA1: &[u8] = b"\x03\x01\x01";
const CODEC_LZMA2: &[u8] = b"\x21";
const CODEC_BCJ2: &[u8] = b"\x03\x03\x01\x1b";
const CODEC_DEFLATE: &[u8] = b"\x04\x01\x08";
const CODEC_BZIP2: &[u8] = b"\x04\x02\x02";
const CODEC_AES: &[u8] = b"\x06\xf1\x07\x01";

/// 7-Zip's own ceilings on one folder (NUM_FOLDER_CODERS_MAX and _STREAMS_MAX are 32).
const MAX_CODERS: u64 = 32;
const MAX_STREAMS: u64 = 32;

/// What one flag takes of the header, in the eighths of a byte `plausible` counts in.
const BIT: u64 = 1;
const BYTE: u64 = 8;

const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x10;
const FILE_ATTRIBUTE_UNIX_EXTENSION: u64 = 0x8000;
const S_IFMT: u64 = 0xF000;
const S_IFLNK: u64 = 0xA000;

fn err(msg: impl Into<String>) -> Error {
    Error::SevenZip(msg.into())
}

fn encrypted(msg: &str) -> Error {
    Error::Encrypted(msg.to_string())
}

/// Cursor over a header blob, with the 7z variable-length number encoding — which is
/// *not* LEB128: the leading byte's high bits say how many little-endian bytes follow.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    budget: Arc<Budget>,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], budget: &Arc<Budget>) -> Reader<'a> {
        Reader {
            data,
            pos: 0,
            budget: budget.clone(),
        }
    }

    fn byte(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| err("truncated 7z header"))?;
        self.pos += 1;
        Ok(b)
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let b = self
            .data
            .get(self.pos..self.pos.saturating_add(n))
            .ok_or_else(|| err("truncated 7z header"))?;
        self.pos += n;
        Ok(b)
    }

    fn num(&mut self) -> Result<u64> {
        let first = self.byte()? as u64;
        let mut mask = 0x80u64;
        let mut value = 0u64;
        for i in 0..8 {
            if first & mask == 0 {
                return Ok(value | ((first & (mask - 1)) << (8 * i)));
            }
            value |= (self.byte()? as u64) << (8 * i);
            mask >>= 1;
        }
        Ok(value)
    }

    /// A length of something that follows in this header.
    fn length(&mut self) -> Result<usize> {
        usize::try_from(self.num()?).map_err(|_| err("truncated 7z header"))
    }

    /// A number of things that follow, each costing `at_least` eighths of a byte of this
    /// header.
    fn count(&mut self, what: &str, at_least: u64) -> Result<u64> {
        let n = self.num()?;
        self.plausible(n, what, at_least)
    }

    /// A count is a claim, and the bytes left are the evidence for it. Nothing here may
    /// allocate or loop on a count that the rest of the header could not possibly hold.
    fn plausible(&self, n: u64, what: &str, at_least: u64) -> Result<u64> {
        self.budget.count(n, what)?;
        let left = self.data.len().saturating_sub(self.pos) as u128 * BYTE as u128;
        if n as u128 * at_least as u128 > left {
            return Err(err(format!(
                "7z header claims {} {what} but has no room for them",
                thousands(n)
            )));
        }
        Ok(n)
    }

    fn nums(&mut self, n: u64) -> Result<Vec<u64>> {
        (0..n).map(|_| self.num()).collect()
    }

    fn uint32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    fn uint64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    /// `count` bits, most-significant bit of each byte first.
    fn bits(&mut self, count: u64) -> Result<Vec<bool>> {
        self.plausible(count, "flags", BIT)?;
        let mut out = Vec::with_capacity(count as usize);
        let (mut b, mut mask) = (0u8, 0u8);
        for _ in 0..count {
            if mask == 0 {
                b = self.byte()?;
                mask = 0x80;
            }
            out.push(b & mask != 0);
            mask >>= 1;
        }
        Ok(out)
    }

    /// Which of `count` values are present; each present one takes `item` bytes.
    fn bits_all_defined(&mut self, count: u64, item: u64) -> Result<Vec<bool>> {
        if self.byte()? != 0 {
            self.plausible(count, "values", item * BYTE)?;
            return Ok(vec![true; count as usize]);
        }
        self.bits(count)
    }

    fn skip_to(&mut self, pos: usize) -> Result<()> {
        if pos > self.data.len() {
            return Err(err("truncated 7z header"));
        }
        self.pos = pos;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Coder {
    pub method: Vec<u8>,
    pub props: Vec<u8>,
    pub num_in: u64,
    pub num_out: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Folder {
    pub coders: Vec<Coder>,
    pub bind_pairs: Vec<(u64, u64)>,
    pub packed_indices: Vec<u64>,
    pub unpack_sizes: Vec<u64>,
    pub num_unpack_substreams: u64,
    pub substream_sizes: Vec<u64>,
    pub pack_offset: u64,
    pub pack_sizes: Vec<u64>,
    pub crc: Option<u32>,
    pub substream_crcs: Vec<Option<u32>>,
}

impl Folder {
    /// Size of the folder's final output stream.
    pub fn output_size(&self) -> u64 {
        let bound: Vec<u64> = self.bind_pairs.iter().map(|(_, out)| *out).collect();
        for (i, size) in self.unpack_sizes.iter().enumerate() {
            if !bound.contains(&(i as u64)) {
                return *size;
            }
        }
        self.unpack_sizes.last().copied().unwrap_or(0)
    }

    pub fn packed_size(&self) -> u64 {
        // Saturating: a sum past the end of any file is refused when it is read.
        self.pack_sizes.iter().fold(0, |a, b| a.saturating_add(*b))
    }

    pub fn is_encrypted(&self) -> bool {
        self.coders.iter().any(|c| c.method == CODEC_AES)
    }
}

fn read_folder(r: &mut Reader) -> Result<Folder> {
    let num_coders = r.num()?;
    if num_coders == 0 || num_coders > MAX_CODERS {
        return Err(err(format!("a 7z folder cannot have {num_coders} coders")));
    }
    let mut coders = Vec::new();
    let (mut total_in, mut total_out) = (0u64, 0u64);
    for _ in 0..num_coders {
        let flags = r.byte()?;
        let method = r.bytes((flags & 0x0f) as usize)?.to_vec();
        let (mut num_in, mut num_out) = (1, 1);
        if flags & 0x10 != 0 {
            num_in = r.num()?;
            num_out = r.num()?;
            if num_in > MAX_STREAMS || num_out > MAX_STREAMS {
                return Err(err("a 7z coder declares too many streams"));
            }
        }
        let mut props = Vec::new();
        if flags & 0x20 != 0 {
            let n = r.length()?;
            props = r.bytes(n)?.to_vec();
        }
        coders.push(Coder {
            method,
            props,
            num_in,
            num_out,
        });
        total_in += num_in;
        total_out += num_out;
    }
    let mut bind_pairs = Vec::new();
    for _ in 0..total_out.saturating_sub(1) {
        bind_pairs.push((r.num()?, r.num()?));
    }
    let num_packed = total_in.saturating_sub(bind_pairs.len() as u64);
    if total_out < 1 || num_packed < 1 {
        return Err(err("a 7z folder whose streams do not add up"));
    }
    let packed_indices = if num_packed == 1 {
        let bound_in: Vec<u64> = bind_pairs.iter().map(|(i, _)| *i).collect();
        (0..total_in)
            .filter(|i| !bound_in.contains(i))
            .take(1)
            .collect()
    } else {
        r.nums(num_packed)?
    };
    Ok(Folder {
        coders,
        bind_pairs,
        packed_indices,
        num_unpack_substreams: 1,
        ..Folder::default()
    })
}

fn read_digests(r: &mut Reader, count: u64) -> Result<Vec<Option<u32>>> {
    r.bits_all_defined(count, 4)?
        .into_iter()
        .map(|d| d.then(|| r.uint32()).transpose())
        .collect()
}

/// Parse a StreamsInfo block into folders with their pack offsets and sizes.
fn read_streams_info(r: &mut Reader) -> Result<Vec<Folder>> {
    let mut pack_pos = 0;
    let mut pack_sizes: Vec<u64> = Vec::new();
    let mut folders: Vec<Folder> = Vec::new();

    let mut prop = r.byte()?;
    if prop == K_PACK_INFO {
        pack_pos = r.num()?;
        let num_pack = r.count("packed streams", 0)?;
        loop {
            let p = r.byte()?;
            match p {
                K_END => break,
                K_SIZE => {
                    r.plausible(num_pack, "packed streams", BYTE)?;
                    pack_sizes = r.nums(num_pack)?;
                }
                K_CRC => {
                    read_digests(r, num_pack)?;
                }
                _ => return Err(err(format!("unexpected id 0x{p:02x} in PackInfo"))),
            }
        }
        prop = r.byte()?;
    }

    if prop == K_UNPACK_INFO {
        if r.byte()? != K_FOLDER {
            return Err(err("expected kFolder in UnPackInfo"));
        }
        let num_folders = r.count("folders", BYTE)?;
        if r.byte()? != 0 {
            return Err(err("external folder definitions are not supported"));
        }
        for _ in 0..num_folders {
            folders.push(read_folder(r)?);
        }
        if r.byte()? != K_CODERS_UNPACK_SIZE {
            return Err(err("expected kCodersUnPackSize"));
        }
        for f in folders.iter_mut() {
            let total_out: u64 = f.coders.iter().map(|c| c.num_out).sum();
            f.unpack_sizes = r.nums(total_out)?;
        }
        loop {
            let p = r.byte()?;
            match p {
                K_END => break,
                K_CRC => {
                    let digests = read_digests(r, folders.len() as u64)?;
                    for (f, crc) in folders.iter_mut().zip(digests) {
                        f.crc = crc;
                    }
                }
                _ => return Err(err(format!("unexpected id 0x{p:02x} in UnPackInfo"))),
            }
        }
        prop = r.byte()?;
    }

    // Distribute pack streams across folders in order.
    let (mut offset, mut idx) = (0u64, 0usize);
    for f in folders.iter_mut() {
        let n = f.packed_indices.len().max(1);
        f.pack_offset = pack_pos.saturating_add(offset);
        f.pack_sizes = pack_sizes.iter().skip(idx).take(n).copied().collect();
        offset = offset.saturating_add(f.packed_size());
        idx += n;
    }

    if prop == K_SUBSTREAMS_INFO {
        read_substreams_info(r, &mut folders)?;
        prop = r.byte()?;
    }
    if prop != K_END {
        return Err(err(format!(
            "expected kEnd in StreamsInfo, got 0x{prop:02x}"
        )));
    }
    Ok(folders)
}

fn read_substreams_info(r: &mut Reader, folders: &mut [Folder]) -> Result<()> {
    for f in folders.iter_mut() {
        f.num_unpack_substreams = 1;
    }
    let mut prop = r.byte()?;
    if prop == K_NUM_UNPACK_STREAM {
        for f in folders.iter_mut() {
            f.num_unpack_substreams = r.count("files in one folder", 0)?;
        }
        prop = r.byte()?;
    }
    for f in folders.iter_mut() {
        if f.num_unpack_substreams == 0 {
            continue;
        }
        let mut total = 0u64;
        let mut sizes = Vec::new();
        if prop == K_SIZE {
            sizes = r
                .plausible(f.num_unpack_substreams - 1, "file sizes", BYTE)
                .and_then(|n| r.nums(n))?;
            total = sizes.iter().fold(0, |a, b| a.saturating_add(*b));
        }
        let last = f
            .output_size()
            .checked_sub(total)
            .ok_or_else(|| err("the files in a 7z folder are larger than the folder"))?;
        sizes.push(last);
        f.substream_sizes = sizes;
    }
    if prop == K_SIZE {
        prop = r.byte()?;
    }
    while prop != K_END {
        if prop != K_CRC {
            return Err(err(format!("unexpected id 0x{prop:02x} in SubStreamsInfo")));
        }
        // A folder holding one file whose checksum was already given is not repeated here.
        let repeats = |f: &Folder| !(f.num_unpack_substreams == 1 && f.crc.is_some());
        let expected = folders
            .iter()
            .filter(|f| repeats(f))
            .fold(0u64, |a, f| a.saturating_add(f.num_unpack_substreams));
        let mut digests = read_digests(r, expected)?.into_iter();
        for f in folders.iter_mut().filter(|f| repeats(f)) {
            let n = f.num_unpack_substreams as usize;
            f.substream_crcs = digests.by_ref().take(n).collect();
        }
        prop = r.byte()?;
    }
    Ok(())
}

/// Exactly `left` bytes of what `inner` makes. The size a coder declares is the ceiling on
/// what the next one is fed, and the floor below which its stream has been cut short.
struct Exactly<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Exactly<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        if want == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The delta filter: every byte is stored as its difference from the one `dist` before it.
struct Delta<R> {
    inner: R,
    dist: u8,
    at: u8,
    history: [u8; 256],
}

impl<R: Read> Read for Delta<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        for b in &mut buf[..n] {
            // `dist` is one less than the distance, which can be 256.
            *b = b.wrapping_add(
                self.history[self.at.wrapping_sub(self.dist).wrapping_sub(1) as usize],
            );
            self.history[self.at as usize] = *b;
            self.at = self.at.wrapping_add(1);
        }
        Ok(n)
    }
}

type Stage<'a> = Box<dyn BufRead + 'a>;

fn lzma<'a>(
    input: Stage<'a>,
    name: &str,
    build: impl FnOnce(&mut liblzma::stream::Filters) -> Option<()>,
) -> Result<Box<dyn Read + 'a>> {
    let mut filters = liblzma::stream::Filters::new();
    let stream = build(&mut filters)
        .and_then(|()| liblzma::stream::Stream::new_raw_decoder(&filters).ok())
        .ok_or_else(|| err(format!("bad {name} properties")))?;
    Ok(Box::new(liblzma::bufread::XzDecoder::new_stream(
        input, stream,
    )))
}

fn stage<'a>(coder: &Coder, input: Stage<'a>, out_size: u64) -> Result<Stage<'a>> {
    let props = coder.props.as_slice();
    let inner: Box<dyn Read + 'a> = match coder.method.as_slice() {
        CODEC_COPY => input,
        CODEC_LZMA1 => lzma(input, "LZMA1", |f| {
            let fitted = bounded::fit_lzma1(props, out_size)?;
            f.lzma1_properties(&fitted).ok().map(|_| ())
        })?,
        CODEC_LZMA2 => lzma(input, "LZMA2", |f| {
            let fitted = bounded::fit_lzma2(props, out_size)?;
            f.lzma2_properties(&fitted).ok().map(|_| ())
        })?,
        CODEC_BZIP2 => Box::new(bzip2::bufread::MultiBzDecoder::new(input)),
        CODEC_DEFLATE => Box::new(flate2::bufread::DeflateDecoder::new(input)),
        CODEC_DELTA => Box::new(Delta {
            inner: input,
            dist: props.first().copied().unwrap_or(0),
            at: 0,
            history: [0; 256],
        }),
        CODEC_AES => {
            return Err(encrypted(
                "archive is encrypted (AES-256); a password is required",
            ))
        }
        CODEC_BCJ2 => return Err(err("BCJ2 folders are not supported")),
        other => {
            let hex: String = other.iter().map(|b| format!("{b:02x}")).collect();
            return Err(err(format!("unsupported 7z codec {hex}")));
        }
    };
    let exact = Exactly {
        inner,
        left: out_size,
    };
    Ok(Box::new(BufReader::with_capacity(64 * 1024, exact)))
}

/// A folder's plaintext, decoded as it is read. An unsupported codec is refused here,
/// before anything is fetched. Anything with multiple packed inputs, such as BCJ2, is
/// refused explicitly rather than silently mis-decoded.
fn open_folder<'a>(folder: &Folder, packed: Pieces<'a>) -> Result<Stage<'a>> {
    if folder.is_encrypted() {
        return Err(encrypted(
            "archive is encrypted (AES-256); a password is required",
        ));
    }
    if folder.packed_indices.len() > 1 {
        return Err(err("multi-stream (e.g. BCJ2) folders are not supported"));
    }
    let mut chain: Stage<'a> = Box::new(packed);
    for (i, coder) in folder.coders.iter().enumerate() {
        let size = folder
            .unpack_sizes
            .get(i)
            .copied()
            .unwrap_or_else(|| folder.output_size());
        chain = stage(coder, chain, size)?;
    }
    Ok(chain)
}

/// A whole folder in memory. For headers, whose size the caller has already checked.
fn decode_folder(folder: &Folder, packed: &[u8]) -> Result<Vec<u8>> {
    let pieces = Pieces::new(
        |at, n| Ok(packed[at as usize..(at + n) as usize].to_vec()),
        0,
        packed.len() as u64,
        bounded::PIECE,
    );
    let size = match folder.coders.len() {
        0 => packed.len() as u64,
        n => folder
            .unpack_sizes
            .get(n - 1)
            .copied()
            .unwrap_or_else(|| folder.output_size()),
    };
    let mut out = Vec::new();
    bounded::decode(
        &mut open_folder(folder, pieces)?,
        size,
        "7z data",
        &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        },
    )?;
    Ok(out)
}

/// One member's bytes. Everything before it in its folder is decoded and dropped.
pub fn read_member(
    fp: &dyn ReadAt,
    parsed: &SevenZipArchive,
    entry: &Entry,
    sink: Sink,
) -> Result<()> {
    let Locator::SevenZip {
        folder,
        offset,
        size,
        crc: expected,
    } = entry.locator
    else {
        return Ok(());
    };
    if size == 0 {
        return Ok(());
    }
    let folder = &parsed.folders[folder];
    let packed = Pieces::new(
        |at, n| fp.pread(at, n),
        parsed.base_offset.saturating_add(folder.pack_offset),
        folder.packed_size(),
        bounded::PIECE,
    );
    let mut plain = open_folder(folder, packed)?;
    bounded::decode(&mut plain, offset, "7z data", &mut |_| Ok(()))?;
    let mut crc = crc32fast::Hasher::new();
    bounded::decode(&mut plain, size, "7z data", &mut |b| {
        crc.update(b);
        sink(b)
    })?;
    if expected.is_some_and(|want| want != crc.finalize()) {
        return Err(err(format!(
            "{} is corrupt (CRC mismatch)",
            py_repr(&entry.path)
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SevenZipArchive {
    pub entries: Vec<Entry>,
    pub folders: Vec<Folder>,
    pub base_offset: u64,
    pub bytes_fetched: u64,
    pub solid: bool,
}

fn filetime_to_unix(ft: u64) -> Option<f64> {
    if ft == 0 {
        return None;
    }
    Some(ft as f64 / 10_000_000.0 - 11_644_473_600.0)
}

/// Read a 7z archive's metadata using three small positional reads.
pub fn read_archive(fp: &dyn ReadAt) -> Result<SevenZipArchive> {
    let sig = fp.pread(0, SIGNATURE_HEADER_SIZE)?;
    if !sig.starts_with(SIGNATURE) {
        return Err(err("not a 7z archive"));
    }
    if sig.len() < 32 {
        return Err(err("truncated 7z signature header"));
    }
    let budget = fp.budget();
    let next_offset = u64::from_le_bytes(sig[12..20].try_into().unwrap());
    let next_size = u64::from_le_bytes(sig[20..28].try_into().unwrap());
    let next_crc = u32::from_le_bytes(sig[28..32].try_into().unwrap());
    if next_size == 0 {
        return Ok(SevenZipArchive {
            entries: Vec::new(),
            folders: Vec::new(),
            base_offset: SIGNATURE_HEADER_SIZE,
            bytes_fetched: SIGNATURE_HEADER_SIZE,
            solid: false,
        });
    }
    let base = SIGNATURE_HEADER_SIZE;
    debug!(
        "7z header: {} at offset {}",
        hb(next_size),
        base.saturating_add(next_offset)
    );
    let mut blob = pread_metadata(
        fp,
        base.saturating_add(next_offset),
        next_size,
        "the 7z header",
    )?;
    if blob.len() as u64 != next_size {
        return Err(err(
            "the 7z header lies past the end of the file (truncated archive?)",
        ));
    }
    if crc32fast::hash(&blob) != next_crc {
        return Err(err("corrupt 7z header (CRC mismatch)"));
    }
    let mut fetched = SIGNATURE_HEADER_SIZE + next_size;

    let mut r = Reader::new(&blob, &budget);
    let mut prop = r.byte()?;
    if prop == K_ENCODED_HEADER {
        let folders = read_streams_info(&mut r)?;
        let Some(folder) = folders.first() else {
            return Err(err("encoded header declares no folder"));
        };
        if folder.is_encrypted() {
            return Err(encrypted(
                "archive header is encrypted (-mhe=on); file names cannot be read without a password",
            ));
        }
        let packed = pread_metadata(
            fp,
            base.saturating_add(folder.pack_offset),
            folder.packed_size(),
            "the 7z header",
        )?;
        fetched += packed.len() as u64;
        let largest = folder.unpack_sizes.iter().max().copied().unwrap_or(0);
        budget.metadata(largest, "the unpacked 7z header")?;
        let decoded = decode_folder(folder, &packed)?;
        if folder
            .crc
            .is_some_and(|crc| crc != crc32fast::hash(&decoded))
        {
            return Err(err("corrupt 7z header (CRC mismatch after unpacking)"));
        }
        blob = decoded;
        r = Reader::new(&blob, &budget);
        prop = r.byte()?;
    }
    if prop != K_HEADER {
        return Err(err(format!("expected kHeader, got 0x{prop:02x}")));
    }

    // Any folders read above belonged to the *header* stream; the archive's own come
    // from kMainStreamsInfo below.
    let mut folders = Vec::new();
    let mut entries = Vec::new();
    prop = r.byte()?;
    if prop == K_ARCHIVE_PROPERTIES {
        loop {
            if r.byte()? == K_END {
                break;
            }
            let n = r.length()?;
            r.bytes(n)?;
        }
        prop = r.byte()?;
    }
    if prop == K_ADDITIONAL_STREAMS_INFO {
        read_streams_info(&mut r)?;
        prop = r.byte()?;
    }
    if prop == K_MAIN_STREAMS_INFO {
        folders = read_streams_info(&mut r)?;
        prop = r.byte()?;
    }
    if prop == K_FILES_INFO {
        entries = read_files_info(&mut r, &folders)?;
        r.byte()?;
    }

    let solid = folders.iter().any(|f| f.num_unpack_substreams > 1);
    info!(
        "7z header: {} entries in {} folder(s), solid {}, read {}",
        entries.len(),
        folders.len(),
        if solid { "yes" } else { "no" },
        hb(fetched)
    );
    Ok(SevenZipArchive {
        entries,
        folders,
        base_offset: base,
        bytes_fetched: fetched,
        solid,
    })
}

fn read_files_info(r: &mut Reader, folders: &[Folder]) -> Result<Vec<Entry>> {
    // A name is at least its two-byte terminator.
    let count = r.count("files", 2 * BYTE)?;
    let num_files = count as usize;
    let mut empty_streams = vec![false; num_files];
    let mut empty_files: Vec<bool> = Vec::new();
    let mut anti: Vec<bool> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut mtimes: Vec<Option<f64>> = vec![None; num_files];
    let mut attributes: Vec<Option<u64>> = vec![None; num_files];

    loop {
        let ptype = r.byte()?;
        if ptype == K_END {
            break;
        }
        let size = r.length()?;
        let end = r.pos.saturating_add(size);
        let empty = empty_streams.iter().filter(|b| **b).count() as u64;
        match ptype {
            K_EMPTY_STREAM => empty_streams = r.bits(count)?,
            K_EMPTY_FILE => empty_files = r.bits(empty)?,
            K_ANTI => anti = r.bits(empty)?,
            K_NAME => {
                if r.byte()? != 0 {
                    return Err(err("external file names are not supported"));
                }
                let n = end
                    .checked_sub(r.pos)
                    .ok_or_else(|| err("truncated 7z header"))?;
                let raw = r.bytes(n)?;
                let units: Vec<u16> = raw
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let mut text = String::from_utf16_lossy(&units);
                if raw.len() % 2 == 1 {
                    text.push('\u{fffd}');
                }
                names = text
                    .split('\0')
                    .take(num_files)
                    .map(str::to_string)
                    .collect();
            }
            K_MTIME => {
                let defined = r.bits_all_defined(count, 8)?;
                if r.byte()? != 0 {
                    return Err(err("external timestamps are not supported"));
                }
                for (i, d) in defined.into_iter().enumerate() {
                    if d {
                        mtimes[i] = filetime_to_unix(r.uint64()?);
                    }
                }
            }
            K_WIN_ATTRIBUTES => {
                let defined = r.bits_all_defined(count, 4)?;
                if r.byte()? != 0 {
                    return Err(err("external attributes are not supported"));
                }
                for (i, d) in defined.into_iter().enumerate() {
                    if d {
                        attributes[i] = Some(r.uint32()? as u64);
                    }
                }
            }
            // Unknown or uninteresting properties (kCTime, kATime, kDummy, ...) are
            // skipped wholesale using the declared size.
            _ => {}
        }
        r.skip_to(end)?;
    }

    // Flatten folder substreams into one ordered list of (folder index, offset, size,
    // checksum).
    let mut stream_locs: Vec<(usize, u64, u64, Option<u32>)> = Vec::new();
    for (fi, f) in folders.iter().enumerate() {
        let sizes = if !f.substream_sizes.is_empty() {
            f.substream_sizes.clone()
        } else if f.num_unpack_substreams > 0 {
            vec![f.output_size()]
        } else {
            Vec::new()
        };
        let mut offset = 0u64;
        for (si, s) in sizes.iter().copied().enumerate() {
            let crc = if !f.substream_crcs.is_empty() {
                f.substream_crcs.get(si).copied().flatten()
            } else if sizes.len() == 1 {
                f.crc
            } else {
                None
            };
            stream_locs.push((fi, offset, s, crc));
            offset = offset.saturating_add(s);
        }
    }

    let mut entries = Vec::with_capacity(num_files);
    let (mut stream_i, mut empty_i) = (0usize, 0usize);
    for i in 0..num_files {
        let name = names
            .get(i)
            .cloned()
            .unwrap_or_else(|| format!("<unnamed-{i}>"))
            .replace('\\', "/");
        let attr = attributes[i];
        let (mut kind, size, locator);
        if empty_streams.get(i).copied().unwrap_or(false) {
            let is_file = empty_files.get(empty_i).copied().unwrap_or(false);
            let is_anti = anti.get(empty_i).copied().unwrap_or(false);
            empty_i += 1;
            kind = if is_file || is_anti {
                Kind::File
            } else {
                Kind::Dir
            };
            size = 0;
            locator = Locator::None;
        } else {
            kind = Kind::File;
            match stream_locs.get(stream_i) {
                Some(&(folder, offset, s, crc)) => {
                    size = s;
                    locator = Locator::SevenZip {
                        folder,
                        offset,
                        size: s,
                        crc,
                    };
                }
                None => {
                    size = 0;
                    locator = Locator::None;
                }
            }
            stream_i += 1;
        }
        let mut mode = None;
        if let Some(attr) = attr {
            if attr & FILE_ATTRIBUTE_UNIX_EXTENSION != 0 {
                mode = Some((attr >> 16) & 0xFFFF);
            }
            if attr & FILE_ATTRIBUTE_DIRECTORY != 0 {
                kind = Kind::Dir;
            }
            // 7z marks a symlink only by S_IFLNK in the unix extension; checked after the
            // directory bit because a link to a directory can carry both.
            if mode.is_some_and(|m| m & S_IFMT == S_IFLNK) {
                kind = Kind::Symlink;
            }
        }
        entries.push(Entry {
            path: name,
            size,
            csize: None,
            mtime: mtimes[i],
            mode,
            kind,
            linkname: String::new(),
            locator,
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_encoding() {
        let budget = Arc::default();
        let mut r = Reader::new(&[0x05, 0x80, 0xff, 0xc0, 0x01, 0x02], &budget);
        assert_eq!(r.num().unwrap(), 5);
        assert_eq!(r.num().unwrap(), 0xff);
        assert_eq!(r.num().unwrap(), 0x0201);
        assert!(r.num().is_err());
    }

    fn folder(chain: &[(&[u8], &[u8], u64)], packed: &[u8]) -> Folder {
        Folder {
            coders: chain
                .iter()
                .map(|(method, props, _)| Coder {
                    method: method.to_vec(),
                    props: props.to_vec(),
                    num_in: 1,
                    num_out: 1,
                })
                .collect(),
            packed_indices: vec![0],
            unpack_sizes: chain.iter().map(|c| c.2).collect(),
            num_unpack_substreams: 1,
            pack_sizes: vec![packed.len() as u64],
            ..Folder::default()
        }
    }

    fn bz2(data: &[u8]) -> Vec<u8> {
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), Default::default());
        io::Write::write_all(&mut enc, data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn coders_are_chained_and_each_keeps_its_size() {
        let near = folder(&[(CODEC_DELTA, &[0], 4)], &[1; 4]);
        assert_eq!(decode_folder(&near, &[1; 4]).unwrap(), [1, 2, 3, 4]);
        let ones = vec![1u8; 600];
        let far = folder(&[(CODEC_DELTA, &[255], 600)], &ones);
        let want: Vec<u8> = (0..600).map(|i| (i / 256 + 1) as u8).collect();
        assert_eq!(decode_folder(&far, &ones).unwrap(), want);

        let packed = bz2(&[1; 100]);
        let both = folder(
            &[(CODEC_BZIP2, &[], 100), (CODEC_DELTA, &[0], 100)],
            &packed,
        );
        let want: Vec<u8> = (1..=100).collect();
        assert_eq!(decode_folder(&both, &packed).unwrap(), want);
        // The first coder may not feed the second more than it said it would.
        let false_size = folder(&[(CODEC_BZIP2, &[], 10), (CODEC_DELTA, &[0], 100)], &packed);
        let e = decode_folder(&false_size, &packed).unwrap_err().to_string();
        assert!(e.contains("ends before"), "{e}");
    }

    #[test]
    fn the_declared_size_is_a_ceiling_and_a_floor() {
        let packed = bz2(&vec![0u8; 20 << 20]);
        let small = folder(&[(CODEC_BZIP2, &[], 16)], &packed);
        assert_eq!(decode_folder(&small, &packed).unwrap(), [0; 16]);
        for (method, packed) in [
            (CODEC_BZIP2, bz2(b"hello")),
            (CODEC_COPY, b"hello".to_vec()),
        ] {
            let f = folder(&[(method, &[], 10 << 20)], &packed);
            let e = decode_folder(&f, &packed).unwrap_err().to_string();
            assert!(e.contains("ends before"), "{e}");
        }
        let two = [bz2(b"one"), bz2(b"two")].concat();
        let f = folder(&[(CODEC_BZIP2, &[], 6)], &two);
        assert_eq!(decode_folder(&f, &two).unwrap(), b"onetwo");
    }

    #[test]
    fn an_unsupported_codec_is_refused_before_anything_is_fetched() {
        for method in [CODEC_BCJ2, CODEC_AES, b"\x09\x09".as_slice()] {
            let f = folder(&[(CODEC_COPY, &[], 5), (method, &[], 5)], &[0; 5]);
            let never = Pieces::new(|_, _| panic!("fetched"), 0, 5, 5);
            assert!(open_folder(&f, never).is_err());
        }
    }

    fn number(v: u64) -> Vec<u8> {
        [&[0xff], v.to_le_bytes().as_slice()].concat()
    }

    fn file(header: &[u8], body: &[u8]) -> crate::fileio::MemFile {
        let mut start = (body.len() as u64).to_le_bytes().to_vec();
        start.extend((header.len() as u64).to_le_bytes());
        start.extend(crc32fast::hash(header).to_le_bytes());
        let mut out = b"7z\xbc\xaf\x27\x1c\x00\x04".to_vec();
        out.extend(crc32fast::hash(&start).to_le_bytes());
        out.extend(start);
        out.extend(body);
        out.extend(header);
        crate::fileio::MemFile::new(out)
    }

    #[test]
    fn a_header_cannot_name_more_than_it_has_bytes_for() {
        for count in [1 << 16, 1 << 20, 1 << 26, 1 << 60, u64::MAX] {
            let header = [&[K_HEADER, K_FILES_INFO], number(count).as_slice(), &[0, 0]].concat();
            assert!(read_archive(&file(&header, b"")).is_err(), "{count}");
        }
        let budget = Arc::default();
        assert!(read_digests(&mut Reader::new(&[1], &budget), 1 << 31).is_err());
        assert!(read_digests(&mut Reader::new(&[1], &budget), 1_000_000).is_err());
    }

    #[test]
    fn a_header_that_stops_anywhere_is_an_error() {
        let header = [&[K_HEADER, K_FILES_INFO], number(1).as_slice(), &[0, 0]].concat();
        for cut in 1..12 {
            assert!(read_archive(&file(&header[..cut], b"")).is_err(), "{cut}");
        }
    }

    #[test]
    fn a_header_that_unpacks_to_a_terabyte_is_refused() {
        let mut header = vec![K_ENCODED_HEADER, K_PACK_INFO, 0, 1, K_SIZE, 5, K_END];
        header.extend([K_UNPACK_INFO, K_FOLDER, 1, 0, 1, 0x21, 0x21, 1, 8]);
        header.push(K_CODERS_UNPACK_SIZE);
        header.extend(number(1 << 40));
        header.extend([K_END, K_END]);
        let e = read_archive(&file(&header, b"\x01\x00\x00x\x00")).unwrap_err();
        assert!(
            matches!(&e, Error::Budget(m) if m.contains("--max-metadata")),
            "{e}"
        );
    }

    #[test]
    fn rejects_non_7z() {
        let mem = crate::fileio::MemFile::new(vec![0u8; 64]);
        assert!(matches!(read_archive(&mem), Err(Error::SevenZip(_))));
    }
}
