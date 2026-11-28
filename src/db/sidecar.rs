//! Sidecar profile database - separate from the results DB.
//!
//! Sidecar data (samples, markers) is stored in `.brokkr/sidecar.db`; the
//! results DB (`.brokkr/results.db`) is stored beside it. Both are gitignored
//! and linked by result UUID.

use std::path::Path;

use super::RunId;
use super::like::{ESCAPE, prefix_pattern, require_prefix};
use crate::error::DevError;
use crate::output::Ending;
use rusqlite::OptionalExtension;

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

const SIDECAR_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS sidecar_markers (
    result_uuid  TEXT NOT NULL,
    run_idx      INTEGER NOT NULL DEFAULT 0,
    marker_idx   INTEGER NOT NULL,
    timestamp_us INTEGER NOT NULL,
    name         TEXT NOT NULL,
    -- The call stream; NULL is the process-wide stream.
    call_id      TEXT,
    -- Arrival position in the run's capture, shared with counters and sink
    -- records; NULL for rows stored before v10.
    record_idx   INTEGER,
    PRIMARY KEY (result_uuid, run_idx, marker_idx)
);

CREATE TABLE IF NOT EXISTS sidecar_summary (
    result_uuid  TEXT NOT NULL,
    run_idx      INTEGER NOT NULL DEFAULT 0,
    capture_truncated INTEGER NOT NULL DEFAULT 0,
    -- FIFO records known to be stamped outside the run interval, a lower
    -- bound, and the smallest stamp among them (since v11). NULL count is
    -- unchecked; 0 is checked at capture, none found.
    clock_outliers INTEGER,
    clock_outlier_min_us INTEGER,
    PRIMARY KEY (result_uuid, run_idx)
);

CREATE TABLE IF NOT EXISTS sidecar_counters (
    result_uuid  TEXT NOT NULL,
    run_idx      INTEGER NOT NULL DEFAULT 0,
    timestamp_us INTEGER NOT NULL,
    name         TEXT NOT NULL,
    value        INTEGER NOT NULL,
    call_id      TEXT,
    record_idx   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_counters_uuid ON sidecar_counters(result_uuid, run_idx);

CREATE TABLE IF NOT EXISTS sidecar_meta (
    result_uuid    TEXT NOT NULL PRIMARY KEY,
    best_run_idx   INTEGER NOT NULL DEFAULT 0,
    total_runs     INTEGER NOT NULL DEFAULT 1,
    run_start_epoch INTEGER,
    pid            INTEGER,
    -- Normally resolved from the linked results row. Kept for sidecar-only
    -- dirty/failed runs, which have no results.db command to read back.
    command        TEXT,
    binary_path    TEXT,
    binary_xxh128  TEXT,
    git_commit     TEXT,
    mode           TEXT,
    dataset        TEXT,
    exit_code      INTEGER,
    ending         TEXT
);

-- A library call sink's sealing emissions and terminal record, with their
-- arrival position in the run's capture (record_idx, shared with markers and
-- counters). Drops are exact decimal text: the protocol's range is a u64.
CREATE TABLE IF NOT EXISTS sidecar_sink_records (
    result_uuid  TEXT NOT NULL,
    run_idx      INTEGER NOT NULL,
    record_idx   INTEGER NOT NULL,
    timestamp_us INTEGER NOT NULL,
    call_id      TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('sealing', 'terminal')),
    name         TEXT,
    value        INTEGER,
    end_state    TEXT,
    drops        TEXT,
    PRIMARY KEY (result_uuid, run_idx, record_idx)
);

-- A library call's boundaries and its sink's own account, from its call
-- document: what closes a call stream's last phase.
CREATE TABLE IF NOT EXISTS sidecar_calls (
    result_uuid  TEXT NOT NULL,
    run_idx      INTEGER NOT NULL,
    call_id      TEXT NOT NULL,
    entry_us     INTEGER NOT NULL,
    return_us    INTEGER NOT NULL,
    seal_us      INTEGER NOT NULL,
    stream_state TEXT NOT NULL,
    stream_drops TEXT NOT NULL,
    PRIMARY KEY (result_uuid, run_idx, call_id)
);

CREATE TABLE IF NOT EXISTS sidecar_latest (
    key   TEXT NOT NULL PRIMARY KEY,
    uuid  TEXT NOT NULL
);
";

pub(crate) fn sample_table_schema() -> String {
    let mut columns = vec![
        "result_uuid TEXT NOT NULL".to_owned(),
        "run_idx INTEGER NOT NULL DEFAULT 0".to_owned(),
    ];
    columns.extend(crate::sidecar::Sample::db_column_definitions());
    columns.push("PRIMARY KEY (result_uuid, run_idx, sample_idx)".to_owned());
    format!(
        "CREATE TABLE IF NOT EXISTS sidecar_samples (\n    {}\n);\n",
        columns.join(",\n    ")
    )
}

fn sidecar_schema() -> String {
    format!("{}{SIDECAR_SCHEMA}", sample_table_schema())
}

fn apply_schema(conn: &rusqlite::Connection, version: i64) -> Result<(), DevError> {
    conn.execute_batch(&sidecar_schema())?;
    run_sidecar_migrations(conn, version)
}

// ---------------------------------------------------------------------------
// Migrations
// ---------------------------------------------------------------------------

/// Current sidecar schema version. This database is independently readable
/// and can exist without results.db, so its steps are local; `db::store` still
/// owns the version stamp, transaction, and upgrade policy.
const SIDECAR_VERSION: i64 = 11;

/// Apply migrations newer than `current`; version checks and stamping are
/// centralized in `db::store`.
fn run_sidecar_migrations(conn: &rusqlite::Connection, current: i64) -> Result<(), DevError> {
    // v0 -> v1: initial schema (handled by CREATE TABLE IF NOT EXISTS in DDL).
    // v1 -> v2: add sidecar_meta table (handled by CREATE TABLE IF NOT EXISTS in DDL).
    // v2 -> v3: add sidecar_counters table (handled by CREATE TABLE IF NOT EXISTS in DDL).
    //           Existing UUIDs without meta rows get defaults on query (best_run_idx=0).
    // v3 -> v4: add run provenance columns to sidecar_meta.
    if current < 4 {
        for (name, declaration) in [
            ("run_start_epoch", "run_start_epoch INTEGER"),
            ("pid", "pid INTEGER"),
            ("command", "command TEXT"),
            ("binary_path", "binary_path TEXT"),
            ("binary_xxh128", "binary_xxh128 TEXT"),
            ("git_commit", "git_commit TEXT"),
            ("mode", "mode TEXT"),
            ("dataset", "dataset TEXT"),
            ("exit_code", "exit_code INTEGER"),
        ] {
            if !super::store::column_exists(conn, "sidecar_meta", name)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE sidecar_meta ADD COLUMN {declaration}"
                ))?;
            }
        }
    }
    // v4 -> v5: rename `variant` column to `mode` to match the results
    //           DB rename in v13→v14. Only applies if the old column
    //           still exists (fresh DBs created with the v5 DDL already
    //           have `mode`).
    if current < 5 {
        let has_variant = super::store::column_exists(conn, "sidecar_meta", "variant")?;
        let has_mode = super::store::column_exists(conn, "sidecar_meta", "mode")?;
        if has_variant && !has_mode {
            conn.execute_batch("ALTER TABLE sidecar_meta RENAME COLUMN variant TO mode")?;
        }
    }
    // v5 -> v6: add `ending`, the supervisor's typed account of how the run
    //           ended (`exit_code` alone could not say "deadline" or "stop
    //           marker", and folded a signal into 128+N). Rows written before
    //           it keep their `exit_code` and read back through it.
    if current < 6 && !super::store::column_exists(conn, "sidecar_meta", "ending")? {
        conn.execute_batch("ALTER TABLE sidecar_meta ADD COLUMN ending TEXT")?;
    }
    // v6 -> v7: sidecar_summary is an identity index only. Its metric
    // columns were written but never queried; samples and markers are the
    // authoritative values.
    if current < 7 {
        drop_summary_payload(conn)?;
    }
    // v7 -> v8: record whether the bounded in-memory trajectory omitted any
    // samples, markers, counters, or overlong FIFO records.
    if current < 8 && !super::store::column_exists(conn, "sidecar_summary", "capture_truncated")? {
        conn.execute_batch(
            "ALTER TABLE sidecar_summary ADD COLUMN capture_truncated INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    // v8 -> v9: markers and counters name their call stream; every older
    // row is process-wide (NULL).
    if current < 9 {
        for table in ["sidecar_markers", "sidecar_counters"] {
            if !super::store::column_exists(conn, table, "call_id")? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN call_id TEXT"))?;
            }
        }
    }
    // v9 -> v10: markers and counters keep their arrival position in the
    // run's capture (one sequence with the sink records, whose table and
    // sidecar_calls' are new in the DDL). Older rows stay NULL: their
    // cross-kind order was never recorded and is not invented.
    if current < 10 {
        for table in ["sidecar_markers", "sidecar_counters"] {
            if !super::store::column_exists(conn, table, "record_idx")? {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN record_idx INTEGER"
                ))?;
            }
        }
    }
    // v10 -> v11: the summary carries the capture's clock check. An older
    // run is scanned for the one finding stored data settles without the
    // run's wall, which sidecar.db no longer holds.
    if current < 11 {
        for column in ["clock_outliers", "clock_outlier_min_us"] {
            if !super::store::column_exists(conn, "sidecar_summary", column)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE sidecar_summary ADD COLUMN {column} INTEGER"
                ))?;
            }
        }
        mark_historical_clock_outliers(conn)?;
    }

    Ok(())
}

/// The stamp at or past which a stored record is treated as off the contract
/// clock without knowing its run's wall: 10^15 us is 31.7 years. No measured
/// process brokkr has run lived that long, and every UNIX-epoch microsecond
/// stamp after 2001-09-09 exceeds it, which is the clock one writer used
/// (ratatoskr's harness, from its first marker). An operational assumption
/// about the stored history, not a protocol rule: no reader interprets or
/// rebases a stamp by magnitude.
const HISTORICAL_OFF_CLOCK_US: i64 = 1_000_000_000_000_000;

/// Mark each pre-v11 run that holds a record stamped negative or at or past
/// [`HISTORICAL_OFF_CLOCK_US`]: every such record lies outside any run
/// interval the capture check would have used, so the count is the same
/// claim as the capture's, only possibly short. Every other older run stays
/// NULL, unchecked. The last sample is deliberately not used as a bound: a
/// conforming record can follow it by more than a tick (brokkr descheduled,
/// no sample on the exit wake, samples capped), so it would accuse runs
/// that did nothing wrong.
fn mark_historical_clock_outliers(conn: &rusqlite::Connection) -> Result<(), DevError> {
    conn.execute(
        "WITH outliers(result_uuid, run_idx, ts) AS (
             SELECT result_uuid, run_idx, timestamp_us FROM sidecar_markers
             UNION ALL SELECT result_uuid, run_idx, timestamp_us FROM sidecar_counters
             UNION ALL SELECT result_uuid, run_idx, timestamp_us FROM sidecar_sink_records
         ),
         found(result_uuid, run_idx, n, min_ts) AS (
             SELECT result_uuid, run_idx, COUNT(*), MIN(ts) FROM outliers
             WHERE ts < 0 OR ts >= ?1
             GROUP BY result_uuid, run_idx
         )
         UPDATE sidecar_summary
         SET clock_outliers = found.n, clock_outlier_min_us = found.min_ts
         FROM found
         WHERE sidecar_summary.result_uuid = found.result_uuid
           AND sidecar_summary.run_idx = found.run_idx
           AND sidecar_summary.clock_outliers IS NULL",
        rusqlite::params![HISTORICAL_OFF_CLOCK_US],
    )?;
    Ok(())
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn stored_run_idx(raw: i64) -> usize {
    raw.max(0) as usize
}

fn drop_summary_payload(conn: &rusqlite::Connection) -> Result<(), DevError> {
    for column in ["vm_hwm_kb", "sample_count", "marker_count", "wall_time_ms"] {
        if super::store::column_exists(conn, "sidecar_summary", column)? {
            conn.execute_batch(&format!("ALTER TABLE sidecar_summary DROP COLUMN {column}"))?;
        }
    }
    Ok(())
}

/// The stored spelling of a run's ending: `exited:N`, `signal:N`,
/// `deadline:MS`, `stop_marker:NAME`, `interrupted`, `wait_failed:WHY`.
#[cfg(test)]
fn encode_ending(ending: &Ending) -> String {
    match ending {
        Ending::Exited(code) => format!("exited:{code}"),
        Ending::Signalled(signal) => format!("signal:{signal}"),
        Ending::Deadline(limit) => format!("deadline:{}", limit.as_millis()),
        Ending::StopMarker(marker) => format!("stop_marker:{marker}"),
        Ending::Interrupted => "interrupted".to_owned(),
        Ending::WaitFailed(why) => format!("wait_failed:{why}"),
    }
}

/// Decode the spellings written by the supervisor.
fn decode_ending(text: &str) -> Option<Ending> {
    if text == "interrupted" {
        return Some(Ending::Interrupted);
    }
    let (kind, value) = text.split_once(':')?;
    match kind {
        "exited" => value.parse().ok().map(Ending::Exited),
        "signal" => value.parse().ok().map(Ending::Signalled),
        "deadline" => value
            .parse()
            .ok()
            .map(|ms| Ending::Deadline(std::time::Duration::from_millis(ms))),
        "stop_marker" => Some(Ending::StopMarker(value.to_owned())),
        "wait_failed" => Some(Ending::WaitFailed(value.to_owned())),
        _ => None,
    }
}

fn invalid_stored_text(column: usize, message: &'static str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        std::io::Error::new(std::io::ErrorKind::InvalidData, message).into(),
    )
}

fn decode_drops(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let drops: String = row.get(column)?;
    drops
        .parse()
        .map_err(|_| invalid_stored_text(column, "invalid sidecar drop count"))
}

/// The legacy integer column, still written so older brokkr versions reading
/// this database see what they always saw: the exit code, or `128 + signal`.
#[cfg(test)]
fn legacy_exit_code(ending: &Ending) -> Option<i32> {
    match ending {
        Ending::Exited(code) => Some(*code),
        Ending::Signalled(signal) => Some(128 + signal),
        Ending::Deadline(_)
        | Ending::StopMarker(_)
        | Ending::Interrupted
        | Ending::WaitFailed(_) => None,
    }
}

/// A row from before v6: only the integer, read by the convention it was
/// written with (above 128 is a signal).
fn ending_from_legacy_exit_code(code: i32) -> Ending {
    if code > 128 {
        Ending::Signalled(code - 128)
    } else {
        Ending::Exited(code)
    }
}

// ---------------------------------------------------------------------------
// SidecarDb
// ---------------------------------------------------------------------------

/// Provenance metadata for a sidecar session: when it ran, what binary
/// produced it, and whether that binary still matches the current build.
pub struct RunInfo {
    pub run_start_epoch: Option<i64>,
    pub pid: Option<i64>,
    /// Command identity fallback for sidecar-only dirty/failed runs. When the
    /// UUID also has a results row, `RunStore` reads the canonical command
    /// from results.db instead.
    pub command: Option<String>,
    pub binary_path: Option<String>,
    pub binary_xxh128: Option<String>,
    /// Read with the results store's policy: legacy non-commit text is kept
    /// verbatim, never refused ([`crate::git::ShortCommit::from_stored_lossy`]).
    pub git_commit: Option<crate::git::ShortCommit>,
    pub mode: Option<String>,
    pub dataset: Option<String>,
    /// The typed ending or the recorded legacy exit status. `None` when
    /// neither column records an ending.
    pub ending: Option<Ending>,
}

/// Handle to the sidecar profile database (`.brokkr/sidecar.db`).
pub struct SidecarDb {
    conn: rusqlite::Connection,
}

impl SidecarDb {
    /// Access the underlying connection (for tests and backup).
    #[cfg(test)]
    pub(crate) fn conn(&self) -> &rusqlite::Connection {
        &self.conn
    }

    /// Create or migrate a fixture database.
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Self, DevError> {
        let conn = super::store::open_read_write(path, "sidecar.db", SIDECAR_VERSION)?;
        super::store::migrate(&conn, "sidecar.db", SIDECAR_VERSION, apply_schema)?;
        Ok(Self { conn })
    }

    pub(crate) fn open_for_delete(path: &Path) -> Result<Self, DevError> {
        let conn = super::store::open_existing_for_write(path)?;
        super::store::migrate(&conn, "sidecar.db", SIDECAR_VERSION, apply_schema)?;
        Ok(Self { conn })
    }

    /// Open the typed history, upgrading older schemas on a private copy.
    pub(crate) fn open_read_only(path: &Path) -> Result<Self, DevError> {
        let conn =
            super::store::open_typed_read_only(path, "sidecar.db", SIDECAR_VERSION, apply_schema)?;
        Ok(Self { conn })
    }

    // -------------------------------------------------------------------
    // Write
    // -------------------------------------------------------------------

    /// A whole session, every run and its metadata, in one transaction: a
    /// failure stores none of it, so no committed run is left under an id
    /// nothing announced. Sidecar rows share the durable lifetime of
    /// results; only an explicit `invalidate` removes them, so the store has
    /// no age-based pruning.
    #[cfg(test)]
    pub(crate) fn store_session(
        &self,
        result_uuid: &str,
        runs: &[&crate::sidecar::SidecarData],
        meta: &SessionMeta<'_>,
    ) -> Result<(), DevError> {
        let tx = self.conn.unchecked_transaction()?;
        for (run_idx, data) in runs.iter().enumerate() {
            insert_run(&tx, result_uuid, run_idx, data)?;
        }
        write_meta(&tx, result_uuid, meta)?;
        tx.commit()?;
        Ok(())
    }
}

/// A session's metadata as [`SidecarDb::store_session`] writes it.
#[cfg(test)]
pub(crate) struct SessionMeta<'a> {
    pub(crate) best_run_idx: usize,
    pub(crate) total_runs: usize,
    pub(crate) run_info: Option<&'a RunInfo>,
    pub(crate) sidecar_only: bool,
}

#[cfg(test)]
fn write_meta(
    conn: &rusqlite::Connection,
    result_uuid: &str,
    meta: &SessionMeta<'_>,
) -> Result<(), DevError> {
    let SessionMeta {
        best_run_idx,
        total_runs,
        run_info,
        sidecar_only,
    } = *meta;
    let command = if sidecar_only {
        run_info.and_then(|run| run.command.as_deref())
    } else {
        None
    };
    conn.execute(
        "INSERT OR REPLACE INTO sidecar_meta (
            result_uuid, best_run_idx, total_runs,
            run_start_epoch, pid, command, binary_path, binary_xxh128,
            git_commit, mode, dataset, exit_code, ending
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        rusqlite::params![
            result_uuid,
            i64::try_from(best_run_idx).unwrap_or(0),
            i64::try_from(total_runs).unwrap_or(1),
            run_info.and_then(|r| r.run_start_epoch),
            run_info.and_then(|r| r.pid),
            command,
            run_info.as_ref().and_then(|r| r.binary_path.as_deref()),
            run_info.as_ref().and_then(|r| r.binary_xxh128.as_deref()),
            run_info
                .as_ref()
                .and_then(|r| r.git_commit.as_ref())
                .map(crate::git::ShortCommit::as_str),
            run_info.as_ref().and_then(|r| r.mode.as_deref()),
            run_info.as_ref().and_then(|r| r.dataset.as_deref()),
            run_info
                .and_then(|r| r.ending.as_ref())
                .and_then(legacy_exit_code),
            run_info.and_then(|r| r.ending.as_ref()).map(encode_ending),
        ],
    )?;
    Ok(())
}

/// One run's samples and records, inside the caller's transaction.
#[allow(clippy::cast_possible_wrap, clippy::too_many_lines)]
#[cfg(test)]
fn insert_run(
    tx: &rusqlite::Connection,
    result_uuid: &str,
    run_idx: usize,
    data: &crate::sidecar::SidecarData,
) -> Result<(), DevError> {
    {
        let sample_columns = crate::sidecar::Sample::db_column_names();
        let columns = sample_columns.join(", ");
        let placeholders = (1..=sample_columns.len() + 2)
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "INSERT INTO sidecar_samples (result_uuid, run_idx, {columns}) VALUES ({placeholders})"
        );
        let mut stmt = tx.prepare_cached(&sql)?;

        for s in &data.samples {
            let mut values = vec![
                rusqlite::types::Value::Text(result_uuid.to_owned()),
                rusqlite::types::Value::Integer(run_idx as i64),
            ];
            values.extend(s.db_values());
            stmt.execute(rusqlite::params_from_iter(values))?;
        }
    }

    // Every kept record, with its position in the one arrival order the
    // capture kept, so counters and sink records read back in it.
    {
        let mut markers = tx.prepare_cached(
            "INSERT INTO sidecar_markers (
                    result_uuid, run_idx, marker_idx, timestamp_us, name, call_id, record_idx
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut counters = tx.prepare_cached(
            "INSERT INTO sidecar_counters (
                    result_uuid, run_idx, timestamp_us, name, value, call_id, record_idx
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut sink = tx.prepare_cached(
            "INSERT INTO sidecar_sink_records (
                    result_uuid, run_idx, record_idx, timestamp_us, call_id, kind, name,
                    value, end_state, drops
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for (idx, record) in data.records.iter().enumerate() {
            let idx = i64::try_from(idx).unwrap_or(i64::MAX);
            match record {
                crate::sidecar::Record::Marker(m) => {
                    markers.execute(rusqlite::params![
                        result_uuid,
                        run_idx as i64,
                        m.marker_idx,
                        m.timestamp_us,
                        m.name,
                        m.call,
                        idx,
                    ])?;
                }
                crate::sidecar::Record::Counter(c) => {
                    counters.execute(rusqlite::params![
                        result_uuid,
                        run_idx as i64,
                        c.timestamp_us,
                        c.name,
                        c.value,
                        c.call,
                        idx,
                    ])?;
                }
                crate::sidecar::Record::Sealing(s) => {
                    sink.execute(rusqlite::params![
                        result_uuid,
                        run_idx as i64,
                        idx,
                        s.timestamp_us,
                        s.call,
                        "sealing",
                        s.name,
                        s.value,
                        Option::<&str>::None,
                        Option::<String>::None,
                    ])?;
                }
                crate::sidecar::Record::Terminal(t) => {
                    sink.execute(rusqlite::params![
                        result_uuid,
                        run_idx as i64,
                        idx,
                        t.timestamp_us,
                        t.call,
                        "terminal",
                        Option::<&str>::None,
                        Option::<i64>::None,
                        t.end.name(),
                        t.drops.to_string(),
                    ])?;
                }
            }
        }
    }

    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO sidecar_calls (
                    result_uuid, run_idx, call_id, entry_us, return_us, seal_us,
                    stream_state, stream_drops
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for span in &data.calls {
            stmt.execute(rusqlite::params![
                result_uuid,
                run_idx as i64,
                span.call,
                span.entry_us,
                span.return_us,
                span.seal_us,
                span.stream_state,
                span.stream_drops.to_string(),
            ])?;
        }
    }

    tx.execute(
        "INSERT INTO sidecar_summary (result_uuid, run_idx, capture_truncated,
                 clock_outliers, clock_outlier_min_us)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            result_uuid,
            run_idx as i64,
            if data.summary.loss.any() {
                1_i64
            } else {
                0_i64
            },
            i64::try_from(data.summary.clock.count).unwrap_or(i64::MAX),
            data.summary.clock.min_us,
        ],
    )?;
    Ok(())
}

/// Keep a selected index distinct from the SQL NULL used for every run.
fn sql_run_index(idx: usize) -> Result<i64, DevError> {
    i64::try_from(idx)
        .map_err(|_| DevError::Usage(format!("sidecar run index {idx} exceeds SQLite's range")))
}

impl SidecarDb {
    /// Query metadata for one identity already resolved by `RunStore`.
    /// Missing metadata keeps the historical default, while database errors
    /// remain visible to the caller.
    pub(crate) fn query_meta_for(&self, id: &RunId) -> Result<(usize, usize), DevError> {
        let found = self
            .conn
            .query_row(
                "SELECT best_run_idx, total_runs FROM sidecar_meta
                 WHERE result_uuid = ?1",
                rusqlite::params![id.as_str()],
                |row| {
                    let best: i64 = row.get(0)?;
                    let total: i64 = row.get(1)?;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    Ok((best.max(0) as usize, total.max(0) as usize))
                },
            )
            .optional()?;
        Ok(found.unwrap_or((0, 1)))
    }

    /// Whether any selected sidecar run was stored after a trajectory limit
    /// omitted data. `None` selects every run in the session.
    pub(crate) fn query_capture_truncated_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<bool, DevError> {
        let truncated = match run_idx {
            Some(idx) => self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sidecar_summary
                    WHERE result_uuid = ?1 AND run_idx = ?2 AND capture_truncated != 0
                 )",
                rusqlite::params![id.as_str(), sql_run_index(idx)?],
                |row| row.get::<_, bool>(0),
            )?,
            None => self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sidecar_summary
                    WHERE result_uuid = ?1 AND capture_truncated != 0
                 )",
                rusqlite::params![id.as_str()],
                |row| row.get::<_, bool>(0),
            )?,
        };
        Ok(truncated)
    }

    /// Each selected run with a clock finding, as `(run_idx, outliers)`, in
    /// run order. `None` selects every run in the session; a run unchecked
    /// or checked clean is absent.
    pub(crate) fn query_clock_outliers_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<(usize, crate::sidecar::ClockOutliers)>, DevError> {
        let mut stmt = self.conn.prepare(
            "SELECT run_idx, clock_outliers, clock_outlier_min_us FROM sidecar_summary
             WHERE result_uuid = ?1 AND (?2 IS NULL OR run_idx = ?2)
               AND clock_outliers > 0
             ORDER BY run_idx",
        )?;
        let selected = run_idx.map(sql_run_index).transpose()?;
        let rows = stmt.query_map(rusqlite::params![id.as_str(), selected], |row| {
            let run: i64 = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((
                stored_run_idx(run),
                crate::sidecar::ClockOutliers {
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    min_us: row.get(2)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Query provenance for one identity already resolved by `RunStore`.
    pub(crate) fn query_run_info_for(&self, id: &RunId) -> Result<Option<RunInfo>, DevError> {
        let info = self
            .conn
            .query_row(
                "SELECT run_start_epoch, pid, command, binary_path, binary_xxh128,
                        git_commit, mode, dataset, exit_code, ending
                 FROM sidecar_meta WHERE result_uuid = ?1",
                rusqlite::params![id.as_str()],
                |row| {
                    let stored: Option<String> = row.get(9)?;
                    let ending = if let Some(ending) = stored.as_deref().and_then(decode_ending) {
                        Some(ending)
                    } else if let Some(code) = row.get::<_, Option<i32>>(8)? {
                        Some(ending_from_legacy_exit_code(code))
                    } else if stored.is_some() {
                        return Err(invalid_stored_text(9, "unknown sidecar ending"));
                    } else {
                        None
                    };
                    Ok(RunInfo {
                        run_start_epoch: row.get(0)?,
                        pid: row.get(1)?,
                        command: row.get(2)?,
                        binary_path: row.get(3)?,
                        binary_xxh128: row.get(4)?,
                        git_commit: row
                            .get::<_, Option<String>>(5)?
                            .map(|raw| crate::git::ShortCommit::from_stored_lossy(&raw)),
                        mode: row.get(6)?,
                        dataset: row.get(7)?,
                        ending,
                    })
                },
            )
            .optional()?;
        Ok(info)
    }

    /// Record a UUID as the latest for a given key (e.g. "dirty").
    ///
    /// Used so `brokkr results dirty` resolves to the most recent
    /// dirty/failed run, even though each run gets a unique UUID. It moves
    /// only the pointer: every earlier session keeps its rows and its own
    /// id, so nothing is lost when the alias moves on.
    #[cfg(test)]
    pub fn set_latest(&self, key: &str, uuid: &str) -> Result<(), DevError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sidecar_latest (key, uuid) VALUES (?1, ?2)",
            rusqlite::params![key, uuid],
        )?;
        Ok(())
    }

    /// Resolve a key to its latest UUID, or return the input unchanged.
    ///
    /// If `uuid_prefix` matches a key in `sidecar_latest`, returns the
    /// stored UUID. Otherwise returns the input as-is (for normal UUID
    /// prefix lookups).
    pub(crate) fn resolve_latest(&self, uuid_prefix: &str) -> Result<String, DevError> {
        let latest = self
            .conn
            .query_row(
                "SELECT uuid FROM sidecar_latest WHERE key = ?1",
                rusqlite::params![uuid_prefix],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(latest.unwrap_or_else(|| uuid_prefix.to_owned()))
    }

    // -------------------------------------------------------------------
    // Read
    // -------------------------------------------------------------------

    /// Query samples for an identity already resolved by `RunStore`.
    pub(crate) fn query_samples_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::Sample>, DevError> {
        let uuid_prefix = id.as_str();
        let columns = crate::sidecar::Sample::db_column_names().join(", ");
        let (sql, run_filter) = match run_idx {
            Some(idx) => (
                format!(
                    "SELECT {columns} FROM sidecar_samples \
                     WHERE result_uuid = ?1 AND run_idx = ?2 ORDER BY sample_idx"
                ),
                Some(sql_run_index(idx)?),
            ),
            None => (
                format!(
                    "SELECT {columns} FROM sidecar_samples \
                     WHERE result_uuid = ?1 ORDER BY run_idx, sample_idx"
                ),
                None,
            ),
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let map_row = crate::sidecar::Sample::from_db_row;
        let rows = match run_filter {
            Some(idx) => stmt.query_map(rusqlite::params![uuid_prefix, idx], map_row)?,
            None => stmt.query_map(rusqlite::params![uuid_prefix], map_row)?,
        };
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// Query markers for an identity already resolved by `RunStore`. If
    /// `run_idx` is `Some`, filters to that run only.
    pub(crate) fn query_markers_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::Marker>, DevError> {
        let uuid_prefix = id.as_str();
        let (sql, run_filter) = match run_idx {
            Some(idx) => (
                "SELECT marker_idx, timestamp_us, name, run_idx, call_id
                 FROM sidecar_markers
                 WHERE result_uuid = ?1 AND run_idx = ?2
                 ORDER BY marker_idx",
                Some(sql_run_index(idx)?),
            ),
            None => (
                "SELECT marker_idx, timestamp_us, name, run_idx, call_id
                 FROM sidecar_markers
                 WHERE result_uuid = ?1
                 ORDER BY run_idx, marker_idx",
                None,
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(crate::sidecar::Marker {
                marker_idx: row.get(0)?,
                timestamp_us: row.get(1)?,
                name: row.get(2)?,
                run_idx: stored_run_idx(row.get(3)?),
                call: row.get(4)?,
            })
        };
        let rows = match run_filter {
            Some(idx) => stmt.query_map(rusqlite::params![uuid_prefix, idx], map_row)?,
            None => stmt.query_map(rusqlite::params![uuid_prefix], map_row)?,
        };
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// Query counters for an identity already resolved by `RunStore`.
    pub(crate) fn query_counters_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::Counter>, DevError> {
        let uuid_prefix = id.as_str();
        let (sql, run_filter) = match run_idx {
            Some(idx) => (
                "SELECT timestamp_us, name, value, run_idx, call_id
                 FROM sidecar_counters
                 WHERE result_uuid = ?1 AND run_idx = ?2
                 ORDER BY record_idx IS NULL, record_idx, timestamp_us, name",
                Some(sql_run_index(idx)?),
            ),
            None => (
                "SELECT timestamp_us, name, value, run_idx, call_id
                 FROM sidecar_counters
                 WHERE result_uuid = ?1
                 ORDER BY run_idx, record_idx IS NULL, record_idx, timestamp_us, name",
                None,
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(crate::sidecar::Counter {
                timestamp_us: row.get(0)?,
                name: row.get(1)?,
                value: row.get(2)?,
                run_idx: stored_run_idx(row.get(3)?),
                call: row.get(4)?,
            })
        };
        let rows = match run_filter {
            Some(idx) => stmt.query_map(rusqlite::params![uuid_prefix, idx], map_row)?,
            None => stmt.query_map(rusqlite::params![uuid_prefix], map_row)?,
        };
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// The library call boundaries stored for an identity resolved by
    /// `RunStore`, by run then call; none for any other session.
    pub(crate) fn query_calls_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::CallSpan>, DevError> {
        let mut stmt = self.conn.prepare(
            "SELECT call_id, entry_us, return_us, seal_us, stream_state, stream_drops, run_idx
             FROM sidecar_calls
             WHERE result_uuid = ?1 AND (?2 IS NULL OR run_idx = ?2)
             ORDER BY run_idx, call_id",
        )?;
        let filter = run_idx.map(sql_run_index).transpose()?;
        let rows = stmt.query_map(rusqlite::params![id.as_str(), filter], |row| {
            Ok(crate::sidecar::CallSpan {
                call: row.get(0)?,
                entry_us: row.get(1)?,
                return_us: row.get(2)?,
                seal_us: row.get(3)?,
                stream_state: row.get(4)?,
                stream_drops: decode_drops(row, 5)?,
                run_idx: stored_run_idx(row.get(6)?),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// The sealing emissions and terminal records stored for an identity,
    /// in arrival order within each run.
    pub(crate) fn query_sink_ends_for(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::StoredSinkEnd>, DevError> {
        let mut stmt = self.conn.prepare(
            "SELECT run_idx, record_idx, timestamp_us, call_id, kind, name, value, end_state, drops
             FROM sidecar_sink_records
             WHERE result_uuid = ?1 AND (?2 IS NULL OR run_idx = ?2)
             ORDER BY run_idx, record_idx",
        )?;
        let filter = run_idx.map(sql_run_index).transpose()?;
        let rows = stmt.query_map(rusqlite::params![id.as_str(), filter], |row| {
            let kind: String = row.get(4)?;
            let kind = match kind.as_str() {
                "sealing" => crate::sidecar::SinkEndKind::Sealing {
                    name: row.get(5)?,
                    value: row.get(6)?,
                },
                "terminal" => {
                    let end: String = row.get(7)?;
                    let end = match end.as_str() {
                        "sealed" => crate::sidecar::SinkEnd::Sealed,
                        "failed" => crate::sidecar::SinkEnd::Failed,
                        _ => return Err(invalid_stored_text(7, "unknown sidecar terminal state")),
                    };
                    crate::sidecar::SinkEndKind::Terminal {
                        end,
                        drops: decode_drops(row, 8)?,
                    }
                }
                _ => return Err(invalid_stored_text(4, "unknown sidecar sink record kind")),
            };
            Ok(crate::sidecar::StoredSinkEnd {
                run_idx: stored_run_idx(row.get(0)?),
                record_idx: row.get(1)?,
                timestamp_us: row.get(2)?,
                call: row.get(3)?,
                kind,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// Delete one canonical session identity, along with any `sidecar_latest`
    /// pointer rows that resolve to it so `brokkr sidecar dirty` doesn't point
    /// at a ghost. Equality makes it impossible for a resolved UUID to be
    /// interpreted as a prefix selection.
    ///
    /// Returns the number of `sidecar_summary` rows removed (one per
    /// (uuid, run_idx) session, i.e. the run count).
    pub(crate) fn delete_by_run_id(&self, id: &RunId) -> Result<usize, DevError> {
        let tx = self.conn.unchecked_transaction()?;
        for (table, column) in [
            ("sidecar_samples", "result_uuid"),
            ("sidecar_markers", "result_uuid"),
            ("sidecar_counters", "result_uuid"),
            ("sidecar_sink_records", "result_uuid"),
            ("sidecar_calls", "result_uuid"),
            ("sidecar_meta", "result_uuid"),
            ("sidecar_latest", "uuid"),
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE {column} = ?1"),
                rusqlite::params![id.as_str()],
            )?;
        }
        let removed = tx.execute(
            "DELETE FROM sidecar_summary WHERE result_uuid = ?1",
            rusqlite::params![id.as_str()],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Enumerate distinct `result_uuid` values whose prefix matches, sorted.
    /// Used by `brokkr invalidate` to find sidecar-only runs (dirty/failed)
    /// that have no row in the results DB, and by [`super::RunStore`].
    pub fn uuids_matching_prefix(&self, uuid_prefix: &str) -> Result<Vec<String>, DevError> {
        require_prefix(uuid_prefix, "uuid")?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT result_uuid FROM sidecar_summary WHERE result_uuid LIKE ?1 {ESCAPE} \
             UNION SELECT result_uuid FROM sidecar_meta WHERE result_uuid LIKE ?1 {ESCAPE} \
             ORDER BY 1"
        ))?;
        let rows = stmt.query_map(rusqlite::params![prefix_pattern(uuid_prefix)], |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// Enumerate distinct `result_uuid` values whose `sidecar_meta.git_commit`
    /// matches `commit_prefix` under the results DB's two-way prefix rule
    /// ([`super::query::commit_match_expr`]), so `invalidate --commit` drops
    /// the same runs from both databases. Only sessions that were tagged with
    /// a commit (v4+ schema) are found this way.
    pub fn uuids_matching_commit_prefix(
        &self,
        commit_prefix: &str,
    ) -> Result<Vec<String>, DevError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT DISTINCT result_uuid FROM sidecar_meta WHERE {}",
            super::query::commit_match_expr_on("git_commit", 1, 2)
        ))?;
        let (pattern, raw) = super::query::commit_params(commit_prefix);
        let rows = stmt.query_map(rusqlite::params![pattern, raw], |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DevError::from)
    }

    /// Check whether one already resolved identity has sidecar summary rows.
    pub(crate) fn has_data_for(&self, id: &RunId) -> Result<bool, DevError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sidecar_summary WHERE result_uuid = ?1)",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )?)
    }
}

// ---------------------------------------------------------------------------
// Backup
// ---------------------------------------------------------------------------

/// Create a self-contained backup of a sidecar database using SQLite's
/// online backup API.
///
/// The destination is opened in DELETE journal mode (no WAL side files),
/// so the backup is a single restorable file. Returns `Ok(())` on success.
#[cfg(test)]
pub fn backup_to_path(src: &Path, dst: &Path) -> Result<(), DevError> {
    let src_conn =
        rusqlite::Connection::open_with_flags(src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| DevError::Database(format!("backup: open source: {e}")))?;

    let mut dst_conn = rusqlite::Connection::open(dst)
        .map_err(|e| DevError::Database(format!("backup: open dest: {e}")))?;
    dst_conn
        .pragma_update(None, "journal_mode", "DELETE")
        .map_err(|e| DevError::Database(format!("backup: set journal mode: {e}")))?;

    let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn)
        .map_err(|e| DevError::Database(format!("backup: init: {e}")))?;

    // Copy all pages in one step (-1 = all remaining pages).
    backup
        .step(-1)
        .map_err(|e| DevError::Database(format!("backup: step: {e}")))?;

    // Drop the backup handle to release the mutable borrow on dst_conn.
    drop(backup);

    // Verify the backup is consistent.
    let result: String = dst_conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|e| DevError::Database(format!("backup: quick_check: {e}")))?;
    if result != "ok" {
        return Err(DevError::Database(format!(
            "backup: integrity check failed on destination ({result})"
        )));
    }

    // Close connections explicitly before caller fsyncs.
    drop(dst_conn);
    drop(src_conn);

    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        clippy::approx_constant,
        clippy::needless_pass_by_value,
        clippy::let_underscore_must_use,
        clippy::useless_vec
    )]
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(suffix: &str) -> PathBuf {
        crate::test_scratch::scratch("db-sidecar", suffix)
    }

    /// Create a sidecar DB and insert a minimal marker row, returning the path.
    fn create_test_sidecar(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let db = SidecarDb::open(&path).unwrap();
        db.conn
            .execute(
                "INSERT INTO sidecar_markers (result_uuid, run_idx, marker_idx, \
                 timestamp_us, name) VALUES ('test-uuid', 0, 0, 1000, 'test')",
                [],
            )
            .unwrap();
        drop(db);
        path
    }

    fn insert_session(db: &SidecarDb, uuid: &str, marker: &str) {
        db.conn
            .execute(
                "INSERT INTO sidecar_summary (result_uuid, run_idx) VALUES (?1, 0)",
                rusqlite::params![uuid],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO sidecar_markers (result_uuid, run_idx, marker_idx, \
                 timestamp_us, name) VALUES (?1, 0, 0, 1000, ?2)",
                rusqlite::params![uuid, marker],
            )
            .unwrap();
    }

    // An old file stays readable through its upgraded snapshot.
    #[test]
    fn read_only_open_migrates_only_a_snapshot() {
        let path = crate::test_scratch::scratch("db-sidecar", "ro_older").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        insert_session(&db, "old111", "M");
        drop(db);
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "ALTER TABLE sidecar_meta DROP COLUMN ending;
             ALTER TABLE sidecar_summary DROP COLUMN capture_truncated;
             ALTER TABLE sidecar_summary ADD COLUMN vm_hwm_kb INTEGER;
             ALTER TABLE sidecar_summary ADD COLUMN sample_count INTEGER;
             ALTER TABLE sidecar_summary ADD COLUMN marker_count INTEGER;
             ALTER TABLE sidecar_summary ADD COLUMN wall_time_ms INTEGER;
             ALTER TABLE sidecar_markers DROP COLUMN call_id;
             ALTER TABLE sidecar_counters DROP COLUMN call_id;
             ALTER TABLE sidecar_markers DROP COLUMN record_idx;
             ALTER TABLE sidecar_counters DROP COLUMN record_idx;
             DROP TABLE sidecar_calls;
             DROP TABLE sidecar_sink_records;",
        )
        .unwrap();
        // v5: before `ending`, the summary payload drop, call streams,
        // arrival positions, sink records and call boundaries.
        raw.pragma_update(None, "user_version", 5).unwrap();
        drop(raw);

        let ro = SidecarDb::open_read_only(&path).unwrap();
        let source = super::super::store::open_read_only(&path).unwrap();
        let source_version: i64 = source
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(source_version, 5);
        assert!(!super::super::store::column_exists(&source, "sidecar_meta", "ending").unwrap());
        assert!(
            ro.conn()
                .execute("DELETE FROM sidecar_markers", [])
                .is_err()
        );
        let version: i64 = ro
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SIDECAR_VERSION);
        let has_ending = ro.conn().prepare("SELECT ending FROM sidecar_meta").is_ok();
        assert!(has_ending, "the migrated schema has the current column");
        for column in ["vm_hwm_kb", "sample_count", "marker_count", "wall_time_ms"] {
            assert!(
                !super::super::store::column_exists(ro.conn(), "sidecar_summary", column).unwrap(),
                "legacy summary column {column} is removed"
            );
        }
        let markers: i64 = ro
            .conn()
            .query_row("SELECT COUNT(*) FROM sidecar_markers", [], |row| row.get(0))
            .unwrap();
        assert_eq!(markers, 1, "existing rows survive the migration");
        let id = super::super::RunId::new("old111".to_owned());
        let read = ro.query_markers_for(&id, None).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].call, None, "an older row is process-wide");
        assert!(ro.query_calls_for(&id, None).unwrap().is_empty());
        assert!(ro.query_sink_ends_for(&id, None).unwrap().is_empty());
        let positioned: Option<i64> = ro
            .conn()
            .query_row("SELECT record_idx FROM sidecar_markers", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            positioned, None,
            "an older row's arrival position is never invented"
        );
    }

    // The v11 scan marks an older run only where stored data alone settles
    // it, an epoch-magnitude or negative stamp, and leaves every other older
    // run unchecked (NULL), never clean. A capture stores its own check, 0
    // included.
    #[test]
    fn the_v11_scan_marks_only_settled_clock_outliers_and_captures_store_their_check() {
        let path = crate::test_scratch::scratch("db-sidecar", "clock_v11").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        insert_session(&db, "epoch1", "SYNC_START");
        db.conn
            .execute(
                "INSERT INTO sidecar_markers (result_uuid, run_idx, marker_idx, \
                 timestamp_us, name) VALUES ('epoch1', 0, 1, 1784405827990876, 'SYNC_END'), \
                 ('epoch1', 0, 2, 1784405827990000, 'SYNC_START')",
                [],
            )
            .unwrap();
        insert_session(&db, "clean1", "M");
        drop(db);
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "ALTER TABLE sidecar_summary DROP COLUMN clock_outliers;
             ALTER TABLE sidecar_summary DROP COLUMN clock_outlier_min_us;",
        )
        .unwrap();
        raw.pragma_update(None, "user_version", 10).unwrap();
        drop(raw);

        let ro = SidecarDb::open_read_only(&path).unwrap();
        let epoch = super::super::RunId::new("epoch1".to_owned());
        let found = ro.query_clock_outliers_for(&epoch, None).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, 0);
        assert_eq!(
            found[0].1,
            crate::sidecar::ClockOutliers {
                count: 2,
                min_us: Some(1_784_405_827_990_000)
            },
            "the 1000 us marker of the same run is not counted"
        );
        let clean = super::super::RunId::new("clean1".to_owned());
        assert!(
            ro.query_clock_outliers_for(&clean, None)
                .unwrap()
                .is_empty()
        );
        let unchecked: Option<i64> = ro
            .conn()
            .query_row(
                "SELECT clock_outliers FROM sidecar_summary WHERE result_uuid = 'clean1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            unchecked, None,
            "an older clean-looking run stays unchecked"
        );
        drop(ro);

        let db = SidecarDb::open(&path).unwrap();
        let mut data = library_capture();
        let meta = SessionMeta {
            best_run_idx: 0,
            total_runs: 2,
            run_info: None,
            sidecar_only: true,
        };
        let first = library_capture();
        data.summary.clock = crate::sidecar::ClockOutliers {
            count: 4,
            min_us: Some(-3),
        };
        db.store_session("cap111", &[&first, &data], &meta).unwrap();
        let cap = super::super::RunId::new("cap111".to_owned());
        let found = db.query_clock_outliers_for(&cap, None).unwrap();
        assert_eq!(found.len(), 1, "a clean capture is not a finding");
        assert_eq!(found[0].0, 1);
        assert_eq!(found[0].1.count, 4);
        assert!(
            db.query_clock_outliers_for(&cap, Some(0))
                .unwrap()
                .is_empty()
        );
        let checked: Option<i64> = db
            .conn
            .query_row(
                "SELECT clock_outliers FROM sidecar_summary \
                 WHERE result_uuid = 'cap111' AND run_idx = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(checked, Some(0), "a capture records that it checked");
    }

    /// A library run's trajectory: a call's counters out of time order, its
    /// sealing emission and terminal record, and its boundaries.
    fn library_capture() -> crate::sidecar::SidecarData {
        use crate::sidecar::{Counter, Record, Sealing, SinkEnd, Terminal};
        let counter = |ts: i64, name: &str| {
            Record::Counter(Counter {
                timestamp_us: ts,
                name: name.to_owned(),
                value: 1,
                run_idx: 0,
                call: Some("a".to_owned()),
            })
        };
        crate::sidecar::SidecarData {
            samples: Vec::new(),
            records: vec![
                counter(30, "late"),
                counter(20, "early"),
                Record::Sealing(Sealing {
                    timestamp_us: 40,
                    call: "a".to_owned(),
                    name: "n".to_owned(),
                    value: 3,
                }),
                Record::Terminal(Terminal {
                    timestamp_us: 41,
                    call: "a".to_owned(),
                    end: SinkEnd::Sealed,
                    drops: u64::MAX,
                }),
            ],
            calls_seen: crate::sidecar::CallCensus::default(),
            calls: vec![crate::sidecar::CallSpan {
                call: "a".to_owned(),
                entry_us: 10,
                return_us: 35,
                seal_us: 45,
                stream_state: "sealed".to_owned(),
                stream_drops: u64::MAX,
                run_idx: 0,
            }],
            ending: Ending::Exited(0),
            summary: crate::sidecar::SidecarSummary {
                loss: crate::sidecar::CaptureLoss::default(),
                clock: crate::sidecar::ClockOutliers::default(),
            },
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn readers_refuse_indexes_outside_sqlite_range() {
        let path = crate::test_scratch::scratch("db-sidecar", "run_index_overflow").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        let id = super::super::RunId::new("overflow".to_owned());
        let run = Some(usize::MAX);
        assert!(matches!(
            db.query_samples_for(&id, run),
            Err(DevError::Usage(_))
        ));
        assert!(matches!(
            db.query_markers_for(&id, run),
            Err(DevError::Usage(_))
        ));
        assert!(matches!(
            db.query_counters_for(&id, run),
            Err(DevError::Usage(_))
        ));
        assert!(matches!(
            db.query_calls_for(&id, run),
            Err(DevError::Usage(_))
        ));
        assert!(matches!(
            db.query_sink_ends_for(&id, run),
            Err(DevError::Usage(_))
        ));
        assert!(matches!(
            db.query_capture_truncated_for(&id, run),
            Err(DevError::Usage(_))
        ));
        assert!(matches!(
            db.query_clock_outliers_for(&id, run),
            Err(DevError::Usage(_))
        ));
    }

    #[test]
    fn malformed_sink_records_and_call_drops_are_refused() {
        let path = crate::test_scratch::scratch("db-sidecar", "malformed_sink").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        for (kind, name, value, end, drops) in [
            ("sealing", None, Some(0), None, None),
            ("sealing", Some("seal"), None, None, None),
            ("terminal", None, None, None, Some("0")),
            ("terminal", None, None, Some("unknown"), Some("0")),
            ("terminal", None, None, Some("sealed"), Some("-1")),
            ("terminal", None, None, Some("sealed"), None),
        ] {
            db.conn
                .execute(
                    "INSERT INTO sidecar_sink_records VALUES ('bad', 0, 0, 0, 'a',
                                                              ?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![kind, name, value, end, drops],
                )
                .unwrap();
            let id = RunId::new("bad".to_owned());
            assert!(db.query_sink_ends_for(&id, None).is_err());
            db.conn
                .execute("DELETE FROM sidecar_sink_records", [])
                .unwrap();
        }
        db.conn
            .execute(
                "INSERT INTO sidecar_calls VALUES ('bad', 0, 'a', 0, 1, 2, 'sealed', '-1')",
                [],
            )
            .unwrap();
        assert!(
            db.query_calls_for(&RunId::new("bad".to_owned()), None)
                .is_err()
        );
    }

    #[test]
    fn unknown_ending_uses_recorded_legacy_exit_status() {
        let path = crate::test_scratch::scratch("db-sidecar", "unknown_ending").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        db.conn
            .execute(
                "INSERT INTO sidecar_meta (result_uuid, ending, exit_code)
                 VALUES ('legacy', NULL, 130), ('future', 'future', 130),
                        ('typed', 'exited:130', 130), ('bad', 'interrupted:extra', NULL),
                        ('absent', NULL, NULL)",
                [],
            )
            .unwrap();
        let read = |id: &str| db.query_run_info_for(&RunId::new(id.to_owned()));
        for id in ["legacy", "future"] {
            assert!(matches!(
                read(id).unwrap().unwrap().ending,
                Some(Ending::Signalled(2))
            ));
        }
        assert!(matches!(
            read("typed").unwrap().unwrap().ending,
            Some(Ending::Exited(130))
        ));
        assert!(read("bad").is_err());
        assert!(read("absent").unwrap().unwrap().ending.is_none());
    }

    // A call-tagged session keeps every record kind in its arrival order,
    // the call boundaries and the sink's account exact, and is complete
    // though it carried sink ends.
    #[test]
    fn a_call_tagged_session_stores_sink_ends_boundaries_and_arrival_order() {
        let path = crate::test_scratch::scratch("db-sidecar", "library").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        let first = library_capture();
        let second = library_capture();
        db.store_session(
            "lib111",
            &[&first, &second],
            &SessionMeta {
                best_run_idx: 0,
                total_runs: 2,
                run_info: None,
                sidecar_only: true,
            },
        )
        .unwrap();
        let id = super::super::RunId::new("lib111".to_owned());
        assert_eq!(db.query_meta_for(&id).unwrap(), (0, 2));
        let names: Vec<String> = db
            .query_counters_for(&id, Some(1))
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, ["late", "early"], "arrival order, not time order");
        let ends = db.query_sink_ends_for(&id, Some(0)).unwrap();
        assert_eq!(ends.len(), 2);
        assert_eq!((ends[0].record_idx, ends[1].record_idx), (2, 3));
        assert_eq!(
            ends[1].kind,
            crate::sidecar::SinkEndKind::Terminal {
                end: crate::sidecar::SinkEnd::Sealed,
                drops: u64::MAX
            }
        );
        let calls = db.query_calls_for(&id, None).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].run_idx, 1);
        assert_eq!(calls[0].stream_drops, u64::MAX);
        assert!(!db.query_capture_truncated_for(&id, None).unwrap());
        assert_eq!(db.delete_by_run_id(&id).unwrap(), 2);
        assert!(db.query_calls_for(&id, None).unwrap().is_empty());
        assert!(db.query_sink_ends_for(&id, None).unwrap().is_empty());
    }

    // Every unstored session keeps its rows under its own id: moving the
    // `dirty` alias to a later one deletes nothing. A session whose second
    // run cannot be written stores none of it, so no committed run is left
    // under an id nothing announced.
    #[test]
    fn unstored_sessions_outlive_the_alias_and_store_whole_or_not_at_all() {
        let path = crate::test_scratch::scratch("db-sidecar", "unstored").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        let data = library_capture();
        let meta = |total_runs| SessionMeta {
            best_run_idx: 0,
            total_runs,
            run_info: None,
            sidecar_only: true,
        };
        for uuid in ["cell1111", "cell2222"] {
            db.store_session(uuid, &[&data, &data], &meta(2)).unwrap();
            db.set_latest("dirty", uuid).unwrap();
        }
        assert_eq!(db.resolve_latest("dirty").unwrap(), "cell2222");
        let first = super::super::RunId::new("cell1111".to_owned());
        assert!(db.has_data_for(&first).unwrap());
        assert_eq!(db.query_meta_for(&first).unwrap(), (0, 2));
        assert_eq!(db.query_calls_for(&first, None).unwrap().len(), 2);

        let mut broken = library_capture();
        let marker = || {
            crate::sidecar::Record::Marker(crate::sidecar::Marker {
                marker_idx: 0,
                timestamp_us: 5,
                name: "SAME".to_owned(),
                run_idx: 0,
                call: None,
            })
        };
        broken.records = vec![marker(), marker()];
        assert!(
            db.store_session("cell3333", &[&data, &broken], &meta(2))
                .is_err()
        );
        assert!(db.uuids_matching_prefix("cell3333").unwrap().is_empty());
    }

    // A store stamped newer than this brokkr knows is refused, and the stamp is
    // left exactly as found.
    #[test]
    fn read_only_open_refuses_a_newer_store() {
        let path = crate::test_scratch::scratch("db-sidecar", "ro_newer").join("s.db");
        drop(SidecarDb::open(&path).unwrap());
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.pragma_update(None, "user_version", SIDECAR_VERSION + 1)
            .unwrap();
        drop(raw);

        let err = SidecarDb::open_read_only(&path).err().expect("refused");
        assert!(err.to_string().contains("newer than this brokkr"), "{err}");
        let raw = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = raw
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SIDECAR_VERSION + 1, "no downgrade");
    }

    // A prefix shared by two sessions must be surfaced as ambiguous so callers
    // cannot accidentally combine two timelines.
    #[test]
    fn ambiguous_prefix_is_reported_not_merged() {
        let path = crate::test_scratch::scratch("db-sidecar", "ambiguous").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        insert_session(&db, "abc111", "A");
        insert_session(&db, "abc222", "B");

        let store =
            super::super::RunStore::open_read_only(&path.with_file_name("r.db"), &path).unwrap();
        let ids = match store.resolve(super::super::RunRef::Uuid("abc")).unwrap() {
            super::super::Resolved::Ambiguous(ids) => ids,
            _ => panic!("expected an ambiguous prefix"),
        };
        assert!(
            ids.iter().any(|id| id.as_str() == "abc111")
                && ids.iter().any(|id| id.as_str() == "abc222"),
            "lists both candidates: {ids:?}"
        );

        let id = match store.resolve(super::super::RunRef::Uuid("abc1")).unwrap() {
            super::super::Resolved::One(id) => id,
            _ => panic!("expected one result"),
        };
        let markers = store.query_sidecar_markers(&id, None).unwrap();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].name, "A");
        assert!(matches!(
            store.resolve(super::super::RunRef::Uuid("abc2")).unwrap(),
            super::super::Resolved::One(id) if id.as_str() == "abc222"
        ));
    }

    #[test]
    fn empty_and_wildcard_prefixes_match_nothing_extra() {
        let path = crate::test_scratch::scratch("db-sidecar", "empty_wildcard").join("s.db");
        let db = SidecarDb::open(&path).unwrap();
        insert_session(&db, "abc111", "A");

        let store =
            super::super::RunStore::open_read_only(&path.with_file_name("r.db"), &path).unwrap();
        assert!(store.resolve(super::super::RunRef::Uuid("")).is_err());
        assert!(
            db.uuids_matching_prefix("a_c").unwrap().is_empty(),
            "_ is literal"
        );
        assert!(
            db.uuids_matching_prefix("%").unwrap().is_empty(),
            "% is literal"
        );
        assert_eq!(
            db.delete_by_run_id(&RunId::new("abc".to_owned())).unwrap(),
            0,
            "a prefix is not an identity"
        );
        assert_eq!(
            db.delete_by_run_id(&RunId::new("abc111".to_owned()))
                .unwrap(),
            1
        );
    }

    #[test]
    fn creates_restorable_backup() {
        let dir = temp_dir("restorable");
        let src = create_test_sidecar(&dir, "src.db");
        let dst = dir.join("backup.db");

        backup_to_path(&src, &dst).unwrap();

        // Verify the backup is a single file (no WAL).
        assert!(dst.exists());
        assert!(!dir.join("backup.db-wal").exists());

        // Verify expected data.
        let conn =
            rusqlite::Connection::open_with_flags(&dst, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sidecar_markers WHERE result_uuid = 'test-uuid'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_contains_latest_data_even_with_reader_open() {
        let dir = temp_dir("reader");
        let src = create_test_sidecar(&dir, "src-reader.db");
        let dst = dir.join("backup-reader.db");

        // Open a reader connection that stays alive during backup.
        let _reader =
            rusqlite::Connection::open_with_flags(&src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();

        // Write more data while the reader is open.
        {
            let db = SidecarDb::open(&src).unwrap();
            db.conn
                .execute(
                    "INSERT INTO sidecar_markers (result_uuid, run_idx, marker_idx, \
                     timestamp_us, name) VALUES ('second-uuid', 0, 0, 2000, 'second')",
                    [],
                )
                .unwrap();
            // Don't drop db yet - keep writer alive too.

            backup_to_path(&src, &dst).unwrap();
        }

        // Verify backup has both rows.
        let conn =
            rusqlite::Connection::open_with_flags(&dst, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sidecar_markers", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_overwrites_existing_destination() {
        let dir = temp_dir("overwrite");
        let src = create_test_sidecar(&dir, "src-overwrite.db");
        let dst = dir.join("backup-overwrite.db");

        // Create an initial backup.
        backup_to_path(&src, &dst).unwrap();

        // Add more data to source.
        {
            let db = SidecarDb::open(&src).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO sidecar_markers (result_uuid, run_idx, marker_idx, \
                     timestamp_us, name) VALUES ('second', 0, 0, 2000, 'second')",
                    [],
                )
                .unwrap();
        }

        // Backup again over the existing destination.
        backup_to_path(&src, &dst).unwrap();

        // Verify the backup has both rows.
        let conn =
            rusqlite::Connection::open_with_flags(&dst, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sidecar_markers", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);

        std::fs::remove_dir_all(&dir).ok();
    }
}
