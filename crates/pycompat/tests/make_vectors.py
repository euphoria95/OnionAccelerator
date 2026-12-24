"""Regenerate vectors.json from the running interpreter's urllib.parse.

    python3 -I crates/pycompat/tests/make_vectors.py > crates/pycompat/tests/vectors.json

Every case is asked of CPython and the answer recorded, so the Rust side is tested
against what the reference actually does rather than against what anyone remembers.
"""
import json
import posixpath
import sys
from urllib.parse import (parse_qsl, quote, quote_plus, unquote, unquote_plus, urldefrag,
                          urlencode, urljoin, urlparse, urlsplit, urlunsplit)

URLS = [
    "http://example.onion/a/b/c.txt", "HTTP://Example.ONION:8080/A?q=1#f", "//host/p",
    "/abs/path?x=1", "rel/path", "", "http://h", "http://h/", "http://h?q", "http://h#f",
    "http://u:p@h:1/x", "http://u@h/", "http://[::1]:8080/x", "http://[fe80::1%eth0]/",
    "http://[::1", "http://::1]/", "http://[127.0.0.1]/", "http://[v1.fe]/", "http://[vz.x]/",
    "  http://h/lead", "http://h/t\tab\nnl\r", "mailto:a@b", "a:b", "1http://x", "http:x",
    "http://h/%7Euser/%2F", "http://h/;p?q", "http://h/a;b/c;d", "/events;x?y=1",
    "http://h:/x", "http://h:abc/", "http://h:99999/", "http://É.onion/é",
    "http://h/a#b#c", "http://h/a?b?c", "file:///etc/passwd", "s3://bucket/key",
]
BASES = ["http://h/a/b/c", "http://h/a/b/", "http://h", "http://h/", "http://h/a?q#f",
         "https://h/x/y.php?p=1", ""]
REFS = ["d", "./d", "../d", "../../../d", "/d", "//other/d", "?q2", "#f2", "", ".", "..",
        "d/", "d/./e/../f", "http://x/y", "https:rel", "http:rel", "mailto:x", "a//b",
        "./", "../", "?", "#", "d?x#y", "%2e%2e/d", "  d", "javascript:alert(1)"]
QUOTED = ["abc", "a%20b", "%E2%82%AC", "%e2%82", "%zz", "%4", "%", "é%20", "%C3é", "a+b",
          "%2B+%20", "%F0%9F%98%80", "%ff%fe", "", "100%"]
TO_QUOTE = ["abc def", "a/b", "é", "~_.-", "a+b&c=d", "😀", "/a b/c?", "", "%"]
QS = ["a=1&b=2", "a=1&a=2", "a", "a=", "=v", "&&a=1&", "a=1;b=2", "k=a+b%20c", "x=%zz",
      "kinds=crawl.file&match=(?i)passw", "since=1&since=2", "token=s%C3%A9"]
PATHS = ["", "/", "//", "///", "/a/./b/../c", "a/../..", "../a", "/../a", "a//b/", ".",
         "/a/b/..", "//a/b", "///a/b", "a/./"]

def guard(fn):
    try:
        return {"ok": fn()}
    except ValueError as e:
        return {"err": str(e)}

def split(u):
    s = urlsplit(u)
    out = {"parts": list(s), "hostname": s.hostname, "username": s.username,
           "password": s.password, "geturl": s.geturl()}
    try:
        out["port"] = s.port
    except ValueError as e:
        out["port_err"] = str(e)
    p = urlparse(u)
    out["parse_path"], out["params"] = p.path, p.params
    return out

vec = {
    "split": [{"url": u, **guard(lambda u=u: split(u))} for u in URLS],
    "join": [{"base": b, "ref": r, **guard(lambda b=b, r=r: urljoin(b, r))}
             for b in BASES for r in REFS],
    "defrag": [{"url": u, **guard(lambda u=u: list(urldefrag(u)))} for u in URLS],
    "unquote": [{"s": s, "unquote": unquote(s), "unquote_plus": unquote_plus(s)}
                for s in QUOTED],
    "quote": [{"s": s, "slash": quote(s), "none": quote(s, safe=""),
               "plus": quote_plus(s), "plus_slash": quote_plus(s, safe="/")}
              for s in TO_QUOTE],
    "qs": [{"qs": q, "blank": parse_qsl(q, keep_blank_values=True),
            "noblank": parse_qsl(q)} for q in QS],
    "urlencode": [{"pairs": pairs, "out": urlencode([tuple(p) for p in pairs])} for pairs in
                  [[["a", "1"], ["b", "x y"]], [["k", "a&b=c"], ["é", "/"]], []]],
    "unsplit": [{"parts": list(urlsplit(u)), "out": urlunsplit(urlsplit(u))}
                for u in URLS if guard(lambda u=u: urlsplit(u)).get("ok")],
    "normpath": [{"path": p, "out": posixpath.normpath(p)} for p in PATHS],
}
json.dump(vec, sys.stdout, ensure_ascii=False, indent=1)
print()
