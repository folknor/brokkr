//! The builds of `check`, `test` and `clippy`, the one way they reach cargo.
//!
//! [`run_check_build`] is the one way to `crate::front`: it samples the phase
//! in flight before the child starts, so a `[cargo_env]` failure is attributed
//! to that phase, and records the run against the runtime budget. [`run_test_build`] builds a
//! selection's test binaries through it; decoding the artifact stream is
//! [`super::artifacts`]'s job.

use std::path::Path;

use super::artifacts::{BuildRuntimeIndex, TestBinary, parse_test_binaries};
use super::diagnostics::note_build_warnings;
use super::report::{cargo_line, failing_command};
use super::runtime_budget;
use super::watchdog::current_phase;
use crate::error::DevError;
use crate::front;
use crate::output::{self, ConsoleSession};

/// Build what `args` describe for `owner`, naming the phase in flight so a
/// `[cargo_env]` failure is attributed to it.
pub(super) fn run_check_build(
    console: &ConsoleSession,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, &str)],
    owner: &front::Owner,
) -> Result<front::Built, DevError> {
    let phase = current_phase();
    let built = front::run(
        console,
        &front::Call {
            phase,
            ..front::Call::new(args, cwd, env, owner.clone())
        },
    )?;
    let captured = &built.captured;
    runtime_budget::cargo(captured, phase, Some(captured.elapsed), false);
    Ok(built)
}

/// A `cargo test --no-run` that built: the command as reported, and what
/// cargo printed.
pub(super) struct TestBuild {
    pub(super) command: String,
    pub(super) stdout: String,
    pub(super) stderr: String,
    /// How to start what was built.
    pub(super) outcome: brokkr_build_plan::Outcome,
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
    owner: &front::Owner,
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
    let front::Built {
        captured, outcome, ..
    } = run_check_build(console, &arg_refs, project_root, env_refs, owner).map_err(
        |e| match sweep {
            Some(sweep) => launch_failure(console, sweep, &command, e),
            None => e,
        },
    )?;
    let stdout = String::from_utf8_lossy(&captured.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&captured.stderr).into_owned();
    if captured.success()
        && let Some(outcome) = outcome
    {
        return Ok(TestBuild {
            command,
            stdout,
            stderr,
            outcome,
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
    report.push(stderr);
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
    owner: &front::Owner,
    warn: Option<(&str, &crate::diagnostic::OwnerIndex)>,
) -> Result<(Vec<TestBinary>, BuildRuntimeIndex), DevError> {
    let TestBuild {
        command,
        stdout,
        stderr,
        outcome,
    } = run_test_build(
        console,
        project_root,
        selection,
        env_refs,
        commands,
        owner,
        None,
    )?;
    let (binaries, mut index, recognised) = parse_test_binaries(&stdout);
    index.set_launches(outcome.programs);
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
