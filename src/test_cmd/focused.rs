//! Which of a sweep's prebuilt harnesses hold a test matching `<NAME>`.
//!
//! A focused run used to start one `cargo test --<harness>` per harness of the
//! package and let each report "0 tests" for the name it did not contain. On a
//! package with 85 harnesses that held the lock for 17 minutes around a test
//! that passed in 0.16s - the cost was cargo, once per harness, not the test.
//! Now each prebuilt binary lists itself, directly and one at a time, and only
//! the binaries holding a match are run.
//!
//! The listing is libtest's JSON discovery (`--list --format json`), not the
//! terse form. Terse has no start or end marker, so a binary that ignored
//! `--list` and exited 0, or a listing cut short after a few valid lines, reads
//! exactly like a real, smaller listing. JSON discovery opens with a
//! `discovery` record and closes with a `completed` record carrying counts, so
//! a listing either proves itself complete or is an error - never an empty
//! answer standing in for a failed one.
//!
//! Discovery matches the filter as a substring of a full name
//! (`library/test/src/lib.rs`, `filter_tests`). Under `--timeout` each match
//! then runs separately under its full name with `--exact`. Benchmarks are
//! matchable because under `cargo test` libtest runs them as tests.
//!
//! `harness = false` targets are excluded (`check_cmd::harness` classifies
//! them from the owning manifest): their binaries are arbitrary code with no
//! libtest listing to read, and a focused run selects libtest names.

use crate::output::ConsoleSession;
use std::path::PathBuf;

use crate::check_cmd::{DirectRuntime, TestBinary};
use crate::error::DevError;
use crate::test_runner;
use crate::test_runner::ceilings::LISTING_WALL_TIMEOUT;

/// The names a prebuilt harness listed and the inputs used to launch it.
pub(super) struct Discovery {
    pub(super) names: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) env: Vec<(String, std::ffi::OsString)>,
}

/// List one prebuilt harness through JSON discovery, under cargo's launch
/// envelope and the listing wall limit.
///
/// A failed process, timeout or incomplete capture or discovery sequence
/// reports the command and cause.
pub(super) fn discover(
    console: &ConsoleSession,
    binary: &TestBinary,
    runtime: &DirectRuntime,
    env: &[(&str, &str)],
) -> Result<Discovery, DevError> {
    let (cwd, envelope) = runtime.envelope(binary, env).map_err(|error| {
        DevError::Build(format!(
            "could not prepare discovery for {}: {error}",
            binary.label()
        ))
    })?;
    let env_pairs: Vec<_> = envelope
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_os_str()))
        .collect();
    let discovery_args = test_runner::LibtestArgs::listing_args(&[], true);
    let args: Vec<_> = discovery_args.iter().map(|arg| (*arg).to_owned()).collect();
    let command = crate::output::CommandLine {
        program: binary.executable.as_ref(),
        args: &args,
        cwd: &cwd,
    }
    .with_environment(env_pairs.iter().map(|&(key, _)| key), &[]);
    let run = test_runner::run_listing(
        console,
        &binary.executable,
        &discovery_args,
        &cwd,
        &env_pairs,
        LISTING_WALL_TIMEOUT,
        &test_runner::RunContext::process(console),
    )
    .map_err(|error| match error {
        DevError::Interrupted => DevError::Interrupted,
        other => DevError::Build(format!(
            "could not list the tests in {}: {other}\ncommand: {command}",
            binary.label()
        )),
    })?;
    let fail = |why: String| {
        let stderr = String::from_utf8_lossy(&run.stderr);
        DevError::Build(format!(
            "could not list the tests in {}: {why}\ncommand: {command}{}",
            binary.label(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!("\n{}", stderr.trim_end())
            }
        ))
    };
    let names = run
        .decode(test_runner::discovery::Format::Json)
        .map_err(fail)?
        .into_iter()
        .map(|listed| listed.name)
        .collect();
    Ok(Discovery {
        names,
        cwd,
        env: envelope,
    })
}

/// Match the invocation's substring against the discovered full name.
/// `--timeout` turns each match into an exact launch afterward.
pub(super) fn matches(name: &str, filter: &str) -> bool {
    name.contains(filter)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn matching_is_libtests_contains_or_equals() {
        assert!(matches("mod::emergency_reap", "reap"));
        assert!(!matches("mod::emergency_reap", "reaper"));
        assert!(matches("mod::emergency_reap", "mod::emergency_reap"));
    }
}
