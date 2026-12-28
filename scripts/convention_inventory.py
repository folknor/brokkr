"""Files visible to brokkr's working-tree convention checks."""

import os
import pathlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parent.parent

# A Git hook's variables would list another index or repository. The names are
# GIT_REPOSITORY_ENV in crates/child-env, as far as ls-files obeys them.
REPOSITORY_ENV = {"GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"}


def visible_paths():
    # Keep this in step with the Git inventory in src/git/command.rs until
    # brokkr exposes its snapshot to repository-local convention checks.
    listing = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--deduplicate", "--others", "--exclude-standard"],
        cwd=ROOT,
        env={key: value for key, value in os.environ.items() if key not in REPOSITORY_ENV},
    )
    paths = {pathlib.Path(os.fsdecode(path)) for path in listing.split(b"\0") if path}
    return sorted(path for path in paths if (ROOT / path).is_file())
