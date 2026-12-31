//! One parsed view of a checkout's porcelain status, with named answers for
//! the different questions callers ask about its changes.
//!
//! One NUL-safe `git status --porcelain=v1 -z` parse answers measurement
//! cleanliness, install's stamp, worktree reuse and deletion, check's
//! prose-only test and its unstaged diagnostic priority. brokkr's own edits
//! are recognized, not counted as dirt: toolchain sidecar names come from
//! `toolchain::moved_paths`, and a filtered cargo config is exempt only when
//! its marker verifies it as brokkr's untouched install over an original
//! equal to `HEAD`. Every read but check's recognizes them at the repository
//! root; a measurement or install read also recognizes them and untracked
//! brokkr state in the build directory and (for state) its ancestors,
//! since tree policy edits that directory and it can be a workspace member.
//! Those go by shape, whoever moved the file. Check's shortcut skips the
//! build on the answer, so it excuses only the edits this process holds.
//!
//! Status is streamed record by record and reduced as it arrives, so a dirty
//! listing of any size reaches its policy answer rather than a capture limit.
//! The reduction keeps a fixed amount: a few bits per policy, plus one slot
//! for each name whose exemption needs a filesystem or Git verdict after the
//! read. Only the priority read retains paths, under its own byte budget.

use crate::output::ConsoleSession;
use std::collections::HashSet;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::command::{DEFAULT_PATHSPECS, checkout_root_with_deadline, relative_path};
use super::{ReadDeadline, checkout_root, fold_nul_records, is_ignored, run_read};
use crate::cargo_config_strip::transaction::{Names, verified_original};
use crate::error::{ChildFailureKind, DevError};
use crate::tree_policy::Edit;

/// Charged per retained priority path on top of its name, so the budget also
/// covers the set's own storage.
const PRIORITY_PATH_OVERHEAD: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathClass {
    Source,
    BrokkrStore,
    Prose,
    RootConfig,
    IncludedConfig,
    ApprovedBaseline,
    CargoLock,
    ToolchainOriginal,
    ToolchainSidecar,
}

#[derive(Clone, Copy)]
enum Submodules {
    Configured,
    AllChanges,
}

/// The policies whose dirt a verified brokkr edit can exempt.
#[derive(Clone, Copy)]
enum Policy {
    Measurement,
    Install,
    Reuse,
}

const POLICIES: [Policy; 3] = [Policy::Measurement, Policy::Install, Policy::Reuse];

impl Policy {
    /// Whether one status occurrence of `path` is dirt for this policy, before
    /// any path-keyed exemption is applied.
    fn counts(self, class: PathClass, untracked: bool) -> bool {
        match self {
            Self::Measurement => {
                !(untracked && class == PathClass::BrokkrStore)
                    && !matches!(
                        class,
                        PathClass::Prose
                            | PathClass::RootConfig
                            | PathClass::IncludedConfig
                            | PathClass::ApprovedBaseline
                    )
            }
            Self::Install => !(untracked && class == PathClass::BrokkrStore),
            Self::Reuse => !(untracked && class == PathClass::CargoLock),
        }
    }
}

/// A name whose exemption is decided after the read. Porcelain can list one
/// path more than once (a staged deletion beside an untracked file of the
/// same name), so the slot keeps the first status, which the exemption shape
/// checks, and every occurrence's dirt.
struct Deferred {
    path: PathBuf,
    first: Option<(u8, u8)>,
    dirt: [bool; POLICIES.len()],
}

/// The root-relative places a read recognizes brokkr's tree edits at.
#[derive(Default)]
struct TreeEdits {
    /// Toolchain pins with their sidecars.
    pins: Vec<(PathBuf, PathBuf)>,
    /// Cargo config directories with a config name.
    configs: Vec<(PathBuf, &'static str)>,
}

impl TreeEdits {
    /// Every name tree policy could edit in the repository root, and in the
    /// build directory at `prefix`, which is where it edits.
    fn possible(prefix: &Path) -> Self {
        let mut dirs = vec![Path::new("")];
        if !prefix.as_os_str().is_empty() {
            dirs.push(prefix);
        }
        let mut edits = Self::default();
        for dir in dirs {
            edits.pins.extend(moved_paths_in(dir));
            edits.configs.extend(
                crate::cargo_config_strip::transaction::BASES
                    .into_iter()
                    .map(|base| (dir.join(".cargo"), base)),
            );
        }
        edits
    }

    /// The edits `view` finds in force. One outside the checkout has no
    /// status record there.
    fn held(root: &Path, view: &crate::tree_policy::View) -> std::io::Result<Self> {
        let mut edits = Self::default();
        for edit in view.edits()? {
            match edit {
                Edit::Pin { dir, name, aside } => {
                    if let Ok(dir) = dir.strip_prefix(root) {
                        edits.pins.push((dir.join(name), dir.join(aside)));
                    }
                }
                Edit::Config { dir, base } => {
                    if let Ok(dir) = dir.strip_prefix(root) {
                        edits.configs.push((dir.to_owned(), base));
                    }
                }
            }
        }
        Ok(edits)
    }

    fn names(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.pins
            .iter()
            .flat_map(|(original, sidecar)| [original.clone(), sidecar.clone()])
            .chain(self.configs.iter().flat_map(|(dir, base)| {
                let names = Names::new(dir, base);
                [names.live, names.original]
            }))
    }
}

/// The reduced status for one repository root. Each read runs porcelain once.
pub(crate) struct TreeState {
    root: PathBuf,
    any: bool,
    all_prose: bool,
    /// Dirt from every path outside `deferred`, per policy.
    other: [bool; POLICIES.len()],
    deferred: Vec<Deferred>,
    edits: TreeEdits,
    /// Root-relative directories whose untracked `.brokkr` is brokkr state:
    /// the root, and for a measurement or install read every directory from
    /// the build directory up, any of which can hold the detected
    /// `brokkr.toml`.
    state_dirs: Vec<PathBuf>,
}

pub(crate) struct CheckStatus {
    pub(crate) dirt: crate::scope::Dirt,
    pub(crate) unstaged: Result<HashSet<PathBuf>, DevError>,
}

/// Paths with worktree changes below the scan scope, relative to it.
struct Unstaged {
    prefix: PathBuf,
    paths: HashSet<PathBuf>,
    retained: usize,
    overflowed: bool,
}

impl Unstaged {
    fn retain(&mut self, path: &Path) {
        let Ok(relative) = path.strip_prefix(&self.prefix) else {
            return;
        };
        if self.overflowed || self.paths.contains(relative) {
            return;
        }
        let cost = relative.as_os_str().len() + PRIORITY_PATH_OVERHEAD;
        if self.retained + cost
            > crate::output::child::ChildOptions::DEFAULT
                .capture_cap
                .stdout
        {
            // Keep parsing so a malformed listing or a Git failure still wins.
            self.overflowed = true;
            self.paths = HashSet::new();
            return;
        }
        self.retained += cost;
        self.paths.insert(relative.to_owned());
    }
}

/// The incremental porcelain parser every status read folds records through.
struct Parser {
    state: TreeState,
    included_configs: HashSet<PathBuf>,
    baseline_prefix: Option<PathBuf>,
    /// Keep the edits' worktree changes out of the check verdict, for
    /// [`settle_held_edits`] to judge after the read.
    withhold_edits: bool,
    /// The status of an R or C record whose origin path is the next record.
    origin_of: Option<(u8, u8)>,
    unstaged: Option<Unstaged>,
}

impl Parser {
    fn new(
        root: &Path,
        included_configs: HashSet<PathBuf>,
        baseline_prefix: Option<PathBuf>,
        unstaged_prefix: Option<PathBuf>,
        scope: EditScope,
    ) -> Self {
        let (edits, state_dirs, withhold_edits) = match scope {
            EditScope::Possible(prefix) => (
                TreeEdits::possible(&prefix),
                prefix.ancestors().map(Path::to_owned).collect::<Vec<_>>(),
                false,
            ),
            EditScope::Held(edits) => (edits, vec![PathBuf::new()], true),
        };
        // Only a read by shape can defer the lockfiles: the check verdict
        // withholds every deferred name.
        let lockfiles = state_dirs
            .iter()
            .filter(|_| !withhold_edits)
            .map(|dir| dir.join(crate::worktree_lock::ROOT_LOCKFILE));
        let deferred = edits
            .names()
            .chain(lockfiles)
            .map(|path| Deferred {
                path,
                first: None,
                dirt: [false; POLICIES.len()],
            })
            .collect();
        Self {
            state: TreeState {
                root: root.to_owned(),
                any: false,
                all_prose: true,
                other: [false; POLICIES.len()],
                deferred,
                edits,
                state_dirs,
            },
            included_configs,
            baseline_prefix,
            withhold_edits,
            origin_of: None,
            unstaged: unstaged_prefix.map(|prefix| Unstaged {
                prefix,
                paths: HashSet::new(),
                retained: 0,
                overflowed: false,
            }),
        }
    }

    /// Feed one NUL-terminated record. `None` means invalid porcelain.
    fn record(&mut self, field: &[u8]) -> Option<()> {
        if let Some((index, worktree)) = self.origin_of.take() {
            self.observe(index, worktree, &relative_path(field)?);
            return Some(());
        }
        let [index, worktree, b' ', raw_path @ ..] = field else {
            return None;
        };
        let (index, worktree) = (*index, *worktree);
        if ![index, worktree]
            .into_iter()
            .all(|code| b" MTADRCU?!".contains(&code))
            || (index, worktree) == (b' ', b' ')
        {
            return None;
        }
        self.observe(index, worktree, &relative_path(raw_path)?);
        if index == b'R' || index == b'C' || worktree == b'R' || worktree == b'C' {
            self.origin_of = Some((index, worktree));
        }
        Some(())
    }

    fn observe(&mut self, index: u8, worktree: u8, path: &Path) {
        let class = classify_path(
            path,
            &self.included_configs,
            self.baseline_prefix.as_deref(),
            &self.state,
        );
        let untracked = (index, worktree) == (b'?', b'?');
        let dirt = POLICIES.map(|policy| policy.counts(class, untracked));
        let state = &mut self.state;
        let held = self.withhold_edits && state.deferred.iter().any(|slot| slot.path == path);
        // Tree policy never touches the index, so a staged change is real.
        if !held || !matches!(index, b' ' | b'?') {
            state.any = true;
            state.all_prose &= crate::globs::is_prose_path(path);
        }
        let target = match state.deferred.iter_mut().find(|slot| slot.path == path) {
            Some(slot) => {
                slot.first.get_or_insert((index, worktree));
                &mut slot.dirt
            }
            None => &mut state.other,
        };
        for (seen, now) in target.iter_mut().zip(dirt) {
            *seen |= now;
        }
        if worktree != b' '
            && !held
            && let Some(unstaged) = &mut self.unstaged
        {
            unstaged.retain(path);
        }
    }

    fn finish(self) -> Option<(TreeState, Option<Unstaged>)> {
        self.origin_of
            .is_none()
            .then_some((self.state, self.unstaged))
    }
}

/// Which tree edits a read recognizes, and how.
enum EditScope {
    /// By shape, in the root and at this root-relative build directory.
    Possible(PathBuf),
    /// Exactly these, with their worktree changes left for the caller.
    Held(TreeEdits),
}

// The held directory can differ from the package locating the checkout.
// Outside that checkout only the usual root exemptions apply.
fn edit_prefix(root: &Path, build_root: &Path) -> PathBuf {
    build_root
        .canonicalize()
        .ok()
        .and_then(|dir| dir.strip_prefix(root).ok().map(Path::to_owned))
        .unwrap_or_default()
}

impl TreeState {
    /// Classify the whole checkout and retain diagnostic priority below
    /// `scope` from the same porcelain stream. A priority set over budget
    /// loses ordering only. The classification still sees every record. The
    /// answer is about the checkout without the tree edits `view` sees
    /// through.
    pub(crate) fn read_for_check(
        console: &ConsoleSession,
        scope: &Path,
        view: &crate::tree_policy::View,
    ) -> Result<CheckStatus, DevError> {
        let root = checkout_root(console, scope)?;
        let scope = scope.canonicalize()?;
        let prefix = scope.strip_prefix(&root).map_err(|_| {
            DevError::ContractViolation(format!(
                "Git scan directory {} is outside its checkout {}",
                crate::output::path(&scope),
                crate::output::path(&root)
            ))
        })?;
        let (mut state, mut unstaged) = Self::read_at_root(
            console,
            &root,
            Submodules::Configured,
            &HashSet::new(),
            None,
            ReadDeadline::Standard,
            Some(prefix.to_owned()),
            EditScope::Held(TreeEdits::held(&root, view)?),
        )?;
        for changed in settle_held_edits(console, &state, ReadDeadline::Standard) {
            state.any = true;
            state.all_prose = false;
            if changed.unstaged
                && let Some(unstaged) = &mut unstaged
            {
                unstaged.retain(&changed.path);
            }
        }
        Ok(CheckStatus {
            dirt: state.for_check(),
            unstaged: unstaged_paths(&root, unstaged),
        })
    }

    /// Read the status snapshot with the composed config paths needed by the
    /// measurement policy.
    pub(crate) fn read_for_measurement(
        console: &ConsoleSession,
        root: &Path,
        included_config_files: &[PathBuf],
        approved_baseline_root: Option<&Path>,
    ) -> Option<Self> {
        // Bench and Criterion still use absence as their conservative answer.
        Self::read_measurement_with_deadline(
            console,
            root,
            included_config_files,
            approved_baseline_root,
            ReadDeadline::Standard,
        )
        .ok()
    }

    pub(crate) fn read_measurement_with_deadline(
        console: &ConsoleSession,
        cwd: &Path,
        included_config_files: &[PathBuf],
        approved_baseline_root: Option<&Path>,
        deadline: ReadDeadline,
    ) -> Result<Self, DevError> {
        let root = checkout_root_with_deadline(console, cwd, deadline)?;
        let included_configs: HashSet<PathBuf> = included_config_files
            .iter()
            .filter_map(|path| path.strip_prefix(&root).ok().map(Path::to_owned))
            .collect();
        // Only the resolved sluggrs project root can supply approval files.
        // In the one-level-up layout the files can be outside this checkout.
        let baseline_prefix = approved_baseline_root
            .and_then(|path| path.canonicalize().ok())
            .and_then(|path| path.strip_prefix(&root).ok().map(Path::to_owned));
        // Every measurement caller asks about its build root, the directory
        // tree policy edits, which can be a workspace member below the Git
        // root. Its edits are recognized there as well as at the root. The
        // recognition is by shape and bytes, not by the hold: a lookalike of
        // brokkr's edit leaves the same build, and what the edit changes
        // (compiler, Cargo config) is what a measurement's own record holds.
        // A `.cargo` linked elsewhere is seen by status, if at all, at its
        // target's path and stays dirt.
        let edit_prefix = edit_prefix(&root, cwd);
        Self::read_at_root(
            console,
            &root,
            Submodules::AllChanges,
            &included_configs,
            baseline_prefix.as_deref(),
            deadline,
            None,
            EditScope::Possible(edit_prefix),
        )
        .map(|(state, _)| state)
    }

    /// Read the status snapshot an install's build stamp judges: submodule
    /// changes always shown, whatever git config says about them. `root` must
    /// be the checkout's top level, where porcelain paths are anchored.
    pub(crate) fn read_for_install(
        console: &ConsoleSession,
        root: &Path,
        build_root: &Path,
    ) -> Result<Self, DevError> {
        Self::read_at_root(
            console,
            root,
            Submodules::AllChanges,
            &HashSet::new(),
            None,
            ReadDeadline::Standard,
            None,
            EditScope::Possible(edit_prefix(root, build_root)),
        )
        .map(|(state, _)| state)
    }

    /// A worktree decision requires status for that checkout itself. A stale
    /// directory inside some other checkout cannot borrow its parent's status.
    /// `build` is the checkout-relative directory cargo runs in, empty for the
    /// root or for a question about deletion.
    pub(crate) fn read_worktree(
        console: &ConsoleSession,
        path: &Path,
        build: &Path,
    ) -> Result<Self, DevError> {
        let root = checkout_root(console, path)?;
        if root != path.canonicalize()? {
            return Err(DevError::Refused(format!(
                "{} is not a Git checkout root",
                crate::output::path(path)
            )));
        }
        Self::read_at_root(
            console,
            &root,
            Submodules::AllChanges,
            &HashSet::new(),
            None,
            ReadDeadline::Standard,
            None,
            EditScope::Possible(build.to_owned()),
        )
        .map(|(state, _)| state)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "All filters are supplied by the callers that own their scope."
    )]
    fn read_at_root(
        console: &ConsoleSession,
        root: &Path,
        submodules: Submodules,
        included_configs: &HashSet<PathBuf>,
        baseline_prefix: Option<&Path>,
        deadline: ReadDeadline,
        unstaged_prefix: Option<PathBuf>,
        edits: EditScope,
    ) -> Result<(Self, Option<Unstaged>), DevError> {
        let message = format!(
            "git status returned invalid porcelain in {}",
            crate::output::path(root)
        );
        let reducer_message = message.clone();
        let parser = fold_nul_records(
            console,
            root,
            "status",
            [
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
            ]
            .into_iter()
            .chain(
                matches!(submodules, Submodules::AllChanges).then_some("--ignore-submodules=none"),
            ),
            &[],
            deadline,
            Parser::new(
                root,
                included_configs.clone(),
                baseline_prefix.map(Path::to_owned),
                unstaged_prefix,
                edits,
            ),
            move |parser: &mut Parser, record| {
                parser
                    .record(record)
                    .ok_or_else(|| DevError::ContractViolation(reducer_message.clone()))
            },
        )
        .map_err(|error| match error {
            // The fold reports a listing cut inside a record the same way.
            DevError::ContractViolation(_) => DevError::ContractViolation(message.clone()),
            error => error,
        })?;
        parser.finish().ok_or(DevError::ContractViolation(message))
    }

    #[cfg(test)]
    fn from_porcelain(
        root: &Path,
        bytes: &[u8],
        included_configs: &HashSet<PathBuf>,
        baseline_prefix: Option<&Path>,
    ) -> Option<Self> {
        parse_porcelain_z(
            root,
            bytes,
            included_configs,
            baseline_prefix,
            None,
            Path::new(""),
        )
        .map(|(state, _)| state)
    }

    /// Check's shortcut considers every path, including brokkr state and
    /// config. Measurement and record exemptions do not certify a prose edit.
    pub(crate) fn for_check(&self) -> crate::scope::Dirt {
        if !self.any {
            crate::scope::Dirt::Clean
        } else if self.all_prose {
            crate::scope::Dirt::ProseOnly
        } else {
            crate::scope::Dirt::Code
        }
    }

    #[cfg(test)]
    pub(crate) fn check_status(bytes: &[u8]) -> (crate::scope::Dirt, Option<HashSet<PathBuf>>) {
        parse_porcelain_z(
            Path::new("."),
            bytes,
            &HashSet::new(),
            None,
            Some(PathBuf::new()),
            Path::new(""),
        )
        .map(|(state, unstaged)| {
            (
                state.for_check(),
                unstaged_paths(Path::new("."), unstaged).ok(),
            )
        })
        .unwrap_or((crate::scope::Dirt::Unknown, None))
    }

    /// Whether this policy has dirt outside the paths `exempt` names.
    fn dirty(&self, policy: Policy, exempt: &HashSet<PathBuf>) -> bool {
        let at = policy as usize;
        self.other[at]
            || self
                .deferred
                .iter()
                .any(|slot| slot.dirt[at] && !exempt.contains(&slot.path))
    }

    /// Whether a source or build-input change would make a commit hash
    /// misdescribe the measurement. Documentation, untracked brokkr state,
    /// project config, approved visual baselines, and brokkr's own
    /// locked-window tree edits over unchanged committed files (a moved
    /// toolchain pin, a filtered cargo config) are exempt.
    pub(crate) fn for_measurement(&self, console: &ConsoleSession) -> bool {
        self.for_measurement_with_deadline(console, ReadDeadline::Standard)
    }

    pub(crate) fn for_measurement_with_deadline(
        &self,
        console: &ConsoleSession,
        deadline: ReadDeadline,
    ) -> bool {
        let tree_edits = brokkr_tree_edits(console, self, deadline);
        self.dirty(Policy::Measurement, &tree_edits)
    }

    /// Whether an installed binary's build stamp must say the tree was dirty.
    /// Prose and project config count; brokkr state is exempt only while
    /// untracked, since a tracked file under `.brokkr` can be a build input. The
    /// verified locked-window edits stay exempt, since they are the
    /// project's configured install policy at this commit.
    pub(crate) fn for_install(&self, console: &ConsoleSession) -> bool {
        let tree_edits = brokkr_tree_edits(console, self, ReadDeadline::Standard);
        self.dirty(Policy::Install, &tree_edits)
    }

    /// Whether a persistent worktree contains anything that makes reusing it
    /// under its commit unsafe. An unchanged moved pin can be restored. An
    /// untracked lockfile in the root or the build directory can be regenerated
    /// or overwritten by the seeder.
    /// Existing slots have no ownership marker for Cargo.lock. Reuse can
    /// accept a generated file here, then let the seeder check its type.
    /// That acceptance grants no authority to discard the file.
    pub(crate) fn for_reuse(&self, console: &ConsoleSession) -> bool {
        let toolchain_moves = unchanged_toolchain_moves(console, self, ReadDeadline::Standard);
        self.dirty(Policy::Reuse, &toolchain_moves)
    }

    /// The tracked lockfiles whose content was changed and not staged, in the
    /// build directory or above it, when nothing else makes reuse unsafe.
    /// Empty otherwise. A link, a changed mode or a changed type is no content
    /// change, and counts as something else.
    pub(crate) fn restorable_lockfiles(&self, console: &ConsoleSession) -> Vec<PathBuf> {
        let deadline = ReadDeadline::Standard;
        let changed: Vec<PathBuf> = self
            .state_dirs
            .iter()
            .map(|dir| dir.join(crate::worktree_lock::ROOT_LOCKFILE))
            .filter(|path| {
                entry_status(&self.deferred, path) == Some((b' ', b'M'))
                    && keeps_head_mode(console, &self.root, path, deadline)
            })
            .collect();
        let mut exempt = unchanged_toolchain_moves(console, self, deadline);
        exempt.extend(changed.iter().cloned());
        if self.dirty(Policy::Reuse, &exempt) {
            return Vec::new();
        }
        changed
    }

    /// Whether deleting the checkout could destroy uncommitted work. This is
    /// deliberately the conservative question: every status entry counts.
    /// Status cannot distinguish a seed since rewritten by Cargo from a
    /// hand-edited untracked lockfile, so neither is exempt from retention.
    pub(crate) fn for_deletion(&self) -> bool {
        self.any
    }
}

fn unstaged_paths(root: &Path, unstaged: Option<Unstaged>) -> Result<HashSet<PathBuf>, DevError> {
    let unstaged = unstaged.ok_or_else(|| {
        DevError::Internal("a priority status read kept no unstaged set".to_owned())
    })?;
    if unstaged.overflowed {
        return Err(DevError::ChildFailure {
            program: format!("git status in {}", crate::output::path(root)).into(),
            failure: ChildFailureKind::CaptureLimit {
                stream: "unstaged path",
                limit: crate::output::child::ChildOptions::DEFAULT
                    .capture_cap
                    .stdout,
            },
        });
    }
    Ok(unstaged.paths)
}

/// Drive the record parser over a whole listing held in memory.
#[cfg(test)]
fn parse_porcelain_z(
    root: &Path,
    bytes: &[u8],
    included_configs: &HashSet<PathBuf>,
    baseline_prefix: Option<&Path>,
    unstaged_prefix: Option<PathBuf>,
    edit_prefix: &Path,
) -> Option<(TreeState, Option<Unstaged>)> {
    let mut parser = Parser::new(
        root,
        included_configs.clone(),
        baseline_prefix.map(Path::to_owned),
        unstaged_prefix,
        EditScope::Possible(edit_prefix.to_owned()),
    );
    if !bytes.is_empty() {
        for field in bytes.strip_suffix(b"\0")?.split(|byte| *byte == 0) {
            parser.record(field)?;
        }
    }
    parser.finish()
}

fn is_brokkr_store(path: &Path) -> bool {
    path.components()
        .next()
        .is_some_and(|component| component.as_os_str() == crate::clean::layout::PROJECT_STATE_DIR)
}

fn classify_path(
    path: &Path,
    included_configs: &HashSet<PathBuf>,
    baseline_prefix: Option<&Path>,
    state: &TreeState,
) -> PathClass {
    if is_toolchain_original(path) {
        PathClass::ToolchainOriginal
    } else if is_toolchain_sidecar(path) {
        PathClass::ToolchainSidecar
    } else if path.file_name() == Some(crate::worktree_lock::ROOT_LOCKFILE.as_ref())
        // The root and the build directory, where the seeder writes.
        && [state.state_dirs.first(), state.state_dirs.last()]
            .into_iter()
            .flatten()
            .any(|dir| path.parent() == Some(dir))
    {
        PathClass::CargoLock
    } else if path == Path::new("brokkr.toml") {
        PathClass::RootConfig
    } else if included_configs.contains(path) {
        PathClass::IncludedConfig
    } else if state
        .state_dirs
        .iter()
        .any(|dir| path.strip_prefix(dir).is_ok_and(is_brokkr_store))
    {
        PathClass::BrokkrStore
    } else if crate::globs::is_prose_path(path) {
        PathClass::Prose
    } else if baseline_prefix
        .and_then(|prefix| path.strip_prefix(prefix).ok())
        .is_some_and(crate::sluggrs::cmd::is_approved_baseline)
    {
        PathClass::ApprovedBaseline
    } else {
        PathClass::Source
    }
}

fn is_toolchain_original(path: &Path) -> bool {
    crate::toolchain::moved_paths().any(|(original, _)| path == Path::new(original))
}

fn is_toolchain_sidecar(path: &Path) -> bool {
    crate::toolchain::moved_paths().any(|(_, sidecar)| path == sidecar.as_path())
}

/// Every path brokkr's locked-window tree edits account for.
fn brokkr_tree_edits(
    console: &ConsoleSession,
    state: &TreeState,
    deadline: ReadDeadline,
) -> HashSet<PathBuf> {
    let mut paths = unchanged_toolchain_moves(console, state, deadline);
    paths.extend(unchanged_cargo_config_strips(console, state, deadline));
    paths
}

/// The toolchain pin names and their sidecars in root-relative `dir`.
fn moved_paths_in(dir: &Path) -> impl Iterator<Item = (PathBuf, PathBuf)> + '_ {
    crate::toolchain::moved_paths()
        .map(|(original, sidecar)| (dir.join(original), dir.join(sidecar)))
}

/// The mode and bytes Git would record for a file: a link's own target, and
/// nothing for what Git cannot store, which is never opened for reading.
fn as_git_blob(path: &Path) -> Option<(&'static str, Vec<u8>)> {
    let meta = path.symlink_metadata().ok()?;
    if meta.is_symlink() {
        let target = std::fs::read_link(path).ok()?;
        return Some(("120000", target.into_os_string().into_encoded_bytes()));
    }
    let (mut file, meta) =
        crate::fs_probe::open_regular(path, crate::fs_probe::LeafSymlinks::Reject).ok()??;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some((git_mode(meta.permissions().mode()), bytes))
}

fn git_mode(mode: u32) -> &'static str {
    if mode & 0o100 != 0 {
        "100755"
    } else {
        "100644"
    }
}

/// Compare a moved file with the original's committed bytes and Git mode.
/// Read the blob by object id so a concurrent HEAD change cannot pair one
/// commit's mode with another commit's contents.
fn matches_head_blob(
    console: &ConsoleSession,
    root: &Path,
    original: &Path,
    moved: &Path,
    deadline: ReadDeadline,
) -> bool {
    as_git_blob(&root.join(moved)).is_some_and(|(mode, actual)| {
        matches_head_bytes(console, root, original, mode, &actual, deadline)
    })
}

fn matches_head_bytes(
    console: &ConsoleSession,
    root: &Path,
    original: &Path,
    mode: &str,
    actual: &[u8],
    deadline: ReadDeadline,
) -> bool {
    let args = ["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"];
    listed_object(console, root, "ls-tree HEAD", &args, original, deadline)
        .as_deref()
        .and_then(|listed| listed.strip_prefix(mode)?.strip_prefix(" blob "))
        .is_some_and(|oid| blob_is(console, root, oid, actual, deadline))
}

/// Whether `path` is a regular file in `HEAD` and on disk, of one mode.
fn keeps_head_mode(
    console: &ConsoleSession,
    root: &Path,
    path: &Path,
    deadline: ReadDeadline,
) -> bool {
    let Ok(meta) = root.join(path).symlink_metadata() else {
        return false;
    };
    let args = ["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"];
    meta.is_file()
        && listed_object(console, root, "ls-tree HEAD", &args, path, deadline).is_some_and(
            |listed| {
                listed
                    .strip_prefix(git_mode(meta.permissions().mode()))
                    .is_some_and(|rest| rest.starts_with(" blob "))
            },
        )
}

/// Whether the file stored at `stored` is what the index has for `path`.
fn matches_index(
    console: &ConsoleSession,
    root: &Path,
    path: &Path,
    stored: &Path,
    deadline: ReadDeadline,
) -> bool {
    let args = ["--literal-pathspecs", "ls-files", "--stage", "-z", "--"];
    let Some(listed) = listed_object(console, root, "ls-files --stage", &args, path, deadline)
    else {
        return false;
    };
    as_git_blob(&root.join(stored)).is_some_and(|(mode, actual)| {
        listed
            .strip_prefix(mode)
            .and_then(|rest| rest.strip_prefix(' ')?.strip_suffix(" 0"))
            .is_some_and(|oid| blob_is(console, root, oid, &actual, deadline))
    })
}

/// What a Git listing says of exactly this path, before the tab.
fn listed_object(
    console: &ConsoleSession,
    root: &Path,
    operation: &str,
    args: &[&str],
    path: &Path,
    deadline: ReadDeadline,
) -> Option<String> {
    let args = args
        .iter()
        .map(std::ffi::OsStr::new)
        .chain([path.as_os_str()]);
    let listing = run_read(console, root, operation, args, DEFAULT_PATHSPECS, deadline).ok()?;
    let line = listing.strip_suffix(b"\0")?;
    let tab = line.iter().position(|byte| *byte == b'\t')?;
    if line[tab + 1..] != *path.as_os_str().as_encoded_bytes() {
        return None;
    }
    String::from_utf8(line[..tab].to_vec()).ok()
}

fn blob_is(
    console: &ConsoleSession,
    root: &Path,
    oid: &str,
    actual: &[u8],
    deadline: ReadDeadline,
) -> bool {
    let args = ["cat-file", "blob", oid];
    run_read(console, root, "cat-file blob", args, &[], deadline).is_ok_and(|blob| blob == actual)
}

/// The first status porcelain gave a deferred name. Every name an exemption
/// shape looks up is deferred.
fn entry_status(deferred: &[Deferred], path: &Path) -> Option<(u8, u8)> {
    deferred
        .iter()
        .find(|slot| slot.path == path)
        .and_then(|slot| slot.first)
}

fn untracked_sidecar(
    console: &ConsoleSession,
    root: &Path,
    deferred: &[Deferred],
    path: &Path,
    deadline: ReadDeadline,
) -> bool {
    match entry_status(deferred, path) {
        Some(status) => status == (b'?', b'?'),
        // An ignored sidecar may be absent from porcelain. `check-ignore`
        // excludes tracked paths even if they match an ignore rule.
        None => {
            root.join(path).symlink_metadata().is_ok()
                && is_ignored(console, root, path, deadline).unwrap_or(false)
        }
    }
}

/// A filtered cargo config and its moved original are exempt only in the
/// exact shape brokkr's install leaves: the live file modified in the
/// worktree and nothing else, the original untracked (or ignored, when it is
/// absent from status but present on disk), no transaction scratch beside
/// them, the original's bytes and executable bit equal to HEAD's, and the
/// live file verifying as brokkr's untouched install over that original (its
/// bytes and its mode). Any edit to either file stays dirty.
fn unchanged_cargo_config_strips(
    console: &ConsoleSession,
    state: &TreeState,
    deadline: ReadDeadline,
) -> HashSet<PathBuf> {
    let (root, deferred) = (state.root.as_path(), state.deferred.as_slice());
    let mut unchanged = HashSet::new();
    for (dir, base) in &state.edits.configs {
        let relative = Names::new(dir, base);
        let cargo_dir = root.join(dir);
        if entry_status(deferred, &relative.live) != Some((b' ', b'M'))
            || !untracked_sidecar(console, root, deferred, &relative.original, deadline)
        {
            continue;
        }
        let Some((bytes, mode)) = verified_original(&Names::new(&cargo_dir, base)) else {
            continue;
        };
        let mode = git_mode(mode);
        if matches_head_bytes(console, root, &relative.live, mode, &bytes, deadline) {
            unchanged.insert(relative.live);
            unchanged.insert(relative.original);
        }
    }
    unchanged
}

/// Paths from a toolchain pin and its sidecar are exempt only when the sidecar
/// still contains the committed bytes. A hand edit made during the locked
/// window must remain visible as dirty.
fn unchanged_toolchain_moves(
    console: &ConsoleSession,
    state: &TreeState,
    deadline: ReadDeadline,
) -> HashSet<PathBuf> {
    let (root, deferred) = (state.root.as_path(), state.deferred.as_slice());
    let mut unchanged = HashSet::new();
    for (original, sidecar) in &state.edits.pins {
        if entry_status(deferred, original) == Some((b' ', b'D'))
            && untracked_sidecar(console, root, deferred, sidecar, deadline)
            && matches_head_blob(console, root, original, sidecar, deadline)
        {
            unchanged.insert(original.clone());
            unchanged.insert(sidecar.clone());
        }
    }
    unchanged
}

/// A held edit's file that is not as committed, by the project's name.
struct HeldChange {
    path: PathBuf,
    /// Whether it also differs from the index.
    unstaged: bool,
}

/// The held edits whose files are changed, as Git would say with the edits
/// undone. Everything not shown to be unchanged is listed: porcelain can be
/// silent about a real change, since a new pin leaves no record once it is
/// moved to an ignored sidecar.
fn settle_held_edits(
    console: &ConsoleSession,
    state: &TreeState,
    deadline: ReadDeadline,
) -> Vec<HeldChange> {
    let unchanged = brokkr_tree_edits(console, state, deadline);
    let pins = state.edits.pins.iter().map(|(live, aside)| {
        let recreated = state.root.join(live).symlink_metadata().is_ok();
        let stored = if recreated { live } else { aside };
        (live.clone(), stored.clone(), !recreated)
    });
    let configs = state.edits.configs.iter().map(|(dir, base)| {
        let names = Names::new(dir, base);
        let ours = verified_original(&Names::new(&state.root.join(dir), base)).is_some();
        (names.live, names.original, ours)
    });
    pins.chain(configs)
        .filter(|(live, _, ours)| {
            // Git ignores an untracked file by its own name, which its
            // sidecar need not match. That excuses brokkr's own files at the
            // two names and nothing else.
            !unchanged.contains(live)
                && !(*ours && is_ignored(console, &state.root, live, deadline).unwrap_or(false))
        })
        .map(|(path, stored, _)| HeldChange {
            unstaged: !matches_index(console, &state.root, &path, &stored, deadline),
            path,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::git::run;
    use crate::scope::{Dirt, test_git_tree};

    #[test]
    fn porcelain_requires_complete_records_and_relative_paths() {
        for invalid in [
            b" M no-final-nul.rs".as_slice(),
            b"R  missing-origin.md\0",
            b"?? ../outside.rs\0",
            b"?? /absolute.rs\0",
            b"XX unknown-status.rs\0",
            b"\0",
        ] {
            assert!(
                TreeState::from_porcelain(Path::new("."), invalid, &HashSet::new(), None).is_none()
            );
        }
    }

    #[test]
    fn cleanliness_policies_apply_their_own_exemptions() {
        let console = &crate::output::ConsoleSession::new();
        let includes = [
            PathBuf::from("custom.toml"),
            Path::new(crate::clean::layout::PROJECT_STATE_DIR).join("host.toml"),
        ]
        .into_iter()
        .collect();
        // Columns after porcelain are check, measurement, install, reuse and deletion.
        let cases = [
            (b"".as_slice(), Dirt::Clean, false, false, false, false),
            (
                b" M guide.MD\0 M intro.markdown\0",
                Dirt::ProseOnly,
                false,
                true,
                true,
                true,
            ),
            (
                b" M .brokkr/input.md\0",
                Dirt::ProseOnly,
                true,
                true,
                true,
                true,
            ),
            (
                b"?? .brokkr/report.json\0",
                Dirt::Code,
                false,
                false,
                true,
                true,
            ),
            (
                b" M brokkr.toml\0 M custom.toml\0",
                Dirt::Code,
                false,
                true,
                true,
                true,
            ),
            (
                b" M .brokkr/host.toml\0",
                Dirt::Code,
                false,
                true,
                true,
                true,
            ),
            (b"?? Cargo.lock\0", Dirt::Code, true, true, false, true),
            (b" M Cargo.lock\0", Dirt::Code, true, true, true, true),
            // A staged deletion beside a recreated file keeps reuse unsafe.
            (
                b"D  Cargo.lock\0?? Cargo.lock\0",
                Dirt::Code,
                true,
                true,
                true,
                true,
            ),
            (b"UU src/lib.rs\0", Dirt::Code, true, true, true, true),
        ];
        for (bytes, check, measure, install, reuse, delete) in cases {
            let state = TreeState::from_porcelain(Path::new("."), bytes, &includes, None)
                .expect("valid porcelain fixture");
            let actual = (
                state.for_check(),
                state.for_measurement(console),
                state.for_install(console),
                state.for_reuse(console),
                state.for_deletion(),
            );
            assert_eq!(
                actual,
                (check, measure, install, reuse, delete),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn an_untracked_lockfile_is_excused_where_the_seeder_writes() {
        let console = &crate::output::ConsoleSession::new();
        for (path, dirty) in [
            ("Cargo.lock", false),
            ("a/b/Cargo.lock", false),
            ("a/Cargo.lock", true),
            ("other/Cargo.lock", true),
        ] {
            let (state, _) = parse_porcelain_z(
                Path::new("."),
                format!("?? {path}\0").as_bytes(),
                &HashSet::new(),
                None,
                None,
                Path::new("a/b"),
            )
            .expect("valid porcelain fixture");
            assert_eq!(state.for_reuse(console), dirty, "{path}");
        }
    }

    #[test]
    fn a_deferred_name_listed_twice_keeps_its_first_status() {
        let console = &crate::output::ConsoleSession::new();
        // The toolchain exemption shape checks the first status, so a later
        // untracked listing of the same original cannot mask the deletion.
        let state = TreeState::from_porcelain(
            Path::new("."),
            b"?? rust-toolchain.toml\0 D rust-toolchain.toml\0",
            &HashSet::new(),
            None,
        )
        .expect("valid porcelain fixture");
        assert_eq!(
            entry_status(&state.deferred, Path::new("rust-toolchain.toml")),
            Some((b'?', b'?'))
        );
        assert!(state.for_reuse(console));
    }

    #[test]
    fn a_priority_set_past_its_budget_is_a_capture_limit() {
        let mut listing = Vec::new();
        let name = "x".repeat(4000);
        for at in 0..5000 {
            listing.extend_from_slice(format!("?? {name}{at}.rs\0").as_bytes());
        }
        let (state, unstaged) = parse_porcelain_z(
            Path::new("."),
            &listing,
            &HashSet::new(),
            None,
            Some(PathBuf::new()),
            Path::new(""),
        )
        .expect("valid porcelain fixture");
        assert_eq!(state.for_check(), Dirt::Code);
        assert!(state.for_deletion());
        assert!(matches!(
            unstaged_paths(Path::new("."), unstaged),
            Err(DevError::ChildFailure {
                failure: ChildFailureKind::CaptureLimit { .. },
                ..
            })
        ));
    }

    fn commit(console: &crate::output::ConsoleSession, root: &Path) {
        run(console, root, "add", ["add", "--force", "--all"]).expect("stage fixture");
        run(
            console,
            root,
            "commit",
            [
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "--no-gpg-sign",
                "-m",
                "fixture",
            ],
        )
        .expect("commit fixture");
    }

    #[test]
    fn a_dirty_listing_past_the_capture_limit_reaches_its_verdict() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "git_tree_state", "large_listing");
        std::fs::write(root.join("kept.rs"), b"fn main() {}\n").expect("tracked file");
        commit(console, &root);
        let dir = root.join("untracked");
        std::fs::create_dir(&dir).expect("untracked directory");
        // Long names keep the file count low while the listing passes the
        // capture limit: every record is longer than the stem alone.
        let stem = "n".repeat(240);
        let cap = crate::output::child::ChildOptions::DEFAULT
            .capture_cap
            .stdout;
        let count = cap / stem.len() + 1;
        for at in 0..count {
            std::fs::write(dir.join(format!("{stem}{at}")), b"").expect("untracked file");
        }
        let state =
            TreeState::read_worktree(console, &root, Path::new("")).expect("worktree status");
        assert!(state.for_reuse(console));
        assert!(state.for_deletion());
    }

    #[test]
    fn reuse_verifies_a_moved_toolchain_pin_even_if_ignored() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "git_tree_state", "moved_pin");
        let original = root.join("rust-toolchain.toml");
        let sidecar = root.join("rust-toolchain.toml.brokkr-disabled");
        std::fs::write(&original, b"[toolchain]\nchannel = 'stable'\n").expect("pin");
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o644))
            .expect("non-executable pin");
        std::fs::write(root.join(".gitignore"), b"*.brokkr-disabled\n").expect("ignore sidecar");
        commit(console, &root);

        let state =
            || TreeState::read_worktree(console, &root, Path::new("")).expect("worktree status");
        std::fs::rename(&original, &sidecar).expect("move pin");
        assert!(!state().for_reuse(console));
        assert!(!state().for_measurement(console));
        assert!(!state().for_install(console));
        assert!(state().for_deletion());

        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o755))
            .expect("change mode");
        assert!(state().for_reuse(console));
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644))
            .expect("restore mode");
        std::fs::write(&sidecar, b"changed pin").expect("edit sidecar");
        assert!(state().for_reuse(console));
        assert!(state().for_measurement(console));
        assert!(state().for_install(console));
        std::fs::remove_file(&sidecar).expect("remove sidecar");
        assert!(state().for_reuse(console));
    }

    /// Git reads the pathspec modes from the environment, which only another
    /// process can be given.
    #[test]
    fn a_callers_pathspec_modes_do_not_hide_a_moved_pin() {
        for mode in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            let ran = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "git::tree_state::tests::reuse_verifies_a_moved_toolchain_pin_even_if_ignored",
                    "--nocapture",
                ])
                .env(mode, "1")
                .output()
                .expect("run the test under the mode");
            let stdout = String::from_utf8_lossy(&ran.stdout);
            assert!(
                ran.status.success() && stdout.contains("1 passed"),
                "{mode}: {stdout}{}",
                String::from_utf8_lossy(&ran.stderr)
            );
        }
    }

    /// Tree policy edits the build directory, which can be a member below
    /// the Git root: a measurement read asked about the member recognizes
    /// the moved pin there and the member's untracked brokkr state, and a
    /// read asked about the root does not.
    #[test]
    fn measurement_and_install_recognize_edits_in_the_held_member() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "git_tree_state", "member_pin");
        let member = root.join("crates/m");
        std::fs::create_dir_all(&member).expect("member");
        let sibling = root.join("elsewhere.rs");
        std::fs::write(&sibling, b"original").expect("tracked sibling");
        let original = member.join("rust-toolchain.toml");
        std::fs::write(&original, b"[toolchain]\nchannel = 'stable'\n").expect("pin");
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o644))
            .expect("non-executable pin");
        commit(console, &root);

        std::fs::rename(
            &original,
            member.join("rust-toolchain.toml.brokkr-disabled"),
        )
        .expect("move pin");
        let state = member
            .join(crate::clean::layout::PROJECT_STATE_DIR)
            .join("bench");
        std::fs::create_dir_all(&state).expect("state");
        std::fs::write(state.join("x"), b"").expect("state file");
        let read = |cwd: &Path| {
            TreeState::read_for_measurement(console, cwd, &[], None).expect("measurement status")
        };
        let install_dirty = |build: &Path| {
            TreeState::read_for_install(console, &root, build)
                .expect("install status")
                .for_install(console)
        };
        assert!(!install_dirty(&member));
        assert!(install_dirty(&root));
        std::fs::write(&sibling, b"change").expect("unrelated change");
        assert!(install_dirty(&member));
        std::fs::write(sibling, b"original").expect("restore sibling");
        assert!(!read(&member).for_measurement(console));
        assert!(read(&root).for_measurement(console));
        assert!(
            TreeState::read_worktree(console, &root, Path::new(""))
                .expect("status")
                .for_reuse(console)
        );

        std::fs::write(
            member.join("rust-toolchain.toml.brokkr-disabled"),
            b"edited",
        )
        .expect("edit sidecar");
        assert!(read(&member).for_measurement(console));
        assert!(install_dirty(&member));
    }

    #[test]
    fn commit_state_policies_see_dirt_in_an_ignored_submodule() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "git_tree_state", "ignored_submodule");
        let vendor = root.join("vendor");
        std::fs::create_dir(&vendor).expect("submodule directory");
        run(console, &vendor, "init", ["init", "--quiet", "--template="]).expect("init submodule");
        std::fs::write(vendor.join("file"), b"committed").expect("submodule file");
        commit(console, &vendor);
        std::fs::write(
            root.join(".gitmodules"),
            b"[submodule \"vendor\"]\npath = vendor\nurl = ./vendor\n",
        )
        .expect("register submodule");
        commit(console, &root);
        run(
            console,
            &root,
            "config",
            ["config", "submodule.vendor.ignore", "all"],
        )
        .expect("configure Git status to ignore the submodule");
        std::fs::write(vendor.join("file"), b"working copy edit").expect("edit submodule");

        let view = crate::tree_policy::View::current().expect("tree view");
        let check = TreeState::read_for_check(console, &root, &view).expect("check status");
        let measurement =
            TreeState::read_for_measurement(console, &root, &[], None).expect("measurement status");
        let install = TreeState::read_for_install(console, &root, &root).expect("install status");
        let worktree =
            TreeState::read_worktree(console, &root, Path::new("")).expect("worktree status");
        assert_eq!(check.dirt, Dirt::Clean);
        assert!(measurement.for_measurement(console));
        assert!(install.for_install(console));
        assert!(worktree.for_reuse(console));
        assert!(worktree.for_deletion());
    }
}
