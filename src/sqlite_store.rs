//! brokkr's side of the shared SQLite lifecycle (`brokkr_sqlite`): its
//! errors as [`DevError`], and read views that pin a store at its first
//! read and upgrade an older schema on a private in-memory copy, never on
//! the file. Command history, the visual stores and the check runtime
//! budget open their files through here.

use rusqlite::Connection;

use crate::error::DevError;
use brokkr_sqlite::Error;
pub(crate) use brokkr_sqlite::{
    Schema, Writable, column_exists, query_only, read_existing, table_exists, transaction,
};

impl From<Error> for DevError {
    fn from(error: Error) -> Self {
        match error {
            Error::Inaccessible(path, source) => {
                Self::io_at("cannot access database", &path, source)
            }
            Error::Sqlite(source) => source.into(),
            other => Self::Database(other.to_string()),
        }
    }
}

/// Pin the database at its first read and hold the snapshot until close.
pub(crate) fn pin(conn: &Connection) -> Result<(), DevError> {
    conn.execute_batch("BEGIN")?;
    conn.query_row("SELECT COUNT(*) FROM main.sqlite_schema", [], |_| Ok(()))?;
    Ok(())
}

/// A pinned read of `source`: the file itself when it is current and
/// `needs_copy` declines, else a private in-memory copy migrated by
/// `apply` and finished by `prepare`, opened query-only.
pub(crate) fn read_view(
    source: Connection,
    schema: Schema,
    needs_copy: impl FnOnce(&Connection) -> Result<bool, DevError>,
    apply: impl FnOnce(&Connection, i64) -> Result<(), DevError>,
    prepare: impl FnOnce(&Connection) -> Result<(), DevError>,
) -> Result<Connection, DevError> {
    if source.is_autocommit() {
        pin(&source)?;
    }
    if schema.inspect(&source)?.version == schema.version && !needs_copy(&source)? {
        return Ok(source);
    }

    let snapshot = copy(&source, schema.name)?;
    snapshot.migrate(schema, apply)?;
    prepare(snapshot.connection())?;
    Ok(query_only(snapshot.into_connection())?)
}

/// [`read_view`] for a store whose only reason to copy is an older schema.
pub(crate) fn typed_view(
    source: Connection,
    schema: Schema,
    apply: impl FnOnce(&Connection, i64) -> Result<(), DevError>,
) -> Result<Connection, DevError> {
    read_view(source, schema, |_| Ok(false), apply, |_| Ok(()))
}

fn copy(source: &Connection, name: &str) -> Result<Writable, DevError> {
    // SQLite cannot change an in-memory destination's page size during backup.
    let mut snapshot = Connection::open_in_memory()?;
    let page_size: i64 = source.pragma_query_value(None, "page_size", |row| row.get(0))?;
    snapshot.pragma_update(None, "page_size", page_size)?;
    snapshot.pragma_update(None, "temp_store", "MEMORY")?;
    {
        let backup = rusqlite::backup::Backup::new(source, &mut snapshot)?;
        if backup.step(-1)? != rusqlite::backup::StepResult::Done {
            return Err(DevError::Database(format!(
                "could not finish snapshot of {name}"
            )));
        }
    }
    Ok(Writable::from_backup(snapshot)?)
}
