//! Database schema, DDL, and connection lifecycle.

use std::path::Path;

use super::ResultsDb;
use super::migrate;
use crate::error::DevError;

// ---------------------------------------------------------------------------
// Schema DDL
// ---------------------------------------------------------------------------

/// DDL for the per-iteration wall table. Referenced by both [`SCHEMA`] (fresh
/// databases) and the v15->v16 migration (existing ones) so the two can't drift.
///
/// `--bench N` reports best-of-N, but the *ordering* of the N walls is the drift
/// signal: iteration 1 faster than iteration 3 on a scratch-heavy run is the
/// SLC-cache-exhaustion signature, while iteration 1 slower than 2/3 is the
/// cold-page-cache signature. Those are opposite diagnoses, so this is
/// deliberately not `run_distribution`: min/p50/p95/max sorts the samples and
/// throws the ordering - the entire signal - away. `run_idx` is the 0-based
/// iteration number as executed.
///
/// `elapsed_us` is the same wall in microseconds, NULL unless the loop
/// measured it (added by v18->v19; `migrate_v18_to_v19` adds it to tables
/// created before then). `elapsed_ms` is that rounded where both exist.
pub(super) const RUN_ITERATIONS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS run_iterations (
    run_id      INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    run_idx     INTEGER NOT NULL,
    elapsed_ms  INTEGER NOT NULL,
    elapsed_us  INTEGER,
    PRIMARY KEY (run_id, run_idx)
);
";

/// The v25->v26 migration creates this table for canonical library plans
/// and contexts. Keep the migration DDL and any documents already on disk.
/// Current readers use the digests stored with the runs.
pub(super) const LIBRARY_DOCUMENTS_DDL: &str = "\
CREATE TABLE IF NOT EXISTS library_documents (
    digest      TEXT NOT NULL PRIMARY KEY,
    canonical   TEXT NOT NULL
);
";

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS runs (
    id              INTEGER PRIMARY KEY,
    timestamp       TEXT NOT NULL,
    hostname        TEXT NOT NULL,
    [commit]        TEXT NOT NULL,
    subject         TEXT NOT NULL,
    command         TEXT NOT NULL,
    mode            TEXT,
    input_file      TEXT,
    input_mb        REAL,
    elapsed_ms      INTEGER NOT NULL,
    -- Exact wall in microseconds, NULL unless the harness path knew it (the
    -- stderr-kv path, from a fractional `elapsed_ms=` line, or a path brokkr
    -- timed itself from an exact Duration, including run_distribution, where
    -- it is the fastest sample). elapsed_ms stays
    -- the required, integer, always-present column every query and historical
    -- row depends on; this is the finer reading beside it, for workloads whose
    -- interesting deltas are smaller than a millisecond. Where both exist,
    -- elapsed_ms is this rounded.
    elapsed_us      INTEGER,
    peak_rss_mb     REAL,
    cargo_features  TEXT,
    cargo_profile   TEXT DEFAULT 'release',
    kernel          TEXT,
    cpu_governor    TEXT,
    avail_memory_mb INTEGER,
    storage_notes   TEXT,
    uuid            TEXT,
    cli_args        TEXT,
    -- Results predating project attribution belong to the original pbfhogg store.
    project         TEXT NOT NULL DEFAULT 'pbfhogg',
    -- Marker that actually ended the child; NULL unless --stop fired.
    stop_marker     TEXT,
    -- User's configured --stop spelling, retained separately from its outcome.
    stop_marker_requested TEXT,
    -- JSON argv array for new brokkr invocations. Historical rows retain
    -- their original joined string. Parallel to cli_args, which captures the
    -- subprocess invocation of the tool.
    brokkr_args     TEXT,
    arm_key         TEXT
);
CREATE INDEX IF NOT EXISTS idx_runs_commit ON runs([commit]);
CREATE INDEX IF NOT EXISTS idx_runs_command ON runs(command);
CREATE INDEX IF NOT EXISTS idx_runs_timestamp ON runs(timestamp);
CREATE INDEX IF NOT EXISTS idx_runs_project ON runs(project);
-- Also created by the v0->v1 migration, which a fresh database never runs;
-- without this line only databases old enough to have migrated had it.
CREATE INDEX IF NOT EXISTS idx_runs_uuid ON runs(uuid);

-- The *_us columns carry the same statistics in microseconds, NULL for rows
-- recorded before v19 (whose samples were rounded to whole milliseconds at
-- measure time, so a sub-0.5 ms query stored 0). Where both exist, *_ms is
-- the *_us value rounded to nearest.
CREATE TABLE IF NOT EXISTS run_distribution (
    run_id      INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    samples     INTEGER NOT NULL,
    min_ms      INTEGER NOT NULL,
    p50_ms      INTEGER NOT NULL,
    p95_ms      INTEGER NOT NULL,
    max_ms      INTEGER NOT NULL,
    min_us      INTEGER,
    p50_us      INTEGER,
    p95_us      INTEGER,
    max_us      INTEGER,
    PRIMARY KEY (run_id)
);

CREATE TABLE IF NOT EXISTS run_kv (
    run_id      INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    key         TEXT NOT NULL,
    value_int   INTEGER,
    value_real  REAL,
    value_text  TEXT,
    PRIMARY KEY (run_id, key)
);
CREATE INDEX IF NOT EXISTS idx_run_kv_key ON run_kv(key, run_id);

CREATE TABLE IF NOT EXISTS hotpath_functions (
    id              INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    section         TEXT NOT NULL,
    description     TEXT,
    ordinal         INTEGER NOT NULL,
    name            TEXT NOT NULL,
    calls           INTEGER,
    avg             TEXT,
    total           TEXT,
    percent_total   TEXT,
    p50             TEXT,
    p95             TEXT,
    p99             TEXT
);
CREATE INDEX IF NOT EXISTS idx_hotpath_functions_run_id ON hotpath_functions(run_id);

CREATE TABLE IF NOT EXISTS hotpath_threads (
    id              INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    status          TEXT,
    cpu_percent     TEXT,
    cpu_percent_max TEXT,
    cpu_percent_avg TEXT,
    alloc_bytes     TEXT,
    dealloc_bytes   TEXT,
    mem_diff        TEXT
);
CREATE INDEX IF NOT EXISTS idx_hotpath_threads_run_id ON hotpath_threads(run_id);
";

/// Typed hotpath metrics are separate from the legacy display columns above.
/// The parent rows keep names and ordering; these tables carry normalized
/// values and arbitrary percentile keys.
pub(super) const HOTPATH_TYPED_DDL: &str = "\
CREATE TABLE IF NOT EXISTS hotpath_function_metrics (
    function_id   INTEGER NOT NULL REFERENCES hotpath_functions(id) ON DELETE CASCADE,
    metric        TEXT NOT NULL CHECK (metric IN ('avg', 'total', 'percent_total')),
    quantity_kind TEXT NOT NULL CHECK (quantity_kind IN ('duration_ns', 'bytes', 'percent')),
    value_int     INTEGER,
    value_real    REAL,
    PRIMARY KEY (function_id, metric),
    CHECK (
        (quantity_kind = 'percent' AND value_int IS NULL AND value_real IS NOT NULL) OR
        (quantity_kind IN ('duration_ns', 'bytes') AND value_int IS NOT NULL AND value_real IS NULL)
    )
);

CREATE TABLE IF NOT EXISTS hotpath_function_percentiles (
    function_id   INTEGER NOT NULL REFERENCES hotpath_functions(id) ON DELETE CASCADE,
    percentile    REAL NOT NULL CHECK (percentile >= 0 AND percentile <= 100),
    quantity_kind TEXT NOT NULL CHECK (quantity_kind IN ('duration_ns', 'bytes', 'percent')),
    value_int     INTEGER,
    value_real    REAL,
    PRIMARY KEY (function_id, percentile),
    CHECK (
        (quantity_kind = 'percent' AND value_int IS NULL AND value_real IS NOT NULL) OR
        (quantity_kind IN ('duration_ns', 'bytes') AND value_int IS NOT NULL AND value_real IS NULL)
    )
);

CREATE TABLE IF NOT EXISTS hotpath_thread_metrics (
    thread_id     INTEGER NOT NULL REFERENCES hotpath_threads(id) ON DELETE CASCADE,
    metric        TEXT NOT NULL CHECK (metric IN (
        'cpu_percent', 'cpu_percent_max', 'cpu_percent_avg',
        'alloc_bytes', 'dealloc_bytes', 'mem_diff'
    )),
    quantity_kind TEXT NOT NULL CHECK (quantity_kind IN ('duration_ns', 'bytes', 'percent')),
    value_int     INTEGER,
    value_real    REAL,
    PRIMARY KEY (thread_id, metric),
    CHECK (
        (quantity_kind = 'percent' AND value_int IS NULL AND value_real IS NOT NULL) OR
        (quantity_kind IN ('duration_ns', 'bytes') AND value_int IS NOT NULL AND value_real IS NULL)
    )
);
";

// ---------------------------------------------------------------------------
// SQL fragments shared across query modules
// ---------------------------------------------------------------------------

pub(super) const SELECT_COLS: &str = "\
id, timestamp, hostname, [commit], subject, command, mode, \
input_file, input_mb, elapsed_ms, elapsed_us, peak_rss_mb, cargo_features, cargo_profile, \
kernel, cpu_governor, avail_memory_mb, storage_notes, uuid, \
cli_args, project, stop_marker, stop_marker_requested, brokkr_args, arm_key";

// ResultsDb::insert uses this to seed query and deletion fixtures.
#[cfg(test)]
pub(super) const INSERT_SQL: &str = "\
INSERT INTO runs (\
    timestamp, hostname, [commit], subject, command, mode, \
    input_file, input_mb, elapsed_ms, elapsed_us, peak_rss_mb, cargo_features, cargo_profile, \
    kernel, cpu_governor, avail_memory_mb, storage_notes, uuid, \
    cli_args, project, stop_marker, stop_marker_requested, brokkr_args, arm_key\
) VALUES (\
    datetime('now'), ?1, ?2, ?3, ?4, ?5, \
    ?6, ?7, ?8, ?9, ?10, ?11, \
    ?12, ?13, ?14, ?15, ?16, \
    ?17, ?18, ?19, ?20, ?21, ?22, ?23\
)";

// ---------------------------------------------------------------------------
// Connection lifecycle
// ---------------------------------------------------------------------------

impl ResultsDb {
    /// Create or migrate a fixture database.
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Self, DevError> {
        let conn = super::store::open_read_write(path, "results.db", migrate::SCHEMA_VERSION)?;
        super::store::migrate(&conn, "results.db", migrate::SCHEMA_VERSION, apply_schema)?;
        Ok(Self { conn })
    }

    pub(crate) fn open_for_delete(path: &Path) -> Result<Self, DevError> {
        let conn = super::store::open_existing_for_write(path)?;
        super::store::migrate(
            &conn,
            "results.db",
            migrate::SCHEMA_VERSION,
            |conn, version| {
                // The split store has no home for the embedded summary's
                // payload. Keep the source recoverable, including partial
                // stores whose remaining tables v9 would leave unrecognized.
                if version < 9 {
                    for table in ["sidecar_samples", "sidecar_markers", "sidecar_summary"] {
                        if super::store::table_exists(conn, table)?
                            && conn.query_row(
                                &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
                                [],
                                |row| row.get::<_, bool>(0),
                            )?
                        {
                            return Err(DevError::Database(
                                "cannot invalidate results.db with legacy embedded sidecar data"
                                    .into(),
                            ));
                        }
                    }
                }
                apply_history_schema(conn, version)
            },
        )?;
        Ok(Self { conn })
    }

    /// Open the typed history, upgrading older schemas on a private copy.
    pub(crate) fn open_read_only(path: &Path) -> Result<Self, DevError> {
        let conn = super::store::open_typed_read_only(
            path,
            "results.db",
            migrate::SCHEMA_VERSION,
            apply_history_schema,
        )?;
        Ok(Self { conn })
    }
}

fn apply_history_schema(conn: &rusqlite::Connection, version: i64) -> Result<(), DevError> {
    if super::store::table_exists(conn, "runs")? {
        let has_uuid = super::store::column_exists(conn, "runs", "uuid")?;
        if version < 1 || !has_uuid {
            if !has_uuid {
                conn.execute_batch("ALTER TABLE runs ADD COLUMN uuid TEXT")?;
            }
            // A snapshot cannot persist the IDs the original backfill would
            // generate. Use the same stable IDs on repeated reads and on the
            // forced-delete reopen, including a legacy file stamped v1.
            let mut select = conn.prepare(
                "SELECT id, printf('%lld:%Q:%Q:%Q:%Q:%Q:%lld',
                                   id, timestamp, hostname, [commit], subject, command, elapsed_ms)
                 FROM runs WHERE uuid IS NULL",
            )?;
            let rows = select
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut update = conn.prepare("UPDATE runs SET uuid = ?1 WHERE id = ?2")?;
            for (id, identity) in rows {
                let hash = xxhash_rust::xxh3::xxh3_128(identity.as_bytes());
                let uuid = format!("{hash:032x}");
                update.execute(rusqlite::params![uuid, id])?;
            }
        }
    }
    apply_schema(conn, version)
}

fn apply_schema(conn: &rusqlite::Connection, version: i64) -> Result<(), DevError> {
    // Migrate existing databases before applying SCHEMA so indexes on
    // migrated columns exist by the time CREATE INDEX runs.
    migrate::run_migrations(conn, version)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(HOTPATH_TYPED_DDL)?;
    conn.execute_batch(RUN_ITERATIONS_DDL)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn preview_preserves_embedded_sidecar_rows_and_force_refuses_to_drop_them() {
        let dir = crate::test_scratch::scratch("db-results", "embedded_sidecar");
        let results_path = dir.join("results.db");
        let sidecar_path = dir.join("sidecar.db");
        let db = ResultsDb::open(&results_path).unwrap();
        db.conn
            .execute_batch(
                "ALTER TABLE runs RENAME COLUMN mode TO variant;
                 INSERT INTO runs (timestamp, hostname, [commit], subject, command,
                                   variant, elapsed_ms, uuid)
                 VALUES ('2026-01-01', 'host', 'abcdef0', '', 'bench inspect',
                         NULL, 1, 'old111');
                 CREATE TABLE sidecar_samples (result_uuid TEXT, sample_idx INTEGER);
                 INSERT INTO sidecar_samples VALUES ('old111', 0);
                 PRAGMA user_version = 8;",
            )
            .unwrap();
        drop(db);

        let store = crate::db::RunStore::open_read_only(&results_path, &sidecar_path).unwrap();
        let targets = store
            .select_runs(crate::db::RunSelector::Uuid("old"))
            .unwrap();
        assert_eq!(targets.len(), 1);
        let row = store.result_preview(&targets[0]).unwrap().unwrap();
        assert_eq!(row.command, "inspect");
        drop(store);

        let error = ResultsDb::open_for_delete(&results_path).err().unwrap();
        assert!(error.to_string().contains("legacy embedded sidecar data"));
        let source = super::super::store::open_read_only(&results_path).unwrap();
        let version: i64 = source
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let samples: i64 = source
            .query_row("SELECT COUNT(*) FROM sidecar_samples", [], |row| row.get(0))
            .unwrap();
        assert_eq!((version, samples), (8, 1));
    }

    #[test]
    fn force_keeps_embedded_summary_when_the_samples_table_is_missing() {
        let path = crate::test_scratch::scratch_path("db-results", "embedded_summary_only");
        let db = ResultsDb::open(&path).unwrap();
        db.conn
            .execute_batch(
                "CREATE TABLE sidecar_summary (
                     result_uuid TEXT NOT NULL, run_idx INTEGER NOT NULL DEFAULT 0,
                     vm_hwm_kb INTEGER, sample_count INTEGER, marker_count INTEGER,
                     wall_time_ms INTEGER, PRIMARY KEY (result_uuid, run_idx));
                 INSERT INTO sidecar_summary VALUES ('old111', 0, 200, 0, 0, 50);
                 PRAGMA user_version = 8;",
            )
            .unwrap();
        drop(db);

        let error = ResultsDb::open_for_delete(&path).err().unwrap();
        assert!(error.to_string().contains("legacy embedded sidecar data"));
        let source = super::super::store::open_read_only(&path).unwrap();
        let version: i64 = source
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let wall: i64 = source
            .query_row("SELECT wall_time_ms FROM sidecar_summary", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!((version, wall), (8, 50));
    }

    #[test]
    fn typed_opens_do_not_create_missing_files() {
        let dir = crate::test_scratch::scratch("db-results", "missing_typed_store");
        let path = dir.join("results.db");
        assert!(ResultsDb::open_read_only(&path).is_err());
        assert!(ResultsDb::open_for_delete(&path).is_err());
        assert!(!path.exists());
    }
}
