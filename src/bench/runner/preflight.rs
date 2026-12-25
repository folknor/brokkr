//! A script's preflight: `preflight(params, keys)` run for every arm before
//! anything is built, so a host that cannot run a bench refuses the
//! invocation whole and stores nothing.
//!
//! Its children are external programs only (the build does not exist yet),
//! with no handle: no iteration, no output or scratch, no spool. Each runs on
//! a launch lease of its own that reserves nothing, inherited by the child, so
//! the call is finished only once nothing it started still holds that lease,
//! as a borrow's release tests a measured call; it dies with brokkr, carries
//! the orphan token and is stopped with its process group like any child. A
//! program that cannot be found, or that `execve` itself refuses
//! (`crate::process::spawn::spawn_exact` tells that stage apart from
//! brokkr's own setup), is a result the script reads (`start_error`), so a
//! preflight writes its own fix-it text; a failure of brokkr's own
//! machinery still ends the preflight.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::PREVIEW_BYTES;
use super::completion::{
    Completion, not_started, preflight_start_error, program_name, release_unspawned,
};
use super::host::{Since, stop_pending, stopping};
use crate::bench::external;
use crate::bench::lua::{self, Abort, CallOptions, CallOutcome, Word};
use crate::process::spawn::{ChildPolicy, ExactSpawnError};

/// The builtins' side for one arm's preflight.
pub(super) struct PreflightHost {
    pub(super) console: ConsoleSession,
    pub(super) config: Arc<lua::Value>,
    /// Preflight probes can inspect project-relative files before an
    /// iteration exists, so their working directory stays the project root.
    pub(super) cwd: PathBuf,
    pub(super) since: Since,
    /// The arm's bound inputs, the only paths `page_cache()` takes.
    pub(super) inputs: Vec<PathBuf>,
    pub(super) inputs_held: Option<Arc<crate::reservations::ReadHold>>,
}

impl PreflightHost {
    /// Launch one external program and wait for it and its lease.
    fn launch(
        &self,
        console: &ConsoleSession,
        name: &str,
        argv: &[String],
        env: &[(String, String)],
        deadline: Option<std::time::Duration>,
    ) -> Result<CallOutcome, Abort> {
        let resolved = match external::ResolvedProgram::resolve(name, &self.cwd, env) {
            Ok(program) => program,
            Err(error) => {
                return Ok(not_started(
                    name,
                    error.operation,
                    error.errno,
                    error.to_string(),
                ));
            }
        };
        let program = resolved.path.as_path();
        let program_str = program.to_str().ok_or_else(|| {
            Abort::Failed(format!(
                "cannot start {name}: {} is not UTF-8",
                crate::output::path(program)
            ))
        })?;
        // The hold before the lease, which it would otherwise have to release.
        let hold = super::host::launch_hold()?;
        let lease = crate::reservations::LaunchSpec::admit_child(console)
            .map_err(|e| Abort::Machinery(format!("cannot admit {name}: {e}")))?;
        let env: Vec<(&str, &str)> = env.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        let arg_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let guard = crate::shutdown::SigtermGuard::install(console);
        let command = ChildPolicy::plain().exact(
            console,
            &resolved.path,
            &arg_refs,
            Some(&self.cwd),
            &env,
            resolved.inherited,
            crate::shutdown::ChildIsolation::ProcessGroup(&guard),
        );
        let start = Instant::now();
        let child = match command {
            Ok(mut command) => {
                command
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                command.spawn_reserved(console, lease)
            }
            Err(error) => Err((ExactSpawnError::Setup(error), lease)),
        };
        let child = match child {
            Ok(child) => child,
            Err((error, lease)) => {
                drop(guard);
                // Never spawned: the lease has no holder to wait for.
                release_unspawned(console, lease.finish(console));
                return preflight_start_error(name, program_str, &error);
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
                    crate::shutdown::ChildIsolation::ProcessGroup(&guard),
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
        Completion::Preflight { requested: name }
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
}

impl lua::Host for PreflightHost {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn config(&mut self) -> Result<Arc<lua::Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }

    fn preflight_effects(&mut self) -> Option<&mut dyn lua::PreflightEffects> {
        Some(self)
    }
}

impl lua::LaunchEffects for PreflightHost {
    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort> {
        let console = &self.console;
        stopping()?;
        let call = crate::bench::policy::declare_preflight(words, options)?;
        self.launch(console, &call.program, &call.argv, &call.env, call.deadline)
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        let console = &self.console;
        stopping()?;
        self.since.ask(console, sha)
    }
}

impl lua::PreflightEffects for PreflightHost {
    fn page_cache(&mut self, path: &str, mode: lua::CacheMode) -> Result<Option<String>, Abort> {
        stopping()?;
        crate::bench::policy::page_cache_input(&self.inputs, path)?;
        let path_buf = Path::new(path);
        let opened = match self.inputs_held.as_deref() {
            Some(held) => held.open(path_buf),
            #[cfg(test)]
            None => crate::reservations::open_input(path_buf),
            #[cfg(not(test))]
            None => return Err(Abort::Failed(format!("{path} has no input reservation"))),
        };
        let file = match opened {
            Ok(file) => file,
            Err(e) => return Ok(Some(format!("{path}: {e}"))),
        };
        Ok(crate::bench::cache::prerequisites(&file, mode)
            .err()
            .map(|why| format!("{path} cannot be prepared {}: {why}", mode.name())))
    }
}

#[cfg(test)]
#[path = "preflight_tests.rs"]
mod tests;
