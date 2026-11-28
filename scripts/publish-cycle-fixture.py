#!/usr/bin/env python3
"""Write a throwaway 3-crate workspace shaped like the cycle brokkr's
`publish_cycle` phase exists to catch:

    exec -[dev]-> testkit -> trading -> exec

Usage: publish-cycle-fixture.py <outdir> [--versioned]

Without `--versioned` the dev-dependency is path-only, which cargo strips
on publish. With `--versioned` the dev-dep names a version and the edge
survives into the published manifest. Only that shape emits a publish_cycle.

Creates a new <outdir> and refuses an existing path. Once the fixture has
a Cargo.lock, run `brokkr deps --json` from <outdir>. Run the audit outside
an active brokkr command. A script check holds the global lock and the
lock protocol refuses a child brokkr deps that needs the same lock.
"""

import pathlib
import sys

MANIFEST = """[package]
name = "{name}"
version = "0.1.0"
edition = "2021"

[{section}]
{dep_name} = {{ path = "../{dep_name}"{version} }}
"""


def main() -> int:
    if len(sys.argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    out = pathlib.Path(sys.argv[1])
    versioned = "--versioned" in sys.argv[2:]

    # Claim the output directory in one operation before writing any files.
    try:
        out.mkdir(parents=True)
    except FileExistsError:
        print(f"output path already exists: {out}", file=sys.stderr)
        return 2

    (out / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["exec", "testkit", "trading"]\nresolver = "2"\n'
    )
    # brokkr.toml so project detection succeeds; the phase is not gated.
    (out / "brokkr.toml").write_text('project = "pbfhogg"\n')

    crates = [
        ("exec", "testkit", "dev-dependencies", ', version = "0.1.0"' if versioned else ""),
        ("testkit", "trading", "dependencies", ', version = "0.1.0"'),
        ("trading", "exec", "dependencies", ', version = "0.1.0"'),
    ]
    for name, dep_name, section, version in crates:
        crate = out / name
        (crate / "src").mkdir(parents=True)
        (crate / "src" / "lib.rs").write_text("")
        (crate / "Cargo.toml").write_text(
            MANIFEST.format(
                name=name, section=section, dep_name=dep_name, version=version
            )
        )

    print(f"wrote {out} (dev-dep {'versioned' if versioned else 'path-only'})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
