"""The reference side of oa_parity.sh's in-process cases.

    python3 oa_driver.py SPEC_JSON

Runs one OnionAccelerator mode function in the current directory with an explicit
proxy list, which is the only way to drive multi/partial/speedtest without their fixed
port discovery (127.0.0.1:5000-5019, where a real farm may be listening). SPEC is
{"mode": "multi"|"partial"|"speedtest"|"probe", "urls": [...], "proxies": [...],
"retries": N, "preserve_path": bool}. "probe" prints one JSON line per URL.

The Rust side is crates/onion-accelerator/examples/oa_driver.rs, with the same SPEC.
"""

import json
import os
import sys
from pathlib import Path

REPO = Path(os.environ["OA_REFERENCE"])
sys.path.insert(0, str(REPO))

import OnionAccelerator as oa  # noqa: E402


def main() -> None:
    spec = json.loads(sys.argv[1])
    oa.setup_logging()
    mode, urls, proxies = spec["mode"], spec["urls"], spec["proxies"]
    retries = spec.get("retries", oa.DEFAULT_RETRIES)
    preserve = spec.get("preserve_path", False)
    if mode == "multi":
        oa.multi_download_mode(urls, proxies, retries=retries, preserve_path=preserve)
    elif mode == "partial":
        oa.partial_download_mode(urls, proxies, retries=retries, preserve_path=preserve)
    elif mode == "speedtest":
        oa.speedtest_mode(urls, proxies)
    elif mode == "probe":
        for url in urls:
            p = oa.probe_remote_size(url, proxies[0], "Mozilla/5.0 (parity)")
            print(json.dumps({"url": url, "size": p.size, "reachable": p.reachable,
                              "source": p.source, "error": p.error}), flush=True)
    else:
        sys.exit(f"oa_driver.py: unknown mode {mode!r}")


if __name__ == "__main__":
    main()
