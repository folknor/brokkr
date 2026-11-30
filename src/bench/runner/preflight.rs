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
use super::host::{Since, stop_pending, stopping};
use crate::bench::external;
use crate::bench::lua::{self, Abort, CallOptions, CallOutcome, HandleRef, Word};
use crate::error::DevError;
use crate::output::child::Ending;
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

/// A builtin `bench()` alone may call, reached from a preflight: the Lua
/// seam refuses it first, so this is never the reason a script sees.
fn bench_only(name: &str) -> Abort {
    Abort::Failed(format!("{name}() is only available inside bench()"))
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
                return Ok(not_started(name, error.operation, None, error.to_string()));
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
                drop(lease.finish(console));
                return start_failed(name, program_str, &error);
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
        finished(name, program, run, released)
    }
}

fn start_failed(name: &str, program: &str, error: &ExactSpawnError) -> Result<CallOutcome, Abort> {
    match error {
        ExactSpawnError::Exec(error) if refuses_program(error) => Ok(not_started(
            name,
            "execute",
            error.raw_os_error(),
            format!("execute: {program}: {error}"),
        )),
        ExactSpawnError::Exec(error) => Err(Abort::Machinery(format!(
            "cannot start {name}: execute: {error}"
        ))),
        // The launch gate refused it under a committed stop.
        ExactSpawnError::Setup(DevError::Interrupted) => Err(Abort::Interrupted),
        ExactSpawnError::Setup(error) => {
            Err(Abort::Machinery(format!("cannot start {name}: {error}")))
        }
    }
}

/// What the script sees of a reaped preflight child once its lease was
/// released (`released`), or why the preflight ends.
fn finished(
    name: &str,
    program: &Path,
    run: crate::output::child::SupervisedChild,
    released: Result<(), DevError>,
) -> Result<CallOutcome, Abort> {
    let (exit, signal) = match &run.ending {
        Ending::Exited(code) => (Some(*code), None),
        Ending::Signalled(signal) => (None, Some(*signal)),
        Ending::Interrupted => return Err(Abort::Interrupted),
        // The probe's declared bound passed: the preflight refuses, as a
        // failed `r:ok()` does, rather than reading as a script error.
        Ending::Deadline(limit) => {
            let mut why = super::host::overdue(&short(program), *limit);
            if let Err(e) = &released {
                why.push_str(&format!(
                    ", and something it started still holds its lease: {e}"
                ));
            }
            return Err(Abort::Fail(why));
        }
        other => {
            return Err(Abort::Machinery(format!(
                "{name} ended unexpectedly: {other:?}"
            )));
        }
    };
    released.map_err(|e| {
        Abort::Machinery(format!(
            "{name} exited but something it started still holds its lease: {e}"
        ))
    })?;
    Ok(CallOutcome {
        program: short(program),
        exit,
        signal,
        stdout: run.stdout,
        // A stream that failed to drain may be missing output past the cut.
        stdout_truncated: run.stdout_truncated || run.stdout_drain_issue.is_some(),
        stderr: run.stderr,
        stderr_truncated: run.stderr_truncated || run.stderr_drain_issue.is_some(),
        stderr_tail: None,
        stdout_file: None,
        stderr_file: None,
        hotpath: None,
        stopped_at: None,
        start_error: None,
    })
}

fn short(program: &Path) -> String {
    program.file_name().map_or_else(
        || program.display().to_string(), // display-contract: child observation label
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Whether `execve`'s refusal is an answer about the program: not there or
/// not reachable, not permitted, no format the kernel runs, a missing or
/// broken interpreter or loader, busy being written. A resource failure
/// (memory, argument space, open files) is brokkr's, and stays terminal.
fn refuses_program(error: &std::io::Error) -> bool {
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

/// A program that never started, as the script reads it.
fn not_started(
    name: &str,
    operation: &'static str,
    errno: Option<i32>,
    message: String,
) -> CallOutcome {
    CallOutcome {
        program: name.to_owned(),
        exit: None,
        signal: None,
        stdout: Vec::new(),
        stdout_truncated: false,
        stderr: Vec::new(),
        stderr_truncated: false,
        stderr_tail: None,
        stdout_file: None,
        stderr_file: None,
        hotpath: None,
        stopped_at: None,
        start_error: Some(lua::StartFailure {
            operation,
            errno,
            message,
        }),
    }
}

impl lua::Host for PreflightHost {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn begin_block(&mut self, _at: Instant) {}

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

    fn output(&mut self, _: &str) -> Result<HandleRef, Abort> {
        Err(bench_only("output"))
    }

    fn scratch(&mut self, _: &str) -> Result<HandleRef, Abort> {
        Err(bench_only("scratch"))
    }

    fn config(&mut self) -> Result<Arc<lua::Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }

    fn read(&mut self, _: usize) -> Result<Vec<u8>, Abort> {
        Err(bench_only("read"))
    }

    fn write(&mut self, _: usize, _: &[u8]) -> Result<(), Abort> {
        Err(bench_only("write"))
    }

    fn filesize(&mut self, _: usize) -> Result<u64, Abort> {
        Err(bench_only("filesize"))
    }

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
