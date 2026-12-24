"""The reference's side of the fetcher's parity check: the same cases as the port's
`crawler/examples/fetch_driver.rs`, each fetched with the reference's AsyncFetcher over plain
TCP, one JSON line per case.

    python3 -I fetch_driver.py <repo-root> <base-url> <cases.tsv>

A case line is `METHOD<TAB>PATH<TAB>BODY`, with `-` for no body and `\\n` for a newline in one.
The timeouts and the page cap match the Rust driver's.
"""

import asyncio
import json
import sys

root, base, cases_path = sys.argv[1], sys.argv[2].rstrip("/"), sys.argv[3]
sys.path.insert(0, root)

import aiohttp  # noqa: E402

from crawler.fetcher import AsyncFetcher  # noqa: E402
from crawler.frontier import Job  # noqa: E402
from crawler.listing.model import PageRequest  # noqa: E402
from crawler.proxypool import AsyncLanePool  # noqa: E402

UA = "Mozilla/5.0 (fetch parity)"
MAX_PAGE_BYTES = 65_536


def direct(endpoint, credential, user_agent):
    """A plain TCP connector: the endpoint is a label, nothing is proxied."""
    return aiohttp.TCPConnector(ssl=False)


async def main():
    pool = await AsyncLanePool.create(
        ["127.0.0.1:19050"],
        circuits_per_endpoint=1,
        user_agents=[UA],
        connector_factory=direct,
        connect_timeout=5,
        read_timeout=2,
        total_timeout=3,
    )
    fetcher = AsyncFetcher(pool, max_page_bytes=MAX_PAGE_BYTES)
    try:
        with open(cases_path, encoding="utf-8") as fh:
            lines = fh.read().splitlines()
        for index, line in enumerate(lines):
            if not line.strip() or line.startswith("#"):
                continue
            parts = line.split("\t", 2)
            method, path = parts[0], parts[1]
            body = parts[2] if len(parts) > 2 else "-"
            url = base + path
            request = PageRequest(
                url=url,
                method=method,
                body=None if body == "-" else body.replace("\\n", "\n"),
            )
            result = await fetcher.fetch(Job(url=url, depth=0, request=request))
            headers = [[name.lower(), value] for name, value in result.headers.items()]
            print(json.dumps({
                "case": index,
                "method": method,
                "path": path,
                "verdict": result.verdict.value,
                "status": result.status,
                "final_url": result.final_url,
                "content_type": result.content_type,
                "bytes": result.nbytes,
                "retry_after": None if result.retry_after is None else round(result.retry_after),
                "body": result.body,
                "headers": headers,
                "error": result.error,
            }), flush=True)
    finally:
        await pool.close()


asyncio.run(main())
