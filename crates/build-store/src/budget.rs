//! The budget: a limit on what the stores of a host hold together, and a floor
//! under the free space of the filesystems they are on.
//!
//! It is a safety net under collection. The roots that were unused for longest
//! go first. A root loses its incremental state before its builds, and only
//! what no more recently used root needs. What a live attempt holds stays.

use std::collections::{HashMap, HashSet};
use std::io;
use std::num::NonZeroU64;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use rusqlite::Connection;

use crate::collect::Batch;
use crate::records::{self, Directory, Ids, write};
use crate::{Error, Store, Work, files, trash_bytes, wait_for_disposal};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    /// The most the stores may hold together, waiting deletions included.
    pub max_bytes: Option<u64>,
    /// The least share of each store's filesystem to keep free.
    pub min_free_percent: Option<u8>,
}

/// A filesystem's space as `statvfs` gives it.
#[derive(Debug, Clone, Copy)]
pub struct Space {
    pub available: u64,
    pub total: NonZeroU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Evicted {
    /// Roots that lost their builds.
    pub roots: usize,
    /// What was moved aside, incremental state of other roots included.
    pub bytes: u64,
    /// The budget is still exceeded, by about this much.
    pub short: u64,
}

/// Bring `stores` within `budget`. `sparing` is the work about to be built,
/// whose roots stay. With `wait`, this doesn't return before what was moved
/// aside is deleted, for a build that needs the space. The caller needs
/// brokkr's lock.
pub fn enforce(
    stores: &[&Store],
    budget: Budget,
    sparing: Option<&[Work]>,
    wait: bool,
    space: &dyn Fn(&Path) -> io::Result<Space>,
) -> Result<Evicted, Error> {
    let mut need = Need::of(stores, budget, space)?;
    if !need.any() {
        return Ok(Evicted::default());
    }
    // What is dead already goes before anything that lives.
    for store in stores {
        store.recover()?;
        store.collect()?;
    }
    need = Need::of(stores, budget, space)?;
    if wait {
        delete_waiting(stores)?;
        need = Need::of(stores, budget, space)?;
    } else {
        // It is as good as gone.
        for (store, filesystem) in stores.iter().zip(need.filesystems.clone()) {
            need.freed(filesystem, trash_bytes(target_of(store))?);
        }
    }
    if !need.any() {
        return Ok(Evicted::default());
    }
    let evicted = evict(stores, sparing, &mut need)?;
    if wait {
        delete_waiting(stores)?;
    }
    Ok(evicted)
}

fn target_of(store: &Store) -> &Path {
    store.root.parent().unwrap_or(&store.root)
}

fn delete_waiting(stores: &[&Store]) -> Result<(), Error> {
    for store in stores {
        if let Some(error) = wait_for_disposal(target_of(store)).failures.pop() {
            return Err(error);
        }
    }
    Ok(())
}

/// How much has to go, in all and from each filesystem.
#[derive(Clone)]
struct Need {
    total: u64,
    floors: HashMap<u64, u64>,
    /// Each store's filesystem, by device number.
    filesystems: Vec<u64>,
}

impl Need {
    fn of(
        stores: &[&Store],
        budget: Budget,
        space: &dyn Fn(&Path) -> io::Result<Space>,
    ) -> Result<Self, Error> {
        let mut out = Self {
            total: 0,
            floors: HashMap::new(),
            filesystems: Vec::with_capacity(stores.len()),
        };
        let mut held = 0_u64;
        for store in stores {
            let root = store.root();
            let filesystem = std::fs::metadata(root)
                .map_err(|e| Error::io("inspect", root, e))?
                .dev();
            out.filesystems.push(filesystem);
            if budget.max_bytes.is_some() {
                held += store.held_bytes()? + trash_bytes(target_of(store))?;
            }
            if let Some(percent) = budget.min_free_percent
                && !out.floors.contains_key(&filesystem)
            {
                let space = space(root).map_err(|e| Error::io("read the space of", root, e))?;
                let floor = space.total.get() / 100 * u64::from(percent);
                out.floors
                    .insert(filesystem, floor.saturating_sub(space.available));
            }
        }
        if let Some(max) = budget.max_bytes {
            out.total = held.saturating_sub(max);
        }
        Ok(out)
    }

    fn any(&self) -> bool {
        self.short() > 0
    }

    /// Whether freeing something on `filesystem` helps.
    fn on(&self, filesystem: u64) -> bool {
        self.total > 0 || self.floors.get(&filesystem).is_some_and(|&short| short > 0)
    }

    fn freed(&mut self, filesystem: u64, bytes: u64) {
        self.total = self.total.saturating_sub(bytes);
        if let Some(short) = self.floors.get_mut(&filesystem) {
            *short = short.saturating_sub(bytes);
        }
    }

    fn short(&self) -> u64 {
        self.floors.values().copied().fold(self.total, u64::max)
    }
}

struct Root {
    store: usize,
    id: i64,
    used: i64,
    closure: i64,
}

/// What eviction knows of one store, and what it has decided to take.
struct Contents<'s> {
    store: &'s Store,
    directories: HashMap<i64, Directory>,
    closures: HashMap<i64, Ids>,
    /// How many of the roots still standing need each directory.
    needed: HashMap<i64, usize>,
    /// Held by a live attempt.
    held: HashSet<i64>,
    revision: (i64, u64),
    expected: u64,
    dropped: Vec<i64>,
    /// With the size of the incremental state.
    stripped: Vec<(i64, u64)>,
}

// External commits and writes on this very connection respectively.
// Row IDs may have been reused since the cross-store ordering was computed.
fn revision(conn: &Connection) -> Result<(i64, u64), Error> {
    Ok((
        conn.query_row("PRAGMA data_version", [], |r| r.get(0))?,
        conn.total_changes(),
    ))
}

fn evict(stores: &[&Store], sparing: Option<&[Work]>, need: &mut Need) -> Result<Evicted, Error> {
    let mut contents = Vec::with_capacity(stores.len());
    let mut roots = Vec::new();
    for (index, store) in stores.iter().enumerate() {
        let (found, evictable) = Contents::of(store, index, sparing)?;
        contents.push(found);
        roots.extend(evictable);
    }
    roots.sort_by_key(|root| (root.used, root.store, root.id));
    let mut actual = need.clone();
    let mut out = Evicted::default();
    for root in roots {
        let filesystem = need.filesystems[root.store];
        let store = &mut contents[root.store];
        if !need.on(filesystem) {
            continue;
        }
        let state = store.strip(root.closure);
        need.freed(filesystem, state);
        store.expected += state;
        if !need.on(filesystem) {
            continue;
        }
        let builds = store.drop_root(&root);
        need.freed(filesystem, builds);
        store.expected += builds;
    }
    for (i, store) in contents.iter().enumerate() {
        if store.apply()? {
            actual.freed(actual.filesystems[i], store.expected);
            out.bytes += store.expected;
            out.roots += store.dropped.len();
        }
    }
    out.short = actual.short();
    Ok(out)
}

impl<'s> Contents<'s> {
    /// The store's contents, and the roots that may go.
    fn of(
        store: &'s Store,
        index: usize,
        sparing: Option<&[Work]>,
    ) -> Result<(Self, Vec<Root>), Error> {
        let db = store.db();
        let revision = revision(&db)?;
        let directories: HashMap<i64, Directory> = records::directories(&db)?
            .into_iter()
            .map(|dir| (dir.id, dir))
            .collect();
        let attempted = store.attempted(&db)?;
        let unresolved = attempted.is_none();
        let held = match attempted {
            Some(paths) => directories
                .values()
                .filter(|dir| paths.directories.contains(&dir.path))
                .map(|dir| dir.id)
                .collect(),
            None => directories.keys().copied().collect(),
        };
        let mut out = Self {
            store,
            directories,
            closures: records::closures(&db)?,
            needed: HashMap::new(),
            held,
            revision,
            expected: 0,
            dropped: Vec::new(),
            stripped: Vec::new(),
        };
        let mut evictable = Vec::new();
        for (root, spared) in standing(&db, index, sparing)? {
            for &id in out.closures.get(&root.closure).into_iter().flatten() {
                *out.needed.entry(id).or_default() += 1;
            }
            if !spared && !unresolved {
                evictable.push(root);
            }
        }
        Ok((out, evictable))
    }

    /// The directories only one root with `closure` still needs.
    fn own(&self, closure: i64) -> Vec<i64> {
        self.closures
            .get(&closure)
            .into_iter()
            .flatten()
            .copied()
            .filter(|id| self.needed.get(id) == Some(&1) && !self.held.contains(id))
            .collect()
    }

    /// Take the incremental state only `closure` needs, and return its size.
    fn strip(&mut self, closure: i64) -> u64 {
        let mut freed = 0;
        for id in self.own(closure) {
            if let Some(dir) = self.directories.get_mut(&id)
                && dir.incremental > 0
            {
                let bytes = std::mem::take(&mut dir.incremental);
                dir.bytes = dir.bytes.map(|all| all.saturating_sub(bytes));
                freed += bytes;
                self.stripped.push((id, bytes));
            }
        }
        freed
    }

    /// Take a root's builds, and return the size of what only it needed.
    fn drop_root(&mut self, root: &Root) -> u64 {
        let bytes = self
            .own(root.closure)
            .iter()
            .filter_map(|id| self.directories.get(id)?.bytes)
            .sum();
        for id in self.closures.get(&root.closure).into_iter().flatten() {
            if let Some(needed) = self.needed.get_mut(id) {
                *needed = needed.saturating_sub(1);
            }
        }
        self.dropped.push(root.id);
        bytes
    }

    fn apply(&self) -> Result<bool, Error> {
        if self.dropped.is_empty() && self.stripped.is_empty() {
            return Ok(false);
        }
        let db = self.store.db();
        let applied = write(&db, |conn| {
            let Some(live) = self.store.attempted(conn)? else {
                return Ok(false);
            };
            if revision(conn)? != self.revision
                || self
                    .stripped
                    .iter()
                    .any(|(id, _)| live.directories.contains(&self.directories[id].path))
            {
                return Ok(false);
            }
            let target = self.store.target();
            let mut batch = Batch::new(self.store)?;
            for (id, bytes) in &self.stripped {
                let Some(dir) = self.directories.get(id) else {
                    continue;
                };
                let path = target.join(&dir.path);
                batch.take(&path.join(files::INCREMENTAL))?;
                batch.bytes += bytes;
                records::measured(conn, *id, files::measure(&path))?;
            }
            batch.close()?;
            for id in &self.dropped {
                conn.prepare_cached("DELETE FROM obligations WHERE rowid = ?1")?
                    .execute([id])?;
            }
            Ok(true)
        })?;
        drop(db);
        if applied && !self.dropped.is_empty() {
            self.store.mark_stale();
            self.store.collect()?;
        }
        Ok(applied)
    }
}

/// Every root of a store, and whether `sparing` protects it.
fn standing(
    conn: &Connection,
    store: usize,
    sparing: Option<&[Work]>,
) -> Result<Vec<(Root, bool)>, Error> {
    let mut statement = conn.prepare_cached(
        "SELECT rowid, used, closure, checkout, adhoc, sweep, config FROM obligations",
    )?;
    let rows = statement.query_map([], |row| {
        let root = Root {
            store,
            id: row.get(0)?,
            used: row.get(1)?,
            closure: row.get(2)?,
        };
        let (checkout, adhoc, sweep): (String, String, String) =
            (row.get(3)?, row.get(4)?, row.get(5)?);
        let config: String = row.get(6)?;
        let spared = sparing.unwrap_or_default().iter().any(|work| {
            work.checkout == Path::new(&checkout)
                && work.scope() == config
                && work.sweep.columns() == (adhoc.as_str(), sweep.as_str())
        });
        Ok((root, spared))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
pub(crate) fn apply_after(store: &Store, start: impl FnOnce()) -> Result<bool, Error> {
    let (mut contents, roots) = Contents::of(store, 0, None)?;
    assert!(contents.strip(roots[0].closure) > 0);
    contents.drop_root(&roots[0]);
    start();
    contents.apply()
}
