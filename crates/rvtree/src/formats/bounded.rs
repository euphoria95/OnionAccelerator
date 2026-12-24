//! Member data in bounded pieces, and decompression that never produces more than it was
//! told to expect.
//!
//! The size a header declares is used in both directions: as the ceiling, enforced
//! *inside* the decompressor, and as the floor, so that a stream which ends early is an
//! error and not a short file.

use crate::error::{Error, Result};
use std::io::{self, BufRead, Read};

/// Where a member's bytes go, a piece at a time. Checksums are only known to be right once
/// the extraction has returned, so nothing written may be kept if it fails.
pub type Sink<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

/// How much plaintext to hold at once.
pub const STEP: usize = 1024 * 1024;

/// Member data is fetched in pieces of this size: large enough for the pooled transport to
/// split one across every lane it has, small enough to hold.
pub const PIECE: u64 = 32 * 1024 * 1024;

type Fetch<'a> = Box<dyn FnMut(u64, u64) -> Result<Vec<u8>> + 'a>;

/// `length` bytes of member data at `offset`, a bounded piece at a time. Coming up short is
/// an error: the member runs past the end of the archive, or its size is false.
pub struct Pieces<'a> {
    fetch: Fetch<'a>,
    offset: u64,
    end: u64,
    step: u64,
    buf: Vec<u8>,
    at: usize,
}

impl<'a> Pieces<'a> {
    pub fn new(
        fetch: impl FnMut(u64, u64) -> Result<Vec<u8>> + 'a,
        offset: u64,
        length: u64,
        step: u64,
    ) -> Pieces<'a> {
        Pieces {
            fetch: Box::new(fetch),
            offset,
            end: offset.saturating_add(length),
            step,
            buf: Vec::new(),
            at: 0,
        }
    }

    fn next_piece(&mut self) -> Result<Option<Vec<u8>>> {
        if self.offset >= self.end {
            return Ok(None);
        }
        let want = self.step.min(self.end - self.offset);
        let blob = (self.fetch)(self.offset, want)?;
        if blob.len() as u64 != want {
            return Err(Error::archive(
                "this member's data runs past the end of the archive (truncated, or a false size)",
            ));
        }
        self.offset += want;
        Ok(Some(blob))
    }
}

/// So that the decompressors, which speak `Read`, can pull from it. One of our own errors
/// travels through them inside an `io::Error`; `unwrap_io` takes it out again.
impl BufRead for Pieces<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.at >= self.buf.len() {
            self.buf = self
                .next_piece()
                .map_err(io::Error::other)?
                .unwrap_or_default();
            self.at = 0;
        }
        Ok(&self.buf[self.at..])
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
    }
}

impl Read for Pieces<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

/// Exactly `out_size` bytes out of a decompressor.
pub fn decode(dec: &mut dyn Read, out_size: u64, what: &str, sink: Sink) -> Result<()> {
    let mut left = out_size;
    let mut buf = vec![0u8; STEP.min(left.min(STEP as u64) as usize)];
    while left > 0 {
        let want = buf.len().min(left.min(STEP as u64) as usize);
        match dec.read(&mut buf[..want]) {
            Ok(0) => return Err(short(what)),
            Ok(n) => {
                sink(&buf[..n])?;
                left -= n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(short(what)),
            Err(e) => return Err(unwrap_io(e)),
        }
    }
    Ok(())
}

/// The same contract for data that is not compressed.
pub fn copy(pieces: &mut Pieces, out_size: u64, what: &str, sink: Sink) -> Result<()> {
    let mut left = out_size;
    while left > 0 {
        let Some(piece) = pieces.next_piece()? else {
            return Err(short(what));
        };
        let take = piece.len().min(left.min(usize::MAX as u64) as usize);
        sink(&piece[..take])?;
        left -= take as u64;
    }
    Ok(())
}

fn short(what: &str) -> Error {
    Error::archive(format!("{what} ends before the size its header declares"))
}

fn unwrap_io(e: io::Error) -> Error {
    match e.downcast::<Error>() {
        Ok(ours) => ours,
        Err(e) => Error::Parser(format!("the compressed data is damaged: {e}")),
    }
}

pub fn zeros(mut n: u64, sink: Sink) -> Result<()> {
    let block = vec![0u8; STEP.min(n.min(STEP as u64) as usize)];
    while n > 0 {
        let take = (block.len() as u64).min(n);
        sink(&block[..take as usize])?;
        n -= take;
    }
    Ok(())
}

/// No more dictionary than the output can refer back into. liblzma reserves the declared
/// size up front, and a header may declare 4 GiB.
fn fitted(declared: u64, out_size: u64) -> u64 {
    declared.min(out_size.max(STEP as u64)).max(4096)
}

/// LZMA1 properties (lc/lp/pb, then the dictionary size) with the dictionary fitted.
pub fn fit_lzma1(props: &[u8], out_size: u64) -> Option<[u8; 5]> {
    let mut out: [u8; 5] = props.get(..5)?.try_into().ok()?;
    if out[0] >= 9 * 5 * 5 {
        return None;
    }
    let declared = u32::from_le_bytes([out[1], out[2], out[3], out[4]]) as u64;
    out[1..].copy_from_slice(&(fitted(declared, out_size) as u32).to_le_bytes());
    Some(out)
}

/// LZMA2's one property byte, which names a dictionary size, with that fitted.
pub fn fit_lzma2(props: &[u8], out_size: u64) -> Option<[u8; 1]> {
    let &[declared] = props else { return None };
    let size = |p: u8| ((2 | (p as u64 & 1)) << (p / 2 + 11)).min(u32::MAX as u64);
    if declared > 40 {
        return None;
    }
    let want = fitted(size(declared), out_size);
    Some([(0..=declared)
        .find(|&p| size(p) >= want)
        .unwrap_or(declared)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn over(data: Vec<u8>, length: u64, step: u64) -> Pieces<'static> {
        Pieces::new(
            move |at, n| {
                let start = (at as usize).min(data.len());
                Ok(data[start..(start + n as usize).min(data.len())].to_vec())
            },
            0,
            length,
            step,
        )
    }

    fn deflated(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
        io::Write::write_all(&mut enc, data).unwrap();
        enc.finish().unwrap()
    }

    fn inflate(packed: Vec<u8>, step: u64, out_size: u64) -> Result<Vec<u8>> {
        let n = packed.len() as u64;
        let mut dec = flate2::bufread::DeflateDecoder::new(over(packed, n, step));
        let mut out = Vec::new();
        decode(&mut dec, out_size, "'m'", &mut |b| {
            assert!(b.len() <= STEP);
            out.extend_from_slice(b);
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn the_declared_size_is_a_ceiling_and_a_floor() {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i / 7) as u8).collect();
        let packed = deflated(&data);
        assert_eq!(inflate(packed.clone(), 1000, 3_000_000).unwrap(), data);
        assert_eq!(inflate(packed.clone(), 1000, 10).unwrap(), &data[..10]);
        let e = inflate(packed.clone(), 1000, 3_000_001).unwrap_err();
        assert!(e.to_string().contains("ends before the size"), "{e}");
        let cut = packed[..packed.len() / 2].to_vec();
        assert!(inflate(cut, 1000, 3_000_000).is_err());
    }

    #[test]
    fn an_error_underneath_comes_out_as_itself() {
        let mut dec = flate2::bufread::DeflateDecoder::new(Pieces::new(
            |_, _| Err(Error::transport("the circuit died")),
            0,
            100,
            10,
        ));
        let e = decode(&mut dec, 10, "'m'", &mut |_| Ok(())).unwrap_err();
        assert!(matches!(e, Error::Transport(m) if m == "the circuit died"));
        let e = copy(&mut over(vec![0; 5], 10, 4), 10, "'m'", &mut |_| Ok(())).unwrap_err();
        assert!(e.to_string().contains("past the end of the archive"));
    }

    #[test]
    fn dictionaries_are_fitted_to_the_output() {
        let huge = [0x5d, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(fit_lzma1(&huge, 10), Some([0x5d, 0, 0, 0x10, 0]));
        assert_eq!(
            fit_lzma1(&[0x5d, 0, 0, 1, 0], 1 << 30),
            Some([0x5d, 0, 0, 1, 0])
        );
        assert_eq!(fit_lzma1(&[225, 0, 0, 1, 0], 10), None);
        assert_eq!(fit_lzma2(&[40], 10), Some([16])); // 1 MiB
        assert_eq!(fit_lzma2(&[3], 1 << 30), Some([3]));
        assert_eq!(fit_lzma2(&[41], 10), None);
        assert_eq!(fit_lzma2(&[40], 1 << 40), Some([40]));
    }
}
