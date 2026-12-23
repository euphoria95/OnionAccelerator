"""Ceilings on what an archive may make this program do.

Every count, length and offset in an archive is a number chosen by whoever wrote it, and
for this tool that is the other side. A parser that believes them can be made to allocate
gigabytes by a header of a dozen bytes. So each kind of cost has a limit here, checked
*before* the cost is paid, and running into one is an ordinary error that names the flag
which raises it.

The limits are for the archive as a whole: one budget travels with the file object, and
every reader made from it, including the parallel walkers, draws on the same one.
"""

from __future__ import annotations

import dataclasses
import threading
from typing import Iterable, Iterator, Optional

from .errors import ArchiveError, BudgetExceeded
from .util import human_bytes

MIB = 1024 * 1024

# An honest two-hour listing over Tor made 7,540 requests.
DEFAULT_MAX_REQUESTS = 250_000
# One header, index or directory. A zip of a million files has a central directory of
# about 120 MiB.
DEFAULT_MAX_METADATA = 256 * MIB
# A 7z header of N empty names compresses to almost nothing and becomes N objects of about
# half a kilobyte each, so this is a bound on memory and not only on patience.
DEFAULT_MAX_ENTRIES = 2_000_000
# Decompressed bytes: of one extracted member, and of one xz block held in memory.
DEFAULT_MAX_OUTPUT = 1024 * MIB


@dataclasses.dataclass
class Budget:
    max_requests: int = DEFAULT_MAX_REQUESTS
    max_metadata: int = DEFAULT_MAX_METADATA
    max_entries: int = DEFAULT_MAX_ENTRIES
    max_output: int = DEFAULT_MAX_OUTPUT
    # Set for the length of one extraction whose cost cannot be known beforehand.
    max_fetch: Optional[int] = None

    def __post_init__(self) -> None:
        self.requests = 0
        self.fetched = 0
        self.entries = 0
        self._lock = threading.Lock()

    def request(self, length: int = 0) -> None:
        """Called before each range request, with the number of bytes it will ask for."""
        with self._lock:
            self.requests += 1
            self.fetched += length
            over = self.requests > self.max_requests
            dear = self.max_fetch is not None and self.fetched > self.max_fetch
        if over:
            raise BudgetExceeded(
                f"reading this archive has taken more than {self.max_requests:,} requests",
                "--max-requests")
        if dear:
            raise BudgetExceeded(
                f"reaching this member takes more than {human_bytes(self.max_fetch)} of "
                f"downloading", "--max-fetch")

    def limit_fetch(self, limit: Optional[int]) -> None:
        """Start counting downloaded bytes against ``limit`` from here on."""
        with self._lock:
            self.fetched, self.max_fetch = 0, limit

    def entry(self) -> None:
        with self._lock:
            self.entries += 1
            over = self.entries > self.max_entries
        if over:
            self.count(self.max_entries + 1, "entries")

    def metadata(self, length: int, what: str) -> None:
        if length > self.max_metadata:
            raise BudgetExceeded(
                f"{what} is declared as {human_bytes(length)}, over the "
                f"{human_bytes(self.max_metadata)} allowed for one header", "--max-metadata")

    def count(self, n: int, what: str) -> None:
        if n > self.max_entries:
            raise BudgetExceeded(
                f"this archive claims more than {self.max_entries:,} {what}", "--max-entries")

    def output(self, length: int, what: str) -> None:
        if length > self.max_output:
            raise BudgetExceeded(
                f"{what} unpacks to {human_bytes(length)} or more, over the limit of "
                f"{human_bytes(self.max_output)}", "--max-output")


def of(fp) -> Budget:
    """The budget travelling with a file object, or a fresh default for a plain file."""
    return getattr(fp, "budget", None) or Budget()


def pread(fp, offset: int, length: int, what: str) -> bytes:
    """A positional read whose length came out of the archive: refused if it is absurd."""
    of(fp).metadata(length, what)
    if hasattr(fp, "pread"):
        return fp.pread(offset, length)
    fp.seek(offset)
    return fp.read(length)


# Member data is fetched in pieces of this size: large enough for the pooled transport to
# split one across every lane it has, small enough to hold.
PIECE = 32 * MIB


def pieces(fp, offset: int, length: int, step: int = PIECE) -> Iterator[bytes]:
    """``length`` bytes of member data, a bounded piece at a time. Short is an error."""
    end = offset + length
    while offset < end:
        want = min(step, end - offset)
        if hasattr(fp, "pread"):
            blob = fp.pread(offset, want)
        else:
            fp.seek(offset)
            blob = fp.read(want)
        if len(blob) != want:
            raise ArchiveError("this member's data runs past the end of the archive "
                               "(truncated, or a false size)")
        yield blob
        offset += want


def gather(fp, items: Iterable) -> list:
    """``list()``, for a parallel walker, that stops at the entry limit while collecting."""
    budget, out = of(fp), []
    for item in items:
        out.append(item)
        if len(out) % 4096 == 0:
            budget.count(len(out), "entries")
    return out
