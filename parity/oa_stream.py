"""Run one side of a --stream case and record what a consumer of it saw.

    oa_stream.py PREFIX CWD CMD...

Starts CMD (which must pass --stream 127.0.0.1:0 --stream-wait) in CWD, reads the bind
address out of its "event stream on http://..." log line (on either output), attaches to /events and reads
the body to its terminating chunk, then waits for CMD to exit. Writes PREFIX.events (the
events, normalised: one JSON object per line), PREFIX.out (CMD's stdout) and PREFIX.code.

What is normalised is only what cannot be equal between two runs: the timestamp, the job
id, uptimes, rvtree's transport counters (which move with hedging luck on either side;
the tree cases compare them by budget, not equality), and the hello's cursor. Under
--stream-wait the run publishes run.start the moment a consumer subscribes, so whether the
hello is built before or after that is a race on both sides; run.start itself arrives
either way.
"""

import http.client
import json
import os
import re
import subprocess
import sys
import threading
import time

VOLATILE = {"ts", "at", "uptime_s", "attached_s", "started_at", "finished_at"}
COUNTERS = {"bytes_fetched", "requests"}


def scrub(value, job):
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key in VOLATILE:
                out[key] = "<volatile>"
            elif key in COUNTERS and isinstance(item, int):
                out[key] = "N"
            else:
                out[key] = scrub(item, job)
        return out
    if isinstance(value, list):
        return [scrub(item, job) for item in value]
    if isinstance(value, str) and job:
        return value.replace(job, "JOB")
    return value


def main():
    prefix, cwd, cmd = sys.argv[1], sys.argv[2], sys.argv[3:]
    env = dict(os.environ, PYTHONUNBUFFERED="1")
    proc = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            env=env, text=True)
    out, found, ready = [], {}, threading.Event()

    def follow(pipe, keep):
        for line in pipe:
            keep.append(line)
            m = re.search(r"job_id=([0-9]{8}_[0-9]{6}_[a-z0-9]{6})", line)
            if m:
                found.setdefault("job", m.group(1))
            m = re.search(r"event stream on http://([0-9.]+):(\d+)", line)
            if m:
                found["address"] = (m.group(1), int(m.group(2)))
                ready.set()

    readers = [threading.Thread(target=follow, args=a, daemon=True)
               for a in ((proc.stdout, out), (proc.stderr, []))]
    for reader in readers:
        reader.start()
    # A run that never says where its stream is must fail the case, not hang the harness.
    deadline = time.monotonic() + 30
    while not ready.wait(0.05) and proc.poll() is None and time.monotonic() < deadline:
        pass
    if not ready.is_set() and proc.poll() is None:
        proc.kill()
    address, job = found.get("address"), found.get("job")
    events = []
    if address:
        conn = http.client.HTTPConnection(*address, timeout=60)
        conn.request("GET", "/events")
        response = conn.getresponse()
        for raw in response:          # http.client de-chunks; ends at the 0-length chunk
            events.append(json.loads(raw))
    code = proc.wait(timeout=120)
    for reader in readers:
        reader.join(5)
    for event in events:
        if event.get("kind") == "stream.hello":
            event["data"]["cursor"] = event["data"]["published"] = "RACE"
    with open(prefix + ".events", "w") as fh:
        for event in events:
            fh.write(json.dumps(scrub(event, job), sort_keys=True) + "\n")
    with open(prefix + ".out", "w") as fh:
        fh.write("".join(out))
    with open(prefix + ".code", "w") as fh:
        fh.write(f"{code}\n")


if __name__ == "__main__":
    main()
