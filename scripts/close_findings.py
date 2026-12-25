#!/usr/bin/env python3
"""Remove closed entries from the findings documents, notes' bugs-*.md files.

usage: scripts/close_findings.py ID [ID ...]

An entry runs from its `## ID - title` heading to the next `## ` heading or the
end of the file. Every ID must name exactly one entry, or nothing is written.
"""

import re
import sys
from pathlib import Path

NOTES = Path(__file__).resolve().parent.parent / "notes"
ENTRY = re.compile(r"^## ([A-Z]+-\d+) - ")


def split(text):
    """The document as (ID or None, lines) sections, in order."""
    sections = [(None, [])]
    for line in text.splitlines(keepends=True):
        if line.startswith("## "):
            match = ENTRY.match(line)
            sections.append((match.group(1) if match else None, []))
        sections[-1][1].append(line)
    return sections


def main():
    wanted = sys.argv[1:]
    if not wanted:
        sys.exit(__doc__)
    documents = {
        path: split(path.read_text(encoding="utf-8"))
        for path in sorted(NOTES.glob("bugs-*.md"))
    }
    present = [name for parts in documents.values() for name, _ in parts if name]
    wrong = [name for name in wanted if present.count(name) != 1]
    if wrong:
        sys.exit(f"not exactly one entry, nothing written: {' '.join(wrong)}")
    for path, parts in documents.items():
        kept = ["".join(lines) for name, lines in parts if name not in wanted]
        removed = len(parts) - len(kept)
        if removed:
            path.write_text("".join(kept).rstrip("\n") + "\n", encoding="utf-8")
            left = sum(1 for name, _ in parts if name) - removed
            print(f"{path.name}: removed {removed}, {left} left")


if __name__ == "__main__":
    main()
