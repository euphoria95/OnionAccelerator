"""One local origin for the fetcher's parity check. It serves the responses the fetch rules have
to handle, most of which a normal HTTP framework will not produce: a body cut short, a reset in
the middle of a body, a trickle, HTTP/1.0 with no length, chunked framing that stops early, and
codings that do not decode. It also echoes back what it received, so the request each side sent
can be compared on the wire.

    python3 -I fetch_server.py <port-file>

Binds 127.0.0.1 on an ephemeral port and writes the port to <port-file>. Runs until killed.
`/reset` clears the one-shot state the flaky routes use; the parity script calls it between the
two drivers so each sees the same first request.
"""

import email.utils
import gzip
import json
import socket
import socketserver
import struct
import sys
import threading
import time
import zlib

PAGE = b'<html><body><a href="x/">x/</a></body></html>'
REASONS = {
    200: "OK", 201: "Created", 202: "Accepted", 204: "No Content", 206: "Partial Content",
    301: "Moved Permanently", 302: "Found", 303: "See Other", 304: "Not Modified",
    307: "Temporary Redirect", 308: "Permanent Redirect", 400: "Bad Request",
    401: "Unauthorized", 402: "Payment Required", 403: "Forbidden", 404: "Not Found",
    405: "Method Not Allowed", 408: "Request Timeout", 410: "Gone", 414: "URI Too Long",
    418: "I'm a Teapot", 425: "Too Early", 429: "Too Many Requests", 451: "Unavailable For Legal Reasons",
    500: "Internal Server Error", 501: "Not Implemented", 502: "Bad Gateway",
    503: "Service Unavailable", 504: "Gateway Timeout", 505: "HTTP Version Not Supported",
    522: "Connection Timed Out", 523: "Origin Unreachable", 524: "A Timeout Occurred",
    599: "Odd", 600: "Odder",
}
_lock = threading.Lock()
_seen: set = set()


def zstd_bytes(data):
    try:
        from compression import zstd  # Python 3.14's standard library
    except ImportError:
        return None
    return zstd.compress(data)


def raw_deflate(data):
    c = zlib.compressobj(wbits=-15)
    return c.compress(data) + c.flush()


class Handler(socketserver.StreamRequestHandler):
    timeout = 30

    def handle(self):
        try:
            self._handle()
        except OSError:
            pass  # the client went away, or a reset was asked for

    def _handle(self):
        line = self.rfile.readline(65537)
        if not line:
            return
        method, target, _ = line.decode("latin-1").rstrip("\r\n").split(" ", 2)
        self.method = method
        headers = []
        while True:
            raw = self.rfile.readline(65537)
            if raw in (b"\r\n", b"\n", b""):
                break
            name, _, value = raw.decode("latin-1").rstrip("\r\n").partition(":")
            headers.append((name.strip(), value.strip()))
        lowered = {n.lower(): v for n, v in headers}
        length = int(lowered.get("content-length") or 0)
        body = self.rfile.read(length) if length else b""
        path = target.split("?", 1)[0]
        self._route(method, path, headers, body)

    # ------------------------------------------------------------------ writing

    def raw(self, data):
        self.wfile.write(data)
        self.wfile.flush()

    def reset(self):
        """Close with a reset rather than a FIN."""
        self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        self.connection.close()

    def reply(self, status, headers=(), body=b"", *, length=True, close=True):
        """A complete response. Every reply says `Connection: close` unless `close` is false, so a
        client never reuses the connection: a server that closes silently is the case the
        keep-alive route tests on purpose."""
        names = {n.lower() for n, _ in headers}
        out = [f"HTTP/1.1 {status} {REASONS.get(status, 'Status')}\r\n".encode("latin-1")]
        for name, value in headers:
            out.append(f"{name}: {value}\r\n".encode("latin-1"))
        if length and "content-length" not in names and "transfer-encoding" not in names:
            out.append(f"Content-Length: {len(body)}\r\n".encode())
        if close and "connection" not in names:
            out.append(b"Connection: close\r\n")
        out.append(b"\r\n")
        if self.method == "HEAD":
            body = b""
        self.raw(b"".join(out) + body)

    # ------------------------------------------------------------------ routes

    def _route(self, method, path, headers, body):
        if path == "/reset":
            with _lock:
                _seen.clear()
            return self.reply(200, [("Content-Type", "text/plain")], b"reset")
        if path == "/echo":
            doc = {
                "method": method,
                "headers": [[n.lower(), v] for n, v in headers],
                "body": body.decode("utf-8", "replace"),
            }
            return self.reply(200, [("Content-Type", "text/plain; charset=utf-8")],
                              json.dumps(doc).encode())
        if path == "/ok/" or path == "/ok":
            return self.reply(200, [("Content-Type", "text/html; charset=utf-8")], PAGE)
        if path.startswith("/s/"):
            code = int(path[3:])
            if code in (204, 304):
                return self.reply(code, [("Content-Type", "text/html")], length=False)
            extra = [("Retry-After", "7")] if code == 429 else []
            return self.reply(code, [("Content-Type", "text/html")] + extra, b"<p>status</p>")
        if path.startswith("/ra/"):
            value = {
                "digits": "120",
                "date-future": email.utils.formatdate(time.time() + 3600, usegmt=True),
                "date-past": "Wed, 21 Oct 2015 07:28:00 GMT",
                "garbage": "soon",
                "empty": "",
                "neg": "-5",
                "float": "1.5",
            }[path[4:]]
            return self.reply(503, [("Content-Type", "text/html"), ("Retry-After", value)], b"busy")
        if path.startswith("/redir/"):
            return self._redirect(path[len("/redir/"):])
        if path.startswith("/ct/"):
            return self._content_type(path[4:])
        if path.startswith("/cs/"):
            return self._charset(path[4:])
        if path.startswith("/enc/"):
            return self._coding(path[5:])
        if path == "/cut/len":
            return self.reply(200, [("Content-Type", "text/html"), ("Content-Length", "100")],
                              b"short", length=False)
        if path == "/cut/chunked":
            return self.raw(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n"
                            b"Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n")
        if path == "/chunked/ok":
            return self.raw(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n"
                            b"Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n there\r\n0\r\n\r\n")
        if path == "/http10":
            return self.raw(b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\nhello there")
        if path == "/http11/nolen":
            return self.raw(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>until close</p>")
        if path == "/cut/gzip":
            full = gzip.compress(PAGE)
            return self.raw(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\n"
                            b"Content-Length: %d\r\n\r\n" % len(full) + full[:20])
        if path == "/reset/mid":
            self.raw(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 100\r\n\r\n<p>part")
            return self.reset()
        if path == "/keepalive-silent":
            # A complete answer that does not say the connection is closing, then a close: the
            # client's pool still holds the connection, and the next request finds it dead.
            return self.reply(200, [("Content-Type", "text/html")], PAGE, close=False)
        if path == "/reset/head":
            return self.reset()
        if path == "/flaky/get":
            with _lock:
                first = path not in _seen
                _seen.add(path)
            if first:
                return  # close with no bytes: the client sees an end of file before the status
            return self.reply(200, [("Content-Type", "text/html")], PAGE)
        if path == "/flaky/post":
            return  # always close with no bytes
        if path == "/silent":
            time.sleep(5)
            return self.reply(200, [("Content-Type", "text/html")], PAGE)
        if path == "/trickle":
            self.raw(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 100000\r\n\r\n")
            for _ in range(60):
                self.raw(b"x")
                time.sleep(0.3)
            return
        if path == "/trickle-head":
            self.raw(b"HTTP/1.1 200 OK\r\nX-Pad: ")
            for _ in range(40):
                self.raw(b"a")
                time.sleep(0.1)
            return self.raw(b"\r\nContent-Type: text/html\r\n\r\n" + PAGE)
        if path == "/huge":
            return self.reply(200, [("Content-Type", "text/html")], b"<p>" + b"x" * 200_000 + b"</p>")
        if path == "/dupe":
            return self.reply(200, [("Content-Type", "text/html"), ("Set-Cookie", "a=1"),
                                    ("Set-Cookie", "b=2"), ("X-Case", "one")], PAGE)
        if path == "/case":
            return self.reply(200, [("CONTENT-type", "text/html")], PAGE)
        return self.reply(404, [("Content-Type", "text/plain")], b"no route")

    def _redirect(self, rest):
        if rest in ("301", "302", "303", "307", "308"):
            return self.reply(int(rest), [("Location", "/ok/")])
        if rest == "post307":
            return self.reply(307, [("Location", "/echo")])
        if rest == "post303":
            return self.reply(303, [("Location", "/echo")])
        if rest == "abs-offhost":
            return self.reply(302, [("Location", "http://other.test:9/x/")])
        if rest == "noloc":
            return self.reply(301, [])
        if rest == "empty":
            return self.reply(302, [("Location", "")])
        if rest == "rel":
            return self.reply(302, [("Location", "../ok/?q=1#frag")])
        if rest == "js":
            return self.reply(302, [("Location", "javascript:alert(1)")])
        if rest == "spaces":
            return self.reply(302, [("Location", "   /ok/   ")])
        if rest == "unicode":
            return self.reply(302, [("Location", "/caf\u00e9/".encode("utf-8").decode("latin-1"))])
        if rest == "self":
            return self.reply(302, [("Location", "/redir/self")])
        if rest.startswith("chain/"):
            _, n, limit = rest.split("/")
            if int(n) >= int(limit):
                return self.reply(200, [("Content-Type", "text/html")], PAGE)
            return self.reply(302, [("Location", f"/redir/chain/{int(n) + 1}/{limit}")])
        return self.reply(404, [], b"no redirect")

    def _content_type(self, form):
        table = {
            "html": ("text/html; charset=utf-8", PAGE),
            "json": ("application/json", b'{"a": 1}'),
            "xml": ("application/xml", b"<a/>"),
            "xhtml": ("application/xhtml+xml", PAGE),
            "plain": ("text/plain", b"plain text"),
            "upper": ("TEXT/HTML", PAGE),
            "octet": ("application/octet-stream", b"ABCDEFGHI"),
            "png": ("image/png", b"\x89PN"),
            "spaces": ("  text/html  ;charset=utf-8", PAGE),
            "empty": ("", b"hello"),
        }
        if form == "none":
            return self.reply(200, [], b"hello")
        if form == "none-nolen":
            return self.reply(200, [], b"hello", length=False)
        ctype, data = table[form]
        return self.reply(200, [("Content-Type", ctype)], data)

    def _charset(self, name):
        table = {
            "latin1": ("text/html; charset=latin-1", "caf\u00e9".encode("latin-1")),
            "cp1252": ("text/html; charset=cp1252", b"\x80\x93x\x94"),
            "cp1252-undef": ("text/html; charset=cp1252", b"a\x81b"),
            "utf16-bom": ("text/html; charset=utf-16", "hi".encode("utf-16")),
            "utf16le": ("text/html; charset=utf-16-le", "hi".encode("utf-16-le")),
            "utf16be-bom": ("text/html; charset=utf-16", b"\xfe\xff\x00h\x00i"),
            "utf8-bom": ("text/html; charset=utf-8", b"\xef\xbb\xbfhi"),
            "utf8sig": ("text/html; charset=utf-8-sig", b"\xef\xbb\xbfhi"),
            "unknown": ("text/html; charset=no-such", "caf\u00e9".encode("utf-8")),
            "quoted": ('text/html; charset="iso-8859-1"', "caf\u00e9".encode("latin-1")),
            "rfc2231": ("text/html; charset*=utf-8''caf%C3%A9", "caf\u00e9".encode("utf-8")),
            "koi8r": ("text/html; charset=koi8-r", b"\xc1"),
            "sjis": ("text/html; charset=shift_jis", "\u3042".encode("shift_jis")),
            "cp437": ("text/html; charset=cp437", b"\x80"),
            "ascii": ("text/html; charset=ascii", b"a\xffb"),
            "big5": ("text/html; charset=big5", "\u4e2d".encode("big5")),
            "gb2312": ("text/html; charset=gb2312", "\u4e2d".encode("gb2312")),
            "cp1251": ("text/html; charset=windows-1251", b"\xc1"),
            "empty": ("text/html; charset=", "caf\u00e9".encode("utf-8")),
            "second": ("text/html; charset=utf-8; charset=latin-1", "caf\u00e9".encode("utf-8")),
            "upper-alias": ("text/html; charset=ISO8859-1", "caf\u00e9".encode("latin-1")),
        }
        ctype, data = table[name]
        return self.reply(200, [("Content-Type", ctype)], data)

    def _coding(self, name):
        page = PAGE
        gz = gzip.compress(page)
        zstd = zstd_bytes(page)
        table = {
            "gzip": ("gzip", gz),
            "GZIP": ("GZIP", gz),
            "gzip-multi": ("gzip", gzip.compress(b"<p>a</p>") + gzip.compress(b"<p>b</p>")),
            "gzip-junk": ("gzip", gz + b"stray bytes after the end"),
            "gzip-zeros": ("gzip", gz + bytes(64)),
            "gzip-short-junk": ("gzip", gz + b"\r\n"),
            "gzip-trunc": ("gzip", gz[: len(gz) // 2]),
            "gzip-bad": ("gzip", b"not gzip at all"),
            "deflate-zlib": ("deflate", zlib.compress(page)),
            "deflate-raw": ("deflate", raw_deflate(page)),
            "deflate-bad": ("deflate", b"garbage!!"),
            "deflate-junk": ("deflate", zlib.compress(page) + b"stray"),
            "deflate-trunc": ("deflate", zlib.compress(page)[:-6]),
            "br": ("br", b"xx"),
            "compress": ("compress", page),
            "identity": ("identity", page),
            "empty": ("gzip", b""),
            "zstd": ("zstd", zstd if zstd is not None else b""),
        }
        coding, data = table[name]
        return self.reply(200, [("Content-Type", "text/html"), ("Content-Encoding", coding)], data)


if __name__ == "__main__":
    socketserver.ThreadingTCPServer.allow_reuse_address = True
    socketserver.ThreadingTCPServer.daemon_threads = True
    server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler)
    with open(sys.argv[1], "w", encoding="ascii") as fh:
        fh.write(str(server.server_address[1]))
    server.serve_forever()
