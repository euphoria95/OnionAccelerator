"""Damaged archives through both implementations: do they agree on every one?

    rvtree_hostile.py RVTREE_RS [ROUNDS [SEED [NAME#I ...]]]

Copies of the reference's fixtures with a few bytes changed, mostly where the sizes and
counts are, are served from memory on 127.0.0.1. Each is listed, and one member extracted,
by the Python reference and by the port. Exit code and output must match; a port that dies
on a signal or a panic fails whatever the reference did. Wording may differ, and is counted.
Prints one line per difference and exits 1 if there was any.
"""

import collections
import concurrent.futures as cf
import http.server
import json
import os
import random
import re
import subprocess
import sys
import tempfile
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
RV = os.path.join(os.environ["OA_REFERENCE"], "remote_viewer")
sys.path.insert(0, os.path.join(RV, "tests"))
sys.path.insert(0, RV)
from test_hostile import SEEDS, mutations  # noqa: E402  the same damage the reference is tested with

FILES = {}
LIMITS = ["--proxy", "none", "-q", "--max-requests", "2000", "--max-output", "64", "--retries", "1"]


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        data = FILES[self.path]
        m = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("Range", ""))
        lo, hi = (int(m[1]), min(int(m[2]), len(data) - 1)) if m else (0, len(data) - 1)
        if lo > hi:
            self.send_response(416)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.send_response(206 if m else 200)
        if m:
            self.send_header("Content-Range", f"bytes {lo}-{hi}/{len(data)}")
        self.send_header("Content-Length", str(hi - lo + 1))
        self.end_headers()
        self.wfile.write(data[lo : hi + 1])


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass                    # a client that gave up on a damaged file hangs up; that is fine


def run(cmd, *args):
    env = dict(os.environ, PYTHONPATH=RV, PYTHONDONTWRITEBYTECODE="1")
    try:
        p = subprocess.run([*cmd, *args, *LIMITS], capture_output=True, timeout=120, env=env)
        return p.returncode, p.stdout, p.stderr.decode("utf-8", "replace").strip()
    except subprocess.TimeoutExpired:
        return "timeout", b"", ""


def first_difference(a, b):
    a, b = (a or b"").splitlines(), (b or b"").splitlines()
    for x, y in zip(a + [b"<end>"], b + [b"<end>"]):
        if x != y:
            return f"\n        py> {x[:300]!r}\n        rs> {y[:300]!r}"
    return ""


def case(rs, base, fmt, name, i):
    """(differences, outcome, wording differs) for one damaged file."""
    url = f"{base}/{name}/{i}"
    py_cmd = [sys.executable, "-m", "rvtree"]
    found, words = [], 0
    extra = ["--archive-type", fmt, "-f", "ndjson", "--force", "--limit", "100000"]
    py, rsr = run(py_cmd, "list", url, *extra), run([rs], "list", url, *extra)
    pairs = [("list", py, rsr)]
    members = [json.loads(line)["path"] for line in py[1].splitlines()[:40]
               if json.loads(line)["kind"] == "file"]
    members = [m for m in members if "\0" not in m]     # no command line can name those
    if members:
        with tempfile.TemporaryDirectory() as tmp:
            got = []
            for who, cmd in (("py", py_cmd), ("rs", [rs])):
                out = os.path.join(tmp, who)
                code, _, err = run(cmd, "extract", url, members[0], "--archive-type", fmt,
                                   "--force", "-o", out)
                got.append((code, open(out, "rb").read() if os.path.exists(out) else None,
                            err.replace(out, "OUT")))
            pairs.append((f"extract {members[0]!r}", *got))
    for what, a, b in pairs:
        if b[0] not in (0, 1, 2, 3, 4) or "panicked" in b[2]:
            found.append(f"{what}: the port died: {b[0]} {b[2][-200:]}")
        elif a[:2] != b[:2]:
            found.append(f"{what}: exit py={a[0]} rs={b[0]}, output {'same' if a[1] == b[1] else 'differs'}"
                         f"\n        py: {a[2][-220:]}\n        rs: {b[2][-220:]}"
                         + first_difference(a[1], b[1]))
        words += a[2] != b[2]
    return found, py[0], words


def main():
    rs, rounds = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 25
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    jobs = []
    for fmt, name in SEEDS:
        with open(os.path.join(RV, "tests", "fixtures", name), "rb") as fh:
            data = fh.read()
        for i, mutant in enumerate(mutations(random.Random(seed), data, rounds)):
            FILES[f"/{name}/{i}"] = mutant
            if len(sys.argv) < 5 or f"{name}#{i}" in sys.argv[4:]:
                jobs.append((fmt, name, i))
    server = Server(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    bad, words, outcomes = 0, 0, collections.Counter()
    with cf.ThreadPoolExecutor(max(2, (os.cpu_count() or 4) // 2)) as pool:
        for job, (found, outcome, w) in zip(jobs, pool.map(lambda j: case(rs, base, *j), jobs)):
            outcomes[outcome] += 1
            words += w
            for line in found:
                bad += 1
                print(f"DIFF  {job[1]} #{job[2]} seed {seed}: {line}")
    print(f"hostile: {len(jobs)} damaged files, reference exits {dict(outcomes)}, "
          f"{bad} differences, {words} differ in wording only or as well")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
