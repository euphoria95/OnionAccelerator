"""The reference side of the database section of rules_parity.sh.

    index_driver.py build DB WORK SEED     ingest generated crawls and a tree walk into DB,
                                           with index/ingest.py, as the reference does
    index_driver.py requests DB OUT SEED   write the requests every side answers, from DB
    index_driver.py run DB REQUESTS        answer them with index/query.py, diff.py, export.py

Prints the same JSON shapes as crates/index/examples/index_driver.rs. The requests are built
from the database itself, so every host, run and word in it gets asked about. Run with -I.
"""

import io
import json
import os
import random
import sqlite3
import sys
import warnings

warnings.simplefilter("ignore")
HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ["OA_REFERENCE"]
sys.path.insert(0, REPO)
sys.path.insert(0, os.path.join(REPO, "tests"))

from index import diff as diffmod  # noqa: E402
from index import export as exportmod  # noqa: E402
from index import query  # noqa: E402
from index import store  # noqa: E402
from index.ingest import ingest_dir, ingest_ndjson  # noqa: E402
from index.rules import load_rules  # noqa: E402
from indexfixtures import HOST_A, HOST_B, file_record, tree_entries, write_crawl_dir, write_ndjson  # noqa: E402

DIRS = ["/it", "/hr", "/Backups", "/mail", "/pub", "/new", "/ops/sub dir", "/fin", "/legal/2024"]
NAMES = ["payroll_2024.xlsx", "id_rsa", "report.pdf", "=cmd.txt", "archive.pst", "notes 'x'.txt",
         "naïve café.doc", "ünïcode.txt", "a,b.csv", 'q"uote.txt', "Bank Statement 2024.pdf",
         "backup.sql", "dump.sql", "PO-123456.pdf", "nda_signed.pdf", "invoice-final.xls"]


def build(db, work, seed):
    rnd = random.Random(seed)
    os.makedirs(os.path.dirname(os.path.abspath(db)), exist_ok=True)
    ix = store.Index.open(db)
    rules = load_rules()
    base = [("/it/id_rsa", 1700), ("/hr/payroll_2024.xlsx", 40), ("/Backups/Payroll_2024.xlsx", 9),
            ("/mail/archive.pst", 10), ("/pub/report.pdf", 1000), ("/gone.txt", 6),
            ("/misc/ünïcode name.txt", 3), ("/fin/Bank Statement 2024.pdf", 77)]
    runs = []
    for k in range(1, 5):
        files = []
        for path, size in base:
            if path == "/gone.txt" and k > 2:
                continue
            if path == "/pub/report.pdf" and k > 1:
                size = 1024
            if path == "/hr/payroll_2024.xlsx" and k >= 3:
                size = 41
            files.append((path, size))
        for _ in range(rnd.randint(20, 60)):
            d = rnd.choice(DIRS)
            n = rnd.choice(NAMES)
            files.append((f"{d}/{n}", rnd.randint(1, 9000)))
        stop = ["completed", "completed", "max_pages", "time_budget", None][(k - 1) % 5]
        dirs = ["/"] + rnd.sample(DIRS, k=rnd.randint(2, len(DIRS)))
        runs.append((f"run{k}", HOST_A, files, dirs, stop, 1000 * k))
    runs.append(("b1", HOST_B, [("/ops/x.sql", 12), ("/ops/y.sql", 13)], ["/", "/ops"], "completed", 500))
    runs.append(("b2", HOST_B, [("/ops/x.sql", 12), ("/ops/z.sql", 1)], ["/", "/ops"], "max_pages", 2500))
    for job, host, files, dirs, stop, at in sorted(runs, key=lambda r: r[5]):
        extra = []
        if job == "run2":
            extra.append(file_record(HOST_A, '/it/payroll "Q3", final\nline two.xlsx', 5))
        job_dir = write_crawl_dir(os.path.join(work, "crawls"), job, host=host, files=files,
                                  dirs=dirs, stopped_because=stop, at=at, extra_files=extra)
        ingest_dir(ix, job_dir, rules=rules)
    members = [("a.txt", 1), ("b.txt", 2), ("c.txt", 3)]
    nd = write_ndjson(os.path.join(work, "t1.nd"), tree_entries(members))
    ingest_ndjson(ix, nd, archive_url=f"http://{HOST_A}/d/backup.7z", job_id="tree1")
    nd = write_ndjson(os.path.join(work, "t2.nd"), tree_entries(members[:2]))
    ingest_ndjson(ix, nd, archive_url=f"http://{HOST_A}/d/backup.7z", job_id="tree2")
    c = ix.conn
    c.execute("UPDATE targets SET label='Case 12', grp='tier-1', victim='Example Corp' WHERE host=?",
              (HOST_A,))
    c.execute("UPDATE targets SET label=?, grp='tier-2' WHERE host=?", ('=HYPERLINK("x.test")', HOST_B))
    key = c.execute("SELECT id FROM entries WHERE path='/it/id_rsa'").fetchone()[0]
    for sha, job in (("cd" * 32, "dl-1"), ("ef" * 32, "dl-2")):
        c.execute("INSERT INTO downloads(entry_id, url, sha256, size, etag, last_modified, job_id, "
                  "custody_json) VALUES (?,?,?,?,?,?,?,?)",
                  (key, f"http://{HOST_A}/it/id_rsa", sha, 1700, "e1", None, job, "{}"))
    c.commit()
    ix.close()
    return 0


def requests(db, out, seed):
    rnd = random.Random(seed + 99)
    conn = sqlite3.connect(db)
    jobs = [r[0] for r in conn.execute("SELECT job_id FROM runs ORDER BY id")]
    hosts = [r[0] for r in conn.execute("SELECT host FROM targets ORDER BY id")]
    words = set()
    for (path,) in conn.execute("SELECT path FROM entries"):
        words.update(query.plain_query(path).replace('"', "").replace("*", "").split())
    words = sorted(words)
    reqs = []
    for word in rnd.sample(words, k=min(40, len(words))):
        reqs.append({"op": "plain", "args": {"text": word}})
        reqs.append({"op": "search", "args": {"pattern": word, "limit": 1000}})
        reqs.append({"op": "search", "args": {"pattern": word[:2] + "*", "limit": 3,
                                              "host": rnd.choice([None, "", hosts[0]])}})
    for pattern in ["", "///---", "payroll 2024", "/Backups/payroll", "payroll;", '"payroll',
                    "Payroll-2024", "  PAYROLL  ", "naïve café", "=cmd", "x\u2028y"]:
        reqs.append({"op": "plain", "args": {"text": pattern}})
        reqs.append({"op": "search", "args": {"pattern": pattern}})
    for raw in ["payroll OR backups", "payroll OR", '"unterminated', "a:b", "NEAR(", '"" ',
                "pay* NOT mail", "/x/"]:
        reqs.append({"op": "search", "args": {"pattern": raw, "raw": True}})
    for host in [None, "", hosts[0], hosts[-1], "nobody.test"]:
        reqs.append({"op": "search", "args": {"pattern": "a*", "host": host, "limit": 0}})
        for score in (1, 40, 70, 90, 101):
            for limit in (0, 5, 100):
                reqs.append({"op": "top", "args": {"min_score": score, "limit": limit, "host": host}})
    for host in hosts + ["nobody.test"]:
        pairs = [(None, None), (jobs[0], None), (None, jobs[-1])]
        pairs += [(a, b) for a in jobs for b in jobs if a != b]
        pairs.append(("ghost", None))
        for since, until in pairs:
            args = {"host": host}
            if since is not None:
                args["since"] = since
            if until is not None:
                args["until"] = until
            reqs.append({"op": "diff", "args": args})
    for fmt in ["jsonl", "csv", "stix"]:
        for min_score in (1, 50, 90):
            for host in [None, "", hosts[0], hosts[-1]]:
                reqs.append({"op": "export", "args": {"format": fmt, "min_score": min_score,
                                                      "host": host}})
    for fmt in ["jsonl", "csv"]:
        reqs.append({"op": "export_file", "args": {"format": fmt, "path": f"out/{fmt}.txt",
                                                   "min_score": 1}})
        reqs.append({"op": "export_file", "args": {"format": fmt, "path": f"out/{fmt}.txt",
                                                   "min_score": 1}})
        reqs.append({"op": "export_file", "args": {"format": fmt, "path": f"out/{fmt}.txt",
                                                   "min_score": 1, "force": True}})
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(reqs, fh, ensure_ascii=False)
    return 0


def entry_dict(r):
    return {"id": r[0], "host": r[1], "path": r[2], "size": r[3], "kind": r[4], "source": r[5],
            "url": r[6], "first_run": r[7], "last_run": r[8], "label": r[9], "group": r[10],
            "victim": r[11]}


def change(e):
    return {"path": e["path"], "name": e["name"], "kind": e["kind"], "source": e["source"],
            "size": e["size"]}


def run_one(ix, req):
    op, args = req["op"], req.get("args", {})
    host = args.get("host")
    try:
        if op == "search":
            rows = query.search(ix, args["pattern"], args.get("limit", 1000), host=host,
                                raw=args.get("raw", False))
            return rows
        if op == "plain":
            return query.plain_query(args["text"])
        if op == "top":
            rows = query.top_hits(ix, min_score=args["min_score"], limit=args["limit"], host=host)
            out = []
            for e in rows:
                d = dict(e)
                d["hits"] = [{"rule": h["rule"], "score": h["score"], "reason": h["reason"],
                              "span": h["span"]} for h in e["hits"]]
                out.append(d)
            return out
        if op == "diff":
            r = diffmod.diff(ix, args["host"], since=args.get("since"), until=args.get("until"))
            return {"host": r.host, "since_job": r.since_job, "until_job": r.until_job,
                    "added": [change(e) for e in r.added],
                    "removed": [change(e) for e in r.removed],
                    "resized": [{"path": z["path"], "name": z["name"], "kind": z["kind"],
                                 "source": z["source"], "old_size": z["old_size"],
                                 "size": z["size"]} for z in r.resized],
                    "unknown": [change(e) for e in r.unknown],
                    "warnings": r.warnings}
        if op == "export":
            buf = io.StringIO()
            count = exportmod.export_hits(ix, args["format"], buf, min_score=args["min_score"],
                                          host=host)
            return {"count": count, "text": buf.getvalue()}
        if op == "export_file":
            count = exportmod.export_to_path(ix, args["format"], args["path"],
                                             min_score=args["min_score"], host=host,
                                             force=args.get("force", False))
            path = os.path.abspath(args["path"])
            with open(path, encoding="utf-8", newline="") as fh:
                text = fh.read()
            return {"count": count, "mode": os.stat(path).st_mode & 0o777, "text": text}
        raise SystemExit(f"no such op {op}")
    except (query.QueryError, diffmod.DiffError, ValueError, FileExistsError, sqlite3.Error) as exc:
        return {"error": str(exc)}


def run(db, reqs_path):
    ix = store.Index.open(db)
    with open(reqs_path, encoding="utf-8") as fh:
        reqs = json.load(fh)
    results = [run_one(ix, req) for req in reqs]
    print(json.dumps(results, ensure_ascii=False))
    ix.close()
    return 0


def main(argv):
    if len(argv) < 2:
        raise SystemExit(__doc__)
    cmd = argv[1]
    if cmd == "build":
        return build(argv[2], argv[3], int(argv[4]))
    if cmd == "requests":
        return requests(argv[2], argv[3], int(argv[4]))
    if cmd == "run":
        return run(argv[2], argv[3])
    raise SystemExit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
