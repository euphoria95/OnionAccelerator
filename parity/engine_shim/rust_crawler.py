"""`crawler.crawl`'s interface over a running examples/crawl_driver.

With CRAWL_DRIVER set, sitecustomize.py puts this module where `crawler.crawl` is, so the
reference's own tests (tests/test_crawl_local.py, test_detect.py, test_stream_crawl.py,
test_socks_transport.py) call the port's `crawler::crawl::crawl` and `detect_targets`
through the same four entry points they always use: run_crawl, run_detect, crawl and
detect_targets. Nothing else of the reference crawl is here; a test that reaches into
it is not driven, and oa_parity.sh deselects it by name.

Two seams are read from the test's arguments, not guessed:

  * connector_factory: None or any connector but crawler.proxypool.socks_connector means
    `direct` -- the endpoints are labels and targets are dialled as TCP, the way every
    test's own `direct_connector` does it. socks_connector means the real SOCKS5 path
    through the endpoints.
  * sink: called as sink(kind, record) for each record, synchronously, with the driver
    waiting for the answer; a sink that raises costs the run a log line, as in the
    reference.

Every call is counted in CRAWL_CALLS_LOG (one line per op). oa_parity.sh checks the count:
a run whose tests never reached the driver must fail, not pass.

Detection findings come back as the reference's own Finding dataclass, over the reference's
own Profile objects loaded from the same templates, so `render` and the `.profile.name`
checks in the tests read what the port decided.
"""

import asyncio
import json
import os
import subprocess

DRIVER = os.environ.get("CRAWL_DRIVER", "")
CALLS_LOG = os.environ.get("CRAWL_CALLS_LOG", "")

CONFIG_FIELDS = ("max_depth", "order", "workers", "circuits_per_endpoint", "per_host",
                 "retries", "max_pages", "time_budget", "max_page_bytes", "connect_timeout",
                 "read_timeout", "total_timeout", "allow_offsite", "switch_after", "download",
                 "resume", "profile", "stream_bodies", "stream_body_bytes", "out_dir",
                 "job_id")


def count_call(op):
    """One line per driver call, so the harness can tell the driver was reached."""
    if not CALLS_LOG:
        raise RuntimeError("rust_crawler: CRAWL_CALLS_LOG is not set; calls cannot be counted")
    with open(CALLS_LOG, "a", encoding="utf-8") as fh:
        fh.write(op + "\n")


def config_record(config):
    """The reference's CrawlConfig, as the fields the driver reads back."""
    record = {name: getattr(config, name) for name in CONFIG_FIELDS}
    record["seeds"] = list(config.seeds)
    record["templates"] = list(config.templates)
    record["include"] = config.include.pattern if config.include is not None else None
    record["exclude"] = config.exclude.pattern if config.exclude is not None else None
    return record


def drive(request, sink=None):
    """Run one request through the driver; return its result or raise what it raised."""
    count_call(request["op"])
    proc = subprocess.Popen([DRIVER], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            text=True)
    try:
        proc.stdin.write(json.dumps(request) + "\n")
        proc.stdin.flush()
        for line in proc.stdout:
            message = json.loads(line)
            if "event" in message:
                ack = {"ack": True}
                if sink is not None:
                    try:
                        sink(message["event"], message["data"])
                    except Exception as exc:  # noqa: BLE001 - a consumer's own error
                        ack = {"ack": False, "error": f"{type(exc).__name__}: {exc}"}
                proc.stdin.write(json.dumps(ack) + "\n")
                proc.stdin.flush()
                continue
            if "error" in message:
                if message.get("kind") == "file":
                    raise FileNotFoundError(message["error"])
                raise ValueError(message["error"])
            return message["result"]
        raise RuntimeError(f"the crawl driver ended without a result (exit {proc.wait()})")
    finally:
        try:
            proc.stdin.close()
        except OSError:
            pass
        proc.wait()


def is_socks(connector_factory):
    from crawler.proxypool import socks_connector
    return connector_factory is socks_connector


def crawl_request(op, config, endpoints, user_agents, connector_factory, sink=None):
    return {"op": op, "config": config_record(config), "endpoints": list(endpoints),
            "user_agents": list(user_agents), "direct": not is_socks(connector_factory),
            "sink": sink is not None}


def findings_of(results, templates):
    """The driver's findings as the reference's Finding objects, over its Profile objects."""
    from crawler.listing.detect import Finding
    from crawler.listing.registry import load_profiles
    profiles = {p.name: p for p in load_profiles(list(templates))}
    out = []
    for item in results:
        findings = [Finding(profile=profiles[f["profile"]], score=f["score"],
                            entries=f["entries"], directories=f["directories"],
                            files=f["files"], sample=f["sample"], probed=f["probed"],
                            error=f["error"], is_index=f["is_index"])
                    for f in item["findings"]]
        out.append((item["seed"], findings))
    return out


# ---------------------------------------------------------------- the four entry points


def crawl(config, endpoints, user_agents, *, connector_factory=None, sink=None):
    """Synchronous, as the reference's crawl() is. Returns (stats, file URLs)."""
    request = crawl_request("crawl", config, endpoints, user_agents, connector_factory, sink)
    result = drive(request, sink)
    return result["stats"], result["file_urls"]


async def run_crawl(config, endpoints, user_agents, *, connector_factory=None, sink=None):
    """The async entry point the tests run under asyncio.run()."""
    return await asyncio.to_thread(crawl, config, endpoints, user_agents,
                                   connector_factory=connector_factory, sink=sink)


def detect_targets(config, endpoints, user_agents, *, connector_factory=None):
    request = crawl_request("detect", config, endpoints, user_agents, connector_factory)
    return findings_of(drive(request), config.templates)


async def run_detect(config, endpoints, user_agents, *, connector_factory=None):
    return await asyncio.to_thread(detect_targets, config, endpoints, user_agents,
                                   connector_factory=connector_factory)
