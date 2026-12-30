//! Captured cargo invocations for `check`, `test` and `clippy`, and the shared
//! reading of how one failed.
//!
//! [`run_check_cargo`] is the one spawn: it samples the phase in flight before
//! the child starts, so a `[cargo_env]` failure is attributed to that phase,
//! and records the run against the runtime budget. [`run_test_build`] builds a
//! selection's test binaries through it; decoding the artifact stream is
//! [`super::artifacts`]'s job. What a failed build said is read here: the
//! first `build-finished` status on a stream test binaries share, and the
//! positive identification of cargo refusing `-Zfeature-unification`.

use std::path::Path;

use super::artifacts::{BuildRuntimeIndex, CargoRecord, TestBinary, parse_test_binaries};
use super::diagnostics::note_build_warnings;
use super::report::{cargo_line, failing_command};
use super::runtime_budget;
use super::watchdog::current_phase;
use crate::cargo_json;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};

/// A captured `cargo` launched by `check`/`test`/`clippy`: the cargo spawn
/// profile, naming the phase in flight so a `[cargo_env]` failure is
/// attributed to it.
pub(super) fn run_check_cargo(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<output::CapturedOutput, DevError> {
    let phase = current_phase();
    let captured = output::run_cargo(console, args, cwd, env, phase)?;
    runtime_budget::cargo(&captured, phase, Some(captured.elapsed), false);
    Ok(captured)
}

/// The first Cargo build status on stdout is taken as cargo's. Output after
/// it can come from a test and must not replace it. On a stream test binaries
/// share, nothing tells cargo's terminator from a proc macro's earlier copy,
/// so this only classifies a failure for reporting and the journal; cargo's
/// exit and the typed test record still decide the run.
pub(crate) fn cargo_build_status<'a>(
    lines: impl IntoIterator<Item = &'a str>,
) -> Option<Result<bool, ()>> {
    lines
        .into_iter()
        .find_map(|line| match CargoRecord::parse(line) {
            Some(CargoRecord::BuildFinished(status)) => Some(status),
            _ => None,
        })
}

/// A `cargo test --no-run` that built: the command as reported, and what
/// cargo printed.
pub(super) struct TestBuild {
    pub(super) command: String,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

/// Report a cargo child that could not be launched for `sweep`, naming its
/// command. A stop stays a stop, and an error already reported is not
/// reported again.
pub(super) fn launch_failure(
    console: &ConsoleSession,
    sweep: &str,
    command: &str,
    error: DevError,
) -> DevError {
    if matches!(
        error,
        DevError::Interrupted | DevError::ReportedDiagnostic(_)
    ) {
        return error;
    }
    DevError::ReportedDiagnostic(console.report_errors([
        format!("sweep '{sweep}' could not be prepared: {error}"),
        failing_command(console, &format!("failing command: {command}"), ""),
    ]))
}

/// Build a selection's test binaries without running them: the one
/// `cargo test --no-run` every lane that runs its own binaries is built by,
/// and the one report of how it failed. `sweep` names the lane in a failure
/// report, for a caller whose report has no other place to say it.
pub(super) fn run_test_build(
    console: &ConsoleSession,
    project_root: &Path,
    selection: &[String],
    env_refs: &[(&str, &str)],
    commands: bool,
    sweep: Option<&str>,
) -> Result<TestBuild, DevError> {
    let mut args: Vec<String> = vec![
        "test".into(),
        "--no-run".into(),
        "--message-format=json".into(),
    ];
    args.extend(selection.iter().cloned());

    let command = output::CommandLine::cargo(project_root, &args)
        .with_environment(env_refs.iter().map(|&(key, _)| key), &[]);
    cargo_line(console, commands, &command);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let captured =
        run_check_cargo(console, &arg_refs, project_root, env_refs).map_err(|e| match sweep {
            Some(sweep) => launch_failure(console, sweep, &command, e),
            None => e,
        })?;
    let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&captured.stderr).into_owned();
    if captured.success() {
        return Ok(TestBuild {
            command,
            stdout,
            stderr,
        });
    }

    // JSON mode puts the compiler's errors on stdout. Keep them with the
    // failing command and Cargo's own stderr, in one report that a held
    // preparation failure can replay.
    let mut report: Vec<String> = sweep
        .map(|sweep| format!("sweep '{sweep}' could not be prepared: build failed"))
        .into_iter()
        .collect();
    report.push(failing_command(
        console,
        &format!("failing command: {command}"),
        "",
    ));
    report.extend(crate::build::compiler_errors(console, &captured.stdout));
    // A deliberate hard stop, not a fallback: running the lane without the
    // unification pin recreates the mismatched-graph run it exists to
    // prevent (see parallel.rs's module header). Scoped to rejections that
    // name the flag so an ordinary compile error is not decorated with an
    // irrelevant remedy.
    let refused_unification = selection.iter().any(|a| a == "-Zfeature-unification")
        && is_feature_unification_refusal(
            &stderr,
            cargo_json::parse_cargo_diagnostics(console, &stdout)
                .iter()
                .any(crate::diagnostic::Diagnostic::is_error),
        );
    report.push(stderr);
    if refused_unification {
        report.push(
            "this cargo does not support -Zfeature-unification, which the \
             selected build shape requires to keep execution on the \
             prebuild's feature graph. Update the nightly toolchain to one \
             supporting the selected feature-unification mode."
                .into(),
        );
    }
    Err(DevError::ReportedDiagnostic(console.report_errors(report)))
}

/// Build the selection's test binaries with package attribution and the
/// [`BuildRuntimeIndex`] used to launch them. The caller supplies the complete
/// target selection because appending `--tests` here could broaden it.
///
/// `warn` is the sweep whose warnings this build reports, with the owners
/// that filter them. A lane that runs its binaries itself passes it, since no
/// later cargo run would say them; a build another one repeats passes `None`.
pub(super) fn test_binaries_as_selected(
    console: &ConsoleSession,
    project_root: &Path,
    selection: &[String],
    env_refs: &[(&str, &str)],
    commands: bool,
    warn: Option<(&str, &crate::diagnostic::OwnerIndex)>,
) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError> {
    let TestBuild {
        command,
        stdout,
        stderr,
    } = run_test_build(console, project_root, selection, env_refs, commands, None)?;
    let (binaries, index, recognised) = parse_test_binaries(&stdout);
    // Cargo exited 0 but said nothing this parser recognised. Handing back an
    // empty set would make "no artifact facts were parsed" indistinguishable
    // from "this selection has no test binaries", and the coverage audit
    // certifies over that set - so an unparsed stream became an empty universe
    // and a green audit attesting to nothing.
    if !recognised {
        return Err(DevError::ContractViolation(format!(
            "cargo exited successfully but produced no recognisable artifact stream \
             (expected valid artifacts and a successful build-finished record) for: {command}. brokkr cannot tell an empty \
             selection from an unparsed one, and the coverage audit certifies over \
             this set, so this is a hard stop rather than an empty universe."
        )));
    }
    if let Some((sweep, owners)) = warn {
        note_build_warnings(console, "cargo test", sweep, &stdout, &stderr, owners);
    }
    Ok((binaries, index))
}

/// Did cargo reject the unification flags themselves, rather than fail to
/// compile something? Shared by binary enumeration and the member-check
/// phase, where it aborts the whole phase.
///
/// It has to be a POSITIVE identification of cargo's own option rejection.
/// Testing `stderr.contains("nightly")` matches any rustc diagnostic about an
/// unstable API, and `error: failed to select a version for \`nightly-helper\``.
/// Absence of rustc diagnostics is necessary (a real compile failure always
/// has them) and nowhere near sufficient: cargo fails before rustc for
/// manifest, resolution and config reasons unrelated to these flags.
///
/// Cargo writes option rejections to stderr before there is a structured
/// build result. Keep the known spellings until Cargo exposes a stable code
/// for the feature-unification rejection.
///
/// Wrong in the safe direction by construction: an unrecognised rejection
/// reads as an ordinary build failure.
pub(super) fn is_feature_unification_refusal(stderr: &str, has_rustc_errors: bool) -> bool {
    if has_rustc_errors {
        return false;
    }
    const REJECTIONS: [&str; 6] = [
        "flag is only accepted on the nightly channel",
        "unknown `-Z` flag",
        "unexpected argument '-Zfeature-unification'",
        "unexpected argument `-Zfeature-unification`",
        "feature-unification is unstable",
        "`feature-unification` is unstable",
    ];
    REJECTIONS
        .iter()
        .any(|rejection| stderr.contains(rejection))
        || (stderr.contains("feature-unification") && stderr.contains("requires -Z"))
}

#[cfg(test)]
mod cargo_call_tests {
    use super::is_feature_unification_refusal;

    #[test]
    fn only_cargo_option_rejections_identify_unsupported_unification() {
        assert!(is_feature_unification_refusal(
            "error: unknown `-Z` flag",
            false
        ));
        assert!(!is_feature_unification_refusal(
            "failed to compile nightly-helper",
            false
        ));
        assert!(!is_feature_unification_refusal(
            "feature-unification is unstable",
            true
        ));
    }
}
