//! Where brokkr's builds are kept inside a cargo target directory, and how long.
//!
//! A [`Store`] is `TARGET/.brokkr-build/`. Cargo writes to its `target/`; the
//! rest is records and what waits for deletion. Nothing outside it is touched.
//!
//! What a build proves is an *obligation*: one root (a cargo target in one mode)
//! of one sweep and operation in one checkout. It holds a *closure*, the unit
//! directories that root needs, for its current definition. A unit directory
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
mod closures;
mod collect;
mod files;
mod libraries;
mod records;
mod usage;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use brokkr_lock::RunToken;
use rusqlite::Connection;

pub use attempt::{Attempt, Built, Sweep, Work};
pub use budget::{Budget, Evicted, Space, enforce};
pub use closures::{Census, CensusTarget, ConfiguredBuild};
pub use collect::{Collected, Disposed, dispose, trash_bytes, wait_for_disposal};
pub use libraries::pin_libraries;
pub use usage::{RootUsage, TestSpace, TestSpending, Usage};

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
    /// Tells the ad hoc builds of this command from an earlier one's.
    session: String,
    /// Something may be dead: set until a collection has run, and whenever an
    /// obligation lets go of a closure.
    stale: AtomicBool,
}

impl Store {
    /// The store in `target`, which is made if need be. What killed commands
    /// left is settled and collected first: their finished work is kept and
    /// the rest is moved aside.
    pub fn open(target: &Path) -> Result<Self, Error> {
        files::create_dir_all(target)?;
        let root = canonical(target)?.join(CONTAINER);
        claim(&root)?;
        for name in [TARGET, ATTEMPTS, TRASH] {
            files::create_dir_all(&root.join(name))?;
        }
        let store = Self::with_records(root.clone(), records::open(&root.join(RECORDS))?)?;
        store.recover()?;
        store.collect()?;
        Ok(store)
    }

    /// The store in `target` if there is one. It recovers nothing.
    pub fn existing(target: &Path) -> Result<Option<Self>, Error> {
        let root = target.join(CONTAINER);
        if !files::exists(&root)? {
            return Ok(None);
        }
        let root = canonical(target)?.join(CONTAINER);
        if !marked(&root)? {
            return Err(foreign(&root));
        }
        match records::existing(&root.join(RECORDS))? {
            Some(db) => Self::with_records(root, db).map(Some),
            None => Ok(None),
        }
    }

    fn with_records(root: PathBuf, db: Connection) -> Result<Self, Error> {
        Ok(Self {
            root,
            db: Mutex::new(db),
            session: mint()?,
            stale: AtomicBool::new(true),
        })
    }

    /// `TARGET/.brokkr-build`, with links in `TARGET` resolved.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Cargo's target directory for every build in the store.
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
