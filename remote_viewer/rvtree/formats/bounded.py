"""Decompression that never produces more than it was told to expect.

Shared by the formats whose members are plain compressed streams (7z and zip). The size a
header declares is used in both directions: as the ceiling, enforced *inside* the
decompressor, and as the floor, so that a stream which ends early is an error and not a
short file.
"""

from __future__ import annotations

import zlib
from typing import Callable, Iterable, Iterator

from ..errors import ArchiveError

# How much plaintext to hold at once.
STEP = 1024 * 1024


class Inflate:
    """zlib's raw decompressor behind the interface bz2 and lzma share."""

    def __init__(self) -> None:
        self._z = zlib.decompressobj(-15)
        self._full = False

    @property
    def eof(self) -> bool:
        return self._z.eof

    @property
    def unused_data(self) -> bytes:
        return self._z.unused_data

    @property
    def needs_input(self) -> bool:
        return not (self.eof or self._full or self._z.unconsumed_tail)

    def decompress(self, data: bytes, max_length: int) -> bytes:
        out = self._z.decompress(self._z.unconsumed_tail + data, max_length)
        # Output can be waiting inside zlib although every input byte has been taken.
        self._full = len(out) == max_length
        return out


def decode(chunks: Iterable[bytes], new: Callable, out_size: int,
           what: str = "compressed data",
           error: type[ArchiveError] = ArchiveError) -> Iterator[bytes]:
    """Yield exactly ``out_size`` bytes decoded from ``chunks``, a bounded step at a time.

    ``new`` makes a decompressor, and is called again if one stream ends and another
    follows it, which bzip2 allows.
    """
    source = iter(chunks)
    left = out_size
    dec = new() if left else None
    idle = 0
    while left:
        feed = b""
        if dec.eof:
            feed = dec.unused_data or next(source, b"")
            if not feed:
                raise error(f"{what} ends before the size its header declares")
            dec = new()
        elif dec.needs_input:
            feed = next(source, b"")
        out = dec.decompress(feed, min(left, STEP))
        if out:
            left -= len(out)
            yield out
        # Nothing in and nothing out, twice: there is no more to be had.
        idle = 0 if out or feed or dec.eof else idle + 1
        if idle > 1:
            raise error(f"{what} ends before the size its header declares")


def copy(chunks: Iterable[bytes], out_size: int, what: str = "stored data",
         error: type[ArchiveError] = ArchiveError) -> Iterator[bytes]:
    """The same contract for data that is not compressed."""
    left = out_size
    for chunk in chunks:
        if left <= 0:
            break
        chunk = chunk[:left]
        left -= len(chunk)
        if chunk:
            yield chunk
    if left > 0:
        raise error(f"{what} ends before the size its header declares")
