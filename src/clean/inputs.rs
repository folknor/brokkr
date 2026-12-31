//! The configured dataset inputs `brokkr clean`'s own removals must spare.
//!
//! Every removal the cleaner makes (scratch outputs, library runs, ingest
//! outputs, state stores, litehtml caches) is checked against every
//! configured dataset entry of every kind: `pbf`, `osc`, `pmtiles`,
//! `polygon`, each snapshot's `pbf` and `osc`, and the plain `path`. The
//! rule protects the input's data, not its spelling: a candidate is kept
//! when it is the object the input reaches, a directory holding it, or lies
//! inside a configured directory input. That is judged by file identity in
//! both directions, so a symlinked spelling, a case-folding filesystem or a
//! bind mount of either endpoint does not hide the overlap, and by the
//! lexical paths as a widening. A spelling that routes through a candidate
//! (a `..` through it, a link inside it) can be cut while the data survives.
//! A bind mount of a directory between the two, or nested inside a
//! candidate, is outside the rule, as it is for the reservation gate.
//! Worktree purge, isolated targets, `cargo clean`, store maintenance, lease
//! reclamation and serve reconciliation each carry their own ownership proof
//! and are not checked here.

use crate::output::ConsoleSession;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use crate::config;

type Id = (u64, u64);

fn id(meta: &std::fs::Metadata) -> Id {
    (meta.dev(), meta.ino())
}

struct Input {
    path: PathBuf,
    lexical: PathBuf,
    /// The object the input reaches, when it exists.
    endpoint: Option<Id>,
    /// Every directory above the endpoint's canonical path.
    ancestors: Vec<Id>,
}

/// The configured inputs, inspected once per clean.
pub(super) struct Inputs {
    inputs: Vec<Input>,
    /// What a relative spelling, of an input or a candidate, starts from.
    cwd: PathBuf,
    /// An existing input whose identity could not be read, or a working
    /// directory that could not be: every removal is kept, since none can be
    /// shown to spare the inputs.
    blocked: Option<String>,
}

impl Inputs {
    pub(super) fn none() -> Self {
        Self {
            inputs: Vec::new(),
            cwd: PathBuf::new(),
            blocked: None,
        }
    }

    pub(super) fn of(
        console: &ConsoleSession,
        paths: &config::ResolvedPaths,
        project_root: &Path,
    ) -> Self {
        let spelled = paths.datasets.values().flat_map(|dataset| {
            dataset
                .inputs(&paths.data_dir, project_root)
                .map(|input| input.path)
        });
        let out = Self::inspect(spelled, crate::startup::cwd());
        if let Some(why) = &out.blocked {
            console.warn(&format!(
                "{why}; clean keeps every candidate it would check"
            ));
        }
        out
    }

    /// Without a working directory a relative spelling cannot be compared, so
    /// the removals are blocked rather than judged against a guessed one.
    fn inspect(spelled: impl IntoIterator<Item = PathBuf>, cwd: std::io::Result<&Path>) -> Self {
        let mut out = Self::none();
        let mut spelled = spelled.into_iter().peekable();
        if spelled.peek().is_none() {
            return out;
        }
        match cwd {
            Ok(cwd) => out.cwd = cwd.to_path_buf(),
            Err(e) => {
                out.blocked = Some(format!("cannot determine the working directory: {e}"));
                return out;
            }
        }
        for path in spelled {
            match Input::inspect(path, &out.cwd) {
                Ok(input) => out.inputs.push(input),
                Err(why) => {
                    out.blocked.get_or_insert(why);
                }
            }
        }
        out
    }

    /// Whether an unreadable input or working directory keeps every
    /// candidate. Already warned.
    pub(super) fn blocked(&self) -> bool {
        self.blocked.is_some()
    }

    /// Why `candidate`, which exists, must be kept, if it must. Not asked
    /// when [`blocked`](Self::blocked).
    pub(super) fn sparing(&self, candidate: &Path) -> Option<String> {
        if self.inputs.is_empty() {
            return None;
        }
        let meta = match std::fs::symlink_metadata(candidate) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("cannot inspect it: {e}")),
        };
        // A directory input owns the link text, even for a dangling
        // link. Inspect its parent without following the leaf to an input
        // that the unlink would leave intact.
        let link = meta.is_symlink();
        let start = if link {
            candidate
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
        } else {
            candidate
        };
        let own = id(&meta);
        let above = match chain(start) {
            Ok(ids) => ids,
            Err(e) => return Some(format!("cannot resolve it: {e}")),
        };
        let lexical = lexical(candidate, &self.cwd);
        self.inputs
            .iter()
            .find(|input| {
                input.endpoint.is_some_and(|end| above.contains(&end))
                    || (!link
                        && (input.endpoint == Some(own)
                            || input.ancestors.contains(&own)
                            || input.lexical.starts_with(&lexical)
                            || lexical.starts_with(&input.lexical)))
            })
            .map(|input| {
                format!(
                    "it is, holds or lies in configured input {}",
                    crate::output::path(&input.path)
                )
            })
    }
}

impl Input {
    fn inspect(path: PathBuf, cwd: &Path) -> Result<Self, String> {
        let lexical = lexical(&path, cwd);
        let refuse = |e: std::io::Error| {
            format!(
                "configured input {} cannot be inspected: {e}",
                crate::output::path(&path)
            )
        };
        let (endpoint, ancestors) = match std::fs::metadata(&path) {
            Ok(meta) => {
                let mut ids = chain(&path).map_err(refuse)?;
                ids.retain(|&ancestor| ancestor != id(&meta));
                (Some(id(&meta)), ids)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, Vec::new()),
            Err(e) => return Err(refuse(e)),
        };
        Ok(Self {
            path,
            lexical,
            endpoint,
            ancestors,
        })
    }
}

/// The identities of `path`'s canonical form and each of its ancestors.
fn chain(path: &Path) -> std::io::Result<Vec<Id>> {
    let canonical = std::fs::canonicalize(path)?;
    canonical
        .ancestors()
        .map(|dir| std::fs::metadata(dir).map(|meta| id(&meta)))
        .collect()
}

/// Absolute, `.` dropped and `..` popping its textual parent.
fn lexical(path: &Path, cwd: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn inputs(paths: &[PathBuf]) -> Inputs {
        let inputs = Inputs::inspect(paths.iter().cloned(), crate::startup::cwd());
        assert!(!inputs.blocked());
        inputs
    }

    #[test]
    fn an_input_reached_through_an_alias_is_spared() {
        let root = crate::test_scratch::SCRATCH.dir("clean_inputs", "alias");
        let scratch = root.join("scratch");
        let cache = scratch.join("multi-extract");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("input.pbf"), b"pbf").unwrap();
        std::fs::write(scratch.join("other.pbf"), b"other").unwrap();
        std::os::unix::fs::symlink(&scratch, root.join("data")).unwrap();
        let spared = inputs(&[root.join("data/multi-extract/input.pbf")]);
        assert!(spared.sparing(&cache).is_some());
        assert!(spared.sparing(&cache.join("input.pbf")).is_some());
        assert!(spared.sparing(&scratch.join("other.pbf")).is_none());
    }

    #[test]
    fn a_candidate_inside_a_directory_input_is_spared() {
        let root = crate::test_scratch::SCRATCH.dir("clean_inputs", "inside");
        let delivery = root.join("delivery");
        std::fs::create_dir_all(delivery.join("part")).unwrap();
        std::os::unix::fs::symlink(&delivery, root.join("linked")).unwrap();
        let spared = inputs(&[root.join("linked")]);
        assert!(spared.sparing(&delivery.join("part")).is_some());
        // The link itself goes as a link.
        assert!(spared.sparing(&root.join("linked")).is_none());
    }

    #[test]
    fn directory_inputs_own_leaf_links_through_parent_aliases() {
        let root = crate::test_scratch::SCRATCH.dir("clean_inputs", "leaf_links");
        let delivery = root.join("delivery");
        std::fs::create_dir_all(delivery.join("part")).unwrap();
        std::os::unix::fs::symlink(&delivery, root.join("alias")).unwrap();
        let spared = inputs(std::slice::from_ref(&delivery));
        for target in ["missing", "../.."] {
            let link = delivery.join("part").join(target.replace('/', "_"));
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(spared.sparing(&link).is_some());
            let alias = root.join("alias/part").join(link.file_name().unwrap());
            assert!(spared.sparing(&alias).is_some());
        }
    }

    #[test]
    fn a_missing_input_is_spared_by_its_spelling() {
        let root = crate::test_scratch::SCRATCH.dir("clean_inputs", "missing");
        let cache = root.join("geocode-x");
        std::fs::create_dir_all(&cache).unwrap();
        let spared = inputs(&[cache.join("absent.pbf")]);
        assert!(spared.sparing(&cache).is_some());
        assert!(Inputs::none().sparing(&cache).is_none());
    }

    #[test]
    fn a_relative_input_starts_from_the_working_directory() {
        let root = crate::test_scratch::SCRATCH.dir("clean_inputs", "relative");
        let cache = root.join("geocode-x");
        std::fs::create_dir_all(&cache).unwrap();
        let spelled = PathBuf::from("geocode-x/absent-clean-input.pbf");
        let spared = Inputs::inspect([spelled], Ok(&root));
        assert!(!spared.blocked());
        assert!(spared.sparing(&cache).is_some());
    }

    #[test]
    fn an_unknown_working_directory_blocks_only_when_an_input_needs_sparing() {
        let gone = || Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(Inputs::inspect([PathBuf::from("a.pbf")], gone()).blocked());
        assert!(!Inputs::inspect([], gone()).blocked());
    }
}
