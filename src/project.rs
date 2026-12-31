//! Project detection from brokkr.toml at or one level above the working
//! directory.
//!
//! `Project` names the built-in projects, with `Other` for the rest;
//! `Detection` holds the shared and typed project config, and `require()`
//! gates a command to its projects. This module also mints the distinct
//! private `ProjectRoot` and `BuildRoot` types, which `context` requires for
//! measurement, lock and worktree setup, so a stray path can't stand in for
//! either root.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};

use crate::config::{self, ConfigSources, DevConfig, project_config::ProjectConfig};
use crate::error::DevError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Project {
    Pbfhogg,
    Nidhogg,
    Brokkr,
    Litehtml,
    Sluggrs,
    Ratatoskr,
    Saehrimnir,
    Piners,
    Dellingr,
    Mogwai,
    /// Any project not in the hardcoded set. Gets generic command support
    /// (check, run, hotpath, results, env, clean, history).
    Other(String),
}

impl Project {
    /// Built-in project names and their identities. Keep this list as the
    /// single owner of the name-to-variant mapping used by config parsing,
    /// display, help and project-wide checks.
    pub const ALL: &[(&'static str, Self)] = &[
        ("pbfhogg", Self::Pbfhogg),
        ("nidhogg", Self::Nidhogg),
        ("brokkr", Self::Brokkr),
        ("litehtml-rs", Self::Litehtml),
        ("sluggrs", Self::Sluggrs),
        ("ratatoskr", Self::Ratatoskr),
        ("saehrimnir", Self::Saehrimnir),
        ("piners", Self::Piners),
        ("dellingr", Self::Dellingr),
        ("mogwai", Self::Mogwai),
    ];

    pub fn from_builtin_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find_map(|(known, project)| (*known == name).then(|| project.clone()))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Other(name) => name,
            _ => Self::ALL
                .iter()
                .find_map(|(name, project)| (project == self).then_some(*name))
                .unwrap_or("unknown"),
        }
    }

    /// The cargo package name for the project's primary binary.
    /// `None` means single-crate project (no `-p` flag needed).
    /// Ratatoskr is a multi-crate workspace; it returns `None` and relies
    /// on `[test] default_package` in `brokkr.toml` to point `brokkr test`
    /// at the right cargo package.
    pub fn cli_package(&self) -> Option<&'static str> {
        match self {
            Self::Pbfhogg => Some("pbfhogg-cli"),
            Self::Nidhogg => Some("nidhogg"),
            Self::Brokkr
            | Self::Litehtml
            | Self::Sluggrs
            | Self::Ratatoskr
            | Self::Saehrimnir
            | Self::Piners
            | Self::Dellingr
            // A multi-crate workspace with no single binary crate to default to.
            | Self::Mogwai
            | Self::Other(_) => None,
        }
    }
}

impl std::fmt::Display for Project {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The configuration and durable state directory. Only detection constructs it.
#[derive(Debug, Clone)]
pub struct ProjectRoot(PathBuf);
impl ProjectRoot {
    pub fn as_path(&self) -> &Path {
        &self.0
    }
    /// The project's `.brokkr` state, named by its one owner
    /// (`clean::layout::ProjectState`).
    pub(crate) fn state(&self) -> crate::clean::layout::ProjectState {
        crate::clean::layout::ProjectState::new(&self.0)
    }
    pub fn crit_home(&self) -> PathBuf {
        self.state().crit_dir()
    }
}

/// The checkout whose git identity and cargo products a command uses.
/// Its private representation prevents paths from being mistaken for roots.
pub struct BuildRoot {
    checkout: Checkout,
}
enum Checkout {
    Live(PathBuf),
    Worktree(crate::worktree::Worktree),
}
impl BuildRoot {
    fn live(path: PathBuf) -> Self {
        Self {
            checkout: Checkout::Live(path),
        }
    }
    pub fn as_path(&self) -> &Path {
        match &self.checkout {
            Checkout::Live(path) => path,
            Checkout::Worktree(worktree) => &worktree.path,
        }
    }
    pub(crate) fn record_name(&self) -> &str {
        match &self.checkout {
            Checkout::Worktree(wt) => &wt.record_name,
            Checkout::Live(_) => "",
        }
    }
    pub(crate) fn commit(&self) -> &str {
        match &self.checkout {
            Checkout::Worktree(wt) => wt.commit.as_str(),
            Checkout::Live(_) => "",
        }
    }
    pub(crate) fn subject(&self) -> &str {
        match &self.checkout {
            Checkout::Worktree(wt) => &wt.subject,
            Checkout::Live(_) => "",
        }
    }
    /// The Git LFS pointers a `--commit` worktree was admitted with; `None`
    /// for the live checkout, which is not inspected.
    pub(crate) fn lfs_pointers(&self) -> Option<&[crate::worktree_lfs::Pointer]> {
        match &self.checkout {
            Checkout::Worktree(wt) => Some(&wt.lfs_pointers),
            Checkout::Live(_) => None,
        }
    }
    /// The slot admission chose for a `--commit` worktree (the directory
    /// holding the checkout, its sibling links and target link); `None` for
    /// the live checkout.
    pub(crate) fn worktree_slot(&self) -> Option<&Path> {
        match &self.checkout {
            Checkout::Worktree(wt) => wt.checkout.parent(),
            Checkout::Live(_) => None,
        }
    }
    /// Where this checkout's root `Cargo.lock` came from: settled at
    /// admission for a `--commit` worktree, read from the layout for the live
    /// checkout.
    pub(crate) fn lock_source(&self) -> crate::worktree_lock::Source {
        match &self.checkout {
            Checkout::Worktree(wt) => wt.lockfile,
            Checkout::Live(path) => crate::worktree_lock::live(path),
        }
    }
    /// End a run in a `--commit` worktree cut from `live`
    /// ([`crate::worktree::Worktree::restore_lockfiles`]).
    pub(crate) fn restore_lockfiles(&self, console: &ConsoleSession, live: &Self) {
        if let Checkout::Worktree(worktree) = &self.checkout {
            worktree.restore_lockfiles(console, live.as_path());
        }
    }
    pub(crate) fn at_commit(
        &self,
        console: &ConsoleSession,
        lock: &crate::lockfile::LockGuard,
        commit: &str,
        on_cut: impl FnOnce(&crate::lockfile::LockGuard, &Path),
    ) -> Result<Self, DevError> {
        crate::worktree::Worktree::create(console, lock, self.as_path(), commit, on_cut).map(
            |worktree| Self {
                checkout: Checkout::Worktree(worktree),
            },
        )
    }
}

/// The roots of the checkout a test process runs in, for a fixture that needs
/// a hold. Commands take theirs from startup's [`Detection`], or from
/// [`unconfigured_roots`] where it found none.
#[cfg(test)]
pub(crate) fn detect_roots() -> Result<(ProjectRoot, BuildRoot), DevError> {
    let cwd = crate::startup::cwd()?;
    let state = find_config_dir(cwd).unwrap_or_else(|| cwd.to_path_buf());
    Ok((ProjectRoot(state), BuildRoot::live(cwd.to_path_buf())))
}

/// Both roots of a tree where detection found no config. It does not look for
/// one again: a `brokkr.toml` that appears later must not split one command
/// over two state roots.
pub(crate) fn unconfigured_roots() -> Result<(ProjectRoot, BuildRoot), DevError> {
    let cwd = crate::startup::cwd()?.to_path_buf();
    Ok((ProjectRoot(cwd.clone()), BuildRoot::live(cwd)))
}

/// A resolved project: its identity, shared and project-specific config, and
/// the two roots that resolution distinguishes.
///
/// - `project_root` is the directory that holds `brokkr.toml`. It anchors
///   everything brokkr *owns*: the `data/`/`scratch/`/`output/` trees and
///   the `.brokkr/` state directory (artefacts, visual stores, worktree
///   records). Persistent checkouts live in the user state directory.
/// - `build_root` is the working directory, where git and cargo run.
///
/// The two coincide in the common case (`brokkr.toml` in cwd) and differ
/// only when the config was found one level *above* cwd - the layout used
/// to drive a checkout that isn't ours, keeping brokkr's config and state in
/// the parent so the foreign repo stays clean.
pub struct Detection {
    pub project: Project,
    /// Shared host, check, and command settings.
    pub config: DevConfig,
    /// The section parsed for `project`; other projects' sections cannot load.
    pub project_config: ProjectConfig,
    pub project_root: ProjectRoot,
    pub build_root: BuildRoot,
    /// Which files the composed config came from (user layer, includes,
    /// `brokkr.toml`), recorded once at startup so later consumers (`env`,
    /// `crit`'s dirty check) never recompose.
    pub config_sources: ConfigSources,
    /// Keep this command's cargo environment state alive through dispatch
    /// and final status selection. Fixture loads leave it inactive.
    _cargo_env: Option<std::sync::Arc<crate::cargo_env::Invocation>>,
}

/// Locate the `brokkr.toml` governing `cwd`: the file in `cwd` itself, or
/// failing that, in `cwd`'s immediate parent (one level up). Returns the
/// directory the file was found in.
///
/// The search deliberately stops after one level. A deeper walk toward the
/// filesystem root risks silently attaching to an unrelated project's config
/// (a stray `brokkr.toml` in a home directory, or a parent that is itself a
/// brokkr project). One level up is the documented layout for driving a
/// foreign checkout and nothing more.
pub(crate) fn find_config_dir(cwd: &Path) -> Option<PathBuf> {
    // Startup already reports discovery failures. Subsequent root lookups
    // keep the same precedence without repeating its warnings.
    find_config_dir_with(cwd, |_, _| {})
}

fn find_config_dir_with(
    cwd: &Path,
    mut skipped: impl FnMut(PathBuf, std::io::Error),
) -> Option<PathBuf> {
    for dir in std::iter::once(cwd).chain(cwd.parent()) {
        let path = dir.join("brokkr.toml");
        match path.try_exists() {
            Ok(true) => return Some(dir.to_path_buf()),
            Ok(false) => {}
            // Keep the same fallthrough as Path::exists on metadata errors.
            Err(error) => skipped(path, error),
        }
    }
    None
}

/// The checkout can change while install queues. Check discovery even
/// when startup found nothing. Dispatch calls this first thing under the hold,
/// before the original plan's tree policy edits the checkout.
pub(crate) fn verify_install_config(
    cwd: &Path,
    original: Option<(&Path, &ConfigSources)>,
) -> Result<(), DevError> {
    let selected = find_config_dir(cwd);
    if selected.as_deref() == original.map(|(root, _)| root) {
        match original {
            None => return Ok(()),
            Some((_, sources)) => match sources.project_unchanged() {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => {
                    return Err(DevError::Refused(format!(
                        "cannot recheck install config: {error} - run install again"
                    )));
                }
            },
        }
    }
    Err(DevError::Refused(
        "brokkr.toml or a file it includes changed while install waited for the lock - run install again"
            .into(),
    ))
}

/// Detect the project from the `brokkr.toml` governing the working directory
/// (in cwd, or one level up), returning `Ok(None)` when none is found.
///
/// This is the single entry point - `brokkr.toml` is read and parsed exactly
/// once via [`config::load_with_sources`]. Commands that need a config refuse
/// the `None` themselves; others work fine without brokkr-specific config
/// (`check`). A malformed `brokkr.toml` still errors. Metadata failures on
/// candidates skipped during discovery are passed to `skipped`.
pub(crate) fn detect_optional(
    console: &ConsoleSession,
    skipped: impl FnMut(PathBuf, std::io::Error),
) -> Result<Option<Detection>, DevError> {
    let cwd = crate::startup::cwd()
        .map_err(|e| DevError::Config(format!("cannot determine current directory: {e}")))?;
    let Some(config_dir) = find_config_dir_with(cwd, skipped) else {
        return Ok(None);
    };
    let mut detection = Detection::load(console, config_dir, cwd.to_path_buf())?;
    detection._cargo_env = Some(crate::cargo_env::Invocation::activate(
        &detection.config.cargo_env,
    ));
    Ok(Some(detection))
}

impl Detection {
    /// The project whose `brokkr.toml` is in `config_dir`, built from `cwd`:
    /// what [`detect_optional`] finds, without reading the working directory
    /// or activating `[cargo_env]`, so callers can load a fixture project.
    pub(crate) fn load(
        console: &ConsoleSession,
        config_dir: PathBuf,
        cwd: PathBuf,
    ) -> Result<Self, DevError> {
        let (project, mut config, project_config, config_sources) =
            config::load_with_sources(console, &config_dir)?;
        config.expand_root(&cwd);
        Ok(Self {
            project,
            config,
            project_config,
            project_root: ProjectRoot(config_dir),
            build_root: BuildRoot::live(cwd),
            config_sources,
            _cargo_env: None,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{find_config_dir, find_config_dir_with};
    use std::fs;
    use std::os::unix::fs::symlink;

    /// A fresh, empty scratch dir for one test. `test_name` must be unique
    /// within this module - the allocator enforces that.
    fn tmpdir(test_name: &str) -> std::path::PathBuf {
        crate::test_scratch::SCRATCH.dir("project", test_name)
    }

    #[test]
    fn install_rechecks_discovery_and_original_bytes() {
        let root = tmpdir("install_config");
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        let verify = super::verify_install_config;
        verify(&child, None).unwrap();
        let path = root.join("brokkr.toml");
        let plan = "include = ['a']\nproject = 'demo'\n[data]\nmissing = nan\n";
        fs::write(&path, plan).unwrap();
        fs::write(root.join("a"), "[data]\nmissing = 1").unwrap();
        fs::copy(root.join("a"), root.join("b")).unwrap();
        assert!(verify(&child, None).is_err());
        let sources = crate::config::compose(&crate::output::ConsoleSession::new(), &path).unwrap();
        let parent = Some((root.as_path(), &sources));
        verify(&child, parent).unwrap();
        let local = child.join("brokkr.toml");
        fs::write(&local, "project = 'demo'\n[bin]\ninstall_enabled = false").unwrap();
        assert!(verify(&child, None).is_err());
        assert!(verify(&child, parent).is_err());
        fs::remove_file(local).unwrap();
        for edited in [
            plan.replace("'a'", "'b'"),
            plan.replace("nan", "1"),
            format!("{plan}[bin]\ninstall_enabled = false"),
        ] {
            fs::write(&path, edited).unwrap();
            assert!(verify(&child, parent).is_err());
        }
        fs::write(path, plan).unwrap();
        fs::write(root.join("a"), "[data]\nmissing = 2").unwrap();
        assert!(verify(&child, parent).is_err());
    }

    /// `{root}` in every sweep and fixture env map is the build root, the
    /// child checkout under a parent config, not the config directory; the
    /// composed TOML keeps the template.
    #[test]
    fn root_template_expands_to_the_build_root() {
        let parent = tmpdir("root_template");
        fs::write(
            parent.join("brokkr.toml"),
            "project = \"x\"\n\
             [[check]]\nname = \"all\"\nresolve = \"workspace\"\nenv = { A = \"{root}/a\" }\n\
             [[lint_sweep]]\nname = \"win\"\nresolve = \"workspace\"\nenv = { B = \"{root}/b\" }\n\
             [test.profiles.gate]\ncertifies = \"complete\"\nsweeps = [\"all\"]\n\
             env = { C = \"{root}\" }\n\
             [[fixture_lint]]\nname = \"seal\"\npath = \"seal\"\nmanifest = \"seal/expect.toml\"\n\
             [[fixture_lint.variant]]\nname = \"explicit\"\nenv = { D = \"{root}\" }\n",
        )
        .unwrap();
        let child = parent.join("checkout");
        fs::create_dir_all(&child).unwrap();
        let console = &crate::output::ConsoleSession::new();
        let d = super::Detection::load(console, parent.clone(), child.clone()).unwrap();
        let c = child.to_string_lossy();
        assert_eq!(d.config.check[0].env["A"], format!("{c}/a"));
        assert_eq!(d.config.lint_sweeps[0].env["B"], format!("{c}/b"));
        let profile = &d.config.test.as_ref().unwrap().profiles["gate"];
        assert_eq!(profile.env.as_ref().unwrap()["C"], c);
        assert_eq!(d.config.fixture_lints[0].variants[0].env["D"], c);
        let composed = toml::to_string(d.config_sources.composed()).unwrap();
        assert!(composed.contains("{root}/a"), "got: {composed}");
    }

    #[test]
    fn finds_config_in_cwd() {
        let root = tmpdir("in_cwd");
        fs::write(root.join("brokkr.toml"), "project = \"x\"\n").unwrap();
        assert_eq!(find_config_dir(&root), Some(root.clone()));
    }

    #[test]
    fn finds_config_one_level_up() {
        let root = tmpdir("one_up");
        fs::write(root.join("brokkr.toml"), "project = \"x\"\n").unwrap();
        let sub = root.join("someproject");
        fs::create_dir_all(&sub).unwrap();
        // Found in the parent, not the (config-less) subdirectory.
        assert_eq!(find_config_dir(&sub), Some(root));
    }

    #[test]
    fn cwd_wins_over_parent() {
        let root = tmpdir("cwd_wins");
        fs::write(root.join("brokkr.toml"), "project = \"parent\"\n").unwrap();
        let sub = root.join("someproject");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("brokkr.toml"), "project = \"child\"\n").unwrap();
        // The nearer config (in cwd) takes precedence over the parent's.
        assert_eq!(find_config_dir(&sub), Some(sub));
    }

    #[test]
    fn stops_after_one_level() {
        let root = tmpdir("two_up");
        fs::write(root.join("brokkr.toml"), "project = \"x\"\n").unwrap();
        // Two levels down: the config is a grandparent, out of reach.
        let deep = root.join("a").join("b");
        fs::create_dir_all(&deep).unwrap();
        assert_eq!(find_config_dir(&deep), None);
    }

    #[test]
    fn none_when_absent() {
        let root = tmpdir("absent");
        let sub = root.join("someproject");
        fs::create_dir_all(&sub).unwrap();
        let found = find_config_dir_with(&sub, |path, error| {
            panic!("unexpected warning for {path:?} ({error})");
        });
        assert_eq!(found, None);
    }

    #[test]
    fn reports_a_config_symlink_loop_and_falls_back_to_parent() {
        let root = tmpdir("loop_in_cwd");
        fs::write(root.join("brokkr.toml"), "project = \"parent\"\n").unwrap();
        let sub = root.join("someproject");
        fs::create_dir_all(&sub).unwrap();
        let config = sub.join("brokkr.toml");
        symlink("brokkr.toml", &config).unwrap();

        let mut skipped = Vec::new();
        let found = find_config_dir_with(&sub, |path, error| {
            skipped.push((path, error.raw_os_error()));
        });
        assert_eq!(found, Some(root));
        assert_eq!(skipped, vec![(config, Some(libc::ELOOP))]);
    }
}
