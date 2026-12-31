//! The snapshot cache: what identifies a probe, and the slots that share its
//! answer within one command. The compiler probes use the same two types.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::hash::Hash;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::Query;
use crate::error::DevError;
use crate::rustflags;

/// Inputs shared by metadata and compiler probes. Keep the supplied cwd as
/// well as its current referent, since the launch still uses the supplied path.
#[derive(Eq, Hash, PartialEq)]
pub(in crate::cargo) struct ProbeContext {
    root: PathBuf,
    physical_root: Option<PathBuf>,
    directory: Option<(u64, u64)>,
    env: BTreeMap<OsString, OsString>,
    toolchain_file: Option<(PathBuf, FileStamp)>,
    programs: Vec<Vec<(PathBuf, FileStamp)>>,
}

impl ProbeContext {
    pub(in crate::cargo) fn new<'a>(
        root: &Path,
        env: &[(&str, &str)],
        programs: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut effective = crate::startup::environment().clone();
        effective.extend(
            env.iter()
                .map(|&(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let physical_root = root.canonicalize().ok();
        let cwd = physical_root.as_deref().unwrap_or(root);
        let directory = fs::metadata(cwd).ok().map(|info| (info.dev(), info.ino()));
        let toolchain_file = cwd.ancestors().find_map(|dir| {
            ["rust-toolchain", "rust-toolchain.toml"]
                .into_iter()
                .find_map(|name| {
                    let path = dir.join(name);
                    FileStamp::at(&path).map(|stamp| (path, stamp))
                })
        });
        let path = effective.get(OsStr::new("PATH")).map(OsString::as_os_str);
        let programs = programs
            .into_iter()
            .map(|program| executable_stamps(cwd, program, path))
            .collect();
        Self {
            root: root.to_owned(),
            physical_root,
            directory,
            env: effective,
            toolchain_file,
            programs,
        }
    }

    fn metadata_inputs(&self, locked: bool) -> Vec<(PathBuf, FileStamp)> {
        let cwd = self.physical_root.as_deref().unwrap_or(&self.root);
        let manifests = cwd.ancestors().map(|dir| dir.join("Cargo.toml"));
        // An unlocked probe can create Cargo.lock itself. Cache it as the
        // invocation's snapshot without making its own write force another query.
        let locks = cwd
            .ancestors()
            .filter(|_| locked)
            .map(|dir| dir.join("Cargo.lock"));
        manifests
            .chain(locks)
            .filter_map(|path| FileStamp::at(&path).map(|stamp| (path, stamp)))
            .collect()
    }

    fn config_inputs(&self) -> Result<Vec<(PathBuf, String)>, DevError> {
        let cwd = self.physical_root.as_deref().unwrap_or(&self.root);
        let home = crate::user_dirs::cargo_home(cwd, |key| self.env.get(OsStr::new(key)).cloned())?;
        rustflags::read_config_texts_from(cwd, &home)
    }
}

/// A stat-only cache discriminator. The child still owns executable lookup.
#[derive(Eq, Hash, PartialEq)]
struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

impl FileStamp {
    fn at(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|info| Self::from_stat(&info))
    }

    fn from_stat(info: &Metadata) -> Self {
        Self {
            device: info.dev(),
            inode: info.ino(),
            size: info.size(),
            changed: (info.ctime(), info.ctime_nsec()),
        }
    }
}

fn executable_stamps(cwd: &Path, program: &str, path: Option<&OsStr>) -> Vec<(PathBuf, FileStamp)> {
    if program.contains('/') {
        let path = cwd.join(program);
        return FileStamp::at(&path)
            .map(|stamp| (path, stamp))
            .into_iter()
            .collect();
    }
    // Stamp every regular candidate. Exec can skip an earlier one because
    // of permissions, mount policy or a missing interpreter. A stat snapshot
    // cannot tell which file exec used or detect changes outside these files.
    let path = path.unwrap_or_else(|| OsStr::new("/bin:/usr/bin"));
    std::env::split_paths(path)
        .filter_map(|dir| {
            let candidate = cwd.join(dir).join(program);
            let info = fs::metadata(&candidate).ok()?;
            info.is_file()
                .then(|| (candidate, FileStamp::from_stat(&info)))
        })
        .collect()
}

type ProbeSlot<V> = Arc<Mutex<Option<Arc<V>>>>;

/// Share a successful probe within one command. Only the key's slot is held
/// while the child runs. Each failed caller retains its own error and the
/// next caller may retry the slot.
pub(in crate::cargo) struct ProbeCache<K, V>(Mutex<HashMap<K, ProbeSlot<V>>>);

impl<K: Eq + Hash, V> ProbeCache<K, V> {
    pub(in crate::cargo) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    pub(in crate::cargo) fn get_or_probe(
        &self,
        key: K,
        probe: impl FnOnce() -> Result<V, DevError>,
    ) -> Result<Arc<V>, DevError> {
        let slot = {
            let mut slots = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(slots.entry(key).or_default())
        };
        let mut value = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = &*value {
            return Ok(Arc::clone(existing));
        }
        let result = Arc::new(probe()?);
        *value = Some(Arc::clone(&result));
        Ok(result)
    }

    /// Drop every slot. A probe still running keeps its detached slot, so
    /// its answer never enters the emptied map.
    pub(super) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

#[derive(Eq, Hash, PartialEq)]
pub(super) struct MetadataKey {
    context: ProbeContext,
    query: Query,
    inputs: Vec<(PathBuf, FileStamp)>,
    configs: Vec<(PathBuf, String)>,
}

impl MetadataKey {
    pub(super) fn new(context: ProbeContext, query: Query) -> Result<Self, DevError> {
        let configs = context.config_inputs()?;
        let inputs = context.metadata_inputs(query.locked);
        Ok(Self {
            context,
            query,
            inputs,
            configs,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn key_b_completes_while_key_a_is_blocked() {
        use std::sync::mpsc;
        use std::time::Duration;

        let cache = ProbeCache::new();
        std::thread::scope(|threads| {
            let deadline = Duration::from_secs(5);
            let (started_a, wait_for_a) = mpsc::channel();
            let (release_a, block_a) = mpsc::channel();
            let (finished_b, wait_for_b) = mpsc::channel();
            let cache = &cache;
            let a = threads.spawn(move || {
                cache.get_or_probe("a", || {
                    started_a.send(()).unwrap();
                    block_a.recv().unwrap();
                    Ok(1)
                })
            });
            wait_for_a.recv_timeout(deadline).unwrap();
            let b = threads.spawn(move || {
                let value = cache.get_or_probe("b", || Ok(2)).unwrap();
                finished_b.send(*value).ok();
            });

            // Always release A before asserting so a regression fails the
            // test without leaving either scoped thread stuck.
            let b_while_a_blocked = wait_for_b.recv_timeout(deadline);
            release_a.send(()).unwrap();
            assert_eq!(b_while_a_blocked.unwrap(), 2);
            b.join().unwrap();
            assert_eq!(*a.join().unwrap().unwrap(), 1);
        });
    }

    #[test]
    fn a_failed_probe_is_retried_and_a_success_is_shared() {
        let cache = ProbeCache::new();
        let error = cache.get_or_probe("a", || Err(DevError::Interrupted));
        assert!(matches!(error, Err(DevError::Interrupted)));
        let first = cache.get_or_probe("a", || Ok(1)).unwrap();
        let second = cache.get_or_probe("a", || Ok(2)).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn a_cleared_cache_probes_again_and_ignores_a_probe_already_running() {
        let cache = ProbeCache::new();
        // The tree is written and the cache cleared while a probe runs: its
        // caller gets the old answer, and nobody after it does.
        let running = cache
            .get_or_probe("a", || {
                cache.clear();
                Ok(1)
            })
            .unwrap();
        assert_eq!(*running, 1);
        assert_eq!(*cache.get_or_probe("a", || Ok(2)).unwrap(), 2);
        cache.clear();
        assert_eq!(*cache.get_or_probe("a", || Ok(3)).unwrap(), 3);
    }

    #[test]
    fn an_include_only_edit_invalidates_the_metadata_cache() {
        let root = crate::test_scratch::cargo_fixture("metadata-config-include");
        let config = root.join(".cargo");
        fs::create_dir(&config).unwrap();
        fs::write(config.join("config.toml"), "include = [\"target.toml\"]\n").unwrap();
        let included = config.join("target.toml");
        fs::write(&included, "[build]\ntarget-dir = \"old\"\n").unwrap();
        let key = || {
            let context = ProbeContext::new(&root, &[("CARGO_HOME", "empty-home")], ["cargo"]);
            MetadataKey::new(context, Query::resolving()).unwrap()
        };

        let cache = ProbeCache::new();
        let first = cache.get_or_probe(key(), || Ok("old")).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache.get_or_probe(key(), || Ok("unused")).unwrap(),
        ));

        fs::write(included, "[build]\ntarget-dir = \"new\"\n").unwrap();
        assert_eq!(*cache.get_or_probe(key(), || Ok("new")).unwrap(), "new");
    }
}
