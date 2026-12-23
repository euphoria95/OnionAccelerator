"""What a hostile archive may cost: time, but not the process, the memory or the disk.

Offline. Each case is an archive (or a piece of one) that says something false about
itself, and most of them are a few bytes long.
"""

from __future__ import annotations

import binascii
import bz2
import io
import json
import lzma
import os
import random
import struct
import tarfile
import tracemalloc
import zipfile
import zlib

import pytest
from memtransport import MemTransport, opened

from rvtree import archive, budget, cli, render
from rvtree.archive import ArchiveError, BudgetExceeded
from rvtree.formats import rar, sevenzip as sz, xz
from rvtree.model import Entry
from rvtree.transport.errors import TransportError
from rvtree.transport.httpfile import HttpRangeFile

MIB = 1024 * 1024


@pytest.fixture
def small():
    """Fails the test if it allocated anywhere near what the archive claimed."""
    tracemalloc.start()
    yield
    peak = tracemalloc.get_traced_memory()[1]
    tracemalloc.stop()
    assert peak < 64 * MIB, f"peak {peak / MIB:.0f} MiB"


# ------------------------------------------------------------------ 7z


def number(v: int) -> bytes:
    return b"\xff" + struct.pack("<Q", v)


def sevenzip_file(header: bytes, body: bytes = b"") -> bytes:
    start = struct.pack("<QQI", len(body), len(header), binascii.crc32(header))
    return (b"7z\xbc\xaf\x27\x1c\x00\x04" + struct.pack("<I", binascii.crc32(start)) + start
            + body + header)


def folder(method: bytes, declared: int, packed: bytes, props: bytes = b"") -> sz.Folder:
    return sz.Folder([sz.Coder(method, props)], [], [0], unpack_sizes=[declared],
                     pack_sizes=[len(packed)])


@pytest.mark.parametrize("count", [2**20, 2**26, 2**60])
def test_a_7z_header_cannot_name_more_files_than_it_has_bytes_for(small, count):
    header = bytes([sz.kHeader, sz.kFilesInfo]) + number(count) + bytes([sz.kEnd, sz.kEnd])
    arc, _ = opened(sevenzip_file(header), "7z")
    with pytest.raises(ArchiveError):
        list(archive.list_archive(arc))


def test_7z_digests_are_not_allocated_before_they_are_read(small):
    with pytest.raises(ArchiveError):
        sz._read_digests(sz._Reader(b"\x01"), 2**31)


@pytest.mark.parametrize("cut", range(0, 12))
def test_a_7z_header_that_stops_anywhere_is_a_clean_error(cut):
    header = bytes([sz.kHeader, sz.kFilesInfo]) + number(1) + bytes([sz.kEnd, sz.kEnd])
    arc, _ = opened(sevenzip_file(header[:cut]), "7z")
    with pytest.raises(ArchiveError):
        list(archive.list_archive(arc))
        raise ArchiveError("an empty listing is a clean answer too")


def bz2_bomb(mib: int) -> bytes:
    c = bz2.BZ2Compressor(9)
    return b"".join(c.compress(bytes(MIB)) for _ in range(mib)) + c.flush()


def deflate_bomb(mib: int) -> bytes:
    c = zlib.compressobj(9, zlib.DEFLATED, -15)
    return b"".join(c.compress(bytes(MIB)) for _ in range(mib)) + c.flush()


@pytest.mark.parametrize("method,bomb", [(sz.CODEC_BZIP2, bz2_bomb), (sz.CODEC_DEFLATE, deflate_bomb)])
def test_a_7z_decoder_stops_at_the_declared_size(method, bomb):
    packed = bomb(100)
    tracemalloc.start()
    out = sz.decode_folder(folder(method, 16, packed), packed)
    peak = tracemalloc.get_traced_memory()[1]
    tracemalloc.stop()
    assert out == bytes(16)
    assert peak < 8 * MIB


def test_a_7z_header_that_unpacks_to_a_terabyte_is_refused(small):
    c = lzma.LZMACompressor(lzma.FORMAT_RAW, filters=[{"id": lzma.FILTER_LZMA2, "dict_size": 1 << 16}])
    packed = c.compress(b"x") + c.flush()
    header = (bytes([sz.kEncodedHeader, sz.kPackInfo, 0, 1, sz.kSize, len(packed), sz.kEnd,
                     sz.kUnPackInfo, sz.kFolder, 1, 0, 1, 0x21, 0x21, 1, 8, sz.kCodersUnPackSize])
              + number(1 << 40) + bytes([sz.kEnd, sz.kEnd]))
    arc, _ = opened(sevenzip_file(header, packed), "7z")
    with pytest.raises(BudgetExceeded, match="max-metadata"):
        list(archive.list_archive(arc))


@pytest.mark.parametrize("method,packed", [
    (sz.CODEC_BZIP2, bz2.compress(b"hello")), (sz.CODEC_COPY, b"hello"),
    (sz.CODEC_DEFLATE, deflate_bomb(1))])
def test_7z_data_shorter_than_declared_is_an_error_and_not_a_short_file(method, packed):
    with pytest.raises(ArchiveError, match="ends before"):
        sz.decode_folder(folder(method, 10 * MIB, packed), packed)


def test_7z_accepts_bzip2_streams_end_to_end():
    packed = bz2.compress(b"one") + bz2.compress(b"two")
    assert sz.decode_folder(folder(sz.CODEC_BZIP2, 6, packed), packed) == b"onetwo"


def test_a_dictionary_is_no_larger_than_the_output_can_use():
    assert sz._lzma1_filters(b"\x5d\xff\xff\xff\xff", 16)[0]["dict_size"] <= MIB
    assert sz._lzma2_filters(bytes([40]), 16)[0]["dict_size"] <= MIB


def test_a_flipped_byte_in_a_7z_member_is_noticed(fixtures):
    data = bytearray(read(fixtures, "test.nonsolid.7z"))
    arc, _ = opened(bytes(data), "7z")
    entry = next(e for e in archive.list_archive(arc) if e.path.endswith("small.bin"))
    parsed = arc.sevenzip()
    at = parsed.base_offset + parsed.folders[entry.locator["folder"]].pack_offset
    data[at + parsed.folders[entry.locator["folder"]].packed_size // 2] ^= 1
    arc, _ = opened(bytes(data), "7z")
    with pytest.raises(ArchiveError):
        archive.extract(arc, entry.path)


# ------------------------------------------------------------------ xz


def read(fixtures, name: str) -> bytes:
    with open(os.path.join(fixtures, name), "rb") as fh:
        return fh.read()


def first_block(fixtures):
    data = read(fixtures, "test.multiblock.tar.xz")
    block = xz.read_index(HttpRangeFile(MemTransport(data), "u", size=len(data))).blocks[0]
    return data[block.comp_offset : block.comp_offset + block.unpadded_size], block


def test_an_xz_block_is_held_to_the_size_its_index_gives(fixtures):
    raw, block = first_block(fixtures)
    assert len(xz.decode_block(raw, block)) == block.uncomp_size
    for wrong in (10, block.uncomp_size - 1, block.uncomp_size + 1):
        block.uncomp_size = wrong
        with pytest.raises(ArchiveError):
            xz.decode_block(raw, block)


def test_a_truncated_xz_block_is_not_passed_off_as_whole(fixtures):
    raw, block = first_block(fixtures)
    with pytest.raises(ArchiveError):
        xz.decode_block(raw[: len(raw) // 2], block)
    block.unpadded_size //= 2
    with pytest.raises((ArchiveError, lzma.LZMAError)):
        xz.decode_block(raw[: block.unpadded_size], block)


@pytest.mark.parametrize("check", [lzma.CHECK_CRC32, lzma.CHECK_SHA256])
def test_xz_checksums_are_checked(check):
    data = bytearray(lzma.compress(os.urandom(5000), format=lzma.FORMAT_XZ, check=check))
    index = xz.read_index(HttpRangeFile(MemTransport(bytes(data)), "u", size=len(data)))
    block = index.blocks[0]
    raw = data[block.comp_offset : block.comp_offset + block.unpadded_size]
    assert len(xz.decode_block(bytes(raw), block)) == 5000
    raw[2500] ^= 1                          # inside an incompressible, so stored, chunk
    with pytest.raises(ArchiveError, match="corrupt"):
        xz.decode_block(bytes(raw), block)


def test_xz_padding_is_read_in_windows():
    data = lzma.compress(b"hello" * 100) + bytes(MIB)
    transport = MemTransport(data)
    index = xz.read_index(HttpRangeFile(transport, "u", size=len(data)))
    assert index.uncompressed_size == 500
    assert transport.requests_made < 40


@pytest.mark.parametrize("prop", [41, 255])
def test_an_impossible_lzma2_property_is_a_clean_error(prop):
    with pytest.raises(ArchiveError):
        xz._filter_spec(0x21, bytes([prop]))


# ------------------------------------------------------------------ one header, one read


def tar_header(name: bytes, kind: bytes, size: int) -> bytes:
    info = tarfile.TarInfo(name.decode())
    info.type, info.size = kind, size
    return info.tobuf(tarfile.GNU_FORMAT)


@pytest.mark.parametrize("kind", [tarfile.XHDTYPE, tarfile.GNUTYPE_LONGNAME])
def test_a_gigabyte_tar_header_is_refused_before_it_is_fetched(kind):
    arc, transport = opened(tar_header(b"h", kind, 1 << 30), "tar", size=1 << 31)
    with pytest.raises(BudgetExceeded, match="max-metadata"):
        list(archive.list_archive(arc))
    assert transport.largest <= MIB


def test_a_long_tar_header_is_stopped_however_it_is_read():
    """Newer Pythons read it in pieces, each of which looks harmless on its own."""
    class Endless(MemTransport):
        def get_range(self, url, start, end):
            self.bytes_fetched += end - start + 1
            return (self.data[start : end + 1]).ljust(end - start + 1, b"1")

    transport = Endless(tar_header(b"h", tarfile.XHDTYPE, 1 << 30), size=1 << 31)
    source = HttpRangeFile(transport, "u", size=1 << 31, budget=budget.Budget(max_metadata=8 * MIB))
    with pytest.raises(BudgetExceeded, match="max-metadata"):
        list(archive.list_archive(archive.Archive(source, "tar")))
    assert transport.bytes_fetched < 20 * MIB


def test_a_sparse_map_without_end_is_stopped():
    pax = b"".join(b"%d %s\n" % (len(r) + 4, r) for r in
                   (b"GNU.sparse.major=1", b"GNU.sparse.minor=0", b"GNU.sparse.name=s"))
    head = (tar_header(b"p", tarfile.XHDTYPE, len(pax)) + pax.ljust(512, b"\0")
            + tar_header(b"s", tarfile.REGTYPE, 1 << 30) + b"999999999\n")

    class Endless(MemTransport):
        def get_range(self, url, start, end):
            self.bytes_fetched += end - start + 1
            blob = self.data[start : end + 1]
            return blob + (b"0\n" * ((end - start + 3) // 2))[: end - start + 1 - len(blob)]

    transport = Endless(head, size=1 << 31)
    source = HttpRangeFile(transport, "u", size=1 << 31, budget=budget.Budget(max_metadata=2 * MIB))
    with pytest.raises(BudgetExceeded, match="max-metadata"):
        list(archive.list_archive(archive.Archive(source, "tar")))
    assert transport.bytes_fetched < 16 * MIB


def test_a_gigabyte_zip_directory_is_refused_before_it_is_fetched():
    eocd = b"PK\x05\x06" + struct.pack("<HHHHIIH", 0, 0, 1, 1, 1 << 30, 0, 0)

    class Tail(MemTransport):
        def get_range(self, url, start, end):
            self.requests_made += 1
            self.largest = max(self.largest, end - start + 1)
            blob = bytearray(min(end - start + 1, MIB))
            at = self.size - len(eocd) - start
            if 0 <= at <= len(blob) - len(eocd):
                blob[at : at + len(eocd)] = eocd
            return bytes(blob)

    transport = Tail(b"", size=1 << 31)
    arc = archive.Archive(HttpRangeFile(transport, "u", size=1 << 31), "zip")
    with pytest.raises(BudgetExceeded, match="max-metadata"):
        list(archive.list_archive(arc))
    assert transport.largest <= MIB


def test_requests_are_counted_for_the_whole_archive(fixtures):
    arc, _ = opened(read(fixtures, "test.rar5.rar"), "rar", max_requests=3)
    with pytest.raises(BudgetExceeded, match="max-requests"):
        list(archive.list_archive(arc))


@pytest.mark.parametrize("name,fmt", [
    ("test.zip", "zip"), ("test.7z", "7z"), ("test.rar5.rar", "rar"), ("test.tar", "tar"),
    ("test.multiblock.tar.xz", "tar.xz")])
def test_entries_are_counted_in_every_format(fixtures, name, fmt):
    with pytest.raises(BudgetExceeded, match="max-entries"):
        arc, _ = opened(read(fixtures, name), fmt, max_entries=5)
        list(archive.list_archive(arc))


# ------------------------------------------------------------------ extraction


def zipped(payload: bytes, method: int = zipfile.ZIP_DEFLATED, name: str = "big.bin") -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", method) as z:
        z.writestr(name, payload)
    return buf.getvalue()


METHODS = [zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED, zipfile.ZIP_BZIP2, zipfile.ZIP_LZMA]


@pytest.mark.parametrize("method", METHODS)
@pytest.mark.parametrize("payload", [b"", b"x", random.Random(1).randbytes(3 * MIB), bytes(5 * MIB)],
                         ids=["empty", "one", "random", "zeros"])
def test_every_zip_method_round_trips(method, payload):
    arc, _ = opened(zipped(payload, method), "zip")
    assert archive.extract(arc, "big.bin") == payload


@pytest.mark.parametrize("method", METHODS[1:])
def test_a_zip_member_is_held_to_the_size_it_declares(method):
    """The directory says 10 bytes; the data goes on for 100 MiB."""
    data = bytearray(zipped(bytes(100 * MIB), method))
    at = data.rindex(b"PK\x01\x02")
    struct.pack_into("<I", data, at + 24, 10)
    struct.pack_into("<I", data, at + 16, binascii.crc32(bytes(10)))
    arc, _ = opened(bytes(data), "zip")
    tracemalloc.start()
    assert archive.extract(arc, "big.bin") == bytes(10)
    peak = tracemalloc.get_traced_memory()[1]
    tracemalloc.stop()
    assert peak < 16 * MIB


def test_a_zip_member_shorter_than_declared_is_an_error():
    data = bytearray(zipped(b"hello"))
    struct.pack_into("<I", data, data.rindex(b"PK\x01\x02") + 24, 50)
    arc, _ = opened(bytes(data), "zip")
    with pytest.raises(ArchiveError):
        archive.extract(arc, "big.bin")


def test_a_corrupt_zip_member_is_an_error():
    data = bytearray(zipped(b"hello world", zipfile.ZIP_STORED))
    data[data.index(b"hello")] ^= 1
    arc, _ = opened(bytes(data), "zip")
    with pytest.raises(ArchiveError, match="corrupt"):
        archive.extract(arc, "big.bin")


def test_extraction_stops_at_the_output_limit():
    arc, _ = opened(zipped(bytes(8 * MIB)), "zip", max_output=MIB)
    with pytest.raises(BudgetExceeded, match="max-output"):
        next(archive.iter_member(arc, "big.bin"))


def test_a_tar_member_is_fetched_in_pieces():
    data = tar_header(b"big", tarfile.REGTYPE, 1 << 30)
    arc, transport = opened(data, "tar", size=1 << 31)
    assert archive.extraction_cost(arc, "big") == 1 << 30
    with pytest.raises(ArchiveError):       # the transport runs out long before a gigabyte
        list(archive.iter_member(arc, "big"))
    assert transport.largest <= budget.PIECE


@pytest.mark.parametrize("name,fmt", [
    ("test.zip", "zip"), ("test.tar", "tar"), ("test.singleblock.tar.xz", "tar.xz"),
    ("test.7z", "7z"), ("test.rar5.rar", "rar")])
def test_every_format_that_can_know_its_cost_says_so(fixtures, name, fmt):
    arc, _ = opened(read(fixtures, name), fmt)
    assert archive.extraction_cost(arc, "payload/sub/small.bin") > 0


def test_the_walk_to_a_tar_xz_member_is_held_to_the_fetch_limit(fixtures):
    arc, transport = opened(read(fixtures, "test.multiblock.tar.xz"), "tar.xz")
    before = transport.bytes_fetched
    arc.source.budget.limit_fetch(2 * MIB)
    with pytest.raises(BudgetExceeded, match="max-fetch"):
        archive.extract(arc, "payload/does-not-exist")
    assert transport.bytes_fetched - before <= 2 * MIB


def test_a_sparse_tar_member_comes_out_with_its_holes(tmp_path):
    want = b"A" * 4096 + bytes(8 * MIB) + b"B" * 4096
    (tmp_path / "s").write_bytes(b"")
    with open(tmp_path / "s", "wb") as fh:
        fh.write(b"A" * 4096)
        fh.seek(8 * MIB, os.SEEK_CUR)
        fh.write(b"B" * 4096)
    import shutil
    import subprocess
    if not shutil.which("tar"):
        pytest.skip("needs GNU tar")
    made = subprocess.run(["tar", "--sparse", "-cf", tmp_path / "s.tar", "-C", tmp_path, "s"])
    if made.returncode or os.path.getsize(tmp_path / "s.tar") > MIB:
        pytest.skip("this tar or filesystem does not do sparse files")
    arc, _ = opened((tmp_path / "s.tar").read_bytes(), "tar")
    assert archive.extract(arc, "s") == want


# ------------------------------------------------------------------ the RAR helper


def rar_entry(path="f", kind="file", csize=1, size=1):
    return Entry(path=path, size=size, kind=kind, locator={"csize": csize, "size": size, "hdr": (0, 0)})


def test_a_link_with_data_never_reaches_the_rar_helper():
    with pytest.raises(rar.RarError, match="not a regular file"):
        rar._helper_run([rar_entry("l", "symlink", csize=9), rar_entry()])
    assert [e.path for e in rar._helper_run([rar_entry("l", "symlink", csize=0), rar_entry()])] == ["f"]


@pytest.mark.parametrize("path", ["../x", "/etc/x", "a/../../x", "C:x", "..\\x"])
def test_a_path_that_escapes_never_reaches_the_rar_helper(path):
    with pytest.raises(rar.RarError, match="escapes"):
        rar._helper_run([rar_entry(path)])


def helper(monkeypatch, tmp_path, body: str):
    script = tmp_path / "helper"
    script.write_text("#!/bin/sh\nfor out; do :; done\ncd \"${out#-o}\" 2>/dev/null || cd \"$(dirname \"$out\")/out\"\n" + body)
    script.chmod(0o755)
    monkeypatch.setattr(rar, "helper_argv", lambda: (str(script),))


@pytest.mark.parametrize("body", ["ln -s /etc/passwd f", "mkdir f", "exit 1", "printf no > f"])
def test_only_a_regular_file_of_the_right_content_is_taken_from_the_helper(monkeypatch, tmp_path, body):
    helper(monkeypatch, tmp_path, body)
    with pytest.raises(rar.HelperFailed):
        list(rar.run_helper([b"x"], [rar_entry()], rar_entry(), budget.Budget()))


def test_the_rar_helper_is_stopped_when_it_takes_too_long(monkeypatch, tmp_path):
    helper(monkeypatch, tmp_path, "exec sleep 60")
    monkeypatch.setattr(rar, "HELPER_SECONDS", 1)
    with pytest.raises(rar.HelperFailed, match="still running"):
        list(rar.run_helper([b"x"], [rar_entry()], rar_entry(), budget.Budget()))


def test_the_rar_helper_cannot_fill_the_disk(monkeypatch, tmp_path):
    helper(monkeypatch, tmp_path, f"head -c {64 * MIB} /dev/zero > f; wc -c < f > {tmp_path}/size")
    with pytest.raises(rar.HelperFailed):
        list(rar.run_helper([b"x"], [rar_entry()], rar_entry(), budget.Budget()))
    assert int((tmp_path / "size").read_text() or 0) < 4 * MIB


@pytest.mark.parametrize("flags", [0x02, 0x04, 0x06])
def test_a_rar5_header_too_short_for_its_flags_is_a_clean_error(flags):
    hdr = rar._vint_bytes(2) + rar._vint_bytes(0) * 1 + rar._vint_bytes(flags) + rar._vint_bytes(0) * 2
    with pytest.raises(rar.RarError):
        rar._entry5(rar._BlockV5(0, len(hdr), 0, 2, 0, 0, hdr, 2))


# ------------------------------------------------------------------ the output file


def run(server, *argv):
    return cli.main([*argv, "--proxy", "none", "-q"])


def test_extract_writes_the_file_and_leaves_nothing_beside_it(server, fixtures, tmp_path):
    out = tmp_path / "o"
    member = "payload/sub/small.bin"
    assert run(server, "extract", f"{server.base}/test.zip", member, "-o", str(out)) == 0
    assert out.read_bytes() == read(fixtures, member)
    assert os.listdir(tmp_path) == ["o"]


def test_extract_does_not_replace_a_file_unless_told_to(server, tmp_path):
    out = tmp_path / "o"
    out.write_bytes(b"mine")
    argv = ("extract", f"{server.base}/test.zip", "payload/sub/small.bin", "-o", str(out))
    assert run(server, *argv) == 3
    assert out.read_bytes() == b"mine"
    assert run(server, *argv, "--force") == 0
    assert out.read_bytes() != b"mine"


def test_a_failed_extraction_leaves_no_file(server, tmp_path, monkeypatch):
    def broken(*a, **k):
        yield b"half"
        raise ArchiveError("corrupt")

    monkeypatch.setattr(archive, "iter_member", broken)
    code = run(server, "extract", f"{server.base}/test.zip", "payload/sub/small.bin",
               "-o", str(tmp_path / "o"))
    assert code == 1
    assert os.listdir(tmp_path) == []


@pytest.mark.parametrize("name", ["test.zip", "test.tar", "test.multiblock.tar.xz"])
def test_max_fetch_holds_for_the_formats_it_used_to_ignore(server, tmp_path, name):
    argv = ["extract", f"{server.base}/{name}", "payload/file_1.txt", "-o", str(tmp_path / "o"),
            "--max-fetch", "1"]
    assert run(server, *argv) == 3
    assert os.listdir(tmp_path) == []


def test_a_limit_reached_exits_3_and_names_the_flag(server, capsys):
    assert run(server, "list", f"{server.base}/test.tar", "--max-entries", "3") == 3
    assert "--max-entries" in capsys.readouterr().err


# ------------------------------------------------------------------ rendering


def drawn(fn, *entries) -> str:
    out = io.TextIOWrapper(io.BytesIO(), encoding="utf-8", errors="strict")
    fn(entries, out)
    out.flush()
    return out.buffer.getvalue().decode()


EVIL = "docs/\x1b[2J\x1b]0;t\x07\u202egpj.\x9b1mexe\udc80\r\n"


@pytest.mark.parametrize("fn", [render.render_tree, render.render_long])
def test_a_name_cannot_drive_the_terminal(fn):
    text = drawn(fn, Entry(path=EVIL, size=1),
                 Entry(path="l", kind="symlink", linkname=EVIL))
    assert not set(text) & set("\x1b\x07\u202e\x9b\r")
    assert "\\x1b[2J" in text and "\\udc80" in text


def test_ordinary_names_are_left_alone():
    name = "Zażółć gęślą jaźń/文件 (1) – ok.txt"
    assert render.safe(name) == name


def test_a_very_deep_path_is_drawn():
    text = drawn(render.render_tree, Entry(path="/".join(["d"] * 5000) + "/f", size=1))
    assert len(text) < 2 * MIB and text.rstrip().endswith("(1 B)")


@pytest.mark.parametrize("mtime", [2.0**64, -(2.0**64), float("nan"), float("inf")])
def test_an_impossible_date_is_a_dash(mtime):
    assert "-" * 16 in drawn(render.render_long, Entry(path="f", mtime=mtime))
    json.loads(drawn(render.render_json, Entry(path="f", mtime=mtime)),
               parse_constant=lambda c: pytest.fail(f"{c} is not JSON"))


# ------------------------------------------------------------------ mutations


SEEDS = [("zip", "test.zip"), ("7z", "test.7z"), ("7z", "test.nonsolid.7z"),
         ("rar", "test.rar4.rar"), ("rar", "test.rar5.rar"), ("rar", "test.solid.rar5.rar"),
         ("tar", "test.tar"), ("tar.xz", "test.multiblock.tar.xz")]


def mutations(rng: random.Random, data: bytes, n: int):
    """Copies with a few bytes changed, mostly where the sizes and counts are."""
    for _ in range(n):
        out = bytearray(data)
        for _ in range(rng.randint(1, 3)):
            where = rng.random()
            if where < 0.45:
                at = rng.randrange(min(len(data), 600))
            elif where < 0.9:
                at = rng.randrange(max(0, len(data) - 300), len(data))
            else:
                at = rng.randrange(len(data))
            width = rng.choice([1, 1, 2, 4, 8])
            new = (rng.choice([b"\0", b"\xff", b"\x7f", b"\x80", b"\x01"]) * width
                   if rng.random() < 0.7 else rng.randbytes(width))
            out[at : at + width] = new[: len(data) - at]
        yield bytes(out)


@pytest.mark.parametrize("fmt,name", SEEDS, ids=[n for _, n in SEEDS])
def test_mutated_archives_fail_cleanly(fixtures, fmt, name):
    """Only the two documented errors come out, and nothing is asked for past the end."""
    data = read(fixtures, name)
    rng = random.Random(int(os.environ.get("RVTREE_FUZZ_SEED", "1")))
    rounds = int(os.environ.get("RVTREE_FUZZ_ROUNDS", "25"))
    for i, mutant in enumerate(mutations(rng, data, rounds)):
        transport = None
        try:
            arc, transport = opened(mutant, fmt, max_requests=2000)
            entries = list(archive.list_archive(arc, force=True, limit=100_000))
            for entry in entries[:3]:
                archive.extract(arc, entry.path)
        except (ArchiveError, TransportError):
            pass
        except Exception as exc:
            pytest.fail(f"mutation {i} of {name} escaped as {type(exc).__name__}: {exc}")
        assert transport is None or transport.past_end == 0
