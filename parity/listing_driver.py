"""The reference's side of the listing-layer corpus (see listing_corpus.sh).

    listing_driver.py CASES_JSON

CASES_JSON is a list of {"file", "url", "content_type", "status", "headers"}. For each
case this prints one JSON line: the profile ranking, the profile a fresh engine picks,
what every profile reads out of the page (or the exception it raises), parse_index's
structural reading, and the --detect report. examples/listing_driver.rs prints the same
for the port; the two are compared after a sort_keys round-trip.
"""

import json
import os
import sys

REPO = os.environ["OA_REFERENCE"]
sys.path.insert(0, REPO)

import logging  # noqa: E402

logging.disable(logging.CRITICAL)

from crawler import parse_index  # noqa: E402
from crawler.listing import ListingEngine, Page, PageRequest  # noqa: E402
from crawler.listing.detect import rank, render  # noqa: E402


def request(r):
    if r is None:
        return None
    return {"url": r.url, "method": r.method, "headers": [list(h) for h in r.headers],
            "body": r.body, "path": r.path, "profile": r.profile, "endpoint": r.endpoint,
            "identity": r.identity}


def entry(e):
    return {**e.as_record(), "fetch_url": e.fetch_url, "request": request(e.request),
            "listing_request": request(e.listing_request())}


def listing(lst):
    return {"base_url": lst.base_url, "is_index": lst.is_index,
            "confidence": round(lst.confidence, 6), "title": lst.title,
            "generator": lst.generator, "profile": lst.profile,
            "expandable": lst.expandable, "more": [request(m) for m in lst.more],
            "directories": [entry(e) for e in lst.directories],
            "files": [entry(e) for e in lst.files]}


def page_of(case, body):
    return Page(url=case["url"], body=body, status=case.get("status", 200),
                content_type=case.get("content_type", ""),
                headers=case.get("headers", {}),
                request=PageRequest.get(case["url"]))


def main():
    cases = json.load(open(sys.argv[1]))
    for case in cases:
        with open(case["file"], encoding="utf-8") as fh:
            body = fh.read()
        engine = ListingEngine.build()
        out = {"case": f"{os.path.basename(case['file'])} @ {case['url']}"}
        out["rank"] = [[round(s, 6), p.name] for s, p in engine.rank(page_of(case, body))]
        out["chosen"] = engine.profile_for(page_of(case, body)).name
        reads = {}
        for profile in engine.profiles:
            try:
                reads[profile.name] = listing(engine.parse(page_of(case, body), profile=profile))
            except Exception as exc:  # noqa: BLE001 - the error is the result
                reads[profile.name] = {"error": f"{type(exc).__name__}"}
        out["reads"] = reads
        try:
            out["parse_index"] = listing(parse_index(body, case["url"],
                                                     content_type=case.get("content_type", "")))
        except Exception as exc:  # noqa: BLE001
            out["parse_index"] = {"error": type(exc).__name__}
        findings = rank(engine, page_of(case, body))
        out["detect"] = render(findings, case["url"])
        print(json.dumps(out, sort_keys=True))


if __name__ == "__main__":
    main()
