//! Cargo formatting invocation.
use crate::output::ConsoleSession;
use crate::{error::DevError, lockfile};

// Cargo and rustfmt interpret the forwarded arguments. The optional hold
// protects tree policy and recovery, including before `fmt --check`. Without
// tree edits to apply, direct formatting can overlap another brokkr command.
pub(crate) fn cmd_fmt(
    console: &ConsoleSession,
    args: &[String],
    lock: Option<&lockfile::LockGuard>,
) -> Result<(), DevError> {
    let mut cargo_args: Vec<String> = vec!["fmt".into()];
    cargo_args.extend(args.iter().cloned());
    match crate::runnables::run_cargo(console, &cargo_args, lock)? {
        0 => Ok(()),
        code => Err(DevError::ExitCode(code)),
    }
}
