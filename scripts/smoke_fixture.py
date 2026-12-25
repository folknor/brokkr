"""Caller-relative binary and private Git workspace for Python smoke drivers."""

import os
import pathlib
import subprocess
import sys

SCRIPTS = pathlib.Path(__file__).resolve().parent
FIXTURE = SCRIPTS / "smoke-fixture.sh"


def setup(name, profile):
    """The binary under test and a new workspace, which `finish` disposes of."""
    binary = SCRIPTS.parent / "target" / profile / "brokkr"
    if len(sys.argv) > 1:
        binary = pathlib.Path(sys.argv[1]).absolute()
    if not binary.is_file():
        print(f"smoke: brokkr binary not found at {binary}", file=sys.stderr)
        sys.exit(2)

    # Keep subsequent git add and brokkr in the fixture even from a Git hook.
    local = subprocess.check_output(["git", "rev-parse", "--local-env-vars"], text=True)
    for key in local.split():
        os.environ.pop(key, None)
    path = subprocess.check_output(["bash", FIXTURE, name], text=True)
    fixture = pathlib.Path(path.rstrip("\n"))
    if not fixture.is_absolute():
        sys.exit("smoke: expected an absolute fixture path")
    return binary, fixture


def finish(fixture, code):
    """Exit with the driver's code, keeping the workspace unless it passed."""
    if code == 0:
        subprocess.run(["bash", FIXTURE, "--passed", fixture], check=True)
    else:
        print(f"smoke: kept {fixture}", file=sys.stderr)
    sys.exit(code)
