//! A project's bench library: the `bench_lib` directory a script's
//! `require(name)` loads modules from (`docs/commands/bench.md`, Modules).
//!
//! Read once when a run starts, every `.lua` file under the directory
//! compiled then, so an edit during a run changes nothing, as for the script
//! itself; a module that does not compile is kept as its error and fails
//! only the `require` that names it. A module's name is its path below the
//! directory without `.lua`, its directories joined by dots (`io/uring.lua`
//! is `io.uring`), every segment letters, digits and `_`, never a dot, so a
//! name names one file; a file whose path makes no such name, and every
//! symbolic link, is not a module; [`module_name`] is that rule, and the
//! registry check judges `bench_lib` entries by it too. The scan holds
//! each directory open and reads modules through the inspected entries.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{lua, registry};
use crate::error::DevError;

/// One snapshot per configured directory, including failures for suites
/// that continue after an error. Real preparation stops at the first error.
pub(super) type Libraries = BTreeMap<PathBuf, Result<Arc<Library>, Arc<DevError>>>;

pub(super) fn snapshot(
    libraries: &mut Libraries,
    dir: &Path,
) -> Result<Arc<Library>, Arc<DevError>> {
    libraries
        .entry(dir.to_owned())
        .or_insert_with(|| Library::read(dir).map(Arc::new).map_err(Arc::new))
        .clone()
}

/// The library as one run sees it.
pub(crate) struct Library {
    pub(crate) dir: PathBuf,
    pub(super) location: std::io::Result<PathBuf>,
    pub(crate) modules: BTreeMap<String, Module>,
    pub(super) incomplete: Vec<Incomplete>,
}

/// A source or listing failure. A directory problem can hide any
/// module below that directory.
pub(super) struct Incomplete {
    pub(super) path: PathBuf,
    pub(super) problem: String,
    scope: IssueScope,
}

enum IssueScope {
    Directory,
    VanishedFile,
    ObservedModule,
}

impl Incomplete {
    pub(super) fn is_observed_module(&self) -> bool {
        matches!(self.scope, IssueScope::ObservedModule)
    }
}

/// One module: its file, its exact source and what compiling it gave.
pub(crate) struct Module {
    pub(crate) path: PathBuf,
    pub(crate) source: Vec<u8>,
    pub(crate) compiled: Result<lua::Script, lua::CompileError>,
}

/// Whether `segment` is one segment of a module name, a directory or a
/// file stem under the library: letters, digits and `_`, never a dot, so a
/// name names exactly one file.
fn is_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `name` is a module name: dot-separated segments.
pub(crate) fn is_module_name(name: &str) -> bool {
    name.split('.').all(is_segment)
}

/// The module name the file at `relative` (below the library directory)
/// loads as, or `None` when its path makes no module name. The name half of
/// what the scan admits; the other half, a regular file reached through
/// real directories and no link, is the walker's, as in [`collect`].
pub(crate) fn module_name(relative: &Path) -> Option<String> {
    let mut segments = Vec::new();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        let name = name.to_str()?;
        let segment = if components.peek().is_some() {
            name
        } else {
            name.strip_suffix(".lua")?
        };
        if !is_segment(segment) {
            return None;
        }
        segments.push(segment);
    }
    (!segments.is_empty()).then(|| segments.join("."))
}

impl Library {
    /// Read and compile every module under `dir`, through directory
    /// descriptors held open and opens that follow no link, so a path
    /// swapped for a link (or a FIFO) while the scan runs is never followed
    /// or read.
    pub(crate) fn read(dir: &Path) -> Result<Self, DevError> {
        let root = open_root(dir).map_err(|e| {
            DevError::Config(format!(
                "bench_lib {} cannot be read as a directory: {e}",
                crate::output::path(dir)
            ))
        })?;
        let mut library = Self {
            dir: dir.to_path_buf(),
            location: std::fs::canonicalize(registry::descriptor_path(&root)),
            modules: BTreeMap::new(),
            incomplete: Vec::new(),
        };
        // Freeze even modules reached only by a late require. Reading on
        // demand would let an edit change what later iterations see.
        // Compile before timing, since the first require can be in bench().
        // The compiler limits each source without a library-wide cap.
        collect(
            &root,
            dir,
            Path::new(""),
            &mut library.incomplete,
            &mut |entry, path, module, _| {
                let source = registry::read_pinned(entry)?;
                let chunk =
                    crate::output::with_absolute_paths(|| crate::output::path(path).to_string());
                let compiled = lua::load_script(&source, Some(&chunk), None);
                library.modules.insert(
                    module,
                    Module {
                        path: path.to_path_buf(),
                        source,
                        compiled,
                    },
                );
                Ok(())
            },
        )?;
        Ok(library)
    }

    pub(super) fn incomplete_for(&self, name: &str) -> Option<&Incomplete> {
        let mut path = self.dir.clone();
        let mut segments = name.split('.');
        let stem = segments.next_back()?;
        path.extend(segments);
        path.push(format!("{stem}.lua"));
        self.incomplete
            .iter()
            .find(|issue| path == issue.path)
            .or_else(|| {
                self.incomplete.iter().rev().find(|issue| {
                    matches!(issue.scope, IssueScope::Directory) && path.starts_with(&issue.path)
                })
            })
    }
}

fn open_root(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
}

/// Index module inodes without reading Lua. Discovery problems are left to
/// the library check or to the first contract case that loads this library.
/// A probe of an unused library has no separate verdict in `bench --test`.
pub(super) fn module_identities(dir: &Path, identities: &mut BTreeSet<(u64, u64)>) {
    let Ok(root) = open_root(dir) else {
        return;
    };
    let _result = collect(
        &root,
        dir,
        Path::new(""),
        &mut Vec::new(),
        &mut |_, _, _, meta| {
            if meta.nlink() > 1 {
                identities.insert(super::file_identity(meta));
            }
            Ok(())
        },
    );
}

fn collect(
    dir: &std::fs::File,
    shown: &Path,
    prefix: &Path,
    issues: &mut Vec<Incomplete>,
    visit: &mut impl FnMut(&std::fs::File, &Path, String, &std::fs::Metadata) -> std::io::Result<()>,
) -> Result<(), DevError> {
    let unreadable = |path: &Path, e: std::io::Error| {
        DevError::Config(format!(
            "bench_lib: {} cannot be read: {e}",
            crate::output::path(path)
        ))
    };
    let (names, failures) = registry::list(dir).map_err(|e| unreadable(shown, e))?;
    issues.extend(failures.into_iter().map(|problem| Incomplete {
        path: shown.to_path_buf(),
        problem,
        scope: IssueScope::Directory,
    }));
    for name in names.iter().filter_map(|name| name.to_str()) {
        // Judged by name before anything is opened: an entry that could be
        // neither a module nor a directory of them (a README, a socket) is
        // never touched, so it cannot fail the scan.
        let possible_module = name.strip_suffix(".lua").is_some_and(is_segment);
        let directory = is_segment(name);
        if !possible_module && !directory {
            continue;
        }
        let path = shown.join(name);
        let entry = match registry::pin_at(dir, OsStr::new(name)) {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                issues.push(Incomplete {
                    path,
                    problem: "vanished while the directory was read".into(),
                    scope: if directory {
                        IssueScope::Directory
                    } else {
                        IssueScope::VanishedFile
                    },
                });
                continue;
            }
            Err(e) => return Err(unreadable(&path, e)),
        };
        let relative = prefix.join(name);
        let meta = entry.metadata().map_err(|e| unreadable(&path, e))?;
        if meta.is_dir() && directory {
            collect(&entry, &path, &relative, issues, visit)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Some(module) = module_name(&relative) else {
            continue;
        };
        match visit(&entry, &path, module, &meta) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                // The compiler already refuses this source size. Keep the
                // error demand-scoped without reading or storing a prefix.
                issues.push(Incomplete {
                    path,
                    problem: e.to_string(),
                    scope: IssueScope::ObservedModule,
                });
            }
            Err(e) => return Err(unreadable(&path, e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn competitors_share_modules_until_the_next_invocation() {
        let root = crate::test_scratch::SCRATCH.dir("bench_library", "snapshot");
        std::fs::create_dir_all(&root).unwrap();
        let mut libraries = Libraries::new();
        let first = snapshot(&mut libraries, &root).unwrap();
        std::fs::write(root.join("late.lua"), b"return {}").unwrap();
        let second = snapshot(&mut libraries, &root).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!second.modules.contains_key("late"));
        let fresh = snapshot(&mut Libraries::new(), &root).unwrap();
        assert!(fresh.modules.contains_key("late"));
    }

    #[test]
    fn every_lua_file_with_a_module_name_is_a_module_and_nothing_else_is() {
        let root = crate::test_scratch::SCRATCH.dir("bench_library", "read");
        std::fs::create_dir_all(root.join("io")).unwrap();
        std::fs::create_dir_all(root.join("bad-dir")).unwrap();
        std::fs::create_dir_all(root.join("a.b")).unwrap();
        std::fs::write(root.join("a.b/c.lua"), b"return {}").unwrap();
        std::fs::write(root.join("x.y.lua"), b"return {}").unwrap();
        std::fs::write(root.join("preflight.lua"), b"return {}").unwrap();
        std::fs::write(root.join("io/uring.lua"), b"return {}").unwrap();
        std::fs::write(root.join("broken.lua"), b"return (").unwrap();
        std::fs::write(root.join("bad-dir/x.lua"), b"return {}").unwrap();
        std::fs::write(root.join("no-name.lua"), b"return {}").unwrap();
        std::fs::write(root.join("README.md"), b"no").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(root.join("secret.txt"), b"no").unwrap();
            std::fs::set_permissions(
                root.join("secret.txt"),
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
        }
        std::os::unix::fs::symlink(root.join("preflight.lua"), root.join("linked.lua")).unwrap();
        let library = Library::read(&root).unwrap();
        assert_eq!(
            library.modules.keys().cloned().collect::<Vec<_>>(),
            ["broken", "io.uring", "preflight"],
            "a dotted directory or stem would make a name two files could share"
        );
        assert!(library.modules["broken"].compiled.is_err());
        assert!(library.modules["io.uring"].compiled.is_ok());
        assert!(Library::read(&root.join("absent")).is_err());
        assert!(is_module_name("a.b_2") && !is_module_name("a..b") && !is_module_name("../x"));
    }
}
