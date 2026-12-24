"""Drive the Python CrawlReport and resume.load from a JSON spec, for parity/crawl_report_parity.sh.

Usage:
  crawl_report_driver.py write --spec SPEC.json --root DIR
      Runs the spec's calls against CrawlReport in DIR/crawl. Sink events go to DIR/events.txt,
      log lines (crawler logger only) to DIR/log.txt.
  crawl_report_driver.py load --dir JOURNAL_DIR --out FILE
      Runs resume.load on JOURNAL_DIR and writes the state as JSON (or the error text).

The Rust twin is crates/crawler/examples/report_driver.rs; the two must print the same bytes.
It needs the reference's dependencies (aiohttp), so run it with the parity venv's python3.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import logging
import os
import sys

REPO = os.environ["OA_REFERENCE"]
sys.path.insert(0, REPO)

from crawler.frontier import Job  # noqa: E402
from crawler.listing.model import Entry, Listing, PageRequest  # noqa: E402
from crawler.report import CrawlReport  # noqa: E402
from crawler import resume  # noqa: E402


class LogCapture(logging.Handler):
    """Only the crawler's own loggers, as "LEVEL message" -- the Rust side prints the same."""

    def __init__(self, path: str) -> None:
        super().__init__(level=logging.DEBUG)
        self.path = path

    def emit(self, record: logging.LogRecord) -> None:
        if not record.name.startswith("OnionAccelerator.crawl"):
            return
        with open(self.path, "a", encoding="utf-8") as fh:
            fh.write(f"{record.levelname} {record.getMessage()}\n")


def request_from(d):
    if d is None:
        return None
    return PageRequest(
        url=d["url"],
        method=d.get("method", "GET"),
        headers=tuple(tuple(p) for p in d.get("headers", [])),
        body=d.get("body"),
        profile=d.get("profile"),
        path=d.get("path"),
        endpoint=d.get("endpoint", False),
    )


def entry_from(d):
    return Entry(
        url=d["url"],
        name=d["name"],
        is_dir=d.get("is_dir", False),
        size_bytes=d.get("size_bytes"),
        mtime_text=d.get("mtime_text"),
        request=request_from(d.get("request")),
        download_url=d.get("download_url"),
    )


def listing_from(d):
    return Listing(
        base_url=d["base_url"],
        directories=tuple(entry_from(e) for e in d.get("directories", [])),
        files=tuple(entry_from(e) for e in d.get("files", [])),
        is_index=d["is_index"],
        confidence=d["confidence"],
        title=d.get("title"),
        generator=d.get("generator"),
        profile=d.get("profile"),
        more=(),
        expandable=d.get("expandable", True),
    )


def job_from(d):
    return Job(url=d["url"], depth=d["depth"], parent=d.get("parent"),
               attempt=d.get("attempt", 0), request=request_from(d.get("request")))


def write(spec_path: str, root: str) -> None:
    with open(spec_path, encoding="utf-8") as fh:
        spec = json.load(fh)
    os.makedirs(root, exist_ok=True)
    log_path = os.path.join(root, "log.txt")
    logging.getLogger().addHandler(LogCapture(log_path))
    logging.getLogger().setLevel(logging.DEBUG)
    events_path = os.path.join(root, "events.txt")
    events = open(events_path, "w", encoding="utf-8")
    header = spec["open"]
    fail_on = header.get("sink") == "fail"

    def sink(kind, data):
        if fail_on and "boom" in json.dumps(data, ensure_ascii=False):
            raise ValueError("consumer choked")
        events.write(json.dumps({"kind": kind, "data": data}, ensure_ascii=False) + "\n")

    def emit_line(kind, data):
        events.write(json.dumps({"kind": kind, "data": data}, ensure_ascii=False) + "\n")

    with CrawlReport(os.path.join(root, "crawl"), header["job_id"], header["seeds"],
                     sink=sink if header.get("sink") != "none" else None,
                     stream_bodies=header.get("stream_bodies", False),
                     stream_body_bytes=header.get("stream_body_bytes", 64 * 1024)) as rep:
        for op in spec["ops"]:
            name = op["op"]
            if name == "count":
                rep.totals.requests += op.get("requests", 0)
                rep.totals.bytes_fetched += op.get("bytes_fetched", 0)
                rep.totals.retries += op.get("retries", 0)
                rep.totals.rotations += op.get("rotations", 0)
            elif name == "listing":
                rep.record_listing(job_from(op["job"]), listing_from(op["listing"]), op["record"])
            elif name == "skipped":
                rep.record_skipped(job_from(op["job"]), listing_from(op["listing"]), op["record"])
            elif name == "leaf":
                rep.record_leaf(job_from(op["job"]), op["record"])
            elif name == "failure":
                rep.record_failure(job_from(op["job"]), op["record"], final=op["final"])
            elif name == "file":
                rep.record_file(entry_from(op["entry"]), parent=op.get("parent"),
                                depth=op["depth"], endpoint=op.get("endpoint"),
                                status=op.get("status"), content_type=op.get("content_type"))
            elif name == "page":
                rep.record_page(op["url"], op["body"], status=op.get("status"),
                                content_type=op.get("content_type"), depth=op["depth"],
                                parent=op.get("parent"))
            elif name == "emit":
                rep.emit(op["kind"], op["data"])
            elif name == "journal_add":
                rep.record_admitted(op["url"], op["depth"], op.get("parent"), op.get("request"))
            elif name == "journal_done":
                rep.record_done(op["url"])
            elif name == "totals":
                emit_line("totals", dataclasses.asdict(rep.totals))
            elif name == "file_urls":
                emit_line("file_urls", rep.file_urls)
            elif name == "finalize":
                rep.finalize(layers=op["layers"], endpoints=op["endpoints"],
                             config=op["config"], stopped_because=op["stopped_because"])
            else:
                raise SystemExit(f"unknown op {name!r}")
    events.close()


def load_cmd(journal_dir: str, out: str) -> None:
    result: dict
    try:
        state = resume.load(journal_dir)
        result = {
            "ok": True,
            "describe": resume.describe(state, journal_dir),
            "admitted": state.admitted,
            "done": sorted(state.done),
            "pending": state.pending,
        }
    except Exception as exc:  # the reference lets these escape; the driver records them
        result = {"ok": False, "error": str(exc)}
    with open(out, "w", encoding="utf-8") as fh:
        fh.write(json.dumps(result, ensure_ascii=False, indent=2) + "\n")


def main() -> None:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="cmd", required=True)
    w = sub.add_parser("write")
    w.add_argument("--spec", required=True)
    w.add_argument("--root", required=True)
    l = sub.add_parser("load")
    l.add_argument("--dir", required=True)
    l.add_argument("--out", required=True)
    args = parser.parse_args()
    if args.cmd == "write":
        write(args.spec, args.root)
    else:
        log_path = os.path.join(os.path.dirname(os.path.abspath(args.out)), "load_log.txt")
        logging.getLogger().addHandler(LogCapture(log_path))
        logging.getLogger().setLevel(logging.DEBUG)
        load_cmd(args.dir, args.out)


if __name__ == "__main__":
    main()
