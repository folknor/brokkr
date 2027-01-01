//! Where brokkr's builds are kept inside a cargo target directory, and how long.
//!
//! A [`Store`] is `TARGET/.brokkr-build/`. Cargo writes to its `target/`; the
//! rest is records and what waits for deletion. Nothing outside it is touched.
//!
//! What a build proves is an *obligation*: one root (a cargo target in one mode)
//! of one sweep and operation in one workspace, scoped to its config for
//! configured builds. It holds a *closure*, the unit
//! directories that root needs, as of its latest plan. A unit directory
//! lives while a closure or a live [`Attempt`] holds it, and [`Store::collect`]
//! moves every other one aside.
//!
//! A build goes like this, under the lock that keeps other brokkrs away from
//! the target directory:
//!
//! 1. [`Store::open`], which also recovers what killed commands left.
//! 2. [`Store::reconcile`] with the builds the config asks for now.
//! 3. [`Store::begin`] for each request. It fills in the request's paths and
//!    writes it down, so whatever the build leaves can be accounted for.
//! 4. Start the front end with [`Attempt::request`], then [`Attempt::finish`],
//!    whether it passed, failed or was killed.
//! 5. Run what was built while the attempt lives, then [`Attempt::release`].
//! 6. When the lock is released, [`dispose`] deletes what was moved aside.
//!
//! Closures are replaced as soon as there is a plan, also when the build
//! fails: a dependency that left the graph isn't needed by any later build
//! either. Attempts may run side by side in one process or several.
//!
//! Records can be lost without harm. A directory nothing accounts for is
//! collected, and the next build makes it again.

mod attempt;
mod budget;
mod checkouts;
mod closures;
mod collect;
mod files;
mod libraries;
mod records;
mod usage;
mod validate;

use std::fmt;
use std::fs::{File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use brokkr_lock::RunToken;
use rusqlite::Connection;

pub use attempt::{Attempt, Built, Sweep, Work, orphan_request};
pub use budget::{Budget, Evicted, Space, enforce};
pub use checkouts::{Members, artifact_target};
pub use closures::{Census, CensusTarget, ConfiguredBuild};
pub use collect::{Collected, Disposed, dispose, trash_bytes, wait_for_disposal};
pub use libraries::pin_libraries;
pub use records::SCHEMA_VERSION;
pub use usage::{RootUsage, TestSpace, TestSpending, Usage};

/// The two independent promises made by a brokkr installation.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compatibility {
    pub build: Generation,
    pub coexistence: Generation,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generation {
    pub generation: u32,
    pub reason: String,
}

impl Compatibility {
    pub fn compiled() -> Option<Self> {
        Self::parse(include_bytes!("../../../compatibility.toml"))
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let doc: toml::Table = toml::from_slice(bytes).ok()?;
        if !doc.values().all(toml::Value::is_table) {
            return None;
        }
        let value: Self = doc.try_into().ok()?;
        for item in [&value.build, &value.coexistence] {
            if item.reason.trim().is_empty() || item.reason.contains(char::is_control) {
                return None;
            }
        }
        Some(value)
    }
}

/// The store's directory inside the target directory.
pub const CONTAINER: &str = ".brokkr-build";

const TARGET: &str = "target";
const ATTEMPTS: &str = "attempts";
const TRASH: &str = "trash";
const RECORDS: &str = "records.db";

/// Proves that brokkr made the container. A custom target spec can give a
/// cargo directory any name.
const MARKER: &str = ".brokkr-build-store";
const MARKER_LINE: &str = "brokkr build store v1\n";

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by brokkr.\n\
# For information about cache directory tags see https://bford.info/cachedir/\n";

/// One target directory's builds.
pub struct Store {
    root: PathBuf,
    db: Mutex<Connection>,
    _access: Option<File>,
    /// Tells the ad hoc builds of this command from an earlier one's.
    session: String,
    /// Something may be dead: set until a collection has run, and whenever an
    /// obligation lets go of a closure.
    stale: AtomicBool,
}

/// A listing needs no reservation and cannot start a build or evict one.
pub struct Listing(Store);

impl Listing {
    pub fn usage(&self) -> Result<Usage, Error> {
        self.0.usage()
    }

    pub fn test_spending(&self, checkout: &Path) -> Result<TestSpending, Error> {
        self.0.test_spending(checkout)
    }
}

impl Store {
    /// The store in `target`, which is made if need be. What killed commands
    /// left is settled and collected first: their finished work is kept and
    /// the rest is moved aside. Pass metadata from the held lock descriptor.
    pub fn open(target: &Path, lock: &Metadata) -> Result<Self, Error> {
        files::create_dir_all(target)?;
        let root = canonical(target)?.join(CONTAINER);
        claim(&root)?;
        let access = admit(&root, lock)?;
        for name in [TARGET, ATTEMPTS, TRASH] {
            files::create_dir_all(&root.join(name))?;
        }
        let store = Self::with_records(
            root.clone(),
            records::open(&root.join(RECORDS))?,
            Some(access),
        )?;
        store.recover()?;
        store.collect()?;
        Ok(store)
    }

    /// Check for records without opening SQLite. Maintenance must admit the
    /// store even when its schema is too old for a listing.
    pub fn has_records(target: &Path) -> Result<bool, Error> {
        let root = target.join(CONTAINER);
        if !files::exists(&root)? {
            return Ok(false);
        }
        if !marked(&root)? {
            return Err(foreign(&root));
        }
        files::exists(&root.join(RECORDS))
    }

    /// A read-only listing if the records already have the current schema.
    pub fn existing(target: &Path) -> Result<Option<Listing>, Error> {
        Self::existing_in(target, target)
    }

    /// As [`Self::existing`], with scratch space outside the target directory.
    pub fn existing_in(target: &Path, scratch: &Path) -> Result<Option<Listing>, Error> {
        if !Self::has_records(target)? {
            return Ok(None);
        }
        let root = canonical(target)?.join(CONTAINER);
        let Some(db) = records::listing(&root.join(RECORDS), scratch)? else {
            return Ok(None);
        };
        Ok(Some(Listing(Self::with_records(root, db, None)?)))
    }

    /// Open for budget enforcement without creating a missing store.
    pub fn for_budget(target: &Path, lock: &Metadata) -> Result<Option<Self>, Error> {
        if !Self::has_records(target)? {
            return Ok(None);
        }
        let root = canonical(target)?.join(CONTAINER);
        let access = admit(&root, lock)?;
        let Some(db) = records::existing(&root.join(RECORDS))? else {
            return Ok(None);
        };
        Self::with_records(root, db, Some(access)).map(Some)
    }

    fn with_records(root: PathBuf, db: Connection, access: Option<File>) -> Result<Self, Error> {
        Ok(Self {
            root,
            db: Mutex::new(db),
            _access: access,
            session: mint()?,
            stale: AtomicBool::new(true),
        })
    }

    /// `TARGET/.brokkr-build`, with links in `TARGET` resolved.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The shared cargo directory and base for recorded paths.
    pub fn target(&self) -> PathBuf {
        self.root.join(TARGET)
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mark_stale(&self) {
        self.stale.store(true, Ordering::SeqCst);
    }
}

/// Reserve an existing store before sweeping adjacent caches. Even the
/// first opener holds the marker before there are records to look up.
pub fn reserve_existing(target: &Path, lock: &Metadata) -> Result<Option<File>, Error> {
    let root = target.join(CONTAINER);
    if marked(&root)? {
        admit(&root, lock).map(Some)
    } else {
        Ok(None)
    }
}

/// Exclude admissions while retiring a cache. Never consult the
/// stale owner file. The gate covers the gap in
/// the marker's exclusive-to-shared downgrade. An interrupted removal may
/// already have removed the marker.
pub fn idle_store(root: &Path) -> io::Result<Option<Vec<File>>> {
    use std::fs::TryLockError;

    let idle = |file: &File| match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "build store is in use, wait for the other command to finish",
        )),
        Err(TryLockError::Error(error)) => Err(error),
    };
    match std::fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return Ok(None),
        Ok(_) => {}
    }
    let gate = File::open(root)?;
    idle(&gate)?;
    let marker = root.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(meta) if meta.is_file() => idle(&File::open(marker)?)?,
        Ok(_) => {}
    }
    // Keep attempt directories locked through retirement too. A front
    // end forked before its owner died may still be starting up.
    let mut gates = vec![gate];
    match std::fs::read_dir(root.join(ATTEMPTS)) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    let attempt = File::open(entry.path())?;
                    idle(&attempt)?;
                    gates.push(attempt);
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(Some(gates))
}

fn lock_identity(lock: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt as _;
    format!("{}:{}", lock.dev(), lock.ino())
}

/// Only a fresh exclusive holder may reap. A previous holder can still
/// have the marker open while recording history after releasing that lock.
/// Keep the gate through the marker probe and owner read, as in admission.
pub fn may_reap(root: &Path, lock: &Metadata, mut retry: impl FnMut() -> bool) -> io::Result<bool> {
    use std::fs::TryLockError;

    let gate = File::open(root)?;
    loop {
        match gate.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if retry() => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let path = root.join(MARKER);
    let marker = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => File::open(path)?,
        Ok(_) => return Err(io::Error::other("expected a regular store marker")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    match marker.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => {
            let path = root.join("owner");
            if !std::fs::symlink_metadata(&path)?.is_file() {
                return Err(io::Error::other("expected a regular store owner file"));
            }
            Ok(std::fs::read_to_string(path)? == lock_identity(lock))
        }
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Serialize only admission on the directory. The marker stays shared-locked
/// throughout use. No contender can enter during the non-atomic downgrade,
/// and after a crash the next exclusive owner replaces any stale identity.
fn admit(root: &Path, lock: &Metadata) -> Result<File, Error> {
    use std::fs::TryLockError;
    use std::io::Write as _;

    let fail = |e| Error::io("lock", root, e);
    let gate = File::open(root).map_err(fail)?;
    gate.lock().map_err(fail)?;
    let marker = File::open(root.join(MARKER)).map_err(fail)?;
    let owner = root.join("owner");
    let identity = lock_identity(lock);
    match marker.try_lock() {
        Ok(()) => {
            let matches = std::fs::symlink_metadata(&owner)
                .is_ok_and(|m| m.is_file() && m.len() == identity.len() as u64)
                && std::fs::read(&owner).is_ok_and(|bytes| bytes == identity.as_bytes());
            if !matches {
                files::remove_file(&owner)?;
                File::create_new(&owner)
                    .and_then(|mut file| file.write_all(identity.as_bytes()))
                    .map_err(|e| Error::io("write", &owner, e))?;
            }
        }
        Err(TryLockError::WouldBlock) => {
            let other =
                std::fs::read_to_string(&owner).map_err(|e| Error::io("read", &owner, e))?;
            if identity != other {
                return Err(Error::Refused(format!(
                    "build store {} is in use under another brokkr lock (device:inode {other}, \
                     ours {identity}). Wait for it to finish, share the same ~/.brokkr/brokkr.lock \
                     or use a separate target directory",
                    brokkr_paths::path(root)
                )));
            }
        }
        Err(TryLockError::Error(error)) => return Err(fail(error)),
    }
    marker.lock_shared().map_err(fail)?;
    Ok(marker)
}

/// Make `root` ours, or refuse a directory somebody else made.
fn claim(root: &Path) -> Result<(), Error> {
    if marked(root)? {
        return Ok(());
    }
    match std::fs::create_dir(root) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            return Err(Error::io("create", root, error));
        }
        _ => {}
    }
    // A claim that was killed leaves nothing, or a marker cut short.
    for entry in files::list(root)? {
        if entry.file_name() != MARKER {
            return Err(foreign(root));
        }
    }
    let marker = root.join(MARKER);
    std::fs::write(&marker, MARKER_LINE).map_err(|e| Error::io("write", &marker, e))?;
    let tag = root.join("CACHEDIR.TAG");
    std::fs::write(&tag, CACHEDIR_TAG).map_err(|e| Error::io("write", &tag, e))
}

fn marked(root: &Path) -> Result<bool, Error> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if !meta.is_dir() => return Err(foreign(root)),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::io("inspect", root, error)),
    }
    let marker = root.join(MARKER);
    match std::fs::read(&marker) {
        Ok(found) => Ok(found == MARKER_LINE.as_bytes()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::io("read", &marker, error)),
    }
}

fn foreign(root: &Path) -> Error {
    Error::Refused(format!(
        "{} exists and brokkr didn't make it, so brokkr will not build in it or delete from it; \
         move it away",
        brokkr_paths::path(root)
    ))
}

fn canonical(path: &Path) -> Result<PathBuf, Error> {
    std::fs::canonicalize(path).map_err(|e| Error::io("resolve", path, e))
}

fn mint() -> Result<String, Error> {
    RunToken::try_mint()
        .map(|token| token.as_str().to_owned())
        .map_err(|e| Error::io("read", Path::new("/dev/urandom"), e))
}

/// Why the store couldn't do what was asked.
#[derive(Debug)]
pub enum Error {
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Records(brokkr_sqlite::Error),
    Plan(brokkr_build_plan::Error),
    Refused(String),
}

impl Error {
    fn io(action: &'static str, path: &Path, source: io::Error) -> Self {
        Self::Io {
            action,
            path: path.to_owned(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => write!(f, "cannot {action} {}: {source}", brokkr_paths::path(path)),
            Self::Records(error) => write!(f, "the build store's records failed: {error}"),
            Self::Plan(error) => error.fmt(f),
            Self::Refused(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Plan(error) => Some(error),
            Self::Records(_) | Self::Refused(_) => None,
        }
    }
}

impl From<brokkr_sqlite::Error> for Error {
    fn from(error: brokkr_sqlite::Error) -> Self {
        Self::Records(error)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Records(error.into())
    }
}

impl From<brokkr_build_plan::Error> for Error {
    fn from(error: brokkr_build_plan::Error) -> Self {
        Self::Plan(error)
    }
}

#[cfg(test)]
mod tests;
