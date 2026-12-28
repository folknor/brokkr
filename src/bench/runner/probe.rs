//! One child of a hook that launches outside any iteration: `preflight()`'s
//! external programs (`super::preflight`) and `validate_built()`'s build
//! (`super::built`). It has no handle, output, scratch, spool or marker FIFO,
//! and nothing of it is stored.
//!
//! The child runs on a launch lease of its own that reserves nothing and that
//! it inherits, so the call is finished only once nothing it started still
//! holds that lease, as a borrow's release tests a measured call. It dies with
//! brokkr, carries the orphan token and is stopped with its process group like
//! any child.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use super::PREVIEW_BYTES;
use super::completion::{Completion, probe_start_error, program_name, release_unspawned};
use crate::bench::lua::{Abort, CallOutcome};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::process::spawn::{ExactCommand, ExactSpawnError, FullEnvCommand};
use crate::shutdown::{ChildIsolation, SigtermGuard};

/// What a probe child is spawned from: an external program, launched exactly
/// as resolved, or the build with its recorded environment.
pub(super) enum Command {
    External(ExactCommand),
    Build(FullEnvCommand),
}

/// Launch one child and wait for it and its lease. `name` is how the script
/// asked for it, `program` the file it runs. Only an external program's own
/// `execve` refusal is a result the script reads; a build that cannot start,
/// having been launched once already by its probe, is brokkr's failure.
pub(super) fn run(
    console: &ConsoleSession,
    name: &str,
    program: &Path,
    deadline: Option<Duration>,
    command: impl FnOnce(ChildIsolation<'_>) -> Result<Command, DevError>,
) -> Result<CallOutcome, Abort> {
    // The hold before the lease, which it would otherwise have to release.
    let hold = super::host::launch_hold()?;
    let lease = crate::reservations::LaunchSpec::admit_child(console)
        .map_err(|e| Abort::Machinery(format!("cannot admit {name}: {e}")))?;
    let guard = SigtermGuard::install(console);
    let command = command(ChildIsolation::ProcessGroup(&guard));
    let start = Instant::now();
    let child = match command {
        Ok(Command::External(mut command)) => {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command.spawn_reserved(console, lease)
        }
        Ok(Command::Build(mut command)) => {
            command
                .inner
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
                .spawn_reserved(console, lease)
                .map_err(|(error, lease)| (ExactSpawnError::Setup(error), lease))
        }
        Err(error) => Err((ExactSpawnError::Setup(error), lease)),
    };
    let child = match child {
        Ok(child) => child,
        Err((error, lease)) => {
            drop(guard);
            // Never spawned: the lease has no holder to wait for.
            release_unspawned(console, lease.finish(console));
            return probe_start_error(name, &program.to_string_lossy(), &error);
        }
    };
    let (run, released) = child.supervise(
        |child| {
            let registration = hold
                .as_ref()
                .and_then(|hold| hold.register_child(console, child.id()));
            let run = crate::output::child::supervise_child(
                console,
                child,
                name,
                start,
                deadline.map_or(
                    crate::output::child::ChildLimit::None,
                    crate::output::child::ChildLimit::Wall,
                ),
                ChildIsolation::ProcessGroup(&guard),
                crate::output::child::ChildOptions {
                    capture_cap: crate::output::child::CaptureCap {
                        stdout: PREVIEW_BYTES,
                        stderr: PREVIEW_BYTES,
                    },
                    ..crate::output::child::ChildOptions::DEFAULT
                },
                |_| None,
            );
            drop(registration);
            drop(guard);
            run
        },
        |lease, _| lease.finish(console),
    );
    Completion::Probe { requested: name }
        .finish(program_name(program), &run.ending, released, |()| {
            Ok(CallOutcome {
                stdout: run.stdout,
                // A failed drain may have lost output beyond the preview.
                stdout_truncated: run.stdout_truncated || run.stdout_drain_issue.is_some(),
                stderr: run.stderr,
                stderr_truncated: run.stderr_truncated || run.stderr_drain_issue.is_some(),
                ..CallOutcome::default()
            })
        })
        .map(|(outcome, ())| outcome)
}
