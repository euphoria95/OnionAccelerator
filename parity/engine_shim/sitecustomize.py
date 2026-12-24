"""Put parts of the port where the reference's modules are, for a whole Python process.

With this directory on PYTHONPATH, `from oacore import engine` yields rust_engine.py when
ENGINE_DRIVER names the built examples/engine_driver, and `farm_process` and `torcontrol`
yield rust_farm.py and rust_torcontrol.py when FARM_DRIVER names examples/farm_driver.
When CRAWL_DRIVER names examples/crawl_driver, `crawler.crawl` yields rust_crawler.py and
`crawler.resume` yields rust_crawler_resume.py. The reference's own tests, and the scripts
they start, then drive the port without knowing it. The reference's module stays importable
as `oacore.reference_<name>`.
"""

import importlib.util
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SWAPS = {}
if os.environ.get("ENGINE_DRIVER"):
    SWAPS["oacore.engine"] = "rust_engine.py"
if os.environ.get("FARM_DRIVER"):
    SWAPS["oacore.farm_process"] = "rust_farm.py"
    SWAPS["oacore.torcontrol"] = "rust_torcontrol.py"
if os.environ.get("CRAWL_DRIVER"):
    SWAPS["crawler.crawl"] = "rust_crawler.py"
    SWAPS["crawler.resume"] = "rust_crawler_resume.py"


class _Swap:
    def find_spec(self, name, path=None, target=None):
        if name in SWAPS:
            return importlib.util.spec_from_file_location(name, os.path.join(HERE, SWAPS[name]))
        # The reference's module under a name of its own: oacore.reference_engine,
        # crawler.reference_resume. Its own package's relative imports still resolve.
        if (name.startswith("oacore.reference_") or name.startswith("crawler.reference_")) and path:
            return importlib.util.spec_from_file_location(
                name, os.path.join(list(path)[0], name.split("reference_")[1] + ".py"))
        return None


if SWAPS:
    sys.meta_path.insert(0, _Swap())
