"""An archive served from memory, through a transport that counts what it is asked for."""

from __future__ import annotations

from rvtree import archive
from rvtree.budget import Budget
from rvtree.formats import detect, xz
from rvtree.transport.httpfile import HttpRangeFile


class MemTransport:
    lanes = 1
    throughput = 1_000_000.0

    def __init__(self, data: bytes, size: int | None = None):
        self.data = data
        # An entity can claim to be larger than what is behind it; the rest reads as zeros.
        self.size = len(data) if size is None else size
        self.requests_made = self.bytes_fetched = self.largest = self.past_end = 0

    def get_range(self, url, start, end):
        self.requests_made += 1
        self.largest = max(self.largest, end - start + 1)
        self.past_end += end >= self.size
        blob = self.data[start : end + 1]
        blob += bytes(min(end - start + 1 - len(blob), 1 << 20))     # never build the lie
        self.bytes_fetched += len(blob)
        return blob


def opened(data: bytes, fmt: str, size: int | None = None, **limits):
    """(archive, transport) over ``data``, without the network-facing half of ``open_archive``."""
    transport = MemTransport(data, size)
    source = HttpRangeFile(transport, "http://x.test/a", size=transport.size,
                           budget=Budget(**limits))
    arc = archive.Archive(source, fmt)
    if fmt in (detect.XZ, detect.TAR_XZ):
        with archive._parsing(arc):
            arc.xz_index = xz.read_index(source)
    return arc, transport
