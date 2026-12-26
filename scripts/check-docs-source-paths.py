#!/usr/bin/env python3
"""Refuse brokkr source paths, Rust paths and type names in docs/.

docs/ says how brokkr is used; source paths belong in reference/ or a code
comment (reference/how-to-write-docs.md). docs/ also quotes consumer
projects' own src/ paths in config examples, so a bare `src/` cannot be
refused. The module list comes from Git-visible files under brokkr's src/:

- `crate::` and `DevError::` are always refused.
- `src/NAME...` is refused when NAME is a top-level brokkr module (a file
  stem or directory under src/) that is not in GENERIC, the names a consumer
  repo shares.
- A deeper path under a GENERIC module (`src/output/console.rs`) is refused
  when that exact path exists in brokkr's tree; `src/main.rs` or
  `src/lib.rs` alone are not.
- A `crates/...` path is refused when that exact path exists in brokkr's
  tree (a workspace member or a file in one).
- A backticked compound CamelCase word (`MechanicalDb`, `LaneExec::Parallel`)
  is refused when brokkr's src/ defines a struct, enum, trait or type of
  that name, or a workspace member under crates/ does. Compound only: a single capitalised word (`Running`) is as
  likely cargo's output or plain English. Unquoted prose is not scanned; a
  config key or consumer name never takes this shape unless brokkr defines
  the same type.

Prints each hit as path:line and ends with a summary line, which is what the
script check matches. Exit status is the number of hits, capped.
"""

import pathlib
import re
import sys

# Keep running the gate from adding files to its own inventory.
sys.dont_write_bytecode = True
from convention_inventory import ROOT, visible_paths

# Module names a consumer project's tree plausibly has too. A path into one
# of these is refused only when it names a deeper file brokkr really has.
GENERIC = {
    "bin", "build", "cargo", "cli", "config", "context", "db", "diagnostic",
    "env", "error", "git", "globs", "header", "health", "history", "host",
    "lex", "lib", "main", "man", "output", "process", "profile", "project",
    "request", "scope", "wc",
}

RUST_PATH = re.compile(r"\b(?:crate|DevError)::")
SRC_PATH = re.compile(r"\bsrc/([A-Za-z0-9_]+)((?:/[A-Za-z0-9_.-]+)*)")
# A workspace member's path, refused when that exact path exists in brokkr's
# tree: consumer repos have `crates/` trees of their own.
CRATES_PATH = re.compile(r"\bcrates/[A-Za-z0-9_-]+(?:/[A-Za-z0-9_.-]+)*")
# brokkr owns a Rust syntax view, but its standalone script checks have no
# access to it. The type-name heuristic reads raw source until that view is
# available. Strings can contribute names and underscores can leave prefixes.
# Accept those false positives in this prose gate. A second Rust lexer here
# would create a separate language policy.
TYPE_DEF = re.compile(r"\b(?:struct|enum|trait|type)\s+([A-Z][A-Za-z0-9]*[a-z0-9][A-Z][A-Za-z0-9]*)")
TICKED_TYPE = re.compile(r"`([A-Z][A-Za-z0-9]*)(?:::\w+)*`")


def types(sources):
    names = set()
    for path in sources:
        if path.suffix == ".rs":
            names.update(TYPE_DEF.findall((ROOT / path).read_text(encoding="utf-8")))
    return names


def refused(top, rest, distinctive, entries):
    if top in distinctive:
        return True
    if top in GENERIC and rest:
        return pathlib.Path("src", top + rest) in entries
    return False


def main():
    paths = visible_paths()
    sources = [path for path in paths if path.parts[0] == "src"]
    members = [path for path in paths if path.parts[0] == "crates"]
    entries = set(sources)
    entries.update(parent for path in sources for parent in path.parents if parent.parts)
    member_entries = set(members)
    member_entries.update(parent for path in members for parent in path.parents if parent.parts)
    distinctive = {
        path.parts[1] if len(path.parts) > 2 else path.stem
        for path in sources
        if len(path.parts) > 2 or path.suffix == ".rs"
    } - GENERIC
    internal = types(sources + members)
    hits = 0
    for path in paths:
        if path.parts[0] != "docs" or path.suffix != ".md":
            continue
        text = (ROOT / path).read_text(encoding="utf-8")
        for lineno, line in enumerate(text.splitlines(), 1):
            found = [m.group(0) for m in RUST_PATH.finditer(line)]
            for m in SRC_PATH.finditer(line):
                rest = m.group(2).rstrip(".")
                if refused(m.group(1), rest, distinctive, entries):
                    found.append(m.group(0).rstrip("."))
            for m in CRATES_PATH.finditer(line):
                if pathlib.Path(m.group(0).rstrip(".")) in member_entries:
                    found.append(m.group(0).rstrip("."))
            found += [m.group(0) for m in TICKED_TYPE.finditer(line) if m.group(1) in internal]
            for what in found:
                hits += 1
                print(f"{path}:{lineno}: {what}")
    if hits:
        print("docs/ says how brokkr is used; move source paths to reference/ or a code comment")
    print(f"{hits} source paths in docs/")
    sys.exit(min(hits, 100))


if __name__ == "__main__":
    main()
