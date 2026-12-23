"""The pooled transport: lane rotation, range splitting, hedging and failover.

The test that matters most here is ``test_serial_load_rotates_across_lanes``. A real
two-hour production run (``rv.log``) issued 7,540 range requests and sent every single one
of them over the same circuit, because ``tor.Transport`` hands circuits out of a
``LifoQueue`` and a sequential caller always gets the top of the stack back. Nothing in
the suite could see it: the shared ``transport`` fixture is single-circuit, and the one
test that builds four acquires them without ever releasing one. That shape is pinned here.

Lanes are direct connections rather than SOCKS proxies, which changes nothing about the
pooling, splitting or retry logic and lets all of it run offline against
``tests/rangeserver.py``.
"""

from __future__ import annotations

import threading
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from rvtree import archive
from rvtree.transport import HttpRangeFile, PooledTransport, split_spans
from rvtree.transport.pooled import (
    HEDGE_MAX_BYTES,
    MIN_SPLIT,
    Endpoint,
    Lane,
    LanePool,
    parse_endpoint,
)
from rvtree.transport.tor import RangeNotHonoured, TransportError


def _serve(fixtures, **kwargs):
    from rangeserver import RangeServer

    return RangeServer(fixtures, **kwargs)


def _ranges(server):
    """The absolute ranges the server was actually asked for."""
    return [r for r in server.requests if r.startswith("bytes=") and not r.startswith("bytes=-")]


# ----------------------------------------------------------------- lane rotation


def test_serial_load_rotates_across_lanes(pooled, server):
    """The rv.log regression: a sequential caller must not be pinned to one lane.

    Forty small reads, one at a time, over eight lanes. A LIFO pool answers all forty on
    the same lane; a round-robin cursor spreads them.
    """
    url = f"{server.base}/test.tar"
    for i in range(40):
        pooled.get_range(url, i * 4096, i * 4096 + 4095)

    counts = {lane: n for lane, n in pooled._pool.counts().items() if n}
    assert len(counts) >= 6, f"only {len(counts)} of 8 lanes were ever used: {counts}"
    busiest = max(counts.values())
    assert busiest <= sum(counts.values()) * 0.5, f"one lane served most of the work: {counts}"


def test_all_lanes_dead_still_hands_one_back():
    """OnionAccelerator's contract: a stale retry beats giving up, so never return None."""
    endpoints = [Endpoint("a", None, "ua"), Endpoint("b", None, "ua")]
    pool = LanePool([Lane(i, e, None) for i, e in enumerate(endpoints)])
    for endpoint in endpoints:
        pool.mark_dead(endpoint)
    lane = pool.acquire()
    assert lane is not None


def test_acquire_avoids_the_endpoint_that_just_failed():
    endpoints = [Endpoint("a", None, "ua"), Endpoint("b", None, "ua")]
    pool = LanePool([Lane(i, e, None) for i, e in enumerate(endpoints)])
    first = pool.acquire()
    pool.release(first)
    assert pool.acquire(exclude=first.endpoint).endpoint is not first.endpoint


def _pool(*names):
    endpoints = [Endpoint(name, None, "ua") for name in names]
    return LanePool([Lane(i, e, None) for i, e in enumerate(endpoints)]), endpoints


def test_a_retry_waits_for_a_busy_live_lane_rather_than_reusing_the_dead_one():
    """The dead daemon's lane is always the idle one, because it fails in milliseconds."""
    pool, (a, b) = _pool("a", "b")
    dead, busy = pool.acquire(), pool.acquire()
    assert (dead.endpoint, busy.endpoint) == (a, b)
    pool.mark_dead(a)
    pool.release(dead)
    threading.Timer(0.2, pool.release, args=(busy,)).start()
    started = time.monotonic()
    assert pool.acquire(exclude=a).endpoint is b
    assert time.monotonic() - started >= 0.15


def test_a_parked_endpoint_is_let_back_in_and_waits_longer_each_time(monkeypatch):
    now = [100.0]
    monkeypatch.setattr("rvtree.transport.pooled.time.monotonic", lambda: now[0])
    pool, (a, b) = _pool("a", "b")
    waits = []
    for _ in range(4):
        pool.mark_dead(a)
        pool.mark_dead(a)                   # a second lane reporting the same incident
        waits.append(pool._parked["a"][0] - now[0])
        now[0] += waits[-1]
        assert not pool._is_parked("a")
    assert waits == [1.0, 2.0, 4.0, 8.0]
    pool.mark_alive(a)
    pool.mark_dead(a)
    assert pool._parked["a"][0] - now[0] == 1.0, "a success starts the count again"


def test_a_patient_caller_waits_for_a_parking_to_end():
    pool, (a,) = _pool("a")
    pool.mark_dead(a)
    started = time.monotonic()
    assert pool.acquire(patient=True).endpoint is a
    assert 0.8 <= time.monotonic() - started < 3


def test_several_endpoints_can_be_excluded_at_once():
    pool, (a, b, c) = _pool("a", "b", "c")
    for _ in range(4):
        lane = pool.acquire(exclude={"a", "b"})
        assert lane.endpoint is c
        pool.release(lane)


def test_try_acquire_returns_none_when_every_lane_is_busy():
    """The property hedging and splitting lean on to stay opportunistic."""
    pool = LanePool([Lane(0, Endpoint("a", None, "ua"), None)])
    held = pool.acquire()
    assert pool.try_acquire() is None
    pool.release(held)
    assert pool.try_acquire() is not None


# ----------------------------------------------------------------- splitting


@pytest.mark.parametrize(
    "want,lanes,expected",
    [
        (4095, 8, 1),           # below the floor: never split
        (MIN_SPLIT, 8, 1),      # exactly one chunk's worth
        (MIN_SPLIT * 3 + 512, 8, 3),
        (MIN_SPLIT * 8, 8, 8),
        (MIN_SPLIT * 32, 8, 8),  # capped by lanes, not by size
        (MIN_SPLIT * 4, 1, 1),   # capped by lanes when there is only one
    ],
)
def test_split_uses_onionaccelerators_formula(want, lanes, expected):
    """``n = min(lanes, max(1, want // MIN_SPLIT))``, straight out of partial_download_file."""
    spans = split_spans(0, want - 1, lanes)
    assert len(spans) == expected


def test_split_spans_are_contiguous_and_cover_the_range():
    spans = split_spans(100, 100 + MIN_SPLIT * 8 - 1, 8)
    assert spans[0][0] == 100
    assert spans[-1][1] == 100 + MIN_SPLIT * 8 - 1
    assert all(spans[i][1] + 1 == spans[i + 1][0] for i in range(len(spans) - 1))


def test_a_large_range_is_split_across_lanes(pooled, server):
    url = f"{server.base}/test.multiblock.tar.xz"
    server.requests.clear()
    blob = pooled.get_range(url, 0, 4 * MIN_SPLIT - 1)
    assert len(blob) == 4 * MIN_SPLIT
    assert len(_ranges(server)) == 4, _ranges(server)


def test_a_split_range_is_byte_identical_to_a_serial_one(pooled, transport, server):
    url = f"{server.base}/test.multiblock.tar.xz"
    want = (0, 6 * MIN_SPLIT + 4321)
    assert pooled.get_range(url, *want) == transport.get_range(url, *want)


def test_small_ranges_are_never_split(pooled, server):
    """The rv.log workload is 4 KiB reads; splitting them would only add round trips."""
    server.requests.clear()
    pooled.get_range(f"{server.base}/test.tar", 0, 4095)
    assert len({r for r in _ranges(server)}) == 1


# ----------------------------------------------------------------- hedging


def test_small_ranges_are_hedged_across_endpoints(server):
    """A small range enlists several endpoints, and the first answer is taken.

    Asserted on lanes enlisted rather than on requests observed. The copies are checked
    out synchronously before any of them is submitted, whereas how many actually reach the
    server is a race: against a loopback server the winner often lands before a sibling is
    scheduled, and the executor then cancels it. That cancellation is exactly what should
    happen in production — it just makes request counting a coin toss here.
    """
    t = PooledTransport(endpoints=["direct"] * 4, hedge=3)
    try:
        before = sum(t._pool.counts().values())
        server.requests.clear()
        blob = t.get_range(f"{server.base}/test.tar", 0, 4095)
        assert len(blob) == 4096
        assert sum(t._pool.counts().values()) - before == 3
        assert set(_ranges(server)) == {"bytes=0-4095"}
    finally:
        t.close()


def test_hedging_needs_more_than_one_daemon(server):
    """Lanes on one daemon queue behind one process, so racing them races nothing.

    Measured against a real Tor client: eight lanes on a single daemon made a listing
    *slower* than one, because every duplicate paid a fresh circuit setup to reach the
    same bottleneck.
    """
    t = PooledTransport(endpoints=None, circuits_per_endpoint=8, hedge=3)
    try:
        assert t.lanes == 8 and t.daemons == 1
        server.requests.clear()
        t.get_range(f"{server.base}/test.tar", 0, 4095)
        assert len(_ranges(server)) == 1
    finally:
        t.close()


def test_hedged_bytes_are_the_right_bytes(server, fixtures):
    t = PooledTransport(endpoints=["direct"] * 4, hedge=3)
    try:
        blob = t.get_range(f"{server.base}/test.tar", 512, 512 + 2047)
        with open(f"{fixtures}/test.tar", "rb") as fh:
            fh.seek(512)
            assert blob == fh.read(2048)
    finally:
        t.close()


def test_bulk_ranges_are_never_hedged(pooled, server):
    """A duplicated 4 KiB header is free; a duplicated multi-megabyte block is not."""
    server.requests.clear()
    pooled.get_range(f"{server.base}/test.multiblock.tar.xz", 0, 2 * MIN_SPLIT - 1)
    asked = _ranges(server)
    assert len(asked) == len(set(asked)), f"a bulk read was duplicated: {asked}"


def test_hedging_disables_itself_when_the_pool_is_busy(server, fixtures):
    """Spare capacity only. Under parallel walkers every lane is taken, and that is the
    right place for the budget to go: a walker multiplies throughput, a hedge trims a tail.
    """
    t = PooledTransport(endpoints=["direct"] * 4, hedge=3)
    try:
        held = [t._pool.acquire() for _ in range(3)]
        server.requests.clear()
        t.get_range(f"{server.base}/test.tar", 0, 4095)
        assert len(_ranges(server)) == 1
        for lane in held:
            t._pool.release(lane)
    finally:
        t.close()


def test_hedge_ceiling_is_below_the_split_floor():
    """The three regimes must not overlap, or a read could be hedged *and* split."""
    assert HEDGE_MAX_BYTES < MIN_SPLIT


# ----------------------------------------------------------------- batch fetch


def test_get_ranges_returns_spans_in_the_order_asked(pooled, server, fixtures):
    url = f"{server.base}/test.tar"
    spans = [(i * 100_000, i * 100_000 + 999) for i in range(12)]
    blobs = pooled.get_ranges(url, spans)
    assert len(blobs) == 12
    with open(f"{fixtures}/test.tar", "rb") as fh:
        for blob, (lo, hi) in zip(blobs, spans):
            fh.seek(lo)
            assert blob == fh.read(hi - lo + 1)


# ----------------------------------------------------------------- range discipline


@pytest.mark.parametrize(
    "name", ["test.zip", "test.7z", "test.multiblock.tar.xz", "test.tar", "test.rar5.rar"]
)
def test_never_sends_a_suffix_range(pooled, server, name):
    arc = archive.open_archive(pooled, f"{server.base}/{name}")
    list(archive.list_archive(arc, segments=4))
    suffixes = [r for r in server.requests if r.startswith("bytes=-")]
    assert suffixes == [], f"emitted suffix ranges: {suffixes}"


def test_a_200_to_a_sub_range_aborts_before_the_body(fixtures):
    """A server ignoring Range means the whole entity is coming — on every span at once."""
    with _serve(fixtures, ignore_ranges=True) as srv:
        t = PooledTransport(endpoints=None, circuits_per_endpoint=8, retries=1)
        try:
            with pytest.raises(RangeNotHonoured):
                fp = HttpRangeFile(t, f"{srv.base}/test.zip")
                fp.pread(0, 16)
        finally:
            t.close()


def test_a_wrong_content_range_is_rejected(pooled, server, monkeypatch):
    from rvtree.transport import pooled as pooled_mod

    def liar(value, start, end):
        raise TransportError("Content-Range did not match")

    monkeypatch.setattr(pooled_mod, "_validate_content_range", liar)
    with pytest.raises(TransportError):
        pooled.get_range(f"{server.base}/test.tar", 0, 4 * MIN_SPLIT - 1)


# ----------------------------------------------------------------- endpoints


def test_endpoint_specs_are_parsed_the_way_onionaccelerator_writes_them():
    assert parse_endpoint("127.0.0.1:5000") == "socks5h://127.0.0.1:5000"
    assert parse_endpoint("[::1]:9050") == "socks5h://[::1]:9050"
    assert parse_endpoint("socks5h://host:9050") == "socks5h://host:9050"
    for direct in (None, "", "none", "direct"):
        assert parse_endpoint(direct) is None


def test_socks5_is_refused_because_it_leaks_dns():
    with pytest.raises(TransportError, match="socks5h"):
        parse_endpoint("socks5://127.0.0.1:9150")
    with pytest.raises(TransportError, match="socks5h"):
        PooledTransport(endpoints=["socks5://127.0.0.1:9150"])


def test_a_malformed_endpoint_says_so():
    with pytest.raises(TransportError, match="host:port"):
        parse_endpoint("not-an-endpoint")


def test_each_endpoint_keeps_one_user_agent_for_the_whole_run():
    """One daemon is one identity to the far end; rotating mid-circuit is a fingerprint."""
    t = PooledTransport(endpoints=["direct", "direct"], user_agents=["UA-A", "UA-B"])
    try:
        assert t.daemons == 2
        agents = {lane.endpoint.user_agent for lane in t._pool._lanes}
        assert agents == {"UA-A", "UA-B"}
        for lane in t._pool._lanes:
            assert lane.circuit.session.headers["User-Agent"] == lane.endpoint.user_agent
    finally:
        t.close()


def test_ipv6_endpoints_keep_their_brackets_through_circuit_isolation():
    """urlsplit drops them, and 'rv0:abcd@::1:9050' is an address no SOCKS client parses."""
    t = PooledTransport(endpoints=["[::1]:9050"])
    try:
        assert "[::1]:9050" in t._pool._lanes[0].circuit.session.proxies["http"]
    finally:
        t.close()


# ----------------------------------------------------------------- failover


def test_a_dead_endpoint_is_parked_and_the_retry_lands_elsewhere(server):
    """One endpoint points at a closed port; the fetch must still succeed on the other.

    Hedging is off here so the request takes the plain path and the failover is the thing
    under test rather than a race between two copies.
    """
    t = PooledTransport(endpoints=["127.0.0.1:1", "direct"], retries=3, hedge=1)
    try:
        assert len(t.get_range(f"{server.base}/test.tar", 0, 511)) == 512
        assert "socks5h://127.0.0.1:1" in t._pool._parked
    finally:
        t.close()


def test_hedging_still_answers_when_one_endpoint_is_dead(server):
    t = PooledTransport(endpoints=["127.0.0.1:1", "direct"], retries=3, hedge=2)
    try:
        assert len(t.get_range(f"{server.base}/test.tar", 0, 511)) == 512
    finally:
        t.close()


# ----------------------------------------------------------------- accounting


def test_throughput_is_wall_clock_not_the_sum_of_each_request(pooled, server):
    """``SingleBlockWarning`` turns this number into "about N days".

    Summing per-request seconds across parallel lanes reports several times more transfer
    time than actually elapsed, so the estimate that decides whether a caller starts a
    multi-hour job would be badly wrong. Busy-time accounting cannot exceed the wall clock,
    which is the invariant asserted here — and the one the old formula fails.
    """
    url = f"{server.base}/test.multiblock.tar.xz"
    start = time.monotonic()
    pooled.get_range(url, 0, 8 * MIN_SPLIT - 1)
    elapsed = time.monotonic() - start
    assert pooled.seconds_transferring <= elapsed + 0.05
    assert pooled.throughput > 0


def test_a_capability_probe_is_not_counted_as_a_range_request(pooled, server):
    """``requests_made`` is what the listing summary is stated in; keep it to real ranges."""
    pooled.head_like(f"{server.base}/test.zip")
    assert pooled.requests_made == 0


# ----------------------------------------------------------------- concurrency


def test_prefetch_over_the_fetch_pool_does_not_deadlock(pooled, server):
    """The xz prefetch executor submits work that submits work to the transport's pool.

    Two distinct executors and one direction, so there is no cycle — but this is the
    arrangement that would hang if a lane were ever held across a wait, so it is pinned.
    """
    arc = archive.open_archive(pooled, f"{server.base}/test.multiblock.tar.xz")
    with ThreadPoolExecutor(max_workers=1) as runner:
        future = runner.submit(lambda: list(archive.list_archive(arc, circuits=4)))
        entries = future.result(timeout=120)
    assert len(entries) == 14


def test_many_threads_can_share_one_pool(pooled, server, fixtures):
    url = f"{server.base}/test.tar"
    errors: list[Exception] = []

    def read(i):
        try:
            assert len(pooled.get_range(url, i * 8192, i * 8192 + 8191)) == 8192
        except Exception as exc:  # noqa: BLE001 - the assertion is that there are none
            errors.append(exc)

    threads = [threading.Thread(target=read, args=(i,)) for i in range(24)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert not errors


# ----------------------------------------------------------------- a late request is raced


class _Trickle:
    """A TCP relay in front of the range server that lets a body through drop by drop.

    That is what a bad circuit does: every read arrives well inside the read timeout, so
    nothing ever fails, and the whole is still many times slower than its peers.
    """

    def __init__(self, port, first=2048, step=1024, pause=0.1):
        import socket

        self.up, self.first, self.step, self.pause = port, first, step, pause
        self.hits, self.closed = 0, threading.Event()
        self.sock = socket.create_server(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn):
        import socket

        with conn, socket.create_connection(("127.0.0.1", self.up)) as up:
            while request := conn.recv(65536):
                self.hits += 1
                up.sendall(request)
                n = self.first
                try:
                    while data := up.recv(n):
                        conn.sendall(data)
                        n = self.step
                        if self.closed.wait(self.pause):
                            return
                except OSError:
                    return


@pytest.fixture
def slow_lane(server, monkeypatch):
    """Three daemons, of which the first trickles. Lanes differ only in where they connect."""
    from rvtree.transport import gate, pooled as module

    relay = _Trickle(server.port)
    t = PooledTransport(endpoints=["direct"] * 3, hedge=1)
    bad = t._pool._lanes[0]
    first = bad.circuit
    real = gate.get

    def get(session, url, **kwargs):
        if session is first.session:
            url = url.replace(f":{server.port}/", f":{relay.port}/")
        return real(session, url, **kwargs)

    monkeypatch.setattr(module.gate, "get", get)
    monkeypatch.setattr(module, "RACE_FLOOR", 0.3)
    monkeypatch.setattr(module, "RACE_BLIND", 0.6)
    monkeypatch.setattr(module, "RACE_TICK", 0.02)
    yield t, relay, first
    relay.closed.set()
    relay.sock.close()
    t.close()


def _all_lanes_come_back(t, within=5.0):
    deadline = time.monotonic() + within
    while len(t._pool._free) < t.lanes and time.monotonic() < deadline:
        time.sleep(0.01)
    return len(t._pool._free) == t.lanes


def test_a_trickling_split_piece_is_raced_and_the_bytes_are_right(slow_lane, server, fixtures):
    t, relay, first = slow_lane
    want = 3 * MIN_SPLIT
    with open(f"{fixtures}/test.multiblock.tar.xz", "rb") as fh:
        expected = fh.read(want)
    assert len(expected) == want
    began = time.monotonic()
    assert t.get_range(f"{server.base}/test.multiblock.tar.xz", 0, want - 1) == expected
    assert time.monotonic() - began < 5     # alone, that lane would need over 100 s
    assert relay.hits == 1
    assert t._pool._lanes[0].circuit is not first, "the slow circuit is still in the pool"
    assert _all_lanes_come_back(t)


def test_a_late_small_request_is_raced_before_there_are_peers_to_compare(slow_lane, server):
    t, relay, _ = slow_lane
    began = time.monotonic()
    assert len(t.get_range(f"{server.base}/test.multiblock.tar.xz", 0, 199_999)) == 200_000
    assert 0.5 < time.monotonic() - began < 5
    assert relay.hits == 1 and _all_lanes_come_back(t)


def test_a_late_request_with_no_idle_lane_is_left_alone(slow_lane, server):
    t, relay, first = slow_lane
    relay.step = 8192
    lane = t._pool._pick(0, frozenset())
    assert lane.index == 0
    held = [t._pool.acquire(), t._pool.acquire()]
    server.requests.clear()
    body = t._raced(f"{server.base}/test.tar", 0, 65_535, lane, threading.Event())
    assert len(body) == 65_536 and len(_ranges(server)) == 1
    assert t._pool._lanes[0].circuit is first
    for other in held:
        t._pool.release(other)
    assert _all_lanes_come_back(t)


def test_requests_that_are_all_equally_slow_are_not_raced(server, monkeypatch):
    from rvtree.transport import gate

    real = gate.get
    monkeypatch.setattr("rvtree.transport.pooled.RACE_FLOOR", 0.1)

    def get(session, url, **kwargs):
        time.sleep(0.4)
        return real(session, url, **kwargs)

    monkeypatch.setattr("rvtree.transport.pooled.gate.get", get)
    t = PooledTransport(endpoints=["direct"] * 3, hedge=1)
    try:
        for i in range(6):
            t.get_range(f"{server.base}/test.multiblock.tar.xz", i * 100_000, i * 100_000 + 99_999)
        assert t.requests_made == 6
    finally:
        t.close()


def test_when_the_racing_copy_fails_the_late_one_may_still_finish(slow_lane, server, monkeypatch):
    t, relay, first = slow_lane
    relay.step = 16_384
    real = t._one_request

    def only_the_slow_one(url, start, end, lane, abort, timeout=None):
        if lane.index:
            raise TransportError("this copy failed")
        return real(url, start, end, lane, abort, timeout)

    monkeypatch.setattr(t, "_one_request", only_the_slow_one)
    lane = t._pool._pick(0, frozenset())
    body = t._raced(f"{server.base}/test.multiblock.tar.xz", 0, 199_999, lane, threading.Event())
    assert len(body) == 200_000
    assert t._pool._lanes[0].circuit is first and _all_lanes_come_back(t)


def test_when_the_second_copy_is_late_too_a_third_one_goes_out(slow_lane, server, monkeypatch):
    t, _, _ = slow_lane
    real = t._one_request

    def only_the_third(url, start, end, lane, abort, timeout=None):
        if lane.index == 1:
            while not abort.is_set():
                time.sleep(0.01)
            raise TransportError("abandoned")
        return real(url, start, end, lane, abort, timeout)

    monkeypatch.setattr(t, "_one_request", only_the_third)
    lane = t._pool._pick(0, frozenset())
    assert lane.index == 0
    body = t._raced(f"{server.base}/test.multiblock.tar.xz", 0, 199_999, lane, threading.Event())
    assert len(body) == 200_000 and _all_lanes_come_back(t)


def test_racing_under_load_never_hands_one_lane_to_two_callers(server, fixtures, monkeypatch):
    """Everything counts as late here, so copies finish and are dropped at the same moment."""
    from rvtree.transport import pooled as module

    monkeypatch.setattr(module, "RACE_FLOOR", 0.0)
    monkeypatch.setattr(module, "RACE_FACTOR", 0.0)
    monkeypatch.setattr(module, "RACE_TICK", 0.0005)
    t = PooledTransport(endpoints=["direct"] * 6, hedge=1)
    released = t._pool.release

    def release(lane):
        assert lane.index not in t._pool._free, f"lane {lane.index} was released twice"
        released(lane)

    monkeypatch.setattr(t._pool, "release", release)
    with open(f"{fixtures}/test.multiblock.tar.xz", "rb") as fh:
        whole = fh.read()
    try:
        with ThreadPoolExecutor(4) as ex:
            spans = [(i * 7919 % 900_000, 150_000) for i in range(200)]
            for (at, n), body in zip(spans, ex.map(
                lambda s: t.get_range(f"{server.base}/test.multiblock.tar.xz", s[0], s[0] + s[1] - 1),
                spans,
            )):
                assert body == whole[at : at + n]
        assert t.requests_made > 200, "nothing was raced"
        assert _all_lanes_come_back(t)
    finally:
        t.close()


# ----------------------------------------------------------------- letting go


@pytest.mark.parametrize("silent", [False, True])
@pytest.mark.parametrize("endpoints, circuits", [(4, 1), (1, 4)])
def test_close_releases_every_thread_still_fetching(
    server, monkeypatch, endpoints, circuits, silent
):
    """A program that had its answer used to sit for minutes on a prefetch it had dropped.

    Lanes checked out for work that never started were lost, and the next prefetch then
    waited out ``LANE_WAIT_TIMEOUT`` for one, on a thread the interpreter joins at exit.
    """
    from rvtree.transport import gate

    hold = threading.Event()
    real = gate.get

    def get(session, url, **kwargs):
        hold.wait(30 if silent else 0.3)
        return real(session, url, **kwargs)

    monkeypatch.setattr("rvtree.transport.pooled.gate.get", get)
    t = PooledTransport(
        endpoints=["direct"] * endpoints, circuits_per_endpoint=circuits, hedge=1
    )
    url = f"{server.base}/test.multiblock.tar.xz"
    outcomes = []

    def prefetch():
        for _ in range(3):
            try:
                t.get_range(url, 0, 3 * MIN_SPLIT - 1)
                outcomes.append("whole")
            except Exception as exc:  # noqa: BLE001 - which one is the point
                outcomes.append(exc)

    threads = [threading.Thread(target=prefetch, daemon=True) for _ in range(3)]
    for thread in threads:
        thread.start()
    time.sleep(0.45)
    began = time.monotonic()
    t.close()
    for thread in threads:
        thread.join(5)
    assert not any(thread.is_alive() for thread in threads)
    assert time.monotonic() - began < 3
    assert len(outcomes) == 9
    hold.set()
    assert _all_lanes_come_back(t)


def test_a_closed_pool_turns_waiters_away_at_once():
    pool = LanePool([Lane(0, Endpoint("a", None, "ua"), None)])
    pool.acquire()
    threading.Timer(0.1, pool.close).start()
    began = time.monotonic()
    with pytest.raises(TransportError, match="closed"):
        pool.acquire()
    assert time.monotonic() - began < 2
    assert pool.try_acquire() is None


@pytest.mark.parametrize("call", ["split", "ranges", "plain", "hedge", "head"])
def test_close_wakes_a_caller_whose_requests_get_no_answer(server, monkeypatch, call):
    hold = threading.Event()
    monkeypatch.setattr(
        "rvtree.transport.pooled.gate.get", lambda *a, **k: hold.wait(30) and 1 / 0)
    t = PooledTransport(endpoints=["direct"] * 4)
    url = f"{server.base}/test.multiblock.tar.xz"
    calls = {
        "split": lambda: t.get_range(url, 0, 4 * MIN_SPLIT - 1),
        "ranges": lambda: t.get_ranges(url, [(i * 1000, i * 1000 + 999) for i in range(9)]),
        "plain": lambda: t.get_range(url, 0, 199_999),
        "hedge": lambda: t.get_range(url, 0, 4095),
        "head": lambda: t.head_like(url),
    }
    outcome = []

    def caller():
        try:
            calls[call]()
        except Exception as exc:  # noqa: BLE001 - checked below
            outcome.append(exc)

    thread = threading.Thread(target=caller, daemon=True)
    thread.start()
    time.sleep(0.3)
    t.close()
    thread.join(3)
    alive = thread.is_alive()
    hold.set()
    assert not alive
    assert isinstance(outcome[0], TransportError)
    assert _all_lanes_come_back(t)


@pytest.mark.parametrize("silent", [False, True])
def test_the_program_ends_with_prefetches_still_in_flight(server, silent):
    """The whole of it, in a real interpreter: that is where the threads are joined.

    It used to stay for good, because pieces cancelled in a queue were never reported to
    the prefetch that waited for them.
    """
    import os
    import subprocess
    import sys

    code = f"""
import threading, time
from concurrent.futures import ThreadPoolExecutor
from rvtree.transport import PooledTransport, gate
real = gate.get
def get(*a, **k):
    time.sleep(60 if {silent} else 0.2)
    return real(*a, **k)
gate.get = get
t = PooledTransport(endpoints=["direct"] * 8)
ahead = ThreadPoolExecutor(8)       # as the xz reader does
for i in range(16):
    ahead.submit(t.get_range, "{server.base}/test.multiblock.tar.xz", 0, 4 * 1048576 - 1)
    ahead.submit(t.get_range, "{server.base}/test.multiblock.tar.xz", 0, 4095)
time.sleep(0.5)
ahead.shutdown(wait=False)
t.close()
"""
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    began = time.monotonic()
    subprocess.run([sys.executable, "-c", code], cwd=root, timeout=30, check=True,
                   stderr=subprocess.DEVNULL)
    assert time.monotonic() - began < 15


def test_get_ranges_reports_what_went_wrong_and_not_that_it_stopped(server, monkeypatch):
    t = PooledTransport(endpoints=["direct"] * 4, hedge=1, retries=1)
    real = t._one_request

    def one(url, start, end, lane, abort, timeout=None):
        if start == 5000:
            raise TransportError("the fifth is broken")
        return real(url, start, end, lane, abort, timeout)

    monkeypatch.setattr(t, "_one_request", one)
    spans = [(i * 1000, i * 1000 + 999) for i in range(40)]
    try:
        with pytest.raises(TransportError, match="the fifth is broken"):
            t.get_ranges(f"{server.base}/test.tar", spans)
        assert _all_lanes_come_back(t)
    finally:
        t.close()


@pytest.mark.parametrize("elapsed, got, late", [
    (2, 0, False),          # under the floor, whatever it is doing
    (9, 500_000, False),    # slow, but peers have not finished in this time either
    (12, 0, True),          # nothing at all, and by now they would have
    (12, 200_000, True),    # heading for 60 s where peers need 10
    (12, 500_000, False),   # heading for 24 s
    (50, 900_000, False),   # far too slow, but a fresh copy would arrive second
    (50, 700_000, True),
])
def test_late_is_judged_by_where_a_request_is_heading(elapsed, got, late):
    from rvtree.transport.pooled import _Attempt

    t = PooledTransport(endpoints=["direct"] * 2)
    t._bulk.extend([10 / 1_000_000] * 5)        # peers: a million bytes in ten seconds
    attempt = _Attempt(t._pool._lanes[0], threading.Event())
    attempt.started = time.monotonic() - elapsed
    attempt.received = got
    assert t._is_late(attempt, 1_000_000) is late
    t.close()
