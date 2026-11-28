#!/usr/bin/env python3
"""Resolve literal, backticked brokkr man commands in the tree.

Scans docs/, reference/, src/, README.md and AGENTS.md. Runs each distinct
command and prints the ones that fail. Pass --brokkr with a binary built
from this checkout to verify its docs. The default is brokkr on PATH.
Exit status is the number of failures, capped.
Topics are project-filtered, so a citation of another project's topic fails
here as unavailable; the failure reason says which kind of failure it is.
"""

import argparse
import bisect
import re
import subprocess
import sys

sys.dont_write_bytecode = True
from convention_inventory import ROOT, visible_paths

# A literal command may wrap in Markdown or across Rust comment lines.
SPACE = r"(?:[ \t]+|\n[ \t]*(?://[!/]?[ \t]*)?)"
CITATION = re.compile(
    rf"`brokkr{SPACE}man{SPACE}([a-z][a-z0-9-]*)"
    rf"((?:{SPACE}(?:[a-z_][a-z0-9_-]*|--full))*)`"
)
WORD = re.compile(r"--full|[a-z_][a-z0-9_-]*")


def files():
    for path in visible_paths():
        top = path.parts[0]
        if (top in {"docs", "reference", "src"} and path.suffix in {".md", ".rs"}) or (
            len(path.parts) == 1 and top in {"README.md", "AGENTS.md"}
        ):
            yield path


def citations(text):
    line_breaks = [match.start() for match in re.finditer("\n", text)]
    for match in CITATION.finditer(text):
        command = (match.group(1), *WORD.findall(match.group(2)))
        yield command, bisect.bisect_left(line_breaks, match.start()) + 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--brokkr", default="brokkr", help="binary to run")
    args = parser.parse_args()
    seen = {}
    for path in files():
        text = (ROOT / path).read_text(encoding="utf-8")
        for command, lineno in citations(text):
            seen.setdefault(command, []).append(f"{path}:{lineno}")

    failures = 0
    # The installed binary can lag the checkout, and one project cannot see
    # every topic. Keep this opt-in until brokkr can resolve current-tree
    # citations across its topic catalogue without rendering them.
    for command, sites in sorted(seen.items()):
        proc = subprocess.run(
            [args.brokkr, "man", *command],
            capture_output=True,
            text=True,
            cwd=ROOT,
        )
        if proc.returncode != 0:
            failures += 1
            reason = (proc.stderr or proc.stdout).strip().splitlines()
            print(f"FAIL {' '.join(command)}: {reason[-1] if reason else 'no output'}")
            for site in sites:
                print(f"    {site}")
    print(f"{len(seen)} citations, {failures} failing")
    sys.exit(min(failures, 100))


if __name__ == "__main__":
    main()
