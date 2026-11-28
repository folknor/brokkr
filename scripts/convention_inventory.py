"""Files visible to brokkr's working-tree convention checks."""

import os
import pathlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parent.parent


def visible_paths():
    # Keep this in step with the Git inventory in src/git/command.rs until
    # brokkr exposes its snapshot to repository-local convention checks.
    listing = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--deduplicate", "--others", "--exclude-standard"],
        cwd=ROOT,
    )
    paths = {pathlib.Path(os.fsdecode(path)) for path in listing.split(b"\0") if path}
    return sorted(path for path in paths if (ROOT / path).is_file())
