//! Translate a supervisor's ending and a lease release into a script call
//! result. Real children and contract fixtures report the same observations.

use std::fmt::Display;
use std::path::Path;
use std::time::Duration;

use crate::bench::lua::{Abort, CallOutcome, StartFailure};
use crate::error::DevError;
use crate::output::{ConsoleSession, child::Ending};
use crate::process::spawn::ExactSpawnError;

/// The successful program's result label. Start errors use the requested name.
pub(super) fn program_name(program: &Path) -> String {
    program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn not_started(
    name: &str,
    operation: &'static str,
    errno: Option<i32>,
    message: String,
) -> CallOutcome {
    CallOutcome {
        program: name.to_owned(),
        start_error: Some(StartFailure {
            operation,
            errno,
            message,
        }),
        ..CallOutcome::default()
    }
}

pub(super) fn probe_start_error(
    name: &str,
    program: &str,
    error: &ExactSpawnError,
) -> Result<CallOutcome, Abort> {
    match error {
        ExactSpawnError::Exec(error) if program_refused(error) => Ok(not_started(
            name,
            "execute",
            error.raw_os_error(),
            format!("execute: {program}: {error}"),
        )),
        ExactSpawnError::Exec(error) => Err(Abort::Machinery(format!(
            "cannot start {name}: execute: {error}"
        ))),
        ExactSpawnError::Setup(DevError::Interrupted) => Err(Abort::Interrupted),
        ExactSpawnError::Setup(error) => {
            Err(Abort::Machinery(format!("cannot start {name}: {error}")))
        }
    }
}

/// An unspawned child has no holder to wait for. Warn if release fails
/// and keep the original setup or exec failure as the call's outcome.
pub(super) fn release_unspawned<T>(console: &ConsoleSession, released: Result<T, DevError>) {
    if let Err(error) = released {
        console.warn(&error.to_string());
    }
}

/// A measured call treats a launch error as a failed sample. Preserve the
/// execute stage in its diagnostic and let the spawn gate's stop unwind.
pub(super) fn measured_start_error(name: &str, error: DevError) -> Abort {
    match error {
        DevError::Interrupted => Abort::Interrupted,
        error => Abort::Failed(format!("cannot start {name}: {error}")),
    }
}

pub(super) fn exact_spawn_error(program: &Path, error: ExactSpawnError) -> DevError {
    match error {
        ExactSpawnError::Setup(error) => error,
        ExactSpawnError::Exec(error) => DevError::Spawn {
            program: crate::output::with_absolute_paths(|| {
                format!("{} (execute)", crate::output::path(program))
            })
            .into(),
            error,
        },
    }
}

/// Errnos that describe the named program or its interpreter. Resource
/// exhaustion and other process setup errors are machinery failures.
fn program_refused(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::ENOENT
                | libc::ENOTDIR
                | libc::ELOOP
                | libc::ENAMETOOLONG
                | libc::EACCES
                | libc::EPERM
                | libc::ENOEXEC
                | libc::ELIBBAD
                | libc::EISDIR
                | libc::ETXTBSY
        )
    )
}

pub(super) enum Completion<'a> {
    /// A child of a hook, `preflight()` or `validate_built()`.
    Probe {
        requested: &'a str,
    },
    Measured,
}

impl Completion<'_> {
    /// A measured call stores evidence before completing. Read its stdout
    /// only after the ending and release allow it to return to the script.
    pub(super) fn finish<T, E: Display>(
        self,
        program: String,
        ending: &Ending,
        released: Result<T, E>,
        streams: impl FnOnce(&T) -> Result<CallOutcome, Abort>,
    ) -> Result<(CallOutcome, T), Abort> {
        if matches!(self, Self::Probe { .. }) {
            match ending {
                Ending::Interrupted => return Err(Abort::Interrupted),
                Ending::Deadline(_) | Ending::Exited(_) | Ending::Signalled(_) => {}
                other => return Err(self.unexpected(&program, other)),
            }
        }
        let released = released.map_err(|error| {
            let how = match (&self, ending) {
                (_, Ending::Deadline(limit)) => format!("{}, and", overdue(&program, *limit)),
                (Self::Probe { requested }, _) => format!("{requested} exited but"),
                (Self::Measured, _) => format!("{program} exited but"),
            };
            match self {
                Self::Probe { .. } => Abort::Machinery(format!(
                    "{how} something it started still holds its lease: {error}"
                )),
                Self::Measured => Abort::Failed(format!(
                    "{how} something it started still holds its borrow: {error}"
                )),
            }
        })?;
        let (exit, signal, stopped_at) = match ending {
            Ending::Exited(code) => (Some(*code), None, None),
            Ending::Signalled(signal) => (None, Some(*signal), None),
            Ending::StopMarker(marker) => (None, None, Some(marker.clone())),
            Ending::Interrupted => return Err(Abort::Interrupted),
            Ending::Deadline(limit) => return Err(Abort::Fail(overdue(&program, *limit))),
            other => return Err(self.unexpected(&program, other)),
        };
        let mut outcome = streams(&released)?;
        outcome.program = program;
        outcome.exit = exit;
        outcome.signal = signal;
        outcome.stopped_at = stopped_at;
        Ok((outcome, released))
    }

    fn unexpected(&self, program: &str, ending: &Ending) -> Abort {
        match self {
            Self::Probe { requested } => {
                Abort::Machinery(format!("{requested} ended unexpectedly: {ending:?}"))
            }
            Self::Measured => match ending {
                Ending::WaitFailed(why) => {
                    Abort::Failed(format!("waiting for {program} failed: {why}"))
                }
                other => Abort::Failed(format!("{program} ended unexpectedly: {other:?}")),
            },
        }
    }
}

fn overdue(program: &str, limit: Duration) -> String {
    format!(
        "{program} passed its deadline of {}: brokkr killed its process group",
        crate::output::format_duration(limit)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::lua::{Hook, HookOutcome};

    #[test]
    fn a_held_lease_stops_judging_arms_even_after_a_deadline() {
        for (release, expected) in [(Ok(()), 2), (Err("held"), 1)] {
            let mut started = Vec::new();
            let mut refusals = Vec::new();
            let result = ["first", "second"].into_iter().try_for_each(|arm| {
                started.push(arm);
                let outcome = match (Completion::Probe { requested: arm }).finish(
                    arm.to_owned(),
                    &Ending::Deadline(Duration::from_secs(1)),
                    release,
                    |()| unreachable!(),
                ) {
                    Err(Abort::Machinery(why)) => HookOutcome::Failed(why),
                    Err(Abort::Fail(why)) => HookOutcome::Refused(why),
                    _ => unreachable!(),
                };
                super::super::judge(Hook::Preflight, arm, outcome, &mut refusals)
            });
            assert_eq!(started.len(), expected);
            assert_eq!(result.is_err(), release.is_err());
        }
    }
}
