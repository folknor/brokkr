//! Presentation and cleanup policy for `brokkr clean`.

use std::path::Path;

pub(crate) mod layout;

use crate::config;
use crate::context::{bootstrap, bootstrap_config};
use crate::error::DevError;
use crate::litehtml;
use crate::maintenance::ScanErrors;
use crate::output;
use crate::project::Project;
use crate::worktree;

/// What a `brokkr clean` run should reclaim beyond the routine scratch. `cargo`
/// is handled at the dispatch site (it shells out); everything else flows
/// through here.
#[derive(Clone, Copy)]
pub(crate) struct CleanOpts<'g> {
    /// The command's hold; `None` only for a dry run, which removes nothing.
    pub(crate) hold: Option<&'g crate::lockfile::LockGuard>,
    /// The dispatch site already reported the cargo sweep.
    pub(crate) cargo_swept: bool,
    /// The fresh-hold maintenance pass reported removals or an incomplete scan.
    pub(crate) maintenance_reported: bool,
    pub(crate) worktrees: bool,
    pub(crate) dry_run: bool,
}

/// Removal helper that honours `--dry-run`: in dry-run it reports the path and
/// removes nothing; otherwise it deletes and propagates failures. Counts only
/// paths that were removed or would be removed so the caller can tell an empty
/// sweep from a productive one.
struct Cleaner {
    dry_run: bool,
    hits: std::cell::Cell<usize>,
    scans: std::cell::RefCell<ScanErrors>,
}

impl Cleaner {
    fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            hits: std::cell::Cell::new(0),
            scans: std::cell::RefCell::default(),
        }
    }

    fn dir(&self, path: &Path) -> Result<bool, DevError> {
        self.dir_by(path, |p| std::fs::remove_dir_all(p))
    }

    /// [`dir`](Self::dir) for a pbfhogg target, through the reservation gate
    /// (`crate::reservations`): a tree a reserved launch uses, or one
    /// holding a pbfhogg backup, is named and skipped, not removed, and the
    /// rest of the clean goes on.
    fn guarded_dir(&self, path: &Path) -> Result<bool, DevError> {
        self.dir_by(path, crate::reservations::remove_dir_all)
    }

    /// [`dir`](Self::dir) for a directory whose path comes from
    /// configuration, through the gate without its pbfhogg backup walk: a
    /// configured path can name a directory a script-bench iteration sits
    /// under, which a held borrow keeps.
    fn reserved_dir(&self, path: &Path) -> Result<bool, DevError> {
        self.dir_by(path, crate::reservations::remove_reserved_tree)
    }

    fn dir_by(
        &self,
        path: &Path,
        remove: impl Fn(&Path) -> std::io::Result<()>,
    ) -> Result<bool, DevError> {
        let present = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata.file_type().is_dir() || metadata.file_type().is_symlink(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(clean_io_error("cannot inspect", path, &error)),
        };
        let removed = present
            && (self.dry_run || self.removed(path, remove(path), "cannot remove directory")?);
        if removed {
            self.hits.set(self.hits.get() + 1);
        }
        Ok(removed)
    }

    fn file(&self, path: &Path) -> Result<bool, DevError> {
        self.file_by(path, |p| std::fs::remove_file(p))
    }

    /// [`file`](Self::file) for a pbfhogg target, through the reservation
    /// gate, skipping a refused one as [`guarded_dir`](Self::guarded_dir) does.
    fn guarded_file(&self, path: &Path) -> Result<bool, DevError> {
        self.file_by(path, crate::reservations::remove_file)
    }

    fn file_by(
        &self,
        path: &Path,
        remove: impl Fn(&Path) -> std::io::Result<()>,
    ) -> Result<bool, DevError> {
        let present = match std::fs::symlink_metadata(path) {
            Ok(metadata) => !metadata.file_type().is_dir() || metadata.file_type().is_symlink(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(clean_io_error("cannot inspect", path, &error)),
        };
        let removed =
            present && (self.dry_run || self.removed(path, remove(path), "cannot remove file")?);
        if removed {
            self.hits.set(self.hits.get() + 1);
        }
        Ok(removed)
    }

    /// Whether a removal of a present `path` happened: gone meanwhile is
    /// false, a reservation refusal is named and false, any other error fails.
    fn removed(
        &self,
        path: &Path,
        result: std::io::Result<()>,
        action: &str,
    ) -> Result<bool, DevError> {
        match result {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) if crate::reservations::is_refusal(&error) => {
                output::warn(&format!("kept {}: {error}", output::path(path)));
                Ok(false)
            }
            Err(error) => Err(clean_io_error(action, path, &error)),
        }
    }

    /// Verb for "N files" style messages.
    fn verb(&self) -> &'static str {
        if self.dry_run {
            "would remove"
        } else {
            "removed"
        }
    }

    /// Verb for "X" (named target) style messages.
    fn past(&self) -> &'static str {
        if self.dry_run {
            "would clean"
        } else {
            "cleaned"
        }
    }
}

/// Reclaim every free lease in the launch lease store (`crate::reservations`),
/// with its private directories, and say what is kept and why.
fn reclaim_launch_leases() {
    let report = crate::reservations::reclaim();
    for line in report {
        output::warn(&line);
    }
}

fn clean_io_error(action: &str, path: &Path, source: &std::io::Error) -> DevError {
    DevError::Io(std::io::Error::new(
        source.kind(),
        format!("{action} {}: {source}", crate::output::path(path)),
    ))
}

/// Litehtml: the prepare cache, any capture staging left by an interrupted
/// capture (the published references in `fixtures/` are never touched), and
/// the per-user Node script cache, which keeps one directory per bundled
/// script version, including the hashed capture script, each with its own
/// node_modules. There is no project-local `.brokkr/capture.js`; every stale
/// version goes and the current one stays so the next run does not reinstall.
fn clean_litehtml(state: Option<&layout::ProjectState>, c: &Cleaner) -> Result<(), DevError> {
    if let Some(state) = state {
        if c.dir(state.litehtml().prepare_cache())? {
            output::run_msg(&format!("{} litehtml prepare cache", c.verb()));
        }
        if c.dir(state.litehtml().capture_staging())? {
            output::run_msg(&format!("{} litehtml capture staging", c.verb()));
        }
    }
    let stale = litehtml::cmd::stale_script_cache_dirs();
    for dir in &stale {
        c.dir(dir)?;
    }
    if !stale.is_empty() {
        output::run_msg(&format!(
            "{} {}",
            c.verb(),
            output::count(stale.len(), "stale litehtml script cache")
        ));
    }
    Ok(())
}

/// The stores under the project state root, removed by fixed name, so only
/// under a real root: through a linked `.brokkr` they would be another tree's
/// directories. A link at a store itself is removed as the link.
fn clean_project_state(
    project: &Project,
    state: &layout::ProjectState,
    c: &Cleaner,
) -> Result<(), DevError> {
    let state_is_real = match state.existing_store_dir(state.root()) {
        // Absent: every removal below is a no-op, and serve still reconciles.
        Ok(_) => true,
        Err(e) => {
            output::warn(&format!("leaving project state alone: {e}"));
            false
        }
    };
    if state_is_real {
        clean_sidecar_fifos(state, c)?;
        if c.dir(&state.test_hung_dir())? {
            output::run_msg(&format!("{} test-hung snapshots", c.verb()));
        }
        clean_snapshots(project, state, c)?;
    }
    if *project == Project::Litehtml {
        clean_litehtml(state_is_real.then_some(state), c)?;
    }
    Ok(())
}

pub(crate) fn cmd_clean(
    dev_config: &config::DevConfig,
    project: &Project,
    project_root: &crate::project::ProjectRoot,
    build_root: &crate::project::BuildRoot,
    opts: CleanOpts<'_>,
) -> Result<(), DevError> {
    let CleanOpts {
        hold,
        cargo_swept,
        maintenance_reported,
        worktrees,
        dry_run,
    } = opts;
    let c = Cleaner::new(dry_run);
    // Worktrees are keyed by the *build* root, because that is the git repo
    // `Worktree::create` cuts them from and the checkout whose path names their
    // directory in the container (and, for legacy siblings, their parent and
    // prefix). `worktree::list` derives all of that from whatever root it is
    // handed, so handing it the project root under the config-one-level-up
    // layout looks under the wrong key and reports zero - a silent no-op for
    // the flag whose whole job is reclaiming gigabytes.
    //
    // Passed in rather than re-derived from cwd. It is the same value today -
    // `project::detect` sets the build root to cwd - but re-deriving it here
    // states an invariant this function cannot enforce, and the caller already
    // holds the real one. Two roots that must agree should be threaded, not
    // independently recomputed and hoped to match.
    let worktree_root = build_root.as_path();
    // Cargo's launcher can install a pinned toolchain or update its state.
    // Resolving the effective target also depends on Cargo's workspace and
    // config rules. Leave that part of the inventory to a real clean.
    let target_dir = if dry_run {
        None
    } else {
        Some(bootstrap(build_root)?.target_dir)
    };
    let paths = bootstrap_config(dev_config, project_root)?;
    let project_root = project_root.as_path();
    let state = layout::ProjectState::new(project_root);

    // Every project's: a script-bench iteration of any project holds an
    // owner lease in the store, and a crashed one is reclaimed here once
    // nothing holds a borrow of it.
    if dry_run {
        // Even a no-op through the reservation gate reclaims free leases.
        // Its overlap and backup checks share the mutation path, so the
        // preview can only give unguarded filesystem observations here.
        output::dry_run_msg(
            "listing cleanup candidates (launch leases and removal guards are checked during removal)",
        );
        output::dry_run_msg(
            "Cargo target directories and sidecar FIFOs are checked during removal",
        );
        crate::maintenance::preview(project_root);
    } else {
        reclaim_launch_leases();
    }
    if let Some(target_dir) = target_dir.as_deref() {
        // Keep reclaiming the retired verify harness's output at its exact
        // path under Cargo's resolved target. The host `target` key gives
        // no evidence of that location.
        if *project == Project::Pbfhogg {
            let verify_dir = layout::PbfhoggLayout::verify_output(target_dir);
            if c.guarded_dir(&verify_dir)? {
                output::run_msg(&format!("{} verify output", c.verb()));
            }
        }
        clean_isolated_targets(target_dir, &c);
    }

    clean_scratch(project, &paths, &c)?;
    clean_project_state(project, &state, &c)?;

    let worktree_inventory = if worktrees || !dry_run {
        worktree::list_for_clean(worktree_root, &mut c.scans.borrow_mut())
    } else {
        Ok((Vec::new(), Vec::new()))
    };
    let scans = c.scans.borrow();
    if dry_run {
        scans.report("cleanup scan", output::dry_run_msg);
    } else {
        scans.report("cleanup scan", output::warn);
    }
    let (slots, legacy) = worktree_inventory?;
    let found = slots.len() + legacy.len();
    if !cargo_swept
        && !maintenance_reported
        && !worktrees
        && !dry_run
        && c.hits.get() == 0
        && !scans.incomplete()
    {
        output::run_msg("nothing to clean");
    }

    if worktrees {
        // Deep clean: `--worktrees` reclaims the expensive *persistent* state.
        // Legacy sibling worktrees (from before the `~/.brokkr/worktrees`
        // container) count and go too, or the move would orphan them.
        if dry_run {
            output::run_msg(&format!(
                "would remove {}",
                output::count(found, "worktree")
            ));
        } else {
            let hold = hold.ok_or_else(|| {
                DevError::Internal("clean --worktrees reached removal without the hold".into())
            })?;
            let removed = worktree::purge_all(hold, worktree_root, &slots, &legacy)?;
            // Report found as well as removed. A bare "removed 0" reads as
            // "nothing to do", which is indistinguishable from "looked in the
            // wrong place" - and these worktrees carry an isolated target dir
            // each, so a cleanup that silently reclaims nothing is how the
            // cargo volume fills up. A worktree's target dir goes with it.
            if removed == found {
                output::run_msg(&format!("removed {}", output::count(removed, "worktree")));
            } else {
                output::run_msg(&format!(
                    "removed {removed} of {} found",
                    output::count(found, "worktree")
                ));
            }
        }
    } else if found > 0 {
        output::run_msg(&format!(
            "{} persistent; run `brokkr clean --worktrees` to remove",
            output::count(found, "worktree"),
        ));
    }

    Ok(())
}

/// `brokkr clean --cargo [PKG]`: wipe the project's own build artifacts
/// (all profiles) while keeping dependency artifacts cached - the fix for
/// stale incremental-build state (e.g. phantom undefined-symbol linker
/// errors).
pub(crate) fn cargo_clean_package(build_root: &Path, pkg: &str) -> Result<(), DevError> {
    output::run_msg(&format!("cargo clean -p {pkg}"));
    let captured = output::run_cargo(
        &["clean", "--color", "never", "-p", pkg],
        build_root,
        &[],
        None,
    )?;
    captured.check_success("cargo clean")?;
    let stderr = String::from_utf8_lossy(&captured.stderr);
    if let Some(summary) = cargo_clean_summary(&stderr) {
        output::run_msg(summary);
    }
    Ok(())
}

/// Cargo prints the removal status on stderr alongside diagnostics.
fn cargo_clean_summary(stderr: &str) -> Option<&str> {
    stderr.lines().rev().map(str::trim).find(|line| {
        let Some((count, units)) = line
            .strip_prefix("Removed ")
            .and_then(|rest| rest.split_once(' '))
        else {
            return false;
        };
        let (unit, size) = units.split_once(", ").unwrap_or((units, ""));
        !count.is_empty()
            && count.bytes().all(|byte| byte.is_ascii_digit())
            && matches!(unit, "file" | "files" | "directory" | "directories")
            && (units == unit || size.ends_with(" total"))
    })
}

/// Clean the exact scratch paths named by each project's typed layout.
fn clean_scratch(
    project: &Project,
    paths: &config::ResolvedPaths,
    c: &Cleaner,
) -> Result<(), DevError> {
    if *project == Project::Nidhogg {
        // A retired ingest run could leave a full store at any of these
        // three constructed names. Keep the overlap gate for this cleanup.
        // The similarly named project-root tmp directories belong to nidhogg.
        for ingest_output in layout::NidhoggLayout::new(paths).ingest_outputs() {
            if c.reserved_dir(&ingest_output)? {
                output::run_msg(&format!(
                    "{} nidhogg {}",
                    c.past(),
                    output::path(&ingest_output)
                ));
            }
        }
    }

    if *project == Project::Pbfhogg {
        let pbfhogg = layout::PbfhoggLayout::new(paths);
        let mut removed = 0usize;
        for file in pbfhogg.scratch_files() {
            removed += usize::from(c.guarded_file(&file)?);
        }
        for dir in pbfhogg.scratch_dirs() {
            removed += usize::from(c.guarded_dir(&dir)?);
        }
        if removed > 0 {
            output::run_msg(&format!(
                "{} {}",
                c.verb(),
                output::count(removed, "pbfhogg scratch output")
            ));
        }
        // Run directories the retired `brokkr library` left.
        clean_library_runs(paths, c)?;
    }
    Ok(())
}

/// The isolated rustflags, unification, member-check and fixture-lint caches
/// under Cargo's resolved target root: only the leaves brokkr's ownership
/// marker proves it allocated (`crate::isolated_target`). A real clean only;
/// the preview never resolves the target root.
fn clean_isolated_targets(target_dir: &Path, c: &Cleaner) {
    let swept = crate::isolated_target::sweep(target_dir);
    if swept.removed > 0 {
        c.hits.set(c.hits.get() + swept.removed);
        output::run_msg(&format!(
            "{} {}",
            c.verb(),
            output::count(swept.removed, "isolated target dir")
        ));
    }
    if let Some((first, why)) = swept.kept.first() {
        output::warn(&format!(
            "kept {} in {} that brokkr cannot prove it allocated; first: {} ({why})",
            output::count(swept.kept.len(), "entry"),
            crate::isolated_target::CONTAINER,
            output::path(first)
        ));
    }
    for failure in swept.failures {
        c.scans
            .borrow_mut()
            .directory(target_dir, std::io::Error::other(failure));
    }
    report_legacy_isolated_targets(target_dir);
}

/// Name the flat caches an older brokkr left at the target root. A name
/// there proves no ownership (a custom profile or target can produce any of
/// them), so they are reported, never removed.
fn report_legacy_isolated_targets(target_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(target_dir) else {
        return;
    };
    let legacy: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                crate::target_namespace::LEGACY_PREFIXES
                    .iter()
                    .any(|p| name.strip_prefix(p).is_some_and(|rest| !rest.is_empty()))
            }) && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
                && std::fs::symlink_metadata(path.join("CACHEDIR.TAG")).is_ok_and(|m| m.is_file())
        })
        .collect();
    if let Some(first) = legacy.first() {
        output::warn(&format!(
            "{} at the target root may be isolated caches an older brokkr left; brokkr no \
             longer removes them, since a name proves nothing there. Delete them by hand if \
             they are brokkr's; first: {}",
            output::count(legacy.len(), "Cargo target dir"),
            output::path(first)
        ));
    }
}

/// Build snapshots, ended serve generations and the retired verify cache.
fn clean_snapshots(
    project: &Project,
    state: &layout::ProjectState,
    c: &Cleaner,
) -> Result<(), DevError> {
    // A script may still be running a snapshot `brokkr build` handed it.
    if c.dir(&state.artifacts_dir())? {
        output::run_msg(&format!("{} build artifact snapshots", c.verb()));
    }
    // A served program runs from its generation's own links, so the store
    // above goes while it serves; only an ended generation's directory (its
    // log, and the links of one whose supervisor was killed) goes here.
    let mut ended = 0usize;
    for dir in crate::serve::ended_generations(&state.serve_dir(), c.dry_run) {
        ended += usize::from(c.dir(&dir)?);
    }
    if ended > 0 {
        output::run_msg(&format!(
            "{} {}",
            c.verb(),
            output::count(ended, "ended serve generation")
        ));
    }
    // The exact state path lets clean reclaim the retired verify cache.
    if *project == Project::Pbfhogg && c.guarded_dir(&state.verify_reference_dir())? {
        output::run_msg(&format!("{} verify reference cache", c.verb()));
    }
    Ok(())
}

/// Remove the marker FIFOs no process reads (`crate::sidecar::namespace`)
/// from the state root, where they are made. Under the namespace lock, waited
/// for, so no creation is mid-way.
fn clean_sidecar_fifos(state: &layout::ProjectState, c: &Cleaner) -> Result<(), DevError> {
    use crate::sidecar::namespace;
    // Acquiring the namespace lock may create it and may wait for a live
    // creator. Without it, a FIFO could be between creation and reader open.
    if c.dry_run {
        return Ok(());
    }
    let root = state.root();
    match std::fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            output::warn(&format!(
                "sidecar FIFO scan incomplete: cannot inspect {}: {error}",
                output::path(root)
            ));
            return Ok(());
        }
    }
    let sweep = namespace::Sweep::acquire(root)?;
    let scan = sweep.abandoned();
    if let Some(error) = scan.first_error {
        output::warn(&format!(
            "sidecar FIFO scan incomplete ({}): {error}",
            output::count(scan.failures, "error")
        ));
    }
    let mut removed = 0usize;
    for fifo in scan.paths {
        removed += usize::from(c.file(&fifo)?);
    }
    if removed > 0 {
        output::run_msg(&format!(
            "{} {}",
            c.verb(),
            output::count(removed, "sidecar FIFO")
        ));
    }
    Ok(())
}

/// Remove the run directories the retired `brokkr library` left, each
/// through the reservation gate, so a run an orphan still holds keeps only
/// itself; a scenario directory left empty goes through the gate too.
fn clean_library_runs(paths: &config::ResolvedPaths, c: &Cleaner) -> Result<(), DevError> {
    let layout = layout::PbfhoggLayout::new(paths);
    let mut removed = 0usize;
    let mut scan = c.scans.borrow_mut();
    for scenario in layout.library_scenarios(&mut scan) {
        for run in layout::PbfhoggLayout::library_dirs(&scenario, &mut scan) {
            removed += usize::from(c.guarded_dir(&run)?);
        }
        if !c.dry_run
            && let Some(mut entries) = scan.read_dir(&scenario, &scenario)
        {
            match entries.next() {
                None => {
                    c.guarded_dir(&scenario)?;
                }
                Some(Err(e)) => scan.entry(&scenario, e),
                Some(Ok(_)) => {}
            }
        }
    }
    if removed > 0 {
        output::run_msg(&format!(
            "{} {}",
            c.verb(),
            output::count(removed, "library run directory")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{CleanOpts, cargo_clean_summary, cmd_clean, layout};

    #[test]
    fn preview_works_without_cargo_and_leaves_project_state_alone() {
        let root = crate::test_scratch::scratch("clean", "lockless_preview");
        std::fs::write(root.join("brokkr.toml"), "project = \"preview\"\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[invalid toml\n").unwrap();
        let detected = crate::project::Detection::load(root.clone(), root.clone()).unwrap();
        let state = layout::ProjectState::new(&root);
        let candidate = state.test_hung_dir().join("snapshot");
        std::fs::create_dir_all(state.test_hung_dir()).unwrap();
        std::fs::write(&candidate, b"snapshot").unwrap();

        cmd_clean(
            &detected.config,
            &detected.project,
            &detected.project_root,
            &detected.build_root,
            CleanOpts {
                hold: None,
                cargo_swept: false,
                maintenance_reported: false,
                worktrees: false,
                dry_run: true,
            },
        )
        .unwrap();

        assert_eq!(std::fs::read(candidate).unwrap(), b"snapshot");
        assert!(
            !state
                .root()
                .join(crate::sidecar::namespace::LOCK_FILE)
                .exists()
        );
    }

    #[test]
    fn finds_the_removal_status_among_diagnostics() {
        let stderr = "warning: first\n     Removed 12 files, 2.0 MiB total\nwarning: last\n";
        assert_eq!(
            cargo_clean_summary(stderr),
            Some("Removed 12 files, 2.0 MiB total")
        );
    }

    #[test]
    fn accepts_cargos_count_only_forms() {
        for summary in [
            "Removed 0 files",
            "Removed 1 file",
            "Removed 1 directory",
            "Removed 2 directories",
        ] {
            assert_eq!(cargo_clean_summary(summary), Some(summary));
        }
        assert_eq!(
            cargo_clean_summary("warning: Removed 1 file\nRemoved 2 files unexpectedly"),
            None
        );
    }
}
