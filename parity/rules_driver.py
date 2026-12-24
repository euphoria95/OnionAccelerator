"""The reference side of parity/rules_parity.sh: index/rules.py on generated inputs.

    rules_driver.py gen-paths OUT SEED        write the path corpus (JSON array)
    rules_driver.py gen-patterns OUT SEED     write the pattern corpus (JSON array)
    rules_driver.py paths IN [SCOPE]          JSON array of paths -> hits, as JSON
    rules_driver.py patterns IN               JSON array of cases -> verdicts, as JSON
    rules_driver.py compare KIND PY RS        print where two outputs differ

Prints the same shapes as crates/index/examples/rules_driver.rs. Stdlib only, and it reads
no file of the user's: the corpus is built from the shipped packs and from fixed lists.
"""

import json
import warnings
import os
import random
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.environ["OA_REFERENCE"]
sys.path.insert(0, REPO)

warnings.simplefilter("ignore")
from index import rules as R  # noqa: E402


# ----------------------------------------------------------------------- the paths


PATH_PARTS = ["it", "keys", "id_rsa", "payroll", "Bank Statement", "backup", "mail", "archive.pst",
              "-", ".", "_", "x", "İ", "ß", "ſ", "\u212a", "é", "中", "20", "2024", "\u00a0",
              "Example Corp", "passport", "dump.sql", ".env", "ntds.dit", "tree!", "~", "%20"]


def path_corpus(seed, target=10000):
    rnd = random.Random(seed)
    rules = R.load_rules()
    seen = []
    for rule in rules.rules:
        seen.extend(rule.positive)
        seen.extend(rule.negative)
    out = []
    for ex in seen:
        out.append(ex)
        out.append(ex.upper())
        out.append(ex.lower())
        out.append("/x/" + ex)
        out.append(ex + "/")
        out.append(ex.replace("/", "\\"))
        out.append("/" + "d" * 1100 + ex)                 # longer than MAX_MATCH
        out.append(ex + "\n")
        out.append("/İ" + ex + "ß")
        out.append("/" + ex.replace(".", "\u0130."))
    while len(out) < target:
        k = rnd.randint(1, 7)
        segs = [rnd.choice(PATH_PARTS) for _ in range(k)]
        sep = rnd.choice(["/", "/", "/", "\\", "//"])
        p = sep.join(segs)
        if rnd.random() < 0.2:
            p = p.upper()
        if rnd.random() < 0.05:
            p = p + "x" * rnd.randint(1000, 1200)
        out.append(p)
    return out[:max(target, len(out))]


# ----------------------------------------------------------------------- the patterns

LITERALS = list("abAB1.-_/ ") + ["é", "İ", "ß", "ς", "σ", "\u212a", "ſ", "ı", "I", "i", "k", "K",
                                 "\n", "中", "ǅ", "#", "&", "~", "\t", "\u0301"]
ESCAPES = [r"\d", r"\D", r"\w", r"\W", r"\s", r"\S", r"\b", r"\B", r"\A", r"\Z", r"\z", r"\.",
           r"\-", r"\t", r"\n", r"\x41", r"\u00e9", r"\U0001F600", r"\101", r"\0", r"\ ",
           r"\#", r"\&", r"\~", r"\\", r"\b", r"\a", r"\f", r"\v", r"\r"]
CLASS_ITEMS = ["a", "z", "A-Z", "a-z", "0-9", r"\d", r"\w", r"\s", r"\W", r"\S", r"\D",
               "-", "]", "^", "é-ü", "İ", r"\b", r"\t", "_", "ß", "ſ", "\u212a", r"\x41", r"\u0130"]
JUNK = list("()[]{}*+?\\|^$#x:=!<>-,") + [r"\q", r"\N", "(?", "(?P", "{2,1}", "**", "??"]
FLAG_HEADS = ["(?i)", "(?m)", "(?s)", "(?x)", "(?a)", "(?u)", "(?i)(?m)", "(?L)", "(?ai)", "(?au)",
              "(?-i)", "(?i-s)", "(?#c)(?i)"]
SCOPED = ["(?i:", "(?-i:", "(?s:", "(?m:", "(?x:", "(?a:", "(?i-s:", "(?ai:", "(?u:"]


def gen_atom(rnd, depth, names):
    r = rnd.random()
    if depth <= 0 or r < 0.45:
        pool = rnd.random()
        if pool < 0.55:
            return rnd.choice(LITERALS)
        if pool < 0.8:
            return rnd.choice(ESCAPES)
        if pool < 0.9:
            return rnd.choice([".", "^", "$"])
        return "[" + ("^" if rnd.random() < 0.3 else "") + "".join(
            rnd.choice(CLASS_ITEMS) for _ in range(rnd.randint(1, 4))) + "]"
    if r < 0.55:
        return "(" + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.6:
        return "(?:" + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.63:
        name = "g%d" % len(names)
        names.append(name)
        return "(?P<%s>" % name + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.68:
        return rnd.choice(["(?=", "(?!"]) + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.73:
        return rnd.choice(["(?<=", "(?<!"]) + gen_fixed(rnd, names) + ")"
    if r < 0.76:
        return "(?>" + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.82:
        return rnd.choice(SCOPED) + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.86:
        n = rnd.randint(1, 2)
        return "(?(%d)" % n + gen_seq(rnd, depth - 1, names) + "|" + gen_seq(rnd, depth - 1, names) + ")"
    if r < 0.9 and names:
        return "(?P=%s)" % rnd.choice(names)
    if r < 0.93:
        return "\\%d" % rnd.randint(1, 3)
    return rnd.choice(LITERALS)


def gen_fixed(rnd, names):
    """A look-behind body: mostly fixed width, sometimes not (that must be refused)."""
    parts = [rnd.choice(["a", "b", "é", r"\d", r"\w", "[ab]", ".", r"\s", "İ", "k"])
             for _ in range(rnd.randint(0, 3))]
    if rnd.random() < 0.15:
        parts.append(rnd.choice(["a?", "b*", "(a|bc)", "[ab]{1,2}"]))
    return "".join(parts)


def gen_quant(rnd):
    r = rnd.random()
    q = rnd.choice(["*", "+", "?", "{2}", "{2,}", "{1,3}", "{,2}", "{,}", "{0}", "{3,2}", "{2,1}"])
    if r < 0.15:
        q += "?"
    elif r < 0.25:
        q += "+"
    return q


def gen_seq(rnd, depth, names):
    out = []
    for _ in range(rnd.randint(0, 4)):
        atom = gen_atom(rnd, depth, names)
        if rnd.random() < 0.35:
            atom += gen_quant(rnd)
        out.append(atom)
        if rnd.random() < 0.08:
            out.append(rnd.choice(JUNK))
    seq = "".join(out)
    if rnd.random() < 0.15:
        seq += "|" + gen_seq(rnd, max(depth - 1, 0), names)
    return seq


HANDWRITTEN = [
    r"(?:a+)?", r"(?:a+)*", r"(?:a+)+", r"a{2,}", r"(?:a{2,})*", r"(a|b+)*", r"(a|b)*", r"(?:a|b)*",
    r"[ab]*", r"(?:[ab]+)*", r"(a+)+$", r"(.*)*x", r"(a*)*b", r"^(\w+\s?)*$", r"(x+x+)+y",
    r"(?:ab){1,3}c", r"x(\d+)y(\d+)z", r"(?i)\bPO-\d{6}\b", r"a+b+c+", r"(foo|bar)+", r"[^/]*\.pdf$",
    r"(?:a?)*", r"(?:a|)*", r"(?:)*", r"()*", r"(?=a)*", r"(?!a)+b", r"\b+", r"^*", r"a**",
    r"a*?+", r"a{2}{3}", r"a{,}", r"a{,5}", r"a{}", r"a{", r"a{1", r"a{1,2", r"{", r"}", r"a}",
    r"[]a]", r"[a-]", r"[-a]", r"[\d-z]", r"[z-a]", r"[\w]", r"[^\W]", r"[\D\S]", r"\1(a)",
    r"(a)\1", r"(?i)(a)\1", r"(?i)(\u0130)\1", r"(a)(?(1)b|c)", r"(?(1)a|b|c)", r"(?(2)a)",
    r"(?<=a|bc)x", r"(?<=ab)x", r"(?<=a+)x", r"(?<!a)x", r"(?<!)x", r"(?!)", r"(?=)", r"(?<=)",
    r"(?<=(a)\1)b", r"(?<x)b", r"(?P<n>a)(?P<n>b)", r"(?P<1a>x)", r"(?P<a-b>x)", r"(?P=zz)",
    r"(?P<>x)", r"(?Px)", r"(?#unterminated", r"(?", r"(?z)", r"(?i", r"(?i-", r"(?-", r"(?-i",
    r"(?ii)", r"(?aa)", r"(?au)", r"(?L)a", r"(?i:a", r"(?-i:a)", r"(?i-i:a)", r"(?x-i:a)",
    r"a(?i)b", r"(?i)a(?i)b", r"(?i)(?i)a", r"(?a)(?u)a", r"(?u)(?a)", r"(?a-u:x)", r"(?>a+)+",
    r"(?>a)*", r"(?>)", r"a\z", r"a\Z", r"\Aa", r"a$", r"^a", r"(?m)^a$", r"a$\n", r"\Z\z",
    r"\q", r"\8", r"\1", r"\12", r"\400", r"\777", r"\0", r"\09", r"\x4", r"\x", r"\xZZ",
    r"\u12", r"\U00110000", r"\U0010FFFF", r"\N{EM DASH}", r"\N", r"\N{", r"\U0001F600",
    r"\uD800", r"[\uD800]", r"[\q]", r"[\b]", r"[\B]", r"[\z]", r"[\N{EM DASH}]", r"[\400]",
    r"(", r")", r"((a)", r"(a))", r"[a", r"[", r"[]", r"[^]", r"[]]", r"\\", "a\\", "[\\",
    r"a|", r"|", r"", r"(?:)", r"(?#)", r"(?#a)b", r"a(?#x)*", r"^$", r"\b\B", r"\s+\S*",
    r"(?x) a b c # comment", r"(?x)a\ b", r"(?x)[ ]a", r"(?x: a b )", r"(?x)a{2, 3}",
    "(?x)\na\n#c\nb", "a\nb$", "(?m)a$\n", "(?s).+", ".", "(?s:.)", "[^a]", "(?i)[^a]",
    "(?i)ß", "(?i)ẞ", "(?i)σ", "(?i)ς", "(?i)İ", "(?i)i", "(?i)[i]", "(?i)[ı]", "(?i)k",
    "(?i)[\u212a]", "(?i)ſ", "(?i)s", "(?ai)k", "(?a)ǅ", "(?i)ǅ", "(?i)\u0345", "(?i)ι",
    "(?i)[a-z]", "(?i)[^a-z]", "(?i)[\\W]", "(?i)\\w+", "(?i)[\\D]", "(?a)\\w", "(?a)\\W+",
    "(?a)\\s", "(?a)\\b", "(?a)\\d", "\\b", "\\B", "(?a)\\B", "\\bx\\b", "\\Bx", "(?m)\\B$",
    "\\d+", "\\s", "[\\s]", "[\\S]", "\\x20", "\u00a0", "[\u00a0]", "(?i)\u00df", "(?i)\u1e9e",
    "a\\Z", "(?<=\\A)a", "(?<=\\b)a", "(?<!\\n)a", "(?<=^)a", "(?<=\\d)x", "(?<=[^a])b",
    "x(?=y)|z", "(a)|(b)", "(?P<x>a)|(?P=x)", "(?:(a)|b)\\1", "(a)?(?(1)b)c", "(?:x|y)(?(1)a)",
    "(?(1)a)(a)", "(a)(?(1)b|c|d)", "(?<=a(b))c", "(?<!a(b))c", "(?<=a{2})c", "(?<=a{1,2})c",
    "[a-z&&b]", "[a~~b]", "[a||b]", "[a--b]", "[[]", "[[a]]", "[a[b]", "x{2,1}", "x{4294967295}",
    "x{4294967294}", "x{0,4294967294}", "(?:x{1000}){1000}", "a{1,3}?b{2,}+c*?",
]


def gen_patterns(seed, count=3000):
    rnd = random.Random(seed)
    out = list(HANDWRITTEN)
    while len(out) < count + len(HANDWRITTEN):
        names = []
        head = rnd.choice(FLAG_HEADS) if rnd.random() < 0.3 else ""
        body = gen_seq(rnd, rnd.randint(1, 3), names)
        if rnd.random() < 0.1:
            body = body.replace("(", "(?:", 1)
        out.append(head + body)
    return out


TEXT_CHARS = list("abAB1 ./-_\n\t") + ["é", "É", "İ", "i", "ı", "ß", "ẞ", "ς", "σ", "Σ", "\u212a",
                                       "k", "K", "ſ", "s", "S", "中", "\u0301", "٣", "\u00a0", "\u2028",
                                       "\u001c", "\u3000", "ǅ", "ǆ", "ι", "\u0345", "\u1fbe", "Ⅻ", "⓪"]


def gen_texts(rnd, n=12):
    out = []
    for _ in range(n):
        out.append("".join(rnd.choice(TEXT_CHARS) for _ in range(rnd.randint(0, 9))))
    return out


def pattern_cases(seed):
    rnd = random.Random(seed + 1)
    cases = []
    for pattern in gen_patterns(seed):
        texts = gen_texts(rnd)
        # Texts built from the pattern's own literal letters, so matches are common.
        letters = [c for c in pattern if c.isalnum() or c in "-/ ."]
        if letters:
            texts.append("".join(rnd.choice(letters) for _ in range(rnd.randint(1, 8))))
        cases.append({"pattern": pattern, "texts": texts})
    return cases


# ----------------------------------------------------------------------- reference results


def score_paths(paths, scope=None):
    rules = R.load_rules(scope_path=scope)
    out = []
    for p in paths:
        out.append([[h.rule, h.score, h.reason, h.start, h.end] for h in rules.score_path(p)])
    return out


def check_pattern(case):
    pattern = case["pattern"]
    try:
        compiled = re.compile(pattern)
    except (re.error, ValueError, OverflowError) as exc:
        return {"error": str(exc)}
    risk = R.backtracking_risk(pattern)
    matches = []
    for text in case["texts"]:
        m = compiled.search(text)
        matches.append([m.start(), m.end()] if m else None)
    return {"error": None, "risk": risk, "matches": matches}


# The refusals the port makes on purpose. Each is named in the port's documentation or in
# index/rules.py's deviation list. A refusal of one of these counts as a deliberate
# difference only when Python compiles the same pattern; any other mismatch is a failure.
DELIBERATE = (
    "is not supported in a rule",              # \N{name}, surrogate escapes, group names
    "surrogate code point",
    "only set later, inside a repeat",         # conditional on a group set later, in a loop
    "too large for the regex engine",          # repeat counts the engine cannot build
)


def is_deliberate(a, b):
    """True when the reference compiles the pattern and Rust refuses it on purpose."""
    return (
        isinstance(a, dict)
        and a.get("error") is None
        and isinstance(b, dict)
        and isinstance(b.get("error"), str)
        and any(marker in b["error"] for marker in DELIBERATE)
    )


def compare(kind, py_path, rs_path, limit=25):
    with open(py_path, encoding="utf-8") as fh:
        py = json.load(fh)
    with open(rs_path, encoding="utf-8") as fh:
        rs = json.load(fh)
    if len(py) != len(rs):
        print(f"{kind}: {len(py)} reference results, {len(rs)} from Rust")
        return 1
    diffs = 0
    deliberate = 0
    for i, (a, b) in enumerate(zip(py, rs)):
        if a == b:
            continue
        if kind == "patterns" and is_deliberate(a, b):
            deliberate += 1
            continue
        diffs += 1
        if diffs <= limit:
            print(f"{kind} #{i}:\n  reference {json.dumps(a, ensure_ascii=False)[:600]}\n"
                  f"  rust      {json.dumps(b, ensure_ascii=False)[:600]}")
    extra = f", {deliberate} refused on purpose" if deliberate else ""
    print(f"{kind}: {len(py)} compared, {diffs} differ{extra}")
    return 1 if diffs else 0


def main(argv):
    cmd = argv[1]
    if cmd == "gen-paths":
        data = path_corpus(int(argv[3]))
    elif cmd == "gen-patterns":
        data = pattern_cases(int(argv[3]))
    elif cmd == "paths":
        with open(argv[2], encoding="utf-8") as fh:
            data = score_paths(json.load(fh), argv[3] if len(argv) > 3 else None)
    elif cmd == "patterns":
        with open(argv[2], encoding="utf-8") as fh:
            data = [check_pattern(c) for c in json.load(fh)]
    elif cmd == "compare":
        return compare(argv[2], argv[3], argv[4])
    else:
        raise SystemExit(__doc__)
    if cmd.startswith("gen-"):
        with open(argv[2], "w", encoding="utf-8") as fh:
            json.dump(data, fh, ensure_ascii=False)
    else:
        print(json.dumps(data, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
