"""ZIP listing, delegated to stdlib ``zipfile``.

Nothing clever is needed: ``zipfile`` reads the End of Central Directory record and
then the Central Directory in one bulk read, so pointing it at a range-backed file
object lists a remote archive in three requests. It already understands ZIP64 and the
prepended-data (self-extracting) case, so we let it.

The one hard requirement is on the file object beneath it: ``_EndRecData`` seeks from
the end, and that seek must be resolved into an absolute range locally, because a
literal ``Range: bytes=-N`` is rejected outright by some CDN tiers.
"""

from __future__ import annotations

import binascii
import bz2
import logging
import lzma
import struct
import zipfile
from typing import Iterator

from . import bounded
from .. import budget as budget_mod
from ..errors import ArchiveError, PasswordRequired
from ..model import DIR, FILE, SYMLINK, Entry

log = logging.getLogger(__name__)

_S_IFLNK = 0xA000
_S_IFMT = 0xF000

ZIP_ZSTANDARD = 93


def walk(fp) -> Iterator[Entry]:
    # Constructing the ZipFile is the whole cost: it reads the EOCD and then the central
    # directory in bulk, and the loop below touches nothing remote.
    z = open_zip(fp)
    log.info("zip central directory: %d entries", len(z.infolist()))
    for info in z.infolist():
        yield to_entry(info)


def to_entry(info: zipfile.ZipInfo) -> Entry:
    mode = None
    kind = FILE
    if info.create_system == 3:  # made on Unix: high 16 bits hold st_mode
        mode = info.external_attr >> 16
        if mode and (mode & _S_IFMT) == _S_IFLNK:
            kind = SYMLINK
    if info.is_dir():
        kind = DIR
    try:
        mtime = __import__("calendar").timegm(tuple(info.date_time) + (0, 0, -1))
    except (ValueError, TypeError):
        mtime = None
    return Entry(
        path=info.filename,
        size=info.file_size,
        csize=info.compress_size,
        mtime=float(mtime) if mtime is not None else None,
        mode=mode if mode else None,
        kind=kind,
        locator={"name": info.filename, "header_offset": info.header_offset},
    )


def find(z: zipfile.ZipFile, name: str) -> zipfile.ZipInfo:
    try:
        return z.getinfo(name)
    except KeyError as exc:
        raise ArchiveError(f"{name!r} not found in archive") from exc


def _filters(props: bytes, out_size: int) -> list[dict]:
    from .sevenzip import _lzma1_filters

    return _lzma1_filters(props, out_size)


def _decompressor(method: int):
    if method == zipfile.ZIP_DEFLATED:
        return bounded.Inflate
    if method == zipfile.ZIP_BZIP2:
        return bz2.BZ2Decompressor
    if method == ZIP_ZSTANDARD:
        try:
            from compression import zstd           # Python 3.14
        except ImportError:
            pass
        else:
            return zstd.ZstdDecompressor
    raise ArchiveError(f"this member uses zip compression method {method}, which is not supported")


def iter_member(fp, info: zipfile.ZipInfo) -> Iterator[bytes]:
    """One member's bytes, fetching only its own.

    ``ZipFile.open`` would do for stored and deflated members. For bzip2 and LZMA it hands
    each block it reads to the decompressor with no limit on what comes back, and four
    kilobytes of bzip2 can stand for gigabytes, so the decoding is done here.
    """
    if info.flag_bits & 0x1:
        raise PasswordRequired(f"{info.filename!r} is encrypted and needs a password")
    head = budget_mod.pread(fp, info.header_offset, 30, "a zip local header")
    if len(head) < 30 or head[:4] != b"PK\x03\x04":
        raise ArchiveError(f"{info.filename!r} has no local header where the index says")
    name_len, extra_len = struct.unpack("<HH", head[26:30])
    start, packed = info.header_offset + 30 + name_len + extra_len, info.compress_size
    what = f"{info.filename!r}"

    if info.compress_type == zipfile.ZIP_STORED:
        out = bounded.copy(budget_mod.pieces(fp, start, packed), info.file_size, what)
    elif info.compress_type == zipfile.ZIP_LZMA:
        head = budget_mod.pread(fp, start, 9, "an LZMA header") if packed >= 9 else b""
        if len(head) < 9 or struct.unpack("<H", head[2:4])[0] != 5:
            raise ArchiveError(f"{what} has a damaged LZMA header")
        filters = _filters(head[4:9], info.file_size)
        out = bounded.decode(
            budget_mod.pieces(fp, start + 9, packed - 9),
            lambda: lzma.LZMADecompressor(format=lzma.FORMAT_RAW, filters=filters),
            info.file_size, what)
    else:
        out = bounded.decode(budget_mod.pieces(fp, start, packed),
                             _decompressor(info.compress_type), info.file_size, what)
    crc = 0
    for block in out:
        crc = binascii.crc32(block, crc)
        yield block
    if crc != info.CRC:
        raise ArchiveError(f"{what} is corrupt (CRC mismatch)")


class _Counting:
    """The file object ``zipfile`` reads the central directory through.

    ``zipfile`` builds one object per record before anything can look at how many there
    are, so they are counted in the bytes on the way in.
    """

    def __init__(self, fp):
        self._fp = fp
        self._budget = budget_mod.of(fp)

    def read(self, n: int = -1) -> bytes:
        data = self._fp.read(n)
        self._budget.count(data.count(b"PK\x01\x02"), "entries")
        return data

    def __getattr__(self, name):
        return getattr(self._fp, name)


def open_zip(fp) -> zipfile.ZipFile:
    return zipfile.ZipFile(_Counting(fp))
