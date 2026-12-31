//! Command context: the command lock, path bootstrap, and the `--commit`
//! worktree lifecycle
//! ([`with_worktree`]). [`bootstrap_config`] resolves host paths from config
//! alone; [`bootstrap`] is the cargo query a command that needs its target
//! dir makes of the tree it acts on.

use crate::build;
use crate::config;
use crate::error::DevError;
use crate::lockfile;
use crate::output::ConsoleSession;
use crate::project::{BuildRoot, Project, ProjectRoot};

/// The build root a fresh hold edits and the policy it applies, recorded once
/// at startup from the detected config. A brokkr process handles one CLI
/// invocation, and every nested lock acquisition in that invocation inherits
/// this detected policy. This is invocation context, used to fill
/// [`lockfile::LockContext::tree`]. The lock layer stores active paths on
/// each hold, including worktree paths.
static CONFIGURED_TREE: std::sync::OnceLock<
    Option<(std::path::PathBuf, crate::tree_policy::TreePolicy)>,
> = std::sync::OnceLock::new();

/// Record the invocation's tree target. The first call wins.
pub(crate) fn set_configured_tree(
    tree: Option<(std::path::PathBuf, crate::tree_policy::TreePolicy)>,
) {
    CONFIGURED_TREE.set(tree).ok();
}

fn configured_tree() -> Option<crate::tree_policy::TreeTarget<'static>> {
    CONFIGURED_TREE
        .get()
        .and_then(Option::as_ref)
        .map(|(dir, policy)| crate::tree_policy::TreeTarget { dir, policy })
}

/// Whether the invocation's config hides toolchain pins (`disable_toolchain`).
pub(crate) fn hides_toolchain_pins() -> bool {
    configured_tree().is_some_and(|tree| tree.policy.disable_toolchain)
}

/// Another guard on the hold dispatch or [`with_worktree`] took. It never
/// acquires one: a fresh hold needs the invocation's roots and project, which
/// a handler that only re-enters does not have.
pub(crate) fn reenter_command_lock(
    console: &ConsoleSession,
) -> Result<lockfile::LockGuard, DevError> {
    lockfile::require_hold(console, || {
        DevError::Internal("this command runs under a hold taken before its handler".into())
    })
}

/// Acquire the global per-user lock for a non-bench command.
///
/// Commands that build, write to data/scratch dirs, or run long-lived
/// processes should call this to prevent concurrent brokkr invocations
/// from corrupting shared state. The caller holds the lock until it drops
/// the returned guard. A fresh acquisition opens the dispatch log, if supplied.
///
/// If another brokkr holds the lock, this prints a waiting message and
/// proceeds once it acquires the lock. Without a configured project,
/// the lock label defaults to `"brokkr"`.
pub(crate) fn acquire_cmd_lock(
    console: &ConsoleSession,
    project: Option<&Project>,
    project_root: &ProjectRoot,
    build_root: &BuildRoot,
    run_log: Option<&crate::run_log::RunLog<'_>>,
) -> Result<lockfile::LockGuard, DevError> {
    // The stray reap and the stale-guard warning run inside
    // `lockfile::acquire`'s fresh-hold path, so every acquirer gets them -
    // not only the commands that come through here.
    lockfile::acquire(
        console,
        &lockfile::LockContext {
            project: project.map(Project::name),
            command: crate::cli::invocation()?,
            project_root,
            build_root,
            tree: configured_tree(),
            run_log,
            share: None,
        },
    )
}

/// Resolve project info (target_dir) using cargo metadata.
pub(crate) fn bootstrap(
    console: &ConsoleSession,
    build_root: &BuildRoot,
) -> Result<build::ProjectInfo, DevError> {
    build::project_info(console, build_root.as_path())
}

/// Resolve paths for the current host from an already-loaded config: config
/// alone, no cargo query, so no code tree's state can fail it. A command
/// that needs the cargo target dir asks [`bootstrap`] of the tree it acts on.
pub(crate) fn bootstrap_config(
    dev_config: &config::DevConfig,
    project_root: &ProjectRoot,
) -> Result<config::ResolvedPaths, DevError> {
    let hostname = config::hostname()?;
    Ok(config::resolve_paths(
        dev_config,
        &hostname,
        project_root.as_path(),
    ))
}

/// Resolve the worktree retention value for this machine at the shared
/// context boundary.
pub(crate) fn worktree_keep(dev_config: &config::DevConfig) -> Result<usize, DevError> {
    let hostname = config::hostname()?;
    Ok(dev_config.worktree_keep(&hostname))
}

// ---------------------------------------------------------------------------
// Worktree lifecycle helper
// ---------------------------------------------------------------------------

/// Run a closure with an optional git worktree for retroactive benchmarking.
///
/// The code checkout supplies git identity; the separate project root owns
/// bookkeeping. A commit selects a derived checkout and `f` always receives
/// a concrete build root, including when no commit was requested.
///
/// With a commit (and not `dry_run`), the global lock is taken before any
/// worktree is evicted, replaced or created, and held until `f` returns; the
/// locks `f` takes re-enter that hold. A closure must therefore not wait on
/// another *process* that needs the brokkr lock.
///
/// Worktrees persist across runs so their isolated target dir survives.
/// Reuse is automatic when the same commit is requested again. Run
/// `brokkr clean --worktrees` to garbage collect.
#[allow(clippy::too_many_arguments)]
pub(crate) fn with_worktree<F, T>(
    console: &ConsoleSession,
    project: Option<&Project>,
    project_root: &ProjectRoot,
    build_root: &BuildRoot,
    commit: Option<&str>,
    dry_run: bool,
    tree: &crate::tree_policy::TreePolicy,
    keep: usize,
    run_log: Option<&crate::run_log::RunLog<'_>>,
    f: F,
) -> Result<T, DevError>
where
    F: FnOnce(&BuildRoot) -> Result<T, DevError>,
{
    // The git repo a worktree is cut from: the code tree (cwd) when the
    // config lives one level up, otherwise the project root itself.
    let git_root = build_root.as_path();
    match commit {
        Some(hash) if dry_run => {
            console.dry_run_msg(&format!("skipping worktree creation for {hash}"));
            f(build_root)
        }
        Some(hash) => {
            // Take the global lock BEFORE touching any worktree, and hold it
            // across the closure. Eviction and stale-replacement delete
            // directories another brokkr may be building in (`is_dirty` cannot
            // see that use - `target/` is gitignored), `worktrees.toml` is a
            // read-modify-write, and `clean --worktrees` removes the same
            // directories under the lock. The closure's own acquires re-enter
            // this hold (`lockfile::acquire` is re-entrant within the process),
            // so the build and measurement run under the same hold rather than
            // leaving a window between housekeeping and build.
            //
            // The record this acquisition writes is the one `brokkr lock` and a
            // waiter's message show for the whole run (the closure's re-entrant
            // acquires never rewrite it), so it carries the caller's project
            // and the invoked command, not a bookkeeping name.
            // The live build root's tree is not what this run builds, so no
            // edit stands in it. Asking rustup for its toolchain can move its
            // pin for a moment (`worktree::origin_target_root`). The
            // worktree's tree is activated below, once its checkout exists.
            let lock = lockfile::acquire_without_tree(
                console,
                &lockfile::LockContext {
                    project: project.map(Project::name),
                    command: crate::cli::invocation()?,
                    project_root,
                    build_root,
                    tree: None,
                    run_log,
                    share: None,
                },
            )?;

            // Retention runs from `create`'s cut hook: only when a worktree is
            // actually cut, never on reuse, so the cost lands beside a build
            // you are already paying for and no run is turned into a
            // destructive operation merely by happening. A project that stops
            // growing therefore never shrinks on its own - `clean --worktrees`
            // is the explicit hammer for that. Never fatal: housekeeping must
            // not fail the measurement that was actually asked for.
            let project_path = project_root.as_path();
            let mut cut_store = None;
            let wt = build_root.at_commit(console, &lock, hash, |held, cutting| {
                let mut store =
                    crate::worktree_record::Store::load_for_use(console, held, project_path);
                if let Some(store) = &mut store
                    && let Err(e) = crate::worktree_record::enforce(
                        console,
                        store,
                        held,
                        project_path,
                        git_root,
                        keep,
                        cutting,
                    )
                {
                    console.warn(&format!("worktree retention: {e}"));
                }
                // Remember failed reads too, so bookkeeping reports them once.
                cut_store = Some(store);
            })?;
            let store = cut_store.unwrap_or_else(|| {
                crate::worktree_record::Store::load_for_use(console, &lock, project_path)
            });
            if let Some(mut store) = store
                && let Err(e) = store.touch(console, &lock, project_path, wt.record_name())
            {
                console.warn(&format!("worktree bookkeeping: {e}"));
            }
            // The one line naming the commit. Neutral wording: this serves
            // `run`, `crit` and the measured commands alike.
            console.run_msg(&format!("commit {} ({})", wt.commit(), wt.subject()));
            // The worktree is a checkout of `hash`, which carries its own
            // committed toolchain pin and cargo config. Apply the tree policy
            // to it for the closure. The edit borrows `lock`, so it is undone
            // before the flock is released. An inactive policy still reserves
            // the checkout, which keeps retention from evicting it meanwhile.
            let tree_edit = lock.edit_tree(console, wt.as_path(), tree)?;
            crate::stray::reap_after_lock(console, wt.as_path(), &lock)?;
            let result = f(&wt);
            drop(tree_edit);
            // Under the lock still, and once the tree edit no longer shows as
            // a change.
            wt.restore_lockfiles(console, build_root);
            drop(lock);
            result
        }
        None => f(build_root),
    }
}

#[cfg(test)]
mod command_label_tests {
    #[test]
    fn lock_labels_are_command_names() {
        for id in crate::cli::COMMANDS {
            assert_eq!(crate::cli::CommandId::from_name(id.spec().name), Some(*id));
        }
    }
}
