"""One local server for oa_parity.sh, built from the reference suite's own test servers.

    oa_servers.py KIND ARG OUT

KIND is:
  files DIR      rangeserver.RangeServer over DIR
  files_norange DIR   the same, answering every Range with 200 and the whole file
  probe JSON     probeserver.ProbeServer with these keyword arguments
  misc -         an origin with one path per way a download can go wrong
  socks N        N SOCKS5 servers (socks5server.Socks5Server); OUT gets "a,b,..."
  socks_pair PORT|-   two SOCKS5 servers on PORT and the next, or on any two consecutive
                 ports; OUT gets the first port
  socks_refuse CODE   one SOCKS5 server that refuses every CONNECT with that reply code
  crawl SITE LOG PORT   the crawl part's origin: a virtual tree in one of the named SITES
                 (below), with scripted answers per path, on PORT; OUT gets its base URL,
                 and every request is appended to LOG as "METHOD PATH?QUERY", as it arrives

Writes the address to OUT and serves until killed. One server per process: rangeserver
and probeserver keep their settings in a class-level Config. Every socket binds
127.0.0.1; nothing here reaches the network.
"""

import gzip
import json
import os
import socket
import socketserver
import sys
import threading
import time
import zlib
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO = Path(os.environ["OA_REFERENCE"])
sys.path.insert(0, str(REPO / "remote_viewer" / "tests"))
sys.path.insert(0, str(REPO / "tests"))

from probeserver import ProbeServer  # noqa: E402
from rangeserver import RangeServer  # noqa: E402
from socks5server import Socks5Server  # noqa: E402

NOTES = b"plain text, sent compressed\n" * 50


class Misc(BaseHTTPRequestHandler):
    """The answers the download modes have to tell apart."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, status, body, headers=()):
        self.send_response(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/model.STEP":      # an error page wearing the file's name
            self._send(200, b"<html>not available</html>", [("Content-Type", "text/html; charset=utf-8")])
        elif path == "/note.txt":      # a 404 that carries the whole file
            self._send(404, b"the note itself\n", [("Content-Type", "text/plain")])
        elif path == "/bare404.bin":   # a bad status and nothing to identify the body
            self.send_response(404)
            self.send_header("Content-Length", "4")
            self.end_headers()
            self.wfile.write(b"gone")
        elif path == "/notes.txt":     # gzip'd on the wire
            self._send(200, gzip.compress(NOTES), [("Content-Type", "text/plain"), ("Content-Encoding", "gzip")])
        elif path == "/deflated.txt":  # zlib-wrapped deflate
            self._send(200, zlib.compress(NOTES), [("Content-Type", "text/plain"), ("Content-Encoding", "deflate")])
        elif path == "/trunc.bin":     # promises 1000 bytes, sends 10, hangs up
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", "1000")
            self.end_headers()
            self.wfile.write(b"0123456789")
            self.wfile.flush()
            self.close_connection = True
            self.connection.shutdown(socket.SHUT_RDWR)
        else:
            self._send(404, b"no such path\n", [("Content-Type", "text/plain")])


def socks_on(port):
    """A Socks5Server on a chosen port; socks5server only binds ephemeral ones."""
    s = Socks5Server()

    class Handler(socketserver.BaseRequestHandler):
        def handle(self):
            try:
                s._serve(self.request)
            except (OSError, ValueError, AssertionError, IndexError):
                pass

    class Server(socketserver.ThreadingTCPServer):
        allow_reuse_address = True
        daemon_threads = True

    s._server = Server(("127.0.0.1", port), Handler)
    threading.Thread(target=s._server.serve_forever, daemon=True).start()
    return s


# ---------------------------------------------------------------- the crawl's origin
#
# One deterministic origin for the crawl part (oa_parity.sh). Each site is a virtual tree,
# every directory of which answers in a listing style (Apache, nginx, or an API that serves
# a JSON listing to a POST), plus scripted answers for particular paths: a 503 that clears
# after N requests, a response held for a while, a body cut short, a redirect off the host.
# The answers depend on the site and on how many times a path was asked for, never on the
# time, so a second run of a site answers the same way. Every request is appended to the
# log as it arrives, "METHOD PATH?QUERY", so both programs' request counts can be compared.
# One process per run: the counters live in the process.

import gzip as _gzip
import html as _html
from urllib.parse import quote as _quote, unquote as _unquote

CORPUS = Path(__file__).resolve().parent / "listing_corpus"
LISTINGS = REPO / "tests" / "fixtures" / "listings"


class Resp:
    """One answer. `cut_at` sends the headers for the whole body, then only that many bytes,
    and hangs up: a body cut short."""

    def __init__(self, status=200, body=b"", ctype="text/html; charset=UTF-8", headers=(),
                 cut_at=None):
        self.status, self.body, self.ctype = status, body, ctype
        self.headers, self.cut_at = list(headers), cut_at


def _dir(files=None, dirs=None):
    return {"files": dict(files or {}), "dirs": dict(dirs or {})}


def _apache(title, entries, extra="", encoding="utf-8"):
    rows = ['<img src="/icons/back.gif" alt="[PARENTDIR]"> <a href="../">Parent Directory</a>'
            "                             -"]
    for name, is_dir, size in entries:
        href = _quote(name) + ("/" if is_dir else "")
        label = _html.escape(name) + ("/" if is_dir else "")
        shown = "-" if is_dir else str(size)
        rows.append(f'<img src="/icons/{"folder" if is_dir else "text"}.gif" alt="[ ]"> '
                    f'<a href="{href}">{label}</a>      2024-01-17 03:02    {shown}')
    page = ('<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 3.2 Final//EN">\n<html>\n <head>\n'
            f"  <title>Index of {_html.escape(title)}</title>\n </head>\n <body>\n"
            f"<h1>Index of {_html.escape(title)}</h1>\n<pre>" + "\n".join(rows) + f"\n{extra}<hr></pre>\n"
            "<address>Apache/2.4.52 (Ubuntu) Server at 127.0.0.1 Port 80</address>\n"
            "</body></html>\n")
    return page.encode(encoding, errors="replace")


def _nginx(title, entries, extra=""):
    rows = ['<a href="../">../</a>']
    for name, is_dir, size in entries:
        href = _quote(name) + ("/" if is_dir else "")
        label = _html.escape(name) + ("/" if is_dir else "")
        rows.append(f'<a href="{href}">{label}</a>                    02-Nov-2023 14:31   '
                    f'{"-" if is_dir else size}')
    page = (f"<html>\n<head><title>Index of {_html.escape(title)}</title></head>\n<body>\n"
            f"<h1>Index of {_html.escape(title)}</h1><hr><pre>" + "\n".join(rows) + f"\n{extra}"
            "</pre><hr></body>\n</html>\n")
    return page.encode("utf-8")


API_SHELL = (b"<!doctype html><html><head><title>files</title></head><body><div id='root'>"
             b"</div><script src='/assets/alist.js'></script></body></html>")


class Site:
    """A virtual tree, the style each directory answers in, and the scripted paths.

    specials maps an exact request path to f(site, method, path, query) -> Resp, or None for
    the site's normal answer. extras maps a directory path to raw anchors added to its listing.
    """

    def __init__(self, root, styles, specials=None, extras=None):
        self.root = root
        self.styles = styles
        self.specials = specials or {}
        self.extras = extras or {}
        self.port = 0
        self.hits = {}
        self.lock = threading.Lock()
        self.log = None

    def hit(self, path):
        """How many requests this path has had, this one included."""
        with self.lock:
            self.hits[path] = self.hits.get(path, 0) + 1
            return self.hits[path]

    def style_of(self, path):
        for prefix in sorted(self.styles, key=len, reverse=True):
            if prefix == "/" or path == prefix or path.startswith(prefix.rstrip("/") + "/"):
                return self.styles[prefix]
        return "apache"

    def node(self, path):
        """('dir', node) or ('file', bytes) for a URL path, or None."""
        parts = [_unquote(p) for p in path.split("/") if p]
        cur = self.root
        for i, part in enumerate(parts):
            last = i == len(parts) - 1
            if part in cur["dirs"]:
                cur = cur["dirs"][part]
                continue
            if last and part in cur["files"]:
                return ("file", cur["files"][part])
            return None
        return ("dir", cur)

    def listing(self, path, node):
        style = self.style_of(path)
        if style == "api":
            return Resp(200, API_SHELL, "text/html; charset=utf-8")
        entries = [(n, True, 0) for n in sorted(node["dirs"])] + \
                  [(n, False, len(b)) for n, b in sorted(node["files"].items())]
        extra = "".join(self.extras.get(path, ()))
        title = path if path.endswith("/") else path + "/"
        if style == "nginx":
            return Resp(200, _nginx(title, entries, extra), "text/html",
                        [("Server", "nginx/1.24.0")])
        return Resp(200, _apache(title, entries, extra))


def _api_json(site, asked):
    """What an API-style directory answers a POST with: AList's shape, as ApiServer has it."""
    found = site.node("/" + asked.strip("/"))
    if found is None or found[0] != "dir":
        return Resp(200, json.dumps({"code": 500, "message": "object not found"}).encode(),
                    "application/json")
    node = found[1]
    content = [{"name": n, "is_dir": True, "size": 0, "modified": "2024-01-01T00:00:00Z"}
               for n in sorted(node["dirs"])]
    content += [{"name": n, "is_dir": False, "size": len(b), "modified": "2024-01-01T00:00:00Z"}
                for n, b in sorted(node["files"].items())]
    body = json.dumps({"code": 200, "data": {"content": content, "total": len(content)}})
    return Resp(200, body.encode(), "application/json")


def _always(make):
    return lambda site, method, path, query: make(site)


def _flaky(times, make):
    """The first `times` requests for a path get make(); later ones the normal answer."""
    def special(site, method, path, query):
        return make(site) if site.hit(path) <= times else None
    return special


def _held(seconds):
    """The first request for the path waits; it gets the normal answer, late."""
    def special(site, method, path, query):
        if site.hit(path) == 1:
            time.sleep(seconds)
        return None
    return special


def _fixture_page(name, ctype="text/html"):
    data = (LISTINGS / name).read_bytes()
    return _always(lambda site: Resp(200, data, ctype))


def _corpus_page(name):
    data = (CORPUS / name).read_bytes()
    ctype = {".html": "text/html", ".json": "application/json", ".xml": "application/xml",
             ".txt": "text/plain"}[Path(name).suffix]
    return _always(lambda site: Resp(200, data, ctype))


def _tree_root():
    return _dir(dirs={
        "apache": _dir(
            files={"Ünïcode café.txt": b"u\n", "100% done.txt": b"p\n", "a+b=c.txt": b"plus\n",
                   "dup.bin": b"x" * 700, "README.txt": b"readme\n"},
            dirs={"deep": _dir(dirs={"inner": _dir(files={"buried.bin": b"b" * 1500})})}),
        "nginx": _dir(files={"x.iso": b"i" * 2100, "dup.bin": b"x" * 700},
                      dirs={"dir with space": _dir(files={"inside.txt": b"in\n"})}),
        "api": _dir(files={"api-file.txt": b"api\n"},
                    dirs={"apidir": _dir(files={"z.txt": b"z\n"})}),
        "paged": _dir(),
        "landing": _dir(),
        "afile": _dir(),
        "offsite": _dir(files={"off.txt": b"o\n"}),
    }, files={"top.bin": b"t" * 2048})


def _paged(site, method, path, query):
    # A bucket answers 1000 keys at a time; the continuation token asks for the rest.
    page = (LISTINGS / "s3_bucket.xml").read_bytes()
    if "continuation-token=" in query:
        page = page.replace(b"<IsTruncated>true", b"<IsTruncated>false").replace(
            b"files/dump.sql.gz", b"files/tail.bin")
    return Resp(200, page, "application/xml")


def _post_api(site, method, path, query):
    return None   # answered in _answer: the API takes its directory in the POST body


SITE_BUILDERS = {}


def _site(name):
    def register(build):
        SITE_BUILDERS[name] = build
        return build
    return register


@_site("tree")
def _build_tree():
    return Site(_tree_root(), styles={"/": "apache", "/nginx": "nginx", "/api": "api"},
                specials={"/paged/": _paged,
                          "/landing/": _fixture_page("not_an_index.html"),
                          "/afile/": _always(lambda s: Resp(200, b"this is a file\n",
                                                            "text/plain"))},
                extras={"/apache/": ['<a href="dup.bin">dup.bin</a>\n'] * 2,
                        "/": ['<a href="{offsite}">offsite, through another host name</a>\n']})


@_site("retry")
def _build_retry():
    names = ("alwaysfail", "big", "ok", "r404", "r500", "r503", "rcut", "roff", "roff-target")
    root = _dir(dirs={n: _dir(files={"x.bin": b"x\n"}) for n in names})
    root["dirs"]["big"]["files"].update({f"row{i:04d}.bin": b"r" * 10 for i in range(300)})
    specials = {
        "/r503/": _flaky(2, lambda s: Resp(503, b"busy", "text/plain", [("Retry-After", "0")])),
        "/r500/": _flaky(1, lambda s: Resp(500, b"oops", "text/plain")),
        "/r404/": _always(lambda s: Resp(404, b"gone", "text/plain")),
        "/rcut/": _flaky(1, lambda s: Resp(200, b"<html>cut", "text/html", cut_at=40)),
        "/roff/": _always(lambda s: Resp(302, b"", "text/html",
                                         [("Location", f"http://localhost:{s.port}/roff-target/")])),
        "/alwaysfail/": _always(lambda s: Resp(503, b"busy", "text/plain",
                                               [("Retry-After", "0")])),
    }
    return Site(root, styles={"/": "apache"}, specials=specials)


@_site("charset")
def _build_charset():
    def latin(site, method, path, query):
        body = _apache("/latin/", [("café.txt", False, 3)], encoding="iso-8859-1")
        return Resp(200, body, "text/html; charset=ISO-8859-1")

    def utf8_meta(site, method, path, query):
        body = ('<html><head><meta charset="utf-8"><title>Index of /utf8meta/</title></head>'
                '<body><h1>Index of /utf8meta/</h1><pre><a href="../">Parent Directory</a>\n'
                '<a href="na%C3%AFve.txt">naïve.txt</a>  2024-01-17 03:02  12\n</pre>'
                "</body></html>").encode("utf-8")
        return Resp(200, body, "text/html")

    def gz(site, method, path, query):
        body = _apache("/gz/", [("gzipped.txt", False, 9)])
        return Resp(200, _gzip.compress(body), "text/html; charset=UTF-8",
                    [("Content-Encoding", "gzip")])

    root = _dir(dirs={"latin": _dir(), "utf8meta": _dir(), "gz": _dir(),
                      "plain": _dir(files={"ok.txt": b"ok\n"})})
    return Site(root, styles={"/": "apache"},
                specials={"/latin/": latin, "/utf8meta/": utf8_meta, "/gz/": gz})


@_site("corpus")
def _build_corpus():
    names = sorted(p.name for p in CORPUS.iterdir()
                   if p.suffix in (".html", ".json", ".xml", ".txt"))
    root = _dir(dirs={f"c{i:02d}": _dir() for i in range(len(names))})
    specials = {f"/c{i:02d}/": _corpus_page(name) for i, name in enumerate(names)}
    return Site(root, styles={"/": "apache"}, specials=specials)


@_site("hold")
def _build_hold():
    # "held" sorts first: with one worker it is the job the crawl is waiting on.
    root = _dir(dirs={"held": _dir(files={"h.bin": b"h\n"}),
                      "s1": _dir(files={"a.bin": b"a\n"}),
                      "s2": _dir(files={"b.bin": b"b\n"})})
    return Site(root, styles={"/": "apache"}, specials={"/held/": _held(3.0)})


@_site("wide")
def _build_wide():
    root = _dir(dirs={f"d{i:02d}": _dir(files={"f.bin": b"f" * 64},
                                        dirs={"sub": _dir(files={"g.txt": b"g\n"})})
                      for i in range(12)})
    return Site(root, styles={"/": "apache"})


@_site("chain")
def _build_chain():
    node = _dir(files={"bottom.txt": b"bottom\n"})
    for depth in range(5, 0, -1):
        node = _dir(files={f"f{depth}.txt": b"x\n"}, dirs={f"c{depth}": node})
    return Site(node, styles={"/": "apache"})


@_site("api")
def _build_api():
    return Site(_tree_root(), styles={"/": "api"}, specials={"/api/fs/list": _post_api})


@_site("paged")
def _build_paged():
    # The bucket's listing is the root; a resumed or continued page comes with its token.
    return Site(_dir(), styles={"/": "apache"}, specials={"/": _paged})


@_site("landing")
def _build_landing():
    return Site(_dir(), styles={"/": "apache"},
                specials={"/": _fixture_page("not_an_index.html")})


SITES = tuple(SITE_BUILDERS)


def _crawl_handler(site):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.0"
        server_version = "Apache/2.4.52"
        sys_version = ""

        def log_message(self, *args):
            pass

        def _answer(self, method):
            path, _, query = self.path.partition("?")
            with site.lock:
                if site.log is not None:
                    with open(site.log, "a", encoding="utf-8") as fh:
                        fh.write(f"{method} {self.path}\n")
            body = b""
            if method == "POST":
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            resp = None
            if path in site.specials:
                resp = site.specials[path](site, method, path, query)
            if resp is None and method == "POST" and path == "/api/fs/list":
                try:
                    asked = json.loads(body or b"{}").get("path", "/")
                except ValueError:
                    asked = "/"
                resp = _api_json(site, str(asked))
            if resp is None:
                found = site.node(path)
                if found is None:
                    resp = Resp(404, b"no such path\n", "text/plain")
                elif found[0] == "file":
                    resp = Resp(200, found[1], "application/octet-stream")
                else:
                    resp = site.listing(path, found[1])
            self._send(resp)

        def _send(self, resp):
            self.send_response(resp.status)
            self.send_header("Content-Type", resp.ctype)
            for key, value in resp.headers:
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(resp.body)))
            self.end_headers()
            if resp.cut_at is not None:
                self.wfile.write(resp.body[:resp.cut_at])
                self.wfile.flush()
                self.close_connection = True
                return
            self.wfile.write(resp.body)

        def do_GET(self):
            self._answer("GET")

        def do_POST(self):
            self._answer("POST")

    return Handler


def serve_crawl(name, out, log, port):
    site = SITE_BUILDERS[name]()
    site.log = log
    httpd = ThreadingHTTPServer(("127.0.0.1", port), _crawl_handler(site))
    site.port = httpd.server_address[1]
    # Links that name this server by its other host name: off-site, and off-host redirects.
    for path, anchors in site.extras.items():
        site.extras[path] = [a.replace("{offsite}", f"http://localhost:{site.port}/offsite/")
                             for a in anchors]
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    Path(out).write_text(f"http://127.0.0.1:{site.port}")
    while True:
        time.sleep(3600)


def main() -> None:
    kind, arg, out = sys.argv[1:4]
    with ExitStack() as stack:
        if kind == "files":
            address = stack.enter_context(RangeServer(arg)).base
        elif kind == "files_norange":
            address = stack.enter_context(RangeServer(arg, ignore_ranges=True)).base
        elif kind == "probe":
            address = stack.enter_context(ProbeServer(**json.loads(arg))).base
        elif kind == "misc":
            httpd = ThreadingHTTPServer(("127.0.0.1", 0), Misc)
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            address = f"http://127.0.0.1:{httpd.server_address[1]}"
        elif kind == "socks":
            socks = [stack.enter_context(Socks5Server()) for _ in range(int(arg))]
            address = ",".join(s.address for s in socks)
        elif kind == "socks_refuse":
            socks = Socks5Server(reply_code=int(arg, 0))
            address = stack.enter_context(socks).address
        elif kind == "crawl":
            serve_crawl(arg, out, sys.argv[4], int(sys.argv[5]))
        elif kind == "socks_pair":
            for _ in range(200):
                if arg != "-":
                    base = int(arg)
                    socks_on(base)
                    socks_on(base + 1)
                    break
                probe = socket.socket()
                probe.bind(("127.0.0.1", 0))
                base = probe.getsockname()[1]
                probe.close()
                try:
                    socks_on(base)
                    socks_on(base + 1)
                    break
                except OSError:
                    continue
            else:
                sys.exit("oa_servers.py: no two consecutive free ports")
            address = str(base)
        else:
            sys.exit(f"oa_servers.py: unknown kind {kind!r}")
        Path(out).write_text(address)
        while True:
            time.sleep(3600)


if __name__ == "__main__":
    main()
