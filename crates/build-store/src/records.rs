//! The records: attempts, unit directories, closures and obligations.
//!
//! Paths are relative to the store's cargo target directory. A closure is the
//! sorted IDs of its directories, stored once however many roots share it.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use brokkr_sqlite::{Schema, Writable};
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::Error;

const SCHEMA: Schema = Schema {
    name: "brokkr build store",
    application_id: 0x6272_6273,
    version: 6,
    legacy_version_zero: false,
    legacy: &[],
};

/// Only stores older than version 3 need to start over.
const DROP: &str = "
DROP TABLE IF EXISTS shared_members;
DROP TABLE IF EXISTS checkouts;
DROP TABLE IF EXISTS configured;
DROP TABLE IF EXISTS selections;
DROP TABLE IF EXISTS obligations;
DROP TABLE IF EXISTS closures;
DROP TABLE IF EXISTS outside;
DROP TABLE IF EXISTS directories;
DROP TABLE IF EXISTS attempts;
";

const TABLES: &str = "
CREATE TABLE attempts (
    token TEXT PRIMARY KEY,
    checkout TEXT NOT NULL,
    adhoc TEXT NOT NULL,
    sweep TEXT NOT NULL,
    part TEXT NOT NULL,
    environment TEXT NOT NULL,
    session TEXT NOT NULL,
    settled INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE directories (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    package_id TEXT NOT NULL,
    bytes INTEGER,
    incremental INTEGER NOT NULL DEFAULT 0,
    -- A killed build may have left files in it that no later one replaces.
    unfinished INTEGER NOT NULL DEFAULT 0
) STRICT;
-- What a unit leaves outside its directory: a name cargo links its output to,
-- or a directory of documentation.
CREATE TABLE outside (
    directory INTEGER NOT NULL REFERENCES directories(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    source TEXT,
    PRIMARY KEY (directory, path)
) STRICT, WITHOUT ROWID;
CREATE TABLE closures (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    digest TEXT NOT NULL UNIQUE,
    directories BLOB NOT NULL
) STRICT;
";

const ROOTS: &str = "
CREATE TABLE obligations (
    id INTEGER PRIMARY KEY,
    checkout TEXT NOT NULL,
    adhoc TEXT NOT NULL,
    sweep TEXT NOT NULL,
    part TEXT NOT NULL,
    operation TEXT NOT NULL,
    -- Whether dev-dependencies took part in resolving features.
    dev INTEGER NOT NULL,
    package TEXT NOT NULL,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    mode TEXT NOT NULL,
    platform TEXT NOT NULL,
    definition TEXT NOT NULL,
    session TEXT NOT NULL,
    closure INTEGER NOT NULL REFERENCES closures(id),
    used INTEGER NOT NULL,
    config TEXT NOT NULL DEFAULT '',
    UNIQUE (checkout, config, adhoc, sweep, part, operation, dev, package, kind, target, mode, platform)
) STRICT;
CREATE INDEX obligations_closure ON obligations(closure);
-- The target selections whose plans had the root. It is gone when none of them
-- has it any more.
CREATE TABLE selections (
    obligation INTEGER NOT NULL REFERENCES obligations(id) ON DELETE CASCADE,
    targets TEXT NOT NULL,
    PRIMARY KEY (obligation, targets)
) STRICT, WITHOUT ROWID;
";

const CONFIGURED: &str = "
-- The builds the config asks for, as the last census of the checkout had them.
-- Without targets, every selection is one the config asks for.
CREATE TABLE configured (
    checkout TEXT NOT NULL,
    sweep TEXT NOT NULL,
    part TEXT NOT NULL,
    operation TEXT NOT NULL,
    targets TEXT
) STRICT;
CREATE INDEX configured_build ON configured(checkout, sweep, part, operation);
";

const CHECKOUTS: &str = "
CREATE TABLE checkouts (
    checkout TEXT PRIMARY KEY,
    identity TEXT,
    token TEXT UNIQUE
) STRICT;
INSERT INTO checkouts(checkout) SELECT checkout FROM obligations UNION SELECT checkout FROM attempts;
";

const PACKAGES: &str = "
CREATE TABLE shared_members (
    package TEXT NOT NULL,
    version TEXT NOT NULL,
    relative TEXT NOT NULL,
    checkout TEXT NOT NULL,
    PRIMARY KEY(package, version, relative, checkout)
) STRICT, WITHOUT ROWID;
ALTER TABLE checkouts ADD COLUMN legacy TEXT;
UPDATE checkouts SET legacy = 'pending';
ALTER TABLE attempts ADD COLUMN config TEXT NOT NULL DEFAULT '';
ALTER TABLE configured ADD COLUMN config TEXT NOT NULL DEFAULT '';
";

fn migrate(conn: &Connection, version: i64) -> Result<(), Error> {
    if version < 5 {
        migrate_to_five(conn, version)?;
    }
    conn.execute_batch(
        "ALTER TABLE configured ADD COLUMN packages TEXT;
         ALTER TABLE configured ADD COLUMN scope TEXT;
         ALTER TABLE selections ADD COLUMN evidence TEXT;",
    )?;
    Ok(())
}

/// Keep obligation IDs so selections still name the same roots. SQLite
/// requires a new table to change the unique key.
fn migrate_to_five(conn: &Connection, version: i64) -> Result<(), Error> {
    if version < 3 {
        // A crash before recovery must leave the reset pending.
        conn.execute_batch("CREATE TABLE IF NOT EXISTS reset_pending (id INTEGER)")?;
        conn.execute_batch(DROP)?;
        conn.execute_batch(TABLES)?;
        conn.execute_batch(CONFIGURED)?;
        conn.execute_batch(ROOTS)?;
    } else {
        conn.execute_batch(
            "
            DROP INDEX obligations_closure;
            ALTER TABLE obligations RENAME TO old_roots;
            ALTER TABLE selections RENAME TO old_selections;",
        )?;
        conn.execute_batch(ROOTS)?;
        conn.execute_batch(
            "
            INSERT INTO obligations SELECT *, '' FROM old_roots;
            INSERT INTO selections SELECT * FROM old_selections;
            DROP TABLE old_selections;
            DROP TABLE old_roots;",
        )?;
    }
    if version < 4 {
        conn.execute_batch(CHECKOUTS)?;
    } else {
        conn.execute_batch("DROP TABLE shared_members")?;
    }
    conn.execute_batch(PACKAGES)?;
    if version >= 3 {
        crate::checkouts::migrate_configs(conn)?;
    }
    Ok(())
}

pub fn open(path: &Path) -> Result<Connection, Error> {
    match prepare(Writable::create(path)?) {
        // Records brokkr can't read are worth nothing, and what they described
        // can be built again.
        Err(Error::Records(brokkr_sqlite::Error::Sqlite(error))) if corrupt(&error) => {
            for suffix in ["", "-wal", "-shm"] {
                let mut name = path.as_os_str().to_owned();
                name.push(suffix);
                crate::files::remove_file(Path::new(&name))?;
            }
            prepare(Writable::create(path)?)
        }
        opened => opened,
    }
}

pub fn existing(path: &Path) -> Result<Option<Connection>, Error> {
    Writable::existing(path)?.map(prepare).transpose()
}

const LIST_PREFIX: &str = ".brokkr-list-";

/// Every copy holds a shared lock from before creation through removal.
/// Only a listing that finds no others can discard interrupted copies.
fn listing_scratch(scratch: &Path) -> Result<std::fs::File, Error> {
    let guard = std::fs::File::open(scratch).map_err(|e| Error::io("open", scratch, e))?;
    if guard.try_lock().is_ok() {
        for name in crate::files::directories(scratch)? {
            if name
                .strip_prefix(LIST_PREFIX)
                .and_then(brokkr_lock::RunToken::parse)
                .is_some()
            {
                crate::files::remove_tree(&scratch.join(name))?;
            }
        }
    }
    guard
        .lock_shared()
        .map_err(|e| Error::io("lock", scratch, e))?;
    Ok(guard)
}

/// Read only current records. A normal SQLite read-only open can still
/// create or modify the WAL index. Keep that work on a private copy.
pub fn listing(path: &Path, scratch: &Path) -> Result<Option<Connection>, Error> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    let wal = path.with_extension("db-wal");
    let journal = path.with_extension("db-journal");
    let stamp = |file: &Path| match fs::metadata(file) {
        Ok(m) if m.is_file() => Ok(Some((m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))),
        Ok(_) => Err(Error::Refused(format!(
            "expected a regular file at {}",
            brokkr_paths::path(file)
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("inspect", file, e)),
    };
    let state = || Ok::<_, Error>((stamp(path)?, stamp(&wal)?, stamp(&journal)?));
    let before = state()?;
    if before.0.is_none() || before.2.is_some() {
        return Ok(None);
    }
    let _guard = listing_scratch(scratch)?;
    let dir = scratch.join(format!("{LIST_PREFIX}{}", crate::mint()?));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| Error::io("create", &dir, e))?;
    let snapshot = || {
        let copy = dir.join(crate::RECORDS);
        fs::copy(path, &copy).map_err(|e| Error::io("copy", path, e))?;
        if before.1.is_some() {
            fs::copy(&wal, copy.with_extension("db-wal"))
                .map_err(|e| Error::io("copy", &wal, e))?;
        }
        if state()? != before {
            return Err(Error::Refused(
                "build records changed during listing".into(),
            ));
        }
        let Some(conn) = brokkr_sqlite::read_existing(&copy)? else {
            return Ok(None);
        };
        conn.execute_batch("BEGIN")?;
        Ok((SCHEMA.inspect(&conn)?.version == SCHEMA.version).then_some(conn))
    };
    let result = snapshot();
    crate::files::remove_tree(&dir)?;
    result
}

fn prepare(db: Writable) -> Result<Connection, Error> {
    db.prepare(SCHEMA, "wal")?;
    db.migrate::<Error>(SCHEMA, migrate)?;
    let conn = db.into_connection();
    // A lost transaction costs a rebuild, so commits needn't wait for the disk.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

fn corrupt(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

/// Run `apply` as one transaction that excludes every other writer.
pub fn write<T>(
    conn: &Connection,
    apply: impl FnOnce(&Connection) -> Result<T, Error>,
) -> Result<T, Error> {
    brokkr_sqlite::transaction(conn, "BEGIN IMMEDIATE", apply)
}

/// The directories one root needs, by ID.
pub type Ids = BTreeSet<i64>;

/// The closure holding exactly `ids`.
pub fn closure(conn: &Connection, ids: &Ids) -> Result<i64, Error> {
    let blob: Vec<u8> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
    let digest = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&blob));
    let known = conn
        .prepare_cached("SELECT id FROM closures WHERE digest = ?1")?
        .query_row([&digest], |row| row.get(0))
        .optional()?;
    if let Some(id) = known {
        return Ok(id);
    }
    conn.prepare_cached("INSERT INTO closures (digest, directories) VALUES (?1, ?2)")?
        .execute(params![digest, blob])?;
    Ok(conn.last_insert_rowid())
}

/// Every closure an obligation holds.
pub fn closures(conn: &Connection) -> Result<HashMap<i64, Ids>, Error> {
    let mut statement = conn.prepare_cached(
        "SELECT id, directories FROM closures WHERE id IN (SELECT closure FROM obligations)",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?)))?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, blob) = row?;
        let (ids, _) = blob.as_chunks();
        let ids = ids.iter().map(|id| i64::from_le_bytes(*id)).collect();
        out.insert(id, ids);
    }
    Ok(out)
}

pub struct Directory {
    pub id: i64,
    pub path: String,
    pub package_id: String,
    /// `None` until its unit has been measured.
    pub bytes: Option<u64>,
    /// The part of `bytes` that is incremental state.
    pub incremental: u64,
    pub unfinished: bool,
}

pub fn directories(conn: &Connection) -> Result<Vec<Directory>, Error> {
    let mut statement = conn.prepare_cached(
        "SELECT id, path, package_id, bytes, incremental, unfinished FROM directories",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Directory {
            id: row.get(0)?,
            path: row.get(1)?,
            package_id: row.get(2)?,
            bytes: row.get::<_, Option<i64>>(3)?.map(unsigned),
            incremental: unsigned(row.get(4)?),
            unfinished: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The directories of documentation the unit in directory `id` has written.
pub fn documentation(conn: &Connection, id: i64) -> Result<Vec<String>, Error> {
    let mut statement =
        conn.prepare_cached("SELECT path FROM outside WHERE directory = ?1 AND source IS NULL")?;
    let rows = statement.query_map([id], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Record a measurement, or `None` for a directory whose contents are gone.
pub fn measured(conn: &Connection, id: i64, size: Option<crate::files::Size>) -> Result<(), Error> {
    conn.prepare_cached("UPDATE directories SET bytes = ?2, incremental = ?3 WHERE id = ?1")?
        .execute(params![
            id,
            size.map(|size| signed(size.total)),
            size.map_or(0, |size| signed(size.incremental))
        ])?;
    Ok(())
}

/// SQLite's integers are signed.
fn signed(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

fn unsigned(stored: i64) -> u64 {
    u64::try_from(stored).unwrap_or(0)
}
