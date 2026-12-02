//! Presentation and cleanup policy for `brokkr clean`.

use crate::output::ConsoleSession;
use std::path::Path;

mod inputs;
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
/// removes nothing; otherwise it deletes. Counts only paths that were removed
/// or would be removed so the caller can tell an empty sweep from a
/// productive one. A failed removal is recorded and the sweep goes on, so one
/// unremovable path never stops an independent reclamation; the first
/// failure is the command's error once every step has run. Only an
/// interrupt stops it early. Every candidate is held against the configured
/// dataset inputs first ([`inputs`]).
///
/// The preview and the real clean list candidates through these same calls,
/// so a separate read-only plan type would repeat the inventory without
/// enforcing anything more: what the two differ on (lease reclamation, the
/// gate, the FIFO lock, Cargo's target root) depends on the hold, and the
/// preview says so.
struct Cleaner {
    dry_run: bool,
    hits: std::cell::Cell<usize>,
    scans: std::cell::RefCell<ScanErrors>,
    inputs: inputs::Inputs,
    failures: std::cell::Cell<usize>,
    /// A removal was refused or a scan outside `scans` was partial.
    partial: std::cell::Cell<bool>,
}

impl Cleaner {
    fn new(dry_run: bool, inputs: inputs::Inputs) -> Self {
        Self {
            dry_run,
            hits: std::cell::Cell::new(0),
            scans: std::cell::RefCell::default(),
            inputs,
            failures: std::cell::Cell::new(0),
            partial: std::cell::Cell::new(false),
        }
    }

    /// Record a step's failure and carry on; an interrupt is returned.
    fn absorb<T>(
        &self,
        console: &ConsoleSession,
        result: Result<T, DevError>,
    ) -> Result<Option<T>, DevError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(DevError::Interrupted) => Err(DevError::Interrupted),
            Err(error) => {
                self.fail(console, &error);
                Ok(None)
            }
        }
    }

    /// An interrupt stops the clean before its next step or removal.
    fn stop(&self) -> Result<(), DevError> {
        if crate::shutdown::should_unwind() {
            Err(DevError::Interrupted)
        } else {
            Ok(())
        }
    }

    /// Print a failure where it happened and count it.
    fn fail(&self, console: &ConsoleSession, error: &dyn std::fmt::Display) {
        console.warn(&format!("clean failed: {error}"));
        self.failures.set(self.failures.get() + 1);
    }

    /// Whether `path`, present, may go: an interrupt stops the clean, and a
    /// configured input keeps it, named.
    fn admitted(&self, console: &ConsoleSession, path: &Path) -> Result<bool, DevError> {
        self.stop()?;
        if self.inputs.blocked() {
            return Ok(false);
        }
        if let Some(why) = self.inputs.sparing(path) {
            console.warn(&format!("kept {}: {why}", output::path(path)));
            return Ok(false);
        }
        Ok(true)
    }

    fn dir(&self, console: &ConsoleSession, path: &Path) -> Result<bool, DevError> {
        self.dir_by(console, path, |path| {
            crate::reservations::remove_reserved_tree(console, path)
        })
    }

    /// [`dir`](Self::dir) for a pbfhogg target, through the reservation gate
    /// (`crate::reservations`): a tree a reserved launch uses, or one
    /// holding a pbfhogg backup, is named and skipped, not removed, and the
    /// rest of the clean goes on.
    fn guarded_dir(&self, console: &ConsoleSession, path: &Path) -> Result<bool, DevError> {
        self.dir_by(console, path, |path| {
            crate::reservations::remove_dir_all(console, path)
        })
    }

    fn dir_by(
        &self,
        console: &ConsoleSession,
        path: &Path,
        remove: impl Fn(&Path) -> std::io::Result<()>,
    ) -> Result<bool, DevError> {
        let present = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata.file_type().is_dir() || metadata.file_type().is_symlink(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                self.absorb::<()>(console, Err(clean_io_error("cannot inspect", path, &error)))?;
                false
            }
        };
        let removed = present
            && self.admitted(console, path)?
            && (self.dry_run
                || self.removed(console, path, remove(path), "cannot remove directory"));
        if removed {
            self.hits.set(self.hits.get() + 1);
        }
        Ok(removed)
    }

    fn file(&self, console: &ConsoleSession, path: &Path) -> Result<bool, DevError> {
        let present = match std::fs::symlink_metadata(path) {
            Ok(metadata) => !metadata.file_type().is_dir() || metadata.file_type().is_symlink(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                self.absorb::<()>(console, Err(clean_io_error("cannot inspect", path, &error)))?;
                false
            }
        };
        let removed = present
            && self.admitted(console, path)?
            && (self.dry_run
                || self.removed(
                    console,
                    path,
                    crate::reservations::remove_file(console, path),
                    "cannot remove file",
                ));
        if removed {
            self.hits.set(self.hits.get() + 1);
        }
        Ok(removed)
    }

    /// Whether a removal of a present `path` happened: gone meanwhile is
    /// false, a reservation refusal is named and false, any other error is
    /// recorded as a failure and false.
    fn removed(
        &self,
        console: &ConsoleSession,
        path: &Path,
        result: std::io::Result<()>,
        action: &str,
    ) -> bool {
        match result {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) if crate::reservations::is_refusal(&error) => {
                console.warn(&format!("kept {}: {error}", output::path(path)));
                self.partial.set(true);
                false
            }
            Err(error) => {
                self.fail(console, &clean_io_error(action, path, &error));
                false
            }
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

fn clean_io_error(action: &str, path: &Path, source: &std::io::Error) -> DevError {
    DevError::Io(std::io::Error::new(
        source.kind(),
        format!("{action} {}: {source}", crate::output::path(path)),
    ))
}

/// Reclaim the prepare cache, retired capture staging and superseded Node
/// bundles. Published Chrome references belong to the visual store.
fn clean_litehtml(
    console: &ConsoleSession,
    state: Option<&layout::ProjectState>,
    c: &Cleaner,
) -> Result<(), DevError> {
    if let Some(state) = state {
        let litehtml = state.litehtml();
        let prepare = litehtml.prepare_cache();
        if c.dir(console, prepare)? {
            console.run_msg(&format!(
                "{} litehtml prepare cache {}",
                c.verb(),
                output::path(prepare)
            ));
        }
        let staging = litehtml.capture_staging();
        if c.dir(console, staging)? {
            console.run_msg(&format!(
                "{} litehtml capture staging {}",
                c.verb(),
                output::path(staging)
            ));
        }
    }
    let stale = litehtml::runtime::stale_cache_dirs(&mut c.scans.borrow_mut());
    let mut removed = 0usize;
    for dir in &stale {
        removed += usize::from(c.dir(console, dir)?);
    }
    if let (true, Some(root)) = (removed > 0, stale.first().and_then(|d| d.parent())) {
        console.run_msg(&format!(
            "{} {} in {}",
            c.verb(),
            output::count(removed, "stale litehtml script cache"),
            output::path(root)
        ));
    }
    Ok(())
}

/// The stores under the project state root, removed by fixed name, so only
/// under a real root: through a linked `.brokkr` they would be another tree's
/// directories. A link at a store itself is removed as the link.
///
/// A configured scratch path or a bound input can overlap these names, so
/// each removal also needs the reservation gate.
fn clean_project_state(
    console: &ConsoleSession,
    project: &Project,
    state: &layout::ProjectState,
    c: &Cleaner,
) -> Result<(), DevError> {
    let state_is_real = match state.existing_store_dir(state.root()) {
        // Absent: every removal below is a no-op, and serve still reconciles.
        Ok(_) => true,
        Err(e) => {
            console.warn(&format!("leaving project state alone: {e}"));
            false
        }
    };
    if state_is_real {
        c.absorb(console, clean_sidecar_fifos(console, state, c))?;
        let hung = state.test_hung_dir();
        if c.dir(console, &hung)? {
            console.run_msg(&format!(
                "{} test-hung snapshots {}",
                c.verb(),
                output::path(&hung)
            ));
        }
        c.absorb(console, clean_snapshots(console, project, state, c))?;
        let visual = match project {
            Project::Litehtml => Some(layout::VisualProject::Litehtml),
            Project::Sluggrs => Some(layout::VisualProject::Sluggrs),
            _ => None,
        };
        if let Some(visual) = visual {
            let runs = state.visual_runs(visual);
            if c.dir(console, &runs)? {
                console.run_msg(&format!(
                    "{} visual run artifacts {}",
                    c.verb(),
                    output::path(&runs)
                ));
            }
        }
    }
    if *project == Project::Litehtml {
        c.absorb(
            console,
            clean_litehtml(console, state_is_real.then_some(state), c),
        )?;
    }
    Ok(())
}

pub(crate) fn cmd_clean(
    console: &ConsoleSession,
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
    // config rules. Leave that part of the inventory to a real clean. A
    // tree whose metadata Cargo cannot read loses only the steps under the
    // target root; the rest of the clean is independent of it.
    let paths = bootstrap_config(dev_config, project_root)?;
    let project_root = project_root.as_path();
    let c = Cleaner::new(dry_run, inputs::Inputs::of(console, &paths, project_root));
    let target_dir =
        if dry_run {
            None
        } else {
            c.absorb(console, bootstrap(console, build_root).map_err(|e| match e {
            DevError::Interrupted => e,
            e => DevError::Config(format!(
                "cannot resolve Cargo's target directory, so the verify output and isolated \
                 targets were not checked: {e}"
            )),
        }))?
        .map(|ctx| ctx.target_dir)
        };
    let state = layout::ProjectState::new(project_root);

    // Dispatch runs real-clean lease reclamation as part of maintenance.
    if dry_run {
        // Even a no-op through the reservation gate reclaims free leases.
        // Its overlap and backup checks share the mutation path, so the
        // preview can only give unguarded filesystem observations here.
        console.dry_run_msg(
            "listing cleanup candidates (launch leases and removal guards are checked during removal)",
        );
        console
            .dry_run_msg("Cargo target directories and sidecar FIFOs are checked during removal");
        crate::maintenance::preview(console, project_root);
    }
    if let Some(target_dir) = target_dir.as_deref() {
        c.stop()?;
        // Keep reclaiming the retired verify harness's output at its exact
        // path under Cargo's resolved target. The host `target` key gives
        // no evidence of that location.
        if *project == Project::Pbfhogg {
            let verify_dir = layout::PbfhoggLayout::verify_output(target_dir);
            if c.guarded_dir(console, &verify_dir)? {
                console.run_msg(&format!(
                    "{} verify output {}",
                    c.verb(),
                    output::path(&verify_dir)
                ));
            }
        }
        c.stop()?;
        clean_isolated_targets(console, target_dir, &c);
    }

    c.stop()?;
    c.absorb(console, clean_scratch(console, project, &paths, &c))?;
    c.absorb(console, clean_project_state(console, project, &state, &c))?;

    let worktree_inventory = if worktrees || !dry_run {
        worktree::list_for_clean(console, worktree_root, &mut c.scans.borrow_mut())
    } else {
        Ok((Vec::new(), Vec::new()))
    };
    let scans = c.scans.borrow();
    if dry_run {
        scans.report("cleanup scan", |message| console.dry_run_msg(message));
    } else {
        scans.report("cleanup scan", |message| console.warn(message));
    }
    let (slots, legacy) = c.absorb(console, worktree_inventory)?.unwrap_or_default();
    let found = slots.len() + legacy.len();
    if !cargo_swept
        && !maintenance_reported
        && !worktrees
        && !dry_run
        && c.hits.get() == 0
        && !scans.incomplete()
        && c.failures.get() == 0
        && !c.partial.get()
    {
        console.run_msg("nothing to clean");
    }
    drop(scans);

    if worktrees {
        purge_worktrees(console, &c, hold, worktree_root, &slots, &legacy)?;
    } else if found > 0 {
        console.run_msg(&format!(
            "{} persistent; run `brokkr clean --worktrees` to remove",
            output::count(found, "worktree"),
        ));
    }

    c.stop()?;
    // Each failure was printed where it happened; this is the summary.
    match c.failures.get() {
        0 => Ok(()),
        n => Err(DevError::Refused(format!(
            "clean finished with {}",
            output::count(n, "failure")
        ))),
    }
}

/// Deep clean: `--worktrees` reclaims the expensive *persistent* state.
/// Legacy sibling worktrees (from before the `~/.brokkr/worktrees`
/// container) count and go too, or the move would orphan them.
fn purge_worktrees(
    console: &ConsoleSession,
    c: &Cleaner,
    hold: Option<&crate::lockfile::LockGuard>,
    worktree_root: &Path,
    slots: &[std::path::PathBuf],
    legacy: &[std::path::PathBuf],
) -> Result<(), DevError> {
    let found = slots.len() + legacy.len();
    if c.dry_run {
        console.run_msg(&format!(
            "would remove {} of {}",
            output::count(found, "worktree"),
            output::path(worktree_root)
        ));
        return Ok(());
    }
    let hold = hold.ok_or_else(|| {
        DevError::Internal("clean --worktrees reached removal without the hold".into())
    })?;
    let mut removed = 0usize;
    c.absorb(
        console,
        worktree::purge_all(console, hold, worktree_root, slots, legacy, &mut removed),
    )?;
    // Report found as well as removed. A bare "removed 0" reads as "nothing
    // to do", which is indistinguishable from "looked in the wrong place" -
    // and these worktrees carry an isolated target dir each, so a cleanup
    // that silently reclaims nothing is how the cargo volume fills up. A
    // worktree's target dir goes with it.
    let of = output::path(worktree_root);
    if removed == found {
        console.run_msg(&format!(
            "removed {} of {of}",
            output::count(removed, "worktree")
        ));
    } else {
        console.run_msg(&format!(
            "removed {removed} of {} found for {of}",
            output::count(found, "worktree")
        ));
    }
    Ok(())
}

/// What `brokkr clean --cargo` hands to `cargo clean -p`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CargoCleanScope {
    /// No package named: every first-party workspace member, read from
    /// `cargo metadata` under the same environment the clean runs in.
    /// Defaulting to the `brokkr.toml` project name missed every other
    /// member of a multi-package workspace.
    Workspace,
    /// `--cargo PKG`: just that package spec.
    Package(String),
}

impl CargoCleanScope {
    pub(crate) fn from_flag(pkg: Option<String>) -> Self {
        pkg.map_or(Self::Workspace, Self::Package)
    }

    /// The preview line: a preview never runs Cargo, so the workspace scope
    /// is described rather than listed.
    pub(crate) fn preview(&self) -> String {
        match self {
            Self::Workspace => "would run cargo clean -p for every workspace member".to_owned(),
            Self::Package(pkg) => format!("would run cargo clean -p {pkg}"),
        }
    }
}

/// The `-p` selectors for every workspace member. Full package ID specs,
/// not names, so a dependency sharing a member's name is not selected.
/// Cargo before 1.77 reported opaque IDs (`name version (source)`), which
/// are not specs; those are refused rather than downgraded to bare names.
fn member_specs(members: &[String]) -> Result<Vec<&str>, DevError> {
    members
        .iter()
        .map(|id| {
            if id.contains(' ') {
                Err(DevError::ContractViolation(format!(
                    "cargo metadata reported a pre-1.77 package ID `{id}`; \
                     clean --cargo needs Cargo 1.77 or newer to select workspace members"
                )))
            } else if !id.contains('#') {
                Err(DevError::ContractViolation(format!(
                    "cargo metadata reported a workspace member ID `{id}` that is not a qualified package spec"
                )))
            } else {
                Ok(id.as_str())
            }
        })
        .collect()
}

/// `brokkr clean --cargo [PKG]`: wipe the selected packages' build
/// artifacts while keeping dependency artifacts cached - the fix for stale
/// incremental-build state (e.g. phantom undefined-symbol linker errors).
/// Cargo cleans one profile per invocation, the selected one (`build.profile`
/// or `dev`), and removes by package and target name, so a dependency that
/// shares a member's name loses its artifacts too.
pub(crate) fn cargo_clean_package(
    console: &ConsoleSession,
    build_root: &Path,
    scope: &CargoCleanScope,
) -> Result<(), DevError> {
    use crate::process::spawn::{ChildPolicy, FullEnv};

    let mut command = ChildPolicy::cargo(None).command(
        console,
        "cargo",
        &["clean", "--color", "never"],
        Some(build_root),
        &[],
        crate::shutdown::ChildIsolation::Inherit,
    )?;
    let query = crate::cargo::metadata::Query::workspace().cargo_args();
    let metadata = crate::disk_gate::cargo_metadata_for_env(
        console,
        &query.iter().map(String::as_str).collect::<Vec<_>>(),
        build_root,
        &FullEnv::from_snapshot_command(&command),
    )?;
    let member_ids: Vec<String> = metadata
        .workspace_members
        .iter()
        .map(ToString::to_string)
        .collect();
    let shown = match scope {
        CargoCleanScope::Package(pkg) => {
            command.arg("-p").arg(pkg);
            pkg.clone()
        }
        CargoCleanScope::Workspace => {
            let specs = member_specs(&member_ids)?;
            if specs.is_empty() {
                // Zero selectors would make Cargo remove the whole target.
                console.run_msg("cargo clean skipped: the workspace has no members");
                return Ok(());
            }
            for spec in specs {
                command.arg("-p").arg(spec);
            }
            let mut names: Vec<&str> = metadata
                .workspace_members
                .iter()
                .filter_map(|id| metadata.name(id))
                .collect();
            names.sort_unstable();
            names.join(" ")
        }
    };
    let target = Path::new(&metadata.target_directory);
    let mut destinations = vec![target];
    command.env("CARGO_TARGET_DIR", target);
    if let Some(build) = metadata.build_directory.as_deref().map(Path::new) {
        if !build.is_absolute() {
            return Err(DevError::ContractViolation(
                "cargo metadata did not report an absolute build directory".to_owned(),
            ));
        }
        command.env("CARGO_BUILD_BUILD_DIR", build);
        if build != target {
            destinations.push(build);
        }
    }
    let claim = crate::reservations::Mutation::claim(console, &destinations, &[])?;
    console.run_msg(&format!("cargo clean -p {shown}"));
    let captured = output::child::capture_reserved_cargo_clean(console, command, &claim)?;
    captured.check_success("cargo clean")?;
    let stderr = String::from_utf8_lossy(&captured.stderr);
    if let Some(summary) = cargo_clean_summary(&stderr) {
        console.run_msg(summary);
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
    console: &ConsoleSession,
    project: &Project,
    paths: &config::ResolvedPaths,
    c: &Cleaner,
) -> Result<(), DevError> {
    if *project == Project::Nidhogg {
        // A retired ingest run could leave a full store at any of these
        // three constructed names. Keep the overlap gate for this cleanup.
        // The similarly named project-root tmp directories belong to nidhogg.
        for ingest_output in layout::NidhoggLayout::new(paths).ingest_outputs() {
            if c.dir(console, &ingest_output)? {
                console.run_msg(&format!(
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
            removed += usize::from(c.file(console, &file)?);
        }
        if removed > 0 {
            console.run_msg(&format!(
                "{} {} in {}",
                c.verb(),
                output::count(removed, "pbfhogg scratch output"),
                output::path(pbfhogg.scratch())
            ));
        }
        // Few, and not all under scratch: each is named.
        for dir in pbfhogg.scratch_dirs() {
            if c.guarded_dir(console, &dir)? {
                console.run_msg(&format!("{} {}", c.past(), output::path(&dir)));
            }
        }
        // Run directories the retired `brokkr library` left.
        clean_library_runs(console, paths, c)?;
    }
    Ok(())
}

/// The isolated rustflags, unification, member-check and fixture-lint caches
/// under Cargo's resolved target root: only the leaves brokkr's ownership
/// marker proves it allocated (`crate::isolated_target`). A real clean only;
/// the preview never resolves the target root.
fn clean_isolated_targets(console: &ConsoleSession, target_dir: &Path, c: &Cleaner) {
    let swept = crate::isolated_target::sweep(console, target_dir);
    if let Some(reason) = swept.blocked {
        console.warn(&reason);
        c.partial.set(true);
    }
    if swept.removed > 0 {
        c.hits.set(c.hits.get() + swept.removed);
        console.run_msg(&format!(
            "{} {} in {}",
            c.verb(),
            output::count(swept.removed, "isolated target dir"),
            output::path(&target_dir.join(crate::isolated_target::CONTAINER))
        ));
    }
    if let Some((first, why)) = swept.kept.first() {
        console.warn(&format!(
            "kept {} in {} that brokkr cannot prove it allocated; first: {} ({why})",
            output::count(swept.kept.len(), "entry"),
            crate::isolated_target::CONTAINER,
            output::path(first)
        ));
    }
    // A sweep failure is a listing or a removal that went wrong: either way
    // reclamation the clean was asked for did not happen.
    for failure in swept.failures {
        c.fail(console, &failure);
    }
    report_legacy_isolated_targets(console, target_dir, &mut c.scans.borrow_mut());
}

/// Name the flat caches an older brokkr left at the target root. A name
/// there proves no ownership (a custom profile or target can produce any of
/// them), so they are reported, never removed.
fn report_legacy_isolated_targets(
    console: &ConsoleSession,
    target_dir: &Path,
    scan: &mut ScanErrors,
) {
    let Some(entries) = scan.read_dir(target_dir, target_dir) else {
        return;
    };
    let legacy: Vec<_> = scan
        .matching_dirs(target_dir, entries, |_| true)
        .into_iter()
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
        console.warn(&format!(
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
    console: &ConsoleSession,
    project: &Project,
    state: &layout::ProjectState,
    c: &Cleaner,
) -> Result<(), DevError> {
    // A script may still be running a snapshot `brokkr build` handed it.
    let artifacts = state.artifacts_dir();
    if c.dir(console, &artifacts)? {
        console.run_msg(&format!(
            "{} build artifact snapshots {}",
            c.verb(),
            output::path(&artifacts)
        ));
    }
    // A served program runs from its generation's own links, so the store
    // above goes while it serves; only an ended generation's directory (its
    // log, and the links of one whose supervisor was killed) goes here.
    let mut ended = 0usize;
    let serve = state.serve_dir();
    // Listing the ended generations retires their registry entries.
    c.stop()?;
    for dir in crate::serve::ended_generations(console, &serve, c.dry_run) {
        ended += usize::from(c.dir(console, &dir)?);
    }
    if ended > 0 {
        console.run_msg(&format!(
            "{} {} in {}",
            c.verb(),
            output::count(ended, "ended serve generation"),
            output::path(&serve)
        ));
    }
    // The exact state path lets clean reclaim the retired verify cache.
    let reference = state.verify_reference_dir();
    if *project == Project::Pbfhogg && c.guarded_dir(console, &reference)? {
        console.run_msg(&format!(
            "{} verify reference cache {}",
            c.verb(),
            output::path(&reference)
        ));
    }
    Ok(())
}

/// Remove abandoned marker FIFOs left in the state root. Measured calls now
/// keep their FIFOs in the directory reclaimed by their iteration lease.
fn clean_sidecar_fifos(
    console: &ConsoleSession,
    state: &layout::ProjectState,
    c: &Cleaner,
) -> Result<(), DevError> {
    use crate::sidecar::namespace;
    // Probing a FIFO opens a writer briefly. Defer that to a real clean.
    if c.dry_run {
        return Ok(());
    }
    let root = state.root();
    match std::fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            console.warn(&format!(
                "sidecar FIFO scan incomplete: cannot inspect {}: {error}",
                output::path(root)
            ));
            c.partial.set(true);
            return Ok(());
        }
    }
    let scan = namespace::abandoned(root);
    if let Some(error) = scan.first_error {
        console.warn(&format!(
            "sidecar FIFO scan incomplete ({}): {error}",
            output::count(scan.failures, "error")
        ));
        c.partial.set(true);
    }
    let mut removed = 0usize;
    for fifo in scan.paths {
        removed += usize::from(c.file(console, &fifo)?);
    }
    if removed > 0 {
        console.run_msg(&format!(
            "{} {} in {}",
            c.verb(),
            output::count(removed, "sidecar FIFO"),
            output::path(root)
        ));
    }
    Ok(())
}

/// Remove the run directories the retired `brokkr library` left, each
/// through the reservation gate, so a run an orphan still holds keeps only
/// itself. Only names the retired writer constructed are taken, under a real
/// `library` directory, never one a link redirects. A scenario directory goes
/// only once this pass emptied it: an empty directory of the right name that
/// held no run here is not evidence the library made it.
fn clean_library_runs(
    console: &ConsoleSession,
    paths: &config::ResolvedPaths,
    c: &Cleaner,
) -> Result<(), DevError> {
    let layout = layout::PbfhoggLayout::new(paths);
    let root = layout::PbfhoggLayout::library_runs(layout.scratch());
    match std::fs::symlink_metadata(&root) {
        Ok(meta) if meta.is_dir() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Ok(_) => {
            console.warn(&format!(
                "left {} alone: the retired library root is not a real directory",
                output::path(&root)
            ));
            return Ok(());
        }
        Err(e) => return Err(clean_io_error("cannot inspect", &root, &e)),
    }
    let mut removed = 0usize;
    let mut scan = c.scans.borrow_mut();
    for scenario in layout.library_scenarios(&mut scan) {
        let mut emptied = false;
        for run in layout::PbfhoggLayout::library_dirs(&scenario, &mut scan) {
            let gone = c.guarded_dir(console, &run)?;
            emptied |= gone;
            removed += usize::from(gone);
        }
        if !c.dry_run
            && emptied
            && let Some(mut entries) = scan.read_dir(&scenario, &scenario)
        {
            match entries.next() {
                // Not recursive: an entry that appeared since keeps it.
                None => {
                    c.dir_by(console, &scenario, |p| {
                        crate::reservations::remove_dir(console, p)
                    })?;
                }
                Some(Err(e)) => scan.entry(&scenario, e),
                Some(Ok(_)) => {}
            }
        }
    }
    if removed > 0 {
        console.run_msg(&format!(
            "{} {} in {}",
            c.verb(),
            output::count(removed, "library run directory"),
            output::path(&root)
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
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("clean", "lockless_preview");
        std::fs::write(root.join("brokkr.toml"), "project = \"preview\"\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[invalid toml\n").unwrap();
        let detected =
            crate::project::Detection::load(console, root.clone(), root.clone()).unwrap();
        let state = layout::ProjectState::new(&root);
        let candidate = state.test_hung_dir().join("snapshot");
        std::fs::create_dir_all(state.test_hung_dir()).unwrap();
        std::fs::write(&candidate, b"snapshot").unwrap();

        cmd_clean(
            console,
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
        assert!(!state.root().join(".sidecar.lock").exists());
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
    fn member_specs_pass_qualified_ids_and_refuse_legacy_or_bare_ones() {
        let qualified = vec![
            "path+file:///w#brokkr@0.1.0".to_owned(),
            "path+file:///w/crates/lock#brokkr-lock@0.1.0".to_owned(),
        ];
        assert_eq!(
            super::member_specs(&qualified).expect("qualified"),
            [
                "path+file:///w#brokkr@0.1.0",
                "path+file:///w/crates/lock#brokkr-lock@0.1.0"
            ]
        );
        let legacy = vec!["brokkr 0.1.0 (path+file:///w)".to_owned()];
        assert!(super::member_specs(&legacy).is_err());
        let bare = vec!["brokkr".to_owned()];
        assert!(super::member_specs(&bare).is_err());
    }

    #[test]
    fn cargo_scope_defaults_to_the_workspace_and_previews_without_cargo() {
        use super::CargoCleanScope;
        assert_eq!(CargoCleanScope::from_flag(None), CargoCleanScope::Workspace);
        assert_eq!(
            CargoCleanScope::Package("x".to_owned()).preview(),
            "would run cargo clean -p x"
        );
        assert!(
            CargoCleanScope::Workspace
                .preview()
                .contains("every workspace member")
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
