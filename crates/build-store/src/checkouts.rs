//! Cargo hashes member paths relative to the workspace. Reserve member names
//! before cargo runs, including dependencies a narrow selection didn't name.
//! Paths in records stay relative to target/ even for private builds.

use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension as _, params};

use crate::{Error, RunToken, Store, files, mint, records};

pub(crate) const COPIES: &str = ".checkouts";

/// Workspace member names and their cargo package IDs.
pub type Members = BTreeMap<String, String>;

impl Store {
    /// Reserve the same directory a later build will use, for callers that
    /// need to set up the test environment before starting the build.
    pub fn cargo_target(&self, checkout: &Path, members: &Members) -> Result<PathBuf, Error> {
        let checkout = checkout
            .to_str()
            .ok_or_else(|| Error::Refused("non-UTF-8 checkout".into()))?;
        records::write(&self.db(), |conn| self.reserve(conn, checkout, members))
    }

    pub(crate) fn reserve(
        &self,
        conn: &Connection,
        checkout: &str,
        members: &Members,
    ) -> Result<PathBuf, Error> {
        let path = Path::new(checkout);
        let stamp = identity(path)?.ok_or_else(|| {
            Error::Refused(format!(
                "checkout {} has disappeared",
                brokkr_paths::path(path)
            ))
        })?;
        conn.execute(
            "INSERT OR IGNORE INTO checkouts(checkout, identity) VALUES (?1, ?2)",
            params![checkout, stamp],
        )?;
        let private = conn
            .query_row(
                "SELECT token FROM checkouts WHERE checkout = ?1 AND identity = ?2",
                params![checkout, stamp],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .ok_or_else(|| {
                Error::Refused(format!(
                    "checkout {} changed during the build",
                    brokkr_paths::path(path)
                ))
            })?;
        let token = if let Some(token) = private {
            token
        } else if conflicts(conn, checkout, members)? {
            let token = mint()?;
            conn.execute(
                "UPDATE checkouts SET token = ?2 WHERE checkout = ?1",
                params![checkout, token],
            )?;
            token
        } else {
            let mut claim =
                conn.prepare_cached("INSERT OR IGNORE INTO shared_members VALUES (?1, ?2)")?;
            for package in members.keys() {
                claim.execute(params![package, checkout])?;
            }
            return Ok(self.target());
        };
        if RunToken::parse(&token).is_none() {
            return Err(Error::Refused("invalid private target name".into()));
        }
        let parent = self.target().join(COPIES);
        let dir = parent.join(token);
        for path in [&parent, &dir] {
            if !files::exists(path)? {
                files::create_dir_all(path)?;
            }
            require_directory(path)?;
        }
        Ok(dir)
    }
}

fn require_directory(path: &Path) -> Result<(), Error> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| Error::io("inspect", path, e))?;
    if !meta.is_dir() {
        return Err(Error::Refused(format!(
            "{} is not a directory",
            brokkr_paths::path(path)
        )));
    }
    Ok(())
}

/// Collection must not follow a replacement link into another tree.
pub(crate) fn private_targets(parent: &Path) -> Result<Vec<String>, Error> {
    if !files::exists(parent)? {
        return Ok(Vec::new());
    }
    require_directory(parent)?;
    let mut tokens = Vec::new();
    for entry in files::list(parent)? {
        if let Ok(name) = entry.file_name().into_string()
            && RunToken::parse(&name).is_some()
        {
            require_directory(&entry.path())?;
            tokens.push(name);
        }
    }
    Ok(tokens)
}

fn conflicts(conn: &Connection, checkout: &str, members: &Members) -> Result<bool, Error> {
    let mut owners =
        conn.prepare_cached("SELECT checkout FROM shared_members WHERE package = ?1")?;
    let mut unknown = BTreeMap::new();
    for (name, id) in members {
        let mut rows = owners.query([name])?;
        let mut claimed = false;
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(0)? != checkout {
                return Ok(true);
            }
            claimed = true;
        }
        if !claimed {
            unknown.insert(name.as_str(), id.as_str());
        }
    }
    if unknown.is_empty() {
        return Ok(false);
    }
    // A member built only as a dependency has no obligation of its own.
    // Match its path source without the version in the package ID.
    fn source(id: &str) -> &str {
        id.split_once('#').map_or(id, |(path, _)| path)
    }
    let mut statement = conn.prepare_cached(
        "SELECT path, package_id FROM directories WHERE package_id LIKE 'path+%' AND path NOT GLOB '.checkouts/*'")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        if let Some(name) = Path::new(&path)
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            && let Some(id) = unknown.get(name)
            && source(id) != source(&row.get::<_, String>(1)?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// A removed scratch checkout may already have been recreated when we
// next open the store. Include birth time where available for inode reuse.
fn identity(path: &Path) -> Result<Option<String>, Error> {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let birth = meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            Ok(Some(format!("{}:{}:{birth}", meta.dev(), meta.ino())))
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(Error::io("inspect", path, e)),
    }
}

/// Retire an absent checkout's obligations and names together. Collection
/// removes its files in the same transaction. A live attempt may still
/// write common files even without a unit in its plan.
pub(crate) fn retained(conn: &Connection) -> Result<Option<HashSet<String>>, Error> {
    if conn.query_row("SELECT EXISTS(SELECT 1 FROM attempts)", [], |row| {
        row.get::<_, bool>(0)
    })? {
        return Ok(None);
    }
    let mut statement = conn.prepare_cached("SELECT checkout, identity, token FROM checkouts")?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut keep = HashSet::new();
    for (checkout, previous, token) in rows {
        let current = identity(Path::new(&checkout))?;
        if current.is_none() || previous.is_some() && previous != current {
            conn.execute("DELETE FROM obligations WHERE checkout = ?1", [&checkout])?;
            conn.execute("DELETE FROM configured WHERE checkout = ?1", [&checkout])?;
            conn.execute("DELETE FROM checkouts WHERE checkout = ?1", [&checkout])?;
            conn.execute(
                "DELETE FROM shared_members WHERE checkout = ?1",
                [&checkout],
            )?;
        } else {
            if previous.is_none() {
                conn.execute(
                    "UPDATE checkouts SET identity = ?2 WHERE checkout = ?1",
                    params![checkout, current],
                )?;
            }
            keep.extend(token);
        }
    }
    Ok(Some(keep))
}

/// The cargo root containing a program built in this store.
pub fn artifact_target(artifact: &Path) -> Option<&Path> {
    let base = artifact
        .ancestors()
        .find(|dir| dir.ends_with(Path::new(crate::CONTAINER).join(crate::TARGET)))?;
    let relative = artifact.strip_prefix(base).ok()?;
    if let Ok(private) = relative.strip_prefix(COPIES) {
        let token = private.iter().next()?.to_str()?;
        RunToken::parse(token)?;
        return artifact
            .ancestors()
            .find(|dir| dir.ends_with(Path::new(COPIES).join(token)));
    }
    Some(base)
}
