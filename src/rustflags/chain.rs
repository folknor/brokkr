//! Cargo config discovery, include traversal and reusable snapshots.

use super::EffectiveEnv;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Read the exact config documents used for launch reconstruction. Config
/// locations that are absent are ordinary; once Cargo would select a file, a
/// read or TOML error means this snapshot cannot safely omit any settings.
///
/// The walk mirrors cargo's merged loader (1.97 and later), so the snapshot
/// holds what cargo merges, repeats included:
///
/// - the walk starts at the physical path of `build_root` ([`physical_cwd`]),
///   the directory cargo's `current_dir()` reports, which also anchors a
///   relative cargo home;
/// - every ancestor `.cargo` contributes its selected file; the cargo home is
///   skipped only when its directory, canonical or as spelled, is one of the
///   ancestor `.cargo` directories (cargo compares directories, not files);
/// - each root file has its own include set, so a file reached from two roots
///   is read twice, as cargo reads it twice and appends its arrays twice;
/// - an include is the lexically normalized join of the reached path's parent
///   and the include string, never a canonical path: two symlinked spellings of
///   one file are two documents whose relative includes resolve against
///   different directories, exactly as cargo resolves them;
/// - within one root a path reached a second time refuses, cycle or diamond,
///   because cargo's include set is never cleared and cargo fails it too.
///
/// Cargo 1.94 to 1.96 opened the joined include path without normalizing it,
/// so `link/../child.toml` through a symlinked `link` names a different file
/// on those versions; brokkr follows the current loader. The tests pin this
/// loader's behaviour, not a matrix of Cargo versions: the gate runs the one
/// installed Cargo, so older behaviour is stated here rather than tested.
pub(crate) fn read_config_files_under(
    build_root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
    let cwd = physical_cwd(build_root)?;
    let home = cargo_home(&cwd, env)?;
    read_config_files_from(&cwd, &home)
}

/// One read of a Cargo invocation's config chain, for a caller that builds
/// several decisions about one planned invocation (`check`'s `lane_env`): the
/// target, the lint-allow and rustdoc placements and the launch config then
/// come from one observation, so an edit between them cannot give a plan
/// whose parts disagree. Cargo reads the files again when it runs; this
/// bounds brokkr's own disagreement, not Cargo's. A failed read is kept, so
/// each consumer applies its own policy to it: placement falls back to the
/// inert layer, target resolution and launch reconstruction refuse.
#[derive(Debug, Clone)]
pub(crate) struct ConfigChain(Result<Vec<(PathBuf, toml::Table)>, String>);

/// No read at all: a placeholder that refuses every consumer.
impl Default for ConfigChain {
    fn default() -> Self {
        Self(Err("no Cargo config chain was read for this lane".into()))
    }
}

impl ConfigChain {
    pub(crate) fn read(build_root: &Path, env: EffectiveEnv<'_>) -> Self {
        Self(
            read_config_files_under(build_root, env).map_err(|error| match error {
                crate::error::DevError::Config(message) => message,
                other => other.to_string(),
            }),
        )
    }

    pub(crate) fn files(&self) -> Result<&[(PathBuf, toml::Table)], crate::error::DevError> {
        self.0
            .as_deref()
            .map_err(|message| crate::error::DevError::Config(message.clone()))
    }
}

/// The working directory a cargo child launched in `dir` sees: cargo reads
/// `current_dir()`, which is the kernel's physical path, so a symlinked build
/// root walks the ancestors of its target, not of its spelling. A directory
/// that cannot be resolved is one cargo cannot be launched in.
pub(crate) fn physical_cwd(dir: &Path) -> Result<PathBuf, crate::error::DevError> {
    dir.canonicalize().map_err(|error| {
        crate::error::DevError::Config(format!(
            "could not resolve the cargo working directory {}: {error}",
            crate::output::path(dir)
        ))
    })
}

/// Resolve cargo home using the environment of a planned cargo child.
pub(crate) fn cargo_home(
    cwd: &Path,
    env: EffectiveEnv<'_>,
) -> Result<PathBuf, crate::error::DevError> {
    crate::user_dirs::cargo_home(cwd, |name| env.get_os(name))
}

/// [`read_config_files_under`] with the ancestor walk starting at
/// `search_root` and an already resolved cargo `home`, for a cargo that
/// reloads config from another directory while keeping its context's home
/// (`cargo install --path`).
pub(crate) fn read_config_files_from(
    search_root: &Path,
    home: &Path,
) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
    read_config_documents_from(search_root, home).map(parsed)
}

/// The paths and exact text Cargo config discovery read, in precedence order.
pub(crate) fn read_config_texts_from(
    search_root: &Path,
    home: &Path,
) -> Result<Vec<(PathBuf, String)>, crate::error::DevError> {
    Ok(read_config_documents_from(search_root, home)?
        .into_iter()
        .map(|document| (document.path, document.text))
        .collect())
}

fn read_config_documents_from(
    search_root: &Path,
    home: &Path,
) -> Result<Vec<ConfigDocument>, crate::error::DevError> {
    let roots = ConfigRoots::of(search_root, home);
    let mut files = Vec::new();
    for dir in roots.chain_dirs() {
        if let Some(path) = selected_config_file(dir) {
            push_config_document(&path, &mut files, &mut HashSet::new())?;
        }
    }
    Ok(files)
}

/// The `.cargo` directories cargo searches from `search_root`, nearest
/// first, and where its home stands among them.
struct ConfigRoots {
    ancestors: Vec<PathBuf>,
    home: HomeRoot<PathBuf>,
}

/// Cargo's home: one of the ancestor directories (index into them), which
/// cargo then reads once, as an ancestor, or a location of its own.
enum HomeRoot<T> {
    Ancestor(usize),
    Own(T),
}

impl ConfigRoots {
    fn of(search_root: &Path, home: &Path) -> Self {
        let mut ancestors = Vec::new();
        let mut by_dir: HashMap<PathBuf, usize> = HashMap::new();
        for dir in search_root.ancestors() {
            let config_root = dir.join(".cargo");
            by_dir
                .entry(
                    config_root
                        .canonicalize()
                        .unwrap_or_else(|_| config_root.clone()),
                )
                .or_insert(ancestors.len());
            ancestors.push(config_root);
        }
        // Cargo compares directories, not files: canonical, or as spelled.
        let canonical_home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
        let home = match by_dir.get(&canonical_home).or_else(|| by_dir.get(home)) {
            Some(&index) => HomeRoot::Ancestor(index),
            None => HomeRoot::Own(home.to_owned()),
        };
        Self { ancestors, home }
    }

    /// The directories whose selected files make up the chain, in precedence
    /// order: every ancestor, then the home unless it is one of them.
    fn chain_dirs(&self) -> impl Iterator<Item = &Path> {
        let home = match &self.home {
            HomeRoot::Own(home) => Some(home.as_path()),
            HomeRoot::Ancestor(_) => None,
        };
        self.ancestors.iter().map(PathBuf::as_path).chain(home)
    }
}

/// Every Cargo config location of one invocation, each read once, for a
/// caller that both runs the chain and records each location: the crit
/// stamp, whose compiler probe and config digests must come from one
/// observation, or a config edit between them (by a generator, or by the
/// probe's own wrapper) would stamp a compiler beside a digest it never
/// ran under and refuse a later extension that matches.
///
/// Unlike [`read_config_files_under`], one location's failure does not stop
/// the others being read: the chain fails as a whole, as it always did,
/// while each location keeps its own reading for its record.
pub(crate) struct ConfigObservation(Result<ObservedRoots, String>);

struct ObservedRoots {
    cwd: PathBuf,
    ancestors: Vec<ConfigLocation>,
    home: Result<HomeRoot<ConfigLocation>, String>,
}

/// One `.cargo`-shaped directory as observed: the file cargo selects there,
/// if any, and that file's include tree as read.
pub(crate) struct ConfigLocation {
    dir: PathBuf,
    file: Option<PathBuf>,
    pub(crate) absent: bool,
    tree: Result<Vec<ConfigDocument>, String>,
}

fn error_message(error: crate::error::DevError) -> String {
    match error {
        crate::error::DevError::Config(message) => message,
        other => other.to_string(),
    }
}

impl ConfigLocation {
    pub(crate) fn read(dir: PathBuf) -> Self {
        // A skipped dangling link or an inspection error cannot certify absence.
        let absent = crate::cargo_config_strip::transaction::BASES
            .iter()
            .all(|name| {
                matches!(
                    std::fs::symlink_metadata(dir.join(name)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
            });
        let file = selected_config_file(&dir);
        let absent = absent && file.is_none();
        let mut tree = Vec::new();
        let read = match &file {
            Some(path) => push_config_document(path, &mut tree, &mut HashSet::new()),
            None => Ok(()),
        };
        Self {
            dir,
            file,
            absent,
            tree: read.map(|()| tree).map_err(error_message),
        }
    }

    /// The directory, as cargo spells it for the chain.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The selected file, or `None` when cargo selects none here.
    pub(crate) fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// The selected file and everything it includes, highest precedence
    /// first, with the text read for each; the error when the tree could not
    /// be read whole.
    pub(crate) fn texts(&self) -> Result<Vec<(&Path, &str)>, &str> {
        match &self.tree {
            Ok(tree) => Ok(tree
                .iter()
                .map(|d| (d.path.as_path(), d.text.as_str()))
                .collect()),
            Err(message) => Err(message),
        }
    }
}

impl ConfigObservation {
    pub(crate) fn read(build_root: &Path, env: EffectiveEnv<'_>) -> Self {
        Self((|| {
            let cwd = physical_cwd(build_root).map_err(error_message)?;
            let roots = cargo_home(&cwd, env).map(|home| ConfigRoots::of(&cwd, &home));
            // A home that cannot be resolved fails the chain, but the
            // ancestors are still read, for their own records.
            let ancestor_dirs = match &roots {
                Ok(roots) => roots.ancestors.clone(),
                Err(_) => cwd.ancestors().map(|dir| dir.join(".cargo")).collect(),
            };
            let ancestors = ancestor_dirs
                .into_iter()
                .map(ConfigLocation::read)
                .collect();
            let home = roots.map_err(error_message).map(|roots| match roots.home {
                HomeRoot::Ancestor(index) => HomeRoot::Ancestor(index),
                HomeRoot::Own(home) => HomeRoot::Own(ConfigLocation::read(home)),
            });
            Ok(ObservedRoots {
                cwd,
                ancestors,
                home,
            })
        })())
    }

    /// The chain [`read_config_files_under`] reads, from this observation:
    /// its first failure in precedence order, as that read reports it.
    pub(crate) fn files(&self) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
        let fail = |message: &str| crate::error::DevError::Config(message.to_owned());
        let roots = self.0.as_ref().map_err(|m| fail(m))?;
        let home = roots.home.as_ref().map_err(|m| fail(m))?;
        let own_home = match home {
            HomeRoot::Own(location) => Some(location),
            HomeRoot::Ancestor(_) => None,
        };
        let mut files = Vec::new();
        for location in roots.ancestors.iter().chain(own_home) {
            let tree = location.tree.as_ref().map_err(|m| fail(m))?;
            files.extend(tree.iter().map(|d| (d.path.clone(), d.doc.clone())));
        }
        Ok(files)
    }

    /// Cargo's physical working directory, or `None` when it could not be
    /// resolved and nothing was read.
    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.0.as_ref().ok().map(|roots| roots.cwd.as_path())
    }

    /// The ancestor `.cargo` locations, nearest first.
    pub(crate) fn ancestors(&self) -> &[ConfigLocation] {
        self.0
            .as_ref()
            .map_or(&[], |roots| roots.ancestors.as_slice())
    }

    /// Cargo's home location, `None` when it could not be resolved. A home
    /// that is one of the ancestors is that ancestor's one reading.
    pub(crate) fn home(&self) -> Option<&ConfigLocation> {
        let roots = self.0.as_ref().ok()?;
        match roots.home.as_ref().ok()? {
            HomeRoot::Ancestor(index) => roots.ancestors.get(*index),
            HomeRoot::Own(location) => Some(location),
        }
    }
}

/// One Cargo config file as read: its path as reached, the bytes read, and
/// their parse. The bytes are kept so a caller that digests the tree hashes
/// what was parsed, not a later reopen of the same path.
struct ConfigDocument {
    path: PathBuf,
    text: String,
    doc: toml::Table,
}

fn parsed(documents: Vec<ConfigDocument>) -> Vec<(PathBuf, toml::Table)> {
    documents.into_iter().map(|d| (d.path, d.doc)).collect()
}

/// Read a cargo config file passed explicitly through `--config`, including
/// every config file it includes, into `out`. `seen` is the include set:
/// cargo shares one across all file-valued `--config` arguments and their
/// descendants, so the caller passes the same set for each.
pub(crate) fn read_config_file_into(
    path: &Path,
    out: &mut Vec<(PathBuf, toml::Table)>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    let mut documents = Vec::new();
    let result = push_config_document(path, &mut documents, seen);
    out.extend(parsed(documents));
    result
}

/// The files an inline `--config` assignment includes (`include=[...]`),
/// anchored at cargo's `cwd` and walked with a fresh include set, as cargo
/// walks each inline argument. `label` names the argument in errors.
pub(crate) fn read_inline_includes(
    label: &Path,
    doc: &toml::Table,
    cwd: &Path,
) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
    let mut out = Vec::new();
    push_includes(label, doc, cwd, &mut out, &mut HashSet::new())?;
    Ok(parsed(out))
}

/// The config file cargo reads in one `.cargo`-shaped directory, by cargo's
/// own probe (`get_file_path`): the extensionless legacy `config` when it can
/// be opened, else `config.toml` when it exists. The probe is cargo's, not a
/// regular-file test: a directory at either spelling is selected and then
/// fails to read, as cargo fails. An unopenable legacy file is passed over.
/// The legacy probe is nonblocking. Callers that write the file check the
/// selected entry's own type before reading it.
pub(crate) fn selected_config_file(dir: &Path) -> Option<PathBuf> {
    crate::cargo_config_strip::selected_config_file(dir)
}

/// Load `path` (as reached, never canonicalized) and its includes into `out`,
/// highest precedence first. `seen` is the root's include set: every path
/// loaded under this root, never cleared, as in cargo.
///
/// No byte, document-count or depth bound applies: Cargo's loader has none,
/// so any finite limit would refuse a config Cargo loads. The walk keeps its
/// own work stack, so a long include chain is bounded by memory, not by the
/// thread's stack. A FIFO is refused at open (Cargo would wait on one); a
/// device is read until the first byte no TOML document holds, so
/// `/dev/null` reads as empty and `/dev/zero` refuses at once.
fn push_config_document(
    path: &Path,
    out: &mut Vec<ConfigDocument>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    drain_config_documents(vec![path.to_owned()], out, seen)
}

/// Load every path in `pending`, last first, each followed by the files it
/// includes before the next: the precedence-ordered, depth-first walk of
/// cargo's loader, without recursion.
fn drain_config_documents(
    mut pending: Vec<PathBuf>,
    out: &mut Vec<ConfigDocument>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config include cycle reaches {} (cargo refuses a file included twice under one config root)",
                crate::output::path(&path)
            )));
        }

        let text = crate::fs_probe::read_text_input(&path)
            .map_err(|error| config_read_error(&path, &error))?;
        let doc = text.parse::<toml::Table>().map_err(|error| {
            crate::error::DevError::Config(format!(
                "could not parse Cargo config {}: {error}",
                crate::output::path(&path)
            ))
        })?;

        let anchor = path.parent().unwrap_or_else(|| Path::new("."));
        let mut targets = include_targets(&path, &doc, anchor)?;
        out.push(ConfigDocument { path, text, doc });
        // Popped last-first, so the first target is walked first.
        targets.reverse();
        pending.extend(targets);
    }
    Ok(())
}

/// Load the files `doc` (reached as `path`) includes, resolved against
/// `anchor`, into `out`, later includes first.
fn push_includes(
    path: &Path,
    doc: &toml::Table,
    anchor: &Path,
    out: &mut Vec<ConfigDocument>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    let mut targets = include_targets(path, doc, anchor)?;
    targets.reverse();
    drain_config_documents(targets, out, seen)
}

/// The files `doc` (reached as `path`) includes, resolved against `anchor`,
/// in the order cargo walks them: later includes first. An optional include
/// whose target does not exist is left out.
fn include_targets(
    path: &Path,
    doc: &toml::Table,
    anchor: &Path,
) -> Result<Vec<PathBuf>, crate::error::DevError> {
    let mut targets = Vec::new();
    let includes = match doc.get("include") {
        None => &[][..],
        Some(toml::Value::Array(includes)) => includes.as_slice(),
        Some(_) => {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} has a non-array `include`; brokkr cannot resolve its launch settings",
                crate::output::path(path)
            )));
        }
    };
    // Later includes override earlier ones, so visit them first while keeping
    // this high-precedence file at the front of the resulting snapshot.
    for include in includes.iter().rev() {
        let (include_path, optional) = match include {
            toml::Value::String(include_path) => (include_path.as_str(), false),
            toml::Value::Table(table) => {
                let include_path =
                    table
                        .get("path")
                        .and_then(toml::Value::as_str)
                        .ok_or_else(|| {
                            crate::error::DevError::Config(format!(
                                "Cargo config {} has an include table without a string `path`",
                                crate::output::path(path)
                            ))
                        })?;
                let optional = match table.get("optional") {
                    None => false,
                    Some(toml::Value::Boolean(value)) => *value,
                    Some(_) => {
                        return Err(crate::error::DevError::Config(format!(
                            "Cargo config {} has a non-boolean include `optional` value",
                            crate::output::path(path)
                        )));
                    }
                };
                (include_path, optional)
            }
            _ => {
                return Err(crate::error::DevError::Config(format!(
                    "Cargo config {} has an invalid include entry",
                    crate::output::path(path)
                )));
            }
        };
        // Cargo's checks, on the include string as written.
        if Path::new(include_path).extension() != Some(std::ffi::OsStr::new("toml")) {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} includes `{include_path}`, which does not end in `.toml`",
                crate::output::path(path)
            )));
        }
        if include_path.contains(['*', '?', '[', ']', '{', '}']) {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} includes `{include_path}`, a glob or template path cargo refuses",
                crate::output::path(path)
            )));
        }
        let target = lexical_normalize(&anchor.join(include_path));
        // Cargo skips an optional include whose target does not exist,
        // following symlinks; any other read failure refuses.
        if optional && !target.exists() {
            continue;
        }
        targets.push(target);
    }
    Ok(targets)
}

/// Cargo's `paths::normalize_path`: `.` dropped and `..` popping its textual
/// parent, without touching the filesystem.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn config_read_error(path: &Path, error: &std::io::Error) -> crate::error::DevError {
    crate::error::DevError::Config(format!(
        "could not read Cargo config {}: {error}",
        crate::output::path(path)
    ))
}

/// Paths for a Cargo invocation rooted at `build_root`, in high-to-low
/// precedence order. Discovery is fallible so a caller cannot quietly omit an
/// unreadable or malformed selected config (or required include).
pub(crate) fn config_paths_under(
    build_root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<Vec<PathBuf>, crate::error::DevError> {
    read_config_files_under(build_root, env)
        .map(|files| files.into_iter().map(|(path, _)| path).collect())
}

#[cfg(test)]
mod tests;
