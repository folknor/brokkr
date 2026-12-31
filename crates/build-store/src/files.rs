//! File operations whose errors name the path, and the size of a unit's
//! directory.

use std::collections::HashSet;
use std::fs::{self, DirEntry};
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use crate::Error;

/// What the front end calls the incremental state in a unit's directory.
pub const INCREMENTAL: &str = "incremental";

pub fn create_dir_all(path: &Path) -> Result<(), Error> {
    fs::create_dir_all(path).map_err(|e| Error::io("create", path, e))
}

pub fn exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if absent(&error) => Ok(false),
        Err(error) => Err(Error::io("inspect", path, error)),
    }
}

fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The entries of `path`, none if there is no such directory.
pub fn list(path: &Path) -> Result<Vec<DirEntry>, Error> {
    let fail = |error| Error::io("list", path, error);
    match fs::read_dir(path) {
        Ok(entries) => entries.collect::<Result<_, _>>().map_err(fail),
        Err(error) if absent(&error) => Ok(Vec::new()),
        Err(error) => Err(fail(error)),
    }
}

/// The real directories in `path`, by name. Names that aren't UTF-8 can't be
/// cargo's, since its plan couldn't have held them.
pub fn directories(path: &Path) -> Result<Vec<String>, Error> {
    Ok(list(path)?
        .into_iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect())
}

/// Rename `from` to `to`. `false` if `from` isn't there.
pub fn rename(from: &Path, to: &Path) -> Result<bool, Error> {
    match fs::rename(from, to) {
        Ok(()) => Ok(true),
        Err(error) if absent(&error) && !exists(from)? => Ok(false),
        Err(error) => Err(Error::io("move aside", from, error)),
    }
}

pub fn remove_file(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Err(error) if !absent(&error) => Err(Error::io("remove", path, error)),
        _ => Ok(()),
    }
}

/// Remove a tree of ours, also when a build script took write permission from
/// a directory in it.
pub fn remove_tree(path: &Path) -> Result<(), Error> {
    let first = match fs::remove_dir_all(path) {
        Ok(()) => return Ok(()),
        Err(error) if absent(&error) && !exists(path)? => return Ok(()),
        Err(error) => error,
    };
    if first.kind() == io::ErrorKind::PermissionDenied {
        open_up(path)?;
        return fs::remove_dir_all(path).map_err(|e| Error::io("remove", path, e));
    }
    Err(Error::io("remove", path, first))
}

fn open_up(path: &Path) -> Result<(), Error> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| Error::io("change the mode of", path, e))?;
    for entry in list(path)? {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            open_up(&entry.path())?;
        }
    }
    Ok(())
}

/// Allocated bytes, each inode counted once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub total: u64,
    /// What deleting the incremental state alone would free.
    pub incremental: u64,
}

/// `None` if there is no directory at `path`. What can't be read, or goes
/// while it's being read, isn't counted.
pub fn measure(path: &Path) -> Option<Size> {
    let own = fs::symlink_metadata(path).ok()?;
    let mut seen = HashSet::new();
    let mut total = own.blocks() * 512;
    let mut state = None;
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        // Last, so a file it shares with the unit's output counts there.
        if entry.file_name() == INCREMENTAL {
            state = Some(entry.path());
        } else {
            total += tree(&entry.path(), &mut seen);
        }
    }
    let incremental = state.map_or(0, |path| tree(&path, &mut seen));
    Some(Size {
        total: total + incremental,
        incremental,
    })
}

fn tree(path: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
    let mut total = 0;
    let mut todo = vec![path.to_owned()];
    while let Some(path) = todo.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if seen.insert((meta.dev(), meta.ino())) {
            total += meta.blocks() * 512;
        }
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(&path)
        {
            todo.extend(entries.flatten().map(|entry| entry.path()));
        }
    }
    total
}
