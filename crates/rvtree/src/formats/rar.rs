//! RAR listing and extraction, hand-rolled.
//!
//! RAR keeps no central index: every file header sits immediately after the previous
//! member's packed data, so enumerating an archive means walking that chain. The headers
//! are self-describing and this module drives its own reads, so it pulls a small window
//! per header instead of paying a readahead floor for every hop.
//!
//! Two generations are handled, sharing nothing but their first four bytes: RAR4 is
//! fixed-layout little-endian structs, RAR5 a vint-based redesign. Only stored members
//! are read here; RAR's compression is proprietary, so a compressed member is spliced
//! into a synthetic archive built from this archive's own verbatim headers and handed to
//! an installed `unrar` (or `7z`). See [`synthesize`].

use super::bounded::{self, Pieces, Sink};
use super::segment;
use crate::budget::{gather, Budget};
use crate::error::{Error, Result};
use crate::fileio::{pread_metadata, ReadAt};
use crate::model::{Entry, Kind, Locator, RarLocator};
use crate::progress;
use crate::util::{hb, py_repr, timegm, which};
use log::{debug, info, warn};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SIGNATURE_V4: &[u8] = b"Rar!\x1a\x07\x00";
pub const SIGNATURE_V5: &[u8] = b"Rar!\x1a\x07\x01\x00";

/// unrar itself searches about a megabyte for the mark block, because a self-extracting
/// archive carries an executable stub in front of it.
const SFX_SCAN_LIMIT: u64 = 1 << 20;

const WINDOW: u64 = 4096;
const MAX_HEADER_V4: u64 = 0x10000;
const MAX_HEADER_V5: u64 = 1 << 20;
const MAX_NAME: usize = 64 * 1024;
const MAX_BLOCKS: u64 = 5_000_000;
const MAX_INLINE_LINK: u64 = 4096;

/// How long an external decompressor may run: a base, plus time to work at a slow pace.
const HELPER_SECONDS: u64 = 120;
const HELPER_RATE: u64 = 1024 * 1024;

const BLOCK_MAIN_V4: u8 = 0x73;
const BLOCK_FILE_V4: u8 = 0x74;
const BLOCK_END_V4: u8 = 0x7B;

const BLOCK_MAIN_V5: u64 = 1;
const BLOCK_FILE_V5: u64 = 2;
const BLOCK_CRYPT_V5: u64 = 4;
const BLOCK_END_V5: u64 = 5;

const HEADER: &str = "a RAR header";

fn err(msg: impl Into<String>) -> Error {
    Error::Rar(msg.into())
}

/// Everything learned from the signature and the main archive header.
#[derive(Debug, Clone)]
pub struct RarInfo {
    pub version: u8,
    pub base_offset: u64,
    pub body_offset: u64,
    pub main_offset: u64,
    pub main_size: u64,
    pub volume: bool,
    pub solid: bool,
    pub recovery: bool,
    pub volume_number: Option<u64>,
}

/// One cached positional read, sized for headers rather than member data.
struct Window {
    fp: Arc<dyn ReadAt>,
    total: u64,
    start: u64,
    buf: Vec<u8>,
}

impl Window {
    fn new(fp: Arc<dyn ReadAt>) -> Window {
        Window {
            total: fp.size(),
            fp,
            start: 0,
            buf: Vec::new(),
        }
    }

    fn read(&mut self, offset: u64, length: u64) -> Result<Vec<u8>> {
        if length == 0 || (self.total > 0 && offset >= self.total) {
            return Ok(Vec::new());
        }
        let covered = self.start <= offset
            && offset.saturating_add(length) <= self.start + self.buf.len() as u64;
        if !covered {
            let mut want = length.max(WINDOW);
            if self.total > 0 {
                want = want.min(self.total - offset);
            }
            self.buf = pread_metadata(self.fp.as_ref(), offset, want, HEADER)?;
            self.start = offset;
        }
        let lo = (offset - self.start) as usize;
        let hi = (lo + length as usize).min(self.buf.len());
        Ok(self.buf.get(lo..hi).unwrap_or(&[]).to_vec())
    }
}

/// A RAR5 variable-length integer: ten bytes at most, 64 bits at seven a byte.
fn vint(buf: &[u8], mut pos: usize) -> Result<(u64, usize)> {
    let (mut value, mut shift) = (0u64, 0u32);
    for _ in 0..10 {
        let Some(&byte) = buf.get(pos) else {
            return Err(err("truncated variable-length integer in a RAR5 header"));
        };
        pos += 1;
        if shift < 64 {
            value |= ((byte & 0x7f) as u64) << shift;
        }
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
    }
    Err(err("over-long variable-length integer in a RAR5 header"))
}

fn vint_bytes(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        out.push(if value != 0 { byte | 0x80 } else { byte });
        if value == 0 {
            return out;
        }
    }
}

fn le16(b: &[u8], at: usize) -> Result<u64> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]) as u64)
        .ok_or_else(|| err("truncated RAR header"))
}

fn le32(b: &[u8], at: usize) -> Result<u64> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()) as u64)
        .ok_or_else(|| err("truncated RAR header"))
}

/// Locate the RAR mark block, returning (offset, version). Offset zero costs nothing;
/// only when it fails is the first megabyte scanned for a self-extracting stub.
pub fn find_signature(fp: &dyn ReadAt) -> Result<(u64, u8)> {
    let head = pread_metadata(fp, 0, SIGNATURE_V5.len() as u64, HEADER)?;
    if head.starts_with(SIGNATURE_V5) {
        return Ok((0, 5));
    }
    if head.starts_with(SIGNATURE_V4) {
        return Ok((0, 4));
    }
    let window = fp.size().min(SFX_SCAN_LIMIT);
    info!(
        "no signature at offset 0; scanning the first {} for an SFX stub",
        hb(window)
    );
    progress::get().stage("sfx scan", &hb(window));
    let blob = pread_metadata(fp, 0, window, HEADER)?;
    for (sig, version) in [(SIGNATURE_V5, 5u8), (SIGNATURE_V4, 4u8)] {
        if let Some(at) = blob.windows(sig.len()).position(|w| w == sig) {
            return Ok((at as u64, version));
        }
    }
    Err(err(format!(
        "no RAR signature in the first {}; this is not a RAR archive",
        hb(window)
    )))
}

struct Block4 {
    offset: u64,
    htype: u8,
    flags: u64,
    head_size: u64,
    add_size: u64,
    body: Vec<u8>,
}

impl Block4 {
    fn data_offset(&self) -> u64 {
        self.offset.saturating_add(self.head_size)
    }
    fn next(&self) -> u64 {
        self.data_offset().saturating_add(self.add_size)
    }
}

fn read_block4(win: &mut Window, offset: u64) -> Result<Option<Block4>> {
    let mut raw = win.read(offset, WINDOW)?;
    if raw.len() < 11 {
        return Ok(None); // not even a base header left: a clean end
    }
    let htype = raw[2];
    let flags = le16(&raw, 3)?;
    let head_size = le16(&raw, 5)?;
    if !(7..=MAX_HEADER_V4).contains(&head_size) {
        return Err(err(format!(
            "RAR4 block at {offset} declares a {head_size}-byte header"
        )));
    }
    if head_size > raw.len() as u64 {
        raw = win.read(offset, head_size)?;
        if (raw.len() as u64) < head_size {
            return Err(err(format!(
                "RAR4 header at {offset} runs past the end of the archive"
            )));
        }
    }
    let body = raw[..head_size as usize].to_vec();
    let mut add_size = 0;
    if flags & 0x8000 != 0 {
        if head_size < 11 {
            return Err(err(format!(
                "RAR4 block at {offset} promises a data area but has no room for it"
            )));
        }
        add_size = le32(&body, 7)?;
    }
    Ok(Some(Block4 {
        offset,
        htype,
        flags,
        head_size,
        add_size,
        body,
    }))
}

const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// A RAR4 name with no unicode flag. Linux `rar` writes UTF-8 here; DOS wrote OEM.
fn decode_oem(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let high: Vec<char> = CP437_HIGH.chars().collect();
            raw.iter()
                .map(|&b| {
                    if b < 0x80 {
                        b as char
                    } else {
                        high[(b - 0x80) as usize]
                    }
                })
                .collect()
        }
    }
}

/// Decode a RAR4 FILE_NAME field.
///
/// With LHD_UNICODE the field is `ascii_name \0 encoded`, where `encoded` is RAR's own
/// scheme: a shared high byte, then two-bit opcodes packed four to a byte. Opcode 3
/// back-references the *whole* raw field from index zero. A malformed name must never
/// abort a listing, so anything unexpected degrades to the ASCII half.
fn decode_name4(raw: &[u8], unicode: bool) -> String {
    if !unicode {
        return decode_oem(raw);
    }
    let Some(split) = raw.iter().position(|&b| b == 0) else {
        return String::from_utf8_lossy(raw).into_owned();
    };
    let encoded = &raw[split + 1..];
    if encoded.is_empty() {
        return decode_oem(&raw[..split]);
    }
    let decoded = (|| -> Option<String> {
        let high = (encoded[0] as u32) << 8;
        let mut out: Vec<u32> = Vec::new();
        let (mut pos, mut bits, mut flags) = (1usize, 0u32, 0u32);
        while pos < encoded.len() && out.len() < MAX_NAME {
            if bits == 0 {
                flags = encoded[pos] as u32;
                pos += 1;
                bits = 8;
                if pos >= encoded.len() {
                    break;
                }
            }
            bits -= 2;
            match (flags >> bits) & 3 {
                0 => {
                    out.push(*encoded.get(pos)? as u32);
                    pos += 1;
                }
                1 => {
                    out.push(*encoded.get(pos)? as u32 + high);
                    pos += 1;
                }
                2 => {
                    out.push(*encoded.get(pos)? as u32 | ((*encoded.get(pos + 1)? as u32) << 8));
                    pos += 2;
                }
                _ => {
                    let length = *encoded.get(pos)? as u32;
                    pos += 1;
                    if length & 0x80 != 0 {
                        let correction = *encoded.get(pos)? as u32;
                        pos += 1;
                        for _ in 0..(length & 0x7f) + 2 {
                            if out.len() >= raw.len() {
                                break;
                            }
                            out.push(((raw[out.len()] as u32 + correction) & 0xff) + high);
                        }
                    } else {
                        for _ in 0..length + 2 {
                            if out.len() >= raw.len() {
                                break;
                            }
                            out.push(raw[out.len()] as u32);
                        }
                    }
                }
            }
        }
        Some(
            out.into_iter()
                .filter(|&c| c < 0x110000)
                .map(|c| char::from_u32(c).unwrap_or('\u{fffd}'))
                .collect(),
        )
    })();
    decoded.unwrap_or_else(|| decode_oem(&raw[..split]))
}

/// MS-DOS packed datetime, read as UTC — the convention the zip reader uses too.
fn dos_to_unix(value: u64) -> Option<f64> {
    if value == 0 {
        return None;
    }
    timegm(
        ((value >> 25) & 0x7f) as i64 + 1980,
        ((value >> 21) & 0x0f) as u32,
        ((value >> 16) & 0x1f) as i64,
        ((value >> 11) & 0x1f) as i64,
        ((value >> 5) & 0x3f) as i64,
        ((value & 0x1f) * 2) as i64,
    )
    .map(|t| t as f64)
}

/// RAR4 stores Windows paths with backslashes; the rest of rvtree speaks slashes.
fn normalise(name: &str) -> String {
    name.replace('\\', "/").trim_start_matches('/').to_string()
}

fn entry4(win: &mut Window, blk: &Block4, links: bool) -> Result<Entry> {
    let body = &blk.body;
    if blk.head_size < if blk.flags & 0x0100 != 0 { 40 } else { 32 } {
        return Err(err(format!(
            "RAR4 file header at {} is too short to hold its fields",
            blk.offset
        )));
    }
    let mut pack = le32(body, 7)?;
    let mut unp = le32(body, 11)?;
    let host_os = body[15];
    let crc = le32(body, 16)? as u32;
    let ftime = le32(body, 20)?;
    let method = body[25] as u64;
    let name_size = le16(body, 26)? as usize;
    let attr = le32(body, 28)?;
    let mut pos = 32usize;
    if blk.flags & 0x0100 != 0 {
        // LHD_LARGE: the sizes carry a second 32 bits.
        pack |= le32(body, pos)? << 32;
        unp |= le32(body, pos + 4)? << 32;
        pos += 8;
    }
    if name_size > MAX_NAME || (pos + name_size) as u64 > blk.head_size {
        return Err(err(format!(
            "RAR4 file header at {} declares a {name_size}-byte name",
            blk.offset
        )));
    }
    let name = decode_name4(&body[pos..pos + name_size], blk.flags & 0x0200 != 0);

    let unix = host_os == 3;
    let kind = if unix && (attr & 0xF000) == 0xA000 {
        Kind::Symlink
    } else if unix && (attr & 0xF000) == 0x4000 {
        Kind::Dir
    } else if (blk.flags & 0x00E0) == 0x00E0 {
        // The window-size bits all set is RAR4's directory marker. Attributes go first
        // because those same bits also mean "4 MiB dictionary".
        Kind::Dir
    } else if !unix && attr & 0x10 != 0 {
        Kind::Dir
    } else {
        Kind::File
    };

    let mut linkname = String::new();
    if kind == Kind::Symlink && links && method == 0x30 && pack > 0 && pack <= MAX_INLINE_LINK {
        // RAR4 keeps a link target in the member's data. This is the one place the walk
        // touches data, and it is bounded for that reason.
        linkname = String::from_utf8_lossy(&win.read(blk.data_offset(), pack)?).into_owned();
    }

    Ok(Entry {
        path: normalise(&name),
        size: unp,
        csize: Some(pack),
        mtime: dos_to_unix(ftime),
        mode: unix.then_some(attr & 0xFFFF),
        kind,
        linkname,
        locator: Locator::Rar(RarLocator {
            offset: blk.data_offset(),
            csize: pack,
            size: unp,
            method: method.saturating_sub(0x30),
            solid: blk.flags & 0x0010 != 0,
            split: blk.flags & 0x0003 != 0,
            crypt: blk.flags & 0x0004 != 0,
            crc: Some(crc),
            hdr: (blk.offset, blk.head_size),
        }),
    })
}

struct Block5 {
    offset: u64,
    hdr_size: u64,
    data_size: u64,
    htype: u64,
    flags: u64,
    extra_size: u64,
    body: Vec<u8>,
    pos: usize,
}

impl Block5 {
    fn data_offset(&self) -> u64 {
        self.offset.saturating_add(self.hdr_size)
    }
    fn next(&self) -> u64 {
        self.data_offset().saturating_add(self.data_size)
    }
}

fn read_block5(win: &mut Window, offset: u64) -> Result<Option<Block5>> {
    let mut raw = win.read(offset, WINDOW)?;
    if raw.len() < 6 {
        return Ok(None);
    }
    let (size, start) = vint(&raw, 4)?;
    if !(2..=MAX_HEADER_V5).contains(&size) {
        return Err(err(format!(
            "RAR5 block at {offset} declares a {size}-byte header"
        )));
    }
    let end = start as u64 + size;
    if end > raw.len() as u64 {
        raw = win.read(offset, end)?;
        if (raw.len() as u64) < end {
            return Err(err(format!(
                "RAR5 header at {offset} runs past the end of the archive"
            )));
        }
    }
    let body = raw[start..end as usize].to_vec();
    let (htype, pos) = vint(&body, 0)?;
    let (flags, mut pos) = vint(&body, pos)?;
    let (mut extra_size, mut data_size) = (0, 0);
    if flags & 0x0001 != 0 {
        (extra_size, pos) = vint(&body, pos)?;
    }
    if flags & 0x0002 != 0 {
        (data_size, pos) = vint(&body, pos)?;
    }
    if extra_size > size {
        return Err(err(format!(
            "RAR5 block at {offset} has an extra area larger than its header"
        )));
    }
    Ok(Some(Block5 {
        offset,
        hdr_size: end,
        data_size,
        htype,
        flags,
        extra_size,
        body,
        pos,
    }))
}

/// Scan a RAR5 extra area for the records that change how a member is presented:
/// the redirection kind, its target, and whether the member is encrypted.
fn read_extra5(extra: &[u8]) -> (u64, String, bool) {
    let (mut redir_kind, mut target, mut encrypted) = (0u64, String::new(), false);
    let mut pos = 0;
    while pos < extra.len() {
        let Ok((size, start)) = vint(extra, pos) else {
            break;
        };
        let size = size as usize;
        if size == 0 || size > extra.len() - start {
            break;
        }
        let record = &extra[start..start + size];
        pos = start + size;
        let parsed = (|| -> Result<()> {
            let (rtype, at) = vint(record, 0)?;
            if rtype == 0x01 {
                encrypted = true;
            } else if rtype == 0x05 {
                let (kind, at) = vint(record, at)?;
                let (_flags, at) = vint(record, at)?;
                let (length, at) = vint(record, at)?;
                redir_kind = kind;
                let end = at.saturating_add(length as usize).min(record.len());
                target = String::from_utf8_lossy(&record[at.min(end)..end]).into_owned();
            }
            Ok(())
        })();
        if parsed.is_err() {
            break;
        }
    }
    (redir_kind, target, encrypted)
}

fn entry5(blk: &Block5) -> Result<Entry> {
    let body = &blk.body;
    let (file_flags, pos) = vint(body, blk.pos)?;
    let (unp_size, pos) = vint(body, pos)?;
    let (attrs, mut pos) = vint(body, pos)?;
    let mut mtime = None;
    if file_flags & 0x0002 != 0 {
        mtime = Some(le32(body, pos)? as f64);
        pos += 4;
    }
    let mut crc = None;
    if file_flags & 0x0004 != 0 {
        crc = Some(le32(body, pos)? as u32);
        pos += 4;
    }
    let (comp_info, pos) = vint(body, pos)?;
    let (host_os, pos) = vint(body, pos)?;
    let (name_size, pos) = vint(body, pos)?;
    let name_size = name_size as usize;
    if name_size > MAX_NAME || pos + name_size > body.len() {
        return Err(err(format!(
            "RAR5 file header at {} declares a {name_size}-byte name",
            blk.offset
        )));
    }
    let name = String::from_utf8_lossy(&body[pos..pos + name_size]).into_owned();

    let (mut redir_kind, mut target, mut encrypted) = (0, String::new(), false);
    if blk.extra_size > 0 {
        let from = body.len().saturating_sub(blk.extra_size as usize);
        (redir_kind, target, encrypted) = read_extra5(&body[from..]);
    }
    let unix = host_os == 1;
    let kind = match redir_kind {
        1..=3 => Kind::Symlink,
        4 => Kind::Hardlink,
        5 => Kind::Other,
        _ if file_flags & 0x0001 != 0 => Kind::Dir,
        _ if !unix && attrs & 0x10 != 0 => Kind::Dir,
        _ => Kind::File,
    };
    Ok(Entry {
        path: normalise(&name),
        // The size field is present but meaningless when the encoder did not know it.
        size: if file_flags & 0x0008 != 0 {
            0
        } else {
            unp_size
        },
        csize: Some(blk.data_size),
        mtime,
        mode: unix.then_some(attrs & 0xFFFF),
        kind,
        linkname: target,
        locator: Locator::Rar(RarLocator {
            offset: blk.data_offset(),
            csize: blk.data_size,
            size: unp_size,
            method: (comp_info >> 7) & 7,
            solid: comp_info & 0x40 != 0,
            split: blk.flags & 0x0018 != 0,
            crypt: encrypted,
            crc,
            hdr: (blk.offset, blk.hdr_size),
        }),
    })
}

/// Read the signature and main header. Both listing and extraction need them.
pub fn read_info(fp: &Arc<dyn ReadAt>) -> Result<RarInfo> {
    let info = read_info_inner(fp)?;
    info!(
        "RAR {}, solid {}, volume {}{}",
        if info.version == 5 { "5.0" } else { "4.x" },
        if info.solid { "yes" } else { "no" },
        if info.volume { "yes" } else { "no" },
        if info.base_offset > 0 {
            format!(", sfx stub {}", hb(info.base_offset))
        } else {
            String::new()
        }
    );
    Ok(info)
}

fn read_info_inner(fp: &Arc<dyn ReadAt>) -> Result<RarInfo> {
    let (base, version) = find_signature(fp.as_ref())?;
    let mut win = Window::new(fp.clone());
    let sig_len = if version == 5 {
        SIGNATURE_V5.len()
    } else {
        SIGNATURE_V4.len()
    } as u64;
    let offset = base + sig_len;
    if version == 5 {
        let Some(blk) = read_block5(&mut win, offset)? else {
            return Err(err(
                "this RAR5 archive ends immediately after its signature",
            ));
        };
        if blk.htype == BLOCK_CRYPT_V5 {
            return Err(Error::Encrypted(
                "this archive's headers are encrypted (rar -hp), so not even the file names can be \
                 read without the password"
                    .into(),
            ));
        }
        if blk.htype != BLOCK_MAIN_V5 {
            return Err(err(format!(
                "expected a RAR5 main header, found block type {}",
                blk.htype
            )));
        }
        let (flags, pos) = vint(&blk.body, blk.pos)?;
        let number = if flags & 0x0002 != 0 {
            Some(vint(&blk.body, pos)?.0)
        } else {
            None
        };
        return Ok(RarInfo {
            version: 5,
            base_offset: base,
            body_offset: blk.next(),
            main_offset: blk.offset,
            main_size: blk.hdr_size,
            volume: flags & 0x0001 != 0,
            solid: flags & 0x0004 != 0,
            recovery: flags & 0x0008 != 0,
            volume_number: number,
        });
    }
    let blk = match read_block4(&mut win, offset)? {
        Some(b) if b.htype == BLOCK_MAIN_V4 => b,
        _ => return Err(err("expected a RAR4 main header after the signature")),
    };
    if blk.flags & 0x0080 != 0 {
        return Err(Error::Encrypted(
            "this archive's headers are encrypted (rar -hp), so not even the file names can be \
             read without the password"
                .into(),
        ));
    }
    Ok(RarInfo {
        version: 4,
        base_offset: base,
        body_offset: blk.next(),
        main_offset: blk.offset,
        main_size: blk.head_size,
        volume: blk.flags & 0x0001 != 0,
        solid: blk.flags & 0x0008 != 0,
        recovery: blk.flags & 0x0040 != 0,
        volume_number: None,
    })
}

/// A lazy walk along the header chain, optionally bounded to one stretch of it.
///
/// Member data is never read, so the cost is set by how many headers there are rather
/// than by how big the archive is.
pub struct RarWalk {
    win: Window,
    info: RarInfo,
    offset: u64,
    limit: Option<u64>,
    links: bool,
    stop: Option<u64>,
    publish: bool,
    yielded: u64,
    blocks: u64,
    pending_next: Option<u64>,
    /// Where the walk stopped, for the arrival check of a segmented walk.
    pub cursor: u64,
    done: bool,
}

impl RarWalk {
    pub fn new(fp: Arc<dyn ReadAt>, info: RarInfo, limit: Option<u64>) -> RarWalk {
        RarWalk::bounded(fp, info, limit, true, None, None, true)
    }

    fn bounded(
        fp: Arc<dyn ReadAt>,
        info: RarInfo,
        limit: Option<u64>,
        links: bool,
        start: Option<u64>,
        stop: Option<u64>,
        publish: bool,
    ) -> RarWalk {
        let offset = start.unwrap_or(info.body_offset);
        RarWalk {
            win: Window::new(fp),
            info,
            offset,
            limit: limit.filter(|l| *l > 0),
            links,
            stop,
            publish,
            yielded: 0,
            blocks: 0,
            pending_next: None,
            cursor: offset,
            done: false,
        }
    }

    fn advance(&mut self, nxt: u64) -> Result<()> {
        let total = self.win.total;
        if nxt <= self.offset || (total > 0 && nxt > total) {
            return Err(err(format!(
                "corrupt RAR header chain: the block at {} points to {nxt}",
                self.offset
            )));
        }
        self.offset = nxt;
        // The walker reads through its own window, so its position is not observable
        // from outside; publish it. The check above keeps it monotonic.
        if self.publish {
            progress::get().position(self.offset, total);
        }
        Ok(())
    }

    fn step(&mut self) -> Result<Option<Entry>> {
        loop {
            if let Some(nxt) = self.pending_next.take() {
                if self.limit.is_some_and(|l| self.yielded >= l) {
                    return Ok(None);
                }
                self.advance(nxt)?;
            }
            if self.blocks >= MAX_BLOCKS {
                return Err(err(format!(
                    "gave up after {MAX_BLOCKS} RAR blocks; the header chain does not end"
                )));
            }
            self.blocks += 1;
            self.cursor = self.offset;
            let total = self.win.total;
            if total > 0 && self.offset >= total {
                return Ok(None);
            }
            if self.stop.is_some_and(|s| self.offset >= s) {
                return Ok(None);
            }
            let (entry, nxt) = if self.info.version == 5 {
                let Some(blk) = read_block5(&mut self.win, self.offset)? else {
                    return Ok(None);
                };
                if blk.htype == BLOCK_CRYPT_V5 {
                    return Err(Error::Encrypted(
                        "this archive's headers are encrypted from here on".into(),
                    ));
                }
                if blk.htype == BLOCK_END_V5 {
                    return Ok(None);
                }
                // Type 3 is a service record: it shares the file header's layout, so
                // yielding it would invent members the archive does not contain.
                let entry = if blk.htype == BLOCK_FILE_V5 {
                    Some(entry5(&blk)?)
                } else {
                    None
                };
                (entry, blk.next())
            } else {
                let blk = match read_block4(&mut self.win, self.offset)? {
                    Some(b) if b.htype != BLOCK_END_V4 => b,
                    _ => return Ok(None),
                };
                if !(0x72..=0x7B).contains(&blk.htype) {
                    return Ok(None); // unknown block type: stop cleanly
                }
                let links = self.links;
                let entry = if blk.htype == BLOCK_FILE_V4 {
                    Some(entry4(&mut self.win, &blk, links)?)
                } else {
                    None
                };
                (entry, blk.next())
            };
            self.pending_next = Some(nxt);
            if let Some(e) = entry {
                self.yielded += 1;
                return Ok(Some(e));
            }
        }
    }
}

impl Iterator for RarWalk {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(e)) => Some(Ok(e)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// One bounded stretch of the chain, plus the offset the walk stopped at.
fn walk_segment(
    fp: &Arc<dyn ReadAt>,
    info: &RarInfo,
    start: u64,
    stop: Option<u64>,
) -> Result<(Vec<Entry>, u64)> {
    let mut walk = RarWalk::bounded(
        fp.clone(),
        info.clone(),
        None,
        true,
        Some(start),
        stop,
        false,
    );
    let entries = gather(&fp.budget(), walk.by_ref())?;
    Ok((entries, walk.cursor))
}

/// A walk from a *guessed* boundary, where failing to parse is an answer: the stretch is
/// about to be re-walked from a known-good offset, so nothing raised here propagates.
fn speculative_segment(
    fp: &Arc<dyn ReadAt>,
    info: &RarInfo,
    start: u64,
    stop: Option<u64>,
) -> (Vec<Entry>, Option<u64>) {
    match walk_segment(fp, info, start, stop) {
        Ok((entries, at)) => (entries, Some(at)),
        Err(e) => {
            debug!("segment at {start} did not parse ({e}); it will be re-walked");
            (Vec::new(), None)
        }
    }
}

/// Walk the header chain with several walkers at once.
///
/// Correctness is anchored rather than assumed. Walker 0 starts where the main header
/// says the chain starts, so it is right by construction. Every later walker is trusted
/// only once the walker before it has *arrived* at the offset it started from; a
/// boundary inside a member's data is detected exactly there, and that stretch is
/// re-walked serially. A wrong guess costs time, never entries.
pub fn walk_parallel(
    fp: Arc<dyn ReadAt>,
    info: RarInfo,
    limit: Option<u64>,
    segments: usize,
) -> Result<Box<dyn Iterator<Item = Result<Entry>> + Send>> {
    let size = fp.size();
    if segments < 2 || size < segment::MIN_SEGMENTED_SIZE {
        return Ok(Box::new(RarWalk::new(fp, info, limit)));
    }
    let kind = if info.version == 5 {
        segment::Kind::Rar5
    } else {
        segment::Kind::Rar4
    };
    let starts = segment::locate(fp.as_ref(), kind, info.body_offset, size, segments)?;
    if starts.len() < 2 {
        debug!("no usable segment boundaries; walking serially");
        return Ok(Box::new(RarWalk::new(fp, info, limit)));
    }
    let bounds: Vec<(u64, Option<u64>)> = (0..starts.len())
        .map(|i| (starts[i], starts.get(i + 1).copied()))
        .collect();
    let mut receivers = VecDeque::new();
    for (i, &(start, stop)) in bounds.iter().enumerate() {
        let (tx, rx) = mpsc::channel();
        let (fp, info) = (fp.clone(), info.clone());
        std::thread::Builder::new()
            .name("rv-walk".into())
            .spawn(move || {
                let r = if i == 0 {
                    walk_segment(&fp, &info, start, stop).map(|(e, at)| (e, Some(at)))
                } else {
                    Ok(speculative_segment(&fp, &info, start, stop))
                };
                let _ = tx.send(r);
            })
            .map_err(Error::Io)?;
        receivers.push_back(rx);
    }
    Ok(Box::new(Segmented {
        fp,
        info,
        starts,
        bounds,
        receivers,
        index: 0,
        frontier: 0,
        buffer: VecDeque::new(),
        yielded: 0,
        limit: limit.filter(|l| *l > 0),
        done: false,
        size,
    }))
}

/// One segment's entries, and where its walk stopped (`None`: at the end of the archive).
type SegmentResult = (Vec<Entry>, Option<u64>);

struct Segmented {
    fp: Arc<dyn ReadAt>,
    info: RarInfo,
    starts: Vec<u64>,
    bounds: Vec<(u64, Option<u64>)>,
    receivers: VecDeque<mpsc::Receiver<Result<SegmentResult>>>,
    index: usize,
    frontier: u64,
    buffer: VecDeque<Entry>,
    yielded: u64,
    limit: Option<u64>,
    done: bool,
    size: u64,
}

impl Segmented {
    fn next_segment(&mut self) -> Result<bool> {
        let Some(rx) = self.receivers.pop_front() else {
            return Ok(false);
        };
        let i = self.index;
        self.index += 1;
        let (mut entries, mut exit_at) = rx
            .recv()
            .map_err(|_| err("a segment walker exited without reporting"))??;
        if i == 0 {
            self.frontier = self.starts[0];
        } else {
            if self.frontier < self.starts[i] {
                // The chain ended before this segment: an end block, or a block type the
                // walker stopped cleanly on. Nothing past here is part of the archive.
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
                let (e, at) = walk_segment(&self.fp, &self.info, self.frontier, self.bounds[i].1)?;
                entries = e;
                exit_at = Some(at);
            }
        }
        self.frontier = exit_at.unwrap_or(self.frontier);
        progress::get().position(self.frontier, self.size);
        self.buffer.extend(entries);
        Ok(true)
    }
}

impl Iterator for Segmented {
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
                Ok(true) => continue,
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

/// The named member, plus the solid run whose dictionary it depends on: back to the last
/// member that started a fresh dictionary.
pub fn find_member(
    fp: &Arc<dyn ReadAt>,
    path: &str,
    info: &RarInfo,
) -> Result<(Option<Entry>, Vec<Entry>)> {
    let mut run: Vec<Entry> = Vec::new();
    for entry in RarWalk::new(fp.clone(), info.clone(), None) {
        let entry = entry?;
        if entry.kind == Kind::Dir {
            if entry.path == path {
                return Ok((Some(entry.clone()), vec![entry]));
            }
            continue;
        }
        let solid = matches!(&entry.locator, Locator::Rar(l) if l.solid);
        if !solid {
            run.clear();
        }
        run.push(entry.clone());
        if entry.path == path {
            return Ok((Some(entry), run));
        }
    }
    Ok((None, Vec::new()))
}

/// The helpers that can decompress a RAR, in preference order.
const HELPERS: [&[&str]; 2] = [
    &["unrar", "x", "-inul", "-p-", "-y"],
    &["7z", "x", "-bso0", "-bsp0", "-bse0", "-y"],
];

pub fn helper_argv() -> Option<&'static [&'static str]> {
    HELPERS.iter().copied().find(|h| which(h[0]).is_some())
}

/// A remote archive is untrusted input and the helper writes real paths.
fn check_member_path(name: &str) -> Result<()> {
    let parts: Vec<&str> = name.split(['/', '\\']).collect();
    let drive = name.len() > 1 && name.as_bytes()[1] == b':';
    if name.starts_with('/') || parts.contains(&"..") || drive {
        return Err(err(format!(
            "refusing to extract {}: the path escapes the archive",
            py_repr(name)
        )));
    }
    Ok(())
}

fn block4_bytes(htype: u8, flags: u16, tail: &[u8]) -> Vec<u8> {
    let mut body = vec![htype];
    body.extend(flags.to_le_bytes());
    body.extend(((7 + tail.len()) as u16).to_le_bytes());
    body.extend_from_slice(tail);
    let mut out = ((crc32fast::hash(&body) & 0xffff) as u16)
        .to_le_bytes()
        .to_vec();
    out.extend(body);
    out
}

fn block5_bytes(htype: u64, flags: u64, fields: &[u8]) -> Vec<u8> {
    let mut head = vint_bytes(htype);
    head.extend(vint_bytes(flags));
    head.extend_from_slice(fields);
    let size = vint_bytes(head.len() as u64);
    let mut crc_input = size.clone();
    crc_input.extend(&head);
    let mut out = crc32fast::hash(&crc_input).to_le_bytes().to_vec();
    out.extend(size);
    out.extend(head);
    out
}

/// What of a solid run may be shown to an external program.
///
/// The helper creates whatever the headers describe. A link followed by a file written
/// through it is how an archive escapes the directory it is unpacked in (CVE-2022-30333 in
/// unrar itself), and whether that works should not depend on which unrar is installed. A
/// link that carries no data contributes nothing to the dictionary and is left out; one that
/// does cannot be left out, so the run is refused.
fn helper_run(run: &[Entry]) -> Result<Vec<&Entry>> {
    let mut keep = Vec::new();
    for entry in run {
        if entry.kind == Kind::File {
            check_member_path(&entry.path)?;
            keep.push(entry);
        } else if matches!(&entry.locator, Locator::Rar(l) if l.csize > 0) {
            return Err(err(format!(
                "refusing to unpack this member: it can only be reached through {}, which is a \
                 {} and not a regular file",
                py_repr(&entry.path),
                entry.kind.as_str()
            )));
        }
    }
    Ok(keep)
}

/// A small archive holding just `run`, for handing to an external helper.
///
/// Every file header is copied byte for byte, so nothing has to be re-CRCed. Only the
/// main and end headers are synthesized, so that the volume and solid flags can be
/// cleared: copying a volume's main header would send the helper looking for the next
/// volume, which is a different URL that is deliberately not guessed.
fn synthesize(fp: &dyn ReadAt, info: &RarInfo, run: &[&Entry], sink: Sink) -> Result<()> {
    if info.version == 5 {
        sink(SIGNATURE_V5)?;
        sink(&block5_bytes(BLOCK_MAIN_V5, 0, &vint_bytes(0)))?;
    } else {
        sink(SIGNATURE_V4)?;
        sink(&block4_bytes(BLOCK_MAIN_V4, 0, &[0; 6]))?;
    }
    for entry in run {
        let Locator::Rar(loc) = &entry.locator else {
            continue;
        };
        let (offset, length) = loc.hdr;
        // The header is immediately followed by its data, so this is one range request for
        // all but the largest members.
        data(fp, offset, length.saturating_add(loc.csize), sink)?;
    }
    if info.version == 5 {
        sink(&block5_bytes(BLOCK_END_V5, 0x0004, &vint_bytes(0)))
    } else {
        sink(&block4_bytes(BLOCK_END_V4, 0, &[]))
    }
}

/// Bytes of the archive as they are, a bounded piece at a time.
fn data(fp: &dyn ReadAt, offset: u64, length: u64, sink: Sink) -> Result<()> {
    let mut pieces = Pieces::new(|at, n| fp.pread(at, n), offset, length, bounded::PIECE);
    bounded::copy(&mut pieces, length, "this member", sink)
}

/// `argv` with a limit on the size of any one file it may write.
///
/// Through the shell's `ulimit`: the unit is 512 bytes in some shells and 1024 in others, so
/// the limit is somewhere between the declared size and twice that.
fn bounded_command(program: &str, largest: u64) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", r#"ulimit -f "$1"; shift; exec "$@""#, "sh"])
        .arg((largest / 512).saturating_add(2048).to_string())
        .arg(program);
    cmd
}

/// Decompress one member by handing a synthetic archive to `unrar` or `7z`.
///
/// The whole synthetic archive is extracted rather than naming the member on the command
/// line. The result is then checked against the size and CRC the real header promised, so a
/// helper that writes anything unexpected fails loudly instead of handing back quietly wrong
/// bytes. It is given a time limit, a limit on the files it writes, and nowhere to write but
/// a private temporary directory.
fn run_helper(
    helper: &[&str],
    base_seconds: u64,
    archive: &mut dyn FnMut(Sink) -> Result<()>,
    run: &[&Entry],
    entry: &Entry,
    budget: &Budget,
    sink: Sink,
) -> Result<()> {
    let total = run.iter().fold(0u64, |a, e| a.saturating_add(e.size));
    budget.output(
        total,
        &format!("{} with the members it depends on", py_repr(&entry.path)),
    )?;
    // A size of zero can mean that the archiver did not know it.
    let largest = if run.iter().all(|e| e.size > 0) {
        run.iter().map(|e| e.size).max().unwrap_or(0)
    } else {
        budget.limits().max_output
    };

    let tmp = tempfile::Builder::new().prefix("rvtree-rar-").tempdir()?;
    let archive_path = tmp.path().join("member.rar");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir(&out_dir)?;
    let mut packed = 0u64;
    {
        let mut file = std::fs::File::create(&archive_path)?;
        archive(&mut |block| {
            packed += block.len() as u64;
            Ok(file.write_all(block)?)
        })?;
    }

    let mut cmd = bounded_command(helper[0], largest);
    cmd.args(&helper[1..]);
    if helper[0] == "unrar" {
        cmd.arg(&archive_path)
            .arg(format!("{}/", out_dir.display()));
    } else {
        cmd.arg(format!("-o{}", out_dir.display()))
            .arg(&archive_path);
    }
    let seconds = base_seconds.saturating_add(total.saturating_add(packed) / HELPER_RATE);
    let mut said = tempfile::tempfile_in(tmp.path())?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(said.try_clone()?)
        .spawn()?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > Duration::from_secs(seconds) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err(format!(
                "{} was still running after {seconds} seconds and was stopped",
                helper[0]
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let target = out_dir.join(&entry.path);
    if !is_regular_inside(&target, &out_dir) {
        let end = said.seek(SeekFrom::End(0))?;
        said.seek(SeekFrom::Start(end.saturating_sub(200)))?;
        let mut raw = Vec::new();
        said.read_to_end(&mut raw)?;
        let tail = String::from_utf8_lossy(&raw).trim().to_string();
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "on a signal".into());
        return Err(err(format!(
            "{} exited {code} without producing {}{}",
            helper[0],
            py_repr(&entry.path),
            if tail.is_empty() {
                String::new()
            } else {
                format!(": {tail}")
            }
        )));
    }
    let mut file = std::fs::File::open(&target)?;
    verified(entry, helper[0], sink, &mut |out| {
        let mut buf = vec![0u8; bounded::STEP];
        loop {
            match file.read(&mut buf)? {
                0 => return Ok(()),
                n => out(&buf[..n])?,
            }
        }
    })
}

/// A plain file, reached without leaving `dir` through any link on the way.
fn is_regular_inside(target: &Path, dir: &Path) -> bool {
    let regular = std::fs::symlink_metadata(target).is_ok_and(|m| m.is_file());
    regular
        && matches!((target.canonicalize(), dir.canonicalize()),
            (Ok(t), Ok(d)) if t != d && t.starts_with(&d))
}

/// Pass data through, and fail at the end if it is not what the header promised.
fn verified(
    entry: &Entry,
    source: &str,
    sink: Sink,
    produce: &mut dyn FnMut(Sink) -> Result<()>,
) -> Result<()> {
    let (mut length, mut crc) = (0u64, crc32fast::Hasher::new());
    produce(&mut |block| {
        length += block.len() as u64;
        crc.update(block);
        sink(block)
    })?;
    let Locator::Rar(loc) = &entry.locator else {
        return Ok(());
    };
    if loc.size > 0 && length != loc.size {
        return Err(err(format!(
            "{source} produced {length} bytes for {}, not the {} its header promises",
            py_repr(&entry.path),
            loc.size
        )));
    }
    if loc.crc.is_some_and(|want| want != crc.finalize()) {
        return Err(err(format!(
            "{source} produced {} with the wrong CRC32",
            py_repr(&entry.path)
        )));
    }
    Ok(())
}

/// One member's bytes, touching as little of the archive as possible.
pub fn read_member(
    fp: &dyn ReadAt,
    entry: &Entry,
    info: &RarInfo,
    run: &[Entry],
    sink: Sink,
) -> Result<()> {
    let Locator::Rar(loc) = &entry.locator else {
        return Err(Error::archive(format!(
            "{} has no RAR locator",
            py_repr(&entry.path)
        )));
    };
    if loc.split {
        return Err(err(format!(
            "{} is split across volumes: this file holds only part of it, and rvtree will not \
             guess the URLs of the others. Point it at each volume in turn.",
            py_repr(&entry.path)
        )));
    }
    if loc.crypt {
        return Err(Error::Encrypted(format!(
            "{} is encrypted and needs a password",
            py_repr(&entry.path)
        )));
    }
    if loc.method == 0 {
        return verified(entry, "the archive", sink, &mut |out| {
            data(fp, loc.offset, loc.csize, out)
        });
    }
    let run = helper_run(if run.is_empty() {
        std::slice::from_ref(entry)
    } else {
        run
    })?;
    let Some(helper) = helper_argv() else {
        return Err(err(format!(
            "{} is compressed, and decompressing RAR needs the unrar binary (or 7z built with its \
             RAR plugin) — there is no built-in RAR decoder. Listing, and extracting stored \
             members, work without it.",
            py_repr(&entry.path)
        )));
    };
    run_helper(
        helper,
        HELPER_SECONDS,
        &mut |out| synthesize(fp, info, &run, out),
        &run,
        entry,
        &fp.budget(),
        sink,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vints_round_trip() {
        for v in [0u64, 1, 127, 128, 300, 1 << 40] {
            let b = vint_bytes(v);
            assert_eq!(vint(&b, 0).unwrap(), (v, b.len()));
        }
        assert!(vint(&[0x80; 11], 0).is_err());
    }

    #[test]
    fn rar4_unicode_names() {
        // Plain ASCII half with no encoded part falls back to it.
        assert_eq!(decode_name4(b"abc\0", true), "abc");
        assert_eq!(decode_name4(b"plain", false), "plain");
        // High byte 0x04 (Cyrillic), opcode 1 twice: 0x10+0x400, 0x11+0x400.
        let raw = b"??\0\x04\x50\x10\x11";
        assert_eq!(decode_name4(raw, true), "\u{410}\u{411}");
    }

    #[test]
    fn dos_dates() {
        assert_eq!(dos_to_unix(0), None);
        // 1980-01-01 00:00:00 is day 1 of month 1.
        assert_eq!(dos_to_unix((1 << 21) | (1 << 16)), Some(315_532_800.0));
    }

    #[test]
    fn member_paths_are_checked() {
        assert!(check_member_path("a/b.txt").is_ok());
        assert!(check_member_path("../x").is_err());
        assert!(check_member_path("/etc/x").is_err());
        assert!(check_member_path("C:x").is_err());
    }

    fn member(path: &str, kind: Kind, csize: u64) -> Entry {
        let mut e = Entry::new(path, 1, kind);
        e.locator = Locator::Rar(RarLocator {
            offset: 0,
            csize,
            size: 1,
            method: 3,
            solid: false,
            split: false,
            crypt: false,
            crc: None,
            hdr: (0, 0),
        });
        e
    }

    #[test]
    fn neither_a_link_with_data_nor_an_escaping_path_reaches_the_helper() {
        let with_link = |csize| {
            [
                member("l", Kind::Symlink, csize),
                member("f", Kind::File, 1),
            ]
        };
        let e = helper_run(&with_link(9)).unwrap_err().to_string();
        assert!(e.contains("not a regular file"), "{e}");
        let kept = with_link(0);
        let kept = helper_run(&kept).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "f");
        for path in ["../x", "/etc/x", "a/../../x", "C:x", "..\\x"] {
            let e = helper_run(&[member(path, Kind::File, 1)]).unwrap_err();
            assert!(e.to_string().contains("escapes"), "{path}: {e}");
        }
    }

    /// Run `body` as the helper, inside the directory it is told to unpack into.
    fn with_helper(dir: &Path, body: &str, seconds: u64) -> Result<Vec<u8>> {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("helper");
        let find_out = r#"for a; do case "$a" in -o*) cd "${a#-o}";; esac; done"#;
        // Written under another name and moved, so that no fork elsewhere holds it open.
        let draft = dir.join("draft");
        std::fs::write(&draft, format!("#!/bin/sh\n{find_out}\n{body}\n")).unwrap();
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&draft, &script).unwrap();
        let entry = member("f", Kind::File, 1);
        let mut out = Vec::new();
        // Through sh, which avoids "text file busy" from tests running side by side.
        run_helper(
            &["/bin/sh", script.to_str().unwrap()],
            seconds,
            &mut |sink| sink(b"x"),
            &[&entry],
            &entry,
            &Budget::default(),
            &mut |b| {
                out.extend_from_slice(b);
                Ok(())
            },
        )?;
        Ok(out)
    }

    #[test]
    fn only_a_regular_file_of_the_right_size_is_taken_from_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(with_helper(dir.path(), "printf y > f", 30).unwrap(), b"y");
        for body in ["ln -s /etc/passwd f", "mkdir f", "exit 1", "printf no > f"] {
            assert!(with_helper(dir.path(), body, 30).is_err(), "{body}");
        }
        let e = with_helper(dir.path(), "echo it broke >&2; exit 7", 30).unwrap_err();
        assert!(
            e.to_string().contains("exited 7") && e.to_string().ends_with(": it broke"),
            "{e}"
        );
    }

    #[test]
    fn the_helper_is_stopped_when_it_takes_too_long() {
        let dir = tempfile::tempdir().unwrap();
        let began = Instant::now();
        let e = with_helper(dir.path(), "exec sleep 60", 1).unwrap_err();
        assert!(e.to_string().contains("still running"), "{e}");
        assert!(began.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn the_helper_cannot_fill_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let size = dir.path().join("size");
        let body = format!(
            "head -c 67108864 /dev/zero > f; wc -c < f > {}",
            size.display()
        );
        assert!(with_helper(dir.path(), &body, 30).is_err());
        let wrote: u64 = std::fs::read_to_string(&size)
            .map(|s| s.trim().parse().unwrap_or(0))
            .unwrap_or(0);
        assert!(wrote < 4 << 20, "{wrote}");
    }

    #[test]
    fn a_record_longer_than_the_extra_area_is_ignored() {
        // A size that wraps when added to a position, for the record and for the target.
        let huge = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        assert_eq!(read_extra5(&huge), (0, String::new(), false));
        let mut record = vec![0x05, 1, 0];
        record.extend(huge);
        record.extend(b"to");
        let mut extra = vec![record.len() as u8];
        extra.extend(record);
        assert_eq!(read_extra5(&extra), (1, "to".into(), false));
    }
}
