//! One parsed view of a checkout's porcelain status, with named answers for
//! the different questions callers ask about its changes.
//!
//! One NUL-safe `git status --porcelain=v1 -z` parse answers measurement
//! cleanliness, install's stamp, worktree reuse and deletion, check's
//! prose-only test and its unstaged diagnostic priority. brokkr's own edits
//! are recognized, not counted as dirt: toolchain sidecar names come from
//! `toolchain::moved_paths`, and a filtered cargo config is exempt only when
//! its v1 marker verifies it as brokkr's untouched install over an original
//! equal to `HEAD`.

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::command::{checkout_root_with_deadline, relative_path};
use super::{ReadDeadline, checkout_root, is_ignored, run_read};
use crate::error::DevError;

#[derive(Debug)]
struct Entry {
    index: u8,
    worktree: u8,
    paths: Vec<ClassifiedPath>,
}

impl Entry {
    fn is_untracked(&self) -> bool {
        (self.index, self.worktree) == (b'?', b'?')
    }
}

#[derive(Debug)]
struct ClassifiedPath {
    path: PathBuf,
    class: PathClass,
}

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

/// The parsed status for one repository root. Each read runs porcelain once.
pub(crate) struct TreeState {
    root: PathBuf,
    entries: Vec<Entry>,
}

impl TreeState {
    /// Read check's status using Git's configured submodule policy. Dirt is
    /// checkout-wide, while priority can be projected into the scan scope.
    pub(crate) fn read_for_check(cwd: &Path) -> Result<Self, DevError> {
        Self::read_at_root(
            &checkout_root(cwd)?,
            Submodules::Configured,
            &HashSet::new(),
            None,
            ReadDeadline::Standard,
        )
    }

    /// Read the status snapshot with the composed config paths needed by the
    /// measurement policy.
    pub(crate) fn read_for_measurement(
        root: &Path,
        included_config_files: &[PathBuf],
        approved_baseline_root: Option<&Path>,
    ) -> Option<Self> {
        // Bench and Criterion still use absence as their conservative answer.
        Self::read_measurement_with_deadline(
            root,
            included_config_files,
            approved_baseline_root,
            ReadDeadline::Standard,
        )
        .ok()
    }

    pub(crate) fn read_measurement_with_deadline(
        cwd: &Path,
        included_config_files: &[PathBuf],
        approved_baseline_root: Option<&Path>,
        deadline: ReadDeadline,
    ) -> Result<Self, DevError> {
        let root = checkout_root_with_deadline(cwd, deadline)?;
        let included_configs: HashSet<PathBuf> = included_config_files
            .iter()
            .filter_map(|path| path.strip_prefix(&root).ok().map(Path::to_owned))
            .collect();
        // Only the resolved sluggrs project root can supply approval files.
        // In the one-level-up layout the files can be outside this checkout.
        let baseline_prefix = approved_baseline_root
            .and_then(|path| path.canonicalize().ok())
            .and_then(|path| path.strip_prefix(&root).ok().map(Path::to_owned));
        Self::read_at_root(
            &root,
            Submodules::AllChanges,
            &included_configs,
            baseline_prefix.as_deref(),
            deadline,
        )
    }

    /// Read the status snapshot an install's build stamp judges: submodule
    /// changes always shown, whatever git config says about them. `root` must
    /// be the checkout's top level, where porcelain paths are anchored.
    pub(crate) fn read_for_install(root: &Path) -> Result<Self, DevError> {
        Self::read_at_root(
            root,
            Submodules::AllChanges,
            &HashSet::new(),
            None,
            ReadDeadline::Standard,
        )
    }

    /// A worktree decision requires status for that checkout itself. A stale
    /// directory inside some other checkout cannot borrow its parent's status.
    pub(crate) fn read_worktree(path: &Path) -> Result<Self, DevError> {
        let root = checkout_root(path)?;
        if root != path.canonicalize()? {
            return Err(DevError::Refused(format!(
                "{} is not a Git checkout root",
                crate::output::path(path)
            )));
        }
        Self::read_at_root(
            &root,
            Submodules::AllChanges,
            &HashSet::new(),
            None,
            ReadDeadline::Standard,
        )
    }

    fn read_at_root(
        root: &Path,
        submodules: Submodules,
        included_configs: &HashSet<PathBuf>,
        baseline_prefix: Option<&Path>,
        deadline: ReadDeadline,
    ) -> Result<Self, DevError> {
        let bytes = run_read(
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
        )?;
        Self::from_porcelain(root, &bytes, included_configs, baseline_prefix).ok_or_else(|| {
            DevError::ContractViolation(format!(
                "git status returned invalid porcelain in {}",
                crate::output::path(root)
            ))
        })
    }

    fn from_porcelain(
        root: &Path,
        bytes: &[u8],
        included_configs: &HashSet<PathBuf>,
        baseline_prefix: Option<&Path>,
    ) -> Option<Self> {
        Some(Self {
            root: root.to_owned(),
            entries: parse_porcelain_z(bytes, included_configs, baseline_prefix)?,
        })
    }

    /// Check's shortcut considers every path, including brokkr state and
    /// config. Measurement and record exemptions do not certify a prose edit.
    pub(crate) fn for_check(&self) -> crate::scope::Dirt {
        if self.entries.is_empty() {
            crate::scope::Dirt::Clean
        } else if self
            .entries
            .iter()
            .flat_map(|entry| &entry.paths)
            .all(|path| crate::globs::is_prose_path(&path.path))
        {
            crate::scope::Dirt::ProseOnly
        } else {
            crate::scope::Dirt::Code
        }
    }

    /// Worktree edits and untracked files are diagnostic priority. Staged-only
    /// entries remain visible to dirt policies but do not get edit priority.
    pub(crate) fn unstaged_files(&self, scope: &Path) -> Result<HashSet<PathBuf>, DevError> {
        let scope = scope.canonicalize()?;
        let prefix = scope.strip_prefix(&self.root).map_err(|_| {
            DevError::ContractViolation(format!(
                "Git scan directory {} is outside its checkout {}",
                crate::output::path(&scope),
                crate::output::path(&self.root)
            ))
        })?;
        Ok(self.unstaged_below(prefix))
    }

    fn unstaged_below(&self, prefix: &Path) -> HashSet<PathBuf> {
        self.entries
            .iter()
            .filter(|entry| entry.worktree != b' ')
            .flat_map(|entry| &entry.paths)
            .filter_map(|path| path.path.strip_prefix(prefix).ok())
            .map(Path::to_owned)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn check_status(bytes: &[u8]) -> (crate::scope::Dirt, Option<HashSet<PathBuf>>) {
        Self::from_porcelain(Path::new("."), bytes, &HashSet::new(), None)
            .map(|state| (state.for_check(), Some(state.unstaged_below(Path::new("")))))
            .unwrap_or((crate::scope::Dirt::Unknown, None))
    }

    /// Whether a source or build-input change would make a commit hash
    /// misdescribe the measurement. Documentation, untracked brokkr state,
    /// project config, approved visual baselines, and brokkr's own
    /// locked-window tree edits over unchanged committed files (a moved
    /// toolchain pin, a filtered cargo config) are exempt.
    pub(crate) fn for_measurement(&self) -> bool {
        self.for_measurement_with_deadline(ReadDeadline::Standard)
    }

    pub(crate) fn for_measurement_with_deadline(&self, deadline: ReadDeadline) -> bool {
        let tree_edits = brokkr_tree_edits(&self.root, &self.entries, deadline);
        self.entries.iter().any(|entry| {
            entry.paths.iter().any(|path| {
                !tree_edits.contains(&path.path)
                    && !(entry.is_untracked() && path.class == PathClass::BrokkrStore)
                    && !matches!(
                        path.class,
                        PathClass::Prose
                            | PathClass::RootConfig
                            | PathClass::IncludedConfig
                            | PathClass::ApprovedBaseline
                    )
            })
        })
    }

    /// Whether an installed binary's build stamp must say the tree was dirty.
    /// Prose and project config count; brokkr state is exempt only while
    /// untracked, since a tracked file under `.brokkr` can be a build input. The
    /// verified locked-window edits stay exempt, since they are the
    /// project's configured install policy at this commit.
    pub(crate) fn for_install(&self) -> bool {
        let tree_edits = brokkr_tree_edits(&self.root, &self.entries, ReadDeadline::Standard);
        self.entries.iter().any(|entry| {
            entry.paths.iter().any(|path| {
                !tree_edits.contains(&path.path)
                    && !(entry.is_untracked() && is_brokkr_store(&path.path))
            })
        })
    }

    /// Whether a persistent worktree contains anything that makes reusing it
    /// under its commit unsafe. An unchanged moved pin can be restored. An
    /// untracked root lockfile can be regenerated or overwritten by the seeder.
    pub(crate) fn for_reuse(&self) -> bool {
        let toolchain_moves =
            unchanged_toolchain_moves(&self.root, &self.entries, ReadDeadline::Standard);
        // Existing slots have no ownership marker for Cargo.lock. Reuse can
        // accept a generated file here, then let the seeder check its type.
        // That acceptance grants no authority to discard the file.
        self.entries.iter().any(|entry| {
            entry.paths.iter().any(|path| {
                !toolchain_moves.contains(&path.path)
                    && !(entry.is_untracked() && path.class == PathClass::CargoLock)
            })
        })
    }

    /// Whether deleting the checkout could destroy uncommitted work. This is
    /// deliberately the conservative question: every status entry counts.
    /// Status cannot distinguish a seed since rewritten by Cargo from a
    /// hand-edited untracked lockfile, so neither is exempt from retention.
    pub(crate) fn for_deletion(&self) -> bool {
        !self.entries.is_empty()
    }
}

fn parse_porcelain_z(
    bytes: &[u8],
    included_configs: &HashSet<PathBuf>,
    baseline_prefix: Option<&Path>,
) -> Option<Vec<Entry>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let mut fields = bytes.strip_suffix(b"\0")?.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    while let Some(field) = fields.next() {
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
        let path = relative_path(raw_path)?;
        let mut paths = vec![ClassifiedPath {
            class: classify_path(&path, included_configs, baseline_prefix),
            path,
        }];
        if index == b'R' || index == b'C' || worktree == b'R' || worktree == b'C' {
            let path = relative_path(fields.next()?)?;
            paths.push(ClassifiedPath {
                class: classify_path(&path, included_configs, baseline_prefix),
                path,
            });
        }
        entries.push(Entry {
            index,
            worktree,
            paths,
        });
    }
    Some(entries)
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
) -> PathClass {
    if is_toolchain_original(path) {
        PathClass::ToolchainOriginal
    } else if is_toolchain_sidecar(path) {
        PathClass::ToolchainSidecar
    } else if path == Path::new(crate::worktree_lock::ROOT_LOCKFILE) {
        PathClass::CargoLock
    } else if path == Path::new("brokkr.toml") {
        PathClass::RootConfig
    } else if included_configs.contains(path) {
        PathClass::IncludedConfig
    } else if is_brokkr_store(path) {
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
fn brokkr_tree_edits(root: &Path, entries: &[Entry], deadline: ReadDeadline) -> HashSet<PathBuf> {
    let mut paths = unchanged_toolchain_moves(root, entries, deadline);
    paths.extend(unchanged_cargo_config_strips(root, entries, deadline));
    paths
}

/// Compare a moved file with the original's committed bytes and Git mode.
/// Read the blob by object id so a concurrent HEAD change cannot pair one
/// commit's mode with another commit's contents.
fn matches_head_blob(root: &Path, original: &Path, moved: &Path, deadline: ReadDeadline) -> bool {
    let moved = root.join(moved);
    let Ok(meta) = moved.symlink_metadata() else {
        return false;
    };
    let (mode, actual) = if meta.is_file() {
        let mode = if meta.permissions().mode() & 0o100 != 0 {
            "100755"
        } else {
            "100644"
        };
        (mode, std::fs::read(&moved))
    } else if meta.is_symlink() {
        let target =
            std::fs::read_link(&moved).map(|path| path.as_os_str().as_encoded_bytes().to_vec());
        ("120000", target)
    } else {
        return false;
    };
    let Ok(actual) = actual else {
        return false;
    };
    matches_head_bytes(root, original, mode, &actual, deadline)
}

fn matches_head_bytes(
    root: &Path,
    original: &Path,
    mode: &str,
    actual: &[u8],
    deadline: ReadDeadline,
) -> bool {
    let Ok(tree) = run_read(
        root,
        "ls-tree HEAD",
        ["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"]
            .map(std::ffi::OsStr::new)
            .into_iter()
            .chain([original.as_os_str()]),
        &[],
        deadline,
    ) else {
        return false;
    };
    let Some((metadata, name)) = tree.strip_suffix(b"\0").and_then(|line| {
        let tab = line.iter().position(|byte| *byte == b'\t')?;
        Some((&line[..tab], &line[tab + 1..]))
    }) else {
        return false;
    };
    if name != original.as_os_str().as_encoded_bytes() {
        return false;
    }
    let Ok(metadata) = std::str::from_utf8(metadata) else {
        return false;
    };
    let prefix = format!("{mode} blob ");
    let Some(oid) = metadata.strip_prefix(&prefix) else {
        return false;
    };
    run_read(
        root,
        "cat-file blob",
        ["cat-file", "blob", oid],
        &[],
        deadline,
    )
    .is_ok_and(|head| head == actual)
}

fn entry_status(entries: &[Entry], path: &Path) -> Option<(u8, u8)> {
    entries
        .iter()
        .find(|entry| entry.paths.iter().any(|candidate| candidate.path == path))
        .map(|entry| (entry.index, entry.worktree))
}

fn untracked_sidecar(root: &Path, entries: &[Entry], path: &Path, deadline: ReadDeadline) -> bool {
    match entry_status(entries, path) {
        Some(status) => status == (b'?', b'?'),
        // An ignored sidecar may be absent from porcelain. `check-ignore`
        // excludes tracked paths even if they match an ignore rule.
        None => {
            root.join(path).symlink_metadata().is_ok()
                && is_ignored(root, path, deadline).unwrap_or(false)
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
    root: &Path,
    entries: &[Entry],
    deadline: ReadDeadline,
) -> HashSet<PathBuf> {
    use crate::cargo_config_strip::transaction::{BASES, Names, verified_original};
    let mut unchanged = HashSet::new();
    let cargo_dir = root.join(".cargo");
    for base in BASES {
        let relative = Names::new(Path::new(".cargo"), base);
        if entry_status(entries, &relative.live) != Some((b' ', b'M'))
            || !untracked_sidecar(root, entries, &relative.original, deadline)
        {
            continue;
        }
        let Some((bytes, mode)) = verified_original(&Names::new(&cargo_dir, base)) else {
            continue;
        };
        let git_mode = if mode & 0o100 != 0 {
            "100755"
        } else {
            "100644"
        };
        if matches_head_bytes(root, &relative.live, git_mode, &bytes, deadline) {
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
    root: &Path,
    entries: &[Entry],
    deadline: ReadDeadline,
) -> HashSet<PathBuf> {
    let mut unchanged = HashSet::new();
    for (name, sidecar) in crate::toolchain::moved_paths() {
        let original = PathBuf::from(name);
        if entry_status(entries, &original) == Some((b' ', b'D'))
            && untracked_sidecar(root, entries, &sidecar, deadline)
            && matches_head_blob(root, &original, &sidecar, deadline)
        {
            unchanged.insert(original);
            unchanged.insert(sidecar);
        }
    }
    unchanged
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
            assert!(parse_porcelain_z(invalid, &HashSet::new(), None).is_none());
        }
    }

    #[test]
    fn cleanliness_policies_apply_their_own_exemptions() {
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
            (b"UU src/lib.rs\0", Dirt::Code, true, true, true, true),
        ];
        for (bytes, check, measure, install, reuse, delete) in cases {
            let state = TreeState::from_porcelain(Path::new("."), bytes, &includes, None)
                .expect("valid porcelain fixture");
            let actual = (
                state.for_check(),
                state.for_measurement(),
                state.for_install(),
                state.for_reuse(),
                state.for_deletion(),
            );
            assert_eq!(
                actual,
                (check, measure, install, reuse, delete),
                "{bytes:?}"
            );
        }
    }

    fn commit(root: &Path) {
        run(root, "add", ["add", "--force", "--all"]).expect("stage fixture");
        run(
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
    fn reuse_verifies_a_moved_toolchain_pin_even_if_ignored() {
        let root = test_git_tree("git_tree_state", "moved_pin");
        let original = root.join("rust-toolchain.toml");
        let sidecar = root.join("rust-toolchain.toml.brokkr-disabled");
        std::fs::write(&original, b"[toolchain]\nchannel = 'stable'\n").expect("pin");
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o644))
            .expect("non-executable pin");
        std::fs::write(root.join(".gitignore"), b"*.brokkr-disabled\n").expect("ignore sidecar");
        commit(&root);

        let state = || TreeState::read_worktree(&root).expect("worktree status");
        std::fs::rename(&original, &sidecar).expect("move pin");
        assert!(!state().for_reuse());
        assert!(!state().for_measurement());
        assert!(!state().for_install());
        assert!(state().for_deletion());

        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o755))
            .expect("change mode");
        assert!(state().for_reuse());
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644))
            .expect("restore mode");
        std::fs::write(&sidecar, b"changed pin").expect("edit sidecar");
        assert!(state().for_reuse());
        assert!(state().for_measurement());
        assert!(state().for_install());
        std::fs::remove_file(&sidecar).expect("remove sidecar");
        assert!(state().for_reuse());
    }

    #[test]
    fn commit_state_policies_see_dirt_in_an_ignored_submodule() {
        let root = test_git_tree("git_tree_state", "ignored_submodule");
        let vendor = root.join("vendor");
        std::fs::create_dir(&vendor).expect("submodule directory");
        run(&vendor, "init", ["init", "--quiet", "--template="]).expect("init submodule");
        std::fs::write(vendor.join("file"), b"committed").expect("submodule file");
        commit(&vendor);
        std::fs::write(
            root.join(".gitmodules"),
            b"[submodule \"vendor\"]\npath = vendor\nurl = ./vendor\n",
        )
        .expect("register submodule");
        commit(&root);
        run(
            &root,
            "config",
            ["config", "submodule.vendor.ignore", "all"],
        )
        .expect("configure Git status to ignore the submodule");
        std::fs::write(vendor.join("file"), b"working copy edit").expect("edit submodule");

        let check = TreeState::read_for_check(&root).expect("check status");
        let measurement =
            TreeState::read_for_measurement(&root, &[], None).expect("measurement status");
        let install = TreeState::read_for_install(&root).expect("install status");
        let worktree = TreeState::read_worktree(&root).expect("worktree status");
        assert_eq!(check.for_check(), Dirt::Clean);
        assert!(measurement.for_measurement());
        assert!(install.for_install());
        assert!(worktree.for_reuse());
        assert!(worktree.for_deletion());
    }
}
