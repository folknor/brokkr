//! What the process that runs `check`'s early phases may start.
//!
//! That process runs without the lock, beside whatever holds it
//! (`crate::check_cmd::preflight`), so it must not build, write or wait.
//! [`restrict`] turns the rule on for the whole process, and every launch
//! boundary in `super::spawn` asks it. A launch is judged by the command it is
//! about to run, so no caller has to declare that it is harmless.

use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// Hold this process to the rule until it exits.
pub(crate) fn restrict() {
    ACTIVE.store(true, Ordering::SeqCst);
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

/// Refuse `command` unless it only asks Git or Cargo about the tree.
pub(super) fn admit(command: &Command) -> Result<(), DevError> {
    if !active() || only_asks(command) {
        return Ok(());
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
