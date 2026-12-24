"""One local server for rvtree_parity.sh, from the reference suite's own test servers.

    servers.py KIND ROOT OUT

KIND is plain | rangeless | gate | gate_ranges | socks. Writes the server's address to
OUT and serves until killed. One server per process: rangeserver and gateserver keep
their settings in a class-level Config, so two in one process would share them.

For socks (two SOCKS5 servers), SIGUSR1 writes each server's connection count per
credential to OUT + ".stats" as JSON and clears them, so each run is measured alone.

Nothing here reaches the network: every server binds 127.0.0.1.
"""

import json
import os
import signal
import sys
import time
from contextlib import ExitStack
from pathlib import Path

REPO = Path(os.environ["OA_REFERENCE"])
sys.path.insert(0, str(REPO / "remote_viewer" / "tests"))
sys.path.insert(0, str(REPO / "tests"))

from gateserver import GateServer  # noqa: E402
from rangeserver import RangeServer  # noqa: E402
from socks5server import Socks5Server  # noqa: E402


def main() -> None:
    kind, root, out = sys.argv[1:4]
    with ExitStack() as stack:
        if kind == "socks":
            socks = [stack.enter_context(Socks5Server()) for _ in range(2)]

            def dump(*_):
                stats = [dict(s.credentials) for s in socks]
                Path(out + ".stats").write_text(json.dumps(stats))
                for s in socks:
                    s.credentials.clear()
                    s.targets.clear()

            signal.signal(signal.SIGUSR1, dump)
            address = ",".join(s.address for s in socks)
        elif kind == "plain":
            address = stack.enter_context(RangeServer(root)).base
        elif kind == "rangeless":
            address = stack.enter_context(RangeServer(root, ignore_ranges=True)).base
        elif kind == "gate":
            address = stack.enter_context(GateServer(root, "test.zip")).url
        elif kind == "gate_ranges":
            srv = GateServer(root, "test.zip", verified_ranges=True)
            address = stack.enter_context(srv).url
        else:
            sys.exit(f"servers.py: unknown kind {kind!r}")
        Path(out).write_text(address)
        while True:
            time.sleep(3600)


if __name__ == "__main__":
    main()
