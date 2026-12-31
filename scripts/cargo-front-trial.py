"""Compile a real workspace in parts with the front end, and compare with one build.

usage: cargo-front-trial.py WORKSPACE NEW_TARGET_DIR PACKAGE [FEATURE]..

Builds PACKAGE's tests in an empty target, then everybody's, then PACKAGE's
again, and everybody's from empty in a second target. The parts must run as many
compilers as the whole, the last part none, and no unit directory may appear
that no plan has. Each build runs through `brokkr run`, under the lock. Cargo
config is read from cargo-front/, not from WORKSPACE. NEW_TARGET_DIR must not
exist, and is left for you to look at and delete.
"""

import json
import pathlib
import subprocess
import sys

FORMAT = 2

if len(sys.argv) < 4:
    sys.exit(__doc__)
workspace = pathlib.Path(sys.argv[1]).resolve()
base = pathlib.Path(sys.argv[2]).resolve()
package, features = sys.argv[3], sys.argv[4:]
front = pathlib.Path(__file__).resolve().parent.parent / "cargo-front"
base.mkdir(parents=True)


def build(label, target, select):
    request = {
        "manifest_path": str(workspace / "Cargo.toml"),
        "target_dir": str(target),
        "domain": {
            "members": "workspace",
            "features": features,
            "all_features": False,
            "no_default_features": False,
            "platforms": [],
            "profile": None,
        },
        "operation": "test",
        "targets": "default",
        "select": [{"package": name, "target": None} for name in select],
        "action": "compile",
        "messages": "human",
        "jobs": None,
        "keep_going": False,
        "locked": True,
        "offline": False,
        "config": [],
        "unstable": [],
        "plan": str(base / "plan.json"),
        "outcome": str(base / "outcome.json"),
    }
    path = base / "request.json"
    path.write_text(json.dumps({"format": FORMAT, "document": request}))
    argv = ["brokkr", "-C", str(front), "run", "--debug", "brokkr-cargo", "--", str(path)]
    done = subprocess.run(argv, capture_output=True, text=True)
    if done.returncode:
        sys.exit(f"{label}: exit {done.returncode}\n{done.stderr[-3000:]}")
    plan = json.loads((base / "plan.json").read_text())["document"]
    outcome = json.loads((base / "outcome.json").read_text())["document"]
    planned = {unit["dir"] for unit in plan["units"]}
    disk = {
        str(unit)
        for build_dir in [*target.glob("*/build"), *target.glob("*/*/build")]
        for kind in build_dir.iterdir()
        for unit in kind.iterdir()
    }
    compiled = len(outcome["compiled"])
    print(
        f"{label}: {len(plan['units'])} of {plan['domain_units']} units, "
        f"{compiled} compilers, {len(disk)} directories on disk, "
        f"{len(outcome['programs'])} programs",
        flush=True,
    )
    return compiled, planned, disk


parts, whole = base / "parts", base / "whole"
first, planned, disk = build(f"{package}", parts, [package])
strays = disk - planned
rest, every, disk = build("then everything", parts, [])
strays |= disk - planned - every
again, _, disk = build(f"{package} again", parts, [package])
strays |= disk - planned - every
once, planned, disk = build("everything at once", whole, [])
strays |= disk - planned
print(f"in parts {first} + {rest}, at once {once}, again {again}, unplanned {len(strays)}")
sys.exit(first + rest != once or again != 0 or bool(strays))
