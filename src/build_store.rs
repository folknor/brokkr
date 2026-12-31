//! The build stores of this host: which there are, the budget over them, and
//! what is deleted once the lock is released.
//!
//! `brokkr_build_store` keeps one target directory's builds. The budget is the
//! host's, so every store that is opened is listed in the per-user state
//! directory, one path to a line. Only holders of the brokkr lock write that
//! list, collect or evict. A store whose directory is gone drops out of it.
//!
//! Deleting takes no lock. A command queues what it has moved aside, and
//! [`dispose`] deletes it after the command has let go of the lock and said
//! how it went.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use brokkr_build_store::{
    Budget, CONTAINER, Error, Space, Store, TestSpace, TestSpending, Work, enforce,
};

use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::output::{self, ConsoleSession};

brokkr_policy::declare! {
    pub(crate) BUILD_STORE_POLICIES in "src/build_store.rs" {
        /// Above the share under which a build is refused, so eviction comes
        /// before the refusal.
        const MIN_FREE_PERCENT: Percent(u8) = 10;
        "Free space kept by evicting builds" => "build_free_percent";
    }
}

impl From<Error> for DevError {
    fn from(error: Error) -> Self {
        Self::Refused(error.to_string())
    }
}

/// What waits until the lock is free.
enum Waiting {
    /// The trash of the store in this target directory.
    Store(PathBuf),
    /// A directory of brokkr's own that was moved aside.
    Tree(PathBuf),
}

static WAITING: Mutex<Vec<Waiting>> = Mutex::new(Vec::new());

fn wait(one: Waiting) {
    WAITING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(one);
}

/// Delete `tree` after the lock is released.
pub(crate) fn delete_later(tree: PathBuf) {
    wait(Waiting::Tree(tree));
}

/// Delete everything queued. What fails stays where it is, and the next
/// command that uses the same store or project tries again.
pub(crate) fn dispose(console: &ConsoleSession) {
    let waiting = std::mem::take(&mut *WAITING.lock().unwrap_or_else(PoisonError::into_inner));
    for one in waiting {
        if crate::shutdown::should_unwind() {
            return;
        }
        match one {
            Waiting::Store(target) => {
                for error in brokkr_build_store::dispose(&target).failures {
                    console.warn(&error.to_string());
                }
            }
            Waiting::Tree(tree) => match std::fs::remove_dir_all(&tree) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => console.warn(&format!(
                    "could not remove {}: {error}",
                    output::path(&tree)
                )),
                _ => {}
            },
        }
    }
}

/// Open the store in `target`, and list it.
pub(crate) fn open(_hold: &LockGuard, target: &Path) -> Result<Store, DevError> {
    let store = Store::open(target)?;
    let target = target_of(&store);
    wait(Waiting::Store(target.to_owned()));
    if let Some(list) = crate::user_dirs::build_stores() {
        enlist(&list, target)
            .map_err(|error| DevError::io_at("cannot update the list of stores", &list, error))?;
    }
    Ok(store)
}

fn target_of(store: &Store) -> &Path {
    store.root().parent().unwrap_or(store.root())
}

fn enlist(list: &Path, target: &Path) -> io::Result<()> {
    let mut known = listed(list)?;
    if known.contains(target) {
        return Ok(());
    }
    known.retain(|target| target.join(CONTAINER).is_dir());
    known.insert(target.to_owned());
    if let Some(parent) = list.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A plan's paths are UTF-8, so a store in any other place holds nothing.
    let text: String = known
        .iter()
        .filter_map(|target| target.to_str())
        .filter(|target| !target.contains('\n'))
        .flat_map(|target| [target, "\n"])
        .collect();
    let partial = list.with_extension("partial");
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, list)
}

fn listed(list: &Path) -> io::Result<BTreeSet<PathBuf>> {
    match std::fs::read_to_string(list) {
        Ok(text) => Ok(text.lines().map(PathBuf::from).collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error),
    }
}

/// This machine's budget: the user-wide config's, or the defaults. No project
/// can set it, since it decides over every project's builds.
pub(crate) fn budget(console: &ConsoleSession) -> Result<Budget, DevError> {
    let sources = crate::config::compose_user_only(console)?;
    let limits = sources
        .user_layer()
        .map(|user| user.build_limits)
        .unwrap_or_default();
    Ok(Budget {
        max_bytes: limits.max_bytes,
        min_free_percent: Some(limits.free_percent.unwrap_or(MIN_FREE_PERCENT)),
    })
}

/// When the budget is applied.
pub(crate) enum When<'a> {
    /// Before this work is built. Its roots stay, and brokkr waits until the
    /// space is really free. The floor is then at least the one the disk gate
    /// refuses a build under, so nothing is refused that eviction can help.
    Before(&'a [Work]),
    /// After a build. What goes is deleted when the lock is released.
    After,
}

/// Apply the budget to every store of this host, `store` among them.
pub(crate) fn fit(
    console: &ConsoleSession,
    _hold: &LockGuard,
    store: &Store,
    budget: Budget,
    when: &When<'_>,
) -> Result<(), DevError> {
    let mut others = Vec::new();
    if let Some(list) = crate::user_dirs::build_stores() {
        let known = listed(&list)
            .map_err(|error| DevError::io_at("cannot read the list of stores", &list, error))?;
        for target in known {
            if target == target_of(store) {
                continue;
            }
            match Store::existing(&target) {
                Ok(Some(other)) => others.push(other),
                Ok(None) => {}
                // Another project's store must not stop this build.
                Err(error) => console.warn(&error.to_string()),
            }
        }
    }
    let stores: Vec<&Store> = std::iter::once(store).chain(&others).collect();
    let mut budget = budget;
    let (sparing, wait_for_it) = match when {
        When::Before(work) => {
            let gate = u8::try_from(crate::disk_gate::MIN_FREE_PERCENT).unwrap_or(u8::MAX);
            budget.min_free_percent = budget.min_free_percent.max(Some(gate));
            (Some(*work), true)
        }
        When::After => (None, false),
    };
    let evicted = enforce(&stores, budget, sparing, wait_for_it, &space)?;
    if evicted.bytes > 0 {
        for other in &others {
            wait(Waiting::Store(target_of(other).to_owned()));
        }
        console.run_msg(&format!(
            "evicted {} of builds unused for longest, to stay within the build budget",
            output::format_bytes(evicted.bytes)
        ));
    }
    if evicted.short > 0 {
        console.warn(&format!(
            "builds in use are {} over the build budget, and nothing more can be evicted; see \
             `brokkr man config build_budget`",
            output::format_bytes(evicted.short)
        ));
    }
    Ok(())
}

fn space(path: &Path) -> io::Result<Space> {
    let probe = crate::host::storage::probe_paths(&[path])
        .pop()
        .ok_or_else(|| io::Error::other("no filesystem was probed"))?;
    let own = |error: std::sync::Arc<io::Error>| io::Error::new(error.kind(), error);
    let space = probe.map_err(own)?.space.map_err(own)?;
    Ok(Space {
        available: space.available,
        total: space.total,
    })
}

/// The packages whose many test executables take at least half of what the
/// checkout has built, where that is a lot.
pub(crate) fn crowded(spending: &TestSpending) -> impl Iterator<Item = (&str, TestSpace)> {
    const EXECUTABLES: usize = 10;
    const BYTES: u64 = 5_000_000_000;
    spending
        .packages
        .iter()
        .filter(|(_, tests)| {
            tests.executables >= EXECUTABLES
                && tests.bytes >= BYTES
                && tests.bytes >= spending.bytes.div_ceil(2)
        })
        .map(|(package, tests)| (package.as_str(), *tests))
}

/// [`crowded`] in words.
pub(crate) fn crowded_line(package: &str, tests: TestSpace, spending: &TestSpending) -> String {
    format!(
        "package `{package}` has {} that take {} of {} of builds; modules of one test target \
         would be linked once",
        output::count(tests.executables, "test executable"),
        output::format_bytes(tests.bytes),
        output::format_bytes(spending.bytes),
    )
}

/// The store orders roots by own bytes. Keep those leaders and add the
/// largest closures, even when two roots share every unit.
fn shown_roots(bytes: impl Iterator<Item = u64>, limit: usize) -> BTreeSet<usize> {
    let mut ranked: Vec<_> = bytes.enumerate().collect();
    ranked.sort_by_key(|&(_, size)| std::cmp::Reverse(size));
    let own = 0..limit.min(ranked.len());
    own.chain(ranked.into_iter().take(limit).map(|(index, _)| index))
        .collect()
}

/// `brokkr env`'s rows for the store in `target`. Nothing if there is no store.
pub(crate) fn write_env(
    out: &mut impl io::Write,
    target: &Path,
    all: bool,
) -> Result<(), DevError> {
    const SHOWN: usize = 10;
    let Some(store) = Store::existing(target)? else {
        return Ok(());
    };
    let usage = store.usage()?;
    let size = output::format_bytes;
    writeln!(
        out,
        "{:<12} {} in {} ({} of it incremental), {} waiting for deletion",
        "builds:",
        size(usage.bytes),
        output::count(usage.directories, "unit"),
        size(usage.incremental),
        size(brokkr_build_store::trash_bytes(target)?),
    )?;
    let shown = shown_roots(usage.roots.iter().map(|root| root.bytes), SHOWN);
    let mut rest = 0;
    if !usage.roots.is_empty() {
        writeln!(out, "{:<12} {:>9} {:>9}  root", "", "own", "with deps")?;
    }
    for (index, root) in usage.roots.iter().enumerate() {
        if !all && !shown.contains(&index) {
            rest += root.own;
            continue;
        }
        let sweep = root.adhoc.as_ref().map_or_else(
            || root.sweep.clone(),
            |command| format!("{} ({command} by hand)", root.sweep),
        );
        let part = root
            .part
            .as_ref()
            .map_or_else(String::new, |part| format!(" for {part}"));
        writeln!(
            out,
            "{:<12} {:>9} {:>9}  {} {} {} ({}, {}{}), sweep {sweep}{part}, {}, in {}",
            "",
            size(root.own),
            size(root.bytes),
            root.package,
            root.kind,
            root.target,
            root.mode,
            root.platform,
            if root.dev {
                ""
            } else {
                ", without dev-dependencies"
            },
            root.operation,
            output::path(Path::new(&root.checkout)),
        )?;
    }
    if !all && usage.roots.len() > shown.len() {
        writeln!(
            out,
            "{:<12} {:>9} {:>9}  {} more, listed by `brokkr env --builds`",
            "",
            size(rest),
            "",
            output::count(usage.roots.len() - shown.len(), "root"),
        )?;
    }
    let checkouts: BTreeSet<&str> = usage.roots.iter().map(|r| r.checkout.as_str()).collect();
    for checkout in checkouts.into_iter().map(Path::new) {
        let spending = store.test_spending(checkout)?;
        for (package, tests) in crowded(&spending) {
            writeln!(
                out,
                "{:<12} in {}, {}",
                "",
                output::path(checkout),
                crowded_line(package, tests, &spending)
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_preview_keeps_both_columns_leaders_once() {
        let sizes = [100, 90, 50, 200];
        assert_eq!(shown_roots(sizes.into_iter(), 2), [0, 1, 3].into());
        assert_eq!(shown_roots(sizes.into_iter(), 10), [0, 1, 2, 3].into());
    }

    #[test]
    fn many_large_test_executables_are_pointed_out() {
        const GB: u64 = 1_000_000_000;
        let spending = |executables, bytes, all| TestSpending {
            bytes: all,
            packages: [("p".to_owned(), TestSpace { executables, bytes })].into(),
            sweeps: std::collections::BTreeMap::new(),
        };
        for (executables, bytes, all, said) in [
            (10, 5 * GB, 10 * GB, true),
            (9, 5 * GB, 10 * GB, false),
            (10, 4 * GB, 5 * GB, false),
            (10, 5 * GB, 10 * GB + 1, false),
        ] {
            let spending = spending(executables, bytes, all);
            assert_eq!(crowded(&spending).count(), usize::from(said));
        }
    }

    #[test]
    fn a_listed_store_stays_until_its_directory_is_gone() {
        let root = crate::test_scratch::SCRATCH.dir("build_store", "list");
        let list = root.join("state/build-stores");
        let (first, second, third) = (root.join("a"), root.join("b"), root.join("c"));
        for target in [&first, &second, &third] {
            std::fs::create_dir_all(target.join(CONTAINER)).unwrap();
        }
        enlist(&list, &first).unwrap();
        enlist(&list, &second).unwrap();
        enlist(&list, &first).unwrap();
        assert_eq!(
            listed(&list).unwrap(),
            BTreeSet::from([first.clone(), second.clone()])
        );
        std::fs::remove_dir_all(&first).unwrap();
        enlist(&list, &third).unwrap();
        assert_eq!(listed(&list).unwrap(), BTreeSet::from([second, third]));
    }
}
