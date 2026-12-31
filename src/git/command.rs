//! Native Git arguments and paths, with capture and shutdown owned by the
//! shared child supervisor.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::{ChildFailureKind, DevError};
use crate::output::child::{
    ChildLimit, ChildOptions, DrainIssue, Exits, IterationVerdict, StdoutSink, SupervisedChild,
    verdict,
};
use crate::process::spawn::{self, ChildPolicy};
use crate::shutdown::{ChildIsolation, SigtermGuard};

const READ_LIMIT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
pub(crate) enum ReadDeadline {
    Standard,
    /// One wall budget shared by every Git subprocess of a diagnostic read.
    Budget {
        start: Instant,
        duration: Duration,
    },
    /// A reader migrated from an unbounded command, on a required path.
    Unbounded,
}

impl ReadDeadline {
    pub(crate) fn after(duration: Duration) -> Self {
        Self::Budget {
            start: Instant::now(),
            duration,
        }
    }

    pub(crate) fn expired(self) -> bool {
        matches!(self, Self::Budget { start, duration } if start.elapsed() >= duration)
    }
}

/// The environment of a read that gives Git paths or magic of its own. Git
/// takes the caller's pathspec modes over a command's arguments: it refuses
/// `--literal-pathspecs` and `check-ignore` under a glob or case-insensitive
/// mode, and `--literal-pathspecs` still applies over these.
pub(crate) const DEFAULT_PATHSPECS: &[(&str, &str)] = &[
    ("GIT_LITERAL_PATHSPECS", "0"),
    ("GIT_GLOB_PATHSPECS", "0"),
    ("GIT_NOGLOB_PATHSPECS", "0"),
    ("GIT_ICASE_PATHSPECS", "0"),
];

/// The start of every Git command brokkr runs for itself. Git answers for the
/// directory the command runs in, whatever repository the caller's environment
/// names. A caller of this can still name one of its own.
pub(crate) fn git_command() -> Command {
    let mut command = ChildPolicy::plain_command("git");
    for name in brokkr_child_env::GIT_REPOSITORY_ENV {
        command.env_remove(name);
    }
    command
}

pub(crate) fn run(
    console: &ConsoleSession,
    cwd: &Path,
    operation: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<Vec<u8>, DevError> {
    run_read(console, cwd, operation, args, &[], ReadDeadline::Standard)
}

pub(crate) fn run_read(
    console: &ConsoleSession,
    cwd: &Path,
    operation: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    env: &[(&str, &str)],
    deadline: ReadDeadline,
) -> Result<Vec<u8>, DevError> {
    let mut command = git_command();
    command
        .current_dir(cwd)
        .args(args)
        .envs(env.iter().copied());
    capture(console, command, cwd, operation, deadline, None, None)
}

/// Reduce NUL-terminated stdout records in order. Publish the accumulator
/// only after Git exits successfully and both pipes have drained. The reducer
/// runs on the stdout reader, so it must stay in-memory: time it spends is
/// taken from the drain, not from Git.
#[allow(
    clippy::too_many_arguments,
    reason = "Git launch inputs and the caller reducer are independent."
)]
pub(crate) fn fold_nul_records<T: Send + 'static>(
    console: &ConsoleSession,
    cwd: &Path,
    operation: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    env: &[(&str, &str)],
    deadline: ReadDeadline,
    initial: T,
    mut reduce: impl FnMut(&mut T, &[u8]) -> Result<(), DevError> + Send + 'static,
) -> Result<T, DevError> {
    let state = Arc::new(Mutex::new((Ok(initial), Vec::new())));
    let reader_state = Arc::clone(&state);
    let label = format!("git {operation} in {}", crate::output::path(cwd));
    let record_cap = ChildOptions::DEFAULT.capture_cap.stdout;
    let mut command = git_command();
    command
        .current_dir(cwd)
        .args(args)
        .envs(env.iter().copied());

    let sink_label = label.clone();
    // The supervisor joins the reader. Until then only that reader changes
    // the accumulator. After a reducer error it still drains the pipe so
    // Git's own failure, if any, takes precedence.
    let sink: StdoutSink = Box::new(move |mut chunk: &[u8]| {
        let Ok(mut state) = reader_state.lock() else {
            return;
        };
        let (result, pending) = &mut *state;
        let Ok(accumulator) = result else {
            return;
        };
        while !chunk.is_empty() {
            let end = chunk.iter().position(|byte| *byte == 0);
            let len = end.unwrap_or(chunk.len());
            if len >= record_cap - pending.len() {
                *result = Err(DevError::ChildFailure {
                    program: sink_label.clone().into(),
                    failure: ChildFailureKind::CaptureLimit {
                        stream: "stdout record",
                        limit: record_cap,
                    },
                });
                return;
            }
            pending.extend_from_slice(&chunk[..len]);
            let Some(end) = end else {
                return;
            };
            if let Err(error) = reduce(accumulator, pending) {
                *result = Err(error);
                return;
            }
            pending.clear();
            chunk = &chunk[end + 1..];
        }
    });
    capture(console, command, cwd, operation, deadline, Some(sink), None)?;
    let (result, pending) = Arc::into_inner(state)
        .ok_or_else(|| DevError::Internal(format!("{label}: stdout reader still owns its result")))?
        .into_inner()
        .map_err(|_| DevError::Internal(format!("{label}: stdout reducer panicked")))?;
    let result = result?;
    if !pending.is_empty() {
        return Err(DevError::ContractViolation(format!(
            "{label}: stdout ended inside a NUL record"
        )));
    }
    Ok(result)
}

/// A mutation under no reservation, with `env` over the inherited environment.
/// Git dies with brokkr, so none goes on writing a checkout unseen by the next
/// command. It lends the child no lease and marks it with no run token, unlike
/// [`run_reserved_mutation`]: a checkout can start an SSH master or a credential
/// cache that outlives it, which would hold the lease and be killed for the
/// token.
pub(crate) fn run_mutation(
    console: &ConsoleSession,
    cwd: &Path,
    operation: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    env: &[(&str, &str)],
) -> Result<Vec<u8>, DevError> {
    let mut command = git_command();
    command.envs(env.iter().copied());
    crate::shutdown::die_with_parent(&mut command);
    run_mutation_with(console, command, cwd, operation, args, None)
}

pub(crate) fn run_reserved_mutation(
    console: &ConsoleSession,
    cwd: &Path,
    operation: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    claim: &crate::reservations::Mutation,
) -> Result<Vec<u8>, DevError> {
    let command = git_command();
    run_mutation_with(console, command, cwd, operation, args, Some(claim))
}

fn run_mutation_with(
    console: &ConsoleSession,
    mut command: Command,
    cwd: &Path,
    operation: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    claim: Option<&crate::reservations::Mutation>,
) -> Result<Vec<u8>, DevError> {
    command.current_dir(cwd).args(args);
    // Git gives this capture no progress contract. A checkout may spend an
    // unbounded time in a checkout hook or processing LFS objects. Remove
    // and prune can spend their time in filesystem operations, and the
    // removal caller retries filesystem deletion when Git fails. A shared
    // wall or output-idle deadline could interrupt healthy work, and a
    // deadline here would leave that fallback unbounded. Keep mutations
    // interruptible through the existing shutdown path. A stall deadline
    // needs to be enforced by the operation that can identify the stall.
    capture(
        console,
        command,
        cwd,
        operation,
        ReadDeadline::Unbounded,
        None,
        claim,
    )
}

fn capture(
    console: &ConsoleSession,
    mut command: Command,
    cwd: &Path,
    operation: &str,
    deadline: ReadDeadline,
    stdout_sink: Option<StdoutSink>,
    claim: Option<&crate::reservations::Mutation>,
) -> Result<Vec<u8>, DevError> {
    let label = format!("git {operation} in {}", crate::output::path(cwd));
    let (start, limit) = match deadline {
        ReadDeadline::Standard => (Instant::now(), ChildLimit::Wall(READ_LIMIT)),
        ReadDeadline::Budget { start, duration } => {
            if deadline.expired() {
                return Err(DevError::ChildFailure {
                    program: label.into(),
                    failure: ChildFailureKind::Deadline(duration),
                });
            }
            (start, ChildLimit::Wall(duration))
        }
        ReadDeadline::Unbounded => (Instant::now(), ChildLimit::None),
    };
    let guard = SigtermGuard::install(console);
    let isolation = if matches!(limit, ChildLimit::None) {
        ChildIsolation::Inherit
    } else {
        ChildIsolation::ProcessGroup(&guard)
    };
    if isolation.is_process_group() {
        command.process_group(0);
    }
    command.stdin(Stdio::null());
    ChildPolicy::plain().apply_runtime_policy(console, &mut command);
    spawn::capture_stdio(&mut command);
    let spawned = match claim {
        Some(claim) => spawn::spawn_borrowing(console, command, claim),
        None => spawn::spawn(console, command, None),
    };
    let child = spawned.map_err(|error| match error {
        DevError::Spawn { error, .. } => DevError::Spawn {
            program: label.clone().into(),
            error,
        },
        error => error,
    })?;
    let options = ChildOptions {
        poll_interval: Duration::from_millis(1),
        drain_grace: if matches!(deadline, ReadDeadline::Budget { .. }) {
            Duration::from_millis(250)
        } else {
            ChildOptions::DEFAULT.drain_grace
        },
        ..ChildOptions::DEFAULT
    };
    let child = crate::output::child::supervise_child_with_stdout(
        console,
        child,
        &label,
        start,
        limit,
        isolation,
        options,
        |_| None,
        stdout_sink,
    );
    let failure = match verdict(&child.ending, &label, &child.stderr, Exits::SUCCESS) {
        IterationVerdict::Counted => None,
        // Some readers interpret a nonzero exit as an answer. Require complete
        // capture before they can classify its status and stderr.
        IterationVerdict::Failed(error @ DevError::Subprocess { .. }) => Some(error),
        IterationVerdict::Failed(error) => return Err(error),
        IterationVerdict::Interrupted => return Err(DevError::Interrupted),
    };
    require_whole_capture(&child, &label, &options)?;
    failure.map_or(Ok(child.stdout), Err)
}

/// Refuse output that was not read to its end.
fn require_whole_capture(
    child: &SupervisedChild,
    label: &str,
    options: &ChildOptions,
) -> Result<(), DevError> {
    for (stream, truncated, bound, issue) in [
        (
            "stdout",
            child.stdout_truncated,
            options.capture_cap.stdout,
            child.stdout_drain_issue,
        ),
        (
            "stderr",
            child.stderr_truncated,
            options.capture_cap.stderr,
            child.stderr_drain_issue,
        ),
    ] {
        if truncated {
            return Err(DevError::ChildFailure {
                program: label.to_owned().into(),
                failure: ChildFailureKind::CaptureLimit {
                    stream,
                    limit: bound,
                },
            });
        }
        if let Some(issue @ (DrainIssue::ReadFailed | DrainIssue::ReaderPanicked)) = issue {
            return Err(DevError::Io(std::io::Error::other(format!(
                "{label}: {stream} capture incomplete ({})",
                issue.description()
            ))));
        }
    }
    if child.output_cut {
        return Err(DevError::ChildFailure {
            program: label.to_owned().into(),
            failure: ChildFailureKind::OutputDrain {
                grace: options.drain_grace,
            },
        });
    }
    Ok(())
}

/// Anchor porcelain and committed-blob lookups at Git's actual top level.
pub(crate) fn checkout_root(console: &ConsoleSession, cwd: &Path) -> Result<PathBuf, DevError> {
    checkout_root_with_deadline(console, cwd, ReadDeadline::Standard)
}

pub(super) fn checkout_root_with_deadline(
    console: &ConsoleSession,
    cwd: &Path,
    deadline: ReadDeadline,
) -> Result<PathBuf, DevError> {
    let bytes = run_read(
        console,
        cwd,
        "rev-parse --show-toplevel",
        ["rev-parse", "--path-format=absolute", "--show-toplevel"],
        &[],
        deadline,
    )?;
    let root = bytes
        .strip_suffix(b"\n")
        .map(OsStr::from_bytes)
        .map(Path::new);
    let root = root.filter(|root| root.is_absolute()).ok_or_else(|| {
        DevError::ContractViolation(format!(
            "git rev-parse --show-toplevel returned an invalid root in {}",
            crate::output::path(cwd)
        ))
    })?;
    Ok(root.canonicalize()?)
}

/// Exit 1 is an ordinary negative answer from `git check-ignore -q`.
pub(crate) fn is_ignored(
    console: &ConsoleSession,
    cwd: &Path,
    path: &Path,
    deadline: ReadDeadline,
) -> Result<bool, DevError> {
    match run_read(
        console,
        cwd,
        "check-ignore",
        ["check-ignore", "-q", "--"]
            .map(OsStr::new)
            .into_iter()
            .chain([path.as_os_str()]),
        DEFAULT_PATHSPECS,
        deadline,
    ) {
        Ok(_) => Ok(true),
        Err(DevError::Subprocess {
            ending: crate::error::ProcessEnding::Code(1),
            ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Inventory paths relative to the caller's directory. With no pathspec,
/// `ls-files` keeps entries below that directory and omits sibling paths.
pub(crate) fn visible_paths(
    console: &ConsoleSession,
    cwd: &Path,
) -> Result<Vec<PathBuf>, DevError> {
    listed_paths(console, cwd, &["--others", "--exclude-standard"])
}

#[cfg(test)]
pub(crate) fn index_paths(console: &ConsoleSession, cwd: &Path) -> Result<Vec<PathBuf>, DevError> {
    listed_paths(console, cwd, &[])
}

fn listed_paths(
    console: &ConsoleSession,
    cwd: &Path,
    extra: &[&str],
) -> Result<Vec<PathBuf>, DevError> {
    let bytes = run(
        console,
        cwd,
        "ls-files",
        ["ls-files", "-z", "--cached", "--deduplicate"]
            .into_iter()
            .chain(extra.iter().copied()),
    )?;
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let malformed = || {
        DevError::ContractViolation(format!(
            "git ls-files returned an invalid path listing in {}",
            crate::output::path(cwd)
        ))
    };
    bytes
        .strip_suffix(b"\0")
        .ok_or_else(malformed)?
        .split(|byte| *byte == 0)
        .map(|raw| relative_path(raw).ok_or_else(malformed))
        .collect()
}

pub(super) fn relative_path(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() {
        return None;
    }
    let path = PathBuf::from(OsStr::from_bytes(bytes));
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn missing_git_is_a_spawn_failure_with_the_operation() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("git_command", "missing_git");
        let mut command = ChildPolicy::plain_command(root.join("missing-git"));
        command.current_dir(&root).args(["status", "-z"]);
        let result = capture(
            console,
            command,
            &root,
            "status",
            ReadDeadline::Standard,
            None,
            None,
        );
        assert!(matches!(
            result,
            Err(DevError::Spawn { program, error })
                if program.to_string().starts_with("git status in ")
                    && error.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn inventory_lists_a_conflicted_path_once() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "git_command", "unmerged_inventory");
        let mut trees = Vec::new();
        for content in ["base\n", "ours\n", "theirs\n"] {
            std::fs::write(root.join("file.rs"), content).expect("conflict fixture");
            run(console, &root, "add", ["add", "--force", "--", "file.rs"]).expect("stage fixture");
            let tree = run(console, &root, "write-tree", ["write-tree"]).expect("write tree");
            trees.push(String::from_utf8(tree).expect("tree id").trim().to_owned());
        }
        run(console, &root, "read-tree", ["read-tree", "--empty"]).expect("clear stage zero");
        run(
            console,
            &root,
            "read-tree",
            ["read-tree", "-m"]
                .into_iter()
                .chain(trees.iter().map(String::as_str)),
        )
        .expect("install three unmerged stages");

        let stages =
            run(console, &root, "ls-files", ["ls-files", "-u", "-z"]).expect("list stages");
        assert_eq!(stages.iter().filter(|byte| **byte == 0).count(), 3);
        let expected = vec![PathBuf::from("file.rs")];
        assert_eq!(
            index_paths(console, &root).expect("index inventory"),
            expected
        );
        assert_eq!(
            visible_paths(console, &root).expect("scan inventory"),
            expected
        );
    }
}
