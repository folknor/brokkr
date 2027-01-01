//! Moving aside what nothing holds, and deleting it later.
//!
//! The disk is what gets listed, not the records, so a directory no plan or
//! record has goes too. Everything dead goes into one batch in `trash/` by
//! rename. A batch under its final name is complete, and whoever locks it
//! deletes it. Nobody needs brokkr's lock for that, so [`dispose`] runs after
//! it.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use rusqlite::Connection;

use crate::records::{self, Directory, write};
use crate::{CONTAINER, Error, Store, TRASH, closures, files, mint};

/// A batch being filled has this prefix. One left by a killed brokkr is
/// finished by the next collection.
const FILLING: &str = ".new-";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Collected {
    /// How many unit directories were moved aside.
    pub directories: usize,
    /// What they hold, as far as it was measured.
    pub bytes: u64,
    /// Another attempt may still need anything, so nothing was collected. The
    /// last one to be released collects.
    pub deferred: bool,
}

#[derive(Debug, Default)]
pub struct Disposed {
    pub batches: usize,
    pub bytes: u64,
    /// What couldn't be deleted. It stays in the trash for the next command.
    pub failures: Vec<Error>,
}

impl Store {
    /// Move aside every unit directory that no closure and no live attempt
    /// holds, with what those units left outside their directories. The caller
    /// needs brokkr's lock.
    pub fn collect(&self) -> Result<Collected, Error> {
        let db = self.db();
        write(&db, |conn| self.collect_in(conn))
    }

    fn collect_in(&self, conn: &Connection) -> Result<Collected, Error> {
        let Some(attempted) = self.attempted(conn)? else {
            return Ok(Collected {
                deferred: true,
                ..Collected::default()
            });
        };
        let known = records::directories(conn)?;
        let by_id: HashMap<i64, &str> = known
            .iter()
            .map(|dir| (dir.id, dir.path.as_str()))
            .collect();
        let retained = crate::checkouts::retained(conn)?;
        if retained.is_some() {
            closures::drop_missing_configs(conn)?;
        }
        closures::expire_adhoc(conn)?;
        let closures = records::closures(conn)?;
        let mut held: HashSet<&str> = closures
            .values()
            .flatten()
            .filter_map(|id| by_id.get(id).copied())
            .collect();
        // What only an attempt holds is dead once that is released.
        let mut more = retained.is_none();
        for path in &attempted.directories {
            more |= held.insert(path);
        }
        let mut batch = Batch::new(self)?;
        let target = self.target();
        let copies = target.join(crate::checkouts::COPIES);
        let tokens = crate::checkouts::private_targets(&copies)?;
        self.take_outside(
            conn,
            |dir| held.contains(dir),
            &attempted.outside,
            &mut batch,
        )?;
        let sizes: HashMap<&str, u64> = known
            .iter()
            .map(|dir| (dir.path.as_str(), dir.bytes.unwrap_or(0)))
            .collect();
        let mut collected = Collected::default();
        let recorded = known.iter().map(|dir| dir.path.clone());
        let mut units = unit_directories(&target)?;
        for token in &tokens {
            let prefix = format!("{}/{token}", crate::checkouts::COPIES);
            for unit in unit_directories(&target.join(&prefix))? {
                units.push(format!("{prefix}/{unit}"));
            }
        }
        for path in units.into_iter().chain(recorded) {
            if held.contains(path.as_str()) {
                continue;
            }
            let from = target.join(&path);
            if batch.take(&from)? {
                collected.directories += 1;
                collected.bytes += sizes.get(path.as_str()).copied().unwrap_or(0);
                // The package's directory, unless it has other units.
                if let Some(package) = from.parent() {
                    std::fs::remove_dir(package).ok();
                }
            }
        }
        for dir in &known {
            if !held.contains(dir.path.as_str()) {
                conn.prepare_cached("DELETE FROM directories WHERE id = ?1")?
                    .execute([dir.id])?;
            } else if dir.unfinished && !attempted.directories.contains(&dir.path) {
                self.clear_unfinished(conn, dir, &mut batch)?;
            }
        }
        conn.execute(
            "DELETE FROM closures WHERE id NOT IN (SELECT closure FROM obligations)",
            [],
        )?;
        if let Some(retained) = retained {
            for token in tokens {
                if !retained.contains(&token) {
                    batch.take(&copies.join(token))?;
                }
            }
        }
        batch.bytes += collected.bytes;
        batch.close()?;
        self.stale.store(more, Ordering::SeqCst);
        Ok(collected)
    }

    /// Clear the directory of a unit a killed build didn't finish. A killed
    /// compiler leaves files under names no later one uses again. Incremental
    /// state stays, since rustc cleans that up itself.
    fn clear_unfinished(
        &self,
        conn: &Connection,
        unit: &Directory,
        batch: &mut Batch<'_>,
    ) -> Result<(), Error> {
        let dir = self.target().join(&unit.path);
        if !closures::finished(&dir)? {
            for entry in files::list(&dir)? {
                if entry.file_name() != files::INCREMENTAL {
                    batch.take(&entry.path())?;
                }
            }
            let mut left = files::measure(&dir);
            for path in records::documentation(conn, unit.id)? {
                if let Some(left) = &mut left
                    && let Some(written) = files::measure(&self.target().join(path))
                {
                    left.total += written.total;
                }
            }
            batch.bytes += unit
                .bytes
                .unwrap_or(0)
                .saturating_sub(left.map_or(0, |size| size.total));
            records::measured(conn, unit.id, left)?;
        }
        conn.prepare_cached("UPDATE directories SET unfinished = 0 WHERE id = ?1")?
            .execute([unit.id])?;
        Ok(())
    }

    /// Take what the units that aren't `living` left outside their
    /// directories. A name that a living unit also uses stays, unless the file
    /// there is the dead unit's: the link would keep its space, and cargo makes
    /// the living one's again. Nothing `in_use` is touched, since a build may
    /// be writing it.
    fn take_outside(
        &self,
        conn: &Connection,
        living: impl Fn(&str) -> bool,
        in_use: &HashSet<String>,
        batch: &mut Batch<'_>,
    ) -> Result<(), Error> {
        let mut statement = conn.prepare_cached(
            "SELECT directories.path, outside.path, outside.source
             FROM outside JOIN directories ON directories.id = outside.directory",
        )?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<(String, String, Option<String>)>, _>>()?;
        let claimed: HashSet<&str> = rows
            .iter()
            .filter(|(dir, _, _)| living(dir))
            .map(|(_, path, _)| path.as_str())
            .collect();
        let target = self.target();
        for (dir, path, source) in &rows {
            if living(dir) || in_use.contains(path) {
                continue;
            }
            let outside = target.join(path);
            let shared = claimed.contains(path.as_str());
            let ours = source
                .as_ref()
                .is_some_and(|source| same_file(&outside, &target.join(source)));
            if shared && !ours {
                continue;
            }
            batch.take(&outside)?;
            if !shared && source.is_some() {
                batch.take(&outside.with_extension("d"))?;
            }
        }
        Ok(())
    }

    /// Move aside the units `gone` picks by package ID, whatever holds them,
    /// with what they left outside their directories. The next build that
    /// needs them makes them again. Refused while an attempt is live.
    pub fn discard(&self, gone: impl Fn(&str) -> bool) -> Result<Collected, Error> {
        // Settle dead writers without collecting unrelated checkouts.
        self.recover()?;
        let db = self.db();
        write(&db, |conn| {
            if self
                .attempted(conn)?
                .is_none_or(|held| !held.directories.is_empty())
            {
                return Err(Error::Refused(format!(
                    "a build is using {}",
                    brokkr_paths::path(&self.root)
                )));
            }
            let target = self.target();
            let mut batch = Batch::new(self)?;
            let mut collected = Collected::default();
            let gone: Vec<Directory> = records::directories(conn)?
                .into_iter()
                .filter(|dir| gone(&dir.package_id))
                .collect();
            let paths: HashSet<&str> = gone.iter().map(|dir| dir.path.as_str()).collect();
            let living = |dir: &str| !paths.contains(dir);
            self.take_outside(conn, living, &HashSet::new(), &mut batch)?;
            for dir in &gone {
                if batch.take(&target.join(&dir.path))? {
                    collected.directories += 1;
                    collected.bytes += dir.bytes.unwrap_or(0);
                    records::measured(conn, dir.id, None)?;
                }
            }
            batch.bytes = collected.bytes;
            batch.close()?;
            Ok(collected)
        })
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Every `[TRIPLE/]PROFILE/build/PACKAGE/HASH`, relative to `target`. Only a
/// name that can be a hash of cargo's counts. A crate may be named `build`, and
/// a directory of its documentation or its own units must not pass for a
/// profile's.
fn unit_directories(target: &Path) -> Result<Vec<String>, Error> {
    const DOCUMENTATION: &str = "doc";
    let mut out = Vec::new();
    for outer in files::directories(target)? {
        if outer == DOCUMENTATION || outer == crate::checkouts::COPIES {
            continue;
        }
        let mut builds = Vec::new();
        if files::exists(&target.join(&outer).join("build"))? {
            builds.push(format!("{outer}/build"));
        } else {
            for profile in files::directories(&target.join(&outer))? {
                if profile != DOCUMENTATION {
                    builds.push(format!("{outer}/{profile}/build"));
                }
            }
        }
        for build in builds {
            for package in files::directories(&target.join(&build))? {
                let package = format!("{build}/{package}");
                for unit in files::directories(&target.join(&package))? {
                    if is_hash(&unit) {
                        out.push(format!("{package}/{unit}"));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Whether cargo could have named a unit's directory `name`.
pub(crate) fn is_hash(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// One lot of dead files on its way to the trash.
pub struct Batch<'s> {
    store: &'s Store,
    token: String,
    taken: usize,
    pub bytes: u64,
}

impl<'s> Batch<'s> {
    pub fn new(store: &'s Store) -> Result<Self, Error> {
        let trash = store.root.join(TRASH);
        for name in files::directories(&trash)? {
            if let Some(token) = name.strip_prefix(FILLING) {
                let from = trash.join(&name);
                let bytes = files::measure(&from).map_or(0, |size| size.total);
                files::rename(&from, &trash.join(format!("{token}.{bytes}")))?;
            }
        }
        Ok(Self {
            store,
            token: mint()?,
            taken: 0,
            bytes: 0,
        })
    }

    fn dir(&self) -> PathBuf {
        self.store
            .root
            .join(TRASH)
            .join(format!("{FILLING}{}", self.token))
    }

    /// Move `path` into the batch. `false` if there is nothing there.
    pub fn take(&mut self, path: &Path) -> Result<bool, Error> {
        if !files::exists(path)? {
            return Ok(false);
        }
        let dir = self.dir();
        if self.taken == 0 {
            files::create_dir_all(&dir)?;
        }
        let taken = files::rename(path, &dir.join(self.taken.to_string()))?;
        self.taken += 1;
        Ok(taken)
    }

    /// Hand the batch over for deletion.
    pub fn close(self) -> Result<(), Error> {
        if self.taken > 0 {
            let name = format!("{}.{}", self.token, self.bytes);
            files::rename(&self.dir(), &self.store.root.join(TRASH).join(name))?;
        }
        Ok(())
    }
}

/// What waits for deletion in `target`, as far as it was measured.
pub fn trash_bytes(target: &Path) -> Result<u64, Error> {
    Ok(batches(target)?.iter().map(|(_, bytes)| bytes).sum())
}

fn batches(target: &Path) -> Result<Vec<(PathBuf, u64)>, Error> {
    let trash = target.join(CONTAINER).join(TRASH);
    Ok(files::directories(&trash)?
        .iter()
        .filter_map(|name| {
            let (_, bytes) = name
                .split_once('.')
                .filter(|(token, _)| !token.is_empty())?;
            Some((trash.join(name), bytes.parse().ok()?))
        })
        .collect())
}

/// Delete what waits in `target`, apart from what another process is already
/// deleting. It needs no lock of brokkr's.
pub fn dispose(target: &Path) -> Disposed {
    empty(target, false)
}

/// As [`dispose`], and wait for what others are deleting.
pub fn wait_for_disposal(target: &Path) -> Disposed {
    empty(target, true)
}

fn empty(target: &Path, wait: bool) -> Disposed {
    let mut out = Disposed::default();
    let batches = match batches(target) {
        Ok(batches) => batches,
        Err(error) => {
            out.failures.push(error);
            return out;
        }
    };
    for (batch, bytes) in batches {
        match delete(&batch, wait) {
            Ok(true) => {
                out.batches += 1;
                out.bytes += bytes;
            }
            Ok(false) => {}
            Err(error) => out.failures.push(error),
        }
    }
    out
}

/// Dispose of a retired isolated target as a batch in its own container.
/// Keep its proof of ownership until only that file remains.
pub fn dispose_marked(batch: &Path, dir: &File) -> Result<(), Error> {
    use crate::ISOLATED_MARKER;
    if !lock_batch(batch, dir, false)? {
        return Ok(());
    }
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let fail = |e| Error::io("remove", batch, e);
    let meta = dir.metadata().map_err(fail)?;
    let current = batch.symlink_metadata().map_err(fail)?;
    if (current.dev(), current.ino()) != (meta.dev(), meta.ino())
        || !files::exists(&pinned.join(ISOLATED_MARKER))?
    {
        return Ok(());
    }
    if meta.mode() & 0o700 != 0o700 {
        dir.set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(fail)?;
    }
    for entry in files::list(&pinned)? {
        if entry.file_name() == ISOLATED_MARKER {
            continue;
        }
        if entry.file_type().map_err(fail)?.is_dir() {
            files::remove_tree(&entry.path())?;
        } else {
            files::remove_file(&entry.path())?;
        }
    }
    files::remove_file(&pinned.join(ISOLATED_MARKER))?;
    std::fs::remove_dir(batch).map_err(fail)
}

/// `false` if somebody else is deleting the batch, or has.
fn delete(batch: &Path, wait: bool) -> Result<bool, Error> {
    // The lock is on the directory itself, so it goes with it.
    let dir = match File::open(batch) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::io("open", batch, error)),
    };
    if !lock_batch(batch, &dir, wait)? {
        return Ok(false);
    }
    files::remove_tree(batch)?;
    Ok(true)
}

fn lock_batch(batch: &Path, dir: &File, wait: bool) -> Result<bool, Error> {
    let locked = if wait {
        dir.lock().map(|()| true)
    } else {
        match dir.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
    .map_err(|e| Error::io("lock", batch, e))?;
    Ok(locked && files::exists(batch)?)
}
