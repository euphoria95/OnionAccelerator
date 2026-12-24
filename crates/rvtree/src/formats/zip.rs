//! ZIP listing and extraction.
//!
//! The reference delegated to the stdlib's `zipfile`, which reads the End of Central
//! Directory record and then the Central Directory in one bulk read, so a remote archive
//! lists in three requests. This is that code path, kept to the same seek/read sequence
//! over a range-backed file, with the same handling of ZIP64, prepended (self-extracting)
//! data, and the Unicode Path extra field.

use super::bounded::{self, Pieces, Sink};
use crate::error::{Error, Result};
use crate::fileio::{pread_metadata, FileLike, ReadAt};
use crate::model::{Entry, Kind, Locator};
use crate::util::{py_repr, timegm};
use log::info;

const SIZE_END_CENT_DIR: u64 = 22;
const SIZE_END_CENT_DIR64: u64 = 56;
const SIZE_END_CENT_DIR64_LOCATOR: u64 = 20;
const SIZE_CENTRAL_DIR: usize = 46;
const SIZE_FILE_HEADER: u64 = 30;
const MAX_EXTRACT_VERSION: u8 = 63;

const S_IFLNK: u64 = 0xA000;
const S_IFMT: u64 = 0xF000;

fn bad(msg: impl Into<String>) -> Error {
    Error::Parser(msg.into())
}

fn le16(b: &[u8], at: usize) -> u64 {
    u16::from_le_bytes([b[at], b[at + 1]]) as u64
}

fn le32(b: &[u8], at: usize) -> u64 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as u64
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// One central directory record, as `zipfile.ZipInfo` holds it.
#[derive(Debug, Clone)]
pub struct ZipInfo {
    pub filename: String,
    pub create_system: u8,
    pub flag_bits: u64,
    pub compress_type: u64,
    pub date_time: (i64, u32, i64, i64, i64, i64),
    pub crc: u32,
    pub compress_size: u64,
    pub file_size: u64,
    pub external_attr: u64,
    pub header_offset: u64,
}

impl ZipInfo {
    pub fn is_dir(&self) -> bool {
        self.filename.ends_with('/')
    }

    pub fn to_entry(&self) -> Entry {
        let mut mode = None;
        let mut kind = Kind::File;
        if self.create_system == 3 {
            // Made on Unix: the high 16 bits hold st_mode.
            let m = self.external_attr >> 16;
            mode = Some(m);
            if m != 0 && (m & S_IFMT) == S_IFLNK {
                kind = Kind::Symlink;
            }
        }
        if self.is_dir() {
            kind = Kind::Dir;
        }
        let (y, mo, d, h, mi, s) = self.date_time;
        Entry {
            path: self.filename.clone(),
            size: self.file_size,
            csize: Some(self.compress_size),
            mtime: timegm(y, mo, d, h, mi, s).map(|t| t as f64),
            mode: mode.filter(|m| *m != 0),
            kind,
            linkname: String::new(),
            locator: Locator::Zip {
                name: self.filename.clone(),
                header_offset: self.header_offset,
            },
        }
    }
}

struct EndRec {
    size_cd: u64,
    offset_cd: u64,
    location: u64,
}

fn read_end64(fp: &mut dyn FileLike, offset: i64, mut end: EndRec) -> Result<EndRec> {
    let offset = offset - SIZE_END_CENT_DIR64_LOCATOR as i64;
    if offset < 0 {
        return Ok(end);
    }
    fp.seek(offset as u64);
    let data = fp.read(SIZE_END_CENT_DIR64_LOCATOR)?;
    if data.len() as u64 != SIZE_END_CENT_DIR64_LOCATOR {
        return Err(Error::Parser("Unknown I/O error".into()));
    }
    if &data[0..4] != b"PK\x06\x07" {
        return Ok(end);
    }
    let diskno = le32(&data, 4);
    let reloff = le64(&data, 8);
    let disks = le32(&data, 16);
    if diskno != 0 || disks > 1 {
        return Err(bad("zipfiles that span multiple disks are not supported"));
    }
    let offset = offset - SIZE_END_CENT_DIR64 as i64;
    // As the reference does it, in numbers that cannot wrap: every one of these is the
    // archive's own claim.
    let (at, rel) = (offset as i128, reloff as i128);
    if rel > at {
        return Err(bad("Corrupt zip64 end of central directory locator"));
    }
    fp.seek(reloff);
    let mut extrasz = at - rel;
    let mut data = fp.read(SIZE_END_CENT_DIR64)?;
    if data.len() as u64 != SIZE_END_CENT_DIR64 {
        return Err(Error::Parser("Unknown I/O error".into()));
    }
    if !data.starts_with(b"PK\x06\x06") && rel != at {
        // A locator but no record where it points: assume prepended data.
        fp.seek(offset as u64);
        extrasz = 0;
        data = fp.read(SIZE_END_CENT_DIR64)?;
        if data.len() as u64 != SIZE_END_CENT_DIR64 {
            return Err(Error::Parser("Unknown I/O error".into()));
        }
    }
    if !data.starts_with(b"PK\x06\x06") {
        return Err(bad("Zip64 end of central directory record not found"));
    }
    let sz = le64(&data, 4);
    let dirsize = le64(&data, 40);
    let diroffset = le64(&data, 48);
    if diroffset as i128 + dirsize as i128 != rel
        || sz as i128 + 12 != SIZE_END_CENT_DIR64 as i128 + extrasz
    {
        return Err(bad("Corrupt zip64 end of central directory record"));
    }
    end.size_cd = dirsize;
    end.offset_cd = diroffset;
    end.location = (at - extrasz) as u64;
    Ok(end)
}

fn end_rec(fp: &mut dyn FileLike) -> Result<Option<EndRec>> {
    let filesize = fp.size();
    fp.seek(filesize.saturating_sub(SIZE_END_CENT_DIR));
    let data = fp.read_all()?;
    if data.len() as u64 == SIZE_END_CENT_DIR
        && &data[0..4] == b"PK\x05\x06"
        && data[20..22] == [0, 0]
    {
        let end = EndRec {
            size_cd: le32(&data, 12),
            offset_cd: le32(&data, 16),
            location: filesize - SIZE_END_CENT_DIR,
        };
        return read_end64(fp, (filesize - SIZE_END_CENT_DIR) as i64, end).map(Some);
    }
    // Either not a ZIP, or one with an archive comment: search the last 64 KiB.
    let max_comment_start = filesize.saturating_sub((1 << 16) + SIZE_END_CENT_DIR);
    fp.seek(max_comment_start);
    let data = fp.read_all()?;
    let Some(start) = data.windows(4).rposition(|w| w == b"PK\x05\x06") else {
        return Ok(None);
    };
    let rec = &data[start..data.len().min(start + SIZE_END_CENT_DIR as usize)];
    if rec.len() as u64 != SIZE_END_CENT_DIR {
        return Ok(None);
    }
    let end = EndRec {
        size_cd: le32(rec, 12),
        offset_cd: le32(rec, 16),
        location: max_comment_start + start as u64,
    };
    read_end64(fp, (max_comment_start + start as u64) as i64, end).map(Some)
}

/// `zipfile.ZipFile(fp).infolist()`.
pub fn read_infolist(fp: &mut dyn FileLike) -> Result<Vec<ZipInfo>> {
    let end = end_rec(fp)?.ok_or_else(|| bad("File is not a zip file"))?;
    // "concat" is zero, unless the zip was appended to another file.
    let concat = end.location as i128 - end.size_cd as i128 - end.offset_cd as i128;
    let start_dir = end.offset_cd as i128 + concat;
    if start_dir < 0 {
        return Err(bad("Bad offset for central directory"));
    }
    fp.seek(start_dir as u64);
    let data = fp.read(end.size_cd)?;
    // Counted in the bytes, before each record becomes an object.
    let records = data.windows(4).filter(|w| w == b"PK\x01\x02").count();
    fp.budget().count(records as u64, "entries")?;
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut total = 0u64;
    while total < end.size_cd {
        let Some(cd) = data.get(pos..pos + SIZE_CENTRAL_DIR) else {
            return Err(bad("Truncated central directory"));
        };
        if &cd[0..4] != b"PK\x01\x02" {
            return Err(bad("Bad magic number for central directory"));
        }
        let name_len = le16(cd, 28) as usize;
        let extra_len = le16(cd, 30) as usize;
        let comment_len = le16(cd, 32) as usize;
        pos += SIZE_CENTRAL_DIR;
        // What is there, when a length points past the end, as a short read gives it.
        let part = |at: usize, len: usize| {
            &data[at.min(data.len())..at.saturating_add(len).min(data.len())]
        };
        let raw_name = part(pos, name_len);
        let flags = le16(cd, 8);
        let filename = if flags & 0x800 != 0 {
            String::from_utf8(raw_name.to_vec()).map_err(|_| bad("invalid utf-8 file name"))?
        } else {
            cp437(raw_name)
        };
        let filename = sanitize(&filename);
        pos += name_len;
        let extra = part(pos, extra_len).to_vec();
        pos += extra_len + comment_len;
        let extract_version = cd[6];
        if extract_version > MAX_EXTRACT_VERSION {
            return Err(bad(format!(
                "zip file version {:.1}",
                extract_version as f64 / 10.0
            )));
        }
        let t = le16(cd, 12);
        let d = le16(cd, 14);
        let mut info = ZipInfo {
            filename,
            create_system: cd[5],
            flag_bits: flags,
            compress_type: le16(cd, 10),
            date_time: (
                ((d >> 9) + 1980) as i64,
                ((d >> 5) & 0xF) as u32,
                (d & 0x1F) as i64,
                (t >> 11) as i64,
                ((t >> 5) & 0x3F) as i64,
                ((t & 0x1F) * 2) as i64,
            ),
            crc: le32(cd, 16) as u32,
            compress_size: le32(cd, 20),
            file_size: le32(cd, 24),
            external_attr: le32(cd, 38),
            header_offset: le32(cd, 42),
        };
        decode_extra(&mut info, &extra, crc32fast::hash(raw_name))?;
        info.header_offset =
            u64::try_from(info.header_offset as i128 + concat).unwrap_or(u64::MAX / 2);
        out.push(info);
        total += (SIZE_CENTRAL_DIR + name_len + extra_len + comment_len) as u64;
    }
    Ok(out)
}

fn decode_extra(info: &mut ZipInfo, mut extra: &[u8], name_crc: u32) -> Result<()> {
    while extra.len() >= 4 {
        let tp = le16(extra, 0);
        let ln = le16(extra, 2) as usize;
        if ln + 4 > extra.len() {
            return Err(bad(format!("Corrupt extra field {tp:04x} (size={ln})")));
        }
        let mut data = &extra[4..ln + 4];
        if tp == 0x0001 {
            let mut take = |field: &str| -> Result<u64> {
                if data.len() < 8 {
                    return Err(bad(format!(
                        "Corrupt zip64 extra field. {field} not found."
                    )));
                }
                let v = le64(data, 0);
                data = &data[8..];
                Ok(v)
            };
            if info.file_size == 0xFFFF_FFFF {
                info.file_size = take("File size")?;
            }
            if info.compress_size == 0xFFFF_FFFF {
                info.compress_size = take("Compress size")?;
            }
            if info.header_offset == 0xFFFF_FFFF {
                info.header_offset = take("Header offset")?;
            }
        } else if tp == 0x7075 && data.len() >= 5 {
            // Unicode Path Extra Field, trusted only when it names the same raw bytes.
            if data[0] == 1 && le32(data, 1) as u32 == name_crc {
                let name = std::str::from_utf8(&data[5..]).map_err(|_| {
                    bad("Corrupt unicode path extra field (0x7075): invalid utf-8 bytes")
                })?;
                if !name.is_empty() {
                    info.filename = sanitize(name);
                }
            }
        }
        extra = &extra[ln + 4..];
    }
    Ok(())
}

/// Terminate a name at its first NUL, as `zipfile._sanitize_filename` does.
fn sanitize(name: &str) -> String {
    name.split('\0').next().unwrap_or("").to_string()
}

const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

fn cp437(raw: &[u8]) -> String {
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

pub fn walk(fp: &mut dyn FileLike) -> Result<Vec<Entry>> {
    let infos = read_infolist(fp)?;
    info!("zip central directory: {} entries", infos.len());
    Ok(infos.iter().map(ZipInfo::to_entry).collect())
}

/// NameToInfo: a later duplicate replaces an earlier one.
pub fn find<'a>(infos: &'a [ZipInfo], name: &str) -> Result<&'a ZipInfo> {
    infos
        .iter()
        .rev()
        .find(|i| i.filename == name)
        .ok_or_else(|| Error::archive(format!("{} not found in archive", py_repr(name))))
}

/// One member's bytes, fetching only its own, checked against the CRC in the index.
pub fn read_member(fp: &dyn ReadAt, info: &ZipInfo, sink: Sink) -> Result<()> {
    let what = py_repr(&info.filename);
    if info.flag_bits & 0x1 != 0 {
        return Err(Error::Encrypted(format!(
            "{what} is encrypted and needs a password"
        )));
    }
    let head = pread_metadata(
        fp,
        info.header_offset,
        SIZE_FILE_HEADER,
        "a zip local header",
    )?;
    if head.len() as u64 != SIZE_FILE_HEADER || &head[..4] != b"PK\x03\x04" {
        return Err(Error::archive(format!(
            "{what} has no local header where the index says"
        )));
    }
    let start = info.header_offset + SIZE_FILE_HEADER + le16(&head, 26) + le16(&head, 28);
    let (packed, size) = (info.compress_size, info.file_size);
    let pieces = |skip: u64| {
        Pieces::new(
            |at, n| fp.pread(at, n),
            start + skip,
            packed - skip,
            bounded::PIECE,
        )
    };
    let mut crc = crc32fast::Hasher::new();
    let mut out = |block: &[u8]| {
        crc.update(block);
        sink(block)
    };
    match info.compress_type {
        0 => bounded::copy(&mut pieces(0), size, &what, &mut out)?,
        8 => bounded::decode(
            &mut flate2::bufread::DeflateDecoder::new(pieces(0)),
            size,
            &what,
            &mut out,
        )?,
        12 => bounded::decode(
            &mut bzip2::bufread::MultiBzDecoder::new(pieces(0)),
            size,
            &what,
            &mut out,
        )?,
        14 => {
            // Version (2), the size of the properties (2), the properties, raw LZMA1.
            let head = if packed >= 9 {
                pread_metadata(fp, start, 9, "an LZMA header")?
            } else {
                Vec::new()
            };
            let props = (head.len() == 9 && le16(&head, 2) == 5)
                .then(|| bounded::fit_lzma1(&head[4..9], size))
                .flatten()
                .ok_or_else(|| Error::archive(format!("{what} has a damaged LZMA header")))?;
            let mut filters = liblzma::stream::Filters::new();
            let stream = filters
                .lzma1_properties(&props)
                .and_then(|f| liblzma::stream::Stream::new_raw_decoder(f))
                .map_err(|_| Error::archive(format!("{what} has a damaged LZMA header")))?;
            bounded::decode(
                &mut liblzma::bufread::XzDecoder::new_stream(pieces(9), stream),
                size,
                &what,
                &mut out,
            )?
        }
        93 if size == 0 => {}
        93 => {
            let mut dec = ruzstd::StreamingDecoder::new(pieces(0))
                .map_err(|e| Error::archive(format!("{what} is damaged: {e}")))?;
            bounded::decode(&mut dec, size, &what, &mut out)?
        }
        method => {
            return Err(Error::archive(format!(
                "this member uses zip compression method {method}, which is not supported"
            )))
        }
    }
    if crc.finalize() != info.crc {
        return Err(Error::archive(format!("{what} is corrupt (CRC mismatch)")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fileio::MemFile;

    /// A stored-only zip with one member, built by hand.
    fn tiny_zip(name: &str, data: &[u8]) -> Vec<u8> {
        let crc = crc32fast::hash(data);
        let mut out = Vec::new();
        out.extend(b"PK\x03\x04\x14\x00\x00\x00\x00\x00\x00\x00\x21\x00");
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        let cd_start = out.len() as u32;
        out.extend(b"PK\x01\x02\x14\x03\x14\x00\x00\x00\x00\x00\x00\x00\x21\x00");
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend([0u8; 8]);
        out.extend((0o100644u32 << 16).to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(name.as_bytes());
        let cd_size = out.len() as u32 - cd_start;
        out.extend(b"PK\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00");
        out.extend(cd_size.to_le_bytes());
        out.extend(cd_start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    #[test]
    fn lists_and_reads() {
        let z = tiny_zip("dir/a.txt", b"hello");
        let mut f = MemFile::new(z);
        let entries = walk(&mut f).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "dir/a.txt");
        assert_eq!(entries[0].mode, Some(0o100644));
        // 1980-01-01 00:00:00, as DOS date 0x0021 / time 0 encodes it.
        assert_eq!(entries[0].mtime, Some(315_532_800.0));
        let infos = read_infolist(&mut f).unwrap();
        let mut out = Vec::new();
        read_member(&f, find(&infos, "dir/a.txt").unwrap(), &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(out, b"hello");
        assert!(matches!(find(&infos, "nope"), Err(Error::Archive(_))));
    }

    #[test]
    fn not_a_zip() {
        let mut f = MemFile::new(vec![0u8; 100]);
        assert!(matches!(walk(&mut f), Err(Error::Parser(m)) if m == "File is not a zip file"));
    }

    #[test]
    fn cp437_names() {
        assert_eq!(cp437(b"a\x81b"), "aüb");
    }

    #[test]
    fn an_extra_field_cut_off_by_the_end_of_the_directory_is_corrupt() {
        let mut z = tiny_zip("a", b"x");
        let cd = z.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        z[cd + 28..cd + 32].copy_from_slice(&[0, 0, 1, 1]); // no name; 257 bytes of extra
        z.splice(cd + 46..cd + 47, [0x50, 0x4b, 1, 2]);
        let end = z.windows(4).position(|w| w == b"PK\x05\x06").unwrap();
        z[end + 12] += 3;
        let e = walk(&mut MemFile::new(z)).unwrap_err().to_string();
        assert!(e.contains("Corrupt extra field 4b50"), "{e}");
    }
}
