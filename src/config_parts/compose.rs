//! `include = [...]`: one project config composed from several files.
//!
//! A `brokkr.toml` (or any file it includes) may carry a top-level
//! `include = ["../shared/hosts.toml", ...]`. Each path is resolved against the
//! directory of the file naming it, and the included files are folded in
//! *beneath* it: a file's own keys override everything it includes, and a later
//! include overrides an earlier one. Flattened, that is a post-order walk of
//! the include graph, lowest precedence first, with the user-wide config first
//! and the project's `brokkr.toml` last - and folding the files in that order
//! is the whole algorithm.
//!
//! The merge rules, applied key by key:
//! - table + table: merged recursively (a host section split across files),
//!   except a `[cargo_env]` entry's inline table, which the higher layer
//!   replaces whole. In a `[bench.NAME]` table, `script` and `script_file`
//!   are one setting: a layer giving either removes both from the layers
//!   beneath it.
//! - array of tables + array of tables (`[[check]]`, `[[textlint]]`, ...):
//!   joined, lower-precedence entries first, and an entry whose `name` the
//!   higher-precedence side reuses is dropped - a higher layer can redefine
//!   a shared entry to replace it. A bench's `changelog` and `before` are the
//!   exceptions: the layer that sets one replaces it whole, so two histories
//!   never interleave.
//! - anything else: the higher-precedence value replaces the lower one.
//!
//! The composition is resolved here, before any section parser runs, so every
//! section supports inclusion without knowing it exists. The price is that a
//! parser's error names the section, not the file. [`ConfigSources`] tracks
//! which files define every table, so composition can drop an unreferenced
//! `textlint_preset` table that only the user layer defines. It also records
//! which file supplied every other value (an array of tables aside, whose
//! entries join across files, unless it is a bench's `changelog` or `before`), so a
//! bench's script is located and named by the file that set it.
//!
//! Paths *inside* an included file (dataset files, script commands, globs) mean
//! what they mean in `brokkr.toml`: relative to the project root. Only `include`
//! paths and a bench's `script_file` resolve against their own file's
//! directory, because they are the things whose meaning is the file layout: a
//! script file is config split out of the TOML that names it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::output::ConsoleSession;

#[path = "user.rs"]
mod user;

pub use user::ResultsServer;
pub(crate) use user::UserConfigAbsence;
use user::{BuildLimits, refuse_user_only_keys, take_build_limits, take_results_server};
#[cfg(not(test))]
use user::{UserConfigRead, load_user_table};

/// Where each part of a composed config came from.
#[derive(Debug, Clone, Default)]
pub struct ConfigSources {
    /// Every file in the composition, lowest precedence first; the project's
    /// `brokkr.toml` is last when present.
    files: Vec<PathBuf>,
    /// The project's files as they were read, for [`Self::project_unchanged`].
    inputs: Vec<Input>,
    /// Project include files only. The user layer is a composition source but
    /// must not be treated as an in-tree include by dirty-check callers.
    included_files: Vec<PathBuf>,
    /// The directory each file's relative paths resolve against, aligned with
    /// `files`: the canonical parent, as `include` entries use, even where
    /// `files` keeps the root's spelling for messages (a symlinked
    /// `brokkr.toml` resolves beside its target).
    bases: Vec<PathBuf>,
    /// Table path -> the files (indices into `files`) that define it, whether
    /// with a header of their own or implicitly through a sub-table.
    tables: BTreeMap<Vec<String>, BTreeSet<usize>>,
    /// Value path -> the file that supplied the value the composition kept,
    /// for every value that is not a table. A plain array is one value; an
    /// array of tables is not tracked, since its entries join across files,
    /// except one replaced whole (`is_whole_value`), which is one value.
    values: BTreeMap<Vec<String>, usize>,
    /// Inline line maps keyed by the declaring file and bench name.
    inline_lines: BTreeMap<PathBuf, InlineLineMaps>,
    /// The user layer's effective contribution after higher layers shadow
    /// named entries.
    user_layer: Option<UserLayerSources>,
    /// The lookup outcome when no user file was read. Synthetic compositions
    /// leave it unset because they have no ambient user lookup.
    user_config_absence: Option<UserConfigAbsence>,
    /// The composed table itself, as every section is decoded from it. A
    /// script-bench run stores it as the configuration it ran under.
    composed: toml::Table,
}

type InlineLineMaps = BTreeMap<String, Result<crate::bench::script_lines::LineMap, String>>;

/// The user-wide config file and the entries it contributed to the composed
/// config after project layers shadow entries by name.
#[derive(Debug, Clone)]
pub struct UserLayerSources {
    pub path: PathBuf,
    pub textlint: usize,
    pub script_checks: usize,
    /// The names of the `[[script_check]]` entries the user layer
    /// contributed. Disjoint from every project-layer entry's name, since a
    /// project entry reusing a name shadows the user one.
    pub script_check_names: BTreeSet<String>,
    /// The results server its `results_server` names, taken out of the
    /// table before composition so no project layer ever sees it.
    pub results_server: Option<ResultsServer>,
    /// Its limits on builds, taken out in the same way.
    pub build_limits: BuildLimits,
    pub build_env: BTreeSet<String>,
}

/// One project config file as composition read it. Keep the spelling too: an
/// include symlink can move independently of the canonical path used for
/// provenance.
#[derive(Debug, Clone)]
struct Input {
    path: PathBuf,
    canonical: PathBuf,
    content: Content,
}

#[derive(Debug, Clone)]
enum Content {
    /// The bytes on disk, also where composition read a saved original.
    Regular(Vec<u8>),
    /// The device and inode of a FIFO or device, which may supply its text
    /// only once.
    Stream(u64, u64),
}

impl Input {
    fn record(
        path: &Path,
        canonical: PathBuf,
        file: &std::fs::File,
        on_disk: Vec<u8>,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        let content = if meta.is_file() {
            Content::Regular(on_disk)
        } else {
            Content::Stream(meta.dev(), meta.ino())
        };
        Ok(Self {
            path: path.to_owned(),
            canonical,
            content,
        })
    }

    fn unchanged(&self) -> std::io::Result<bool> {
        use std::io::Read as _;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        if self.path.canonicalize()? != self.canonical {
            return Ok(false);
        }
        match &self.content {
            Content::Stream(dev, ino) => {
                // A regular file put in a removed FIFO's place can be given
                // the same inode number.
                let meta = self.path.metadata()?;
                Ok(!meta.is_file() && (meta.dev(), meta.ino()) == (*dev, *ino))
            }
            Content::Regular(on_disk) => {
                // A writer can replace even a regular file with a FIFO
                // between discovery and open. Never wait for it under lock.
                let file = std::fs::File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&self.canonical)?;
                if !file.metadata()?.is_file() {
                    return Ok(false);
                }
                // Compared as bytes, never through a repair: one that began
                // or was undone since is a change to the checkout.
                let mut now = Vec::new();
                file.take(on_disk.len() as u64 + 1).read_to_end(&mut now)?;
                Ok(now == *on_disk)
            }
        }
    }
}

impl ConfigSources {
    /// The same project inputs install rechecks, across a queue restart.
    /// A stream may have no second writer.
    pub(crate) fn install_identity(&self) -> Option<String> {
        use std::os::unix::ffi::OsStrExt as _;
        let mut hash = crate::preflight::digest::Sha256State::new();
        for input in &self.inputs {
            let Content::Regular(bytes) = &input.content else {
                return None;
            };
            for part in [
                input.path.as_os_str().as_bytes(),
                input.canonical.as_os_str().as_bytes(),
                bytes,
            ] {
                hash.update(&(part.len() as u64).to_le_bytes());
                hash.update(part);
            }
        }
        Some(hash.finish().to_string())
    }

    /// Whether the project's `brokkr.toml` and every file it includes are
    /// still the ones this composition read. Any byte counts, because the
    /// files belong to the checkout and a moved checkout is what this detects.
    ///
    /// The user-wide file is left out. No checkout moves it, and none of its
    /// keys reaches a caller that rechecks (`user::USER_CONFIG_KEYS`).
    pub(crate) fn project_unchanged(&self) -> std::io::Result<bool> {
        for input in &self.inputs {
            if !input.unchanged()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The project config's included files, lowest precedence first.
    pub fn included(&self) -> &[PathBuf] {
        &self.included_files
    }

    /// Every file that was read and the directory its relative paths resolve
    /// against. Compositions with equal tables can differ in these.
    pub(crate) fn origins(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().chain(&self.bases).map(PathBuf::as_path)
    }

    /// The composed table every section is decoded from.
    pub fn composed(&self) -> &toml::Table {
        &self.composed
    }

    /// A composition of `table` alone, with no file behind any value: for a
    /// test that decodes a table it wrote.
    #[cfg(test)]
    pub(in crate::config) fn synthetic(table: toml::Table) -> Self {
        Self {
            composed: table,
            ..Self::default()
        }
    }

    /// The user-wide config's effective contribution, if its file was read.
    pub fn user_layer(&self) -> Option<&UserLayerSources> {
        self.user_layer.as_ref()
    }

    pub(crate) fn user_config_absence(&self) -> Option<&UserConfigAbsence> {
        self.user_config_absence.as_ref()
    }

    /// The file that supplied the value at `path`, and the directory a
    /// relative path in it resolves against. `None` for a table, or a path
    /// the composition does not hold.
    pub fn value_origin(&self, path: &[&str]) -> Option<ValueOrigin<'_>> {
        let key: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
        let &idx = self.values.get(&key)?;
        Some(ValueOrigin {
            file: self.files[idx].as_path(),
            base: self.bases[idx].as_path(),
        })
    }

    pub(in crate::config) fn inline_script_lines(
        &self,
        file: &Path,
        bench: &str,
    ) -> Result<crate::bench::script_lines::LineMap, String> {
        self.inline_lines
            .get(file)
            .and_then(|layer| layer.get(bench))
            .cloned()
            .unwrap_or_else(|| Err("the declaring config has no saved line map".into()))
    }

    /// Forget every table and value at or below `prefix`: a higher-precedence
    /// file replaced that value outright.
    fn forget(&mut self, prefix: &[String]) {
        // Component-wise ordering groups the entire subtree at its root.
        fn remove_subtree<T>(map: &mut BTreeMap<Vec<String>, T>, prefix: &[String]) {
            let paths: Vec<_> = map
                .range::<[String], _>((
                    std::ops::Bound::Included(prefix),
                    std::ops::Bound::Unbounded,
                ))
                .take_while(|(path, _)| path.starts_with(prefix))
                .map(|(path, _)| path.clone())
                .collect();
            for path in paths {
                map.remove(&path);
            }
        }
        remove_subtree(&mut self.tables, prefix);
        remove_subtree(&mut self.values, prefix);
    }
}

/// Where one composed value came from: [`ConfigSources::value_origin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueOrigin<'a> {
    /// The config file, spelled as messages show it.
    pub file: &'a Path,
    /// The canonical directory the file's relative paths resolve against.
    pub base: &'a Path,
}

/// Read the user-wide config, `root`, and everything it includes, and fold
/// them into one table. The user file is the lowest-precedence layer.
///
/// `root` is the project's `brokkr.toml`; only it may carry `project`. An
/// include that is missing, unreadable, malformed, part of a cycle, or reached
/// twice is an error - skipping it would silently drop whatever it configured,
/// and a file folded in twice would duplicate its array entries.
pub fn compose(console: &ConsoleSession, root: &Path) -> Result<ConfigSources, DevError> {
    compose_layers(console, Some(root))
}

/// Compose only the user-wide config. Used when a caller needs a normal
/// `DevConfig` in a tree with no project config.
pub fn compose_user_only(console: &ConsoleSession) -> Result<ConfigSources, DevError> {
    compose_layers(console, None)
}

#[cfg(not(test))]
fn compose_layers(
    console: &ConsoleSession,
    root: Option<&Path>,
) -> Result<ConfigSources, DevError> {
    let mut warn = |message: &str| console.startup_warn(message);
    match load_user_table(&mut warn)? {
        UserConfigRead::Loaded(layer) => compose_layers_with(Some(layer), root, &mut warn),
        UserConfigRead::Absent(absence) => {
            let mut sources = compose_layers_with(None, root, &mut warn)?;
            sources.user_config_absence = Some(absence);
            Ok(sources)
        }
    }
}

/// Fixtures omit the ambient user config so the developer's file cannot
/// affect their results. Tests that need a user layer inject it directly.
#[cfg(test)]
fn compose_layers(
    console: &ConsoleSession,
    root: Option<&Path>,
) -> Result<ConfigSources, DevError> {
    compose_layers_with(None, root, &mut |message| console.startup_warn(message))
}

/// [`compose_layers`] with the user layer given rather than read, so tests
/// compose a user layer through the same path production does.
fn compose_layers_with(
    mut user_layer: Option<(PathBuf, toml::Table)>,
    root: Option<&Path>,
    warn: &mut dyn FnMut(&str),
) -> Result<ConfigSources, DevError> {
    let (results_server, build_limits, build_env) = match &mut user_layer {
        Some((path, table)) => (
            take_results_server(table, path)?,
            take_build_limits(table, path)?,
            user::take_build_env(table, path)?,
        ),
        None => (None, BuildLimits::default(), BTreeSet::new()),
    };
    let mut seen = HashSet::new();
    let mut user_base = None;
    if let Some((path, _)) = &user_layer {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| DevError::Config(format!("{}: {e}", crate::output::path(path))))?;
        user_base = Some(
            canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        );
        seen.insert(canonical);
    }

    let mut inputs = Vec::new();
    let mut files = Vec::new();
    let mut bases = Vec::new();
    let mut inline_lines = BTreeMap::new();
    {
        let mut walk = Walk {
            warn,
            inputs: &mut inputs,
            stack: Vec::new(),
            active: HashSet::new(),
            seen,
            out: &mut files,
            bases: &mut bases,
            inline_lines: &mut inline_lines,
        };
        if let Some(root) = root {
            walk.visit(root)?;
        }
    }
    // Checked layer by layer, before merging: a higher layer's table of the
    // same name would otherwise hide a lower layer's refused value.
    refuse_user_only_keys(&files)?;
    let included_files: Vec<PathBuf> = if root.is_some() {
        files
            .iter()
            .take(files.len().saturating_sub(1))
            .map(|(path, _)| path.clone())
            .collect()
    } else {
        Vec::new()
    };
    let has_user_layer = user_layer.is_some();
    let user_sources = user_layer.as_ref().map(|(path, _)| UserLayerSources {
        path: path.clone(),
        textlint: 0,
        script_checks: 0,
        script_check_names: BTreeSet::new(),
        results_server,
        build_limits,
        build_env,
    });
    if let Some(user_layer) = user_layer {
        files.insert(0, user_layer);
        bases.insert(0, user_base.unwrap_or_default());
    }

    let mut sources = ConfigSources {
        inputs,
        included_files,
        bases,
        inline_lines,
        user_layer: user_sources,
        ..ConfigSources::default()
    };
    let mut merged = toml::Table::new();
    for (idx, (path, table)) in files.into_iter().enumerate() {
        sources.files.push(path);
        merge_into(&mut merged, table, idx, &mut Vec::new(), &mut sources);
    }
    if let Some(user) = &mut sources.user_layer
        && let Some(entries) = merged.get("script_check").and_then(toml::Value::as_array)
    {
        user.script_check_names = entries
            .iter()
            .take(user.script_checks)
            .filter_map(entry_name)
            .map(str::to_owned)
            .collect();
    }
    if has_user_layer {
        drop_orphaned_user_presets(&mut merged, &sources);
    }
    sources.composed = merged;
    Ok(sources)
}

/// Test entry points for the config tests outside this module: composition
/// with a user layer given rather than read, and the user layer's reader,
/// parser and key sets. Production code composes only through [`compose`]
/// and [`compose_user_only`], so a user table always passes the allow-list.
#[cfg(test)]
pub(in crate::config) mod fixture {
    use std::path::{Path, PathBuf};

    use super::{ConfigSources, user};
    use crate::error::DevError;

    pub(in crate::config) const USER_ONLY_KEYS: [&str; 4] = user::USER_ONLY_KEYS;
    pub(in crate::config) const USER_CONFIG_KEYS: [&str; 7] = user::USER_CONFIG_KEYS;

    pub(in crate::config) fn compose_layers_with(
        user_layer: Option<(PathBuf, toml::Table)>,
        root: Option<&Path>,
    ) -> Result<ConfigSources, DevError> {
        super::compose_layers_with(user_layer, root, &mut |_| {})
    }

    pub(in crate::config) fn read_user_table(
        path: Option<PathBuf>,
        explicit: bool,
        mut warn: impl FnMut(&str),
    ) -> Result<Option<(PathBuf, toml::Table)>, DevError> {
        user::read_user_table(path, explicit, &mut warn)
    }

    pub(in crate::config) fn parse_user_table(
        text: &str,
        path: &Path,
    ) -> Result<toml::Table, DevError> {
        user::parse_user_table(text, path)
    }

    pub(in crate::config) fn user_config_path_from_override(
        override_path: Option<std::ffi::OsString>,
    ) -> Option<PathBuf> {
        user::user_config_path_from_override(override_path)
    }
}

/// Silently remove `[textlint_preset.*]` tables that only the user layer
/// (file 0) defines and that no composed `[[textlint]]` rule references.
///
/// The user file is shared by every project, and most reference only some of
/// its presets; a project can also orphan one by shadowing its last user rule,
/// the documented opt-out. Neither is fixable from the project tree, so the
/// parser's dead-config check (and any warning) would fire on every command.
/// A preset any project file defines still goes through that check.
fn drop_orphaned_user_presets(merged: &mut toml::Table, sources: &ConfigSources) {
    let mut referenced: HashSet<String> = HashSet::new();
    if let Some(toml::Value::Array(rules)) = merged.get("textlint") {
        for rule in rules {
            match rule.get("preset") {
                Some(toml::Value::String(name)) => {
                    referenced.insert(name.clone());
                }
                Some(toml::Value::Array(names)) => {
                    referenced.extend(names.iter().filter_map(|n| n.as_str().map(str::to_owned)));
                }
                _ => {}
            }
        }
    }
    let Some(toml::Value::Table(presets)) = merged.get_mut("textlint_preset") else {
        return;
    };
    presets.retain(|name, _| {
        let user_only = sources
            .tables
            .get(&vec!["textlint_preset".to_owned(), name.to_owned()])
            .is_some_and(|defs| defs.len() == 1 && defs.contains(&0));
        !user_only || referenced.contains(name)
    });
    if presets.is_empty() {
        merged.remove("textlint_preset");
    }
}

/// One opened config file's text, and the bytes on disk. The two differ only
/// where a gremlin repair of the file was cut short: its saved original then
/// stands in for it. Nothing is written, since this runs before any lock and
/// in commands that may not write. The warning names the file and the backup,
/// because the file can be one that no check of this checkout scans.
fn read_layer(
    file: &std::fs::File,
    shown: &Path,
    warn: &mut dyn FnMut(&str),
) -> std::io::Result<(String, Vec<u8>)> {
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        crate::restart::disable();
    }
    let read = crate::scope::read_repairable_text(file)?;
    let Some(unfinished) = read.unfinished else {
        let on_disk = read.text.clone().into_bytes();
        return Ok((read.text, on_disk));
    };
    warn(&format!(
        "{} holds an unfinished gremlin repair, so its original was read from {}. \
         `brokkr check` finishes the repair in a checkout whose gremlins phase scans the file.",
        crate::output::path(shown),
        crate::output::path(&unfinished.backup)
    ));
    Ok((read.text, unfinished.on_disk))
}

/// Locate a decoder error without quoting its message or the TOML source.
fn toml_syntax_error(text: &str, error: &toml::de::Error) -> String {
    let location = error
        .span()
        .and_then(|span| text.as_bytes().get(..span.start))
        .map_or_else(String::new, |before| {
            let line = before.iter().filter(|&&byte| byte == b'\n').count() + 1;
            format!(" at line {line}")
        });
    format!("invalid TOML{location}")
}

/// Depth-first walk of the include graph, collecting files in post-order.
///
/// The walk keeps its own work stack rather than recursing, so a long
/// acyclic chain of distinct files is bounded by memory, not by the thread's
/// stack. No depth budget applies: a chain that loads today must keep
/// loading, and any number would be arbitrary.
struct Walk<'a> {
    warn: &'a mut dyn FnMut(&str),
    inputs: &'a mut Vec<Input>,
    /// Canonical paths of the files currently being expanded, outermost
    /// first, for the cycle message.
    stack: Vec<PathBuf>,
    /// The same paths as a set, for the cycle check.
    active: HashSet<PathBuf>,
    /// Canonical paths of every file reached so far.
    seen: HashSet<PathBuf>,
    out: &'a mut Vec<(PathBuf, toml::Table)>,
    /// Each collected file's canonical directory, aligned with `out`.
    bases: &'a mut Vec<PathBuf>,
    inline_lines: &'a mut BTreeMap<PathBuf, InlineLineMaps>,
}

/// One step of [`Walk::visit`]'s work stack.
enum Step {
    /// Read `path`, named by `from`'s `include` (`None` for the root).
    Enter {
        path: PathBuf,
        from: Option<PathBuf>,
    },
    /// Every include of this file is collected; collect the file itself.
    Leave(Read),
}

/// One file as [`Walk::enter`] read it, `include` removed.
struct Read {
    /// The path messages and provenance name it by.
    shown: PathBuf,
    table: toml::Table,
    text: String,
    input: Input,
    /// Its canonical directory, the base its includes resolve against.
    dir: PathBuf,
}

impl Walk<'_> {
    /// Walk the graph rooted at `root`: each file's includes, in order, then
    /// the file.
    fn visit(&mut self, root: &Path) -> Result<(), DevError> {
        let mut steps = vec![Step::Enter {
            path: root.to_path_buf(),
            from: None,
        }];
        while let Some(step) = steps.pop() {
            match step {
                Step::Enter { path, from } => {
                    let (leave, includes) = self.enter(&path, from.as_deref())?;
                    let children: Vec<Step> = includes
                        .into_iter()
                        .map(|inc| Step::Enter {
                            path: leave.dir.join(inc),
                            from: Some(leave.shown.clone()),
                        })
                        .collect();
                    steps.push(Step::Leave(leave));
                    // Popped first-to-last, so the first include is walked first.
                    steps.extend(children.into_iter().rev());
                }
                Step::Leave(Read {
                    shown,
                    table,
                    text,
                    input,
                    dir,
                }) => {
                    if let Some(canonical) = self.stack.pop() {
                        self.active.remove(&canonical);
                    }
                    let lines = crate::bench::script_lines::map_layer(&text, &table);
                    if !lines.is_empty() {
                        self.inline_lines.insert(shown.clone(), lines);
                    }
                    self.inputs.push(input);
                    self.out.push((shown, table));
                    self.bases.push(dir);
                }
            }
        }
        Ok(())
    }

    /// Check and read one file, marking it active: its leave step and the
    /// include strings it names. `from` is the file whose `include` named
    /// `path`; `None` for the root.
    fn enter(&mut self, path: &Path, from: Option<&Path>) -> Result<(Read, Vec<String>), DevError> {
        let named_by = |msg: String| match from {
            Some(f) => DevError::Config(format!(
                "{}: include {}: {msg}",
                crate::output::path(f),
                crate::output::path(path)
            )),
            None => DevError::Config(format!("{}: {msg}", crate::output::path(path))),
        };

        // The root keeps its bare path in messages; an include is recorded
        // canonically, since its spelling depends on who named it. Identity
        // is settled before the file is opened, so a cycle or repeat never
        // opens it twice, and the bytes are read from the canonical path,
        // the one the identity and the include base came from.
        let canonical = std::fs::canonicalize(path).map_err(|e| named_by(e.to_string()))?;
        if self.active.contains(&canonical) {
            let mut chain: Vec<String> = self
                .stack
                .iter()
                .map(|p| crate::output::path(p).to_string())
                .collect();
            chain.push(crate::output::path(&canonical).to_string());
            return Err(named_by(format!("include cycle: {}", chain.join(" -> "))));
        }
        if !self.seen.insert(canonical.clone()) {
            return Err(named_by(
                "included more than once - each file may enter the composition once, \
                 or its [[array]] entries would be counted twice"
                    .into(),
            ));
        }

        // The open blocks like any reader's: a FIFO with a writer loads today,
        // so refusing one would break a working config, and a FIFO with no
        // writer waits for one. The read stops at the first byte no TOML
        // document holds, so a link to an endless device such as /dev/zero
        // refuses instead of filling memory; /dev/null still reads as empty.
        let file = std::fs::File::open(&canonical).map_err(|e| named_by(e.to_string()))?;
        let (text, on_disk) =
            read_layer(&file, path, self.warn).map_err(|e| named_by(e.to_string()))?;

        let input = Input::record(path, canonical.clone(), &file, on_disk)
            .map_err(|e| named_by(e.to_string()))?;
        let shown = if from.is_none() {
            path.to_path_buf()
        } else {
            canonical.clone()
        };
        let at = |msg: &str| named_by(msg.to_owned());
        let mut table: toml::Table =
            toml::from_str(&text).map_err(|e| at(&toml_syntax_error(&text, &e)))?;

        if from.is_some() && table.contains_key("project") {
            return Err(at(
                "'project' belongs in the project's own brokkr.toml, not in an included file",
            ));
        }
        let includes = match table.remove("include") {
            None => Vec::new(),
            Some(toml::Value::Array(items)) => items
                .into_iter()
                .map(|v| match v {
                    toml::Value::String(s) if !s.trim().is_empty() => Ok(s),
                    _ => Err(at("'include' entries must be non-empty path strings")),
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(at("'include' must be an array of paths")),
        };

        let dir = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        self.active.insert(canonical.clone());
        self.stack.push(canonical);
        Ok((
            Read {
                input,
                shown,
                table,
                text,
                dir,
            },
            includes,
        ))
    }
}

/// Fold `overlay` (from file `idx`) into `base` under the rules in the module
/// header, recording provenance as it goes. `path` is the table path of
/// `base`, for [`ConfigSources`].
fn merge_into(
    base: &mut toml::Table,
    overlay: toml::Table,
    idx: usize,
    path: &mut Vec<String>,
    sources: &mut ConfigSources,
) {
    sources.tables.entry(path.clone()).or_default().insert(idx);
    clear_replaced_alternatives(base, &overlay, path, sources);
    for (key, value) in overlay {
        path.push(key.clone());
        let user_count = match (path.as_slice(), &mut sources.user_layer) {
            ([key], Some(user)) if key == "textlint" => Some(&mut user.textlint),
            ([key], Some(user)) if key == "script_check" => Some(&mut user.script_checks),
            _ => None,
        };
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) if !is_atomic(path) => {
                merge_into(b, o, idx, path, sources);
            }
            (Some(toml::Value::Array(b)), toml::Value::Array(o))
                if is_table_array(b) && is_table_array(&o) && !is_whole_value(path) =>
            {
                // Both sides are nonempty table arrays, which never enter
                // the value-origin map. Plain arrays take the replacement
                // branch below, which clears their origin.
                merge_entries(b, o, user_count);
            }
            (previous, value) => {
                if let Some(count) = user_count {
                    *count = if idx == 0 {
                        value.as_array().map_or(0, Vec::len)
                    } else {
                        0
                    };
                }
                if previous.is_some() {
                    sources.forget(path);
                }
                match value {
                    toml::Value::Table(o) => {
                        let mut fresh = toml::Table::new();
                        merge_into(&mut fresh, o, idx, path, sources);
                        base.insert(key, toml::Value::Table(fresh));
                    }
                    other => {
                        // An array of tables may later join entries from
                        // several files, so no one file supplied it.
                        let joinable = !is_whole_value(path)
                            && other.as_array().is_some_and(|items| is_table_array(items));
                        if !joinable {
                            sources.values.insert(path.clone(), idx);
                        }
                        base.insert(key, other);
                    }
                }
            }
        }
        path.pop();
    }
}

/// Keys that are alternatives for one setting: a layer setting any of them
/// replaces whichever the lower layers set. A bench's script is inline
/// (`script`) or a file (`script_file`), so an including file can swap one
/// for the other. The lower alternatives are removed once, before the
/// overlay merges, so an overlay holding both keeps both and the parser
/// refuses it.
fn clear_replaced_alternatives(
    base: &mut toml::Table,
    overlay: &toml::Table,
    path: &mut Vec<String>,
    sources: &mut ConfigSources,
) {
    const SCRIPT: [&str; 2] = ["script", "script_file"];
    let is_bench = matches!(path.as_slice(), [table, _] if table == "bench");
    if !is_bench || !SCRIPT.iter().any(|key| overlay.contains_key(*key)) {
        return;
    }
    for key in SCRIPT {
        if base.remove(key).is_some() {
            path.push(key.to_owned());
            sources.forget(path);
            path.pop();
        }
    }
}

/// A table at `path` that a higher layer replaces whole rather than merging
/// into: a `[cargo_env]` entry. Its table form pairs a command with the path
/// that decides where it applies, and a layer redefining the command must not
/// inherit a guard written for another one.
fn is_atomic(path: &[String]) -> bool {
    matches!(path, [table, _] if table == "cargo_env")
}

/// An array of tables one layer replaces whole rather than joining: a
/// bench's `changelog` or `before`, exactly, so a param of either name is
/// untouched. Joined, two layers' `before` entries would describe one
/// history neither file states.
fn is_whole_value(path: &[String]) -> bool {
    matches!(path, [table, _, key] if table == "bench" && (key == "changelog" || key == "before"))
}

/// An array whose every element is a table - a TOML `[[array]]`. An empty
/// array is not one: nothing about it says what it would hold.
fn is_table_array(items: &[toml::Value]) -> bool {
    !items.is_empty() && items.iter().all(toml::Value::is_table)
}

/// The `name` of an array entry, when it has one.
fn entry_name(item: &toml::Value) -> Option<&str> {
    item.get("name").and_then(toml::Value::as_str)
}

/// Append `overlay` to `base`, dropping every `base` entry whose name an
/// `overlay` entry reuses. Unnamed entries always survive.
fn merge_entries(
    base: &mut Vec<toml::Value>,
    overlay: Vec<toml::Value>,
    user_count: Option<&mut usize>,
) {
    let taken: HashSet<String> = overlay
        .iter()
        .filter_map(entry_name)
        .map(str::to_owned)
        .collect();
    // The fold appends every project layer, so surviving user entries
    // always form a prefix. Count that prefix during the actual retain.
    let user_prefix = user_count.as_deref().copied().unwrap_or(0);
    let mut index = 0;
    let mut kept_users = 0;
    base.retain(|item| {
        let keep = entry_name(item).is_none_or(|n| !taken.contains(n));
        kept_users += usize::from(keep && index < user_prefix);
        index += 1;
        keep
    });
    if let Some(count) = user_count {
        *count = kept_users;
    }
    base.extend(overlay);
}

#[cfg(test)]
mod compose_tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::user::parse_user_table;
    use super::*;

    /// [`super::compose`], with the composed table split out of its
    /// provenance so a test can hold both.
    fn compose(
        console: &ConsoleSession,
        root: &Path,
    ) -> Result<(toml::Table, ConfigSources), DevError> {
        super::compose(console, root).map(|sources| (sources.composed().clone(), sources))
    }

    /// A scratch dir for one test, populated with `(relative path, contents)`.
    fn tree(test_name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = crate::test_scratch::SCRATCH.dir("config_compose", test_name);
        for (rel, text) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    #[test]
    fn install_consumes_each_pipe_once() {
        use std::os::unix::ffi::OsStrExt;
        use std::sync::mpsc;
        use std::thread;

        let dir = tree("install_fifo", &[("brokkr.toml", "include = ['shared']")]);
        let shared = dir.join("shared");
        let name = std::ffi::CString::new(shared.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a live, nul-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let writer = thread::spawn(move || {
                std::fs::write(&shared, "[data]\nx = nan").unwrap();
                shared
            });
            let sources =
                compose_layers_with(None, Some(&dir.join("brokkr.toml")), &mut |_| {}).unwrap();
            let shared = writer.join().unwrap();
            assert!(sources.project_unchanged().unwrap());
            std::fs::remove_file(&shared).unwrap();
            std::fs::write(shared, "").unwrap();
            assert!(!sources.project_unchanged().unwrap());
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
    }

    /// Nothing in the user file reaches an install, so rewriting or removing
    /// it while one waits changes nothing.
    #[test]
    fn a_user_config_edit_leaves_the_project_unchanged() {
        let dir = tree(
            "user_edit",
            &[("brokkr.toml", "project = 'demo'"), ("user", "# mine")],
        );
        let user = dir.join("user");
        let layer = (user.clone(), toml::Table::new());
        let sources =
            compose_layers_with(Some(layer), Some(&dir.join("brokkr.toml")), &mut |_| {}).unwrap();
        std::fs::write(&user, "results_server = 'https://bench.example'").unwrap();
        assert!(sources.project_unchanged().unwrap());
        std::fs::remove_file(user).unwrap();
        assert!(sources.project_unchanged().unwrap());
        std::fs::write(dir.join("brokkr.toml"), "project = 'demo' # edited").unwrap();
        assert!(!sources.project_unchanged().unwrap());
    }

    #[test]
    fn a_file_with_an_unfinished_repair_composes_from_its_original() {
        let dir = tree(
            "unfinished_repair",
            &[
                ("brokkr.toml", "project = 'demo'\ninclude = ['shared']"),
                ("shared", "[h]\ndata = 'a \u{2014} b'\n"),
                (
                    "user",
                    "[[script_check]]\nname = 'mine' # a \u{2014} b\ncommand = 'true'\nexpect = 'x'\n",
                ),
            ],
        );
        let (root, shared, user) = (
            dir.join("brokkr.toml"),
            dir.join("shared"),
            dir.join("user"),
        );
        let clean = compose_layers_with(None, Some(&root), &mut |_| {}).unwrap();
        let mut backups = Vec::new();
        for path in [&shared, &user] {
            let fixed = std::fs::read_to_string(path)
                .unwrap()
                .replace('\u{2014}', "-");
            backups.push(crate::scope::leave_unfinished(path, fixed.as_bytes(), 8));
        }
        // The checkout's bytes changed, although it means the same.
        assert!(!clean.project_unchanged().unwrap());

        let mut warnings = Vec::new();
        let mut warn = |message: &str| warnings.push(message.to_owned());
        let layer = user::read_user_table(Some(user.clone()), true, &mut warn).unwrap();
        let sources = compose_layers_with(layer, Some(&root), &mut warn).unwrap();
        assert_eq!(sources.composed()["h"], clean.composed()["h"]);
        assert_eq!(sources.user_layer().unwrap().script_checks, 1);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        for (path, (backup, warning)) in [&user, &shared]
            .into_iter()
            .zip(backups.iter().rev().zip(&warnings))
        {
            assert!(warning.contains(&crate::output::path(path).to_string()));
            assert!(warning.contains(&crate::output::path(backup).to_string()));
        }

        assert!(sources.project_unchanged().unwrap());
        for path in [&shared, &user] {
            crate::scope::recover_repair(path).unwrap();
        }
        assert!(!sources.project_unchanged().unwrap());
        assert!(clean.project_unchanged().unwrap());
    }

    fn err_of(dir: &Path) -> String {
        match compose(
            &crate::output::ConsoleSession::new(),
            &dir.join("brokkr.toml"),
        ) {
            Ok(_) => panic!("composition should fail"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn tables_merge_and_the_including_file_wins() {
        let dir = tree(
            "tables_merge",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"a.toml\"]\n[h]\nport = 2\n",
                ),
                (
                    "a.toml",
                    "[h]\nport = 1\ndata = \"d\"\n[h.datasets.x]\norigin = \"o\"\n",
                ),
            ],
        );
        let (t, _) = compose(
            &crate::output::ConsoleSession::new(),
            &dir.join("brokkr.toml"),
        )
        .unwrap();
        assert_eq!(t["h"]["port"].as_integer(), Some(2));
        assert_eq!(t["h"]["data"].as_str(), Some("d"));
        assert_eq!(t["h"]["datasets"]["x"]["origin"].as_str(), Some("o"));
        assert!(t.get("include").is_none());
    }

    #[test]
    fn a_cargo_env_entry_is_replaced_whole_not_merged() {
        let dir = tree(
            "cargo_env_atomic",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"a.toml\"]\n[cargo_env]\nID = { command = \"new\" }\n",
                ),
                (
                    "a.toml",
                    "[cargo_env]\nID = { command = \"old\", if_exists = \"old.py\" }\nOTHER = \"o\"\n",
                ),
            ],
        );
        let (t, _) = compose(
            &crate::output::ConsoleSession::new(),
            &dir.join("brokkr.toml"),
        )
        .unwrap();
        assert_eq!(t["cargo_env"]["ID"]["command"].as_str(), Some("new"));
        assert!(t["cargo_env"]["ID"].get("if_exists").is_none());
        // The table itself still merges: an entry only one layer names stays.
        assert_eq!(t["cargo_env"]["OTHER"].as_str(), Some("o"));
    }

    #[test]
    fn array_entries_join_and_shadow_by_name() {
        let dir = tree(
            "arrays",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"a.toml\"]\n\
                 [[check]]\nname = \"b\"\nfeatures = [\"local\"]\n\
                 [[check]]\nname = \"c\"\n",
                ),
                (
                    "a.toml",
                    "[[check]]\nname = \"a\"\n[[check]]\nname = \"b\"\nfeatures = [\"shared\"]\n",
                ),
            ],
        );
        let (t, _) = compose(
            &crate::output::ConsoleSession::new(),
            &dir.join("brokkr.toml"),
        )
        .unwrap();
        let checks = t["check"].as_array().unwrap();
        let names: Vec<&str> = checks.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert_eq!(checks[1]["features"][0].as_str(), Some("local"));
    }

    #[test]
    fn nested_includes_resolve_against_their_own_file_and_later_ones_win() {
        let dir = tree(
            "nested",
            &[
                (
                    "proj/brokkr.toml",
                    "project = \"p\"\ninclude = [\"../shared/a.toml\", \"../shared/b.toml\"]\n",
                ),
                (
                    "shared/a.toml",
                    "include = [\"deep/c.toml\"]\n[h]\nport = 1\n",
                ),
                ("shared/b.toml", "[h]\nport = 2\n"),
                ("shared/deep/c.toml", "[h]\nport = 0\ndata = \"c\"\n"),
            ],
        );
        let root = dir.join("proj/brokkr.toml");
        let (t, sources) = compose(&crate::output::ConsoleSession::new(), &root).unwrap();
        assert_eq!(t["h"]["port"].as_integer(), Some(2));
        assert_eq!(t["h"]["data"].as_str(), Some("c"));
        let names: Vec<String> = sources
            .included()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["c.toml", "a.toml", "b.toml"]);
    }

    #[test]
    fn every_value_knows_the_file_that_supplied_it() {
        let dir = tree(
            "values",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"sub/a.toml\"]\n[h]\nport = 2\n",
                ),
                ("sub/a.toml", "[h]\nport = 1\ndata = \"d\"\n[t]\nx = 1\n"),
            ],
        );
        let root = dir.join("brokkr.toml");
        let sub = std::fs::canonicalize(dir.join("sub")).unwrap();
        let (_, s) = compose(&crate::output::ConsoleSession::new(), &root).unwrap();
        let port = s.value_origin(&["h", "port"]).unwrap();
        assert_eq!(port.file, root);
        assert_eq!(port.base, std::fs::canonicalize(&dir).unwrap());
        let data = s.value_origin(&["h", "data"]).unwrap();
        assert_eq!(data.file, sub.join("a.toml"));
        assert_eq!(data.base, sub);
        // A table is not a value, and neither is an array of tables, whose
        // entries may come from several files.
        assert!(s.value_origin(&["h"]).is_none());
        let arrays = tree(
            "values_arrays",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"a.toml\"]\n[[check]]\nname = \"b\"\n",
                ),
                ("a.toml", "[[check]]\nname = \"a\"\n"),
            ],
        );
        let (_, s) = compose(
            &crate::output::ConsoleSession::new(),
            &arrays.join("brokkr.toml"),
        )
        .unwrap();
        assert!(s.value_origin(&["check"]).is_none());

        // A higher layer replacing a table with a value takes the values
        // beneath it along.
        let replaced = tree(
            "values_replaced",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"a.toml\"]\nt = 3\n",
                ),
                ("a.toml", "[t]\nx = 1\n"),
            ],
        );
        let (_, s) = compose(
            &crate::output::ConsoleSession::new(),
            &replaced.join("brokkr.toml"),
        )
        .unwrap();
        assert!(s.value_origin(&["t", "x"]).is_none());
        assert!(s.value_origin(&["t"]).is_some());
    }

    #[test]
    fn a_plain_array_origin_is_cleared_before_table_arrays_join() {
        let dir = tree(
            "plain_array_origin",
            &[
                ("empty.toml", "empty = []\nplain = [1]\n"),
                (
                    "tables.toml",
                    "[[empty]]\nname = \"lower\"\n[[plain]]\nname = \"lower\"\n",
                ),
                (
                    "brokkr.toml",
                    "include = [\"empty.toml\", \"tables.toml\"]\n\
                 [[empty]]\nname = \"upper\"\n[[plain]]\nname = \"upper\"\n",
                ),
            ],
        );
        let (merged, sources) = compose(
            &crate::output::ConsoleSession::new(),
            &dir.join("brokkr.toml"),
        )
        .unwrap();
        for key in ["empty", "plain"] {
            assert_eq!(merged[key].as_array().unwrap().len(), 2);
            assert!(sources.value_origin(&[key]).is_none());
        }
    }

    #[test]
    fn a_symlinked_root_resolves_beside_its_target() {
        let dir = tree(
            "symlinked_root",
            &[("shared/config.toml", "project = \"p\"\nx = 1\n")],
        );
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        std::os::unix::fs::symlink(dir.join("shared/config.toml"), dir.join("proj/brokkr.toml"))
            .unwrap();
        let root = dir.join("proj/brokkr.toml");
        let (_, s) = compose(&crate::output::ConsoleSession::new(), &root).unwrap();
        let origin = s.value_origin(&["x"]).unwrap();
        // Shown as spelled, resolved where the file really is.
        assert_eq!(origin.file, root);
        assert_eq!(
            origin.base,
            std::fs::canonicalize(dir.join("shared")).unwrap()
        );
    }

    #[test]
    fn cycles_duplicates_and_project_are_refused() {
        let cycle = tree(
            "cycle",
            &[
                ("brokkr.toml", "project = \"p\"\ninclude = [\"a.toml\"]\n"),
                ("a.toml", "include = [\"brokkr.toml\"]\n"),
            ],
        );
        assert!(err_of(&cycle).contains("include cycle"));

        let twice = tree(
            "twice",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"a.toml\", \"./a.toml\"]\n",
                ),
                ("a.toml", ""),
            ],
        );
        assert!(err_of(&twice).contains("included more than once"));

        let project = tree(
            "project",
            &[
                ("brokkr.toml", "project = \"p\"\ninclude = [\"a.toml\"]\n"),
                ("a.toml", "project = \"q\"\n"),
            ],
        );
        assert!(err_of(&project).contains("'project' belongs"));
    }

    #[test]
    fn a_long_include_chain_loads_without_recursing() {
        // Deep enough to overflow a recursive walk on a test thread's stack.
        const DEPTH: usize = 20_000;
        let dir = crate::test_scratch::SCRATCH.dir("config_compose", "long_chain");
        std::fs::write(
            dir.join("brokkr.toml"),
            "project = \"p\"\ninclude = [\"0.toml\"]\n",
        )
        .unwrap();
        for n in 0..DEPTH {
            let text = if n + 1 == DEPTH {
                "[h]\nport = 7\n".to_owned()
            } else {
                format!("include = [\"{}.toml\"]\n", n + 1)
            };
            std::fs::write(dir.join(format!("{n}.toml")), text).unwrap();
        }
        let (t, _) = compose(
            &crate::output::ConsoleSession::new(),
            &dir.join("brokkr.toml"),
        )
        .unwrap();
        assert_eq!(t["h"]["port"].as_integer(), Some(7));
    }

    #[test]
    fn an_endless_device_include_refuses_and_dev_null_reads_empty() {
        let dir = tree(
            "devices",
            &[(
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"null.toml\"]\n",
            )],
        );
        std::os::unix::fs::symlink("/dev/null", dir.join("null.toml")).unwrap();
        assert!(
            compose(
                &crate::output::ConsoleSession::new(),
                &dir.join("brokkr.toml")
            )
            .is_ok()
        );

        let zero = tree(
            "device_zero",
            &[(
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"zero.toml\"]\n",
            )],
        );
        std::os::unix::fs::symlink("/dev/zero", zero.join("zero.toml")).unwrap();
        assert!(err_of(&zero).contains("NUL byte"));
    }

    #[test]
    fn a_missing_or_malformed_include_is_an_error_naming_the_includer() {
        let missing = tree(
            "missing",
            &[(
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"nope.toml\"]\n",
            )],
        );
        let err = err_of(&missing);
        assert!(
            err.contains("include nope.toml") || err.contains("nope.toml"),
            "{err}"
        );
        assert!(err.contains("brokkr.toml"), "{err}");

        let shape = tree(
            "shape",
            &[("brokkr.toml", "project = \"p\"\ninclude = \"a.toml\"\n")],
        );
        assert!(err_of(&shape).contains("must be an array"));
    }

    #[test]
    fn forgetting_a_subtree_stops_at_component_boundaries() {
        let mut sources = ConfigSources::default();
        let root = vec![String::from("data")];
        let branch = vec![String::from("data"), String::from("a")];
        let mut child = branch.clone();
        child.push(String::from("key"));
        let sibling = vec![String::from("data"), String::from("a.key")];
        sources.tables.insert(root.clone(), BTreeSet::from([0]));
        sources.tables.insert(branch.clone(), BTreeSet::from([0]));
        sources.values.insert(child, 0);
        sources.values.insert(sibling.clone(), 1);

        sources.forget(&branch);
        assert_eq!(
            sources.tables,
            BTreeMap::from([(root, BTreeSet::from([0]))])
        );
        assert_eq!(sources.values, BTreeMap::from([(sibling, 1)]));
    }

    #[test]
    fn malformed_leaf_names_its_direct_includer() {
        for (name, leaf, reason) in [
            ("syntax", "secret = @", "invalid TOML at line 1"),
            ("identity", "project = 'p'", "'project' belongs"),
            ("list", "include = 1", "'include' must be an array"),
            (
                "entry",
                "include = ['']",
                "'include' entries must be non-empty path strings",
            ),
        ] {
            let dir = tree(
                name,
                &[
                    ("brokkr.toml", "project = 'p'\ninclude = ['common.toml']"),
                    ("common.toml", "include = ['bad.toml']"),
                    ("bad.toml", leaf),
                ],
            );
            let error = err_of(&dir);
            assert!(error.contains("common.toml: include "), "{error}");
            assert!(error.contains(&format!("bad.toml: {reason}")), "{error}");
        }
    }

    #[test]
    fn bad_toml_names_the_source_and_line_without_echoing_its_contents() {
        let broken = "# Syntax error fixture\nsecret = \"do-not-echo-this\" trailing\n";
        let root = tree("bad_root_toml", &[("brokkr.toml", broken)]);
        let included = tree(
            "bad_include_toml",
            &[
                (
                    "brokkr.toml",
                    "project = \"p\"\ninclude = [\"included.toml\"]\n",
                ),
                ("included.toml", broken),
            ],
        );
        for (dir, file) in [(root, "brokkr.toml"), (included, "included.toml")] {
            let error = err_of(&dir);
            assert!(
                error.contains(&format!("{file}: invalid TOML at line 2")),
                "{error}",
            );
            assert!(!error.contains("do-not-echo-this"), "{error}");
            assert!(!error.contains("trailing"), "{error}");
        }
    }

    #[test]
    fn composition_keeps_loading_with_unused_or_shadowed_user_presets() {
        let user = r#"
[[textlint]]
name = "shadowed"
pattern = "bad"
message = "from user"
preset = "shadowed-scope"

[textlint_preset.shadowed-scope]
paths = ["*.txt"]

[textlint_preset.unused]
unknown_field = true

[textlint_preset.used]
paths = ["*.md"]
"#;
        let project = r#"
project = "p"

[[textlint]]
name = "shadowed"
pattern = "bad"
message = "from project"
preset = ["used"]
"#;
        let dir = tree(
            "dropped_user_presets",
            &[("user.toml", user), ("brokkr.toml", project)],
        );
        let user_path = dir.join("user.toml");
        let user_layer = parse_user_table(user, &user_path).unwrap();
        let sources = compose_layers_with(
            Some((user_path, user_layer)),
            Some(&dir.join("brokkr.toml")),
            &mut |_| {},
        )
        .unwrap();

        let kept: Vec<&String> = sources
            .composed()
            .get("textlint_preset")
            .and_then(toml::Value::as_table)
            .map(|presets| presets.keys().collect())
            .unwrap_or_default();
        assert_eq!(kept, ["used"]);
        let config = crate::config::parse_dev_config(&sources).unwrap();
        assert_eq!(config.textlint.len(), 1);
        assert_eq!(config.textlint[0].message, "from project");
        assert_eq!(config.textlint[0].paths, ["*.md"]);
    }

    #[test]
    fn load_sees_datasets_from_an_include() {
        let console = &crate::output::ConsoleSession::new();
        let dir = tree(
            "load",
            &[
                (
                    "brokkr.toml",
                    "project = \"pbfhogg\"\ninclude = [\"hosts.toml\"]\n",
                ),
                ("hosts.toml", "[h]\nport = 4000\n"),
            ],
        );
        let (_, cfg, _) = crate::config::load(console, &dir).unwrap();
        assert_eq!(cfg.hosts["h"].port, Some(4000));
    }

    #[test]
    fn composed_user_and_project_rules_share_presets_and_project_shadows_names() {
        let user: toml::Table = toml::from_str(
            "[textlint_preset.user-scope]\npaths = [\"user/**/*.md\"]\n\n\
             [[textlint]]\nname = \"personal\"\npattern = \"!!\"\n\
             message = \"personal\"\npreset = \"project-scope\"\n\n\
             [[textlint]]\nname = \"shared\"\npattern = \"?\"\n\
             paths = [\"user/**/*.md\"]\nmessage = \"user\"\n",
        )
        .unwrap();
        let project: toml::Table = toml::from_str(
            "[textlint_preset.project-scope]\npaths = [\"project/**/*.md\"]\n\n\
             [[textlint]]\nname = \"project-rule\"\npattern = \"##\"\n\
             message = \"project\"\npreset = \"user-scope\"\n\n\
             [[textlint]]\nname = \"shared\"\npattern = \"###\"\n\
             paths = [\"project/**/*.md\"]\nmessage = \"project\"\n",
        )
        .unwrap();

        let mut merged = toml::Table::new();
        let mut sources = ConfigSources::default();
        let mut path = Vec::new();
        merge_into(&mut merged, user, 0, &mut path, &mut sources);
        merge_into(&mut merged, project, 1, &mut path, &mut sources);

        let rules = crate::config::parse_textlint(&merged).unwrap();
        assert_eq!(
            rules.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["personal", "project-rule", "shared",]
        );
        assert_eq!(rules[0].paths, vec!["project/**/*.md".to_owned()]);
        assert_eq!(rules[1].paths, vec!["user/**/*.md".to_owned()]);
        assert_eq!(rules[2].pattern, "###");
    }
}
