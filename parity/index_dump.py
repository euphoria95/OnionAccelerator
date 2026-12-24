"""Every table of an index, as text, in a fixed order: index_parity.sh compares these.

Usage: index_dump.py DB. Surrogate ids are kept: both programs run the same steps in the
same order, so they must assign the same ids. schema_migrations.applied_at is the one
wall-clock column and is left out.
"""

import sqlite3
import sys

con = sqlite3.connect(sys.argv[1])
tables = [r[0] for r in con.execute(
    "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")]
for table in tables:
    cols = [r[1] for r in con.execute(f'PRAGMA table_info("{table}")')]
    if table == "schema_migrations":
        cols = [c for c in cols if c != "applied_at"]
    names = ", ".join(f'"{c}"' for c in cols)
    order = ", ".join(str(i + 1) for i in range(len(cols)))
    print(f"== {table} ({names})")
    for row in con.execute(f'SELECT {names} FROM "{table}" ORDER BY {order}'):
        print(repr(row))
