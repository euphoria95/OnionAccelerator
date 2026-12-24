//! Finding header boundaries in an archive without walking to them.
//!
//! A RAR or tar header chain is serially *dependent*: entry `i+1`'s offset is only known
//! once entry `i` has been parsed. Over Tor that is the whole cost of a listing — a real
//! two-hour run spent 97.7% of its wall clock waiting on 7,540 round trips of 4 KiB.
//!
//! The chain cannot be pipelined, but it can be *entered in several places at once*,
//! because both formats make a header verifiable on its own: RAR5 by a CRC32 over the
//! header, RAR4 by a 16-bit CRC corroborated by its successor, tar by magic plus
//! checksum on a 512-byte boundary. None of it has to be right: every walker must
//! *arrive* at the offset the next one started from, and a wrong seam is re-walked.

use super::tar::{scan_headers, BLOCK};
use crate::error::Result;
use crate::fileio::ReadAt;
use log::{debug, info};

/// One probe per segment, sized against the header stride measured in a real capture
/// (mean 331 KiB, median 124 KiB, 88% under 512 KiB).
pub const PROBE: u64 = 512 * 1024;
const PROBE_RETRY: u64 = 4;
const MAX_PROBE: u64 = 2 * 1024 * 1024;

/// Below this the probes would cost more than the serial walk they save.
pub const MIN_SEGMENTED_SIZE: u64 = 8 * 1024 * 1024;

/// Largest header a *scan* will believe. Real headers are a few hundred bytes, and an
/// unbounded limit means CRCing tens of kilobytes at every plausible byte of a probe.
const MAX_SCAN_HEADER: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Rar5,
    Rar4,
    Tar,
}

/// A RAR5 vint, or `None` if these bytes are not one.
fn vint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let (mut value, mut shift) = (0u64, 0u32);
    for _ in 0..10 {
        let byte = *buf.get(pos)?;
        pos += 1;
        if shift < 64 {
            value |= ((byte & 0x7f) as u64) << shift;
        }
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
    }
    None
}

/// First offset in `blob` holding a CRC-valid RAR5 block, as an absolute offset.
pub fn find_rar5_boundary(blob: &[u8], base: u64) -> Option<u64> {
    let n = blob.len();
    for body_at in (0..n).filter(|&i| (1..=5).contains(&blob[i])) {
        for width in 1..=3usize {
            let Some(off) = body_at.checked_sub(4 + width) else {
                continue;
            };
            let Some((size, start)) = vint(blob, off + 4) else {
                continue;
            };
            // The vint must be exactly this wide, or the candidate belongs to another
            // alignment and is considered on its own iteration.
            let size = size as usize;
            if start != body_at || !(2..=MAX_SCAN_HEADER).contains(&size) || start + size > n {
                continue;
            }
            let stored = u32::from_le_bytes(blob[off..off + 4].try_into().unwrap());
            if stored == crc32fast::hash(&blob[off + 4..start + size]) {
                return Some(base + off as u64);
            }
        }
    }
    None
}

/// First offset holding a RAR4 block whose 16-bit CRC is corroborated by its successor.
pub fn find_rar4_boundary(blob: &[u8], base: u64) -> Option<u64> {
    (0..blob.len())
        .filter(|&i| (0x72..=0x7b).contains(&blob[i]) && i >= 2)
        .map(|i| i - 2)
        .find(|&off| verify_block4(blob, off, 1))
        .map(|off| base + off as u64)
}

fn verify_block4(blob: &[u8], off: usize, confirm: u32) -> bool {
    let n = blob.len();
    if off + 11 > n {
        return false;
    }
    let head_size = u16::from_le_bytes([blob[off + 5], blob[off + 6]]) as usize;
    if !(7..=MAX_SCAN_HEADER).contains(&head_size) || off + head_size > n {
        return false;
    }
    let stored = u16::from_le_bytes([blob[off], blob[off + 1]]) as u32;
    if stored != crc32fast::hash(&blob[off + 2..off + head_size]) & 0xffff {
        return false;
    }
    let htype = blob[off + 2];
    if !(0x72..=0x7b).contains(&htype) {
        return false;
    }
    if confirm == 0 || htype == 0x7b {
        return true; // the end block has no successor to corroborate it
    }
    let flags = u16::from_le_bytes([blob[off + 3], blob[off + 4]]);
    let add_size = if flags & 0x8000 != 0 {
        u32::from_le_bytes(blob[off + 7..off + 11].try_into().unwrap()) as usize
    } else {
        0
    };
    let nxt = off + head_size + add_size;
    if nxt <= off {
        return false;
    }
    if nxt + 11 > n {
        // The successor lies outside the probe; accept on the CRC alone and let the
        // arrival check be the backstop.
        return true;
    }
    verify_block4(blob, nxt, confirm - 1)
}

/// First 512-aligned tar header in `blob`, validated by magic and checksum. Alignment is
/// relative to the archive, not to the probe.
pub fn find_tar_boundary(blob: &[u8], base: u64) -> Option<u64> {
    let skip = ((BLOCK - base % BLOCK) % BLOCK) as usize;
    if skip >= blob.len() {
        return None;
    }
    scan_headers(&blob[skip..], base + skip as u64)
        .first()
        .map(|f| f.0)
}

fn find(kind: Kind, blob: &[u8], base: u64) -> Option<u64> {
    match kind {
        Kind::Rar5 => find_rar5_boundary(blob, base),
        Kind::Rar4 => find_rar4_boundary(blob, base),
        Kind::Tar => find_tar_boundary(blob, base),
    }
}

/// Where to look for the `k-1` boundaries after the archive's known first header.
///
/// Probes are *centred* on their split points: nothing says the boundary has to be
/// after the target, and evenly sized members put a header a few bytes on the wrong
/// side of every one of them.
pub fn plan_probes(first: u64, size: u64, k: usize, probe: u64) -> Vec<(u64, u64)> {
    if k < 2 || size <= first {
        return Vec::new();
    }
    let span = size - first;
    let step = span / k as u64;
    if step <= probe {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 1..k as u64 {
        let target = first + i * step;
        let lo = (first + 1).max(target.saturating_sub(probe / 2));
        let hi = (lo + probe).min(size) - 1;
        if hi > lo {
            out.push((lo, hi));
        }
    }
    out
}

/// Boundaries for `k` segments, as absolute offsets, starting with `first`. One batched
/// round trip finds them all; a segment whose probe found nothing folds into the one
/// before it.
pub fn locate(fp: &dyn ReadAt, kind: Kind, first: u64, size: u64, k: usize) -> Result<Vec<u64>> {
    let mut starts = vec![first];
    let windows = plan_probes(first, size, k, PROBE);
    if windows.is_empty() {
        return Ok(starts);
    }
    let blobs = fp.pread_many(&windows)?;
    let mut missed = Vec::new();
    for (i, (blob, (lo, _))) in blobs.iter().zip(&windows).enumerate() {
        match find(kind, blob, *lo) {
            None => missed.push(i),
            Some(at) if at > *starts.last().unwrap() => starts.push(at),
            Some(_) => {}
        }
    }
    if !missed.is_empty() && PROBE < MAX_PROBE {
        // A miss means the members here are further apart than the probe is wide. One
        // wider look, still in parallel, before giving up.
        let wider = (PROBE * PROBE_RETRY).min(MAX_PROBE);
        let wide = plan_probes(first, size, k, wider);
        let retry: Vec<(u64, u64)> = missed
            .iter()
            .filter_map(|&i| wide.get(i).copied())
            .collect();
        if !retry.is_empty() {
            debug!(
                "{} segment probe(s) found nothing; retrying at {} KiB",
                retry.len(),
                wider / 1024
            );
            for (blob, (lo, _)) in fp.pread_many(&retry)?.iter().zip(&retry) {
                if let Some(at) = find(kind, blob, *lo) {
                    if at > *starts.last().unwrap() {
                        starts.push(at);
                    }
                }
            }
            starts.sort_unstable();
        }
    }
    info!(
        "segmented walk: {} of {k} segment(s) found a verified header",
        starts.len()
    );
    Ok(starts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_are_centred() {
        assert!(plan_probes(0, 1000, 4, PROBE).is_empty());
        let p = plan_probes(100, 100 + 40 * 1024 * 1024, 4, PROBE);
        assert_eq!(p.len(), 3);
        let step = 10 * 1024 * 1024;
        assert_eq!(p[0].0, 100 + step - PROBE / 2);
        assert_eq!(p[0].1, p[0].0 + PROBE - 1);
    }

    #[test]
    fn finds_rar5_block_by_crc() {
        // A minimal RAR5 end block: CRC32, size vint, type 5, flags 0, end flags 0.
        let body = [5u8, 0, 0];
        let mut block = Vec::new();
        let mut header = vec![body.len() as u8];
        header.extend_from_slice(&body);
        block.extend_from_slice(&crc32fast::hash(&header).to_le_bytes());
        block.extend_from_slice(&header);
        let mut blob = vec![0xAAu8; 37];
        blob.extend_from_slice(&block);
        blob.extend(vec![0xAAu8; 20]);
        assert_eq!(find_rar5_boundary(&blob, 1000), Some(1037));
        assert_eq!(find_rar5_boundary(&[0xAA; 64], 0), None);
    }
}
