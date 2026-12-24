"""Fixtures for index_parity.sh: the reference's own test fixtures, written to a directory.

Usage: index_fixtures.py REPO OUTDIR. Prints KEY=VALUE lines the parity script sources.
Every name is synthetic: test hosts under .test and an invented organisation.
"""

import os
import sys

repo, out = sys.argv[1], sys.argv[2]
sys.path.insert(0, os.path.join(repo, "tests"))
import indexfixtures as fx  # noqa: E402

os.makedirs(out, exist_ok=True)
a, b = fx.HOST_A, fx.HOST_B
fx.write_crawl_dir(out, "run-a", host=a, at=0, files=[
    ("/it/id_rsa", 1700), ("/hr/payroll_2024.xlsx", 5000), ("/pub/holiday.jpg", 9),
    ("/shares/Example Corp/notes.txt", 10)])
fx.write_crawl_dir(out, "run-b", host=a, at=3600, files=[
    ("/it/id_rsa", 1800), ("/hr/payroll_2024.xlsx", 5000), ("/new/passwords.kdbx", 77),
    ("/shares/Example Corp/notes.txt", 10)])
fx.write_crawl_dir(out, "run-c", host=b, at=7200, stopped_because="partial", files=[
    ("/secrets/backup.sql", 4096), ("/pub/readme.txt", 3)])
fx.write_ndjson(os.path.join(out, "tree.nd"), fx.tree_entries([
    ("docs/readme.txt", 10), ("hr/payroll.xlsx", 20), ("docs", None, "dir")]))
for key, value in (("SRC", out), ("HOST_A", a), ("HOST_B", b)):
    print(f"{key}={value}")
