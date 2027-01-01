//! Command history database.
//!
//! Global SQLite database at `$XDG_DATA_HOME/brokkr/history.db` that records
//! timing, exit status and sanitized system context on a best-effort basis.
//! Startup skips early exits and exempts inspection and recovery commands
//! in `run_cli` before recording dispatch results.

use crate::output::table::Align;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{Connection, OptionalExtension};

use crate::error::DevError;
use crate::git::ShortCommit;
use crate::sqlite_store as store;
use brokkr_bench_store::PreviousCommand;
use brokkr_sqlite::search::{Substring, contains_pattern};

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

pub(crate) const SCHEMA_VERSION: i64 = 3;
const SCHEMA: store::Schema = store::Schema {
    name: "command history",
    application_id: i32::from_be_bytes(*b"BRHI"),
    version: SCHEMA_VERSION,
    legacy_version_zero: true,
    legacy: &[(
        "history",
        &["id", "timestamp", "command", "exit_status", "elapsed_ms"],
    )],
};

/// `elapsed_ms` is the whole invocation, lock queue included; `lock_wait_ms`
/// is the part of it spent queued for the global lock, NULL on rows written
/// before it was recorded.
///
/// Other brokkr binaries on this host use the timestamp default. This writer
/// binds the command's completion time.
const CREATE_TABLE: &str = "\
    CREATE TABLE IF NOT EXISTS history (
        id              INTEGER PRIMARY KEY,
        timestamp       TEXT NOT NULL DEFAULT (datetime('now')),
        project         TEXT,
        command         TEXT NOT NULL,
        elapsed_ms      INTEGER,
        exit_status     INTEGER NOT NULL,
        commit_hash     TEXT,
        dirty           INTEGER,
        kernel          TEXT,
        avail_memory_mb INTEGER,
        lock_wait_ms    INTEGER
    )";

const SELECT_COLUMNS: &str = "id, timestamp, project, command, elapsed_ms, exit_status, \
     commit_hash, dirty, kernel, avail_memory_mb, lock_wait_ms";

/// Clamp negative durations, retain NULL for old rows without an elapsed
/// time, and keep the result an integer even if subtraction overflows.
const OWN_TIME_SQL: &str = "CAST(MAX(elapsed_ms - COALESCE(lock_wait_ms, 0), 0) AS INTEGER)";

const CREATE_INDEXES: &str = "\
    CREATE INDEX IF NOT EXISTS idx_history_timestamp ON history(timestamp);
    CREATE INDEX IF NOT EXISTS idx_history_project ON history(project);
    CREATE INDEX IF NOT EXISTS idx_history_exit ON history(exit_status)";

// ---------------------------------------------------------------------------
// Database handle
// ---------------------------------------------------------------------------

pub struct HistoryDb {
    conn: Connection,
}

/// Why the history store could not be opened or written, kept typed so the
/// automatic recorder can tell an environment that simply has no writable
/// history store (a sandbox with a read-only data dir) from a real fault.
#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Other(DevError),
}

impl StoreError {
    /// The store is unreachable from this environment, not broken: the data
    /// dir cannot be created or written, or the file opened read-only. Every
    /// brokkr invocation in such an environment would hit it, so the
    /// recorder stays quiet about it.
    pub fn is_environmental(&self) -> bool {
        use rusqlite::ErrorCode;
        let unwritable_io = |e: &std::io::Error| {
            matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        };
        let unwritable_sqlite = |e: &rusqlite::Error| {
            matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly | ErrorCode::PermissionDenied)
            )
        };
        match self {
            StoreError::Io(e) | StoreError::Other(DevError::Io(e)) => unwritable_io(e),
            StoreError::Sqlite(e) => unwritable_sqlite(e),
            StoreError::Other(DevError::Sqlite(e)) => unwritable_sqlite(e),
            StoreError::Other(DevError::IoContext { source, .. }) => unwritable_io(source),
            StoreError::Other(_) => false,
        }
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

impl From<StoreError> for DevError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Io(e) => DevError::Io(e),
            StoreError::Sqlite(e) => e.into(),
            StoreError::Other(e) => e,
        }
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "{e}"),
            StoreError::Sqlite(e) => write!(f, "{e}"),
            StoreError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl HistoryDb {
    /// Open command history for queries. Older schemas upgrade in memory,
    /// and an absent store is an empty in-memory view.
    pub fn open() -> Result<Self, DevError> {
        Self::open_query_path(&db_path()?)
    }

    fn open_query_path(path: &Path) -> Result<Self, DevError> {
        let conn = match store::read_existing(path)? {
            Some(source) => store::typed_view(source, SCHEMA, apply_schema)?,
            None => {
                let writable = store::Writable::memory()?;
                writable.migrate(SCHEMA, apply_schema)?;
                store::query_only(writable.into_connection())?
            }
        };
        Ok(Self { conn })
    }

    /// Open for recording with a typed failure. An environment with no
    /// data home has nowhere to record history.
    pub fn open_for_recording() -> Result<Option<Self>, StoreError> {
        crate::user_dirs::history_db()
            .as_deref()
            .map(Self::open_recording_path)
            .transpose()
    }

    fn open_recording_path(path: &Path) -> Result<Self, StoreError> {
        let prepare = || -> Result<Self, DevError> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    DevError::io_at("cannot create the history directory", parent, error)
                })?;
            }
            let writable = store::Writable::create(path)?;
            writable.prepare(SCHEMA, "WAL")?;
            writable.migrate(SCHEMA, apply_schema)?;
            Ok(Self {
                conn: writable.into_connection(),
            })
        };
        prepare().map_err(StoreError::Other)
    }

    /// Insert a history row.
    pub fn insert(&self, row: &HistoryRow) -> Result<i64, StoreError> {
        let commit_hash = row.commit_hash.as_ref().map(ShortCommit::as_str);
        self.conn.execute(
            "INSERT INTO history (timestamp, project, command, elapsed_ms, exit_status, \
                commit_hash, dirty, kernel, avail_memory_mb, lock_wait_ms) \
             VALUES (datetime(?1, 'unixepoch'), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                row.ended_unix_s,
                row.project,
                row.command,
                row.elapsed_ms,
                row.exit_status,
                commit_hash,
                row.dirty,
                row.kernel,
                row.avail_memory_mb,
                row.lock_wait_ms,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Pin a snapshot before sampling the run's start clock. A command
    /// written after the start cannot enter the snapshot, even if its end
    /// falls in the same second or the wall clock has moved backward.
    pub(crate) fn at_bench_start(
        console: &crate::output::ConsoleSession,
        clock_ms: impl FnOnce() -> i64,
    ) -> (i64, Option<PreviousCommand>) {
        let snapshot = (|| -> Result<Option<Self>, DevError> {
            let Some(path) = crate::user_dirs::history_db() else {
                return Ok(None);
            };
            let db = Self::open_query_path(&path)?;
            if db.conn.is_autocommit() {
                store::pin(&db.conn)?;
            }
            Ok(Some(db))
        })();
        let started = clock_ms();
        let previous = snapshot.and_then(|db| {
            let Some(db) = db else { return Ok(None) };
            Ok(db
                .conn
                .query_row(
                    "SELECT command, unixepoch(timestamp), elapsed_ms FROM history
                 WHERE timestamp <= datetime(?1, 'unixepoch') AND unixepoch(timestamp) <= ?1
                 ORDER BY timestamp DESC, id DESC LIMIT 1",
                    [started.div_euclid(1_000)],
                    |row| {
                        Ok(PreviousCommand {
                            command: row.get(0)?,
                            ended_unix_s: row.get(1)?,
                            elapsed_ms: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        });
        let previous = match previous {
            Ok(previous) => previous,
            Err(error) => {
                console.warn(&format!(
                    "could not read previous command from history: {error}"
                ));
                None
            }
        };
        (started, previous)
    }

    /// Look up a single entry by row id. Returns `Ok(None)` when the id
    /// doesn't exist.
    pub fn get_by_id(&self, id: i64) -> Result<Option<HistoryEntry>, DevError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SELECT_COLUMNS}, {OWN_TIME_SQL} FROM history WHERE id = ?1"
        ))?;
        let mut rows = stmt.query([id])?;
        match rows.next()? {
            Some(row) => Ok(Some(entry_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Query history rows with optional filters.
    pub fn query(&self, filter: &HistoryFilter) -> Result<Vec<HistoryEntry>, DevError> {
        let mut clauses = Vec::new();
        let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(cmd) = filter.command.as_ref().filter(|cmd| !cmd.is_empty()) {
            // Accept SQLite's LIKE limit: an oversized escaped command filter
            // is an exceptional interactive query and reports the error to its caller.
            params.push(Box::new(contains_pattern(cmd)));
            clauses.push(Substring::AsciiInsensitive(params.len()).argv_or_joined("command"));
        }
        if let Some(ref project) = filter.project {
            params.push(Box::new(project.clone()));
            clauses.push(format!("project = ?{}", params.len()));
        }
        if filter.failed {
            clauses.push("exit_status != 0".to_owned());
        }
        if let Some(status) = filter.status {
            params.push(Box::new(status));
            clauses.push(format!("exit_status = ?{}", params.len()));
        }
        if let Some(ref since) = filter.since {
            params.push(Box::new(since.clone()));
            clauses.push(format!("timestamp >= ?{}", params.len()));
        }
        if let Some(ref until) = filter.until {
            // History stores whole seconds. The midnight after 9999-12-31
            // is outside SQLite's date range.
            let end = if until.len() == 10 {
                format!("{until} 23:59:59")
            } else {
                until.clone()
            };
            params.push(Box::new(end));
            clauses.push(format!("timestamp <= ?{}", params.len()));
        }
        if let Some(slow_ms) = filter.slow_ms {
            params.push(Box::new(slow_ms));
            // The command's own time, as the listing shows it: a run that
            // was only slow to get the lock is not a slow command.
            clauses.push(format!("{OWN_TIME_SQL} >= ?{}", params.len()));
        }

        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };

        // The default query limits rows in SQL. The explicit --all view
        // collects the selected history so the formatter can size columns
        // across the whole result before printing.
        let limit = if filter.all {
            String::new()
        } else {
            format!(" LIMIT {}", filter.limit)
        };

        let sql = format!(
            "SELECT {SELECT_COLUMNS}, {OWN_TIME_SQL} FROM history{where_clause} ORDER BY id DESC{limit}"
        );

        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            params.iter().map(AsRef::as_ref).collect();

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(param_refs.as_slice(), entry_from_row)?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(rows)
    }
}

/// One row selected with [`SELECT_COLUMNS`].
fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    Ok(HistoryEntry {
        id: row.get(0)?,
        timestamp: row.get(1)?,
        project: row.get(2)?,
        command: row.get(3)?,
        elapsed_ms: row.get(4)?,
        exit_status: row.get(5)?,
        commit_hash: row.get(6)?,
        dirty: row.get(7)?,
        kernel: row.get(8)?,
        avail_memory_mb: row.get(9)?,
        lock_wait_ms: row.get(10)?,
        run_ms: row.get(11)?,
    })
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Row data for insertion.
pub struct HistoryRow {
    pub ended_unix_s: i64,
    pub project: Option<String>,
    pub command: String,
    pub elapsed_ms: i64,
    pub exit_status: i32,
    pub commit_hash: Option<ShortCommit>,
    pub dirty: Option<bool>,
    pub kernel: Option<String>,
    pub avail_memory_mb: Option<i64>,
    /// The part of `elapsed_ms` spent queued for the global lock.
    pub lock_wait_ms: i64,
}

/// Row data returned from queries.
#[allow(dead_code)]
pub struct HistoryEntry {
    pub id: i64,
    pub timestamp: String,
    pub project: Option<String>,
    pub command: String,
    pub elapsed_ms: Option<i64>,
    pub exit_status: i32,
    pub commit_hash: Option<String>,
    pub dirty: Option<bool>,
    pub kernel: Option<String>,
    pub avail_memory_mb: Option<i64>,
    /// `None` on rows written before the wait was recorded.
    pub lock_wait_ms: Option<i64>,
    /// The command's own time. Computed by the same expression as `--slow`.
    run_ms: Option<i64>,
}

impl HistoryEntry {
    fn run_ms(&self) -> Option<i64> {
        self.run_ms
    }

    /// The lock queue time, when there was any.
    fn wait_ms(&self) -> Option<i64> {
        self.lock_wait_ms.filter(|ms| *ms > 0)
    }
}

/// Filters for history queries.
#[derive(Default)]
pub struct HistoryFilter {
    pub command: Option<String>,
    pub project: Option<String>,
    pub failed: bool,
    pub since: Option<String>,
    pub until: Option<String>,
    pub status: Option<i32>,
    pub slow_ms: Option<i64>,
    pub limit: usize,
    pub all: bool,
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// Format a single history entry as a labelled detail block for
/// `brokkr history <id>`.
pub fn format_detail(entry: &HistoryEntry) -> String {
    let mut fields: Vec<(&str, String)> = Vec::new();
    fields.push(("id", entry.id.to_string()));
    fields.push(("timestamp", entry.timestamp.clone()));
    if let Some(ref p) = entry.project {
        fields.push(("project", p.clone()));
    }
    fields.push(("command", format_history_command(&entry.command)));
    if let Some(ms) = entry.run_ms() {
        fields.push(("elapsed", format!("{ms} ms")));
    }
    if let Some(ms) = entry.wait_ms() {
        fields.push(("lock wait", format!("{ms} ms")));
    }
    fields.push(("exit_status", entry.exit_status.to_string()));
    if let Some(ref c) = entry.commit_hash {
        // A commit whose status read failed or ran out of budget is not
        // known to be clean.
        let dirty = match entry.dirty {
            Some(true) => " (dirty)",
            Some(false) => "",
            None => " (dirtiness unknown)",
        };
        fields.push(("commit", format!("{c}{dirty}")));
    }
    if let Some(ref k) = entry.kernel {
        fields.push(("kernel", k.clone()));
    }
    if let Some(mb) = entry.avail_memory_mb {
        fields.push(("memory", format!("{mb} MB")));
    }
    let width = fields.iter().map(|(l, _)| l.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (label, value) in &fields {
        out.push_str(&format!("{label:<width$}  {value}\n"));
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Format history entries for display.
pub fn format_history(entries: &[HistoryEntry]) -> String {
    if entries.is_empty() {
        return String::from("no history entries");
    }

    // The id leads each line: it is what `brokkr history <id>` takes, and
    // nothing else in the listing identifies a row.
    let id_width = entries
        .iter()
        .map(|e| e.id.to_string().len())
        .max()
        .unwrap_or(1);
    let mut lines = Vec::with_capacity(entries.len());
    for entry in entries {
        let project = Align::Left.pad(entry.project.as_deref().unwrap_or("-"), 10);
        let elapsed = entry
            .run_ms()
            .map_or_else(|| "-".to_owned(), crate::output::format_duration_ms);
        // The queue time rides after the command's own, only when there was
        // one: it says how busy the lock was, not how long the command took.
        let wait_tag = entry.wait_ms().map_or_else(String::new, |ms| {
            format!("  (+{} lock)", crate::output::format_duration_ms(ms))
        });

        let fail_tag = if entry.exit_status != 0 {
            format!("  [FAIL:{}]", entry.exit_status)
        } else {
            String::new()
        };

        let dirty_tag = match entry.dirty {
            Some(true) => "*",
            Some(false) => "",
            None => "?",
        };
        let commit = entry.commit_hash.as_deref().unwrap_or("");
        let commit_display = if commit.is_empty() {
            String::new()
        } else {
            format!(" {commit}{dirty_tag}")
        };

        lines.push(format!(
            "{id:>id_width$}  {ts}  {project} {elapsed:>7}  {cmd}{commit_display}{fail_tag}{wait_tag}",
            id = entry.id,
            ts = entry.timestamp,
            cmd = format_history_command(&entry.command),
        ));
    }

    lines.join("\n")
}

/// Render the structured argv used by new history rows. Older rows retain
/// their original joined text and pass through unchanged.
fn format_history_command(command: &str) -> String {
    serde_json::from_str::<Vec<String>>(command).map_or_else(
        |_| command.to_owned(),
        |argv| {
            argv.iter()
                .map(|arg| format!("{arg:?}"))
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// Return argv safe for history storage. Credentials use the shared argv
/// policy; the history-only project directory option is also hidden because
/// it contains a local filesystem path.
pub(crate) fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut redacted = redact_secret_argv(argv);
    let mut index = 0;
    while index < redacted.len() {
        if redacted[index] == "--project-dir" {
            if let Some(value) = redacted.get_mut(index + 1) {
                *value = "<redacted>".to_owned();
            }
            index += 2;
        } else {
            if redacted[index].starts_with("--project-dir=") {
                redacted[index] = "--project-dir=<redacted>".to_owned();
            }
            index += 1;
        }
    }
    redacted
}

/// Return argv with credentials removed and nothing else: the shared rule for
/// results rows, whose argv is the identity `results --compare` pairs by and
/// `--grep` selects on, and history rows. Environment values are redacted
/// only when their variable name is credential-like; project-directory values
/// survive. A positional such as a workload named `session_bench` cannot
/// swallow the flag after it.
pub(crate) fn redact_secret_argv(argv: &[String]) -> Vec<String> {
    let mut redacted = Vec::with_capacity(argv.len());
    let mut next_secret = false;
    let mut next_env = false;
    let mut next_header = false;
    for arg in argv {
        if std::mem::take(&mut next_secret) {
            redacted.push("<redacted>".to_owned());
            continue;
        }
        if std::mem::take(&mut next_env) {
            redacted.push(redact_assignment(arg));
            continue;
        }
        if std::mem::take(&mut next_header) {
            redacted.push(redact_header(arg));
            continue;
        }
        if arg == "--env" {
            redacted.push(arg.clone());
            next_env = true;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--env=") {
            redacted.push(format!("--env={}", redact_assignment(value)));
            continue;
        }
        if matches!(arg.as_str(), "-H" | "--header") {
            redacted.push(arg.clone());
            next_header = true;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--header=") {
            redacted.push(format!("--header={}", redact_header(value)));
            continue;
        }
        if let Some(value) = arg.strip_prefix("-H=") {
            redacted.push(format!("-H={}", redact_header(value)));
            continue;
        }
        if let Some(header) = arg.strip_prefix("-H").filter(|value| value.contains(':')) {
            redacted.push(format!("-H{}", redact_header(header)));
            continue;
        }
        if let Some((name, _)) = arg.split_once('=')
            && !name.contains("://")
            && sensitive_name(name)
        {
            redacted.push(format!("{name}=<redacted>"));
            continue;
        }
        if arg.starts_with('-')
            && arg.len() > 1
            && !arg.contains('=')
            && !arg.contains("://")
            && sensitive_name(arg)
        {
            redacted.push(arg.clone());
            next_secret = true;
            continue;
        }
        redacted.push(if is_header_line(arg) {
            redact_header(arg)
        } else {
            redact_url_credentials(arg)
        });
    }
    redacted
}

/// Whether a bare argument is an HTTP header line, `Name: value`. The space
/// is what tells it from a test path such as `auth::login` or an image such
/// as `session:latest`, which name no credential.
fn is_header_line(arg: &str) -> bool {
    arg.split_once(':').is_some_and(|(name, value)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && value.starts_with([' ', '\t'])
    })
}

/// Render diagnostic words only after consuming flag values as whole arguments.
pub(crate) fn diagnostic_argv(argv: &[String]) -> String {
    render_argv(argv, crate::startup::var("HOME").as_deref())
}

/// [`diagnostic_argv`] with the program's directory left out: the spelling
/// launch labels and the process rows matched against them share. Shortened
/// before quoting, while a space in the path still belongs to its word.
pub(crate) fn launch_argv(mut argv: Vec<String>) -> String {
    if let Some(program) = argv.first_mut()
        && let Some((_, name)) = program.rsplit_once('/')
    {
        *program = name.to_owned();
    }
    diagnostic_argv(&argv)
}

/// [`diagnostic_argv`] over the NUL-terminated words of a `/proc` command
/// line, with invalid UTF-8 replaced.
pub(crate) fn diagnostic_cmdline(raw: &[u8]) -> String {
    diagnostic_argv(&cmdline_words(raw))
}

/// Keep argument boundaries until the caller has selected the program name.
pub(crate) fn cmdline_words(raw: &[u8]) -> Vec<String> {
    raw.strip_suffix(&[0])
        .unwrap_or(raw)
        .split(|byte| *byte == 0)
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect()
}

fn render_argv(argv: &[String], home: Option<&str>) -> String {
    redact_secret_argv(argv)
        .iter()
        .map(|word| {
            let text = redact_text(word, home);
            if text.is_empty()
                || text.contains(['"', '\\', '\''])
                || text.contains(char::is_whitespace)
                || text.contains(char::is_control)
            {
                format!("{text:?}")
            } else {
                text
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn redact_assignment(value: &str) -> String {
    match value.split_once('=') {
        Some((name, _)) if sensitive_name(name) => format!("{name}=<redacted>"),
        Some((name, value)) => format!("{name}={}", redact_env_value(name, value)),
        None => redact_url_credentials(value),
    }
}

fn redact_header(value: &str) -> String {
    match value.split_once(':') {
        Some((name, _)) if sensitive_name(name) => format!("{name}: <redacted>"),
        _ => redact_url_credentials(value),
    }
}

/// Match credential name components, not arbitrary substrings such as `auth`
/// inside `author`, `oauth`, or `authority`.
fn sensitive_name(name: &str) -> bool {
    let mut normalized = String::with_capacity(name.len());
    let chars: Vec<char> = name.trim().trim_start_matches('-').chars().collect();
    let mut uppercase_run: usize = 0;
    for (index, ch) in chars.iter().copied().enumerate() {
        let preceding = uppercase_run;
        uppercase_run = if ch.is_ascii_uppercase() {
            preceding + 1
        } else {
            0
        };
        if !ch.is_ascii_alphanumeric() {
            if !normalized.is_empty() && !normalized.ends_with('_') {
                normalized.push('_');
            }
            continue;
        }
        if ch.is_ascii_uppercase() && !normalized.is_empty() {
            let previous = chars[index - 1];
            let next_is_lower = chars.get(index + 1).is_some_and(char::is_ascii_lowercase);
            if previous.is_ascii_lowercase()
                || previous.is_ascii_digit()
                || (previous.is_ascii_uppercase() && next_is_lower && preceding > 1)
            {
                normalized.push('_');
            }
        }
        normalized.push(ch.to_ascii_lowercase());
    }
    let words: Vec<&str> = normalized
        .split('_')
        .filter(|word| !word.is_empty())
        .collect();
    [
        "password",
        "passwords",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "credential",
        "credentials",
        "authorization",
        "cookie",
        "cookies",
        "session",
        "dsn",
        "auth",
    ]
    .iter()
    .any(|part| words.contains(part))
        || words.windows(2).any(|pair| {
            matches!(pair, ["private", "key"])
                || matches!(pair, ["api", "key"])
                || matches!(pair, ["access", "key"])
                || matches!(pair, ["database", "url"])
        })
}

/// Redact likely credentials and the current user's home path from captured
/// text before it is printed or copied into the run log. This is a rendering
/// policy only: callers match against the original captured bytes.
///
/// The patterns are deliberately narrow, because this text is usually a
/// diagnostic the reader has to act on: compiler output is full of
/// `name: Type`, `crate::auth::login` and `src/session.rs:12:5`, none of which
/// may be touched. Only a value is ever replaced, never the rest of a line:
/// URL userinfo and credential query parameters, a long token after
/// `Bearer`/`Basic`, an `Authorization`/`Cookie` header line, the value of a
/// credential-named flag, and a credential-named field's value when assigned
/// with `=` or given as a quoted string after `:`.
pub(crate) fn redact_secret_text(text: &str) -> String {
    redact_text(text, crate::startup::var("HOME").as_deref())
}

fn redact_text(text: &str, home: Option<&str>) -> String {
    static URL_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?i)[a-z][a-z0-9+.-]*://[^\s"'<>]+"#).ok());
    static BEARER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?P<kind>bearer|basic)(?P<space>\s+)[A-Za-z0-9._~+/=-]{16,}").ok()
    });
    static FIELD_VALUE_RE: LazyLock<Option<(Regex, Regex)>> = LazyLock::new(|| {
        let key =
            Regex::new(r#"(?i)(?P<key>[a-z0-9][a-z0-9_.-]*)["']?\s*(?P<sep>[=:])\s*"#).ok()?;
        let value =
            Regex::new(r#"^(?:(?P<quoted>"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')|[^\s,;]+)"#).ok()?;
        Some((key, value))
    });
    static HEADER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?P<prefix>\s*)(?P<key>proxy-authorization|authorization|set-cookie|cookie)(?P<sep>\s*:\s*)\S[^\r\n]*",
        )
        .ok()
    });

    // These are fixed, maintainer-authored patterns. Keep compilation failure
    // fail-closed to avoid printing credentials; the captured-text unit test
    // exercises every pattern and checks that normal output is not withheld.
    let Some(url_re) = URL_RE.as_ref() else {
        return "[captured output withheld: output redaction unavailable]".to_owned();
    };
    let Some(bearer_re) = BEARER_RE.as_ref() else {
        return "[captured output withheld: output redaction unavailable]".to_owned();
    };
    let Some(field_value_re) = FIELD_VALUE_RE.as_ref() else {
        return "[captured output withheld: output redaction unavailable]".to_owned();
    };
    let Some(header_re) = HEADER_RE.as_ref() else {
        return "[captured output withheld: output redaction unavailable]".to_owned();
    };

    let mut rendered = text.to_owned();
    // Only an absolute UTF-8 home is replaced: this is a text substitution,
    // and a relative spelling such as `h` would rewrite unrelated text.
    if let Some(home) = home.filter(|path| Path::new(path).is_absolute()) {
        rendered = rendered.replace(home, "~");
    }

    rendered
        .split_inclusive('\n')
        .map(|line| {
            let urls_redacted = url_re
                .replace_all(line, |captures: &regex::Captures<'_>| {
                    redact_url_word(&captures[0])
                })
                .into_owned();
            let bearer_redacted = bearer_re
                .replace_all(&urls_redacted, |captures: &regex::Captures<'_>| {
                    format!("{}{}<redacted>", &captures["kind"], &captures["space"])
                })
                .into_owned();
            let headers_redacted = header_re
                .replace_all(&bearer_redacted, |captures: &regex::Captures<'_>| {
                    format!(
                        "{}{}{}<redacted>",
                        &captures["prefix"], &captures["key"], &captures["sep"]
                    )
                })
                .into_owned();
            let flags_redacted = redact_secret_flags(&headers_redacted);
            redact_secret_fields(&flags_redacted, field_value_re)
        })
        .collect()
}

fn redact_secret_flags(line: &str) -> String {
    let spans = shell_token_spans(line);
    let mut rendered = String::with_capacity(line.len());
    let mut copied_until = 0;
    let mut index = 0;
    while index + 1 < spans.len() {
        let (flag_start, flag_end) = spans[index];
        let flag = &line[flag_start..flag_end];
        let flag_name = flag
            .trim_matches(|ch: char| matches!(ch, '[' | ']' | '(' | ')' | '\'' | '"' | ',' | ':'));
        if flag_name.starts_with('-') && !flag_name.contains('=') && sensitive_name(flag_name) {
            let (value_start, value_end) = spans[index + 1];
            rendered.push_str(&line[copied_until..value_start]);
            let value = &line[value_start..value_end];
            if let Some(quote) = value.chars().next().filter(|ch| *ch == '"' || *ch == '\'') {
                rendered.push(quote);
                rendered.push_str("<redacted>");
                rendered.push(quote);
            } else {
                rendered.push_str("<redacted>");
            }
            copied_until = value_end;
            index += 2;
        } else {
            index += 1;
        }
    }

    if copied_until == 0 {
        line.to_owned()
    } else {
        rendered.push_str(&line[copied_until..]);
        rendered
    }
}

fn shell_token_spans(line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut token_start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if token_start.is_none() {
            if ch.is_whitespace() {
                continue;
            }
            token_start = Some(index);
        }

        if let Some(active_quote) = quote {
            if active_quote == '\'' {
                if ch == active_quote {
                    quote = None;
                }
                continue;
            }
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == active_quote {
                quote = None;
            }
            continue;
        }

        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace()
            && let Some(start) = token_start.take()
        {
            spans.push((start, index));
        }
    }
    if let Some(start) = token_start {
        spans.push((start, line.len()));
    }
    spans
}

fn redact_secret_fields(line: &str, patterns: &(Regex, Regex)) -> String {
    let mut rendered = String::with_capacity(line.len());
    let mut copied_until = 0;
    let (field_re, value_re) = patterns;
    let mut cursor = 0;
    while let Some(captures) = field_re.captures_at(line, cursor) {
        let Some(prefix) = captures.get(0) else {
            break;
        };
        cursor = prefix.end();
        let Some(key) = captures.name("key") else {
            continue;
        };
        if !sensitive_name(key.as_str()) {
            continue;
        }
        let Some(found) = value_re.captures(&line[cursor..]) else {
            continue;
        };
        if &captures["sep"] == ":" && found.name("quoted").is_none() {
            continue;
        }
        let Some(value) = found.get(0) else {
            continue;
        };
        rendered.push_str(&line[copied_until..cursor]);
        let value_text = value.as_str();
        if let Some(quote) = value_text.chars().next().filter(|ch| {
            (*ch == '"' || *ch == '\'') && value_text.len() > 1 && value_text.ends_with(*ch)
        }) {
            rendered.push(quote);
            rendered.push_str("<redacted>");
            rendered.push(quote);
        } else {
            rendered.push_str("<redacted>");
        }
        cursor += value.end();
        // A nested unquoted assignment can end at its enclosing field's quote.
        if let Some(quote) = line[..key.start()].chars().next_back()
            && matches!(quote, '"' | '\'')
            && value_text.ends_with(quote)
            && found.name("quoted").is_none()
        {
            cursor -= 1;
        }
        copied_until = cursor;
    }

    if copied_until == 0 {
        line.to_owned()
    } else {
        rendered.push_str(&line[copied_until..]);
        rendered
    }
}

/// Scrub one captured environment value before it reaches a durable run row.
/// The variable name remains useful for interpreting the row; recognized
/// credential names retain only that name and a redaction marker.
pub(crate) fn redact_env_value(name: &str, value: &str) -> String {
    if sensitive_name(name) {
        "<redacted>".to_owned()
    } else {
        redact_url_credentials(value)
    }
}

fn redact_url_credentials(value: &str) -> String {
    value
        .split_inclusive(char::is_whitespace)
        .map(|piece| {
            // A redacted final parameter must not take the separator with it.
            let word = piece.trim_end();
            format!("{}{}", redact_url_word(word), &piece[word.len()..])
        })
        .collect()
}

/// Where a later URL of a list written without spaces (`URL,URL`) begins. A
/// `?` or `#` before it makes the rest one of the first URL's parameters.
fn next_listed_url(value: &str) -> Option<usize> {
    value.match_indices("://").find_map(|(at, _)| {
        let start = value[..at]
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .len();
        let before = &value[..start];
        (before.ends_with([',', ';', '|']) && !before.contains(['?', '#'])).then_some(start)
    })
}

fn redact_url_word(value: &str) -> String {
    if let Some(start) = next_listed_url(value) {
        let (first, others) = value.split_at(start);
        return format!("{}{}", redact_url_word(first), redact_url_word(others));
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return value.to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let authority = authority.rfind('@').map_or_else(
        || authority.to_owned(),
        |at| format!("<redacted>@{}", &authority[at + 1..]),
    );
    let tail = redact_url_parameters(&rest[authority_end..]);
    format!("{scheme}://{authority}{tail}")
}

fn redact_url_parameters(tail: &str) -> String {
    let mut rendered = String::with_capacity(tail.len());
    let mut remaining = tail;
    while let Some(delimiter) = remaining.find(['?', '#']) {
        rendered.push_str(&remaining[..=delimiter]);
        remaining = &remaining[delimiter + 1..];
        let end = remaining.find(['?', '#']).unwrap_or(remaining.len());
        rendered.push_str(
            &remaining[..end]
                .split('&')
                .map(|field| match field.split_once('=') {
                    Some((name, _)) if sensitive_name(name) => format!("{name}=<redacted>"),
                    // A parameter can hold a URL of its own.
                    _ => redact_url_word(field),
                })
                .collect::<Vec<_>>()
                .join("&"),
        );
        remaining = &remaining[end..];
    }
    rendered.push_str(remaining);
    rendered
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// Return the path to the history database.
///
/// Uses `$XDG_DATA_HOME/brokkr/history.db`, falling back to
/// `$HOME/.local/share/brokkr/history.db` (an empty or relative
/// `XDG_DATA_HOME` counts as unset - see `user_dirs`).
fn db_path() -> Result<PathBuf, DevError> {
    crate::user_dirs::history_db().ok_or_else(|| {
        DevError::Config(
            "cannot determine data directory: neither XDG_DATA_HOME nor HOME is set".into(),
        )
    })
}

// ---------------------------------------------------------------------------
// Migrations
// ---------------------------------------------------------------------------

/// Apply the command history schema and historical redactions.
fn apply_schema(conn: &Connection, current: i64) -> Result<(), DevError> {
    let has_history = crate::sqlite_store::table_exists(conn, "history")?;
    if current < 2 && has_history {
        // Version 1 stored absolute working directories and machine
        // hostnames. Rebuild the table so those values leave the store.
        conn.execute_batch("ALTER TABLE history RENAME TO history_v1;")?;
    }
    conn.execute_batch(CREATE_TABLE)?;
    if current < 2 && has_history {
        conn.execute_batch(
            "INSERT INTO history \
             (id, timestamp, project, command, elapsed_ms, exit_status, \
              commit_hash, dirty, kernel, avail_memory_mb) \
             SELECT id, timestamp, project, command, elapsed_ms, exit_status, \
                    commit_hash, dirty, kernel, avail_memory_mb \
             FROM history_v1; \
             DROP TABLE history_v1;",
        )?;
        redact_project_dir_commands(conn)?;
    }
    // Version 3 adds the lock queue time. A version 1 store was just
    // rebuilt with it; a version 2 one gains it, NULL on every old row.
    if current == 2 && has_history {
        conn.execute_batch("ALTER TABLE history ADD COLUMN lock_wait_ms INTEGER;")?;
    }
    conn.execute_batch(CREATE_INDEXES)?;
    Ok(())
}

fn redact_project_dir_commands(conn: &Connection) -> Result<(), DevError> {
    let commands = {
        let mut statement =
            conn.prepare("SELECT id, command FROM history WHERE command LIKE '%--project-dir%'")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };

    for (id, command) in commands {
        let command = match serde_json::from_str::<Vec<String>>(&command) {
            Ok(argv) => serde_json::to_string(&redact_argv(&argv)).map_err(|error| {
                DevError::Database(format!("cannot redact stored history argv: {error}"))
            })?,
            Err(_) => "history --project-dir=<redacted>".to_owned(),
        };
        conn.execute(
            "UPDATE history SET command = ?1 WHERE id = ?2",
            rusqlite::params![command, id],
        )?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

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

    #[test]
    fn stored_urls_scrub_each_authority_and_query() {
        let plain = "https://host/path?mode=fast";
        let url = "https://example-user:sample@host/path?token=value";
        let argv = vec![
            url.to_owned(),
            plain.to_owned(),
            format!("--env=ENDPOINT={url}"),
        ];
        let safe = "https://<redacted>@host/path?token=<redacted>";
        let env = format!("--env=ENDPOINT={safe}");
        let expected = serde_json::to_string(&[safe, plain, env.as_str()]).unwrap();
        for words in [redact_argv(&argv), redact_secret_argv(&argv)] {
            assert_eq!(serde_json::to_string(&words).unwrap(), expected);
        }
        assert_eq!(
            redact_env_value("ENDPOINTS", &format!("{url} https://demo:other@two/path")),
            format!("{safe} https://<redacted>@two/path")
        );
        assert_eq!(
            redact_env_value(
                "ENDPOINTS",
                "https://a:b@one,https://c:d@two/x?next=http://e:f@three"
            ),
            "https://<redacted>@one,https://<redacted>@two/x?next=http://<redacted>@three"
        );
    }

    #[test]
    fn ordinary_fields_allow_nested_assignments() {
        assert_eq!(
            redact_text(
                r#"env="API_TOKEN=sample" --env=API_TOKEN=demo password=test note="two words""#,
                None
            ),
            r#"env="API_TOKEN=<redacted>" --env=API_TOKEN=<redacted> password=<redacted> note="two words""#
        );
    }

    #[test]
    fn acronym_boundaries_survive_long_runs() {
        let run = "X".repeat(100_000);
        assert!(!sensitive_name(&run));
        assert!(sensitive_name(&format!("{run}Token")));
        assert!(!sensitive_name("XToken"));
        assert!(sensitive_name("id2Token"));
    }

    #[test]
    fn diagnostic_words_keep_boundaries_and_hide_whole_values() {
        let words = [
            "tool",
            "--token",
            "first second",
            "",
            "Authorization: fake data",
            "--password",
            "fake\ncontinued",
            "two words",
            "line\nbreak",
            "env=API_TOKEN=demo",
        ]
        .map(String::from);
        assert_eq!(
            render_argv(&words, None),
            r#"tool --token <redacted> "" "Authorization: <redacted>" --password <redacted> "two words" "line\nbreak" env=API_TOKEN=<redacted>"#
        );
    }

    /// A credential word before a colon is a header only when it reads as
    /// one. Header flags take any spelling of the name.
    #[test]
    fn header_arguments_are_hidden_and_test_paths_are_not() {
        let argv = [
            "auth::login",
            "session:latest",
            "Authorization: demo",
            "-H",
            "X_Auth_Token: demo",
        ]
        .map(String::from);
        assert_eq!(
            redact_secret_argv(&argv),
            [
                "auth::login",
                "session:latest",
                "Authorization: <redacted>",
                "-H",
                "X_Auth_Token: <redacted>",
            ]
        );
    }

    #[test]
    fn captured_text_redaction_hides_values_and_spares_locations() {
        let out = redact_secret_text("api_token=hunter2hunter2 failed at src/session.rs:12:5\n");
        assert!(!out.contains("hunter2hunter2"), "{out}");
        assert!(out.contains("api_token=<redacted>"), "{out}");
        assert!(out.contains("src/session.rs:12:5"), "{out}");
        assert!(!out.contains("output redaction unavailable"), "{out}");
    }

    #[test]
    fn an_unwritable_store_is_environmental_and_a_fault_is_not() {
        let io = |k| StoreError::Io(std::io::Error::from(k));
        assert!(io(std::io::ErrorKind::PermissionDenied).is_environmental());
        assert!(io(std::io::ErrorKind::ReadOnlyFilesystem).is_environmental());
        assert!(!io(std::io::ErrorKind::NotFound).is_environmental());
        let sqlite = |code| {
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        assert!(sqlite(rusqlite::ffi::SQLITE_READONLY).is_environmental());
        assert!(sqlite(rusqlite::ffi::SQLITE_CANTOPEN).is_environmental());
        assert!(!sqlite(rusqlite::ffi::SQLITE_CORRUPT).is_environmental());
        let through_shared_store = |code, message: &str| {
            StoreError::Other(
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(code),
                    Some(message.to_owned()),
                )
                .into(),
            )
        };
        assert!(
            through_shared_store(rusqlite::ffi::SQLITE_READONLY, "custom error text")
                .is_environmental()
        );
        assert!(
            !through_shared_store(rusqlite::ffi::SQLITE_CORRUPT, "permission denied")
                .is_environmental()
        );
    }

    #[test]
    fn current_wal_requires_write_access_for_both_disk_constructors() {
        use std::os::unix::fs::PermissionsExt;

        let path = crate::test_scratch::SCRATCH.path("history", "readonly_wal");
        drop(HistoryDb::open_recording_path(&path).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        HistoryDb::open_query_path(&path).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            // A privileged account can still write mode 0444.
            return;
        }
        for result in [
            store::Writable::create(&path).map(Some),
            store::Writable::existing(&path),
        ] {
            let Err(brokkr_sqlite::Error::Sqlite(error)) = result else {
                panic!("expected a typed read-only failure");
            };
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ReadOnly)
            );
        }
        let Err(error) = HistoryDb::open_recording_path(&path) else {
            panic!("recording opened a read-only store");
        };
        assert!(error.is_environmental());
    }

    #[test]
    fn history_fifo_without_writer_is_rejected() {
        const CHILD: &str = "BROKKR_HISTORY_FIFO_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let path = crate::test_scratch::SCRATCH.path("history", "fifo");
            let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: name is a live, nul-terminated scratch pathname.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            // SAFETY: this isolated process runs only this test.
            unsafe { libc::alarm(10) };
            assert!(matches!(
                store::read_existing(&path),
                Err(brokkr_sqlite::Error::Invalid(_))
            ));
            assert!(matches!(
                store::Writable::existing(&path),
                Err(brokkr_sqlite::Error::Invalid(_))
            ));
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "history::tests::history_fifo_without_writer_is_rejected",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[test]
    fn migration_initialises_once_and_is_idempotent() {
        let writable = store::Writable::memory().unwrap();
        writable.migrate(SCHEMA, apply_schema).unwrap();
        assert!(store::table_exists(writable.connection(), "history").unwrap());
        writable.migrate(SCHEMA, apply_schema).unwrap();
        let v: i64 = writable
            .connection()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    /// Open an in-memory history DB for testing.
    fn test_db() -> HistoryDb {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.execute_batch(CREATE_TABLE).unwrap();
        conn.execute_batch(CREATE_INDEXES).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        HistoryDb { conn }
    }

    fn make_row(command: &str, exit_status: i32) -> HistoryRow {
        HistoryRow {
            ended_unix_s: 0,
            project: Some("pbfhogg".into()),
            command: command.into(),
            elapsed_ms: 1234,
            exit_status,
            commit_hash: Some("abc123".parse().unwrap()),
            dirty: Some(false),
            kernel: Some("6.18.0".into()),
            avail_memory_mb: Some(16000),
            lock_wait_ms: 0,
        }
    }

    #[test]
    fn listing_shows_own_time_and_tags_the_lock_wait() {
        let db = test_db();
        let mut row = make_row("fstrim", 0);
        row.elapsed_ms = 132_000;
        row.lock_wait_ms = 128_000;
        db.insert(&row).unwrap();
        db.insert(&make_row("check", 0)).unwrap();

        let entries = db
            .query(&HistoryFilter {
                limit: 25,
                ..Default::default()
            })
            .unwrap();
        let output = format_history(&entries);
        let lines: Vec<&str> = output.lines().collect();
        assert!(lines[1].contains("4.0s"), "own time: {output}");
        assert!(lines[1].ends_with("(+2m08s lock)"), "wait tag: {output}");
        assert!(!lines[0].contains("lock)"), "no wait, no tag: {output}");

        let detail = format_detail(&entries[1]);
        assert!(detail.contains("4000 ms"), "{detail}");
        assert!(
            detail
                .lines()
                .any(|l| l.starts_with("lock wait") && l.ends_with(" 128000 ms")),
            "{detail}"
        );
    }

    #[test]
    fn slow_filter_reads_own_time() {
        let db = test_db();
        let mut row = make_row("queued", 0);
        row.elapsed_ms = 120_000;
        row.lock_wait_ms = 119_000;
        db.insert(&row).unwrap();
        let mut row = make_row("slow", 0);
        row.elapsed_ms = 90_000;
        db.insert(&row).unwrap();

        let got: Vec<String> = db
            .query(&HistoryFilter {
                slow_ms: Some(60_000),
                limit: 25,
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .map(|e| e.command)
            .collect();
        assert_eq!(got, vec!["slow"]);
    }

    #[test]
    fn version_1_queries_still_redact_legacy_project_dirs() {
        let path = crate::test_scratch::SCRATCH.path("history", "v1_query");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE history (
                 id INTEGER PRIMARY KEY, timestamp TEXT NOT NULL, project TEXT,
                 cwd TEXT NOT NULL, command TEXT NOT NULL, elapsed_ms INTEGER,
                 exit_status INTEGER NOT NULL, hostname TEXT NOT NULL,
                 commit_hash TEXT, dirty INTEGER, kernel TEXT, avail_memory_mb INTEGER
             );
             INSERT INTO history (id, timestamp, cwd, command, exit_status, hostname)
                 VALUES (1, '2026-01-01', '/private/work',
                         'check --project-dir /private/work', 0, 'oldhost');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();

        let db = HistoryDb::open_query_path(&path).unwrap();
        let entry = db.get_by_id(1).unwrap().unwrap();
        assert_eq!(entry.command, "history --project-dir=<redacted>");
        assert_eq!(entry.lock_wait_ms, None);
        drop(db);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn version_2_queries_upgrade_a_copy_and_writes_upgrade_the_source() {
        let path = crate::test_scratch::SCRATCH.path("history", "v2_query");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE history (
                id INTEGER PRIMARY KEY,
                timestamp TEXT NOT NULL DEFAULT (datetime('now')),
                project TEXT, command TEXT NOT NULL, elapsed_ms INTEGER,
                exit_status INTEGER NOT NULL, commit_hash TEXT, dirty INTEGER,
                kernel TEXT, avail_memory_mb INTEGER);
             INSERT INTO history (command, elapsed_ms, exit_status)
                VALUES ('check', 5000, 0);
             PRAGMA user_version = 2;",
        )
        .unwrap();
        drop(conn);

        let db = HistoryDb::open_query_path(&path).unwrap();
        let entry = db.get_by_id(1).unwrap().unwrap();
        assert_eq!(entry.lock_wait_ms, None);
        assert_eq!(entry.run_ms(), Some(5000));
        assert!(db.insert(&make_row("read-only", 0)).is_err());

        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        assert!(!crate::sqlite_store::column_exists(&conn, "history", "lock_wait_ms").unwrap());
        drop(conn);
        let db = HistoryDb::open_recording_path(&path).unwrap();
        db.insert(&make_row("new", 0)).unwrap();
        assert_eq!(db.get_by_id(2).unwrap().unwrap().lock_wait_ms, Some(0));
    }

    #[test]
    fn insert_and_query_basic() {
        let db = test_db();
        db.insert(&make_row("bench self --runs 3", 0)).unwrap();
        db.insert(&make_row("check", 1)).unwrap();

        let filter = HistoryFilter {
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 2);
        // Most recent first.
        assert_eq!(entries[0].command, "check");
        assert_eq!(entries[1].command, "bench self --runs 3");
    }

    #[test]
    fn filter_by_command() {
        let db = test_db();
        db.insert(&make_row("bench self", 0)).unwrap();
        db.insert(&make_row("check", 0)).unwrap();
        db.insert(&make_row("bench read", 0)).unwrap();

        let filter = HistoryFilter {
            command: Some("bench".into()),
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn filter_by_project() {
        let db = test_db();
        db.insert(&make_row("check", 0)).unwrap();

        let mut row = make_row("check", 0);
        row.project = Some("elivagar".into());
        db.insert(&row).unwrap();

        let filter = HistoryFilter {
            project: Some("elivagar".into()),
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].project.as_deref(), Some("elivagar"));
    }

    #[test]
    fn filter_failed_only() {
        let db = test_db();
        db.insert(&make_row("check", 0)).unwrap();
        db.insert(&make_row("bench self", 1)).unwrap();

        let filter = HistoryFilter {
            failed: true,
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "bench self");
    }

    #[test]
    fn limit_respected() {
        let db = test_db();
        for i in 0..10 {
            db.insert(&make_row(&format!("cmd{i}"), 0)).unwrap();
        }

        let filter = HistoryFilter {
            limit: 3,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn all_ignores_limit() {
        let db = test_db();
        for i in 0..10 {
            db.insert(&make_row(&format!("cmd{i}"), 0)).unwrap();
        }

        let filter = HistoryFilter {
            limit: 3,
            all: true,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 10);
    }

    fn insert_at(db: &HistoryDb, command: &str, timestamp: &str) {
        db.insert(&make_row(command, 0)).unwrap();
        db.conn
            .execute(
                "UPDATE history SET timestamp = ?1 WHERE id = last_insert_rowid()",
                [timestamp],
            )
            .unwrap();
    }

    #[test]
    fn until_date_includes_that_whole_day() {
        let db = test_db();
        insert_at(&db, "before", "2026-03-04 12:00:00");
        insert_at(&db, "on", "2026-03-05 23:59:59");
        insert_at(&db, "after", "2026-03-06 00:00:00");

        let filter = HistoryFilter {
            until: Some("2026-03-05".into()),
            limit: 25,
            ..Default::default()
        };
        let mut got: Vec<String> = db
            .query(&filter)
            .unwrap()
            .into_iter()
            .map(|e| e.command)
            .collect();
        got.sort();
        assert_eq!(got, vec!["before", "on"]);

        let filter = HistoryFilter {
            until: Some("2026-03-05 12:00:00".into()),
            limit: 25,
            ..Default::default()
        };
        let got: Vec<String> = db
            .query(&filter)
            .unwrap()
            .into_iter()
            .map(|e| e.command)
            .collect();
        assert_eq!(got, vec!["before"]);

        insert_at(&db, "last", "9999-12-31 23:59:59");
        let filter = HistoryFilter {
            until: Some("9999-12-31".into()),
            limit: 25,
            ..Default::default()
        };
        let rows = db.query(&filter).unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().any(|row| row.command == "last"));
    }

    #[test]
    fn format_history_shows_id() {
        let db = test_db();
        db.insert(&make_row("check", 0)).unwrap();
        let entries = db
            .query(&HistoryFilter {
                limit: 25,
                ..Default::default()
            })
            .unwrap();
        let output = format_history(&entries);
        assert!(
            output.trim_start().starts_with(&entries[0].id.to_string()),
            "id must lead the line: {output}"
        );
    }

    #[test]
    fn format_history_empty() {
        assert_eq!(format_history(&[]), "no history entries");
    }

    #[test]
    fn format_history_shows_fail_tag() {
        let db = test_db();
        db.insert(&make_row("check", 1)).unwrap();

        let filter = HistoryFilter {
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        let output = format_history(&entries);
        assert!(output.contains("[FAIL:1]"));
    }

    #[test]
    fn format_elapsed_units() {
        let db = test_db();

        let mut row = make_row("fast", 0);
        row.elapsed_ms = 50;
        db.insert(&row).unwrap();

        let mut row = make_row("medium", 0);
        row.elapsed_ms = 5_500;
        db.insert(&row).unwrap();

        let mut row = make_row("slow", 0);
        row.elapsed_ms = 120_000;
        db.insert(&row).unwrap();

        let filter = HistoryFilter {
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        let output = format_history(&entries);
        assert!(
            output.contains("2m00s"),
            "120s should show as minutes: {output}"
        );
        assert!(
            output.contains("5.5s"),
            "5500ms should show as seconds: {output}"
        );
        assert!(output.contains("50ms"), "50ms should show as ms: {output}");
    }

    #[test]
    fn no_project_row() {
        let db = test_db();
        let mut row = make_row("lock", 0);
        row.project = None;
        row.commit_hash = None;
        row.dirty = None;
        db.insert(&row).unwrap();

        let filter = HistoryFilter {
            limit: 25,
            ..Default::default()
        };
        let entries = db.query(&filter).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].project.is_none());
        let output = format_history(&entries);
        assert!(output.contains("-"), "no project should show as '-'");
    }

    #[test]
    fn db_path_uses_the_resolved_data_home_without_mutating_process_env() {
        match crate::user_dirs::xdg_data_home() {
            Some(data_home) => assert_eq!(
                db_path().unwrap(),
                data_home.join("brokkr").join("history.db")
            ),
            None => assert!(db_path().is_err()),
        }
    }

    #[test]
    fn fresh_db_schema_version() {
        let db = test_db();
        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }
}
