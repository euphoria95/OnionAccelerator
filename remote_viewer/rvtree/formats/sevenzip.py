"""7z metadata reader.

A 7z archive keeps its header at the *end*, located by a 32-byte signature header at
offset 0. The header is normally itself LZMA-compressed (``kEncodedHeader``), so
listing an archive takes three small reads: signature, encoded header, packed header
stream. Measured on a 24.9 MB fixture: 314 bytes total.

Reference: ``DOC/7zFormat.txt`` from the p7zip/7-Zip sources.
"""

from __future__ import annotations

import binascii
import bz2
import dataclasses
import logging
import lzma
import struct
from typing import Iterable, Iterator, Optional

from . import bounded
from .. import budget as budget_mod
from ..budget import Budget
from ..errors import ArchiveError, PasswordRequired
from ..model import DIR, FILE, SYMLINK, Entry
from ..util import human_bytes

log = logging.getLogger(__name__)

SIGNATURE = b"7z\xbc\xaf\x27\x1c"
SIGNATURE_HEADER_SIZE = 32

# Property ids
kEnd = 0x00
kHeader = 0x01
kArchiveProperties = 0x02
kAdditionalStreamsInfo = 0x03
kMainStreamsInfo = 0x04
kFilesInfo = 0x05
kPackInfo = 0x06
kUnPackInfo = 0x07
kSubStreamsInfo = 0x08
kSize = 0x09
kCRC = 0x0A
kFolder = 0x0B
kCodersUnPackSize = 0x0C
kNumUnPackStream = 0x0D
kEmptyStream = 0x0E
kEmptyFile = 0x0F
kAnti = 0x10
kName = 0x11
kCTime = 0x12
kATime = 0x13
kMTime = 0x14
kWinAttributes = 0x15
kEncodedHeader = 0x17
kDummy = 0x19

CODEC_COPY = b"\x00"
CODEC_DELTA = b"\x03"
CODEC_LZMA1 = b"\x03\x01\x01"
CODEC_LZMA2 = b"\x21"
CODEC_BCJ_X86 = b"\x03\x03\x01\x03"
CODEC_BCJ2 = b"\x03\x03\x01\x1b"
CODEC_DEFLATE = b"\x04\x01\x08"
CODEC_BZIP2 = b"\x04\x02\x02"
CODEC_AES = b"\x06\xf1\x07\x01"

FILE_ATTRIBUTE_DIRECTORY = 0x10
FILE_ATTRIBUTE_UNIX_EXTENSION = 0x8000

# 7-Zip's own ceilings on one folder (NUM_FOLDER_CODERS_MAX and _STREAMS_MAX are 32).
MAX_CODERS = 32
MAX_STREAMS = 32

# With the unix extension set, the attribute word's high 16 bits are st_mode.
S_IFMT = 0xF000
S_IFLNK = 0xA000


class SevenZipError(ArchiveError):
    pass


class EncryptedHeader(SevenZipError, PasswordRequired):
    """The archive was made with ``-mhe=on``; even the file names need the password."""


class UnsupportedCodec(SevenZipError):
    pass


# --------------------------------------------------------------------------- parsing


class _Reader:
    """Cursor over a header blob, with the 7z variable-length number encoding.

    That encoding is *not* LEB128: the leading byte's high bits say how many
    little-endian bytes follow, and its remaining low bits supply the value's top bits.
    """

    def __init__(self, data: bytes, pos: int = 0, budget: Optional[Budget] = None):
        self.data = data
        self.pos = pos
        self.budget = budget or Budget()

    def byte(self) -> int:
        if self.pos >= len(self.data):
            raise SevenZipError("truncated 7z header")
        b = self.data[self.pos]
        self.pos += 1
        return b

    def bytes(self, n: int) -> bytes:
        b = self.data[self.pos : self.pos + n]
        if len(b) != n:
            raise SevenZipError("truncated 7z header")
        self.pos += n
        return b

    def num(self) -> int:
        first = self.byte()
        mask = 0x80
        value = 0
        for i in range(8):
            if not first & mask:
                return value | ((first & (mask - 1)) << (8 * i))
            value |= self.byte() << (8 * i)
            mask >>= 1
        return value

    def uint32(self) -> int:
        return struct.unpack("<I", self.bytes(4))[0]

    def uint64(self) -> int:
        return struct.unpack("<Q", self.bytes(8))[0]

    def count(self, what: str, at_least: float = 1) -> int:
        """A number of things that follow, each costing ``at_least`` bytes of this header.

        A count is a claim, and the bytes left are the evidence for it. Nothing here may
        allocate or loop on a count that the rest of the header could not possibly hold.
        """
        return self.plausible(self.num(), what, at_least)

    def plausible(self, n: int, what: str, at_least: float = 1) -> int:
        self.budget.count(n, what)
        if n * at_least > len(self.data) - self.pos:
            raise SevenZipError(f"7z header claims {n:,} {what} but has no room for them")
        return n

    def bits(self, count: int) -> list[bool]:
        """Read ``count`` bits, most-significant bit of each byte first."""
        self.plausible(count, "flags", 1 / 8)
        out: list[bool] = []
        b = 0
        mask = 0
        for _ in range(count):
            if mask == 0:
                b = self.byte()
                mask = 0x80
            out.append(bool(b & mask))
            mask >>= 1
        return out

    def bits_all_defined(self, count: int, item_size: int) -> list[bool]:
        """Which of ``count`` values are present; each present one takes ``item_size`` bytes."""
        if self.byte():
            self.plausible(count, "values", item_size)
            return [True] * count
        return self.bits(count)

    def skip_to(self, pos: int) -> None:
        if pos > len(self.data):
            raise SevenZipError("truncated 7z header")
        self.pos = pos


@dataclasses.dataclass
class Coder:
    method: bytes
    props: bytes
    num_in: int = 1
    num_out: int = 1


@dataclasses.dataclass
class Folder:
    coders: list[Coder]
    bind_pairs: list[tuple[int, int]]
    packed_indices: list[int]
    unpack_sizes: list[int] = dataclasses.field(default_factory=list)
    num_unpack_substreams: int = 1
    substream_sizes: list[int] = dataclasses.field(default_factory=list)
    pack_offset: int = 0
    pack_sizes: list[int] = dataclasses.field(default_factory=list)
    crc: Optional[int] = None
    substream_crcs: list[Optional[int]] = dataclasses.field(default_factory=list)

    @property
    def output_size(self) -> int:
        """Size of the folder's final output stream."""
        bound = {out for _, out in self.bind_pairs}
        for i in range(len(self.unpack_sizes)):
            if i not in bound:
                return self.unpack_sizes[i]
        return self.unpack_sizes[-1] if self.unpack_sizes else 0

    @property
    def packed_size(self) -> int:
        return sum(self.pack_sizes)

    @property
    def is_encrypted(self) -> bool:
        return any(c.method == CODEC_AES for c in self.coders)


def _read_folder(r: _Reader) -> Folder:
    num_coders = r.num()
    if not 0 < num_coders <= MAX_CODERS:
        raise SevenZipError(f"a 7z folder cannot have {num_coders} coders")
    coders: list[Coder] = []
    total_in = 0
    total_out = 0
    for _ in range(num_coders):
        flags = r.byte()
        id_size = flags & 0x0F
        method = r.bytes(id_size)
        num_in = num_out = 1
        if flags & 0x10:  # complex coder
            num_in = r.num()
            num_out = r.num()
            if num_in > MAX_STREAMS or num_out > MAX_STREAMS:
                raise SevenZipError("a 7z coder declares too many streams")
        props = b""
        if flags & 0x20:  # has attributes
            props = r.bytes(r.num())
        coders.append(Coder(method, props, num_in, num_out))
        total_in += num_in
        total_out += num_out

    bind_pairs = [(r.num(), r.num()) for _ in range(total_out - 1)]

    num_packed = total_in - len(bind_pairs)
    if total_out < 1 or num_packed < 1:
        raise SevenZipError("a 7z folder whose streams do not add up")
    if num_packed == 1:
        bound_in = {inp for inp, _ in bind_pairs}
        packed = [i for i in range(total_in) if i not in bound_in][:1]
    else:
        packed = [r.num() for _ in range(num_packed)]
    return Folder(coders, bind_pairs, packed)


def _read_streams_info(r: _Reader) -> tuple[list[Folder], int, list[int]]:
    """Parse a StreamsInfo block into folders with their pack offsets and sizes."""
    pack_pos = 0
    pack_sizes: list[int] = []
    folders: list[Folder] = []

    prop = r.byte()
    if prop == kPackInfo:
        pack_pos = r.num()
        num_pack = r.count("packed streams", 0)
        while True:
            p = r.byte()
            if p == kEnd:
                break
            if p == kSize:
                pack_sizes = [r.num() for _ in range(r.plausible(num_pack, "packed streams"))]
            elif p == kCRC:
                _read_digests(r, num_pack)
            else:
                raise SevenZipError(f"unexpected id 0x{p:02x} in PackInfo")
        prop = r.byte()

    if prop == kUnPackInfo:
        if r.byte() != kFolder:
            raise SevenZipError("expected kFolder in UnPackInfo")
        num_folders = r.count("folders")
        external = r.byte()
        if external:
            raise SevenZipError("external folder definitions are not supported")
        folders = [_read_folder(r) for _ in range(num_folders)]
        if r.byte() != kCodersUnPackSize:
            raise SevenZipError("expected kCodersUnPackSize")
        for f in folders:
            total_out = sum(c.num_out for c in f.coders)
            f.unpack_sizes = [r.num() for _ in range(total_out)]
        while True:
            p = r.byte()
            if p == kEnd:
                break
            if p == kCRC:
                for f, crc in zip(folders, _read_digests(r, len(folders))):
                    f.crc = crc
            else:
                raise SevenZipError(f"unexpected id 0x{p:02x} in UnPackInfo")
        prop = r.byte()

    # Distribute pack streams across folders in order.
    offset = 0
    idx = 0
    for f in folders:
        n = len(f.packed_indices) or 1
        f.pack_offset = pack_pos + offset
        f.pack_sizes = pack_sizes[idx : idx + n]
        offset += sum(f.pack_sizes)
        idx += n

    if prop == kSubStreamsInfo:
        _read_substreams_info(r, folders)
        prop = r.byte()

    if prop != kEnd:
        raise SevenZipError(f"expected kEnd in StreamsInfo, got 0x{prop:02x}")
    return folders, pack_pos, pack_sizes


def _read_substreams_info(r: _Reader, folders: list[Folder]) -> None:
    for f in folders:
        f.num_unpack_substreams = 1
    prop = r.byte()
    if prop == kNumUnPackStream:
        for f in folders:
            f.num_unpack_substreams = r.count("files in one folder", 0)
        prop = r.byte()

    for f in folders:
        if f.num_unpack_substreams == 0:
            continue
        total = 0
        sizes: list[int] = []
        if prop == kSize:
            for _ in range(r.plausible(f.num_unpack_substreams - 1, "file sizes")):
                s = r.num()
                sizes.append(s)
                total += s
        if total > f.output_size:
            raise SevenZipError("the files in a 7z folder are larger than the folder")
        sizes.append(f.output_size - total)
        f.substream_sizes = sizes
    if prop == kSize:
        prop = r.byte()

    while prop != kEnd:
        if prop == kCRC:
            # A folder holding one file whose checksum was already given is not repeated here.
            pending = [f for f in folders if not (f.num_unpack_substreams == 1 and f.crc is not None)]
            digests = _read_digests(r, sum(f.num_unpack_substreams for f in pending))
            at = 0
            for f in pending:
                f.substream_crcs = digests[at : at + f.num_unpack_substreams]
                at += f.num_unpack_substreams
        else:
            raise SevenZipError(f"unexpected id 0x{prop:02x} in SubStreamsInfo")
        prop = r.byte()


def _read_digests(r: _Reader, count: int) -> list[Optional[int]]:
    defined = r.bits_all_defined(count, 4)
    return [r.uint32() if d else None for d in defined]


# --------------------------------------------------------------------------- decoding


def _dict_size(declared: int, out_size: int) -> int:
    """The dictionary to allocate. liblzma reserves the declared size up front, up to 4 GiB,
    but a match cannot reach further back than the output that exists."""
    return max(4096, min(declared, max(out_size, bounded.STEP)))


def _lzma1_filters(props: bytes, out_size: int) -> list[dict]:
    if len(props) < 5 or props[0] >= 9 * 5 * 5:
        raise SevenZipError("bad LZMA1 properties")
    p0 = props[0]
    return [
        {
            "id": lzma.FILTER_LZMA1,
            "dict_size": _dict_size(struct.unpack("<I", props[1:5])[0], out_size),
            "lc": p0 % 9,
            "lp": (p0 // 9) % 5,
            "pb": p0 // 45,
        }
    ]


def _lzma2_filters(props: bytes, out_size: int) -> list[dict]:
    if len(props) != 1 or props[0] > 40:
        raise SevenZipError("bad LZMA2 properties")
    p = props[0]
    return [{"id": lzma.FILTER_LZMA2,
             "dict_size": _dict_size((2 | (p & 1)) << ((p >> 1) + 11), out_size)}]


def _decompressor(coder: Coder, out_size: int):
    m = coder.method
    if m == CODEC_LZMA1:
        return lzma.LZMADecompressor(
            format=lzma.FORMAT_RAW, filters=_lzma1_filters(coder.props, out_size))
    if m == CODEC_LZMA2:
        return lzma.LZMADecompressor(
            format=lzma.FORMAT_RAW, filters=_lzma2_filters(coder.props, out_size))
    if m == CODEC_BZIP2:
        return bz2.BZ2Decompressor()
    if m == CODEC_DEFLATE:
        return bounded.Inflate()
    if m == CODEC_DELTA:
        dist = (coder.props[0] + 1) if coder.props else 1
        return lzma.LZMADecompressor(
            format=lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_DELTA, "dist": dist}])
    if m == CODEC_AES:
        raise EncryptedHeader("archive is encrypted (AES-256); a password is required")
    if m == CODEC_BCJ2:
        raise UnsupportedCodec("BCJ2 folders are not supported")
    raise UnsupportedCodec(f"unsupported 7z codec {m.hex()}")


def _coder(coder: Coder, chunks: Iterable[bytes], out_size: int) -> Iterator[bytes]:
    if coder.method == CODEC_COPY:
        return bounded.copy(chunks, out_size, "7z data", SevenZipError)
    _decompressor(coder, out_size)          # refuse an unsupported codec before any fetch
    return bounded.decode(chunks, lambda: _decompressor(coder, out_size), out_size,
                          "7z data", SevenZipError)


def iter_folder(folder: Folder, chunks: Iterable[bytes]) -> Iterator[bytes]:
    """Decode a folder's single chain of coders, yielding plaintext in bounded steps.

    Anything with multiple packed inputs, such as BCJ2, is refused explicitly rather than
    silently mis-decoded.
    """
    if folder.is_encrypted:
        raise EncryptedHeader("archive is encrypted (AES-256); a password is required")
    if len(folder.packed_indices) > 1:
        raise UnsupportedCodec("multi-stream (e.g. BCJ2) folders are not supported")
    for i, coder in enumerate(folder.coders):
        size = folder.unpack_sizes[i] if i < len(folder.unpack_sizes) else folder.output_size
        chunks = _coder(coder, chunks, size)
    return iter(chunks)


def iter_member(fp, parsed: "SevenZipArchive", entry: Entry) -> Iterator[bytes]:
    """One member's bytes. Everything before it in its folder is decoded and dropped."""
    loc = entry.locator
    if loc is None or not loc["size"]:
        return
    folder = parsed.folders[loc["folder"]]
    packed = budget_mod.pieces(fp, parsed.base_offset + folder.pack_offset, folder.packed_size)
    skip, left, crc = loc["offset"], loc["size"], 0
    for plain in iter_folder(folder, packed):
        if skip >= len(plain):
            skip -= len(plain)
            continue
        plain = plain[skip : skip + left]
        skip = 0
        left -= len(plain)
        crc = binascii.crc32(plain, crc)
        yield plain
        if not left:
            break
    if left:
        raise SevenZipError("7z data ends before the size its header declares")
    if loc.get("crc") is not None and crc != loc["crc"]:
        raise SevenZipError(f"{entry.path!r} is corrupt (CRC mismatch)")


def decode_folder(folder: Folder, packed: bytes) -> bytes:
    """A whole folder in memory. For headers, whose size the caller has already checked."""
    return b"".join(iter_folder(folder, [packed]))


# --------------------------------------------------------------------------- archive


@dataclasses.dataclass
class SevenZipArchive:
    entries: list[Entry]
    folders: list[Folder]
    base_offset: int
    bytes_fetched: int
    solid: bool


def _filetime_to_unix(ft: int) -> Optional[float]:
    if ft <= 0:
        return None
    return ft / 10_000_000.0 - 11_644_473_600.0


def read_archive(fp) -> SevenZipArchive:
    """Read a 7z archive's metadata using three small positional reads."""
    sig = _pread(fp, 0, SIGNATURE_HEADER_SIZE)
    if sig[:6] != SIGNATURE:
        raise SevenZipError("not a 7z archive")
    if len(sig) < SIGNATURE_HEADER_SIZE:
        raise SevenZipError("truncated 7z signature header")
    budget = budget_mod.of(fp)
    next_offset, next_size, next_crc = struct.unpack("<QQI", sig[12:32])
    if next_size == 0:
        return SevenZipArchive([], [], SIGNATURE_HEADER_SIZE, SIGNATURE_HEADER_SIZE, False)

    base = SIGNATURE_HEADER_SIZE
    log.debug("7z header: %s at offset %d", human_bytes(next_size), base + next_offset)
    blob = _pread(fp, base + next_offset, next_size)
    if len(blob) != next_size:
        raise SevenZipError("the 7z header lies past the end of the file (truncated archive?)")
    if binascii.crc32(blob) != next_crc:
        raise SevenZipError("corrupt 7z header (CRC mismatch)")
    fetched = SIGNATURE_HEADER_SIZE + next_size

    r = _Reader(blob, budget=budget)
    prop = r.byte()
    if prop == kEncodedHeader:
        folders, _, _ = _read_streams_info(r)
        if not folders:
            raise SevenZipError("encoded header declares no folder")
        folder = folders[0]
        if folder.is_encrypted:
            raise EncryptedHeader(
                "archive header is encrypted (-mhe=on); file names cannot be read without a password"
            )
        packed = _pread(fp, base + folder.pack_offset, folder.packed_size)
        fetched += len(packed)
        budget.metadata(max(folder.unpack_sizes, default=0), "the unpacked 7z header")
        blob = decode_folder(folder, packed)
        if folder.crc is not None and binascii.crc32(blob) != folder.crc:
            raise SevenZipError("corrupt 7z header (CRC mismatch after unpacking)")
        r = _Reader(blob, budget=budget)
        prop = r.byte()

    if prop != kHeader:
        raise SevenZipError(f"expected kHeader, got 0x{prop:02x}")

    # Not a redundant declaration: any folders read above belonged to the *header*
    # stream, and the archive's own folders come from kMainStreamsInfo below.
    folders = []
    entries: list[Entry] = []
    prop = r.byte()
    if prop == kArchiveProperties:
        while True:
            t = r.byte()
            if t == kEnd:
                break
            r.bytes(r.num())
        prop = r.byte()
    if prop == kAdditionalStreamsInfo:
        _read_streams_info(r)
        prop = r.byte()
    if prop == kMainStreamsInfo:
        folders, _, _ = _read_streams_info(r)
        prop = r.byte()
    if prop == kFilesInfo:
        entries = _read_files_info(r, folders, base)
        prop = r.byte()

    solid = any(f.num_unpack_substreams > 1 for f in folders)
    log.info(
        "7z header: %d entries in %d folder(s), solid %s, read %s",
        len(entries),
        len(folders),
        "yes" if solid else "no",
        human_bytes(fetched),
    )
    return SevenZipArchive(entries, folders, base, fetched, solid)


def _read_files_info(r: _Reader, folders: list[Folder], base: int) -> list[Entry]:
    # A name is at least its two-byte terminator.
    num_files = r.count("files", 2)
    empty_streams: list[bool] = [False] * num_files
    empty_files: list[bool] = []
    anti: list[bool] = []
    names: list[str] = []
    mtimes: list[Optional[float]] = [None] * num_files
    attributes: list[Optional[int]] = [None] * num_files

    while True:
        ptype = r.byte()
        if ptype == kEnd:
            break
        size = r.num()
        end = r.pos + size

        if ptype == kEmptyStream:
            empty_streams = r.bits(num_files)
        elif ptype == kEmptyFile:
            empty_files = r.bits(sum(empty_streams))
        elif ptype == kAnti:
            anti = r.bits(sum(empty_streams))
        elif ptype == kName:
            if r.byte():
                raise SevenZipError("external file names are not supported")
            if end < r.pos:
                raise SevenZipError("truncated 7z header")
            raw = r.bytes(end - r.pos)
            names = raw.decode("utf-16-le", "replace").split("\x00")[:num_files]
        elif ptype == kMTime:
            defined = r.bits_all_defined(num_files, 8)
            if r.byte():
                raise SevenZipError("external timestamps are not supported")
            for i, d in enumerate(defined):
                if d:
                    mtimes[i] = _filetime_to_unix(r.uint64())
        elif ptype == kWinAttributes:
            defined = r.bits_all_defined(num_files, 4)
            if r.byte():
                raise SevenZipError("external attributes are not supported")
            for i, d in enumerate(defined):
                if d:
                    attributes[i] = r.uint32()
        # Unknown or uninteresting properties (kCTime, kATime, kDummy, ...) are
        # skipped wholesale using the declared size.
        r.skip_to(end)

    return _assemble(num_files, empty_streams, empty_files, anti, names, mtimes, attributes, folders)


def _assemble(
    num_files: int,
    empty_streams: list[bool],
    empty_files: list[bool],
    anti: list[bool],
    names: list[str],
    mtimes: list[Optional[float]],
    attributes: list[Optional[int]],
    folders: list[Folder],
) -> list[Entry]:
    """Join the parallel property arrays into entries, assigning substream sizes."""
    # Flatten folder substreams into one ordered list of (folder index, offset, size).
    stream_locs: list[tuple[int, int, int, Optional[int]]] = []
    for fi, f in enumerate(folders):
        offset = 0
        sizes = f.substream_sizes or ([f.output_size] if f.num_unpack_substreams else [])
        crcs = f.substream_crcs or ([f.crc] if len(sizes) == 1 else [])
        for si, s in enumerate(sizes):
            stream_locs.append((fi, offset, s, crcs[si] if si < len(crcs) else None))
            offset += s

    entries: list[Entry] = []
    stream_i = 0
    empty_i = 0
    for i in range(num_files):
        name = (names[i] if i < len(names) else f"<unnamed-{i}>").replace("\\", "/")
        attr = attributes[i]
        is_empty = empty_streams[i] if i < len(empty_streams) else False

        if is_empty:
            is_file = empty_files[empty_i] if empty_i < len(empty_files) else False
            is_anti = anti[empty_i] if empty_i < len(anti) else False
            empty_i += 1
            kind = FILE if (is_file or is_anti) else DIR
            size = 0
            locator = None
        else:
            kind = FILE
            if stream_i < len(stream_locs):
                fi, off, size, crc = stream_locs[stream_i]
                locator = {"folder": fi, "offset": off, "size": size, "crc": crc}
            else:
                size, locator = 0, None
            stream_i += 1

        mode = None
        if attr is not None:
            if attr & FILE_ATTRIBUTE_UNIX_EXTENSION:
                mode = (attr >> 16) & 0xFFFF
            if attr & FILE_ATTRIBUTE_DIRECTORY:
                kind = DIR
            if mode is not None and (mode & S_IFMT) == S_IFLNK:
                # 7z marks a symlink only by S_IFLNK in the unix extension and keeps
                # the target in the member's data, so the entry otherwise looks like a
                # small regular file. Checked after the directory bit because a link to
                # a directory can carry both, and the link is the more specific fact.
                kind = SYMLINK

        entries.append(
            Entry(
                path=name,
                size=size,
                mtime=mtimes[i] if i < len(mtimes) else None,
                mode=mode,
                kind=kind,
                locator=locator,
            )
        )
    return entries


def _pread(fp, offset: int, length: int) -> bytes:
    return budget_mod.pread(fp, offset, length, "the 7z header")
