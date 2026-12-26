"""Caller-relative binary and private Git workspace for Python smoke drivers."""

import os
import pathlib
import re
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


def expected_failure(binary, workspace, *patterns):
    """Require the failing lane and its test verdict in the same check."""
    proc = subprocess.run([str(binary), "check"], cwd=workspace, capture_output=True, text=True)
    output = proc.stdout + proc.stderr
    print(output, end="")
    missing = [pattern for pattern in patterns if not re.search(pattern, output)]
    if proc.returncode == 1 and not missing:
        return True
    print(f"FAIL wanted exit 1 and the fixture failure, got {proc.returncode}, missing {missing}")
    return False
