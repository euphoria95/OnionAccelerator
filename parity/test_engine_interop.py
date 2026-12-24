"""A transfer begun by one engine and finished by the other, in both directions.

Run through parity/engine_shim (see oa_parity.sh): `engine` is the port there and
`reference_engine` is Python's. The journal, the scratch file and the custody record are
the contract between them.
"""

import json
import os
import re

import pytest

from faultserver import Drop, FaultServer, PatternSource, Stall
from oacore import engine, reference_engine

PIECE = 256 * 1024
NAME = "dump.bin"
ENGINES = {"rust": engine, "python": reference_engine}


def run(which, server, out, *, name=NAME, endpoints=(None,) * 4, sink=None, progress=None,
        **config):
    settings = dict(piece_size=PIECE, retries=2, timeout=(3, 3))
    settings.update(config)
    downloader = which.Downloader(list(endpoints), config=which.EngineConfig(**settings),
                                  user_agents=["ua"], job_id="job-1", sink=sink,
                                  progress=progress)
    try:
        return downloader.download(server.url(name), str(out))
    finally:
        downloader.close()


@pytest.fixture
def source():
    return PatternSource(12 * PIECE + 12345, seed=7)


def blurred(text):
    """What two runs cannot share: the clock, and which lane did what."""
    text = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", "TIME", text)
    text = re.sub(r'("(?:lane|attempts)": ?)\d+', r"\1N", text)
    return re.sub(r"direct#\d", "direct#N", text)


def test_the_reference_is_the_reference_and_the_port_is_the_port():
    assert engine.__file__.endswith("rust_engine.py")
    assert reference_engine.__file__.endswith(os.path.join("oacore", "engine.py"))


@pytest.mark.parametrize("first,second", [("python", "rust"), ("rust", "python")])
def test_one_engine_finishes_what_the_other_began(tmp_path, source, first, second):
    out = tmp_path / "zażółć got.bin"
    with FaultServer({NAME: source}) as server:
        server.faults.append(lambda r: Drop(after=0) if r.start == 6 * PIECE else None)
        begun = run(ENGINES[first], server, out)
        assert not begun.ok and begun.pieces_done >= 3
        server.faults.clear()
        mark = len(server.log)
        done = run(ENGINES[second], server, out)
        fetched = {r.start for r in server.log[mark:] if r.start is not None}
    assert done.ok and out.read_bytes() == source.read(0, source.size)
    assert done.pieces_resumed == begun.pieces_done
    assert len(fetched) == 13 - done.pieces_resumed, "a finished piece was fetched again"
    record = json.loads(open(f"{out}.oa.json", encoding="utf-8").read())
    assert record["resumed_pieces"] == begun.pieces_done


def test_both_write_the_same_journal_and_the_same_record(tmp_path, source):
    journals, records, events = {}, {}, {}
    for name, which in ENGINES.items():
        where = tmp_path / name
        where.mkdir()
        out = where / 'zażółć "got".bin'
        seen = []
        with FaultServer({NAME: source}) as server:
            server.faults.append(lambda r: Drop(after=0) if r.start == 12 * PIECE else None)
            assert not run(which, server, out, retries=1, endpoints=(None,),
                           sink=lambda kind, data: seen.append(kind)).ok
            port = str(server.port) if hasattr(server, "port") else server.url("").split(":")[2].strip("/")

            def blur(text, port=port, where=str(where)):
                return blurred(text).replace(port, "PORT").replace(where, "DIR")
            journals[name] = blur(open(f"{out}.oa-state", encoding="utf-8").read())
            server.faults.clear()
            assert run(which, server, out, endpoints=(None,)).ok
            records[name] = blur(open(f"{out}.oa.json", encoding="utf-8").read())
            modes = {oct(os.stat(p).st_mode) for p in (out, f"{out}.oa.json")}
            assert modes == {"0o100644"}
        events[name] = seen
    # The reason in the last line is the HTTP library's wording; everything else is ours.
    reason = re.compile(r'"reason": ?"(?:[^"\\]|\\.)*"')
    assert reason.sub("REASON", journals["rust"]) == reason.sub("REASON", journals["python"])
    assert records["rust"] == records["python"]
    assert events["rust"] == events["python"]


def test_requests_carry_the_same_headers(tmp_path, source):
    seen = {}
    for name, which in ENGINES.items():
        with FaultServer({NAME: source}) as server:
            assert run(which, server, tmp_path / name, endpoints=(None,)).ok
            seen[name] = [(r.method, r.start, r.end if hasattr(r, "end") else None, r.if_range, r.ua)
                          for r in server.log]
    assert seen["rust"] == seen["python"]


def test_progress_adds_up_to_the_file_whatever_was_thrown_away(tmp_path, source):
    moved = []
    with FaultServer({NAME: source}) as server:
        server.faults.append(lambda r: Drop(after=70_000) if r.n % 4 == 0 else None)
        assert run(engine, server, tmp_path / "got.bin", retries=6, progress=moved.append).ok
    assert sum(moved) == source.size


def test_a_stalled_lane_does_not_hold_up_the_end(tmp_path, source):
    """The last piece is raced; the attempt it beat may sit in its read for a long time."""
    import time
    stalled = []

    def stall_one(r):
        if r.start == 5 * PIECE and not stalled:
            stalled.append(r)
            return Stall(after=10, seconds=20)
    with FaultServer({NAME: source}) as server:
        server.faults.append(stall_one)
        started = time.monotonic()
        result = run(engine, server, tmp_path / "got.bin", timeout=(20, 20), race_floor=0.3)
        assert result.ok and stalled and time.monotonic() - started < 6
