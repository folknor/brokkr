//! Connection setup, ownership stamps and transactions shared by SQLite stores.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

brokkr_policy::declare! {
    pub(crate) SQLITE_POLICIES in "src/sqlite.rs" {
        const BUSY_TIMEOUT: Seconds = 5;
        "SQLite busy wait";
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    Inaccessible(PathBuf, io::Error),
    Foreign(String),
    Invalid(String),
    Sqlite(rusqlite::Error),
    Rollback {
        operation: String,
        source: rusqlite::Error,
    },
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inaccessible(path, source) => {
                write!(f, "cannot access {}: {source}", path.display()) // display-contract: shared store error
            }
            Self::Foreign(message) | Self::Invalid(message) => f.write_str(message),
            Self::Sqlite(error) => error.fmt(f),
            Self::Rollback { operation, source } => {
                write!(f, "{operation}. Rollback also failed: {source}")
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Schema {
    pub(crate) name: &'static str,
    pub(crate) application_id: i32,
    pub(crate) version: i64,
    pub(crate) legacy_version_zero: bool,
    // Historical layouts that can identify this store before it was stamped.
    pub(crate) legacy: &'static [(&'static str, &'static [&'static str])],
}

impl Schema {
    pub(crate) fn inspect(self, conn: &Connection) -> Result<Stamp, Error> {
        let owner: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if owner != 0 && owner != self.application_id {
            return Err(Error::Foreign(format!(
                "the file is not a {} database (application ID {owner:#010x})",
                self.name,
            )));
        }
        if !(0..=self.version).contains(&version) {
            let name = self.name;
            let maximum = self.version;
            let message = if version < 0 {
                format!("{name} has no version {version} (schema versions must be nonnegative)")
            } else {
                format!(
                    "{name} schema version {version} is newer than this brokkr supports ({maximum}). Upgrade brokkr"
                )
            };
            return Err(Error::Invalid(message));
        }
        if owner == 0 && !self.recognizes_unstamped(conn, version)? {
            return Err(Error::Foreign(format!(
                "the file is not a {} database (unrecognized schema)",
                self.name,
            )));
        }
        Ok(Stamp {
            version,
            unstamped: owner == 0,
        })
    }

    fn recognizes_unstamped(self, conn: &Connection, version: i64) -> rusqlite::Result<bool> {
        if version != 0 || self.legacy_version_zero {
            for (table, required) in self.legacy {
                if !table_exists(conn, table)? {
                    continue;
                }
                let mut statement =
                    conn.prepare("SELECT name FROM pragma_table_xinfo(?1, 'main')")?;
                let columns = statement
                    .query_map([table], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if required
                    .iter()
                    .all(|name| columns.iter().any(|column| column == name))
                {
                    return Ok(true);
                }
            }
        }
        if version != 0 {
            return Ok(false);
        }
        conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name NOT GLOB 'sqlite_*')",
            [],
            |row| row.get(0),
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Stamp {
    pub(crate) version: i64,
    unstamped: bool,
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

pub(crate) fn column_exists(
    conn: &Connection,
    table: &str,
    column: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1, 'main') WHERE name=?2)",
        [table, column],
        |row| row.get(0),
    )
}

const CONNECTION_FLAGS: OpenFlags =
    OpenFlags::SQLITE_OPEN_URI.union(OpenFlags::SQLITE_OPEN_NO_MUTEX);

/// Absence means SQLite could not open the file and metadata confirms it is
/// missing. Inspection and SQLite failures keep their original causes.
fn open_existing(path: &Path, access: OpenFlags) -> Result<Option<Connection>, Error> {
    match Connection::open_with_flags(path, CONNECTION_FLAGS | access) {
        Ok(conn) => Ok(Some(configure(conn)?)),
        Err(error) => match std::fs::metadata(path) {
            Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(Error::Inaccessible(path.to_owned(), source)),
            Ok(_) => Err(error.into()),
        },
    }
}

pub(crate) fn read_existing(path: &Path) -> Result<Option<Connection>, Error> {
    open_existing(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
        .map(query_only)
        .transpose()
}

pub(crate) fn query_only(conn: Connection) -> Result<Connection, Error> {
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

fn configure(conn: Connection) -> Result<Connection, Error> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// An explicit write capability for a disk store or an isolated memory copy.
/// Only the create constructor can create a disk file.
pub(crate) struct Writable(Connection);

impl Writable {
    pub(crate) fn create(path: &Path) -> Result<Self, Error> {
        Ok(Self(configure(Connection::open(path)?)?))
    }

    pub(crate) fn existing(path: &Path) -> Result<Option<Self>, Error> {
        Ok(open_existing(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?.map(Self))
    }

    #[allow(dead_code)] // in-memory typed history is only used by the CLI
    pub(crate) fn memory() -> Result<Self, Error> {
        Ok(Self(configure(Connection::open_in_memory()?)?))
    }

    #[allow(dead_code)] // the CLI owns measurement snapshots
    pub(crate) fn from_backup(conn: Connection) -> Result<Self, Error> {
        Ok(Self(configure(conn)?))
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.0
    }

    pub(crate) fn into_connection(self) -> Connection {
        self.0
    }

    pub(crate) fn prepare(&self, schema: Schema, mode: &str) -> Result<(), Error> {
        transaction(&self.0, "BEGIN", |conn| schema.inspect(conn))?;
        set_journal_mode(&self.0, None, mode)
    }

    pub(crate) fn migrate<E: From<Error> + fmt::Display>(
        &self,
        schema: Schema,
        apply: impl FnOnce(&Connection, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        let stamp = transaction(&self.0, "BEGIN", |conn| schema.inspect(conn))?;
        if stamp.version == schema.version && !stamp.unstamped {
            return Ok(());
        }
        transaction(&self.0, "BEGIN IMMEDIATE", |conn| {
            let stamp = schema.inspect(conn)?;
            if stamp.version < schema.version {
                apply(conn, stamp.version)?;
                conn.pragma_update(None, "user_version", schema.version)
                    .map_err(Error::from)?;
            }
            if stamp.unstamped {
                conn.pragma_update(None, "application_id", schema.application_id)
                    .map_err(Error::from)?;
            }
            Ok(())
        })
    }
}

pub(crate) fn set_journal_mode(
    conn: &Connection,
    database: Option<&str>,
    mode: &str,
) -> Result<(), Error> {
    let actual: String =
        conn.pragma_update_and_check(database, "journal_mode", mode, |row| row.get(0))?;
    if !actual.eq_ignore_ascii_case(mode) {
        return Err(Error::Invalid(format!(
            "SQLite cannot use {mode} journaling (journal mode stayed {actual})"
        )));
    }
    Ok(())
}

/// A transaction whose error reports a failed rollback along with the first
/// failure. Callers drop the connection on failure.
pub(crate) fn transaction<T, E: From<Error> + fmt::Display>(
    conn: &Connection,
    begin: &str,
    apply: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<T, E> {
    conn.execute_batch(begin).map_err(Error::from)?;
    let result = apply(conn).and_then(|value| {
        conn.execute_batch("COMMIT").map_err(Error::from)?;
        Ok(value)
    });
    match result {
        Err(error) if !conn.is_autocommit() => match conn.execute_batch("ROLLBACK") {
            Ok(()) => Err(error),
            Err(source) => Err(Error::Rollback {
                operation: error.to_string(),
                source,
            }
            .into()),
        },
        result => result,
    }
}
