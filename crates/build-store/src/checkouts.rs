//! Cargo hashes local paths relative to the workspace. Reserve path packages
//! before cargo runs, including dependencies a narrow selection didn't name.
//! Paths in records stay relative to target/ even for private builds.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension as _, params};

use crate::{Error, RunToken, Store, files, mint, records};

pub(crate) const COPIES: &str = ".checkouts";

/// Local packages in the resolved graph. Only Cargo's actual members
/// identify working directories which can be old checkout aliases.
#[derive(Default)]
pub struct Members {
    packages: Vec<(String, String, PathBuf)>,
    aliases: Vec<PathBuf>,
}

impl Members {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, name: &str, version: &str, dir: &Path, member: bool) {
        self.packages
            .push((name.to_owned(), version.to_owned(), dir.to_owned()));
        if member {
            self.aliases.push(dir.to_owned());
        }
    }

    pub(crate) fn names(&self) -> Vec<&str> {
        let members: HashSet<_> = self.aliases.iter().collect();
        self.packages
            .iter()
            .filter(|(_, _, dir)| members.contains(dir))
            .map(|(name, _, _)| name.as_str())
            .collect()
    }

    // Outside the workspace Cargo hashes the absolute source. Two
    // workspaces using that very same source can share it.
    fn keys<'a>(&'a self, root: &Path) -> impl Iterator<Item = (&'a str, &'a str, &'a str)> {
        self.packages
            .iter()
            .filter_map(move |(name, version, dir)| {
                Some((
                    name.as_str(),
                    version.as_str(),
                    dir.strip_prefix(root).ok()?.to_str()?,
                ))
            })
    }
}

impl crate::Listing {
    /// Look up a previous reservation without claiming a directory or
    /// borrowing another checkout's compiler messages.
    pub fn recorded_target(&self, checkout: &str) -> Result<Option<PathBuf>, Error> {
        let Some(stamp) = identity(Path::new(checkout))? else {
            return Ok(None);
        };
        let token = self
            .0
            .db()
            .query_row(
                "SELECT token FROM checkouts WHERE checkout = ?1 AND identity = ?2",
                params![checkout, stamp],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        let target = self.0.target();
        Ok(match token {
            Some(None) => Some(target),
            Some(Some(name)) if RunToken::parse(&name).is_some() => {
                Some(target.join(COPIES).join(name))
            }
            _ => None,
        })
    }
}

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
        if fold_members(conn, checkout, members)? {
            self.mark_stale();
        }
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
            let mut claim = conn
                .prepare_cached("INSERT OR IGNORE INTO shared_members VALUES (?1, ?2, ?3, ?4)")?;
            for (package, version, relative) in members.keys(path) {
                claim.execute(params![package, version, relative, checkout])?;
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
    let mut owners = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM shared_members WHERE package = ?1 AND version = ?2
          AND relative = ?3 AND checkout <> ?4)",
    )?;
    for (name, version, relative) in members.keys(Path::new(checkout)) {
        if owners.query_row(params![name, version, relative, checkout], |row| row.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Only Cargo's membership list can establish that an old working
/// directory belongs to this checkout. Prefer the shared build even
/// when the member ran first and the root got the redundant private one.
fn fold_members(conn: &Connection, root: &str, members: &Members) -> Result<bool, Error> {
    let mut statement =
        conn.prepare_cached("SELECT checkout, token FROM checkouts WHERE legacy = 'alias'")?;
    let mut old = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let root_token = old.remove(root).flatten();
    old.retain(|path, _| members.aliases.iter().any(|alias| alias == Path::new(path)));
    conn.execute(
        "UPDATE checkouts SET legacy = NULL WHERE checkout = ?1 AND legacy IS NOT NULL",
        [root],
    )?;
    if old.is_empty() {
        return Ok(false);
    }
    let shared = old.values().any(Option::is_none);
    if shared && root_token.is_some() {
        forget_builds(conn, root)?;
        conn.execute(
            "UPDATE checkouts SET token = NULL WHERE checkout = ?1",
            [root],
        )?;
    }
    // If a real copy was only built from members, keep one private
    // directory in place under its new owner.
    let mut adopt = !shared && root_token.is_none() && conflicts(conn, root, members)?;
    for (alias, token) in old {
        if token.is_none() || adopt {
            if token.is_some() {
                conn.execute(
                    "UPDATE checkouts SET token = NULL WHERE checkout = ?1",
                    [&alias],
                )?;
                conn.execute(
                    "UPDATE checkouts SET token = ?2 WHERE checkout = ?1",
                    params![root, token],
                )?;
                adopt = false;
            }
            conn.execute(
                "UPDATE OR IGNORE obligations SET checkout = ?2 WHERE checkout = ?1",
                [&alias, root],
            )?;
            conn.execute(
                "UPDATE configured SET checkout = ?2 WHERE checkout = ?1",
                [&alias, root],
            )?;
        }
        forget(conn, &alias)?;
    }
    Ok(true)
}

fn forget_builds(conn: &Connection, checkout: &str) -> Result<(), Error> {
    conn.execute("DELETE FROM obligations WHERE checkout = ?1", [checkout])?;
    conn.execute("DELETE FROM configured WHERE checkout = ?1", [checkout])?;
    Ok(())
}

fn forget(conn: &Connection, checkout: &str) -> Result<(), Error> {
    forget_builds(conn, checkout)?;
    conn.execute("DELETE FROM checkouts WHERE checkout = ?1", [checkout])?;
    conn.execute("DELETE FROM shared_members WHERE checkout = ?1", [checkout])?;
    Ok(())
}

/// A copy can arrive before the original's next metadata probe. Protect
/// units built from a member against that copy too. This inference only
/// reserves keys. It never moves obligations or removes a directory.
fn legacy_workspace(dir: &Path) -> &Path {
    dir.ancestors()
        .find(|ancestor| {
            std::fs::read_to_string(ancestor.join("Cargo.toml"))
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .is_some_and(|manifest| manifest.contains_key("workspace"))
        })
        .unwrap_or(dir)
}

/// Before recovery, give interrupted attempts the same config scope as
/// the obligations they can replace.
pub(crate) fn migrate_configs(conn: &Connection) -> Result<(), Error> {
    let mut owners = conn.prepare(
        "SELECT checkout FROM obligations UNION SELECT checkout FROM configured
         UNION SELECT checkout FROM attempts",
    )?;
    for owner in owners.query_map([], |row| row.get::<_, String>(0))? {
        let owner = owner?;
        let dir = Path::new(&owner);
        if let Some(config) = dir
            .ancestors()
            .take(2)
            .find(|dir| dir.join("brokkr.toml").is_file())
            .and_then(Path::to_str)
        {
            conn.execute(
                "UPDATE obligations SET config = ?2 WHERE checkout = ?1 AND adhoc = ''",
                [&owner, config],
            )?;
            conn.execute(
                "UPDATE attempts SET config = ?2 WHERE checkout = ?1 AND adhoc = ''",
                [&owner, config],
            )?;
            conn.execute(
                "UPDATE configured SET config = ?2 WHERE checkout = ?1",
                [&owner, config],
            )?;
        }
    }
    Ok(())
}

/// Versions 3 and 4 have no precise claims. After recovery, all surviving
/// shared units have closures, including those built only as dependencies.
/// Keep the old working directories as possible aliases until Cargo reports
/// their workspace membership.
pub(crate) fn recover_claims(conn: &Connection) -> Result<(), Error> {
    if conn.execute(
        "UPDATE checkouts SET legacy = 'alias' WHERE legacy = 'pending'",
        [],
    )? == 0
    {
        return Ok(());
    }
    let mut workspaces = HashMap::new();
    let units: HashMap<_, _> = records::directories(conn)?
        .into_iter()
        .filter(|dir| {
            !dir.path.starts_with(".checkouts/") && dir.package_id.starts_with("path+file://")
        })
        .map(|dir| (dir.id, dir))
        .collect();
    let closures = records::closures(conn)?;
    let mut roots = conn.prepare("SELECT DISTINCT checkout, closure FROM obligations")?;
    let mut rows = roots.query([])?;
    let mut claim = conn.prepare("INSERT OR IGNORE INTO shared_members VALUES (?1, ?2, ?3, ?4)")?;
    while let Some(row) = rows.next()? {
        let checkout: String = row.get(0)?;
        let closure: i64 = row.get(1)?;
        let workspace = workspaces
            .entry(checkout.clone())
            .or_insert_with(|| legacy_workspace(Path::new(&checkout)).to_owned());
        for unit in closures
            .get(&closure)
            .into_iter()
            .flatten()
            .filter_map(|id| units.get(id))
        {
            let Some((url, spec)) = unit.package_id["path+file://".len()..].split_once('#') else {
                continue;
            };
            let Ok(dir) = percent_encoding::percent_decode_str(url).decode_utf8() else {
                continue;
            };
            let version = spec.rsplit('@').next().unwrap_or(spec);
            if let Some(name) = Path::new(&unit.path)
                .parent()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
            {
                for base in [Path::new(&checkout), workspace] {
                    if let Ok(relative) = Path::new(dir.as_ref()).strip_prefix(base)
                        && let Some(relative) = relative.to_str()
                    {
                        claim.execute(params![name, version, relative, checkout])?;
                    }
                }
            }
        }
    }
    Ok(())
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
            forget(conn, &checkout)?;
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
