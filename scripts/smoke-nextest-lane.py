#!/usr/bin/env python3
"""Smoke test: the `harness = "nextest"` check lane (brokkr-owned config).

Generates a throwaway workspace under scratch/nextest-lane-smoke.* and drives
`brokkr check` through these scenarios:

1. green: a passing suite, the sweep's `skip` filter honoured -> exit 0;
2. red: a failing test -> exit 1;
3. foreign config gets no vote: a `.config/nextest.toml` whose
   default-filter would exclude the failing test and whose retries would
   repeat it is written into the checkout - brokkr must ignore the file
   entirely, so the run stays red. This is the load-bearing scenario: the
   engine runs under brokkr's synthesized config, and everything the lane
   runs comes from brokkr.toml;
4. gate: a complete claim over a mixed nextest and libtest shape, green with
   its ledger and red with an orphan without it;
5. empty: a crate with no tests, and one whose tests are all ignored, pass
   and are named; an `only` that matches nothing still fails the lane;
6. warnings: a compiler warning clippy can't see prints on a green run, once;
7. bench: a `#[bench]` function runs once as a test, and can fail the lane.

Usage, from the brokkr repo root:

    python3 scripts/smoke-nextest-lane.py [path-to-brokkr]

Defaults to target/debug/brokkr. Each run generates its own directory. A
passing run removes it; a failed or interrupted one leaves it for inspection.
"""

import shutil
import subprocess
import sys

# Importing the shared fixture must not leave a __pycache__ in the checkout.
sys.dont_write_bytecode = True
from smoke_fixture import expected_failure, finish, setup

FILES = {
    # `crate-type = ["rlib", ...]` on purpose: cargo then reports the lib
    # target's kind as `rlib`, the shape that made the audit's binary-id
    # construction drift from the engine's (pkg::rlib/target vs plain pkg)
    # and orphan every lib pair only the engine lane covered. With this in
    # the fixture, that exact regression turns the gate scenario red.
    # Its own `[workspace]`: it sits inside this checkout, whose root is a
    # workspace that does not list it, and cargo refuses such a package.
    "Cargo.toml": """\
[workspace]

[package]
name = "nsmoke"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["rlib", "staticlib", "cdylib"]
""",
    "src/lib.rs": """\
pub fn add(a: u64, b: u64) -> u64 {
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn adds() {
        assert_eq!(super::add(2, 2), 4);
    }

    #[test]
    fn third_probe() {
        assert_eq!(super::add(3, 3), 6);
    }

    // Selected out by the sweep's `skip = ["skipme"]`; would fail if run.
    #[test]
    fn skipme_broken() {
        panic!("the sweep skip was not honoured by the nextest lane");
    }
}
""",
    # The gate composes a MIXED shape: `nx` (nextest) and `lt` (libtest)
    # share one compile shape, so the audit keys the whole shape by binary
    # id. `lt` runs only third_probe, which makes `adds` a pair the gate can
    # only cover through the ENGINE's claim - if the audit's binary-id
    # construction ever disagreed with the engine's, `adds` would orphan and
    # the gate would go red.
    "brokkr.toml": """\
project = "brokkr"

[[check]]
name = "nx"
harness = "nextest"
skip = ["skipme"]

[[check]]
name = "lt"
only = ["third"]

[test]
gate_profile = "gate"

[test.profiles.gate]
certifies = "complete"
sweeps = ["nx", "lt"]

[[quarantine]]
category = "doctests"
issue = "B2"
reason = "smoke workspace gates no doctests"

[[quarantine]]
pattern = "skipme"
issue = "B1"
reason = "deliberately broken smoke test, excluded by the sweep skip"
""",
}

FAILING_TEST = """\

#[cfg(test)]
mod red {
    #[test]
    fn goes_red() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("attempts");
        let mut log = std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
        std::io::Write::write_all(&mut log, b"x").unwrap();
        panic!("deliberate failure for the smoke");
    }
}
"""


def expect_red():
    attempts = SMOKE / "attempts"
    attempts.unlink(missing_ok=True)
    failed = expected_failure(
        BROKKR, SMOKE, r"FAIL nx: nsmoke \[[^]]+\]::red::goes_red \(",
        "deliberate failure for the smoke",
    )
    if attempts.is_file() and attempts.read_bytes() == b"x":
        attempts.unlink()
        return 0 if failed else 1
    print("FAIL expected exactly one execution of red::goes_red")
    return 1


# The filter hides the failure. Retries repeat this permanent failure, so
# expect_red checks the attempt count independently of the verdict.
FOREIGN_CONFIG = """\
[profile.default]
default-filter = "not test(~goes_red)"
retries = 2
"""


ONE_LANE_CFG = """\
project = "brokkr"

[[check]]
name = "nx"
harness = "nextest"
"""

IGNORED_LIB = """\
#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn manual() {}
}
"""

# `#[bench]` needs a nightly toolchain.
BENCH_LIB = """\
#![feature(test)]
extern crate test;

#[bench]
fn bench_add(b: &mut test::Bencher) {
    b.iter(|| 1 + 1);
}
"""

UNSEEN_WARNING = """\

#[cfg(not(clippy))]
pub fn warns() {
    let unseen_by_clippy = 1;
}
"""


def expect(name: str, code: int, *wanted: str) -> int:
    """Run `brokkr check -p nsmoke`; 1 when its exit or its output is wrong.
    Each wanted text must print exactly once."""
    proc = subprocess.run(
        [str(BROKKR), "check", "-p", "nsmoke"], cwd=SMOKE, capture_output=True, text=True
    )
    out = proc.stdout + proc.stderr
    print(out, end="")
    wrong = [text for text in wanted if out.count(text) != 1]
    if proc.returncode == code and not wrong:
        return 0
    print(f"FAIL {name} scenario: want exit {code}, got {proc.returncode}; not once: {wrong}")
    return 1


def run_check() -> int:
    return subprocess.run([str(BROKKR), "check"], cwd=SMOKE).returncode


def main() -> int:
    global BROKKR, SMOKE
    BROKKR, SMOKE = setup("nextest-lane", "debug")
    for rel, content in FILES.items():
        path = SMOKE / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
    subprocess.run(["git", "add", "-A"], cwd=SMOKE, check=True)

    fail = 0

    print("=== green: passing suite, skip honoured ===")
    rc = run_check()
    if rc != 0:
        print(f"FAIL green scenario: want exit 0, got {rc}")
        fail = 1

    print("=== red: a failing test fails the check ===")
    lib = SMOKE / "src/lib.rs"
    green_lib = lib.read_text()
    lib.write_text(green_lib + FAILING_TEST)
    fail |= expect_red()

    print("=== foreign .config/nextest.toml gets no vote: still red ===")
    foreign = SMOKE / ".config/nextest.toml"
    foreign.parent.mkdir(parents=True, exist_ok=True)
    foreign.write_text(FOREIGN_CONFIG)
    fail |= expect_red()
    shutil.rmtree(foreign.parent)
    lib.write_text(green_lib)

    print("=== gate: complete claim over a mixed nextest+libtest shape ===")
    rc = subprocess.run([str(BROKKR), "check", "--gate"], cwd=SMOKE).returncode
    if rc != 0:
        print(f"FAIL gate scenario: want exit 0, got {rc}")
        fail = 1

    print("=== gate without the quarantine: the skipped pair orphans ===")
    cfg = SMOKE / "brokkr.toml"
    full_cfg = cfg.read_text()
    head, _, _ = full_cfg.partition("[[quarantine]]\npattern")
    cfg.write_text(head)
    proc = subprocess.run(
        [str(BROKKR), "check", "--gate"], cwd=SMOKE, capture_output=True, text=True
    )
    out = proc.stdout + proc.stderr
    print(out, end="")
    if proc.returncode != 1 or "orphaned" not in out:
        print(f"FAIL orphan scenario: want exit 1 with an orphan report, got {proc.returncode}")
        fail = 1
    cfg.write_text(full_cfg)

    # One nextest entry from here on: `lt` filters by name, and no test in
    # these crates matches it.
    cfg.write_text(ONE_LANE_CFG)

    print("=== empty: a crate with no tests passes and is named ===")
    lib.write_text("pub fn untested() {}\n")
    fail |= expect("empty", 0, "no tests ran in nx (nsmoke)", "`-p nsmoke` ran no tests")

    print("=== empty: every test ignored passes and is named ===")
    lib.write_text(IGNORED_LIB)
    fail |= expect("ignored", 0, "no tests ran in nx (nsmoke) (all 1 ignored)")

    print("=== empty: a filter that leaves no work still fails ===")
    lib.write_text(green_lib)
    cfg.write_text(ONE_LANE_CFG + 'only = ["matches_nothing"]\n')
    fail |= expect("filtered", 1, "selected no tests to run")
    cfg.write_text(ONE_LANE_CFG)

    print("=== warnings: one clippy can't see prints on a green run ===")
    lib.write_text(IGNORED_LIB + UNSEEN_WARNING)
    fail |= expect("warning", 0, "unused variable: `unseen_by_clippy`")

    print("=== bench: a benchmark function runs once, and can fail the lane ===")
    lib.write_text(BENCH_LIB)
    fail |= expect("bench", 0, "test: 1 passed (1 sweep)")
    lib.write_text(BENCH_LIB.replace("1 + 1);", '1 + 1);\n    panic!("bench ran");'))
    fail |= expect("bench-fails", 1, "1 of 1 finished test failed", "bench ran")

    if fail == 0:
        print("smoke-nextest-lane: all scenarios passed")
    return fail


if __name__ == "__main__":
    code = main()
    finish(SMOKE, code)
