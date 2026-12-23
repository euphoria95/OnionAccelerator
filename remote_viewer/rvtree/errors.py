"""What can be wrong with an archive, as opposed to with the network.

One base class, so that "a hostile or damaged archive" has a single name whichever parser
noticed. Its own module because the parsers under ``formats`` raise these and
``archive`` imports the parsers; ``archive`` re-exports ``ArchiveError``.
"""

from __future__ import annotations


class ArchiveError(RuntimeError):
    pass


class PasswordRequired(ArchiveError):
    """The names or the data need a password we do not have."""


class BudgetExceeded(ArchiveError):
    """The archive asked for more than a limit allows. Says which limit, and its flag."""

    def __init__(self, what: str, flag: str):
        super().__init__(f"{what}. If this archive is trusted, raise {flag}.")
        self.flag = flag
