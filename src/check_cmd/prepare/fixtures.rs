//! Fixtures the tests of `prepare` and its children share: planned sweeps
//! and selections, canned binaries and prepared lanes, and `harness = false`
//! executables that record whether they were run.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::path::Path;

use super::super::artifacts::{BuildRuntimeIndex, TestBinary};
use super::super::direct_runtime::DirectRuntime;
use super::super::selection::{PhaseSelection, SelectionPhase};
use super::super::{BinaryUnit, FeatureOracle, test_binary_for_tests};
use super::{LaneEnv, PreparedBinary, PreparedLane, PreparedResolution};
use crate::profile::PlannedSweep;
use crate::test_runner::hash_file;

pub(super) fn planned(declaration: crate::profile::SweepDecl) -> PlannedSweep {
    PlannedSweep::literal(declaration)
}

pub(super) fn revise(
    sweep: PlannedSweep,
    edit: impl FnOnce(&mut crate::profile::SweepDecl),
) -> PlannedSweep {
    let mut declaration = sweep.into_declaration();
    edit(&mut declaration);
    planned(declaration)
}

pub(super) fn binary(target: &str) -> TestBinary {
    test_binary_for_tests("core", "test", target)
}

/// The test selection of a run with CLI `-p` set `cli`.
pub(super) fn selected(
    console: &crate::output::ConsoleSession,
    sweeps: &[PlannedSweep],
    cli: &[&str],
) -> PhaseSelection {
    let cli: Vec<String> = cli.iter().map(|p| (*p).to_owned()).collect();
    PhaseSelection::for_check(
        console,
        SelectionPhase::Test,
        sweeps,
        &cli,
        &FeatureOracle::unavailable(),
    )
    .unwrap()
}

pub(super) fn sweep(label: &str) -> PlannedSweep {
    planned(crate::profile::SweepDecl {
        label: label.into(),
        lane_exec: crate::profile::LaneExec::Parallel {
            budget: crate::profile::LaneBudget::fixed(4),
        },
        ..crate::profile::SweepDecl::default()
    })
}

/// A `harness = false` target whose executable leaves a marker if run,
/// with the inputs a listing needs.
pub(super) fn marker_harness(
    scratch: &str,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    TestBinary,
    DirectRuntime,
) {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = crate::test_scratch::SCRATCH.dir("prepare", scratch);
    std::fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\n[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[[test]]\nname = \"custom\"\nharness = false\n",
    )
    .unwrap();
    let marker = dir.join("RAN");
    let exe = dir.join("custom-1");
    std::fs::write(&exe, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut target = test_binary_for_tests("core", "test", "custom");
    target.executable = exe.to_string_lossy().into_owned();
    target.manifest_dir = dir.clone();
    let runtime = DirectRuntime::for_tests(&dir, BuildRuntimeIndex::default());
    (dir, marker, target, runtime)
}

/// A `harness = false` target that answers `--list` the way libtest-mimic
/// does (the terse listing, an empty one for `--ignored`), counting every
/// invocation in `CALLS`.
pub(super) fn listing_harness(
    scratch: &str,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    TestBinary,
    DirectRuntime,
) {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, _marker, mut target, runtime) = marker_harness(scratch);
    let calls = dir.join("CALLS");
    let exe = dir.join("custom-1");
    std::fs::write(
        &exe,
        format!(
            "#!/bin/sh\necho x >> {}\ncase \"$*\" in\n  *--ignored*) printf '\\n0 tests, 0 benchmarks\\n' ;;\n  \
             *) printf 'alpha: test\\n\\n1 test, 0 benchmarks\\n' ;;\nesac\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    target.executable = exe.to_string_lossy().into_owned();
    (dir, calls, target, runtime)
}

pub(super) fn written(dir: &Path, name: &str, body: &[u8]) -> TestBinary {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    let mut binary = test_binary_for_tests("core", "test", name);
    binary.executable = path.to_string_lossy().into_owned();
    binary
}

pub(super) fn prepared_from(
    dir: &Path,
    binaries: &[(&str, &[u8])],
    resolutions: &[Option<&str>],
) -> PreparedLane {
    let mut p = PreparedLane::bare(LaneEnv::default());
    for (r, (name, body)) in resolutions.iter().zip(binaries) {
        let b = written(dir, name, body);
        p.resolutions.push(PreparedResolution {
            resolution: r.map(str::to_owned),
            selection: Vec::new(),
            binaries: vec![PreparedBinary {
                unit: BinaryUnit::of(&b),
                hash: hash_file(Path::new(&b.executable)).unwrap(),
                unlisted: None,
                binary: b,
                selected: vec!["t".into()],
                ignored: BTreeSet::new(),
                benchmarks: Vec::new(),
                existence: None,
            }],
        });
    }
    p
}
