//! Serve listings, lock and kill reports, measurement refusals and worktree pins.

use super::{
    Outstanding, StackTag, collect_matching, inspect, outstanding, registry, registry_dir, unix_now,
};
use crate::error::DevError;
use crate::lockfile::schema::Scope;
use crate::output::{self, ConsoleSession};
use brokkr_child_env::SERVE_ENV;
use brokkr_lock::RunToken;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Refuse a measurement while any generation is outstanding. Called at every
/// place a measurement begins - a recorded measured session, a ratatoskr sync
/// bench, a script bench before preflight, a criterion sampling run - always
/// under the global hold, which no serve can start inside, so the answer
/// holds for the measurement's whole hold. A process that itself carries a
/// serve token belongs to a served program and never measures.
pub(crate) fn refuse_measurement(console: &ConsoleSession, what: &str) -> Result<(), DevError> {
    if crate::startup::var_os(SERVE_ENV).is_some() {
        return Err(DevError::Refused(format!(
            "{what} refuses inside a served program (this process carries {SERVE_ENV})"
        )));
    }
    crate::lockfile::require_hold(console, || {
        DevError::Internal(format!(
            "{what} checked for live serves without holding the brokkr lock"
        ))
    })?;
    let dir = registry_dir()?;
    let live = outstanding(console, &dir)?;
    if live.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "{what} refuses while {} {} outstanding - a serving process perturbs measurements:",
        output::count(live.len(), "serve"),
        if live.len() == 1 { "is" } else { "are" }
    );
    for one in &live {
        message.push_str("\n  ");
        message.push_str(&one.describe());
    }
    message.push_str("\nstop a serve with `brokkr serve --stop id:TOKEN` using the ID shown above");
    Err(DevError::Refused(message))
}

/// The outstanding generation, if any, that recorded `slot` as a worktree it
/// was built in, as a refusal line naming it and its stop. Worktree removal
/// asks this before deleting a slot, under the global hold, which is also
/// where generations are published, so no pin appears behind the answer;
/// retirement outside the hold only shrinks the set.
///
/// Inspection only: a removal path never SIGKILLs. A
/// free entry here whose census finds nothing pins nothing, an entry whose
/// standing is unknown keeps its pins. A registry that cannot be read is an
/// error, never "unpinned". A corrupt intent cannot identify its slots, so
/// it blocks worktree removal until the record can be checked.
pub(crate) fn pinning(_console: &ConsoleSession, slot: &Path) -> Result<Option<String>, DevError> {
    let Some(dir) = registry::dir() else {
        return Ok(None);
    };
    pinning_in(&dir, slot)
}

pub(super) fn pinning_in(dir: &Path, slot: &Path) -> Result<Option<String>, DevError> {
    let canonical = std::fs::canonicalize(slot).ok();
    let names = |recorded: &PathBuf| {
        recorded == slot
            || canonical
                .as_ref()
                .is_some_and(|c| std::fs::canonicalize(recorded).is_ok_and(|r| &r == c))
    };
    let found = collect_matching(dir, |entry| {
        entry
            .intent
            .as_ref()
            .is_none_or(|intent| intent.worktrees.iter().any(names))
    })?;
    Ok(found.first().map(|one| {
        if one.intent.is_none() {
            format!(
                "{} may use this worktree; repair its registry entry first",
                one.describe()
            )
        } else {
            format!(
                "{} was built in this worktree and remains outstanding",
                one.describe()
            )
        }
    }))
}

/// Warn, once per process, when a fresh hold finds serves registered: the
/// command proceeds beside them, but a measurement would refuse. Reads the
/// registry only; reconciling is for the commands that act on it.
pub(crate) fn warn_if_live(console: &ConsoleSession) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if cfg!(test)
        || matches!(
            crate::cli::invocation(),
            Ok(crate::cli::CommandId::Serve | crate::cli::CommandId::Stack)
        )
    {
        return;
    }
    let live = registry_dir().and_then(|dir| inspect(&dir));
    if live.as_ref().is_ok_and(Vec::is_empty)
        || WARNED.swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    match live {
        Ok(live) => {
            let names = live
                .iter()
                .map(Outstanding::describe)
                .collect::<Vec<_>>()
                .join(", ");
            console.warn(&format!(
                "{} outstanding ({names}); measurements check these before starting",
                output::count(live.len(), "serve")
            ));
        }
        Err(e) => console.warn(&format!("cannot check for outstanding serves: {e}")),
    }
}

/// The outstanding generations in one line, for a bare `brokkr lock`.
pub(crate) fn lock_summary() -> Option<String> {
    let dir = registry::dir()?;
    match inspect(&dir) {
        Ok(live) if live.is_empty() => None,
        Ok(live) => {
            let names: Vec<_> = live.iter().map(Outstanding::name).collect();
            Some(format!(
                "{}: {}",
                output::count(live.len(), "serve"),
                names.join(", ")
            ))
        }
        Err(e) => Some(format!("serves: {e}")),
    }
}

/// The outstanding generations as `brokkr lock --full` reports them, one line
/// each.
pub(crate) fn lock_report(_console: &ConsoleSession) -> Vec<String> {
    let Some(dir) = registry::dir() else {
        return Vec::new();
    };
    match inspect(&dir) {
        Ok(live) => live
            .iter()
            .map(|serve| serve.describe_with_id(&serve.listed_id(&live)))
            .collect(),
        Err(e) => vec![format!("serves: {e}")],
    }
}

/// The outstanding generations `brokkr kill` reports as left running: those
/// whose intent `in_scope` accepts (configured, project, state root), one
/// line each naming the exact token for the stop command. Looks only, like
/// [`lock_report`]. A kill never
/// stops an established serve: it cancels commands, and a serve whose start
/// returned is no command in flight.
pub(crate) fn kill_report(
    _console: &ConsoleSession,
    in_scope: &dyn Fn(&Scope) -> bool,
) -> Vec<String> {
    let Some(dir) = registry::dir() else {
        return Vec::new();
    };
    match inspect(&dir) {
        Ok(live) => live
            .iter()
            .filter(|o| o.intent.as_ref().is_some_and(|i| in_scope(&i.scope)))
            .map(|o| {
                format!(
                    "{} left running; `brokkr serve --stop id:{}` stops it",
                    o.describe(),
                    o.token.as_str()
                )
            })
            .collect(),
        Err(e) => vec![format!("serves: {e}")],
    }
}

/// Bare `brokkr serve`: every outstanding generation, all projects, a
/// stack's members grouped under their stack (`crate::stack::cli`).
pub(crate) fn cmd_list(console: &ConsoleSession) -> Result<(), DevError> {
    crate::stack::cli::list(console, crate::stack::cli::Listing::Serves)
}

/// One outstanding generation as a listing renders it.
pub(crate) struct Listed {
    pub(crate) token: RunToken,
    /// The intent's state root, serve name and stack tag, when it decodes.
    pub(crate) affiliation: Option<(PathBuf, String, Option<StackTag>)>,
    /// The summary line, with an id that is a usable stop selector among
    /// every outstanding generation.
    pub(crate) head: String,
    /// What it runs, its age, root and log, when its intent decodes.
    pub(crate) details: Vec<String>,
}

/// Every outstanding generation, observed without signalling or retiring
/// anything.
pub(crate) fn listing() -> Result<Vec<Listed>, DevError> {
    let dir = registry_dir()?;
    let live = inspect(&dir)?;
    let now = unix_now();
    Ok(live
        .iter()
        .map(|one| {
            let mut details = Vec::new();
            if let Some(i) = &one.intent {
                let age = match now.zip(i.launched) {
                    Some((now, launched)) => format!(
                        "up {}",
                        output::format_duration(Duration::from_secs(now.saturating_sub(launched)))
                    ),
                    None => "age unavailable".to_owned(),
                };
                let what = match &i.exec {
                    Some(exe) => format!("command {}", crate::output::path(exe)),
                    None => format!("target {}", i.target),
                };
                details.push(format!(
                    "{what}, {age}, root {}",
                    crate::output::path(&i.scope.root)
                ));
                details.push(format!("log {}", crate::output::path(&i.log())));
            }
            Listed {
                token: one.token.clone(),
                affiliation: one
                    .intent
                    .as_ref()
                    .map(|i| (i.scope.root.clone(), i.name.clone(), i.stack.clone())),
                head: one.describe_with_id(&one.listed_id(&live)),
                details,
            }
        })
        .collect())
}
