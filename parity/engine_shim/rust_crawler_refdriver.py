"""The reference behind crawl_driver's wire protocol: a stand-in for the port's driver.

    rust_crawler_refdriver.py          one request on stdin, as examples/crawl_driver.rs reads it

It speaks exactly what crawl_driver speaks, and answers with the reference's own crawl,
detect and resume code. oa_parity.sh uses it to check the shim (rust_crawler.py) and the
reference's own tests before the port's driver exists: with CRAWL_DRIVER pointing at a
wrapper for this file, the tests must pass, which proves the shim carries the arguments,
events, acknowledgements and results faithfully. It is never a parity result by itself.

The swap that sitecustomize installs for `crawler.crawl` is removed here first, so this
process imports the reference modules.
"""

import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ["OA_REFERENCE"]
sys.meta_path[:] = [finder for finder in sys.meta_path if type(finder).__name__ != "_Swap"]
sys.path.insert(0, REPO)

import aiohttp  # noqa: E402

from crawler.config import CrawlConfig  # noqa: E402
from crawler.crawl import crawl, detect_targets  # noqa: E402
from crawler.proxypool import socks_connector  # noqa: E402
from crawler import resume  # noqa: E402

UAS = ["Mozilla/5.0 (crawl driver, reference)"]


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def receive():
    return json.loads(sys.stdin.readline())


def direct_connector(_endpoint, _credential, _user_agent):
    return aiohttp.TCPConnector(limit=1, force_close=True)


def config_of(record):
    fields = dict(record)
    fields["include"] = CrawlConfig.compile_filter(record["include"])
    fields["exclude"] = CrawlConfig.compile_filter(record["exclude"])
    return CrawlConfig(**fields)


def sink_of(enabled):
    if not enabled:
        return None

    def sink(kind, data):
        send({"event": kind, "data": data})
        ack = receive()
        if not ack.get("ack"):
            raise RuntimeError(ack.get("error", "refused"))
    return sink


def connector_of(request):
    return direct_connector if request.get("direct") else socks_connector


def main():
    request = receive()
    try:
        op = request["op"]
        if op == "crawl":
            stats, urls = crawl(config_of(request["config"]), request["endpoints"],
                                request.get("user_agents") or UAS,
                                connector_factory=connector_of(request),
                                sink=sink_of(request.get("sink")))
            result = {"stats": stats, "file_urls": urls}
        elif op == "detect":
            results = detect_targets(config_of(request["config"]), request["endpoints"],
                                     request.get("user_agents") or UAS,
                                     connector_factory=connector_of(request))
            result = [{"seed": seed,
                       "findings": [{"profile": f.profile.name, "score": f.score,
                                     "entries": f.entries, "directories": f.directories,
                                     "files": f.files, "sample": f.sample,
                                     "probed": f.probed, "error": f.error,
                                     "is_index": f.is_index, "usable": f.usable}
                                    for f in findings]}
                      for seed, findings in results]
        elif op == "resume":
            state = resume.load(request["job_dir"])
            result = {"admitted": state.admitted, "done": sorted(state.done),
                      "pending": state.pending}
        else:
            raise ValueError(f"no such op {op!r}")
    except FileNotFoundError as exc:
        send({"error": str(exc), "kind": "file"})
    except Exception as exc:  # noqa: BLE001 - the reference's own error text is the result
        send({"error": str(exc), "kind": "value"})
    else:
        send({"result": result})


if __name__ == "__main__":
    main()
