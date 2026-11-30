//! The frozen migration chain and the open policy.
//!
//! [`MIGRATIONS`] owns the schema: step N takes `user_version` N to N + 1,
//! and a step once shipped never changes, since every store and the results
//! server replay the same chain. A new column or table is a new step. The
//! golden test in `tests.rs` fails when a shipped step's product changes.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use super::StoreError;

/// Version 1: the evidence model. Sample columns are spelled out here, not
/// generated from [`super::Sample`], so a later sample field is a new step.
const V1: &str = "
CREATE TABLE configs (
    digest TEXT PRIMARY KEY NOT NULL,
    text   TEXT NOT NULL
) STRICT;

CREATE TABLE runs (
    id                   INTEGER PRIMARY KEY,
    uuid                 TEXT NOT NULL UNIQUE,
    format               INTEGER NOT NULL,
    project              TEXT NOT NULL,
    bench                TEXT NOT NULL,
    checkout             TEXT NOT NULL,
    hostname             TEXT NOT NULL,
    git_commit           TEXT NOT NULL,
    dirty                INTEGER NOT NULL CHECK (dirty IN (0, 1)),
    subject              TEXT,
    started_unix_ms      INTEGER NOT NULL,
    brokkr_version       TEXT NOT NULL,
    argv                 TEXT NOT NULL,
    kernel               TEXT,
    cpu_governor         TEXT,
    avail_memory_mb      INTEGER,
    captured_env         TEXT NOT NULL,
    target               TEXT,
    profile              TEXT NOT NULL,
    features             TEXT NOT NULL,
    default_features     INTEGER NOT NULL CHECK (default_features IN (0, 1)),
    resolved_bin         TEXT,
    resolved_features    TEXT,
    artifact             TEXT,
    config_digest        TEXT NOT NULL REFERENCES configs(digest),
    iterations_requested INTEGER NOT NULL CHECK (iterations_requested > 0),
    outcome              TEXT NOT NULL CHECK (outcome IN ('completed', 'failed', 'interrupted')),
    failure              TEXT,
    best_iteration       INTEGER,
    pairing_key          TEXT NOT NULL,
    CHECK ((outcome = 'completed') = (best_iteration IS NOT NULL)),
    CHECK ((outcome = 'failed') = (failure IS NOT NULL)),
    CHECK ((resolved_bin IS NULL) = (resolved_features IS NULL))
) STRICT;
CREATE INDEX runs_by_pairing ON runs(project, pairing_key);
CREATE INDEX runs_by_bench ON runs(project, bench, started_unix_ms);

CREATE TABLE run_params (
    run_id    INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    name      TEXT NOT NULL,
    many      INTEGER NOT NULL CHECK (many IN (0, 1)),
    from_path TEXT,
    PRIMARY KEY (run_id, name)
) STRICT;

CREATE TABLE run_param_values (
    run_id   INTEGER NOT NULL,
    name     TEXT NOT NULL,
    position INTEGER NOT NULL,
    key      TEXT NOT NULL,
    digest   TEXT,
    PRIMARY KEY (run_id, name, position),
    FOREIGN KEY (run_id, name) REFERENCES run_params(run_id, name) ON DELETE CASCADE
) STRICT;

CREATE TABLE iterations (
    run_id  INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    idx     INTEGER NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('completed', 'failed', 'interrupted')),
    verdict TEXT,
    failure TEXT,
    wall_us INTEGER,
    record  TEXT,
    PRIMARY KEY (run_id, idx),
    CHECK (outcome = 'completed' OR verdict IS NULL),
    CHECK ((outcome = 'failed') = (failure IS NOT NULL))
) STRICT;

CREATE TABLE children (
    id                   INTEGER PRIMARY KEY,
    run_id               INTEGER NOT NULL,
    iteration            INTEGER NOT NULL,
    idx                  INTEGER NOT NULL,
    program              TEXT NOT NULL,
    argv                 TEXT NOT NULL,
    env                  TEXT NOT NULL,
    pid                  INTEGER,
    origin_offset_us     INTEGER NOT NULL,
    wall_us              INTEGER NOT NULL,
    ending_kind          TEXT NOT NULL CHECK (ending_kind IN
        ('exited', 'signal', 'stop_marker', 'deadline', 'interrupted', 'wait_failed')),
    ending_value         INTEGER,
    ending_text          TEXT,
    rejected_lines       INTEGER NOT NULL,
    fifo_unread          INTEGER NOT NULL CHECK (fifo_unread IN (0, 1)),
    records_capped       INTEGER NOT NULL CHECK (records_capped IN (0, 1)),
    samples_capped       INTEGER NOT NULL CHECK (samples_capped IN (0, 1)),
    output_truncated     INTEGER NOT NULL CHECK (output_truncated IN (0, 1)),
    clock_outliers       INTEGER NOT NULL,
    clock_outlier_min_us INTEGER,
    calls_seen           TEXT NOT NULL,
    calls_overflowed     INTEGER NOT NULL CHECK (calls_overflowed IN (0, 1)),
    UNIQUE (run_id, iteration, idx),
    FOREIGN KEY (run_id, iteration) REFERENCES iterations(run_id, idx) ON DELETE CASCADE
) STRICT;

CREATE TABLE samples (
    child_id              INTEGER NOT NULL REFERENCES children(id) ON DELETE CASCADE,
    sample_idx            INTEGER NOT NULL,
    timestamp_us          INTEGER NOT NULL,
    rss_kb                INTEGER NOT NULL,
    anon_kb               INTEGER NOT NULL,
    file_kb               INTEGER NOT NULL,
    shmem_kb              INTEGER NOT NULL,
    swap_kb               INTEGER NOT NULL,
    vsize_kb              INTEGER NOT NULL,
    vm_hwm_kb             INTEGER NOT NULL,
    utime                 INTEGER NOT NULL,
    stime                 INTEGER NOT NULL,
    num_threads           INTEGER NOT NULL,
    minflt                INTEGER NOT NULL,
    majflt                INTEGER NOT NULL,
    rchar                 INTEGER NOT NULL,
    wchar                 INTEGER NOT NULL,
    read_bytes            INTEGER NOT NULL,
    write_bytes           INTEGER NOT NULL,
    cancelled_write_bytes INTEGER NOT NULL,
    syscr                 INTEGER NOT NULL,
    syscw                 INTEGER NOT NULL,
    vol_cs                INTEGER NOT NULL,
    nonvol_cs             INTEGER NOT NULL,
    PRIMARY KEY (child_id, sample_idx)
) STRICT;

CREATE TABLE markers (
    child_id     INTEGER NOT NULL REFERENCES children(id) ON DELETE CASCADE,
    record_idx   INTEGER NOT NULL,
    marker_idx   INTEGER NOT NULL,
    timestamp_us INTEGER NOT NULL,
    call_id      TEXT,
    name         TEXT NOT NULL,
    PRIMARY KEY (child_id, record_idx),
    UNIQUE (child_id, marker_idx)
) STRICT;

CREATE TABLE counters (
    child_id     INTEGER NOT NULL REFERENCES children(id) ON DELETE CASCADE,
    record_idx   INTEGER NOT NULL,
    timestamp_us INTEGER NOT NULL,
    call_id      TEXT,
    name         TEXT NOT NULL,
    value        INTEGER NOT NULL,
    PRIMARY KEY (child_id, record_idx)
) STRICT;

CREATE TABLE sink_records (
    child_id     INTEGER NOT NULL REFERENCES children(id) ON DELETE CASCADE,
    record_idx   INTEGER NOT NULL,
    timestamp_us INTEGER NOT NULL,
    call_id      TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('sealing', 'terminal')),
    name         TEXT,
    value        INTEGER,
    end_state    TEXT,
    drops        TEXT,
    PRIMARY KEY (child_id, record_idx),
    CHECK ((kind = 'sealing') = (name IS NOT NULL AND value IS NOT NULL)),
    CHECK ((kind = 'terminal') = (end_state IS NOT NULL AND drops IS NOT NULL))
) STRICT;
";

/// Version 2: hotpath capture. A run's measurement, every earlier run a
/// timing run, and each marked child's capture beside it.
const V2: &str = "
ALTER TABLE runs ADD COLUMN measurement TEXT NOT NULL DEFAULT 'timing'
    CHECK (measurement IN ('timing', 'hotpath'));

CREATE TABLE child_hotpath (
    child_id   INTEGER PRIMARY KEY REFERENCES children(id) ON DELETE CASCADE,
    stage      TEXT NOT NULL,
    occurrence INTEGER NOT NULL CHECK (occurrence > 0),
    status     TEXT NOT NULL CHECK (status IN
        ('captured', 'missing', 'invalid', 'unreadable', 'over_budget')),
    reason     TEXT,
    report     TEXT,
    CHECK ((status = 'captured') = (report IS NOT NULL)),
    CHECK ((status IN ('invalid', 'unreadable')) = (reason IS NOT NULL))
) STRICT;
";

/// Version 3: external executables. A `program` call's child, with the
/// absolute path it ran and that file's digest as read at launch, or why it
/// could not be read. A child without a row made no separate observation.
const V3: &str = "
CREATE TABLE child_executable (
    child_id     INTEGER PRIMARY KEY REFERENCES children(id) ON DELETE CASCADE,
    path         TEXT NOT NULL CHECK (substr(path, 1, 1) = '/'),
    digest       TEXT,
    digest_error TEXT,
    CHECK ((digest IS NOT NULL) <> (digest_error IS NOT NULL)),
    CHECK (digest_error IS NULL OR digest_error <> '')
) STRICT;
";

/// Version 4: marks. One append-only log of mark requests per store, each
/// row the exact request as submitted; what they mean is a fold over a
/// project's rows in id order (`marks.rs`). No run row is touched.
const V4: &str = "
CREATE TABLE marks (
    id         INTEGER PRIMARY KEY,
    uuid       TEXT NOT NULL UNIQUE,
    project    TEXT NOT NULL,
    at_unix_ms INTEGER NOT NULL,
    hostname   TEXT NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN
        ('retire', 'unretire', 'invalidate', 'revalidate', 'rename')),
    name       TEXT,
    target     TEXT,
    run        TEXT REFERENCES runs(uuid),
    reason     TEXT,
    CHECK ((kind IN ('retire', 'unretire', 'rename')) = (name IS NOT NULL)),
    CHECK ((kind = 'rename') = (target IS NOT NULL)),
    CHECK ((kind IN ('invalidate', 'revalidate')) = (run IS NOT NULL)),
    CHECK ((kind IN ('retire', 'invalidate')) = (reason IS NOT NULL))
) STRICT;
CREATE INDEX marks_by_project ON marks(project, id);
";

/// Version 5: alloc profiling. V2's CHECK on `measurement` cannot be widened
/// in place, and rebuilding `runs` would cascade through every table that
/// references it, so an alloc run is stored as `measurement = 'hotpath'`
/// with `alloc` set; every earlier run is not alloc.
const V5: &str = "
ALTER TABLE runs ADD COLUMN alloc INTEGER NOT NULL DEFAULT 0
    CHECK (alloc IN (0, 1) AND (alloc = 0 OR measurement = 'hotpath'));
";

/// Version 6: stderr tails. Each child brokkr spooled stderr for, with
/// whether its call's borrow was released before the snapshot, the size
/// observed and what was kept of the end. A child without a row was not
/// observed.
const V6: &str = "
CREATE TABLE child_stderr (
    child_id INTEGER PRIMARY KEY REFERENCES children(id) ON DELETE CASCADE,
    released INTEGER NOT NULL CHECK (released IN (0, 1)),
    bytes    INTEGER CHECK (bytes IS NULL OR bytes >= 0),
    status   TEXT NOT NULL CHECK (status IN ('kept', 'over_budget', 'unreadable')),
    text     TEXT,
    raw      INTEGER CHECK (raw IS NULL OR raw >= 0),
    cut      INTEGER CHECK (cut IS NULL OR cut IN (0, 1)),
    reason   TEXT,
    CHECK ((status = 'kept') = (text IS NOT NULL AND raw IS NOT NULL AND cut IS NOT NULL)),
    CHECK ((status = 'kept') OR (text IS NULL AND raw IS NULL AND cut IS NULL)),
    CHECK ((status = 'unreadable') = (reason IS NOT NULL))
) STRICT;
";

/// Version 7: the measured child. A child marked `measured` is the one whose
/// wall is its iteration's result; every child stored before is unmarked.
const V7: &str = "
ALTER TABLE children ADD COLUMN measured INTEGER NOT NULL DEFAULT 0
    CHECK (measured IN (0, 1));
";

/// Version 8: page-cache preparation. A call that prepared its inputs
/// `cold` or `warm`, with the procedure, the scan interval and each file
/// it prepared, by inode, with every path listed for it. A child without a
/// row recorded no preparation.
const V8: &str = "
CREATE TABLE child_cache (
    child_id     INTEGER PRIMARY KEY REFERENCES children(id) ON DELETE CASCADE,
    procedure    TEXT NOT NULL CHECK (procedure <> ''),
    scan_from_us INTEGER NOT NULL CHECK (scan_from_us >= 0),
    scan_to_us   INTEGER NOT NULL CHECK (scan_to_us >= scan_from_us)
) STRICT;

CREATE TABLE child_cache_file (
    child_id INTEGER NOT NULL REFERENCES child_cache(child_id) ON DELETE CASCADE,
    ordinal  INTEGER NOT NULL CHECK (ordinal >= 0),
    mode     TEXT NOT NULL CHECK (mode IN ('cold', 'warm')),
    bytes    INTEGER NOT NULL CHECK (bytes >= 0),
    resident INTEGER NOT NULL CHECK (resident >= 0 AND resident <= bytes),
    PRIMARY KEY (child_id, ordinal)
) STRICT;

CREATE TABLE child_cache_path (
    child_id INTEGER NOT NULL,
    file     INTEGER NOT NULL,
    ordinal  INTEGER NOT NULL CHECK (ordinal >= 0),
    path     TEXT NOT NULL CHECK (substr(path, 1, 1) = '/'),
    PRIMARY KEY (child_id, file, ordinal),
    FOREIGN KEY (child_id, file) REFERENCES child_cache_file(child_id, ordinal)
        ON DELETE CASCADE
) STRICT;
";

/// Version 9: Git LFS pointers. The tracked files a `--commit` worktree was
/// admitted with as LFS pointers, a JSON array of `{path, oid}`; NULL when
/// not recorded, which is every earlier run.
const V9: &str = "
ALTER TABLE runs ADD COLUMN lfs_pointers TEXT
    CHECK (lfs_pointers IS NULL OR json_type(lfs_pointers) = 'array');
";

/// Version 10: the build root's `Cargo.lock`, a JSON object `{source,
/// digest?}`; NULL when not recorded, which is every earlier run.
const V10: &str = "
ALTER TABLE runs ADD COLUMN lockfile TEXT
    CHECK (lockfile IS NULL OR json_type(lockfile) = 'object');
";

/// Version 11: host state. A run's previous command and fstrim timer stamp;
/// each iteration's host trace as a JSON object without its periodic
/// readings, which are rows of `host_readings` by ordinal, each part NULL
/// when its read failed. NULL and no rows when not observed, which is every
/// earlier run.
const V11: &str = "
ALTER TABLE runs ADD COLUMN previous_command TEXT
    CHECK (previous_command IS NULL OR json_type(previous_command) = 'object');
ALTER TABLE runs ADD COLUMN fstrim_timer_unix_ms INTEGER;
ALTER TABLE iterations ADD COLUMN host TEXT
    CHECK (host IS NULL OR json_type(host) = 'object');

CREATE TABLE host_readings (
    run_id            INTEGER NOT NULL,
    iteration         INTEGER NOT NULL,
    ordinal           INTEGER NOT NULL CHECK (ordinal >= 0),
    at_us             INTEGER NOT NULL CHECK (at_us >= 0),
    dirty_kb          INTEGER,
    writeback_kb      INTEGER,
    sectors_written   INTEGER,
    writes_completed  INTEGER,
    write_ticks_ms    INTEGER,
    in_flight         INTEGER,
    sectors_discarded INTEGER,
    PRIMARY KEY (run_id, iteration, ordinal),
    FOREIGN KEY (run_id, iteration) REFERENCES iterations(run_id, idx) ON DELETE CASCADE,
    CHECK ((sectors_written IS NULL) = (writes_completed IS NULL)),
    CHECK ((sectors_written IS NULL) = (write_ticks_ms IS NULL)),
    CHECK ((sectors_written IS NULL) = (in_flight IS NULL)),
    CHECK (sectors_written IS NOT NULL OR sectors_discarded IS NULL)
) STRICT;
";

/// Version 12: a `--rounds` invocation's schedule, a JSON object `{invocation,
/// plan, slot, phase}`, its invocation also a column so one invocation's
/// runs are selected by index; both NULL for every other run, which is every
/// earlier one.
const V12: &str = "
ALTER TABLE runs ADD COLUMN schedule TEXT
    CHECK (schedule IS NULL OR json_type(schedule) = 'object');
ALTER TABLE runs ADD COLUMN invocation TEXT
    CHECK ((invocation IS NULL) = (schedule IS NULL));
CREATE INDEX runs_invocation ON runs(invocation) WHERE invocation IS NOT NULL;
";

/// Version 13: a bench's `rustflags` recipe as its build resolved it, a JSON
/// object `{additions, placement?}`; NULL for a bench without the key, which
/// is every earlier run.
const V13: &str = "
ALTER TABLE runs ADD COLUMN rustflags TEXT
    CHECK (rustflags IS NULL OR json_type(rustflags) = 'object');
";

/// Version 14: a child's interval on the boot clock, its launch reading and
/// the span to its end observation, the span NULL when the end read failed;
/// both NULL for every earlier child. The reader refuses a span without a
/// launch.
const V14: &str = "
ALTER TABLE children ADD COLUMN boot_launch_us INTEGER
    CHECK (boot_launch_us IS NULL OR boot_launch_us >= 0);
ALTER TABLE children ADD COLUMN boot_interval_us INTEGER
    CHECK (boot_interval_us IS NULL OR boot_interval_us >= 0);
";

/// Version 15: an iteration's managed device reset, a JSON object as the
/// document holds it; NULL when no reset was recorded, which is every
/// earlier iteration.
const V15: &str = "
ALTER TABLE iterations ADD COLUMN reset TEXT
    CHECK (reset IS NULL OR json_type(reset) = 'object');
";

/// Version 16: the source rate for the sidecar's raw CPU tick counters.
const V16: &str = "
ALTER TABLE children ADD COLUMN cpu_tick_hz INTEGER
    CHECK (cpu_tick_hz BETWEEN 1 AND 4294967295);
";

/// The chain. Shipped steps are frozen; append only.
pub(super) const MIGRATIONS: &[&str] = &[
    V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16,
];

crate::policy::declare! {
    SQLITE_POLICIES in "src/bench/store/schema.rs" {
        const BUSY_TIMEOUT: Seconds = 5;
        "Bench SQLite busy wait";
    }
}
const EXISTING_WRITE: OpenFlags = OpenFlags::SQLITE_OPEN_READ_WRITE
    .union(OpenFlags::SQLITE_OPEN_URI)
    .union(OpenFlags::SQLITE_OPEN_NO_MUTEX);

/// The schema version this code writes.
pub(super) fn schema_version() -> i64 {
    i64::try_from(MIGRATIONS.len()).unwrap_or(i64::MAX)
}

/// Open the store at `path`, creating the file (not its directory), and bring
/// it to [`schema_version`]. Refused: a store newer than this code or stamped
/// negative, a file
/// with tables but no version stamp (not this store's), and a filesystem
/// where WAL does not take.
pub(super) fn open(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(path, EXISTING_WRITE | OpenFlags::SQLITE_OPEN_CREATE)?;
    prepare_writable(conn, path)
}

/// Open an existing store for writing, never creating its file: `None` only
/// when opening failed and the file is confirmed missing. A failure after
/// the file opened (a newer stamp, a migration) is that failure, whatever
/// became of the file since.
pub(super) fn open_existing(path: &Path) -> Result<Option<Connection>, StoreError> {
    connect_existing(path, EXISTING_WRITE)?
        .map(|conn| prepare_writable(conn, path))
        .transpose()
}

/// Open without CREATE and distinguish an absent file from an open failure.
fn connect_existing(path: &Path, flags: OpenFlags) -> Result<Option<Connection>, StoreError> {
    match Connection::open_with_flags(path, flags) {
        Ok(conn) => Ok(Some(conn)),
        Err(error) => match std::fs::metadata(path) {
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(other) => Err(StoreError::Failed(format!(
                "{} cannot be read: {other}",
                path.display() // display-contract: standalone store error text
            ))),
            Ok(_) => Err(error.into()),
        },
    }
}

/// Prepare the connection the caller already opened. The caller owns any
/// file-level coordination. Local readers and writers can open the same
/// file concurrently and serialize schema changes through SQLite.
fn prepare_writable(conn: Connection, path: &Path) -> Result<Connection, StoreError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    // Read the stamp and any unstamped schema in one snapshot. Release it
    // before requesting WAL, which SQLite cannot enable in a transaction.
    let snapshot = conn.unchecked_transaction()?;
    check_schema(&snapshot)?;
    snapshot.commit()?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Refused(format!(
            "{} cannot use WAL (journal mode stayed {mode}); the store must be on a local filesystem",
            path.display() // display-contract: standalone store error text
        )));
    }
    migrate(&conn)?;
    Ok(conn)
}

/// Open an existing store for reading, never creating its file: `None` when
/// there is no file at `path`. A store on an older schema is migrated first,
/// through a writable connection that may not create the file, then reopened
/// read-only; a newer or negative stamp and a file with tables but no stamp
/// are refused, as [`open`] refuses them. SQLite may still make the `-wal`
/// and `-shm` files a WAL read needs.
pub(super) fn open_read_only(path: &Path) -> Result<Option<Connection>, StoreError> {
    let read_only = || -> Result<Option<Connection>, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let Some(conn) = connect_existing(path, flags)? else {
            return Ok(None);
        };
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", true)?;
        Ok(Some(conn))
    };
    let Some(conn) = read_only()? else {
        return Ok(None);
    };
    if refuse_newer(&conn)? == schema_version() {
        return Ok(Some(conn));
    }
    drop(conn);
    // A first results command can upgrade local history before any publisher
    // runs. Keep that behavior, with a no-create open so a vanished file is
    // an error here.
    let writable = Connection::open_with_flags(path, EXISTING_WRITE)?;
    drop(prepare_writable(writable, path)?);
    read_only()?
        .ok_or_else(|| {
            StoreError::Failed(format!(
                "{} vanished after migration",
                path.display() // display-contract: standalone store error text
            ))
        })
        .map(Some)
}

fn user_version(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

fn refuse_newer(conn: &Connection) -> Result<i64, StoreError> {
    let current = user_version(conn)?;
    let known = schema_version();
    if current > known {
        return Err(StoreError::Refused(format!(
            "schema version {current} is newer than this brokkr knows ({known}); upgrade brokkr"
        )));
    }
    if current < 0 {
        return Err(StoreError::Refused(format!(
            "schema version {current} is no version of the bench store"
        )));
    }
    Ok(current)
}

/// Check the version and look for foreign schema entries in the same snapshot.
fn check_schema(conn: &Connection) -> Result<i64, StoreError> {
    let current = refuse_newer(conn)?;
    if current == 0 {
        // Keep the shipped LIKE predicate. Escaping its underscore would
        // also reject previously accepted schemas with names like sqliteX.
        let tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if tables > 0 {
            return Err(StoreError::Refused(
                "the file holds tables but no schema version; it is not a bench store".to_owned(),
            ));
        }
    }
    Ok(current)
}

/// Apply the pending steps under one `BEGIN IMMEDIATE`, the stamp re-read
/// inside it so two first writers cannot both plan from a stale one.
fn migrate(conn: &Connection) -> Result<(), StoreError> {
    if refuse_newer(conn)? == schema_version() {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let applied = (|| {
        let current = check_schema(conn)?;
        let start = usize::try_from(current).unwrap_or(usize::MAX);
        for step in MIGRATIONS.iter().skip(start) {
            conn.execute_batch(step)?;
        }
        conn.pragma_update(None, "user_version", schema_version())?;
        Ok(())
    })();
    if let Err(error) = applied {
        // The original error is the one worth reporting.
        conn.execute_batch("ROLLBACK").ok();
        return Err(error);
    }
    if let Err(error) = conn.execute_batch("COMMIT") {
        conn.execute_batch("ROLLBACK").ok();
        return Err(error.into());
    }
    Ok(())
}
