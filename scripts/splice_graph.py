#!/usr/bin/env python3
"""Cross-reference graph of the include!-spliced fragments of one module.

Usage: splice_graph.py MODULE_FILE [--prod]

`--prod` ignores everything from each file's first `#[cfg(test)] mod` on,
so the graph shows production edges only.

For every fragment the module file include!s, lists the top-level items it
defines (fn, struct, enum, const, static, type, trait, macro_rules) and, for
each other fragment and the module file itself, which of those names that
file mentions. Word-boundary text matching, so it over-counts (a local with
the same name) rather than misses; a method call through `.name(` is not an
item and is not counted.
"""
import pathlib
import re
import sys

ITEM = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|const\s+(?=fn)|unsafe\s+)*"
    r"(?:fn|struct|enum|const|static|type|trait|union)\s+([A-Za-z_][A-Za-z0-9_]*)"
    r"|^macro_rules!\s*([A-Za-z_][A-Za-z0-9_]*)",
    re.M,
)
INCLUDE = re.compile(r'^include!\("([^"]+)"\);', re.M)


def strip_comments(text):
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    return re.sub(r"//[^\n]*", "", text)


TEST_MOD = re.compile(r"^#\[cfg\(test\)\]\s*\n(?:#\[[^\n]*\]\s*\n)*mod \w+ \{", re.M)


def strip_test_modules(text):
    """Drop every top-level `#[cfg(test)] mod name { ... }` block by brace
    counting (string contents are not parsed; they balance in practice)."""
    out = []
    pos = 0
    while True:
        m = TEST_MOD.search(text, pos)
        if not m:
            out.append(text[pos:])
            return "".join(out)
        out.append(text[pos : m.start()])
        depth = 0
        i = m.end() - 1
        while i < len(text):
            if text[i] == "{":
                depth += 1
            elif text[i] == "}":
                depth -= 1
                if depth == 0:
                    break
            i += 1
        pos = i + 1


def main():
    module = pathlib.Path(sys.argv[1])
    base = module.parent
    src = module.read_text()
    frags = [m.group(1) for m in INCLUDE.finditer(src)]
    bodies = {"<module>": strip_comments(src)}
    for f in frags:
        bodies[pathlib.Path(f).stem] = strip_comments((base / f).read_text())
    defs = {}
    for name, body in bodies.items():
        for m in ITEM.finditer(body):
            defs.setdefault(name, set()).add(m.group(1) or m.group(2))
    owner = {}
    for name, items in defs.items():
        for item in items:
            owner.setdefault(item, []).append(name)
    dupes = {k: v for k, v in owner.items() if len(v) > 1}
    if dupes:
        print("names defined in more than one file:")
        for k, v in sorted(dupes.items()):
            print(f"  {k}: {', '.join(v)}")
        print()
    if "--prod" in sys.argv:
        bodies = {n: strip_test_modules(b) for n, b in bodies.items()}
    # A name after `.` is a method call or field, not the item.
    words = {
        n: set(re.findall(r"(?<![.\w])([A-Za-z_][A-Za-z0-9_]*)", b))
        for n, b in bodies.items()
    }
    for f in bodies:
        if f == "<module>":
            continue
        lines = (bodies[f].count("\n") + 1)
        print(f"== {f} ({lines} lines, {len(defs.get(f, ()))} items)")
        outgoing = {}
        for item in defs.get(f, ()):
            for other, ws in words.items():
                if other != f and item in ws:
                    outgoing.setdefault(other, []).append(item)
        print("  used by:")
        for other, items in sorted(outgoing.items(), key=lambda kv: -len(kv[1])):
            print(f"    {other} ({len(items)}): {', '.join(sorted(items))}")
        incoming = {}
        for other, items in defs.items():
            if other == f:
                continue
            hit = sorted(i for i in items if i in words[f])
            if hit:
                incoming[other] = hit
        print("  uses:")
        for other, items in sorted(incoming.items(), key=lambda kv: -len(kv[1])):
            print(f"    {other} ({len(items)}): {', '.join(items)}")
        print()


main()
