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
    /// What the fresh-hold maintenance pass reported and failed to remove.
    pub(crate) maintenance: crate::maintenance::Outcome,
    pub(crate) worktrees: bool,
    pub(crate) all_projects: bool,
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

    /// Print a failure where it happened and count it.
    fn fail(&self, console: &ConsoleSession, error: &dyn std::fmt::Display) {
        console.warn(&format!("clean failed: {error}"));
        self.failures.set(self.failures.get() + 1);
    }

    /// Whether `path`, present, may go: an interrupt stops the clean, and a
    /// configured input keeps it, named.
    fn admitted(&self, console: &ConsoleSession, path: &Path) -> Result<bool, DevError> {
        crate::shutdown::check_stop()?;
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
        c.absorb(console, clean_generations(console, project, state, c))?;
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

/// Run the clean and end with what the whole command freed: maintenance and
/// the cargo sweep ran before this and are in the tally. A failed clean says
/// so too; an interrupted one stops without a summary.
pub(crate) fn cmd_clean(
    console: &ConsoleSession,
    dev_config: &config::DevConfig,
    project: &Project,
    project_root: &crate::project::ProjectRoot,
    build_root: &crate::project::BuildRoot,
    opts: CleanOpts<'_>,
) -> Result<(), DevError> {
    let result = clean_steps(console, dev_config, project, project_root, build_root, opts);
    if !opts.dry_run
        && !matches!(result, Err(DevError::Interrupted))
        && !crate::shutdown::should_unwind()
        && let Some(freed) = console.reclaimed().summary()
    {
        console.run_msg(&freed);
    }
    result
}

/// Preview avoids Cargo's launcher, which can install a pinned toolchain.
fn clean_target_dir(
    console: &ConsoleSession,
    build_root: &crate::project::BuildRoot,
    c: &Cleaner,
) -> Result<Option<std::path::PathBuf>, DevError> {
    if c.dry_run {
        #[cfg(test)]
        if let Some(target) = crate::test_scratch::cargo_fixture_target(build_root.as_path()) {
            return Ok(Some(target));
        }
        let target = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
            .into_iter()
            .filter_map(crate::startup::var_os)
            .find(|dir| !dir.is_empty())
            .map(|dir| build_root.as_path().join(dir))
            .unwrap_or_else(|| {
                console.dry_run_msg(
                    "assuming target/ under the build root. Set CARGO_TARGET_DIR to \
                         preview a workspace or configured target elsewhere",
                );
                build_root.as_path().join("target")
            });
        Ok(Some(target))
    } else {
        c.absorb(
            console,
            bootstrap(console, build_root).map(|ctx| ctx.target_dir).map_err(|e| match e {
                DevError::Interrupted => e,
                e => DevError::Config(format!(
                    "cannot resolve Cargo's target directory, so the verify output and isolated \
                     targets were not checked: {e}"
                )),
            }),
        )
    }
}

fn clean_steps(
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
        maintenance,
        all_projects,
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
    let paths = bootstrap_config(dev_config, project_root)?;
    let project_root = project_root.as_path();
    let c = Cleaner::new(dry_run, inputs::Inputs::of(console, &paths, project_root));
    c.failures.set(maintenance.failures);
    let target_dir = clean_target_dir(console, build_root, &c)?;
    let state = layout::ProjectState::new(project_root);

    // Dispatch runs real-clean lease reclamation as part of maintenance.
    if dry_run {
        // Even a no-op through the reservation gate reclaims free leases.
        // Its overlap and backup checks share the mutation path, so the
        // preview can only give unguarded filesystem observations here.
        console.dry_run_msg(
            "listing cleanup candidates (launch leases and removal guards are checked during removal)",
        );
        console.dry_run_msg("Cargo target resolution and sidecar FIFOs are checked during removal");
        crate::maintenance::preview(console, project_root);
    }
    if let Some(target_dir) = target_dir.as_deref() {
        crate::build_store::check_target(target_dir)?;
        crate::shutdown::check_stop()?;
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
        crate::shutdown::check_stop()?;
        c.absorb(
            console,
            clean_targets(console, hold, target_dir, worktree_root, all_projects, &c),
        )?;
    }

    crate::shutdown::check_stop()?;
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
        && !maintenance.reported
        && !worktrees
        && !dry_run
        && c.hits.get() == 0
        // Reconciling serves and claiming a removal can reclaim other
        // projects' leftovers, which are no hit of this clean.
        && !console.reclaimed().removed_anything()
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

    crate::shutdown::check_stop()?;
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
    console.reclaimed().measure_children();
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
            Self::Workspace => "would run cargo clean -p for every workspace member, \
                 per current Cargo profile and configured sweep target"
                .to_owned(),
            Self::Package(pkg) => format!(
                "would run cargo clean -p {pkg}, per current Cargo profile and configured sweep target"
            ),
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

/// Profiles whose layout `dev` or `release` already reaches (`test` and the
/// internal `debug` share `debug/`, `bench` shares `release/`; the pinned
/// Cargo refuses a custom `dir-name`), or which Cargo refuses as a selector
/// (`doc`). A discovered table with one of these names is an override, not a
/// new layout.
const BUILTIN_PROFILES: [&str; 6] = ["dev", "release", "test", "bench", "debug", "doc"];

/// One `cargo clean -p` invocation: a profile and an optional explicit
/// target. `profile: None` passes no profile flag, so Cargo's own selection
/// (`build.profile` from config or `CARGO_BUILD_PROFILE`, else `dev`) is kept;
/// `target: None` passes no `--target`, so Cargo's default selection
/// (`build.target`, else the native layout) is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CleanPass {
    profile: Option<String>,
    target: Option<String>,
}

impl CleanPass {
    /// Joined `--flag=value` forms: Cargo accepts a profile name starting
    /// with `-`, which as a separate token would parse as an option.
    fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(profile) = &self.profile {
            args.push(format!("--profile={profile}"));
        }
        if let Some(target) = &self.target {
            args.push(format!("--target={target}"));
        }
        args
    }

    fn describe(&self) -> String {
        format!(
            "profile {}, target {}",
            self.profile.as_deref().unwrap_or("selected"),
            self.target.as_deref().unwrap_or("default")
        )
    }
}

/// The profile names a `[profile]` table declares beyond the built-ins.
/// Cargo merges and validates them; brokkr only nominates candidates.
fn declared_profiles(doc: &toml::Table) -> impl Iterator<Item = &str> {
    doc.get("profile")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|profiles| profiles.keys())
        .map(String::as_str)
        .filter(|name| !BUILTIN_PROFILES.contains(name))
}

/// Every pass the sweep runs: each profile (Cargo's selection, `dev`,
/// `release`, then the discovered custom ones) once with Cargo's default
/// target selection and once per explicit sweep target. One target per
/// invocation, because Cargo probes every requested target and opens every
/// layout before removing anything, so one bad triple would stop the rest.
fn clean_passes(custom: &[String], targets: &[String]) -> Vec<CleanPass> {
    let profiles = [None, Some("dev".to_owned()), Some("release".to_owned())]
        .into_iter()
        .chain(custom.iter().cloned().map(Some));
    let mut passes = Vec::new();
    for profile in profiles {
        for target in std::iter::once(None).chain(targets.iter().cloned().map(Some)) {
            passes.push(CleanPass {
                profile: profile.clone(),
                target,
            });
        }
    }
    passes
}

/// The custom profiles and explicit sweep targets the passes cover, sorted
/// and deduplicated. A read or resolution failure goes to `fail` and drops
/// only what it would have nominated; only an interrupt is returned.
fn discover_layouts(
    console: &ConsoleSession,
    dev_config: &config::DevConfig,
    build_root: &Path,
    env: &crate::process::spawn::FullEnv,
    workspace_root: &Path,
    fail: &mut dyn FnMut(&str, &dyn std::fmt::Display),
) -> Result<(Vec<String>, Vec<String>), DevError> {
    let effective = crate::rustflags::EffectiveEnv::full(env);
    let mut custom = std::collections::BTreeSet::new();
    let manifest_path = workspace_root.join("Cargo.toml");
    match std::fs::read_to_string(&manifest_path)
        .map_err(|e| e.to_string())
        .and_then(|text| toml::from_str::<toml::Table>(&text).map_err(|e| e.to_string()))
    {
        Ok(manifest) => custom.extend(declared_profiles(&manifest).map(str::to_owned)),
        Err(error) => fail(
            &format!("reading profiles from {}", output::path(&manifest_path)),
            &error,
        ),
    }
    match crate::rustflags::read_config_files_under(build_root, effective) {
        Ok(files) => {
            for (_, doc) in &files {
                custom.extend(declared_profiles(doc).map(str::to_owned));
            }
        }
        Err(error) => fail("reading the cargo config chain", &error),
    }
    // A template resolves under the sweep's own env, as planning does, not
    // the clean child's: a sweep `RUSTC` or wrapper decides the triple.
    let mut targets = std::collections::BTreeSet::new();
    for (spec, sweep_env) in sweep_targets(dev_config, fail) {
        let spelling = spec.configured();
        match crate::check_cmd::resolve_declared_target(console, build_root, &spec, &sweep_env) {
            Ok(triple) => {
                targets.insert(triple);
            }
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            Err(error) => fail(&format!("resolving sweep target {spelling}"), &error),
        }
    }
    Ok((custom.into_iter().collect(), targets.into_iter().collect()))
}

/// Every declared sweep target with the env planning resolves it under: each
/// `[[check]]` entry bare and through every `[test.profiles]` profile that
/// selects it (a profile's env can carry the `RUSTC` that decides a
/// `{host_arch}` template), and each `[[lint_sweep]]`. Deduplicated.
fn sweep_targets(
    dev_config: &config::DevConfig,
    fail: &mut dyn FnMut(&str, &dyn std::fmt::Display),
) -> Vec<(
    crate::target_platform::TargetSpec,
    std::collections::BTreeMap<String, String>,
)> {
    let mut decls = Vec::new();
    let entries = dev_config.check.iter().cloned().chain(
        dev_config
            .lint_sweeps
            .iter()
            .map(config::LintSweep::as_check_entry),
    );
    for entry in entries {
        match crate::profile::sweep_from_check_entry(&entry) {
            Ok(decl) => decls.push(decl),
            Err(error) => fail(&format!("planning sweep {}", entry.name), &error),
        }
    }
    if let Some(test) = &dev_config.test {
        match crate::profile::resolve_profiles_for_validation(test, &dev_config.check) {
            Ok(profiles) => decls.extend(profiles.into_values().flatten()),
            Err(error) => fail("resolving test profiles", &error),
        }
    }
    let mut out = Vec::new();
    for decl in decls {
        if let Some(spec) = decl.target_spec {
            let pair = (spec, decl.env);
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out
}

/// `brokkr clean --cargo [PKG]`: wipe the selected packages' build
/// artifacts while keeping dependency artifacts cached - the fix for stale
/// incremental-build state (e.g. phantom undefined-symbol linker errors).
///
/// Cargo cleans one profile layout per invocation, so this runs one per
/// profile Cargo defines here and per target: the selected profile, `dev`,
/// `release`, and each custom `[profile]` table of the workspace manifest or
/// the Cargo config chain; Cargo's default target selection and each
/// `target` a `[[check]]` or `[[lint_sweep]]` names. A layout none of these
/// selectors names stays: a profile removed since the build, one defined only
/// through `CARGO_PROFILE_*` variables and not selected (their names cannot
/// be recovered from the normalised keys), a triple neither a sweep nor
/// `build.target` names, and the native layout while `build.target` selects
/// another. Cargo removes by package and target name,
/// so a dependency that shares a member's name loses its artifacts too.
///
/// Every pass runs under one claim of both roots. A failed pass is reported
/// and the rest still run; any failure, including a discovery failure,
/// is returned at the end. A custom profile Cargo cannot resolve in this
/// workspace fails its pass too: telling that apart from a failed removal
/// would mean parsing Cargo's diagnostics.
pub(crate) fn cargo_clean_package(
    console: &ConsoleSession,
    dev_config: &config::DevConfig,
    build_root: &Path,
    scope: &CargoCleanScope,
) -> Result<(), DevError> {
    use crate::process::spawn::{ChildPolicy, FullEnv};

    let base = || {
        ChildPolicy::cargo(None).command(
            console,
            "cargo",
            &["clean", "--color", "never"],
            Some(build_root),
            &[],
            crate::shutdown::ChildIsolation::Inherit,
        )
    };
    let env = FullEnv::from_snapshot_command(&*base()?);
    let query = crate::cargo::metadata::Query::workspace().cargo_args();
    let metadata = crate::disk_gate::cargo_metadata_for_env(
        console,
        &query.iter().map(String::as_str).collect::<Vec<_>>(),
        build_root,
        &env,
    )?;
    let member_ids: Vec<String> = metadata
        .workspace_members
        .iter()
        .map(ToString::to_string)
        .collect();
    let (selectors, shown): (Vec<&str>, String) = match scope {
        CargoCleanScope::Package(pkg) => (vec![pkg.as_str()], pkg.clone()),
        CargoCleanScope::Workspace => {
            let specs = member_specs(&member_ids)?;
            if specs.is_empty() {
                // Zero selectors would make Cargo remove the whole target.
                console.run_msg("cargo clean skipped: the workspace has no members");
                return Ok(());
            }
            let mut names: Vec<&str> = metadata
                .workspace_members
                .iter()
                .filter_map(|id| metadata.name(id))
                .collect();
            names.sort_unstable();
            (specs, names.join(" "))
        }
    };
    let target = Path::new(&metadata.target_directory);
    let build = metadata.build_directory.as_deref().map(Path::new);
    crate::build_store::check_target(target)?;
    if let Some(build) = build {
        crate::build_store::check_path(build)?;
    }
    let destinations = clean_destinations(target, build)?;

    let mut failures = 0_usize;
    let mut fail = |what: &str, error: &dyn std::fmt::Display| {
        console.warn(&format!("cargo clean: {what}: {error}"));
        failures += 1;
    };
    let (custom, targets) = discover_layouts(
        console,
        dev_config,
        build_root,
        &env,
        Path::new(&metadata.workspace_root),
        &mut fail,
    )?;

    let discarded = discard_builds(console, target, scope, &member_ids);
    if let Err(error) = discarded {
        if matches!(error, DevError::Interrupted) {
            return Err(error);
        }
        fail("the build store", &error);
    }
    let claim = crate::reservations::Mutation::claim(console, &destinations, &[])?;
    console.run_msg(&format!("cargo clean -p {shown}"));
    let passes = clean_passes(&custom, &targets);
    for pass in &passes {
        let mut command = base()?;
        for selector in &selectors {
            command.arg("-p").arg(selector);
        }
        command.args(pass.args());
        command.env("CARGO_TARGET_DIR", target);
        if let Some(build) = build {
            command.env("CARGO_BUILD_BUILD_DIR", build);
        }
        let size = match run_pass(console, command, &claim, pass) {
            Ok(size) => size,
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            Err(error) => {
                fail(&pass.describe(), &error);
                None
            }
        };
        console.reclaimed().cargo_pass(size);
    }
    if failures > 0 {
        return Err(DevError::Build(format!(
            "cargo clean: {failures} step(s) failed out of {} passes and their discovery; \
             the rest ran",
            passes.len()
        )));
    }
    Ok(())
}

/// The roots every pass removes from.
fn clean_destinations<'a>(
    target: &'a Path,
    build: Option<&'a Path>,
) -> Result<Vec<&'a Path>, DevError> {
    match build {
        Some(build) if !build.is_absolute() => Err(DevError::ContractViolation(
            "cargo metadata did not report an absolute build directory".to_owned(),
        )),
        Some(build) if build != target => Ok(vec![target, build]),
        _ => Ok(vec![target]),
    }
}

/// Run one pass under the sweep's claim and print Cargo's removal summary.
/// Returns the size it reported, if that could be read.
fn run_pass(
    console: &ConsoleSession,
    command: crate::process::spawn::PreparedCommand,
    claim: &crate::reservations::Mutation,
    pass: &CleanPass,
) -> Result<Option<u64>, DevError> {
    let captured = output::child::capture_reserved_cargo_clean(console, command, claim)?;
    captured.check_success("cargo clean")?;
    let stderr = String::from_utf8_lossy(&captured.stderr);
    let Some(summary) = cargo_clean_summary(&stderr) else {
        return Ok(None);
    };
    console.run_msg(&format!("{}: {summary}", pass.describe()));
    Ok(cargo_clean_size(summary))
}

/// The bytes a [`cargo_clean_summary`] line reports, as rounded there. Cargo
/// leaves the size out exactly when it is zero.
fn cargo_clean_size(summary: &str) -> Option<u64> {
    let Some((_, size)) = summary.split_once(", ") else {
        return Some(0);
    };
    let size = size.strip_suffix(" total")?.trim();
    let unit_at = size.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (figure, unit) = size.split_at(unit_at);
    let scale = match unit.trim() {
        "B" => 0,
        "KiB" => 1,
        "MiB" => 2,
        "GiB" => 3,
        "TiB" => 4,
        _ => return None,
    };
    let bytes = figure.parse::<f64>().ok()? * 1024_f64.powi(scale);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // unsigned digits by construction, and the cast saturates
    Some(bytes as u64)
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
        let mut pbfhogg = layout::PbfhoggLayout::new(paths);
        let files = pbfhogg.scratch_files();
        let dirs = pbfhogg.scratch_dirs();
        for name in &pbfhogg.skipped {
            console.warn(&format!(
                "skipping pbfhogg output {name:?}: expected one filename"
            ));
        }
        let mut removed = 0usize;
        for file in files {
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
        for dir in dirs {
            if c.guarded_dir(console, &dir)? {
                console.run_msg(&format!("{} {}", c.past(), output::path(&dir)));
            }
        }
        // Run directories the retired `brokkr library` left.
        clean_library_runs(console, paths, c)?;
    }
    Ok(())
}

fn clean_isolated_targets(
    console: &ConsoleSession,
    target_dir: &Path,
    owner: Option<&Path>,
    c: &Cleaner,
) {
    let swept = crate::isolated_target::sweep(
        console,
        target_dir,
        crate::isolated_target::Scope {
            owner,
            preview: c.dry_run,
        },
    );
    for (path, size) in swept.preview {
        let size = size.map_or_else(|| "size unknown".to_owned(), output::format_bytes);
        console.dry_run_msg(&format!(
            "would remove isolated target {} ({size})",
            output::path(&path)
        ));
    }
    for (path, owner) in swept.other {
        console.run_msg(&format!(
            "keeping isolated target {} for checkout {}",
            output::path(&path),
            output::path(&owner)
        ));
    }
    for path in swept.unknown {
        console.warn(&format!(
            "keeping isolated target {} with unknown owner. Use `brokkr clean --all-projects` \
             to remove all marked caches",
            output::path(&path)
        ));
    }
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
    for (path, why) in swept.kept {
        console.warn(&format!(
            "keeping {} ({why}). Inspect it and remove it by hand if unused",
            output::path(&path)
        ));
    }
    // A sweep failure is a listing or a removal that went wrong: either way
    // reclamation the clean was asked for did not happen.
    for failure in swept.failures {
        c.fail(console, &failure);
    }
    report_legacy_isolated_targets(console, target_dir, &mut c.scans.borrow_mut());
}

/// Opening a store for recovery also collects expired builds of every checkout.
fn clean_targets(
    console: &ConsoleSession,
    hold: Option<&crate::lockfile::LockGuard>,
    target_dir: &Path,
    build_root: &Path,
    all_projects: bool,
    c: &Cleaner,
) -> Result<(), DevError> {
    let owner = (!all_projects)
        .then(|| build_root.canonicalize())
        .transpose()?;
    let _access = if let Some(hold) = hold {
        brokkr_build_store::reserve_existing(target_dir, &hold.lock_metadata()?)?
    } else {
        None
    };
    clean_isolated_targets(console, target_dir, owner.as_deref(), c);
    crate::shutdown::check_stop()?;
    if !brokkr_build_store::Store::has_records(target_dir)? {
        return Ok(());
    }
    let root = target_dir.join(brokkr_build_store::CONTAINER);
    if !all_projects {
        console.run_msg(&format!(
            "skipping shared collection in {}. Use `brokkr clean --all-projects` to collect it",
            output::path(&root)
        ));
        return Ok(());
    }
    let Some(hold) = hold else {
        console.dry_run_msg(&format!(
            "would collect unused builds in {}",
            output::path(&root)
        ));
        return Ok(());
    };
    let store = crate::build_store::open(hold, target_dir)?;
    let waiting = brokkr_build_store::trash_bytes(target_dir)?;
    let dead = store.collect()?;
    let bytes = waiting + dead.bytes;
    if dead.directories > 0 || waiting > 0 {
        c.hits.set(c.hits.get() + 1);
        console.reclaimed().removed(bytes);
        console.run_msg(&format!(
            "removing {} that no configured build needs from {}",
            output::format_bytes(bytes),
            output::path(store.root())
        ));
    }
    Ok(())
}

/// `clean --cargo`'s part in the build store: the units of the workspace's
/// members, or of the package named.
fn discard_builds(
    console: &ConsoleSession,
    target_dir: &Path,
    scope: &CargoCleanScope,
    members: &[String],
) -> Result<(), DevError> {
    let hold = crate::context::reenter_command_lock(console)?;
    let Some(store) = crate::build_store::for_discard(&hold, target_dir)? else {
        return Ok(());
    };
    let gone = store.discard(|id| match scope {
        CargoCleanScope::Workspace => members.iter().any(|member| member == id),
        CargoCleanScope::Package(package) => {
            package == id
                || (package_name(id) == package && members.iter().any(|member| member == id))
        }
    })?;
    if gone.directories > 0 {
        console.reclaimed().removed(gone.bytes);
        console.run_msg(&format!(
            "removing {} from {}",
            output::count(gone.directories, "unit"),
            output::path(store.root())
        ));
    }
    Ok(())
}

/// The package a full package ID names: `path+file:///w/low#0.1.0`, or
/// `...#low@0.1.0` where the directory has another name.
fn package_name(id: &str) -> &str {
    let (source, fragment) = id.split_once('#').unwrap_or((id, ""));
    match fragment.split_once('@') {
        Some((name, _)) => name,
        None => source.rsplit('/').next().unwrap_or(source),
    }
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
    for path in legacy {
        console.warn(&format!(
            "{} may be an older isolated cache. Delete it by hand if it belongs to brokkr",
            output::path(&path)
        ));
    }
}

/// Ended serve generations and the retired verify cache.
fn clean_generations(
    console: &ConsoleSession,
    project: &Project,
    state: &layout::ProjectState,
    c: &Cleaner,
) -> Result<(), DevError> {
    // Build snapshots aren't clean's to remove. Whoever was handed one may
    // still use it, and maintenance has just expired the rest
    // (`crate::snapshots`). Of the serves, only an ended generation's directory (its
    // log, and the links of one whose supervisor was killed) goes here.
    let mut ended = 0usize;
    let serve = state.serve_dir();
    // Listing the ended generations retires their registry entries.
    crate::shutdown::check_stop()?;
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
        let root = crate::test_scratch::cargo_fixture("lockless_preview");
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
                maintenance: crate::maintenance::Outcome::default(),
                worktrees: false,
                all_projects: false,
                dry_run: true,
            },
        )
        .unwrap();

        assert_eq!(std::fs::read(candidate).unwrap(), b"snapshot");
        assert!(!state.root().join(".sidecar.lock").exists());
    }

    /// Cargo cannot read this tree, so the clean fails and still counts what
    /// its other steps removed.
    #[test]
    fn a_failed_clean_counts_what_it_removed() {
        let _process = crate::test_scratch::process_global_lock();
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("clean", "counted");
        std::fs::write(root.join("brokkr.toml"), "project = \"counted\"\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[invalid toml\n").unwrap();
        let detected =
            crate::project::Detection::load(console, root.clone(), root.clone()).unwrap();
        let state = layout::ProjectState::new(&root);
        let kept = state.artifacts_dir().join("0".repeat(32)).join("tool");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "handed out").unwrap();
        std::fs::create_dir_all(state.test_hung_dir()).unwrap();
        let snapshot = std::fs::File::create(state.test_hung_dir().join("core")).unwrap();
        std::io::Write::write_all(&mut &snapshot, &vec![7; 3 << 20]).unwrap();
        snapshot.sync_all().unwrap();

        let result = cmd_clean(
            console,
            &detected.config,
            &detected.project,
            &detected.project_root,
            &detected.build_root,
            CleanOpts {
                hold: None,
                cargo_swept: false,
                maintenance: crate::maintenance::Outcome::default(),
                worktrees: false,
                all_projects: false,
                dry_run: false,
            },
        );

        assert!(matches!(result, Err(crate::error::DevError::Refused(_))));
        assert!(!state.test_hung_dir().exists());
        assert!(kept.exists());
        let summary = console.reclaimed().summary().unwrap();
        assert!(summary.starts_with("freed about 3."), "{summary}");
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
    fn cargos_reported_size_is_read_or_unknown_never_guessed() {
        for (summary, size) in [
            ("Removed 0 files", Some(0)),
            ("Removed 2 directories", Some(0)),
            ("Removed 1 file, 34B total", Some(34)),
            ("Removed 12 files, 2.0 MiB total", Some(2 << 20)),
            ("Removed 12 files, 1.5GiB total", Some(3 << 29)),
            ("Removed 12 files, 2.0 parsecs total", None),
            ("Removed 12 files, 2.0 total", None),
        ] {
            assert_eq!(super::cargo_clean_size(summary), size, "{summary}");
        }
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
    fn a_package_id_names_its_package() {
        for (id, name) in [
            ("path+file:///w/low#0.1.0", "low"),
            (
                "path+file:///w/crates/lock#brokkr-lock@0.1.0",
                "brokkr-lock",
            ),
            ("registry+https://github.com/x/index#serde@1.0.0", "serde"),
        ] {
            assert_eq!(super::package_name(id), name);
        }
    }

    #[test]
    fn cargo_scope_defaults_to_the_workspace_and_previews_without_cargo() {
        use super::CargoCleanScope;
        assert_eq!(CargoCleanScope::from_flag(None), CargoCleanScope::Workspace);
        assert_eq!(
            CargoCleanScope::Package("x".to_owned()).preview(),
            "would run cargo clean -p x, per current Cargo profile and configured sweep target"
        );
        assert!(
            CargoCleanScope::Workspace
                .preview()
                .contains("every workspace member")
        );
    }

    #[test]
    fn passes_cover_every_profile_per_target_one_target_each() {
        let manifest: toml::Table = toml::from_str(
            "[profile.release]\ndebug = true\n[profile.test]\nopt-level = 1\n\
             [profile.doc]\n[profile.fast]\ninherits = \"release\"\n",
        )
        .expect("manifest");
        let custom: Vec<String> = super::declared_profiles(&manifest)
            .map(str::to_owned)
            .collect();
        assert_eq!(custom, ["fast"]);
        let passes = super::clean_passes(&custom, &["aarch64-unknown-linux-gnu".to_owned()]);
        let shown: Vec<Vec<String>> = passes.iter().map(super::CleanPass::args).collect();
        let t = "--target=aarch64-unknown-linux-gnu";
        assert_eq!(
            shown,
            [
                vec![],
                vec![t],
                vec!["--profile=dev"],
                vec!["--profile=dev", t],
                vec!["--profile=release"],
                vec!["--profile=release", t],
                vec!["--profile=fast"],
                vec!["--profile=fast", t],
            ]
        );
        let dash = super::clean_passes(&["-odd".to_owned()], &[]);
        assert_eq!(dash[3].args(), ["--profile=-odd"]);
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
