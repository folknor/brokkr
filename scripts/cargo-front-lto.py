"""Copy cargo's private `compiler::lto` into the front end (cargo-front/src/lto.rs).

usage: cargo-front-lto.py PATH_TO_CARGO_CHECKOUT [--check]

Run it with a checkout of the revision `cargo-front/Cargo.toml` pins, whenever
that moves. The copy has the module's functions unchanged. Only its `use` lines
are replaced, and the `Lto` type left out, since cargo exports that. `--check`
writes nothing and fails if the copy differs from the checkout.
"""

import pathlib
import sys

HEADER = """\
//! Cargo's private `compiler::lto`: what each unit must contain for link-time
//! optimization, which cargo hashes into the unit's directory name.
//!
//! `scripts/cargo-front-lto.py` writes this file from the pinned cargo. Don't
//! edit it. If it ever differed from what the linked cargo does, the hashes
//! would too, and `watch` would refuse the build.

#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    reason = "a copy, kept as cargo wrote it"
)]

use std::collections::hash_map::Entry;

use cargo::CargoResult;
use cargo::compiler::{BuildContext, CompileMode, CrateTypeExt as _, Lto, Unit};
use cargo::workspace::profiles;
use cargo_util::collections::HashMap;
use cargo_util_schemas::core::CrateType;

"""
START = "pub fn generate("

args = sys.argv[1:]
check = "--check" in args
paths = [arg for arg in args if arg != "--check"]
if len(paths) != 1:
    sys.exit(__doc__)
source = pathlib.Path(paths[0], "src/compiler/lto.rs").read_text()
if source.count(START) != 1:
    sys.exit(f"cargo's lto.rs has no single `{START}`: copy it by hand and update this script")
wanted = HEADER + source[source.index(START) :]
copy = pathlib.Path(__file__).resolve().parent.parent / "cargo-front/src/lto.rs"
if not check:
    copy.write_text(wanted)
elif copy.read_text() != wanted:
    sys.exit(f"{copy} is not what this script writes from {paths[0]}")
