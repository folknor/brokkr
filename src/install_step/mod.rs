//! `[[install]]` steps: what `brokkr install` does after every package's
//! `cargo install` succeeded. User-facing contract: `docs/commands/run.md`.
//!
//! A `run` step is a shell command. A `copy` step publishes a file or
//! directory from the project as an artifact brokkr owns exclusively: it
//! replaces the destination wholesale, so a file removed from the source is
//! gone from the install, and it does so only when the destination is absent
//! or holds exactly what this step last installed there. Ownership is content,
//! not identity - the registry ([`registry`]) records the fingerprint
//! ([`tree`]) of what was published, so a destination someone edited, or one
//! brokkr never installed, is refused rather than overwritten. Publication and
//! crash recovery live in [`transaction`].
//!
//! Every step is checked before the first `cargo install` (preflight), and
//! each copy step is checked again just before it runs, since an earlier step
//! may have changed the filesystem. A copy source an earlier `run` step may
//! generate is allowed to be missing at preflight.

use crate::output::ConsoleSession;
mod fs;
mod registry;
mod transaction;
mod tree;
#[cfg(test)]
pub(crate) const FORMATS: (u32, &[u8]) = (registry::VERSION, tree::FORMAT);
#[cfg(test)]
mod userns;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::config::{InstallAction, InstallStep};
use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::output;
use fs::Dir;
use registry::{DirId, Owner, Registry};
use tree::Observed;

/// Configured steps and stored receipts share the same name contract.
pub(crate) fn valid_step_name(name: &str) -> bool {
    !name.trim().is_empty()
}

/// The project side of an install: its steps and where they resolve.
pub struct Steps<'a> {
    pub steps: &'a [InstallStep],
    pub project: &'a str,
    /// Where `brokkr.toml` lives; `copy.from` resolves against it.
    pub project_root: &'a Path,
}

/// The steps, checked and ready to run after the packages install.
pub struct Plan<'a> {
    steps: &'a [InstallStep],
    project: &'a str,
    project_root: &'a Path,
    /// The working directory; `run` commands start here.
    build_root: &'a Path,
    home: Option<Home>,
}

/// The per-user side: `$HOME`, brokkr's state directory and the registry in
/// it. Absent when `$HOME` is unset, which only a copy step needs.
struct Home {
    home: PathBuf,
    state_dir: PathBuf,
    registry: Registry,
}

impl Home {
    fn from_env() -> Option<Self> {
        let home = crate::user_dirs::home()?;
        let state_dir = crate::user_dirs::brokkr_state_dir()?;
        // Anchored at the home as spelled, the spelling the registry path
        // is derived from.
        let registry = Registry::at(home.clone(), crate::user_dirs::install_registry()?);
        let home = std::fs::canonicalize(&home).unwrap_or(home);
        let state_dir = std::fs::canonicalize(&state_dir).unwrap_or(state_dir);
        Some(Self {
            home,
            state_dir,
            registry,
        })
    }
}

/// A copy destination resolved against the filesystem: the canonical parent
/// (so a symlinked `~/.claude` works) joined with the final name, which is
/// never followed. `dir` is that parent, opened, once it exists; every later
/// look at the destination goes through it. `base` is the nearest ancestor
/// that existed at resolution, opened, which the identity checks read before
/// any missing parent is created.
struct Resolved {
    path: PathBuf,
    key: String,
    parent: PathBuf,
    name: OsString,
    dir: Option<Dir>,
    base: Dir,
    /// `base`'s canonical path, and the components below it still missing,
    /// innermost first.
    base_path: PathBuf,
    missing: Vec<OsString>,
}

/// A copy source: the entry `name` of `dir`, a directory opened beneath the
/// project root. `dir` is `None` when a directory on the way is missing;
/// `path` is the canonical spelling, for overlap checks and messages.
struct SourceAt {
    dir: Option<Dir>,
    name: OsString,
    path: PathBuf,
}

/// Whether a copy step may write its destination, and how.
enum Admission {
    /// Nothing there; `prior` is a stale record's owner, restored on abort.
    Fresh { prior: Option<Owner> },
    /// This step's own unchanged install, to be replaced.
    Replace { prior: Owner },
    /// This step's own unchanged install, already equal to the source.
    Unchanged,
}

/// A copy step that passed every check.
struct Admitted {
    resolved: Resolved,
    source: SourceAt,
    admission: Admission,
}

fn refused(step: &str, msg: &str) -> DevError {
    DevError::Refused(format!("install step '{step}': {msg}"))
}

/// Recover interrupted installs and check every step, before any package is
/// installed. `steps` is `None` in a tree with no `brokkr.toml`, which still
/// recovers: the registry is per user, not per project.
pub(crate) fn preflight<'a>(
    console: &ConsoleSession,
    hold: &LockGuard,
    steps: Option<Steps<'a>>,
    build_root: &'a Path,
) -> Result<Plan<'a>, DevError> {
    preflight_with(console, hold, steps, build_root, Home::from_env())
}

fn preflight_with<'a>(
    console: &ConsoleSession,
    _hold: &LockGuard,
    steps: Option<Steps<'a>>,
    build_root: &'a Path,
    home: Option<Home>,
) -> Result<Plan<'a>, DevError> {
    let plan = match steps {
        Some(s) => Plan {
            steps: s.steps,
            project: s.project,
            project_root: s.project_root,
            build_root,
            home,
        },
        None => Plan {
            steps: &[],
            project: "",
            project_root: build_root,
            build_root,
            home,
        },
    };
    if let Some(home) = &plan.home {
        transaction::recover_all(console, &home.registry)?;
    }
    let copies = plan
        .steps
        .iter()
        .any(|s| matches!(s.action, InstallAction::Copy { .. }));
    if copies && plan.home.is_some() {
        // Before any cargo install: the descriptor walks need mount ids and
        // openat2, and a kernel without them is told now, not after the
        // binaries are published.
        Dir::open(plan.project_root)
            .and_then(|root| root.ident().and_then(|_| root.beneath(Path::new(""))))
            .map_err(|e| {
                DevError::Refused(format!(
                    "install copy steps cannot run on this host: {}: {e}",
                    crate::output::path(plan.project_root)
                ))
            })?;
    }

    let mut destinations: Vec<(&str, PathBuf)> = Vec::new();
    let mut after_run = false;
    for step in plan.steps {
        let (from, to) = match &step.action {
            InstallAction::Run { .. } => {
                after_run = true;
                continue;
            }
            InstallAction::Copy { from, to } => (from, to),
        };
        let resolved = plan
            .admit(console, &step.name, from, to, after_run, false)?
            .resolved;
        if let Some((other, _)) = destinations
            .iter()
            .find(|(_, d)| d.starts_with(&resolved.path) || resolved.path.starts_with(d))
        {
            return Err(refused(
                &step.name,
                &format!(
                    "{} overlaps the destination of step '{other}'",
                    crate::output::path(&resolved.path)
                ),
            ));
        }
        destinations.push((&step.name, resolved.path));
    }
    Ok(plan)
}

impl Plan<'_> {
    fn home(&self, step: &str) -> Result<&Home, DevError> {
        self.home.as_ref().ok_or_else(|| {
            refused(
                step,
                "HOME is not set, so there is no registry to record ownership in",
            )
        })
    }

    /// Run every step in order. The first failure stops the rest.
    pub fn execute(&self, console: &ConsoleSession, lock: &LockGuard) -> Result<(), DevError> {
        for step in self.steps {
            match &step.action {
                InstallAction::Run { command } => self.run(console, &step.name, command, lock)?,
                InstallAction::Copy { from, to } => self.copy(console, &step.name, from, to)?,
            }
        }
        Ok(())
    }

    fn run(
        &self,
        console: &ConsoleSession,
        step: &str,
        command: &str,
        lock: &LockGuard,
    ) -> Result<(), DevError> {
        console.install_msg(&format!("{step}: sh -c {command}"));
        let out = output::run_passthrough_in(
            console,
            "sh",
            &["-c", command],
            Some(self.build_root),
            &[],
            output::SpawnProfile::Plain,
            Some(lock),
        )
        .map_err(|e| match e {
            DevError::Interrupted => e,
            other => DevError::Refused(format!("install step '{step}' failed: {other}")),
        })?;
        match out.failed_code(crate::output::child::Exits::SUCCESS) {
            // The child owns its streams. The top-level diagnostic names
            // the failing step even when the child produced no output.
            Some(code) => Err(DevError::Refused(format!(
                "install step '{step}' failed (exit code {code})"
            ))),
            None => Ok(()),
        }
    }

    fn copy(
        &self,
        console: &ConsoleSession,
        step: &str,
        from: &str,
        to: &str,
    ) -> Result<(), DevError> {
        console.install_msg(&format!("{step}: copy {from} -> {to}"));
        let Admitted {
            resolved,
            source,
            admission,
        } = self.admit(console, step, from, to, false, true)?;
        let home = self.home(step)?;
        let (prior, displaced) = match admission {
            Admission::Unchanged => {
                console.install_msg(&format!("{step}: already up to date"));
                return Ok(());
            }
            Admission::Fresh { prior } => (prior, None),
            Admission::Replace { prior } => {
                let displaced = prior.fingerprint.clone();
                (Some(prior), Some(displaced))
            }
        };
        let (Some(parent_dir), Some(source_dir)) = (&resolved.dir, &source.dir) else {
            return Err(DevError::Internal(format!(
                "install step '{step}': admitted without an opened destination parent or source"
            )));
        };
        let target = transaction::Target {
            path: &resolved.path,
            key: &resolved.key,
            parent: &resolved.parent,
            parent_dir,
            name: &resolved.name,
        };
        let source = transaction::Source {
            dir: source_dir,
            name: &source.name,
        };
        let owner_of = |fingerprint| Owner {
            project: self.project.to_owned(),
            step: step.to_owned(),
            fingerprint,
        };
        let installed = transaction::install(
            console,
            &home.registry,
            step,
            &target,
            &source,
            owner_of,
            prior.as_ref(),
            displaced.as_deref(),
        )?;
        if installed == transaction::Installed::UpToDate {
            console.install_msg(&format!("{step}: already up to date"));
        }
        Ok(())
    }

    /// Resolve and admit one copy step. `source_may_follow` lets a missing
    /// source pass (preflight, after a `run` step that may generate it). With
    /// `create`, every check passes on the uncreated path first, then the
    /// destination's missing parents are created and every check runs again
    /// on the created one - so a refused step creates nothing.
    fn admit(
        &self,
        console: &ConsoleSession,
        step: &str,
        from: &str,
        to: &str,
        source_may_follow: bool,
        create: bool,
    ) -> Result<Admitted, DevError> {
        let home = self.home(step)?;
        let source = resolve_source(self.project_root, from).map_err(|msg| refused(step, &msg))?;
        let observed = match &source.dir {
            Some(dir) => tree::observe(dir, &source.name),
            None => Ok(Observed::Absent),
        };
        let source_fingerprint = match observed {
            Ok(Observed::Tree(fingerprint)) => Some(fingerprint),
            Ok(Observed::Absent) if source_may_follow => None,
            Ok(Observed::Absent) => {
                return Err(refused(
                    step,
                    &format!(
                        "copy.from {} does not exist",
                        crate::output::path(&source.path)
                    ),
                ));
            }
            Ok(Observed::Foreign(path)) => {
                return Err(refused(
                    step,
                    &format!(
                        "{} is a symlink, special file or mount; a copy payload holds regular files and \
                         directories of one mount only",
                        crate::output::path(&path)
                    ),
                ));
            }
            Err(e) => {
                return Err(refused(step, &format!("cannot read copy.from: {e}")));
            }
        };

        let judge = |resolved: &Resolved| -> Result<Admission, DevError> {
            self.refuse_overlaps(step, resolved, &source.path)?;
            self.ownership(step, resolved, source_fingerprint.as_deref())
        };
        let mut resolved = resolve(to, &home.home).map_err(|msg| refused(step, &msg))?;
        let mut admission = judge(&resolved)?;
        if create && !matches!(admission, Admission::Unchanged) {
            // Stage beside the destination and journal in the registry. An
            // earlier run step can change either mount before this check.
            crate::disk_gate::check_paths(
                console,
                &[
                    ("install copy staging", &resolved.parent),
                    ("install copy registry", home.registry.directory()),
                ],
            )?;
            // Created from the very base the first pass checked, then
            // judged again on what was created.
            resolved =
                create_parents(&resolved, home, console).map_err(|msg| refused(step, &msg))?;
            admission = judge(&resolved)?;
        }
        Ok(Admitted {
            resolved,
            source,
            admission,
        })
    }

    /// Whether this step may write `dest`. Ownership is settled from the
    /// registry and the destination's existence before anything is read:
    /// only this step's own install is ever fingerprinted, so a `to` that
    /// names someone else's large directory is refused without walking it.
    fn ownership(
        &self,
        step: &str,
        dest: &Resolved,
        source: Option<&str>,
    ) -> Result<Admission, DevError> {
        let home = self.home(step)?;
        let record_file = home.registry.file_for(&dest.key);
        let record = home
            .registry
            .load(&dest.key)
            .map_err(|e| refused(step, &e.to_string()))?;
        if record.as_ref().is_some_and(|r| r.pending.is_some()) {
            return Err(refused(
                step,
                &format!(
                    "an interrupted install of {} is unresolved (see the warning above, and the record {})",
                    crate::output::path(&dest.path),
                    crate::output::path(&record_file)
                ),
            ));
        }
        let owner = record.and_then(|r| r.owner);
        let Some(dir) = &dest.dir else {
            // A missing parent holds no destination.
            return Ok(Admission::Fresh { prior: owner });
        };
        match dir.stat_at(&dest.name) {
            Ok(None) => return Ok(Admission::Fresh { prior: owner }),
            Err(e) => {
                return Err(refused(
                    step,
                    &format!("cannot inspect {}: {e}", crate::output::path(&dest.path)),
                ));
            }
            Ok(Some(_)) => {}
        }
        let owner = match owner {
            Some(owner) if owner.project == self.project && owner.step == step => owner,
            Some(other) => {
                return Err(refused(
                    step,
                    &format!(
                        "{} was installed by project {} step '{}', and brokkr replaces only what this step \
                         installed",
                        crate::output::path(&dest.path),
                        other.project,
                        other.step
                    ),
                ));
            }
            None => {
                return Err(refused(
                    step,
                    &format!(
                        "{} exists and brokkr did not install it; brokkr replaces only what this step \
                         installed, so give copy.to a path of its own (or, if that path is an old copy of \
                         this artifact, remove it)",
                        crate::output::path(&dest.path)
                    ),
                ));
            }
        };
        match tree::observe(dir, &dest.name) {
            Ok(Observed::Tree(live)) if live == owner.fingerprint => {
                if source == Some(live.as_str()) {
                    Ok(Admission::Unchanged)
                } else {
                    Ok(Admission::Replace { prior: owner })
                }
            }
            Ok(_) => Err(refused(
                step,
                &format!(
                    "{} was changed since brokkr installed it; remove it (or undo the change) to reinstall",
                    crate::output::path(&dest.path)
                ),
            )),
            Err(e) => Err(refused(step, &format!("cannot read the destination: {e}"))),
        }
    }

    /// A destination brokkr may replace wholesale must not contain anything
    /// it has no business deleting: home, the project, the checkout, brokkr's
    /// own state, the source it copies from, or another step's artifact.
    fn refuse_overlaps(&self, step: &str, dest: &Resolved, source: &Path) -> Result<(), DevError> {
        let home = self.home(step)?;
        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let protected = [
            ("your home directory", home.home.clone()),
            ("the project root", canonical(self.project_root)),
            ("the build root", canonical(self.build_root)),
            ("brokkr's state directory", home.state_dir.clone()),
        ];
        for (what, path) in &protected {
            if path.starts_with(&dest.path) {
                return Err(refused(
                    step,
                    &format!(
                        "{} contains {what} ({})",
                        crate::output::path(&dest.path),
                        crate::output::path(path)
                    ),
                ));
            }
        }
        if dest.path.starts_with(&home.state_dir) {
            return Err(refused(
                step,
                &format!(
                    "{} is inside brokkr's state directory",
                    crate::output::path(&dest.path)
                ),
            ));
        }
        if dest.path.starts_with(source) || source.starts_with(&dest.path) {
            return Err(refused(
                step,
                &format!(
                    "{} overlaps its own source {}",
                    crate::output::path(&dest.path),
                    crate::output::path(source)
                ),
            ));
        }
        let ids = self.identities(step, dest)?;
        Self::refuse_aliases(step, dest, source, &home.state_dir, &protected, &ids)?;
        self.refuse_claims(step, dest, &ids)
    }

    /// The overlap rules by identity, for what the canonical spelling cannot
    /// see: a bind mount or other alias of a protected directory itself. A
    /// bind of one of its subdirectories is not seen; ownership still refuses
    /// replacing anything brokkr did not fingerprint as its own.
    fn refuse_aliases(
        step: &str,
        dest: &Resolved,
        source: &Path,
        state_dir: &Path,
        protected: &[(&str, PathBuf)],
        ids: &Identities,
    ) -> Result<(), DevError> {
        // Absent, or not a directory, is no conflict; any other failure to
        // look is a refusal, since the conflict cannot be ruled out.
        let cannot = |p: &Path, e: &std::io::Error| {
            refused(
                step,
                &format!("cannot inspect {}: {e}", crate::output::path(p)),
            )
        };
        let harmless = |e: &std::io::Error| {
            e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR)
        };
        let object = |p: &Path| -> Result<Option<(u64, u64)>, DevError> {
            use std::os::unix::fs::MetadataExt as _;
            match std::fs::metadata(p) {
                Ok(m) => Ok(Some((m.dev(), m.ino()))),
                Err(e) if harmless(&e) => Ok(None),
                Err(e) => Err(cannot(p, &e)),
            }
        };
        if let Some(chain) = &ids.parent_chain {
            for (what, path) in [
                ("brokkr's state directory", state_dir),
                ("its own source", source),
            ] {
                if object(path)?.is_some_and(|o| chain.contains(&o)) {
                    return Err(refused(
                        step,
                        &format!(
                            "{} lies inside {what} ({}), reached through another path",
                            crate::output::path(&dest.path),
                            crate::output::path(path)
                        ),
                    ));
                }
            }
        }
        if let Some(dest_obj) = ids.dest {
            for (what, path) in protected
                .iter()
                .map(|(w, p)| (*w, p.clone()))
                .chain([("its own source", source.to_path_buf())])
            {
                let inside = match Dir::open(&path).and_then(|d| d.ancestry()) {
                    Ok(chain) => chain.contains(&dest_obj),
                    Err(e) if harmless(&e) => false,
                    Err(e) => return Err(cannot(&path, &e)),
                };
                if inside {
                    return Err(refused(
                        step,
                        &format!(
                            "{} contains {what} ({}), reached through another path",
                            crate::output::path(&dest.path),
                            crate::output::path(&path)
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Refuse `dest` when another record's live claim nests with it, or may
    /// name it under another spelling.
    fn refuse_claims(&self, step: &str, dest: &Resolved, ids: &Identities) -> Result<(), DevError> {
        let home = self.home(step)?;
        let scan = home
            .registry
            .all()
            .map_err(|e| refused(step, &e.to_string()))?;
        if let Some(broken) = scan.broken.first() {
            return Err(refused(
                step,
                &format!(
                    "the install registry cannot be read whole, so a conflicting claim cannot be ruled out: {broken}"
                ),
            ));
        }
        for (record_file, record) in scan.records {
            if record.destination == dest.key {
                continue;
            }
            let other = Path::new(&record.destination);
            Self::refuse_aliased_claim(step, dest, ids, &record)?;
            if record.owner.is_none() && record.pending.is_none() {
                continue;
            }
            if Self::live_overlap(step, dest, ids, &record, &record_file)? {
                let nested = other.starts_with(&dest.path) || dest.path.starts_with(other);
                let relation = if ids.dest.is_some() && !nested {
                    "aliases or nests with the managed destination"
                } else {
                    "nests with the managed destination"
                };
                let by = record.owner.as_ref().map_or_else(String::new, |o| {
                    format!(", installed by project {} step '{}'", o.project, o.step)
                });
                return Err(refused(
                    step,
                    &format!(
                        "{} {relation} {}{by}",
                        crate::output::path(&dest.path),
                        crate::output::path(other)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// The destination's identities, read through opened directories: the
    /// ancestors of its nearest existing ancestor (the parent once it
    /// exists, so a refusal comes before any parent is created), the parent
    /// itself, and the destination object when it exists.
    fn identities(&self, step: &str, dest: &Resolved) -> Result<Identities, DevError> {
        let fail = |e: std::io::Error| {
            refused(
                step,
                &format!("cannot inspect {}: {e}", crate::output::path(&dest.parent)),
            )
        };
        let chain = dest
            .dir
            .as_ref()
            .unwrap_or(&dest.base)
            .ancestry()
            .map_err(fail)?;
        let Some(dir) = &dest.dir else {
            // The first missing component will be created in the base, so
            // the base is the directory whose reserved names it must avoid.
            let base = dest.base.stat().map_err(fail)?.object();
            return Ok(Identities {
                parent_chain: Some(chain),
                parent: None,
                creates_in: Some(base),
                dest: None,
            });
        };
        let parent = dir.stat().map_err(fail)?.object();
        let object = dir
            .stat_at(&dest.name)
            .map_err(|e| {
                refused(
                    step,
                    &format!("cannot inspect {}: {e}", crate::output::path(&dest.path)),
                )
            })?
            .map(|s| s.object());
        Ok(Identities {
            parent_chain: Some(chain),
            parent: Some(parent),
            creates_in: None,
            dest: object,
        })
    }

    /// Refuse `dest` when `record`, another destination's, may name the same
    /// slot under another spelling (a case-folding filesystem, a bind mount):
    /// while an interrupted install of another name in the same parent
    /// is unresolved, any absent destination there, since whether the two
    /// names fold together cannot be told without the object.
    fn refuse_aliased_claim(
        step: &str,
        dest: &Resolved,
        ids: &Identities,
        record: &registry::Record,
    ) -> Result<(), DevError> {
        let other = Path::new(&record.destination);
        let by = record.owner.as_ref().map_or_else(String::new, |o| {
            format!(", installed by project {} step '{}'", o.project, o.step)
        });
        let held = |why: &str| {
            Err(refused(
                step,
                &format!(
                    "{} {why} {}{by}",
                    crate::output::path(&dest.path),
                    crate::output::path(other)
                ),
            ))
        };
        let same_parent = record.pending.is_some()
            && ids
                .parent
                .or(ids.creates_in)
                .is_some_and(|p| record.parent == Some(DirId { dev: p.0, ino: p.1 }));
        if same_parent {
            let Some(dest_obj) = ids.dest else {
                return held("may be another spelling of the unresolved interrupted install of");
            };
            let pending_obj = match (other.file_name(), &dest.dir) {
                (Some(name), Some(d)) => d
                    .stat_at(name)
                    .map_err(|e| {
                        refused(
                            step,
                            &format!("cannot inspect {}: {e}", crate::output::path(&d.join(name))),
                        )
                    })?
                    .map(|s| s.object()),
                _ => None,
            };
            if pending_obj == Some(dest_obj) {
                return held("is the unresolved interrupted install of");
            }
        }
        Ok(())
    }

    /// Whether what `record` claims is still there and overlaps `dest`, by
    /// spelling or through another mount of one of the directories.
    ///
    /// A settled claim outlives its artifact, so a directory at its path can
    /// be only a parent made for another copy. Two things tell, and an
    /// artifact that is back, whole, overrides both:
    ///
    /// - the record names the directory's identity ([`create_parents`])
    /// - the directory is empty and lies above `dest`. A crash between
    ///   creating a parent and recording it leaves exactly that, since a
    ///   parent is recorded before anything is made inside it.
    ///
    /// Writing below an empty directory changes nobody's artifact.
    fn live_overlap(
        step: &str,
        dest: &Resolved,
        ids: &Identities,
        record: &registry::Record,
        record_file: &Path,
    ) -> Result<bool, DevError> {
        use std::os::unix::fs::MetadataExt as _;
        let other = Path::new(&record.destination);
        let below = dest.path.starts_with(other);
        let nested = below || other.starts_with(&dest.path);
        let inspect = |e: std::io::Error| {
            // A pending record also tracks a staging directory, so removing
            // it is no remedy; recovery already warned about that one.
            let hint = if record.pending.is_some() {
                String::new()
            } else {
                format!(
                    "; brokkr installed that path, so make it readable, or remove the record \
                     {} if that install is gone for good",
                    crate::output::path(record_file)
                )
            };
            refused(
                step,
                &format!("cannot inspect {}: {e}{hint}", crate::output::path(other)),
            )
        };
        let metadata = match std::fs::symlink_metadata(other) {
            Ok(m) => m,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(nested && record.pending.is_some());
            }
            // Settled receipts retain no artifact inode. An unreadable
            // spelling gives no evidence of an alias. Pending claims in
            // the same parent were checked separately before this probe.
            Err(_) if !nested => return Ok(false),
            Err(e) => return Err(inspect(e)),
        };
        let object = (metadata.dev(), metadata.ino());
        let inside = ids
            .parent_chain
            .as_ref()
            .is_some_and(|chain| chain.contains(&object));
        if !nested && !inside && ids.dest.is_none() {
            return Ok(false);
        }
        if ids.dest == Some(object) {
            return Ok(true);
        }
        // The registry refuses a record whose destination has neither.
        let (Some(parent), Some(name)) = (other.parent(), other.file_name()) else {
            return Ok(true);
        };
        if !nested && !inside {
            // A bind of the proposed directory may contain the other claim.
            // As with the probe above, a chain that cannot be read gives no
            // evidence that it does.
            let contained = ids.dest.is_some_and(|id| {
                Dir::open(parent)
                    .and_then(|dir| dir.ancestry())
                    .is_ok_and(|chain| chain.contains(&id))
            });
            if !contained {
                return Ok(false);
            }
        }
        let dir = Dir::open(parent).map_err(inspect)?;
        if metadata.is_dir()
            && record.pending.is_none()
            && let Some(owner) = &record.owner
        {
            let recorded = record.created_parent
                == Some(DirId {
                    dev: object.0,
                    ino: object.1,
                });
            let is_empty = || {
                dir.child(name)
                    .and_then(|found| found.entries())
                    .is_ok_and(|entries| entries.is_empty())
            };
            // Inode numbers can be reused. A restored artifact always wins,
            // even when it happens to have the created parent's identity.
            if recorded || (below && is_empty()) {
                let live = tree::observe(&dir, name).map_err(inspect)?;
                if !matches!(live, Observed::Tree(hash) if hash == owner.fingerprint) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// See [`Plan::identities`].
#[derive(Default)]
struct Identities {
    parent_chain: Option<Vec<(u64, u64)>>,
    parent: Option<(u64, u64)>,
    /// While the parent is missing: the directory its first missing
    /// component would be created in.
    creates_in: Option<(u64, u64)>,
    dest: Option<(u64, u64)>,
}

/// Resolve `copy.from` (already lexically validated at config load) inside
/// the project root. The kernel resolves the parent of the source as
/// spelled, links included, for its canonical spelling; that spelling's
/// suffix below the canonical root is then opened again beneath the root
/// with `RESOLVE_BENEATH`, and the two must be one directory on one mount.
/// Staging reads only through the second, so a link on the way that leaves
/// the project, or an ancestor swapped in a shared checkout, cannot point a
/// read elsewhere. The source itself is never followed. A missing directory
/// on the way is a source that does not exist yet.
fn resolve_source(project_root: &Path, from: &str) -> Result<SourceAt, String> {
    if from.contains('\0') {
        return Err(format!("copy.from {from:?} holds a NUL byte"));
    }
    let root = std::fs::canonicalize(project_root)
        .map_err(|e| format!("cannot resolve {}: {e}", crate::output::path(project_root)))?;
    let rel = Path::new(from);
    let name = rel
        .file_name()
        .ok_or_else(|| format!("copy.from {from:?} names no file"))?
        .to_owned();
    let parent_rel = rel.parent().unwrap_or(Path::new(""));
    let spelled = root.join(parent_rel);
    let candidate = match std::fs::canonicalize(&spelled) {
        Ok(candidate) => candidate,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SourceAt {
                dir: None,
                name,
                path: root.join(rel),
            });
        }
        Err(e) => {
            return Err(format!(
                "cannot resolve {}: {e}",
                crate::output::path(&spelled)
            ));
        }
    };
    let outside = || {
        format!(
            "copy.from {from:?} leads outside the project root {}, to {}",
            crate::output::path(&root),
            crate::output::path(&candidate)
        )
    };
    let suffix = candidate.strip_prefix(&root).map_err(|_| outside())?;
    let root_dir =
        Dir::open(&root).map_err(|e| format!("cannot open {}: {e}", crate::output::path(&root)))?;
    let beneath = match root_dir.beneath(suffix) {
        Ok(dir) => dir,
        Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV | libc::ELOOP)) => {
            return Err(outside());
        }
        Err(e) => {
            return Err(format!(
                "cannot open {}: {e}",
                crate::output::path(&candidate)
            ));
        }
    };
    let spelled_dir = Dir::open(&candidate)
        .map_err(|e| format!("cannot open {}: {e}", crate::output::path(&candidate)))?;
    let same = match (spelled_dir.ident(), beneath.ident()) {
        (Ok(a), Ok(b)) => a == b,
        (Err(e), _) | (_, Err(e)) => {
            return Err(format!(
                "cannot inspect {}: {e}",
                crate::output::path(&candidate)
            ));
        }
    };
    if !same {
        return Err(format!(
            "{} changed while copy.from was resolved",
            crate::output::path(&candidate)
        ));
    }
    let path = candidate.join(&name);
    Ok(SourceAt {
        dir: Some(beneath),
        name,
        path,
    })
}

/// Append the `missing` components (innermost first) to the existing
/// canonical `parent`, opened as `base`. With `create` they are made through
/// `base`, one component at a time, never through a link, and the result is
/// opened. Without `create`, the parent is opened only when nothing is
/// missing.
fn extend(
    base: &Dir,
    mut parent: PathBuf,
    missing: &[OsString],
    home: &Path,
    create: bool,
    mut created: impl FnMut(&Dir, &OsStr) -> Result<(), String>,
) -> Result<(PathBuf, Option<Dir>), String> {
    if !create {
        let dir = if missing.is_empty() {
            Some(
                base.reopen()
                    .map_err(|e| format!("cannot open {}: {e}", crate::output::path(&parent)))?,
            )
        } else {
            None
        };
        for component in missing.iter().rev() {
            parent.push(component);
        }
        return Ok((parent, dir));
    }
    // Below the home, every directory from it down to the parent is created
    // and synced on each creating call, so one an earlier install created and
    // died before syncing is made durable now, before any record names it.
    // Outside the home no directory is known to be durable, so only the ones
    // this call creates are synced: an install that created a parent outside
    // the home and died before its sync leaves that parent unsynced for every
    // retry, and a crash that then loses it leaves a journaled install whose
    // recorded parent is gone - refused by recovery, blocking its destination
    // until resolved by hand.
    // Every directory is made through the checked base, never by path.
    let anchored = parent.starts_with(home);
    if anchored {
        sync_home_prefix(home, &parent, base)?;
    }
    let sync = |dir: &Dir| {
        dir.sync()
            .map_err(|e| format!("cannot fsync {}: {e}", crate::output::path(dir.path())))
    };
    let mut dir = base
        .reopen()
        .map_err(|e| format!("cannot open {}: {e}", crate::output::path(&parent)))?;
    for component in missing.iter().rev() {
        match dir.mkdir(component, 0o777) {
            Ok(()) => {
                created(&dir, component)?;
                sync(&dir)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if anchored {
                    sync(&dir)?;
                }
            }
            Err(e) => {
                return Err(format!(
                    "cannot create {}: {e}",
                    crate::output::path(&dir.join(component))
                ));
            }
        }
        dir = dir.child(component).map_err(|e| {
            format!(
                "cannot open {}: {e}",
                crate::output::path(&dir.join(component))
            )
        })?;
        parent.push(component);
    }
    if anchored {
        sync(&dir)?;
    }
    Ok((parent, Some(dir)))
}

/// Sync every directory from the home down to the checked `base` (at the
/// canonical `base_path` below it), walking opened directories without
/// following a link and creating nothing, and confirm the walk ends at
/// `base`: what is synced is the chain a later crash must not lose.
fn sync_home_prefix(home: &Path, base_path: &Path, base: &Dir) -> Result<(), String> {
    let fail = |p: &Path, e: std::io::Error| format!("cannot sync {}: {e}", crate::output::path(p));
    let rest = base_path.strip_prefix(home).map_err(|_| {
        format!(
            "{} is not below {}",
            crate::output::path(base_path),
            crate::output::path(home)
        )
    })?;
    let mut dir = Dir::open(home).map_err(|e| fail(home, e))?;
    for component in rest.components() {
        dir.sync().map_err(|e| fail(dir.path(), e))?;
        let next = dir
            .child(component.as_os_str())
            .map_err(|e| fail(&dir.join(component.as_os_str()), e))?;
        dir = next;
    }
    let same = match (dir.ident(), base.ident()) {
        (Ok(a), Ok(b)) => a == b,
        (Err(e), _) | (_, Err(e)) => return Err(fail(base_path, e)),
    };
    if !same {
        return Err(format!(
            "{} is no longer the directory that was checked",
            crate::output::path(base_path)
        ));
    }
    dir.sync().map_err(|e| fail(base_path, e))
}

/// Create the missing parents of an admitted destination from the base its
/// first check read, and resolve it again from there.
///
/// Each parent that sits where a settled claim's artifact was is recorded as
/// a parent before anything is made inside it, starting with the base: one an
/// earlier install created and died before recording is there, still empty.
fn create_parents(
    resolved: &Resolved,
    home: &Home,
    console: &ConsoleSession,
) -> Result<Resolved, String> {
    let base = resolved.base.stat().map_err(|e| {
        format!(
            "cannot inspect {}: {e}",
            crate::output::path(&resolved.base_path)
        )
    })?;
    record_parent(home, console, &resolved.base_path, base.object())?;
    let (parent, dir) = extend(
        &resolved.base,
        resolved.base_path.clone(),
        &resolved.missing,
        &home.home,
        true,
        |dir, component| {
            let path = dir.join(component);
            let stat = dir
                .stat_at(component)
                .map_err(|e| format!("cannot inspect {}: {e}", crate::output::path(&path)))?
                .ok_or_else(|| {
                    format!("created parent {} disappeared", crate::output::path(&path))
                })?;
            record_parent(home, console, &path, stat.object())
        },
    )?;
    let path = parent.join(&resolved.name);
    let key = registry_key(&path)?;
    let base = resolved.base.reopen().map_err(|e| {
        format!(
            "cannot open {}: {e}",
            crate::output::path(&resolved.base_path)
        )
    })?;
    Ok(Resolved {
        path,
        key,
        parent,
        name: resolved.name.clone(),
        dir,
        base,
        base_path: resolved.base_path.clone(),
        missing: Vec::new(),
    })
}

/// Record that the directory `object` at `path` is a parent of another copy,
/// when a settled claim names that path. The checks have passed, so what the
/// claim installed there is gone.
fn record_parent(
    home: &Home,
    console: &ConsoleSession,
    path: &Path,
    object: (u64, u64),
) -> Result<(), String> {
    let key = registry_key(path)?;
    let Some(mut record) = home.registry.load(&key).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let id = Some(DirId {
        dev: object.0,
        ino: object.1,
    });
    if record.pending.is_some() || record.owner.is_none() || record.created_parent == id {
        return Ok(());
    }
    record.created_parent = id;
    home.registry
        .store(console, &record)
        .map_err(|e| e.to_string())
}

fn registry_key(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        format!(
            "{} is not UTF-8, which the install registry cannot record",
            crate::output::path(path)
        )
    })
}

/// Resolve a `copy.to` (already lexically validated at config load) against
/// the filesystem. The nearest existing ancestor of the parent is
/// canonicalized and opened, and the missing rest appended; nothing is
/// created ([`create_parents`] does, once the result passed its checks).
fn resolve(to: &str, home: &Path) -> Result<Resolved, String> {
    if to.contains('\0') {
        return Err(format!("copy.to {to:?} holds a NUL byte"));
    }
    let expanded = match to.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(to),
    };
    let name = expanded
        .file_name()
        .ok_or_else(|| format!("copy.to {to:?} names no file"))?
        .to_owned();
    if name
        .to_string_lossy()
        .starts_with(registry::CONTAINER_PREFIX)
    {
        return Err(format!(
            "copy.to {to:?} has a name brokkr reserves for its staging directories"
        ));
    }
    let lexical_parent = expanded
        .parent()
        .ok_or_else(|| format!("copy.to {to:?} has no parent"))?;
    let mut base = lexical_parent.to_path_buf();
    let mut missing: Vec<OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&base) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let component = base
                    .file_name()
                    .ok_or_else(|| format!("{} does not exist", crate::output::path(&base)))?
                    .to_owned();
                missing.push(component);
                base = base
                    .parent()
                    .ok_or_else(|| format!("{} does not exist", crate::output::path(&base)))?
                    .to_path_buf();
            }
            Err(e) => {
                return Err(format!(
                    "cannot inspect {}: {e}",
                    crate::output::path(&base)
                ));
            }
        }
    }
    let parent = std::fs::canonicalize(&base)
        .map_err(|e| format!("cannot resolve {}: {e}", crate::output::path(&base)))?;
    if !parent.is_dir() {
        return Err(format!(
            "{} is not a directory",
            crate::output::path(&parent)
        ));
    }
    let base = Dir::open(&parent)
        .map_err(|e| format!("cannot open {}: {e}", crate::output::path(&parent)))?;
    let base_path = parent.clone();
    let (parent, dir) = extend(&base, parent, &missing, home, false, |_, _| Ok(()))?;
    let path = parent.join(&name);
    let key = registry_key(&path)?;
    Ok(Resolved {
        path,
        key,
        parent,
        name,
        dir,
        base,
        base_path,
        missing,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    fn hold(console: &crate::output::ConsoleSession) -> LockGuard {
        let (project, build) = crate::project::detect_roots().unwrap();
        crate::lockfile::test_hold(console, &project, &build)
    }

    /// A project tree, a home directory and a registry, all under scratch.
    struct World {
        root: PathBuf,
        project: PathBuf,
        home: PathBuf,
    }

    fn world(name: &str) -> World {
        let root =
            std::fs::canonicalize(crate::test_scratch::SCRATCH.dir("install_step", name)).unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(project.join("mod")).unwrap();
        std::fs::write(project.join("mod/SKILL.md"), "v1").unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join("state")).unwrap();
        World {
            root,
            project,
            home,
        }
    }

    impl World {
        /// The test home keeps its brokkr state in `~/state`.
        fn home(&self) -> Home {
            Home {
                home: self.home.clone(),
                state_dir: self.home.join("state"),
                registry: Registry::at(self.home.clone(), self.home.join("state/install")),
            }
        }

        fn install(
            &self,
            console: &crate::output::ConsoleSession,
            project: &str,
            steps: &[InstallStep],
        ) -> Result<(), DevError> {
            let s = Steps {
                steps,
                project,
                project_root: &self.project,
            };
            let hold = hold(console);
            preflight_with(console, &hold, Some(s), &self.project, Some(self.home()))?
                .execute(console, &hold)
        }
    }

    fn copy(name: &str, from: &str, to: &str) -> InstallStep {
        InstallStep {
            name: name.into(),
            action: InstallAction::Copy {
                from: from.into(),
                to: to.into(),
            },
        }
    }

    fn message(result: Result<(), DevError>) -> String {
        match result {
            Ok(()) => panic!("expected a refusal"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_parent_creation_fault_leaves_the_prefix_for_retry() {
        let console = &crate::output::ConsoleSession::new();
        for (name, op, skip, diagnostic, prefix) in [
            (
                "parent_mkdir_fault",
                fs::Op::Mkdir,
                1,
                "cannot create",
                "outer",
            ),
            (
                "parent_sync_fault",
                fs::Op::Fsync,
                // Sync the checked base, then sync it again after the first mkdir.
                2,
                "cannot fsync",
                "outer/middle",
            ),
        ] {
            let w = world(name);
            let steps = [copy("mod", "mod", "~/outer/middle/inner/mod")];
            let dest = w.home.join("outer/middle/inner/mod");
            let hold = hold(console);
            let plan = preflight_with(
                console,
                &hold,
                Some(Steps {
                    steps: &steps,
                    project: "p",
                    project_root: &w.project,
                }),
                &w.project,
                Some(w.home()),
            )
            .expect("preflight");

            let armed = fs::fault::arm(op, skip, 1, libc::EIO);
            let msg = message(plan.execute(console, &hold));
            assert_eq!(armed.fired(), 1, "{name}");
            assert_eq!(armed.renamed(), 0, "{name}");
            drop(armed);
            assert!(msg.contains(diagnostic), "{name}: {msg}");
            assert!(
                msg.contains(&std::io::Error::from_raw_os_error(libc::EIO).to_string()),
                "{name}: {msg}"
            );
            assert!(w.home.join(prefix).is_dir(), "{name}");
            assert_eq!(
                std::fs::read_dir(w.home.join(prefix))
                    .expect("prefix")
                    .count(),
                0
            );
            assert!(!dest.exists(), "{name}");
            assert!(!w.home.join("state/install").exists(), "{name}");

            plan.execute(console, &hold).expect("retry copy");
            assert_eq!(
                std::fs::read(dest.join("SKILL.md")).expect("payload"),
                b"v1"
            );
            let key = registry_key(&dest).expect("destination key");
            let record = w
                .home()
                .registry
                .load(&key)
                .expect("registry")
                .expect("record");
            let owner = record.owner.expect("recorded owner");
            assert_eq!(owner.project, "p");
            assert_eq!(owner.step, "mod");
            assert!(record.pending.is_none());
        }
    }

    #[test]
    fn a_tilde_destination_resolves_through_a_symlinked_parent() {
        let root = crate::test_scratch::SCRATCH.dir("install_step", "resolve_symlink");
        let real = root.join("dotfiles/claude");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, root.join(".claude")).unwrap();
        let resolved = resolve("~/.claude/skills/mod", &root).unwrap();
        let canonical_real = std::fs::canonicalize(&real).unwrap();
        assert_eq!(resolved.path, canonical_real.join("skills/mod"));
        assert!(
            !canonical_real.join("skills").exists(),
            "resolution alone creates nothing"
        );
        let home = Home {
            home: root.clone(),
            state_dir: root.join("state"),
            registry: Registry::at(root.clone(), root.join("state/install")),
        };
        let created = create_parents(&resolved, &home, &ConsoleSession::new()).unwrap();
        assert_eq!(created.path, resolved.path);
        assert!(canonical_real.join("skills").is_dir());
    }

    #[test]
    fn an_owned_destination_is_replaced_kept_when_unchanged_and_refused_when_edited() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("owned_lifecycle");
        let step = [copy("mod", "mod", "~/skills/mod")];
        w.install(console, "p", &step).unwrap();
        let dest = w.home.join("skills/mod");
        assert_eq!(
            std::fs::read_to_string(dest.join("SKILL.md")).unwrap(),
            "v1"
        );

        // Unchanged: nothing is staged, so no container ever appears.
        w.install(console, "p", &step).unwrap();

        std::fs::write(w.project.join("mod/SKILL.md"), "v2").unwrap();
        w.install(console, "p", &step).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("SKILL.md")).unwrap(),
            "v2"
        );
        assert_eq!(std::fs::read_dir(w.home.join("skills")).unwrap().count(), 1);

        std::fs::write(dest.join("mine.md"), "hand edit").unwrap();
        std::fs::write(w.project.join("mod/SKILL.md"), "v3").unwrap();
        assert!(
            message(w.install(console, "p", &step)).contains("changed since brokkr installed it")
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("mine.md")).unwrap(),
            "hand edit"
        );
    }

    #[test]
    fn a_destination_brokkr_did_not_install_or_another_step_owns_is_refused() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("foreign_destinations");
        std::fs::create_dir_all(w.home.join("theirs")).unwrap();
        std::fs::write(w.home.join("theirs/data"), "keep").unwrap();
        let msg = message(w.install(console, "p", &[copy("mod", "mod", "~/theirs")]));
        assert!(msg.contains("brokkr did not install it"), "{msg}");
        assert!(w.home.join("theirs/data").exists());

        w.install(console, "p", &[copy("a", "mod", "~/shared")])
            .unwrap();
        let msg = message(w.install(console, "p", &[copy("b", "mod", "~/shared")]));
        assert!(msg.contains("installed by project p step 'a'"), "{msg}");
        let msg = message(w.install(console, "q", &[copy("a", "mod", "~/shared")]));
        assert!(msg.contains("installed by project p step 'a'"), "{msg}");
    }

    #[test]
    fn a_gone_destination_can_become_a_parent_or_lose_its_parent() {
        let console = &ConsoleSession::new();
        let w = world("gone_layout");
        let original = [copy("original", "mod", "~/a")];
        w.install(console, "p", &original).unwrap();
        let a = w.home.join("a");
        let saved = w.home.join("saved");
        std::fs::rename(&a, &saved).unwrap();
        let child = [copy("child", "mod", "~/a/new")];
        w.install(console, "p", &child).unwrap();
        w.install(console, "p", &child).unwrap();
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::rename(&saved, &a).unwrap();
        assert!(message(w.install(console, "p", &child)).contains("nests with"));
        w.install(console, "p", &original).unwrap();

        let w = world("gone_child");
        w.install(console, "p", &child).unwrap();
        std::fs::remove_dir_all(w.home.join("a")).unwrap();
        let file = [copy("file", "mod/SKILL.md", "~/a")];
        w.install(console, "p", &file).unwrap();
        w.install(console, "p", &file).unwrap();
        assert_eq!(std::fs::read(w.home.join("a")).unwrap(), b"v1");
    }

    #[test]
    fn a_parent_left_unrecorded_by_a_crash_does_not_block_the_retry() {
        let console = &ConsoleSession::new();
        let w = world("unrecorded_parent");
        let original = [copy("original", "mod", "~/a")];
        w.install(console, "p", &original).unwrap();
        let a = w.home.join("a");
        std::fs::remove_dir_all(&a).unwrap();
        // What a crash right after creating the parent leaves.
        std::fs::create_dir(&a).unwrap();
        let child = [copy("child", "mod", "~/a/deep/new")];
        w.install(console, "p", &child).unwrap();
        assert!(a.join("deep/new/SKILL.md").exists());
        // Recorded by the retry, so it stays a parent once it has content.
        w.install(console, "p", &child).unwrap();
        // The parent is still not the original step's to replace.
        assert!(message(w.install(console, "p", &original)).contains("nests with"));

        // A directory with content that no install recorded is not ours to
        // tell from an edited artifact. The recorded one is moved, not
        // removed, so the new one cannot get its inode number.
        std::fs::rename(&a, w.home.join("moved")).unwrap();
        std::fs::create_dir(&a).unwrap();
        std::fs::write(a.join("mine"), "keep").unwrap();
        assert!(message(w.install(console, "p", &child)).contains("nests with"));
        assert_eq!(std::fs::read_dir(&a).unwrap().count(), 1);
    }

    #[test]
    fn an_unreachable_claim_only_blocks_nested_spellings() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("unreachable");
        let old = w.home.join("old");
        w.install(console, "p", &[copy("first", "mod", "~/old/item")])
            .unwrap();
        std::fs::rename(&old, w.home.join("away")).unwrap();
        std::os::unix::fs::symlink(&old, &old).unwrap();
        assert!(std::fs::symlink_metadata(old.join("item")).is_err());
        w.install(console, "p", &[copy("second", "mod", "~/new")])
            .unwrap();
        // Above the claim's spelling the refusal stays, and says how to end it.
        let msg = message(w.install(console, "p", &[copy("outer", "mod", "~/old")]));
        let registry = w.home().registry;
        let file = registry.file_for(old.join("item").to_str().unwrap());
        assert!(msg.contains("cannot inspect"), "{msg}");
        assert!(msg.contains("remove the record"), "{msg}");
        assert!(
            msg.contains(file.file_name().unwrap().to_str().unwrap()),
            "{msg}"
        );
    }

    #[test]
    fn a_bind_of_a_managed_directory_refuses_nested_writes_in_both_directions() {
        if !userns::inside(
            module_path!(),
            "a_bind_of_a_managed_directory_refuses_nested_writes_in_both_directions",
        ) {
            return;
        }
        let console = &ConsoleSession::new();
        let w = world("managed_bind");
        let a = w.home.join("a");
        let b = w.home.join("b");
        std::fs::create_dir(&b).unwrap();
        w.install(console, "p", &[copy("a", "mod", "~/a")]).unwrap();
        userns::bind(&a, &b).unwrap();
        let child = [copy("child", "mod", "~/b/new")];
        assert!(message(w.install(console, "p", &child)).contains("nests with"));
        assert!(!a.join("new").exists());
        userns::unmount(&b).unwrap();

        std::fs::remove_dir_all(&a).unwrap();
        w.install(console, "p", &child).unwrap();
        std::fs::create_dir(&a).unwrap();
        userns::bind(&b, &a).unwrap();
        let outer = [copy("outer", "mod", "~/a")];
        assert!(message(w.install(console, "p", &outer)).contains("nests with"));
        userns::unmount(&a).unwrap();

        // A claim whose directory is now only a parent for another copy does
        // not count through a bind either.
        let w = world("managed_bind_parent");
        let x = w.home.join("x");
        let b = w.home.join("b");
        w.install(console, "p", &[copy("a", "mod", "~/x/a")])
            .unwrap();
        std::fs::remove_dir_all(x.join("a")).unwrap();
        w.install(console, "p", &[copy("child", "mod", "~/x/a/new")])
            .unwrap();
        std::fs::remove_dir_all(x.join("a/new")).unwrap();
        std::fs::create_dir(&b).unwrap();
        userns::bind(&x, &b).unwrap();
        let msg = message(w.install(console, "p", &[copy("outer", "mod", "~/b")]));
        assert!(msg.contains("brokkr did not install it"), "{msg}");
        userns::unmount(&b).unwrap();
    }

    #[test]
    fn protected_paths_overlaps_and_nesting_are_refused_before_anything_is_created() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("protected");
        let refuse = |to: &str, want: &str| {
            let msg = message(w.install(console, "p", &[copy("mod", "mod", to)]));
            assert!(msg.contains(want), "{to}: {msg}");
        };
        refuse(w.root.to_str().unwrap(), "contains your home directory");
        refuse(
            w.project.join("mod/inner").to_str().unwrap(),
            "overlaps its own source",
        );
        refuse("~/state/x", "inside brokkr's state directory");

        let two = [copy("a", "mod", "~/out/a"), copy("b", "mod", "~/out/a/b")];
        assert!(
            message(w.install(console, "p", &two)).contains("overlaps the destination of step 'a'")
        );
        assert!(
            !w.home.join("out").exists(),
            "a refused preflight creates no parent"
        );

        w.install(console, "p", &[copy("a", "mod", "~/out/a")])
            .unwrap();
        refuse("~/out", "nests with the managed destination");
        refuse("~/out/a/deeper", "nests with the managed destination");
    }

    #[test]
    fn a_source_a_run_step_generates_may_be_missing_at_preflight_only() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("generated_source");
        let steps = [
            InstallStep {
                name: "gen".into(),
                action: InstallAction::Run {
                    command: "mkdir -p gen && echo x > gen/f".into(),
                },
            },
            copy("pub", "gen", "~/gen"),
        ];
        let s = Steps {
            steps: &steps,
            project: "p",
            project_root: &w.project,
        };
        preflight_with(console, &hold(console), Some(s), &w.project, Some(w.home())).unwrap();
        let missing = [copy("pub", "gen", "~/gen")];
        assert!(message(w.install(console, "p", &missing)).contains("does not exist"));
    }

    #[test]
    fn a_source_reached_through_a_link_must_stay_inside_the_project() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("source_links");
        let outside = w.root.join("outside");
        std::fs::create_dir_all(outside.join("secret")).unwrap();
        std::fs::write(outside.join("secret/key"), "k").unwrap();
        std::os::unix::fs::symlink(&outside, w.project.join("out")).unwrap();
        let msg = message(w.install(console, "p", &[copy("leak", "out/secret", "~/leak")]));
        assert!(msg.contains("leads outside the project root"), "{msg}");
        assert!(!w.home.join("leak").exists());

        // An absolute link that stays inside the project still works.
        std::fs::create_dir_all(w.project.join("real/inner")).unwrap();
        std::fs::write(w.project.join("real/inner/f"), "x").unwrap();
        std::os::unix::fs::symlink(w.project.join("real"), w.project.join("via")).unwrap();
        w.install(console, "p", &[copy("ok", "via/inner", "~/ok")])
            .unwrap();
        assert_eq!(std::fs::read_to_string(w.home.join("ok/f")).unwrap(), "x");

        // The source itself is never followed.
        std::os::unix::fs::symlink(w.project.join("mod"), w.project.join("alias")).unwrap();
        let msg = message(w.install(console, "p", &[copy("leaf", "alias", "~/leaf")]));
        assert!(msg.contains("symlink"), "{msg}");
    }

    #[test]
    fn an_unresolved_install_blocks_absent_names_beside_it() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::MetadataExt as _;
        let w = world("pending_sibling");
        std::fs::create_dir_all(w.home.join("x")).unwrap();
        let key = w.home.join("x/a").to_str().unwrap().to_owned();
        let mut record = registry::Record::new(&key, None);
        // A prepared install whose container is gone stays unresolved.
        record.pending = Some(registry::Pending::Prepared {
            container: format!("{}{}", registry::CONTAINER_PREFIX, "e".repeat(32)),
            id: DirId { dev: 0, ino: 0 },
            prior: None,
            staged: Owner {
                project: "p".into(),
                step: "a".into(),
                fingerprint: "0".repeat(64),
            },
            displaced: None,
        });
        let meta = std::fs::metadata(w.home.join("x")).unwrap();
        record.parent = Some(DirId {
            dev: meta.dev(),
            ino: meta.ino(),
        });
        w.home().registry.store(console, &record).unwrap();
        let msg = message(w.install(console, "p", &[copy("b", "mod", "~/x/b")]));
        assert!(msg.contains("may be another spelling"), "{msg}");
        // A missing parent created beside it is a name in that slot too.
        let msg = message(w.install(console, "p", &[copy("b", "mod", "~/x/new/b")]));
        assert!(msg.contains("may be another spelling"), "{msg}");
        assert!(!w.home.join("x/new").exists());
        w.install(console, "p", &[copy("b", "mod", "~/y/b")])
            .unwrap();
    }

    #[test]
    fn on_a_case_folding_directory_another_spelling_of_a_managed_destination_is_refused() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::MetadataExt as _;
        if !userns::inside(
            module_path!(),
            "on_a_case_folding_directory_another_spelling_of_a_managed_destination_is_refused",
        ) {
            return;
        }
        let w = world("casefold");
        let cf = w.home.join("cf");
        std::fs::create_dir_all(&cf).unwrap();
        if let Err(e) = userns::tmpfs(&cf, "casefold") {
            userns::skip(
                "case folding",
                &format!("this kernel's tmpfs has no casefold option: {e}"),
            );
            return;
        }
        let d = cf.join("d");
        std::fs::create_dir(&d).unwrap();
        userns::casefold(&d).unwrap();
        w.install(console, "p", &[copy("a", "mod", "~/cf/d/Skill")])
            .unwrap();
        assert_eq!(
            std::fs::metadata(d.join("Skill")).unwrap().ino(),
            std::fs::metadata(d.join("skill")).unwrap().ino(),
            "the directory folds the two spellings together"
        );
        let msg = message(w.install(console, "p", &[copy("b", "mod", "~/cf/d/skill")]));
        assert!(
            msg.contains("aliases or nests with the managed destination"),
            "{msg}"
        );
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
    }

    #[test]
    fn a_destination_with_a_staging_name_is_refused() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("reserved_name");
        let msg = message(w.install(console, "p", &[copy("m", "mod", "~/.brokkr-install-x")]));
        assert!(msg.contains("reserves for its staging"), "{msg}");
    }

    #[test]
    fn an_unreadable_registry_file_refuses_copy_steps_only() {
        let console = &crate::output::ConsoleSession::new();
        let w = world("broken_registry");
        std::fs::create_dir_all(w.home.join("state/install")).unwrap();
        std::fs::write(w.home.join("state/install/0000.json"), "{").unwrap();
        let msg = message(w.install(console, "p", &[copy("mod", "mod", "~/m")]));
        assert!(msg.contains("cannot be read whole"), "{msg}");
        w.install(console, "p", &[]).unwrap();
    }
}
