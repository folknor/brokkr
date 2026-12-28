//! Runs `scripts/guard-decision-probe.py` against the rustc guard of this
//! build. The probe drives the real executable through `exec` with scratch
//! lock files and real cargo, which a unit test of the guard can't.

use std::process::Command;

#[allow(clippy::panic, reason = "a missing python3 fails the test")]
#[test]
fn every_guard_decision_behaves_as_specified() {
    let output = Command::new("python3")
        .arg("scripts/guard-decision-probe.py")
        .arg(env!("CARGO_BIN_EXE_brokkr-rustc-guard"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => panic!("cannot run python3: {error}"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let last = stdout.lines().last();
    assert!(
        output.status.success() && last == Some("all guard decision paths behaved as specified"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
