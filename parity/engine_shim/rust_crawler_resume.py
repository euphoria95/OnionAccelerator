"""`crawler.resume`'s `load` over a running examples/crawl_driver (op "resume").

Put where `crawler.resume` is when CRAWL_DRIVER is set. tests/test_crawl_local.py reads a
previous run's frontier journal through `load(job_dir)` and asks what is pending, so the
port's reader is the one that answers: the journal bytes are the contract, and a journal
the port wrote must be read the same way by the reference's own tests. `load` and
`ResumeState` are the port's; the request helpers the reference's frontier imports are the
reference's own, so the package still imports.
"""

from rust_crawler import drive

# The reference's frontier and report import these helpers from this module, and the
# package imports those, so the reference's own versions stay here.
from crawler.reference_resume import (describe, journal_path,  # noqa: F401
                                      request_from_dict, request_to_dict)


class ResumeState:
    """What a previous run had queued and what it had finished, as the port reads it."""

    def __init__(self, admitted, done, pending):
        self.admitted = admitted
        self.done = set(done)
        self._pending = pending

    @property
    def pending(self):
        """Admitted but never settled. Give-ups are in here, as in the reference."""
        return self._pending


def load(job_dir):
    """Read a previous run's frontier journal. Raises FileNotFoundError as the reference does."""
    result = drive({"op": "resume", "job_dir": job_dir})
    return ResumeState(result["admitted"], result["done"], result["pending"])
