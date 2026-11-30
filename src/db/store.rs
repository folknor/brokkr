//! Typed store diagnostics and private migration snapshots.

use std::path::Path;

use rusqlite::Connection;

use crate::bench::store::sqlite::Error;
pub(crate) use crate::bench::store::sqlite::{
    Schema, Writable, column_exists, query_only, read_existing, set_journal_mode, table_exists,
    transaction,
};
use crate::error::DevError;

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

#[cfg(test)]
pub(crate) fn open_read_only(path: &Path) -> Result<Connection, DevError> {
    read_existing(path)?.ok_or_else(|| missing(path))
}

#[cfg(test)]
pub(crate) fn missing(path: &Path) -> DevError {
    DevError::io_at(
        "database disappeared",
        path,
        std::io::Error::from(std::io::ErrorKind::NotFound),
    )
}

/// Pin the database at its first read and hold the snapshot until close.
pub(crate) fn pin(conn: &Connection) -> Result<(), DevError> {
    conn.execute_batch("BEGIN")?;
    conn.query_row("SELECT COUNT(*) FROM main.sqlite_schema", [], |_| Ok(()))?;
    Ok(())
}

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

/// Use byte-preserving file URIs so ATTACH can require existing-file access,
/// even when the connection's own open flags would allow CREATE.
pub(crate) fn attach(
    conn: &Connection,
    path: &Path,
    schema: &str,
    mode: &str,
) -> Result<(), DevError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let path = std::path::absolute(path)?;
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'-' | b'_') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    conn.execute(
        "ATTACH DATABASE ?1 AS ?2",
        [format!("{uri}?mode={mode}"), schema.to_owned()],
    )?;
    Ok(())
}
