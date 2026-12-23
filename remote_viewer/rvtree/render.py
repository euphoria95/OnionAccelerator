"""Output renderers.

``ndjson`` is the streaming one: it emits each entry as it is discovered, so a tree
with millions of members stays usable and a run interrupted halfway still leaves
something behind. ``tree`` and ``json`` necessarily buffer.
"""

from __future__ import annotations

import datetime as _dt
import json
import math
import re
import sys
from typing import Iterable, Iterator, Optional, TextIO

from .model import DIR, Entry
from .util import human_bytes

BRANCH = "├── "
LAST = "└── "
VERT = "│   "
BLANK = "    "

# A tree this deep is not one anybody reads, and drawing it costs the square of its depth.
MAX_DEPTH = 200

# Control characters, the ones that reorder text on screen, line separators, and lone
# surrogates (which is how tarfile spells a name that is not UTF-8, and which a strict
# stdout refuses).
_UNSAFE = re.compile("[\x00-\x1f\x7f-\x9f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069\ufeff"
                     "\ud800-\udfff]")


def safe(text: str) -> str:
    """``text`` for a terminal: nothing in it can move the cursor or redraw a line.

    A name in an archive is chosen by whoever made it. Printed raw it could erase the
    lines above it or draw an entry that is not there.
    """
    return _UNSAFE.sub(
        lambda m: f"\\x{ord(m[0]):02x}" if ord(m[0]) < 256 else f"\\u{ord(m[0]):04x}", text)


class _Node:
    __slots__ = ("name", "children", "entry")

    def __init__(self, name: str):
        self.name = name
        self.children: dict[str, _Node] = {}
        self.entry: Optional[Entry] = None

    def add(self, parts: list[str], entry: Entry) -> None:
        node = self
        for part in parts:
            node = node.children.setdefault(part, _Node(part))
        node.entry = entry


def build_tree(entries: Iterable[Entry]) -> _Node:
    root = _Node("")
    for entry in entries:
        parts = [p for p in entry.path.replace("\\", "/").split("/") if p not in ("", ".")]
        if len(parts) > MAX_DEPTH:
            parts[MAX_DEPTH - 1 :] = ["/".join(parts[MAX_DEPTH - 1 :])]
        if parts:
            root.add(parts, entry)
    return root


def render_tree(entries: Iterable[Entry], out: TextIO = sys.stdout, show_size: bool = True) -> None:
    root = build_tree(entries)
    out.write(".\n")
    _render_children(root, "", out, show_size)


def _render_children(root: _Node, prefix: str, out: TextIO, show_size: bool) -> None:
    def ordered(node: _Node) -> list[_Node]:
        # Directories first, then files, each alphabetically. Reversed, to pop from the end.
        return sorted(node.children.values(), key=lambda n: (not _is_dir(n), n.name.lower()),
                      reverse=True)

    # A stack and not recursion: how deep a tree goes is up to the archive.
    stack = [(prefix, ordered(root))]
    while stack:
        prefix, items = stack[-1]
        if not items:
            stack.pop()
            continue
        child = items.pop()
        last = not items
        out.write(f"{prefix}{LAST if last else BRANCH}{_label(child, show_size)}\n")
        if child.children:
            stack.append((prefix + (BLANK if last else VERT), ordered(child)))


def _is_dir(node: _Node) -> bool:
    if node.children:
        return True
    return node.entry is not None and node.entry.kind == DIR


def _label(node: _Node, show_size: bool) -> str:
    entry = node.entry
    name = safe(node.name)
    if _is_dir(node):
        return name + "/"
    if entry is None:
        return name
    if entry.kind == "symlink" and entry.linkname:
        return f"{name} -> {safe(entry.linkname)}"
    if show_size:
        return f"{name}  ({human_bytes(entry.size)})"
    return name


def render_long(entries: Iterable[Entry], out: TextIO = sys.stdout) -> None:
    for entry in entries:
        suffix = f" -> {safe(entry.linkname)}" if entry.linkname else ""
        when = _when(entry.mtime)
        out.write(f"{entry.mode_string()} {entry.size:>12,} {when}  {safe(entry.path)}{suffix}\n")


def _when(mtime: Optional[float]) -> str:
    if mtime:
        try:
            when = _dt.datetime(1970, 1, 1) + _dt.timedelta(seconds=mtime)
            return when.strftime("%Y-%m-%d %H:%M")
        except (ValueError, OverflowError):
            pass                            # a date no calendar has
    return "-" * 16


def render_json(entries: Iterable[Entry], out: TextIO = sys.stdout, meta: Optional[dict] = None) -> None:
    payload = {"entries": [as_dict(e) for e in entries]}
    if meta:
        payload["meta"] = meta
    json.dump(payload, out, indent=2)
    out.write("\n")


def render_ndjson(entries: Iterator[Entry], out: TextIO = sys.stdout) -> int:
    count = 0
    for entry in entries:
        out.write(json.dumps(as_dict(entry), separators=(",", ":")) + "\n")
        out.flush()
        count += 1
    return count


def as_dict(entry: Entry) -> dict:
    """One entry as the object every JSON shape emits.

    Public because it is the wire format: ``-f json``, ``-f ndjson`` and the live event
    stream all have to describe a member the same way, and the way to guarantee that is
    for all three to call this.
    """
    d = {
        "path": entry.path,
        "size": entry.size,
        "kind": entry.kind,
    }
    if entry.csize is not None:
        d["csize"] = entry.csize
    if entry.mtime is not None and math.isfinite(entry.mtime):   # NaN is not JSON
        d["mtime"] = entry.mtime
    if entry.mode is not None:
        d["mode"] = entry.mode
    if entry.linkname:
        d["linkname"] = entry.linkname
    return d
