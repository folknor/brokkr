//! What the process that runs `check`'s early phases may start.
//!
//! That process runs without the lock, beside whatever holds it
//! (`crate::check_cmd::preflight`), so it must not build, write or wait.
//! [`restrict`] turns the rule on for the whole process, and every launch
//! boundary in `super::spawn` asks it. A launch is judged by the command it is
//! about to run, so no caller has to declare that it is harmless.

use std::io;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::child_wait::REAP_GRACE;
use super::reap::POLL;
use crate::error::DevError;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static VIOLATION: OnceLock<String> = OnceLock::new();

/// The Git commands the convention scans read the tree with.
const GIT_READS: &[&str] = &[
    "cat-file",
    "check-ignore",
    "ls-files",
    "ls-tree",
    "rev-parse",
    "status",
];

/// Why Cargo can't be asked about this tree now.
static CARGO_BLOCK: OnceLock<String> = OnceLock::new();

/// Hold this process to the rule until it exits.
pub(crate) fn restrict() {
    ACTIVE.store(true, Ordering::SeqCst);
}

/// Refuse Cargo too, from now on. For a tree whose toolchain pin or Cargo
/// config the locked run would edit first: Cargo reads both from disk, so its
/// answer now may not be the one that run gets. A phase that has to ask can't
/// finish, which is no violation. Call it before anything can ask, since the
/// metadata cache would keep an earlier answer.
pub(crate) fn block_cargo(why: String) {
    CARGO_BLOCK.set(why).ok();
}

pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// The first thing this process was refused. A phase that needs it is not
/// cheap enough to be early, whatever it made of the refusal.
pub(crate) fn violation() -> Option<&'static str> {
    VIOLATION.get().map(String::as_str)
}

/// Record that `what` was attempted and refuse it.
pub(crate) fn refuse(what: &str) -> DevError {
    VIOLATION.get_or_init(|| what.to_owned());
    DevError::Internal(format!("{what} is not allowed before the brokkr lock"))
}

/// Become the parent of every process a script check orphans from now on, so
/// that [`end_descendants`] can account for it. Right before a script and not
/// at startup: a helper that an earlier Git or Cargo query left is not the
/// script's.
pub(crate) fn adopt_orphans() -> io::Result<()> {
    const ON: libc::c_ulong = 1;
    const UNUSED: libc::c_ulong = 0;
    // SAFETY: prctl with integer arguments.
    let set = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, ON, UNUSED, UNUSED, UNUSED) };
    if set == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// End whatever a finished script check left running. Everything this process
/// starts stays in its own process group, by which its parent ends it, so
/// there is no group per entry to kill as there is under the lock.
///
/// The kernel says when it is done, not the walk over `/proc`: every orphan is
/// adopted here ([`adopt_orphans`]), so no children means no descendants. The
/// walk only finds what to kill, and one that can't see enough of them ends in
/// an error at the budget. It reaps every child, so nothing else may be
/// waiting for one: the worker starts its children one at a time.
pub(crate) fn end_descendants() -> io::Result<()> {
    let started = std::time::Instant::now();
    loop {
        let children = reap_any()?;
        if matches!(children, Children::None) {
            return Ok(());
        }
        if started.elapsed() >= REAP_GRACE {
            return Err(io::Error::other("a process it started is still running"));
        }
        if matches!(children, Children::Reaped) {
            continue;
        }
        crate::shutdown::kill_descendants(std::process::id());
        std::thread::sleep(POLL);
    }
}

enum Children {
    None,
    /// One had ended and is reaped now.
    Reaped,
    Running,
}

/// `__WALL` covers a child made with another exit signal than `SIGCHLD`.
fn reap_any() -> io::Result<Children> {
    loop {
        // SAFETY: an all-zero siginfo_t is a valid value; waitid writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t for the call.
        let result = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::__WALL,
            )
        };
        if result == 0 {
            // SAFETY: waitid succeeded, so si_pid is initialised (zero when no
            // child had ended).
            return Ok(if unsafe { info.si_pid() } == 0 {
                Children::Running
            } else {
                Children::Reaped
            });
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ECHILD) => return Ok(Children::None),
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

/// Refuse `command` unless it only asks Git or Cargo about the tree.
pub(super) fn admit(command: &Command) -> Result<(), DevError> {
    if !active() {
        return Ok(());
    }
    if only_asks(command) {
        return match CARGO_BLOCK.get() {
            Some(why) if command.get_program() == "cargo" => Err(DevError::Refused(format!(
                "cargo can't be asked yet: {why}"
            ))),
            _ => Ok(()),
        };
    }
    let program = command.get_program().to_string_lossy();
    let first = command.get_args().next().unwrap_or_default();
    Err(refuse(&format!(
        "running `{program} {}`",
        first.to_string_lossy()
    )))
}

fn only_asks(command: &Command) -> bool {
    let args: Vec<&str> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap_or_default())
        .collect();
    match command.get_program().to_str() {
        // An option before the command can take a value, so only the one the
        // scans pass is known.
        Some("git") => match args.as_slice() {
            ["--literal-pathspecs", name, ..] | [name, ..] => GIT_READS.contains(name),
            [] => false,
        },
        // The workspace query and no other: without --no-deps cargo resolves,
        // which can download and can write the lockfile.
        Some("cargo") => args == crate::cargo::metadata::Query::workspace().cargo_args(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_questions_about_the_tree_are_admitted() {
        for (program, args, admitted) in [
            ("git", &["status", "--porcelain=v1"][..], true),
            ("git", &["--literal-pathspecs", "ls-tree", "HEAD"], true),
            ("git", &["add", "status"], false),
            ("git", &["-C", "status", "add", "file"], false),
            ("git", &[], false),
            (
                "cargo",
                &["metadata", "--format-version", "1", "--no-deps"],
                true,
            ),
            ("cargo", &["metadata", "--no-deps", "--config", "x"], false),
            ("cargo", &["metadata"], false),
            ("cargo", &["check", "--no-deps"], false),
            ("sh", &["-c", "git status"], false),
        ] {
            let mut command = Command::new(program);
            command.args(args);
            assert_eq!(only_asks(&command), admitted, "{program} {args:?}");
        }
    }
}
