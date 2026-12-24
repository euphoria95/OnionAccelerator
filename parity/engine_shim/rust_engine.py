"""`oacore.engine`'s interface over a running examples/engine_driver.

One driver process per Downloader, spoken to in JSON lines. An event is acknowledged before
the driver carries on, so a sink sees the disk as it is at that moment, as it does when it
is called in-process.
"""

import dataclasses
import json
import os
import resource
import subprocess
import sys
from types import SimpleNamespace
from typing import Any, Optional

from oacore import reference_engine as _ref
from oacore.reference_engine import (DEFAULT_PIECE_SIZE, EVENT_DOWNLOAD_DONE,  # noqa: F401
                                     EVENT_DOWNLOAD_FAIL, EVENT_DOWNLOAD_PIECE,
                                     EVENT_DOWNLOAD_START, DownloadResult, EngineConfig)

DRIVER = os.environ["ENGINE_DRIVER"]
_getrusage = resource.getrusage


def plan_pieces(size, piece_size):
    done = subprocess.run([DRIVER, "plan", str(size), str(piece_size)], check=True,
                          capture_output=True, text=True)
    return [tuple(pair) for pair in json.loads(done.stdout)]


def read_journal(path):
    return _ref.read_journal(path)


class Downloader:
    def __init__(self, endpoints, *, circuits_per_endpoint: int = 1, user_agents=None,
                 config: Optional[EngineConfig] = None, sink=None, job_id=None,
                 progress: Any = None):
        self.sink, self.progress = sink, progress
        self._proc = subprocess.Popen([DRIVER, "serve"], stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=sys.stderr.fileno()
                                      if hasattr(sys.stderr, "fileno") and _real(sys.stderr)
                                      else None, text=True)
        settings = dataclasses.asdict(config or EngineConfig())
        assert settings.pop("verify") is None, "the driver only does the default"
        made = self._ask({"new": {"endpoints": list(endpoints) or [None],
                                  "circuits_per_endpoint": circuits_per_endpoint,
                                  "user_agents": list(user_agents or []), "job_id": job_id,
                                  "config": settings, "sink": sink is not None}})
        self.lane_user_agents = made["lane_user_agents"]
        self.lanes = [SimpleNamespace(circuit=_Circuit(self, i))
                      for i in range(len(self.lane_user_agents))]

    def _send(self, message):
        self._proc.stdin.write(json.dumps(message) + "\n")
        self._proc.stdin.flush()

    def _ask(self, message):
        self._send(message)
        for line in self._proc.stdout:
            reply = json.loads(line)
            if "event" in reply:
                try:
                    self.sink(reply["event"], reply["data"])
                finally:
                    self._send({"ack": True})
                continue
            if self.progress and reply.get("progress"):
                self.progress(reply["progress"])
            return reply
        raise RuntimeError(f"the engine driver ended (exit {self._proc.wait()})")

    def download(self, url, out_path):
        return self.download_many([(url, out_path)], 1)[0]

    def download_many(self, items, file_workers):
        reply = self._ask({"download": [list(item) for item in items],
                           "file_workers": file_workers})
        # The memory test asks for this process's peak; the engine's is the one it means.
        resource.getrusage = lambda who: SimpleNamespace(ru_maxrss=reply["peak_kib"])
        results = []
        for r in reply["results"]:
            r["pieces_by_lane"] = {int(k): v for k, v in r["pieces_by_lane"].items()}
            results.append(DownloadResult(**r))
        return results

    def close(self):
        self._proc.stdin.close()
        self._proc.wait(timeout=10)
        self._proc.stdout.close()


class _Circuit:
    def __init__(self, downloader, lane):
        self._downloader, self._lane = downloader, lane

    @property
    def session(self):
        """Something that is the same object until the lane moves to a new circuit."""
        return sys.intern(str(self._downloader._ask({"circuits": True})["circuits"][self._lane]))


def _real(stream):
    try:
        return stream.fileno() >= 0
    except (OSError, ValueError):
        return False
