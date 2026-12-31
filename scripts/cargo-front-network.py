#!/usr/bin/env python3
"""Check that brokkr-cargo can download a crate by itself.

Usage: brokkr lock run -- python3 scripts/cargo-front-network.py FRONT_END SCRATCH

FRONT_END links its own TLS library, so it has to find the host's certificates.
This plans a project with one registry dependency under an empty CARGO_HOME, so
the index and the crate must come over HTTPS. SCRATCH must not exist yet.
Exits 0 when the plan has the dependency.
"""

import json
import os
import subprocess
import sys
from pathlib import Path


def main() -> int:
    front, scratch = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    (scratch / "src").mkdir(parents=True)
    (scratch / "src/lib.rs").write_text("")
    (scratch / "Cargo.toml").write_text(
        '[package]\nname = "fetches"\nversion = "0.1.0"\nedition = "2024"\n\n'
        '[workspace]\n\n[dependencies]\nitoa = "1"\n'
    )
    plan, outcome = scratch / "plan.json", scratch / "outcome.json"
    document = {
        "manifest_path": str(scratch / "Cargo.toml"),
        "target_dir": str(scratch / "target"),
        "domain": {
            "members": "workspace",
            "features": [],
            "all_features": False,
            "no_default_features": False,
            "platforms": [],
            "profile": None,
        },
        "operation": "build",
        "targets": "default",
        "select": [],
        "action": "plan",
        "messages": "human",
        "jobs": None,
        "keep_going": False,
        "locked": False,
        "offline": False,
        "config": [],
        "unstable": [],
        "plan": str(plan),
        "outcome": str(outcome),
    }
    source = Path(__file__).resolve().parent.parent / "crates/build-plan/src/lib.rs"
    line = next(l for l in source.read_text().splitlines() if "const FORMAT: u32" in l)
    version = int(line.split("=")[1].strip(" ;"))
    request = scratch / "request.json"
    request.write_text(json.dumps({"format": version, "document": document}))
    env = dict(os.environ, CARGO_HOME=str(scratch / "home"))
    status = subprocess.run([front, request], cwd=scratch, env=env).returncode
    if status != 0 or not plan.exists():
        print(f"failed with status {status}")
        return 1
    units = json.loads(plan.read_text())["document"]["units"]
    found = any(unit["package"] == "itoa" for unit in units)
    print("downloaded itoa" if found else "the plan has no itoa")
    return 0 if found else 1


if __name__ == "__main__":
    sys.exit(main())
