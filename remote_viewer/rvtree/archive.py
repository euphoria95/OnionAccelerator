"""Format dispatch: turn a remote URL into a listing, or into one extracted member."""

from __future__ import annotations

import contextlib
import dataclasses
import logging
import lzma
import posixpath
import errno
import struct
import tarfile
import zipfile
import zlib
from concurrent.futures import ThreadPoolExecutor
from typing import Callable, Iterable, Iterator, Optional

from . import progress
from .formats import detect as detect_mod
from .formats import rar, sevenzip, tarwalk, xz, zipfmt
from .errors import ArchiveError, BudgetExceeded, PasswordRequired  # noqa: F401 - re-exported
from .budget import Budget
from .model import DIR, FILE, Entry, Listing
from .transport import Capabilities, HttpRangeFile, Transport, probe, spool
from .transport.spoolfile import SpooledFile
from .util import human_bytes, human_duration

log = logging.getLogger(__name__)

# Enough compressed input to yield the ~1 KiB of plaintext needed to spot a tar header,
# and small enough to stay cheap on an archive with no random access at all.
SNIFF_PREFIX = 64 * 1024


class UnsupportedFormat(ArchiveError):
    pass


class MisidentifiedFormat(ArchiveError):
    """The chosen parser refused the bytes it was given."""


# What the stdlib parsers raise when handed something that is not their format. Kept
# narrow on purpose: this converts a wrong guess into an explanation, and must not
# swallow a genuine bug in the walkers.
PARSER_ERRORS = (tarfile.TarError, zipfile.BadZipFile, lzma.LZMAError, zlib.error, EOFError)

# What they raise when the bytes are their format but were written to be awkward: a date
# in the year 60000, a zip "version 11.1", a header that stops in the middle of a field.
# Converted only here, around the parsers, where such an exception can only be about the
# archive; anywhere else it is a bug and should look like one.
HOSTILE_ERRORS = PARSER_ERRORS + (
    struct.error, IndexError, ValueError, OverflowError, NotImplementedError, RecursionError)


@dataclasses.dataclass
class SingleBlockWarning(ArchiveError):
    """Raised instead of quietly starting a transfer that has no shortcut.

    A stream written by single-threaded ``xz`` is one block, so the last tar header can
    only be reached by decompressing everything before it. There is no clever way
    around this, and at Tor speeds the difference between "seconds" and "days" deserves
    an explicit decision.
    """

    compressed: int
    uncompressed: int
    throughput: float

    def __str__(self) -> str:
        secs = self.compressed / max(self.throughput, 1.0)
        return (
            f"this .xz has a single block, so it cannot be read out of order: listing it "
            f"means streaming all {human_bytes(self.compressed)} of compressed data "
            f"({human_bytes(self.uncompressed)} uncompressed).\n"
            f"At the observed {human_bytes(self.throughput)}/s that is about "
            f"{human_duration(secs)}.\n"
            f"Re-run with --force to do it anyway."
        )


@dataclasses.dataclass
class RangelessWarning(ArchiveError):
    """Raised when the server will only serve the entity whole, from byte zero.

    Not a failure of rvtree so much as the removal of the thing it is for. A server that
    answers ``Range`` with 200 — an application handing the file out itself, which is
    what a proof-of-work download gate always is — leaves exactly one way to reach the
    metadata at the end of an archive: pull all of it. That is a decision with a price
    on it, so it is offered rather than taken.
    """

    url: str
    size: int
    throughput: float
    gated: bool

    def __str__(self) -> str:
        secs = self.size / max(self.throughput, 1.0)
        why = (
            "it is behind a proof-of-work gate, and the URL that gate grants serves the "
            "file in one stream"
            if self.gated
            else "it does not support partial content"
        )
        return (
            f"this server will not serve byte ranges: {why}.\n"
            f"Nothing can be read out of order, so listing this archive means "
            f"transferring all {human_bytes(self.size)} of it — about "
            f"{human_duration(secs)} at the observed {human_bytes(self.throughput)}/s, "
            f"with no resume if it breaks.\n"
            f"Re-run with --spool FILE to do it anyway and keep the download, or "
            f"--spool-temp to throw it away afterwards."
        )


@dataclasses.dataclass
class Archive:
    """An opened remote archive plus everything already learned about it.

    Holding the xz index and any block already fetched here means identifying the
    format costs nothing extra: the listing reuses both.
    """

    source: HttpRangeFile
    fmt: str
    detection: Optional[detect_mod.Detection] = None
    xz_index: Optional[xz.XzIndex] = None
    raw_blocks: dict[int, bytes] = dataclasses.field(default_factory=dict)
    # The object a progress display should sample: whatever the walk reads through, so
    # that ``tell()`` against its ``size`` is a real fraction of the work. Left unset
    # for the formats whose listing is a header read rather than a walk.
    walk_source: Optional[object] = None
    _sevenzip: Optional[sevenzip.SevenZipArchive] = None
    _rar: Optional[rar.RarInfo] = None
    _rar_members: dict = dataclasses.field(default_factory=dict)
    _zip: Optional[zipfile.ZipFile] = None
    _tar_members: dict = dataclasses.field(default_factory=dict)

    @property
    def url(self) -> str:
        return self.source.url

    @property
    def size(self) -> int:
        return self.source.size

    def sevenzip(self) -> sevenzip.SevenZipArchive:
        """Parse the 7z header once and reuse it; listing and extraction both need it."""
        if self._sevenzip is None:
            self._sevenzip = sevenzip.read_archive(self.source)
        return self._sevenzip

    def zipfile(self) -> zipfile.ZipFile:
        """Read the zip central directory once."""
        if self._zip is None:
            self._zip = zipfmt.open_zip(self.source)
        return self._zip

    def tar_member(self, path: str) -> Optional[Entry]:
        """Locate a member of a plain tar, cached for the same reason as ``rar_member``."""
        if path not in self._tar_members:
            self._tar_members[path] = next(
                (e for e in tarwalk.walk(self.source) if e.path == path), None)
        return self._tar_members[path]

    def rarinfo(self) -> rar.RarInfo:
        """Read the RAR signature and main header once; two small reads."""
        if self._rar is None:
            self._rar = rar.read_info(self.source)
        return self._rar

    def rar_member(self, path: str) -> tuple[Optional[Entry], list[Entry]]:
        """Locate a member and its solid run, cached.

        Finding one means walking the header chain, and ``extraction_cost`` asks for the
        same member immediately before ``extract`` does. Caching turns that into one walk.
        """
        if path not in self._rar_members:
            self._rar_members[path] = rar.find_member(self.source, path, info=self.rarinfo())
        return self._rar_members[path]


def open_archive(
    transport: Transport,
    url: str,
    fmt: Optional[str] = None,
    spool_to: Optional[str] = None,
    allow_spool: bool = False,
    budget: Optional[Budget] = None,
) -> Archive:
    """Open a URL and identify what it holds, without over-fetching.

    ``fmt`` forces a parser and skips detection entirely, for the cases where the bytes
    and the server both mislead. ``allow_spool`` is the caller saying it accepts a whole
    download if the server turns out to refuse ranges; ``spool_to`` names where to keep it.
    ``budget`` holds the limits on what the archive may make us do; see ``budget.py``.
    """
    budget = budget or Budget()
    bar = progress.get()
    bar.stage("probe", url)
    caps = probe(transport, url)
    if caps.accepts_ranges:
        # The probe already learned both, so this reader starts warm rather than
        # spending a second round trip on a question just answered.
        source = HttpRangeFile(transport, url, size=caps.size, headers=caps.headers,
                               budget=budget)
    else:
        source = _spooled(transport, url, caps, spool_to, allow_spool, bar)
        source.budget = budget

    bar.stage("detect", human_bytes(source.size))
    det = detect_mod.identify(source, url, headers=source.headers, override=fmt)
    arc = Archive(source, det.fmt, detection=det)

    if arc.fmt in (detect_mod.XZ, detect_mod.TAR_XZ):
        bar.stage("index", "reading the xz block index")
        with _parsing(arc):
            arc.xz_index = xz.read_index(source)
        if arc.fmt == detect_mod.XZ and not fmt:
            bar.stage("sniff", "is there a tar inside?")
            _sniff_tar_in_xz(arc, det)
    return arc


def _spooled(
    transport: Transport,
    url: str,
    caps: Capabilities,
    spool_to: Optional[str],
    allow_spool: bool,
    bar,
):
    """Fall back to a local copy, once the caller has agreed to pay for one."""
    if not allow_spool:
        raise RangelessWarning(
            url=url, size=caps.size, throughput=transport.throughput, gated=caps.gated
        )
    log.info(
        "%s serves no ranges; spooling all %s to disk in one stream",
        url,
        human_bytes(caps.size),
    )
    bar.stage("spool", f"{human_bytes(caps.size)}, no ranges — one pass, no resume")
    written = {"n": 0}

    def advance(n: int) -> None:
        written["n"] = n

    bar.track_bytes(lambda: written["n"], caps.size)
    return spool(
        transport,
        url,
        path=spool_to,
        expected_size=caps.size,
        headers=caps.headers,
        on_progress=advance,
    )


def _sniff_tar_in_xz(arc: Archive, det: detect_mod.Detection) -> None:
    """Decide whether an .xz holds a tar, by decoding a bounded prefix of its first block.

    Only a prefix: on a single-block archive the first block is the entire file, and
    pulling it to answer a question about the first 264 bytes would defeat the tool.
    """
    if arc.xz_index and arc.xz_index.blocks:
        first = arc.xz_index.blocks[0]
        span = min(first.unpadded_size, SNIFF_PREFIX)
        prefix = arc.source.pread(first.comp_offset, span)
        if span == first.unpadded_size:
            arc.raw_blocks[first.index] = prefix
        try:
            head = xz.decode_block_prefix(prefix, 1024)
        except Exception:
            head = b""
        if head[257:263] in (b"ustar\x00", b"ustar "):
            log.info("block 0 decodes to a tar header: this is a tar.xz")
            arc.fmt = det.fmt = detect_mod.TAR_XZ
            det.via = "magic bytes"
            return
        if head:
            log.info("block 0 decoded and holds no tar header: a plain .xz stream")
            return  # decoded fine and it is not a tar; the name cannot outvote that

    # The prefix would not decode, so nothing was learned either way. A name saying
    # tar.xz is the only evidence left, and tarwalk will fail loudly if it is wrong.
    if detect_mod.from_name(det.filename) == detect_mod.TAR_XZ:
        arc.fmt = det.fmt = detect_mod.TAR_XZ
        det.via = "filename (the first block would not decode)"


def _entity_name(arc: Archive) -> str:
    """What the server (or failing that the URL) calls this file."""
    if arc.detection and arc.detection.filename:
        return arc.detection.filename
    return posixpath.basename(arc.url.split("?")[0])


def _explain(arc: Archive) -> str:
    det = arc.detection or detect_mod.Detection(arc.fmt, "--archive-type")
    return detect_mod.explain_unsupported(det, arc.size)


def _misparsed(arc: Archive, exc: Exception) -> MisidentifiedFormat:
    """Say which piece of evidence was wrong, rather than letting the parser's error out.

    Identification can fall back to a filename, and a filename can be wrong — a login
    page served under ``backup.tar`` is the common case. When that happens the reader
    needs to know *why* rvtree chose this parser, not what line of ``tarfile`` gave up.
    """
    det = arc.detection
    head = (det.head[:16].hex(" ") if det and det.head else "") or "(nothing)"
    if det and det.via.startswith("magic bytes"):
        return MisidentifiedFormat(
            f"this is a {detect_mod.describe(arc.fmt)} by its magic bytes, but parsing it "
            f"failed: {exc}. The archive is probably truncated or damaged."
        )
    chosen = f"identified as {arc.fmt} from {det.via}" if det else f"parsed as {arc.fmt}"
    return MisidentifiedFormat(
        f"{chosen}, but it does not parse as one: {exc}\n"
        f"The bytes start with {head}, which is not {detect_mod.describe(arc.fmt)}. "
        f"Pass --archive-type to name the right parser."
    )


@contextlib.contextmanager
def _parsing(arc: Archive):
    """Turn whatever a parser throws at hostile or damaged bytes into an ``ArchiveError``."""
    try:
        yield
    except ArchiveError:
        raise
    except HOSTILE_ERRORS as exc:
        raise _misparsed(arc, exc) from exc
    except OSError as exc:
        # Seeking to a negative offset, which is what a false size leads to.
        if exc.errno != errno.EINVAL:
            raise
        raise _misparsed(arc, exc) from exc


def _guarded(arc: Archive, entries: Callable[[], Iterable[Entry]]) -> Iterator[Entry]:
    """An entry stream in which a parser rejecting the bytes becomes an explanation.

    A generator, because the walkers are lazy: the failure usually lands on the first
    ``next()``, long after ``list_archive`` returned. It is also where entries are counted
    against the limit, once each, whichever walker produced them.
    """
    with _parsing(arc):
        for entry in entries():
            arc.source.budget.entry()
            yield entry


def list_archive(
    arc: Archive,
    force: bool = False,
    circuits: int = 1,
    limit: Optional[int] = None,
    limit_blocks: Optional[int] = None,
    segments: int = 1,
) -> Iterator[Entry]:
    """Stream the archive's entries, so a huge tree stays lazy.

    ``segments`` only reaches the two formats that have to be *walked* — RAR and plain
    tar. Those are the ones whose cost is one round trip per member, and splitting the
    chain between several walkers is the only thing that changes that. The xz path is
    already parallel a block at a time, and zip and 7z read an index instead of walking.
    """
    fmt = arc.fmt

    if fmt == detect_mod.ZIP:
        return _guarded(arc, lambda: map(zipfmt.to_entry, arc.zipfile().infolist()))

    if fmt == detect_mod.SEVENZIP:
        return _guarded(arc, lambda: arc.sevenzip().entries)

    if fmt == detect_mod.RAR:
        # No stream position to sample: the RAR walker drives its own positional reads
        # and never moves the file object, so it publishes its offsets itself.
        if segments > 1:
            return _guarded(
                arc,
                lambda: rar.walk_parallel(
                    arc.source, info=arc.rarinfo(), limit=limit, segments=segments
                ),
            )
        return _guarded(arc, lambda: rar.walk(arc.source, info=arc.rarinfo(), limit=limit))

    if fmt == detect_mod.TAR:
        if segments > 1:
            # Deliberately no ``walk_source``: several walkers hold several positions,
            # and sampling one of them would draw a bar that runs backwards.
            return _guarded(arc, lambda: tarwalk.walk_parallel(
                arc.source, limit=limit, segments=segments))
        arc.walk_source = arc.source
        return _guarded(arc, lambda: tarwalk.walk(arc.source, limit=limit))

    if fmt in (detect_mod.TAR_XZ, detect_mod.XZ):
        index = arc.xz_index or xz.read_index(arc.source)
        if not index.seekable and not force:
            raise SingleBlockWarning(
                compressed=index.compressed_size,
                uncompressed=index.uncompressed_size,
                throughput=arc.source.transport.throughput,
            )
        if fmt == detect_mod.XZ:
            # Not a tar, so the stream is one decompressed file with no inner tree.
            name = _entity_name(arc) or "stream"
            if name.endswith(".xz"):
                name = name[:-3]
            return iter([Entry(path=name, size=index.uncompressed_size, kind=FILE)])
        stream = _xz_stream(arc, index, circuits, limit_blocks)
        arc.walk_source = stream
        return _guarded(arc, lambda: _releasing(stream, tarwalk.walk(stream, limit=limit)))

    raise UnsupportedFormat(_explain(arc))


def _releasing(stream: xz.XzBlockFile, entries: Iterator[Entry]) -> Iterator[Entry]:
    """Give the prefetch threads back once the walk is over, however it ends.

    ``--limit`` and a caller that stops early both leave the walk unfinished, and the
    executor behind it would otherwise live until interpreter shutdown.
    """
    try:
        yield from entries
    finally:
        stream.release()


def _xz_stream(
    arc: Archive,
    index: xz.XzIndex,
    circuits: int,
    limit_blocks: Optional[int] = None,
) -> xz.XzBlockFile:
    if limit_blocks:
        index = xz.XzIndex(index.blocks[:limit_blocks], index.streams, index.check_type)
    executor = ThreadPoolExecutor(max_workers=circuits) if circuits > 1 else None
    return xz.XzBlockFile(
        arc.source,
        index,
        prefetch=max(0, circuits - 1),
        executor=executor,
        owns_executor=executor is not None,
        raw_cache=arc.raw_blocks,
    )


def collect(arc: Archive, **kwargs) -> Listing:
    """Eagerly materialise a listing, recording what it cost."""
    transport = arc.source.transport
    before_bytes = transport.bytes_fetched
    before_reqs = transport.requests_made
    items = list(list_archive(arc, **kwargs))
    return Listing(
        entries=items,
        format=arc.fmt,
        total_size=sum(e.size for e in items),
        bytes_fetched=transport.bytes_fetched - before_bytes,
        requests=transport.requests_made - before_reqs,
    )


# ------------------------------------------------------------------- extraction


def iter_member(arc: Archive, path: str, circuits: int = 1) -> Iterator[bytes]:
    """One member's bytes, a bounded piece at a time, touching as little as possible.

    Nothing is held but the piece in hand, and no more than ``--max-output`` is ever
    produced. Checksums, where the format has them, are only known to be right when the
    last piece has been taken, so a caller writing to disk must not keep the file unless
    the iteration ends normally.

    ``circuits`` only reaches the ``.tar.xz`` path, where reaching a member means walking
    the tar inside the stream, the same walk ``list_archive`` parallelises.
    """
    budget = arc.source.budget
    written = 0
    with _parsing(arc):
        for block in _member(arc, path, circuits):
            written += len(block)
            budget.output(written, repr(path))
            yield block


def extract(arc: Archive, path: str, circuits: int = 1) -> bytes:
    """``iter_member`` in one piece, for a caller that wants the bytes in memory."""
    return b"".join(iter_member(arc, path, circuits))


def _member(arc: Archive, path: str, circuits: int) -> Iterator[bytes]:
    fmt = arc.fmt
    budget = arc.source.budget

    if fmt == detect_mod.ZIP:
        info = zipfmt.find(arc.zipfile(), path)
        _regular(zipfmt.to_entry(info), path, allow_link=True)
        budget.output(info.file_size, repr(path))
        return zipfmt.iter_member(arc.source, info)

    if fmt == detect_mod.SEVENZIP:
        parsed = arc.sevenzip()
        entry = _regular(next((e for e in parsed.entries if e.path == path), None), path,
                         allow_link=True)
        budget.output(entry.size, repr(path))
        return sevenzip.iter_member(arc.source, parsed, entry)

    if fmt == detect_mod.RAR:
        entry, run = arc.rar_member(path)
        _regular(entry, path)
        budget.output(entry.size, repr(path))
        return rar.iter_member(arc.source, entry, arc.rarinfo(), run)

    if fmt == detect_mod.TAR:
        entry = _regular(arc.tar_member(path), path)
        budget.output(entry.size, repr(path))
        return tarwalk.iter_member(arc.source, entry)

    if fmt == detect_mod.TAR_XZ:
        return _tar_xz_member(arc, path, circuits)

    if fmt == detect_mod.XZ:
        raise UnsupportedFormat(
            "this .xz is a single compressed stream, not an archive, so it has no members "
            "to extract; download the URL and decompress it instead"
        )
    raise UnsupportedFormat(_explain(arc))


def _regular(entry: Optional[Entry], path: str, allow_link: bool = False) -> Entry:
    """The entry, if it has bytes to extract. In zip and 7z a link's bytes are its target."""
    if entry is None:
        raise ArchiveError(f"{path!r} not found in archive")
    if entry.kind != FILE and (entry.kind == DIR or not allow_link):
        raise ArchiveError(f"{path!r} is a {entry.kind}, not a regular file")
    return entry


def _tar_xz_member(arc: Archive, path: str, circuits: int) -> Iterator[bytes]:
    index = arc.xz_index or xz.read_index(arc.source)
    stream = _xz_stream(arc, index, circuits)
    try:
        entry = _regular(next((e for e in tarwalk.walk(stream) if e.path == path), None), path)
        arc.source.budget.output(entry.size, repr(path))
        yield from tarwalk.iter_member(stream, entry)
    finally:
        # Hands the prefetch threads back. Without this the executor lives until
        # interpreter shutdown, which only became visible once extraction was allowed
        # more than one circuit.
        stream.release()


def extraction_cost(arc: Archive, path: str) -> int:
    """Compressed bytes an extraction would pull down, or 0 if that cannot be known yet.

    The formats that need this most are the solid ones. 7z is solid by default, so one
    small file can drag in its entire containing folder; a solid RAR member likewise needs
    every member back to the last one that started a fresh dictionary.

    A ``.tar.xz`` in several blocks is the one that cannot say: which blocks the walk
    crosses is only found out by walking. ``limit_fetch`` holds that one to the limit as
    it goes.
    """
    if isinstance(arc.source, SpooledFile):
        return 0                            # already here
    with _parsing(arc):
        if arc.fmt == detect_mod.RAR:
            _entry, run = arc.rar_member(path)
            return sum((e.locator or {}).get("csize", 0) for e in run)
        if arc.fmt == detect_mod.ZIP:
            return zipfmt.find(arc.zipfile(), path).compress_size
        if arc.fmt == detect_mod.TAR:
            entry = arc.tar_member(path)
            sparse = (entry.locator or {}).get("sparse") if entry else None
            return sum(n for _, n in sparse) if sparse else entry.size if entry else 0
        if arc.fmt == detect_mod.TAR_XZ and arc.xz_index and not arc.xz_index.seekable:
            return arc.xz_index.compressed_size
        if arc.fmt == detect_mod.SEVENZIP:
            parsed = arc.sevenzip()
            for entry in parsed.entries:
                if entry.path == path and entry.locator is not None:
                    return parsed.folders[entry.locator["folder"]].packed_size
    return 0
