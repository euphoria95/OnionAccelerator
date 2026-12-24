"""Normalise one side's output for oa_parity.sh, so the two sides can be diffed.

    oa_normalise.py log FILE PROXY_PORTS [--sort]   stdout of a run, as comparable text
    oa_normalise.py tree DIR                        every file under DIR: path sha256 mode
    oa_normalise.py choices FILE...                 in place: argparse's "(choose from 'a', 'b')"
                                                    without quotes, as some 3.14 releases word it

What is taken out is only what cannot be equal between two implementations or two runs:
the job id, which proxy a worker happened to draw, measured speeds, and the text of a
transport error -- which is the HTTP stack's own wording (requests/PySocks vs ureq). An
error the program words itself (an error page, a bad status) is kept, and must match.
"""

import hashlib
import json
import os
import re
import sys

ERROR_DETAIL = [
    re.compile(r"^(\[ERROR\] \[ERR\] Download failed for \S+ on lane N): (.*)()$"),
    re.compile(r"^(\[(?:ERROR|WARNING)\] \[FAIL\] [^ ]+: (?:.*last error: )?)(.*?)(  \(partial.*)?$"),
    re.compile(r"^(\[WARNING\] No answer about \S+ on lane N: )(.*)(; asking another lane)$"),
    re.compile(r"^(\[WARNING\] piece .* on lane N: )(.*)(; (?:attempt|lane parked).*)$"),
    re.compile(r"^(\[ERROR\] URL not available: \S+, err=)(.*)()$"),
    re.compile(r"^(\[ERROR\] ❌ Proxy \S+ => err=)(.*)()$"),
]
OWN_WORDS = re.compile(r"^(HTTP \d{3}: |\d{3} (Client|Server) Error: )")


def renamed(text):
    """The reference's own texts name the script; the port's name the program."""
    text = text.replace("crawler/listing/templates", "built-in")
    return re.sub(r"(?:python3 )?OnionAccelerator\.py", "onion-accelerator", text)


# --full-help where the two programs are not the same: what the reference says, and what the
# port says instead.
HELP_CHANGES = [
    ("in index/packs/*.toml, each rule with a score", "built in, each rule with a score"),
    ("an unimportable optional package (aiohttp for crawl, rvtree for tree), a bad", "a bad"),
    ("This mode needs aiohttp, aiohttp-socks, beautifulsoup4 and lxml, and Python 3.8+. The other "
     "modes run without any of them.", ""),
    ("Standard library only. Nothing here needs aiohttp, requests or rvtree until 'fetch' runs.", ""),
    ("Drawn at random from the first column of UserAgents.tsv (tab-separated; later columns such "
     "as usage weights are ignored).",
     "Drawn at random from a built-in list, or from the first column of a UserAgents.tsv in the "
     "current directory (tab-separated; later columns are ignored)."),
]


def full_help(path):
    """The text without its line breaks: the program's shorter name moves them."""
    def bare(text):
        return re.sub(r"\s+", "", text)
    text = re.sub(r"python3\s+OnionAccelerator\.py", "onion-accelerator", open(path, encoding="utf-8").read())
    text = bare(text).replace("OnionAccelerator.py", "onion-accelerator")
    for old, new in HELP_CHANGES:
        text = text.replace(bare(old), bare(new))
    # Cut at sentences, so that a difference shows as a short line.
    print(re.sub(r"(?<=[.:;])", "\n", text))


# The reference only: the port has the list built in.
NO_USER_AGENTS = "[WARNING] UserAgents file not found: "


def detail(text):
    """Keep an error the program words itself; replace the HTTP stack's."""
    return text if OWN_WORDS.match(text) else "<transport error>"


def normalise_log(path, proxy_ports, sort):
    ports = {p for p in proxy_ports.split(",") if p}
    out = []
    for line in open(path, encoding="utf-8", errors="replace").read().splitlines():
        rec = None
        if line.startswith("{") and line.endswith("}"):
            try:
                rec = json.loads(line)   # a driver's probe record, one per line
            except ValueError:
                rec = None               # e.g. rvtree's ndjson: compared as text below
        if isinstance(rec, dict) and "reachable" in rec:
            if rec.get("error") is not None:
                rec["error"] = detail(rec["error"])
            out.append(json.dumps(rec, sort_keys=True))
            continue
        if NO_USER_AGENTS in line:
            continue
        line = renamed(line)
        line = re.sub(r"job_id=[0-9]{8}_[0-9]{6}_[a-z0-9]{6}", "job_id=JOB", line)
        line = re.sub(r"rvtree_[0-9]{8}_[0-9]{6}_[a-z0-9]{6}\.log", "rvtree_JOB.log", line)
        line = re.sub(r"127\.0\.0\.1:(\d+)",
                      lambda m: "PROXY" if m.group(1) in ports else m.group(0), line)
        line = re.sub(r"on lane \d+", "on lane N", line)
        line = re.sub(r"speed=[0-9.]+ KB/s", "speed=N KB/s", line)
        line = re.sub(r"working proxies: [0-9.]+ KB/s", "working proxies: N KB/s", line)
        line = re.sub(r"ETA ~ [0-9.]+ s", "ETA ~ N s", line)
        # rvtree's transport counters move with hedging luck on either side; rvtree's own
        # gate compares them by budget, not equality, and so does oa_parity.sh.
        line = re.sub(r'^(\s*"(?:bytes_fetched|requests)": )\d+', r"\1N", line)
        for pattern in ERROR_DETAIL:
            m = pattern.match(line)
            if m:
                line = m.group(1) + ("" if m.group(1)[-1] in "= " else ": ") + detail(m.group(2)) \
                    + (m.group(3) or "")
                break
        out.append(line)
    if sort:
        out.sort()
    print("\n".join(out))


def blur_record(data):
    """A custody record or journal without the clock and the draw of lanes. Its layout is kept:
    either program must be able to read what the other wrote, so the bytes are the contract."""
    data = re.sub(rb"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", b"TIME", data)
    # Two URLs with one local name: whichever finishes last is recorded, on either side.
    data = re.sub(rb"/v[12]/Thumbs\.db", b"/vN/Thumbs.db", data)
    data = re.sub(rb'"lanes": \[.*?\n  \]', b'"lanes": LANES', data, flags=re.S)
    # The job that wrote it, and the origin's and SOCKS daemons' ports, differ per run.
    data = re.sub(rb'"job_id": "[^"]*"', b'"job_id": "JOB"', data)
    data = re.sub(rb"127\.0\.0\.1:\d+", b"127.0.0.1:P", data)
    data = re.sub(rb"127\.0\.0\.1_\d+", b"127.0.0.1_P", data)
    return re.sub(rb'"(lane|attempts)":\d+', rb'"\1":N', data)


def tree(root):
    rows = []
    for base, _dirs, files in os.walk(root):
        if os.path.relpath(base, root).split(os.sep)[0] == "logs":
            continue
        for name in files:
            p = os.path.join(base, name)
            with open(p, "rb") as fh:
                data = fh.read()
            if name.endswith((".oa.json", ".oa-state")):
                data = blur_record(data)
            digest = hashlib.sha256(data).hexdigest()
            mode = oct(os.stat(p).st_mode & 0o777)
            rel = re.sub(r"127\.0\.0\.1_\d+", "127.0.0.1_P", os.path.relpath(p, root))
            rows.append(f"{rel} {digest} {mode}")
    print("\n".join(sorted(rows)))


# ------------------------------------------------------------------ the crawl part
#
# A crawl's output is compared file by file, so what is masked here is only what cannot be
# equal between two runs: the job id, the clock, the ports (the origin's and the SOCKS
# daemons'), which endpoint a lane drew, rates and latencies, the run's own directory, and the
# text of a transport error. The layout of every line is kept: either program must read what
# the other wrote, so the bytes are the contract. A `loose` run is one with several workers
# and several endpoints, where the order records come in is a race: its jsonl lines are
# compared as a sorted multiset, and so are its request and stdout lines.

# "layer N drained" is logged when a layer's last job ends, which a sibling's enqueue races;
# "parked as dead" follows the endpoint draw. Both are kept in exact runs, where there is one
# worker and one endpoint, and dropped from the sorted multiset of a loose run.
PROGRESS = re.compile(r"\] progress: ")
LOOSE_DROP = re.compile(r"\] layer \d+ drained: |parked as dead after |\] endpoint \S+ recovered$")
CRAWL_OWN_WORDS = re.compile(
    r"^(HTTP \d{3}$|page over --max-page-bytes|off-host redirect|redirect without Location"
    r"|more than \d+ redirects)")
TIMESTAMP = re.compile(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3} ")
LEVEL_LINE = re.compile(r"^\[(INFO|WARNING|ERROR|CRITICAL)\] ")
JSON_ERROR = re.compile(r'("error": )(null|"(?:[^"\\]|\\.)*")')
ENDPOINT_BLOCK = re.compile(r'("endpoints": \[.*?\n  \])', re.S)
ENDPOINT_FIELD = re.compile(r'"(requests|failures|bytes_in|mean_latency_s|endpoint)": ("[^"]*"|[0-9.eE+-]+|null)')


def crawl_detail(text):
    """Keep an error the program words itself. A transport error keeps its class, and loses its
    wording: the HTTP and SOCKS stacks word a refusal differently, and that is a known difference."""
    if CRAWL_OWN_WORDS.match(text):
        return text
    m = re.match(r"^([A-Za-z_][\w.]*Error): ", text)
    return f"{m.group(1)}: <transport error>" if m else "<transport error>"


def scrub_crawl(text, cwd, loose_endpoints=False):
    """The masks shared by every crawl artefact: clock, job id, ports, endpoint, run dir."""
    text = text.replace(cwd, "CWD")
    text = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", "TIME", text)
    text = re.sub(r"\d{8}_\d{6}_[a-z0-9]{6}", "JOB", text)
    text = re.sub(r"\b(127\.0\.0\.1|localhost):\d+", r"\1:P", text)
    text = re.sub(r'("elapsed_ms": |"elapsed_s": )[0-9.]+', r"\1N", text)
    text = re.sub(r'("(?:started_at|finished_at|at|discovered_at)": )"[^"]*"', r'\1"TIME"', text)
    text = re.sub(r'(\"endpoint\": )"[^"]*"', r'\1"EP"', text)
    text = re.sub(r"(speed=|ETA ~ |in )[0-9.]+( KB/s|s\b)", lambda m: m.group(1) + "N" + m.group(2), text)
    text = re.sub(r"127\.0\.0\.1_\d+", "127.0.0.1_P", text)     # a download's directory
    text = re.sub(r"(fetched, )[0-9.]+s\b", r"\1Ns", text)          # the finished line's elapsed
    return text


def scrub_json_line(line, cwd):
    line = scrub_crawl(line, cwd)
    line = JSON_ERROR.sub(lambda m: m.group(1) + (m.group(2) if m.group(2) == "null"
                                                   else json.dumps(crawl_detail(json.loads(m.group(2))))),
                          line)
    return line


def crawl_job(job_dir, cwd, loose):
    """Every file of one job directory, normalised, as one text."""
    out = []
    for name in sorted(os.listdir(job_dir)):
        path = os.path.join(job_dir, name)
        out.append(f"== {name}")
        raw = open(path, encoding="utf-8", errors="replace").read()
        if name.endswith(".jsonl"):
            lines = [scrub_json_line(line, cwd) for line in raw.splitlines()]
            out.extend(sorted(lines) if loose else lines)
        elif name == "stats.json":
            text = scrub_crawl(raw, cwd)
            text = re.sub(r'("mean_latency_s": )[0-9.eE+-]+', r"\1N", text)   # timing, every run
            if loose:
                def mask(block):
                    return ENDPOINT_FIELD.sub(lambda m: f'"{m.group(1)}": N', block.group(1))
                text = ENDPOINT_BLOCK.sub(mask, text)
            out.append(text.rstrip("\n"))
        else:
            out.append(scrub_crawl(raw, cwd).rstrip("\n"))
    return "\n".join(out)


def crawl_log(path, cwd, ports, loose):
    """A run's log lines at INFO and above, timestamps gone. DEBUG is not part of the contract."""
    ports = {p for p in ports.split(",") if p}
    out = []
    for line in open(path, encoding="utf-8", errors="replace").read().splitlines():
        line = renamed(TIMESTAMP.sub("", line))
        if not LEVEL_LINE.match(line) or NO_USER_AGENTS in line:
            continue
        line = scrub_crawl(line, cwd)
        line = re.sub(r"127\.0\.0\.1:(\d+)", lambda m: "PROXY" if m.group(1) in ports else m.group(0), line)
        line = re.sub(r"on lane \d+", "on lane N", line)
        # The regex engine's own reason for rejecting a pattern: Python's re and the Rust regex
        # crate word their syntax errors differently. The rest of the line is the contract.
        line = re.sub(r"(Bad --include/--exclude regex: ).*$", r"\1<engine wording>", line)
        # A heartbeat, printed each interval of the run's own clock: how many there are is the
        # run's duration, not its result.
        if PROGRESS.search(line):
            continue
        if loose:
            # The order the workers finish in decides these two; the endpoint a lane drew does too.
            if LOOSE_DROP.search(line):
                continue
            line = re.sub(r"\(\d+ job\(s\) re-ordered\)", "(N job(s) re-ordered)", line)
        line = re.sub(r"\[RETRY\] (.*?) in (?:N|[0-9.]+)s?: (.*)$",
                      lambda m: f"[RETRY] {m.group(1)} in N s: {crawl_detail(m.group(2))}", line)
        line = re.sub(r"(\[ERROR\] \[FAIL\] gave up on .*? after \d+ attempt\(s\): )(.*)$",
                      lambda m: m.group(1) + crawl_detail(m.group(2)), line)
        out.append(line)
    if loose:
        out.sort()
    return "\n".join(out)


def unquote_choices(path):
    text = open(path, encoding="utf-8", errors="surrogateescape").read()
    text = re.sub(r"(invalid choice: .*?)\(choose from ([^)]*)\)",
                  lambda m: f"{m[1]}(choose from {m[2].replace(chr(39), '')})", text)
    open(path, "w", encoding="utf-8", errors="surrogateescape").write(text)


if __name__ == "__main__":
    if sys.argv[1] == "crawl-job":
        print(crawl_job(sys.argv[2], sys.argv[3], "--loose" in sys.argv[4:]))
    elif sys.argv[1] == "crawl-log":
        print(crawl_log(sys.argv[2], sys.argv[3], sys.argv[4], "--loose" in sys.argv[5:]))
    elif sys.argv[1] == "log":
        normalise_log(sys.argv[2], sys.argv[3], "--sort" in sys.argv[4:])
    elif sys.argv[1] == "full-help":
        full_help(sys.argv[2])
    elif sys.argv[1] == "tree":
        tree(sys.argv[2])
    elif sys.argv[1] == "choices":
        for name in sys.argv[2:]:
            unquote_choices(name)
    else:
        sys.exit("oa_normalise.py: log FILE PORTS [--sort] | tree DIR | choices FILE...")
