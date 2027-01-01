//! The build stores of this host: which there are, the budget over them, and
//! what is deleted once the lock is released.
//!
//! `brokkr_build_store` keeps one target directory's builds. The budget is the
//! host's, so every store that is opened is listed in the per-user state
//! directory, one path to a line. Only holders of the brokkr lock write that
//! list, collect or evict. A missing store drops out unless its path
//! still identifies a container with isolated targets to sweep.
//!
//! Deleting takes no lock. A command queues what it has moved aside, and
//! [`dispose`] deletes it after the command has let go of the lock and said
//! how it went.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use brokkr_build_store::{
    Budget, CONTAINER, Error, RootUsage, Space, Store, TestSpace, TestSpending, Work, enforce,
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

/// The integration harness starts the production binary, with a private
/// home and this absolute, canonical scratch root.
#[cfg(not(test))]
pub(crate) fn test_root() -> Option<PathBuf> {
    crate::startup::var_os(brokkr_child_env::TEST_SCRATCH_ENV).map(PathBuf::from)
}

/// Check before creation, resolving every existing ancestor. A missing
/// component followed by `..` must not turn into an escape after mkdir.
pub(crate) fn check_path(path: &Path) -> Result<(), crate::error::DevError> {
    let refused = || {
        crate::error::DevError::Refused(format!(
            "test build path outside scratch: {}",
            crate::output::path(path)
        ))
    };
    #[cfg(test)]
    let root = crate::test_scratch::SCRATCH
        .run_root()
        .ok_or_else(refused)?
        .canonicalize()?;
    #[cfg(not(test))]
    let Some(root) = test_root() else {
        return Ok(());
    };
    for ancestor in path.ancestors() {
        match ancestor.symlink_metadata() {
            Ok(_) if ancestor.canonicalize()?.starts_with(&root) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound && ancestor.file_name().is_some() => {}
            _ => return Err(refused()),
        }
    }
    Err(refused())
}

pub(crate) fn check_target(target: &Path) -> Result<(), DevError> {
    #[cfg(not(test))]
    if test_root().is_none() {
        return Ok(());
    }
    check_path(target)?;
    let root = target.join(CONTAINER);
    check_path(&root)?;
    for name in [
        ".brokkr-build-store",
        "owner",
        "records.db",
        "records.db-wal",
        "records.db-shm",
        "records.db-journal",
        "trash",
        "target",
        "attempts",
    ] {
        check_path(&root.join(name))?;
    }
    Ok(())
}

pub(crate) fn listing(target: &Path) -> Result<Option<brokkr_build_store::Listing>, DevError> {
    check_target(target)?;
    if let Some(scratch) = crate::user_dirs::brokkr_state_dir().filter(|path| path.is_dir()) {
        check_path(&scratch)?;
        Ok(Store::existing_in(target, &scratch)?)
    } else {
        Ok(Store::existing(target)?)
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
                if let Err(error) = check_target(&target) {
                    console.warn(&error.to_string());
                    continue;
                }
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

/// Admit a package discard without opening for store-wide collection.
pub(crate) fn for_discard(hold: &LockGuard, target: &Path) -> Result<Option<Store>, DevError> {
    check_target(target)?;
    let store = Store::for_budget(target, &hold.lock_metadata()?)?;
    if let Some(store) = &store {
        wait(Waiting::Store(target_of(store).to_owned()));
    }
    Ok(store)
}

/// Open the store in `target`, and list it.
pub(crate) fn open(hold: &LockGuard, target: &Path) -> Result<Store, DevError> {
    check_target(target)?;
    let store = Store::open(target, &hold.lock_metadata()?)?;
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

fn isolated_base(target: &Path) -> Option<&Path> {
    target
        .parent()
        .filter(|dir| dir.ends_with(crate::isolated_target::CONTAINER))
        .and_then(Path::parent)
}

fn enlist(list: &Path, target: &Path) -> io::Result<()> {
    let mut known = listed(list)?;
    if known.contains(target) {
        return Ok(());
    }
    // An interrupted rename can leave only a retired leaf. Keep one
    // route to each nonempty container even if its last store is gone.
    let mut bases = BTreeSet::new();
    known.retain(|path| {
        path.join(CONTAINER).is_dir()
            || isolated_base(path).is_some_and(|base| {
                bases.insert(base.to_owned())
                    && std::fs::read_dir(base.join(crate::isolated_target::CONTAINER))
                        .is_ok_and(|mut entries| entries.next().is_some())
            })
    });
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
    check_path(list).map_err(io::Error::other)?;
    match std::fs::read_to_string(list) {
        Ok(text) => {
            let paths: BTreeSet<_> = text.lines().map(PathBuf::from).collect();
            for path in &paths {
                check_path(path).map_err(io::Error::other)?;
            }
            Ok(paths)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error),
    }
}

/// This machine's budget: the user-wide config's, or the defaults. No project
/// can set it, since it decides over every project's builds.
pub(crate) fn budget(console: &ConsoleSession) -> Result<Budget, DevError> {
    #[cfg(test)]
    check_path(&crate::user_dirs::checked_home()?.unwrap_or_default())?;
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

/// Sweep before opening other stores for the budget, or taking the
/// shared container lock for a bench. A busy store waits for another run.
pub(crate) fn sweep_abandoned(console: &ConsoleSession, base: &Path, lock: &std::fs::Metadata) {
    use crate::isolated_target::{self, Scope, Selection};

    if !base.join(isolated_target::CONTAINER).is_dir() {
        return;
    }
    let access =
        check_target(base).and_then(|()| Ok(brokkr_build_store::reserve_existing(base, lock)?));
    let _access = match access {
        Ok(access) => access,
        Err(error) => {
            console.warn(&format!(
                "skipping isolated targets in {}: {error}",
                output::path(base)
            ));
            return;
        }
    };
    let swept = isolated_target::sweep(
        console,
        base,
        Scope {
            selection: Selection::Abandoned,
            preview: false,
        },
    );
    for failure in swept.failures {
        console.warn(&failure);
    }
    if swept.removed > 0 {
        console.run_msg(&format!(
            "removed {} in {}",
            output::count(swept.removed, "abandoned isolated target"),
            output::path(base)
        ));
    }
}

/// Apply the budget to every store of this host, `store` among them.
pub(crate) fn fit(
    console: &ConsoleSession,
    hold: &LockGuard,
    store: &Store,
    budget: Budget,
    when: &When<'_>,
) -> Result<(), DevError> {
    let lock = hold.lock_metadata()?;
    let mut others = Vec::new();
    if let Some(list) = crate::user_dirs::build_stores() {
        let known = listed(&list)
            .map_err(|error| DevError::io_at("cannot read the list of stores", &list, error))?;
        if matches!(when, When::Before(_)) {
            // A bench may have listed only the leaf store. Group those
            // by base so each container gets one pass, even after a rename.
            let bases: BTreeSet<_> = known
                .iter()
                .map(|target| isolated_base(target).unwrap_or(target))
                // A recipe already swept its base before taking a shared lock.
                .filter(|base| Some(*base) != isolated_base(target_of(store)))
                .collect();
            for base in bases {
                sweep_abandoned(console, base, &lock);
            }
        }
        for target in known {
            if target == target_of(store) {
                continue;
            }
            check_target(&target)?;
            match Store::for_budget(&target, &lock) {
                Ok(Some(other)) => others.push(other),
                Ok(None) => {}
                // Another project's store must not stop this build.
                Err(error) => console.warn(&format!(
                    "skipping build store {}: {error}",
                    output::path(&target)
                )),
            }
        }
    }
    fit_open(console, store, &others, budget, when)
}

fn fit_open(
    console: &ConsoleSession,
    store: &Store,
    others: &[Store],
    budget: Budget,
    when: &When<'_>,
) -> Result<(), DevError> {
    for other in others {
        wait(Waiting::Store(target_of(other).to_owned()));
    }
    let stores: Vec<&Store> = std::iter::once(store).chain(others).collect();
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

/// Keep the store leaders in both columns and this checkout's largest
/// builds even when a different project dominates a shared store.
fn shown_roots(rows: impl Iterator<Item = (u64, bool)>, limit: usize) -> BTreeSet<usize> {
    let mut ranked: Vec<_> = rows.enumerate().collect();
    let mut shown: BTreeSet<_> = (0..limit.min(ranked.len())).collect();
    shown.extend(
        ranked
            .iter()
            .filter(|(_, (_, local))| *local)
            .take(limit)
            .map(|(i, _)| *i),
    );
    ranked.sort_by_key(|&(_, (size, _))| std::cmp::Reverse(size));
    shown.extend(ranked.into_iter().take(limit).map(|(i, _)| i));
    shown
}

fn sweep(root: &RootUsage) -> String {
    let mut name = root.sweep.clone();
    if let Some(command) = &root.adhoc {
        name.push_str(&format!(" ({command} by hand)"));
    }
    if let Some(part) = &root.part {
        name.push_str(&format!(" for {part}"));
    }
    name
}

/// Detail keeps each obligation. In the preview a row owns what no
/// other closure needs, even if several sweeps use that closure.
fn rows(roots: &[RootUsage], all: bool) -> Vec<Vec<&RootUsage>> {
    if all {
        return roots.iter().map(|root| vec![root]).collect();
    }
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for root in roots {
        groups.entry(root.closure).or_default().push(root);
    }
    let mut rows: Vec<_> = groups.into_values().collect();
    rows.sort_by_key(|row| std::cmp::Reverse((row[0].group_own, row[0].bytes)));
    rows
}

/// A shared closure can also span operations or checkouts. Attach each
/// sweep to its own root description in that case.
fn describe(row: &[&RootUsage]) -> String {
    let mut names = BTreeMap::<_, Vec<_>>::new();
    for root in row {
        let target = format!(
            "{} {} {} ({}, {}{})",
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
        );
        names
            .entry((target, &root.operation, &root.checkout))
            .or_default()
            .push(sweep(root));
    }
    names
        .into_iter()
        .map(|((target, operation, checkout), sweeps)| {
            let label = if sweeps.len() == 1 { "sweep" } else { "sweeps" };
            format!(
                "{target}, {label} {}, {operation}, in {}",
                sweeps.join(", "),
                output::path(Path::new(checkout))
            )
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

/// `brokkr env`'s rows for the store in `target`. Nothing if there is no store.
pub(crate) fn write_env(
    out: &mut impl io::Write,
    target: &Path,
    checkout: Option<&Path>,
    all: bool,
) -> Result<(), DevError> {
    const SHOWN: usize = 10;
    let Some(store) = listing(target)? else {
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
    let rows = rows(&usage.roots, all);
    let local = |r: &&RootUsage| Some(Path::new(&r.checkout)) == checkout;
    let shown = shown_roots(
        rows.iter().map(|row| (row[0].bytes, row.iter().any(local))),
        SHOWN,
    );
    let mut rest = 0;
    if !usage.roots.is_empty() {
        writeln!(out, "{:<12} {:>9} {:>9}  root", "", "own", "with deps")?;
    }
    for (index, row) in rows.iter().enumerate() {
        let root = row[0];
        let own = if all { root.own } else { root.group_own };
        if !all && !shown.contains(&index) {
            rest += own;
            continue;
        }
        writeln!(
            out,
            "{:<12} {:>9} {:>9}  {}",
            "",
            size(own),
            size(root.bytes),
            describe(row)
        )?;
    }
    if !all && rows.len() > shown.len() {
        writeln!(
            out,
            "{:<12} {:>9} {:>9}  {} more, listed by `brokkr env --builds`",
            "",
            size(rest),
            "",
            output::count(rows.len() - shown.len(), "build"),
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
        let sizes = [
            (100, false),
            (90, false),
            (50, true),
            (200, false),
            (10, false),
        ];
        assert_eq!(shown_roots(sizes.into_iter(), 2), [0, 1, 2, 3].into());
        assert_eq!(shown_roots(sizes.into_iter(), 10), [0, 1, 2, 3, 4].into());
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
    fn other_stores_queue_trash_even_without_eviction() {
        let root = crate::test_scratch::SCRATCH.dir("build_store", "queue");
        let lock = root.metadata().unwrap();
        let own = Store::open(&root.join("own"), &lock).unwrap();
        let other = Store::open(&root.join("other"), &lock).unwrap();
        let target = target_of(&other).to_owned();
        fit_open(
            &ConsoleSession::new(),
            &own,
            &[other],
            Budget::default(),
            &When::After,
        )
        .unwrap();
        assert!(
            WAITING
                .lock()
                .unwrap()
                .iter()
                .any(|w| matches!(w, Waiting::Store(path) if path == &target))
        );
    }

    #[test]
    fn tests_refuse_a_host_list_or_a_list_naming_a_host_store() {
        let root = crate::test_scratch::SCRATCH.dir("build_store", "boundary");
        let list = root.join("build-stores");
        assert!(listed(Path::new(env!("CARGO_MANIFEST_DIR"))).is_err());
        std::fs::write(&list, env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(listed(&list).is_err());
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
