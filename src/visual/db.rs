//! Shared SQLite operations for the two visual result stores,
//! `.brokkr/litehtml-visual.db` and `.brokkr/sluggrs-visual.db`.
//!
//! `visual` and `approve` open a store read-write ([`VisualDb::open`]); the
//! query commands upgrade older schemas in memory. When a query opens a
//! new or current store, it can perform the one-time import from `results.db`
//! and record it in `brokkr_imports`. The legacy tables stay in place.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row};

use crate::clean::layout::ProjectState;
use crate::error::DevError;

use super::failure::VisualFailure;
use super::status::Status;

// 2 added litehtml run completion and 3 added width and reference identity.
// Older rows keep NULL in those columns. A NULL width reads as 800px.
// 4 tracks sluggrs completion, render identity and baseline publication.
// 5 records the declared inputs of each sluggrs render; older rows keep NULL.
// 6 records structured failures and litehtml capture stderr.
// Litehtml 7 adds nullable input digests to results and approvals.
const LITEHTML_SCHEMA_VERSION: i64 = 7;
const SLUGGRS_SCHEMA_VERSION: i64 = 6;
const LEGACY_IMPORT: &str = "results-db-visual-v1";

#[derive(Clone, Copy)]
pub(crate) enum DbSubject {
    Litehtml,
    Sluggrs,
}

struct Layout {
    store_name: &'static str,
    runs: &'static str,
    results: &'static str,
    approvals: &'static str,
    id: &'static str,
    subject: DbSubject,
}

impl Layout {
    fn for_subject(subject: DbSubject) -> Self {
        match subject {
            DbSubject::Litehtml => Self {
                store_name: "litehtml visual store",
                runs: "mechanical_runs",
                results: "mechanical_results",
                approvals: "mechanical_approvals",
                id: "fixture_id",
                subject,
            },
            DbSubject::Sluggrs => Self {
                store_name: "sluggrs visual store",
                runs: "snapshot_runs",
                results: "snapshot_results",
                approvals: "snapshot_approvals",
                id: "snapshot_id",
                subject,
            },
        }
    }

    fn is_litehtml(&self) -> bool {
        matches!(self.subject, DbSubject::Litehtml)
    }

    fn is_sluggrs(&self) -> bool {
        matches!(self.subject, DbSubject::Sluggrs)
    }

    fn schema_version(&self) -> i64 {
        match self.subject {
            DbSubject::Litehtml => LITEHTML_SCHEMA_VERSION,
            DbSubject::Sluggrs => SLUGGRS_SCHEMA_VERSION,
        }
    }

    fn element_column(&self) -> &'static str {
        if self.is_litehtml() {
            "element_match_pct"
        } else {
            "NULL"
        }
    }

    /// The element column read through a table alias; the `NULL` stand-in
    /// for a store without one is a literal, so it takes no qualifier.
    fn qualified_element_column(&self, alias: &str) -> String {
        if self.is_litehtml() {
            format!("{alias}.element_match_pct")
        } else {
            "NULL".to_owned()
        }
    }

    fn adapter_column(&self) -> &'static str {
        if self.is_sluggrs() {
            "adapter_name"
        } else {
            "NULL"
        }
    }

    /// The litehtml comparison columns read through a table alias, or `NULL`
    /// stand-ins for sluggrs, which reads its render identity separately.
    fn comparison_columns(&self, alias: &str) -> String {
        if self.is_litehtml() {
            format!("{alias}.viewport_width, {alias}.reference_id, {alias}.input_digest")
        } else {
            "NULL, NULL, NULL".to_owned()
        }
    }

    fn approval_comparison_columns(&self) -> &'static str {
        if self.is_litehtml() {
            "viewport_width, input_digest"
        } else {
            "NULL, NULL"
        }
    }
}

pub(crate) struct Approval {
    pub(crate) subject_id: String,
    pub(crate) pixel_diff_pct: f64,
    pub(crate) element_match_pct: Option<f64>,
    /// The width the approved result was measured at; `None` on a row
    /// written before the store recorded it, and on every sluggrs row.
    pub(crate) viewport_width: Option<u32>,
    /// The input fingerprint at approval time. Legacy approvals keep NULL.
    pub(crate) input_digest: Option<String>,
}

/// The width, Chrome reference and declared inputs of a scored litehtml result.
#[derive(Clone, Copy)]
pub(crate) struct ReferenceStamp<'a> {
    pub(crate) viewport_width: u32,
    pub(crate) reference_id: &'a str,
    pub(crate) input_digest: Option<&'a str>,
}

pub(crate) struct RunSummary {
    pub(crate) run_id: String,
    pub(crate) commit: String,
    pub(crate) dirty: bool,
    pub(crate) adapter_name: Option<String>,
}

/// Whether a visual run reached the end of its subject loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunCompletion {
    /// The run has no completion record, as with rows written before tracking.
    Unknown,
    /// Started and never finished: interrupted, aborted or killed.
    Incomplete,
    Complete,
}

pub(crate) struct RunReport {
    pub(crate) summary: Option<RunSummary>,
    pub(crate) completion: RunCompletion,
    pub(crate) results: Vec<ResultRow>,
}

pub(crate) struct ResultRow {
    pub(crate) run_id: String,
    pub(crate) subject_id: String,
    pub(crate) pixel_diff_pct: Option<f64>,
    pub(crate) element_match_pct: Option<f64>,
    pub(crate) status: Status,
    /// [`ReferenceStamp`] of a scored litehtml result; `None` on an `ERROR`
    /// row, a row written before the store recorded it, and every sluggrs row.
    pub(crate) viewport_width: Option<u32>,
    pub(crate) reference_id: Option<String>,
    /// The declared litehtml inputs, if the samples agreed around rendering.
    pub(crate) input_digest: Option<String>,
    pub(crate) failure: Option<VisualFailure>,
    pub(crate) capture_stderr: Option<String>,
}

pub(crate) struct SnapshotRender {
    pub(crate) output_digest: String,
    pub(crate) adapter: String,
    pub(crate) backend: String,
    pub(crate) input_digest: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum SnapshotBaseline {
    Missing,
    Approved(f64),
    Invalid,
}

pub(crate) struct VisualDb {
    conn: Connection,
    layout: Layout,
}

impl VisualDb {
    /// Open the subject's versioned visual store in `state`. The state's
    /// `results.db` is retained as the source for a one-time import of the
    /// former shared tables.
    pub(crate) fn open(state: &ProjectState, subject: DbSubject) -> Result<Self, DevError> {
        let layout = Layout::for_subject(subject);
        let path = store_path(state, subject);
        let legacy_results_path = state.results_db();
        let conn = open_writable(&path, &layout)?;
        import_legacy(&conn, &legacy_results_path, &layout)?;
        Ok(Self { conn, layout })
    }

    /// Open a query-only connection, upgrading an older visual file in memory.
    /// When neither a visual file nor legacy tables exist, query an empty
    /// in-memory schema without creating a project file.
    pub(crate) fn open_read_only(
        state: &ProjectState,
        subject: DbSubject,
    ) -> Result<Self, DevError> {
        let layout = Layout::for_subject(subject);
        let path = store_path(state, subject);
        let legacy_results_path = state.results_db();
        let legacy_results_path = legacy_results_path.as_path();
        let schema_version = layout.schema_version();
        let conn = if path.exists() {
            crate::db::store::open_read_only_with_snapshot(
                &path,
                layout.store_name,
                schema_version,
                |snapshot| {
                    crate::db::store::migrate(
                        snapshot,
                        layout.store_name,
                        schema_version,
                        |conn, _current| initialize(conn, &layout),
                    )?;
                    import_legacy(snapshot, legacy_results_path, &layout)
                },
            )?
        } else if let Some(data) = read_legacy(legacy_results_path, &layout)? {
            let conn = open_writable(&path, &layout)?;
            import_legacy_data(&conn, &layout, &data)?;
            drop(conn);
            crate::db::store::open_read_only(&path)?
        } else {
            let conn = Connection::open_in_memory()?;
            initialize(&conn, &layout)?;
            conn.pragma_update(None, "query_only", true)?;
            conn
        };

        // A current-version destination may predate the import marker if an
        // earlier process stopped between schema setup and row transfer.
        if conn.is_readonly(rusqlite::MAIN_DB)?
            && !legacy_imported(&conn)?
            && has_legacy_tables(legacy_results_path, &layout)?
        {
            drop(conn);
            let writable = open_writable(&path, &layout)?;
            import_legacy(&writable, legacy_results_path, &layout)?;
            drop(writable);
            return Ok(Self {
                conn: crate::db::store::open_read_only(&path)?,
                layout,
            });
        }
        Ok(Self { conn, layout })
    }

    pub(crate) fn insert_run(
        &self,
        run_id: &str,
        commit: &str,
        dirty: bool,
        adapter_name: Option<&str>,
    ) -> Result<(), DevError> {
        if self.layout.is_sluggrs() {
            self.conn.execute(
                "INSERT INTO snapshot_runs (run_id, [commit], dirty, adapter_name, completed)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![run_id, commit, dirty as i32, adapter_name],
            )?;
        } else {
            self.conn.execute(
                &format!(
                    "INSERT INTO {} (run_id, [commit], dirty, completed)
                     VALUES (?1, ?2, ?3, 0)",
                    self.layout.runs,
                ),
                rusqlite::params![run_id, commit, dirty as i32],
            )?;
        }
        Ok(())
    }

    /// Stamp a run as having reached the end of its fixture loop.
    #[cfg(test)]
    pub(crate) fn mark_run_complete(&self, run_id: &str) -> Result<(), DevError> {
        self.finish_run(run_id, false)
    }

    /// Publish completion and any dirt discovered during the run together.
    pub(crate) fn finish_run(&self, run_id: &str, dirty: bool) -> Result<(), DevError> {
        self.conn.execute(
            &format!(
                "UPDATE {} SET completed = 1, dirty = dirty OR ?2 WHERE run_id = ?1",
                self.layout.runs
            ),
            rusqlite::params![run_id, dirty],
        )?;
        Ok(())
    }

    pub(crate) fn run_completion(&self, run_id: &str) -> Result<RunCompletion, DevError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT completed FROM {} WHERE run_id = ?1",
            self.layout.runs
        ))?;
        let mut rows = stmt.query_map(rusqlite::params![run_id], |row| {
            row.get::<_, Option<i64>>(0)
        })?;
        Ok(match rows.next() {
            Some(Ok(Some(0))) => RunCompletion::Incomplete,
            Some(Ok(Some(_))) => RunCompletion::Complete,
            Some(Ok(None)) | None => RunCompletion::Unknown,
            Some(Err(error)) => return Err(error.into()),
        })
    }

    pub(crate) fn insert_result(
        &self,
        run_id: &str,
        subject_id: &str,
        pixel_diff_pct: Option<f64>,
        element_match_pct: Option<f64>,
        status: Status,
        stamp: Option<ReferenceStamp<'_>>,
    ) -> Result<(), DevError> {
        if self.layout.is_litehtml() {
            self.conn.execute(
                &format!(
                    "INSERT INTO {} \
                     (run_id, {}, pixel_diff_pct, element_match_pct, status, \
                      viewport_width, reference_id, input_digest) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    self.layout.results, self.layout.id,
                ),
                rusqlite::params![
                    run_id,
                    subject_id,
                    pixel_diff_pct,
                    element_match_pct,
                    status.as_str(),
                    stamp.map(|s| s.viewport_width),
                    stamp.map(|s| s.reference_id),
                    stamp.and_then(|s| s.input_digest),
                ],
            )?;
        } else {
            self.conn.execute(
                &format!(
                    "INSERT INTO {} (run_id, {}, pixel_diff_pct, status) \
                     VALUES (?1, ?2, ?3, ?4)",
                    self.layout.results, self.layout.id,
                ),
                rusqlite::params![run_id, subject_id, pixel_diff_pct, status.as_str()],
            )?;
        }
        Ok(())
    }

    pub(crate) fn insert_failure(
        &self,
        run_id: &str,
        subject_id: &str,
        failure: &VisualFailure,
    ) -> Result<(), DevError> {
        self.conn.execute(
            &format!(
                "INSERT INTO {} (run_id, {}, status, failure) VALUES (?1, ?2, ?3, ?4)",
                self.layout.results, self.layout.id,
            ),
            rusqlite::params![
                run_id,
                subject_id,
                Status::Error.as_str(),
                serde_json::to_string(failure)?,
            ],
        )?;
        Ok(())
    }

    /// Capture finishes before rendering. Attach the advisory to the run
    /// now and display it once there is a fixture result to put it under.
    pub(crate) fn record_capture_stderr(
        &self,
        run_id: &str,
        fixture_id: &str,
        stderr: &str,
    ) -> Result<(), DevError> {
        self.conn.execute(
            "INSERT INTO mechanical_capture_notes (run_id, fixture_id, stderr) VALUES (?1, ?2, ?3)",
            [run_id, fixture_id, stderr],
        )?;
        Ok(())
    }

    pub(crate) fn get_approval(&self, subject_id: &str) -> Result<Option<Approval>, DevError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {}, pixel_diff_pct, {}, {} \
             FROM {} WHERE {} = ?1",
            self.layout.id,
            self.layout.element_column(),
            self.layout.approval_comparison_columns(),
            self.layout.approvals,
            self.layout.id,
        ))?;
        let mut rows = stmt.query_map(rusqlite::params![subject_id], map_approval)?;
        match rows.next() {
            Some(Ok(approval)) => Ok(Some(approval)),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }

    /// Publish the prepared litehtml approvals together or roll them all back.
    pub(crate) fn set_mechanical_approvals(
        &self,
        commit: &str,
        approvals: &[Approval],
    ) -> Result<(), DevError> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO mechanical_approvals
                 (fixture_id, [commit], pixel_diff_pct, element_match_pct, viewport_width,
                  input_digest)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for approval in approvals {
                stmt.execute(rusqlite::params![
                    approval.subject_id,
                    commit,
                    approval.pixel_diff_pct,
                    approval.element_match_pct,
                    approval.viewport_width,
                    approval.input_digest,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_approval(
        &self,
        subject_id: &str,
        commit: &str,
        pixel_diff_pct: f64,
        element_match_pct: Option<f64>,
        viewport_width: Option<u32>,
    ) -> Result<(), DevError> {
        if self.layout.is_litehtml() {
            return self.set_mechanical_approvals(
                commit,
                &[Approval {
                    subject_id: subject_id.to_owned(),
                    pixel_diff_pct,
                    element_match_pct,
                    viewport_width,
                    input_digest: None,
                }],
            );
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO snapshot_approvals (snapshot_id, [commit], pixel_diff_pct)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![subject_id, commit, pixel_diff_pct],
        )?;
        Ok(())
    }

    pub(crate) fn insert_snapshot_render(
        &self,
        run_id: &str,
        snapshot_id: &str,
        pixel_diff_pct: Option<f64>,
        status: Status,
        render: &SnapshotRender,
        failure: Option<&VisualFailure>,
    ) -> Result<(), DevError> {
        self.conn.execute(
            "INSERT INTO snapshot_results
             (run_id, snapshot_id, pixel_diff_pct, status, output_digest, adapter_name, backend,
              input_digest, failure)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                run_id,
                snapshot_id,
                pixel_diff_pct,
                status.as_str(),
                render.output_digest,
                render.adapter,
                render.backend,
                render.input_digest,
                failure.map(serde_json::to_string).transpose()?,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn snapshot_render(
        &self,
        run_id: &str,
        snapshot_id: &str,
    ) -> Result<Option<SnapshotRender>, DevError> {
        Ok(self
            .conn
            .query_row(
                "SELECT output_digest, adapter_name, backend, input_digest FROM snapshot_results
                 WHERE run_id = ?1 AND snapshot_id = ?2 AND output_digest IS NOT NULL",
                [run_id, snapshot_id],
                |row| {
                    Ok(SnapshotRender {
                        output_digest: row.get(0)?,
                        adapter: row.get(1)?,
                        backend: row.get(2)?,
                        input_digest: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn snapshot_baseline(
        &self,
        snapshot_id: &str,
        digest: Option<&str>,
    ) -> Result<SnapshotBaseline, DevError> {
        // A first publication needs positive evidence. An absent PNG and a
        // pending row can survive both a failed rename and a later deletion.
        let (legacy_score, expected): (Option<f64>, bool) = self.conn.query_row(
            "SELECT
                (SELECT pixel_diff_pct FROM snapshot_approvals WHERE snapshot_id = ?1
                 AND ?2 IS NOT NULL AND (image_digest IS NULL OR image_digest = ?2)),
                EXISTS(SELECT 1 FROM snapshot_approvals WHERE snapshot_id = ?1)
                OR EXISTS(SELECT 1 FROM snapshot_publications
                          WHERE snapshot_id = ?1 AND published = 1)",
            rusqlite::params![snapshot_id, digest],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(match legacy_score {
            Some(score) => SnapshotBaseline::Approved(score),
            None if expected || digest.is_some() => SnapshotBaseline::Invalid,
            None => SnapshotBaseline::Missing,
        })
    }

    pub(crate) fn stage_snapshot_approval(
        &self,
        snapshot_id: &str,
        previous_digest: Option<&str>,
    ) -> Result<(), DevError> {
        let tx = self.conn.unchecked_transaction()?;
        // Leave a legacy baseline usable if the rename fails. Remember its
        // bytes so an edited PNG cannot later borrow its old approval.
        tx.execute(
            "UPDATE snapshot_approvals SET image_digest = ?2
             WHERE snapshot_id = ?1 AND image_digest IS NULL",
            rusqlite::params![snapshot_id, previous_digest],
        )?;
        // Older pending rows still supply no evidence of publication, and
        // a new stage must preserve any confirmation already on record.
        tx.execute(
            "INSERT OR IGNORE INTO snapshot_publications (snapshot_id) VALUES (?1)",
            [snapshot_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn confirm_snapshot_approval(&self, snapshot_id: &str) -> Result<(), DevError> {
        self.conn.execute(
            "INSERT INTO snapshot_publications (snapshot_id, published) VALUES (?1, 1)
             ON CONFLICT(snapshot_id) DO UPDATE SET published = 1",
            [snapshot_id],
        )?;
        Ok(())
    }

    pub(crate) fn run_summary(&self, run_id: &str) -> Result<Option<RunSummary>, DevError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT run_id, [commit], dirty, {} FROM {} WHERE run_id = ?1",
            self.layout.adapter_column(),
            self.layout.runs,
        ))?;
        let mut rows = stmt.query_map(rusqlite::params![run_id], map_run_summary)?;
        match rows.next() {
            Some(Ok(summary)) => Ok(Some(summary)),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }

    pub(crate) fn run_report(&self, id: &str) -> Result<RunReport, DevError> {
        // Read completion before results so a concurrently finishing run
        // cannot look complete with only a subset of its rows.
        let summary = match self.run_summary(id)? {
            Some(summary) => summary,
            None => {
                // Legacy imports can contain rows without matching run metadata.
                let results = self.run_results(id)?;
                if !results.is_empty() {
                    return Ok(RunReport {
                        summary: None,
                        completion: RunCompletion::Unknown,
                        results,
                    });
                }
                self.resolve_report_prefix(id)?
            }
        };
        let completion = self.run_completion(&summary.run_id)?;
        let results = self.run_results(&summary.run_id)?;
        Ok(RunReport {
            summary: Some(summary),
            completion,
            results,
        })
    }

    /// Show a short ID only when a report lookup would select this run.
    /// An exact legacy result can override a prefix even without a run row.
    pub(crate) fn report_selector(&self, run_id: &str) -> String {
        let short = crate::db::short_uuid(run_id);
        let unique = self.conn.query_row(
            &format!(
                "SELECT NOT EXISTS (SELECT 1 FROM {} WHERE instr(run_id, ?1) = 1 AND run_id != ?2)
                    AND NOT EXISTS (SELECT 1 FROM {} WHERE run_id = ?1)",
                self.layout.runs, self.layout.results,
            ),
            [short.as_str(), run_id],
            |row| row.get::<_, bool>(0),
        );
        if matches!(unique, Ok(true)) {
            short
        } else {
            run_id.to_owned()
        }
    }

    /// Resolve a unique literal prefix after checking for exact matches.
    fn resolve_report_prefix(&self, id: &str) -> Result<RunSummary, DevError> {
        if !id.is_empty() {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT run_id, [commit], dirty, {} FROM {} \
                 WHERE instr(run_id, ?1) = 1 ORDER BY run_id LIMIT 2",
                self.layout.adapter_column(),
                self.layout.runs,
            ))?;
            let mut matches = stmt.query_map([id], map_run_summary)?;
            if let Some(first) = matches.next().transpose()? {
                if let Some(second) = matches.next().transpose()? {
                    return Err(DevError::Config(format!(
                        "ambiguous run prefix '{id}', matches include {} and {}; use the full run ID",
                        first.run_id, second.run_id,
                    )));
                }
                return Ok(first);
            }
        }
        Err(DevError::Config(format!("no run found for '{id}'")))
    }

    pub(crate) fn run_results(&self, run_id: &str) -> Result<Vec<ResultRow>, DevError> {
        let capture_stderr = if self.layout.is_litehtml() {
            "(SELECT stderr FROM mechanical_capture_notes n
              WHERE n.run_id = r.run_id AND n.fixture_id = r.fixture_id)"
        } else {
            "NULL"
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT r.run_id, r.{}, r.pixel_diff_pct, {}, r.status, {}, r.failure, {capture_stderr} \
             FROM {} r WHERE r.run_id = ?1",
            self.layout.id,
            self.layout.qualified_element_column("r"),
            self.layout.comparison_columns("r"),
            self.layout.results,
        ))?;
        let rows = stmt.query_map(rusqlite::params![run_id], map_result_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn all_approvals(&self) -> Result<Vec<Approval>, DevError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {}, pixel_diff_pct, {}, {} \
             FROM {} ORDER BY {}",
            self.layout.id,
            self.layout.element_column(),
            self.layout.approval_comparison_columns(),
            self.layout.approvals,
            self.layout.id,
        ))?;
        let rows = stmt.query_map([], map_approval)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn latest_result_for_subject(
        &self,
        subject_id: &str,
    ) -> Result<Option<ResultRow>, DevError> {
        // Exclude unfinished runs. NULL marks runs from before tracking.
        let mut stmt = self.conn.prepare(&format!(
            "SELECT r.run_id, r.{}, r.pixel_diff_pct, {}, r.status, {}, NULL, NULL \
             FROM {} r JOIN {} runs ON runs.run_id = r.run_id \
             WHERE r.{} = ?1 AND (runs.completed IS NULL OR runs.completed = 1) \
             ORDER BY runs.timestamp DESC, runs.rowid DESC LIMIT 1",
            self.layout.id,
            self.layout.qualified_element_column("r"),
            self.layout.comparison_columns("r"),
            self.layout.results,
            self.layout.runs,
            self.layout.id,
        ))?;
        let mut rows = stmt.query_map(rusqlite::params![subject_id], map_result_row)?;
        match rows.next() {
            Some(Ok(row)) => Ok(Some(row)),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }
}

struct LegacyRun {
    run_id: String,
    timestamp: String,
    commit: String,
    dirty: i64,
    adapter_name: Option<String>,
}

struct LegacyResult {
    run_id: String,
    subject_id: String,
    pixel_diff_pct: Option<f64>,
    element_match_pct: Option<f64>,
    status: String,
}

struct LegacyApproval {
    subject_id: String,
    approved_at: String,
    commit: String,
    pixel_diff_pct: f64,
    element_match_pct: Option<f64>,
}

#[derive(Default)]
struct LegacyData {
    has_tables: bool,
    runs: Vec<LegacyRun>,
    results: Vec<LegacyResult>,
    approvals: Vec<LegacyApproval>,
}

fn store_path(state: &ProjectState, subject: DbSubject) -> PathBuf {
    match subject {
        DbSubject::Litehtml => state.litehtml_visual_db(),
        DbSubject::Sluggrs => state.sluggrs_visual_db(),
    }
}

fn open_writable(path: &Path, layout: &Layout) -> Result<Connection, DevError> {
    // The store sits in the state root, which must be a real directory.
    if let Some(parent) = path.parent() {
        crate::clean::layout::store_dir_under(parent, parent)?;
    }
    refuse_linked_entries(path)?;
    let schema_version = layout.schema_version();
    let conn = crate::db::store::open_read_write(path, layout.store_name, schema_version)?;
    crate::db::store::migrate(
        &conn,
        layout.store_name,
        schema_version,
        |conn, _current| initialize(conn, layout),
    )?;
    // A current-version store may be missing an index or a table after manual
    // repair. The idempotent DDL restores those without changing its stamp.
    initialize(&conn, layout)?;
    Ok(conn)
}

/// Refuse a writable open whose database or SQLite side file is a symlink,
/// a hard link or anything but a regular file.
///
/// SQLite resolves a link at the database name and writes its target, and it
/// derives the `-journal`, `-wal` and `-shm` names from the resolved path. It
/// opens those side files with `O_NOFOLLOW`, but its existence probes follow
/// links and hot-journal or WAL cleanup can unlink a side-file entry without
/// opening it, so every name is checked before SQLite sees any of them.
/// `SQLITE_OPEN_NOFOLLOW` is not used: it refuses a link in every component of
/// the absolute path, including legitimate links above the project root.
/// A hard link shares the inode with another name whose side files SQLite
/// keeps separately. The check is path-based like the directory chain's:
/// links a checkout supplies are static while a command runs. It bounds the
/// known names only; a super-journal path named inside a journal is not
/// checked, and brokkr never attaches a second database to write one.
fn refuse_linked_entries(path: &Path) -> Result<(), DevError> {
    let mut names = vec![path.to_path_buf()];
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        names.push(PathBuf::from(name));
    }
    for name in names {
        let meta = match std::fs::symlink_metadata(&name) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let what = if meta.file_type().is_symlink() {
            "is a symlink"
        } else if !meta.is_file() {
            "is not a regular file"
        } else if std::os::unix::fs::MetadataExt::nlink(&meta) > 1 {
            "has more than one hard link"
        } else {
            continue;
        };
        return Err(DevError::Database(format!(
            "{} {what}; brokkr opens its visual store only through a real file. Move it aside",
            crate::output::path(&name)
        )));
    }
    Ok(())
}

fn initialize(conn: &Connection, layout: &Layout) -> Result<(), DevError> {
    let adapter_column = if layout.is_sluggrs() {
        ", adapter_name TEXT"
    } else {
        ""
    };
    let result_element = if layout.is_litehtml() {
        ", element_match_pct REAL"
    } else {
        ""
    };
    let approval_element = if layout.is_litehtml() {
        ", element_match_pct REAL"
    } else {
        ""
    };
    let result_reference = if layout.is_litehtml() {
        ", viewport_width INTEGER, reference_id TEXT, input_digest TEXT"
    } else {
        ""
    };
    let approval_reference = if layout.is_litehtml() {
        ", viewport_width INTEGER, input_digest TEXT"
    } else {
        ""
    };
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {} (\
            run_id TEXT PRIMARY KEY, \
            timestamp TEXT NOT NULL DEFAULT (datetime('now')), \
            [commit] TEXT NOT NULL, \
            dirty INTEGER NOT NULL DEFAULT 0{adapter_column}, completed INTEGER\
        );\
        CREATE TABLE IF NOT EXISTS {} (\
            run_id TEXT NOT NULL REFERENCES {}(run_id), \
            {} TEXT NOT NULL, \
            pixel_diff_pct REAL{result_element}, \
            status TEXT NOT NULL{result_reference}, failure TEXT, \
            PRIMARY KEY (run_id, {})\
        );\
        CREATE TABLE IF NOT EXISTS {} (\
            {} TEXT PRIMARY KEY, \
            approved_at TEXT NOT NULL DEFAULT (datetime('now')), \
            [commit] TEXT NOT NULL, \
            pixel_diff_pct REAL NOT NULL{approval_element}{approval_reference}\
        );\
        CREATE TABLE IF NOT EXISTS brokkr_imports (migration TEXT PRIMARY KEY);",
        layout.runs, layout.results, layout.runs, layout.id, layout.id, layout.approvals, layout.id,
    ))?;
    add_missing_columns(conn, layout)
}

/// Adds every column and table a store created by an older layout lacks.
fn add_missing_columns(conn: &Connection, layout: &Layout) -> Result<(), DevError> {
    if !crate::db::store::column_exists(conn, layout.results, "failure")? {
        conn.execute_batch(&format!(
            "ALTER TABLE {} ADD COLUMN failure TEXT",
            layout.results
        ))?;
    }
    if layout.is_sluggrs() && !crate::db::store::column_exists(conn, layout.runs, "adapter_name")? {
        conn.execute_batch(&format!(
            "ALTER TABLE {} ADD COLUMN adapter_name TEXT",
            layout.runs
        ))?;
    }
    if !crate::db::store::column_exists(conn, layout.runs, "completed")? {
        conn.execute_batch(&format!(
            "ALTER TABLE {} ADD COLUMN completed INTEGER",
            layout.runs
        ))?;
    }
    if layout.is_litehtml()
        && !crate::db::store::column_exists(conn, layout.results, "element_match_pct")?
    {
        conn.execute_batch(&format!(
            "ALTER TABLE {} ADD COLUMN element_match_pct REAL",
            layout.results
        ))?;
    }
    if layout.is_litehtml()
        && !crate::db::store::column_exists(conn, layout.approvals, "element_match_pct")?
    {
        conn.execute_batch(&format!(
            "ALTER TABLE {} ADD COLUMN element_match_pct REAL",
            layout.approvals
        ))?;
    }
    if layout.is_litehtml() {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mechanical_capture_notes (
                run_id TEXT NOT NULL REFERENCES mechanical_runs(run_id),
                fixture_id TEXT NOT NULL,
                stderr TEXT NOT NULL,
                PRIMARY KEY (run_id, fixture_id)
            );",
        )?;
        for (table, column, kind) in [
            (layout.results, "viewport_width", "INTEGER"),
            (layout.results, "reference_id", "TEXT"),
            (layout.results, "input_digest", "TEXT"),
            (layout.approvals, "viewport_width", "INTEGER"),
            (layout.approvals, "input_digest", "TEXT"),
        ] {
            if !crate::db::store::column_exists(conn, table, column)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
            }
        }
    }
    if layout.is_sluggrs() {
        for (table, column) in [
            (layout.results, "output_digest"),
            (layout.results, "adapter_name"),
            (layout.results, "backend"),
            (layout.results, "input_digest"),
            (layout.approvals, "image_digest"),
        ] {
            if !crate::db::store::column_exists(conn, table, column)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"))?;
            }
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS snapshot_publications (
                snapshot_id TEXT PRIMARY KEY,
                published INTEGER NOT NULL DEFAULT 0
            );",
        )?;
    }
    Ok(())
}

fn legacy_imported(conn: &Connection) -> Result<bool, DevError> {
    if !crate::db::store::table_exists(conn, "brokkr_imports")? {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM brokkr_imports WHERE migration = ?1)",
        [LEGACY_IMPORT],
        |row| row.get(0),
    )?)
}

fn has_legacy_tables(path: &Path, layout: &Layout) -> Result<bool, DevError> {
    if !path.is_file() {
        return Ok(false);
    }
    let conn = crate::db::store::open_read_only(path)?;
    Ok(crate::db::store::table_exists(&conn, layout.runs)?
        || crate::db::store::table_exists(&conn, layout.results)?
        || crate::db::store::table_exists(&conn, layout.approvals)?)
}

fn read_legacy(path: &Path, layout: &Layout) -> Result<Option<LegacyData>, DevError> {
    if !path.is_file() {
        return Ok(None);
    }
    let conn = crate::db::store::open_read_only(path)?;
    let has_runs = crate::db::store::table_exists(&conn, layout.runs)?;
    let has_results = crate::db::store::table_exists(&conn, layout.results)?;
    let has_approvals = crate::db::store::table_exists(&conn, layout.approvals)?;
    if !has_runs && !has_results && !has_approvals {
        return Ok(None);
    }

    let mut data = LegacyData {
        has_tables: true,
        ..LegacyData::default()
    };
    if has_runs {
        let adapter = if layout.is_sluggrs()
            && crate::db::store::column_exists(&conn, layout.runs, "adapter_name")?
        {
            "adapter_name"
        } else {
            "NULL"
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT run_id, timestamp, [commit], dirty, {adapter} FROM {} ORDER BY rowid",
            layout.runs
        ))?;
        data.runs = stmt
            .query_map([], |row| {
                Ok(LegacyRun {
                    run_id: row.get(0)?,
                    timestamp: row.get(1)?,
                    commit: row.get(2)?,
                    dirty: row.get(3)?,
                    adapter_name: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    if has_results {
        let element = if layout.is_litehtml()
            && crate::db::store::column_exists(&conn, layout.results, "element_match_pct")?
        {
            "element_match_pct"
        } else {
            "NULL"
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT run_id, {}, pixel_diff_pct, {element}, status FROM {} ORDER BY rowid",
            layout.id, layout.results
        ))?;
        data.results = stmt
            .query_map([], |row| {
                Ok(LegacyResult {
                    run_id: row.get(0)?,
                    subject_id: row.get(1)?,
                    pixel_diff_pct: row.get(2)?,
                    element_match_pct: row.get(3)?,
                    status: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    if has_approvals {
        let element = if layout.is_litehtml()
            && crate::db::store::column_exists(&conn, layout.approvals, "element_match_pct")?
        {
            "element_match_pct"
        } else {
            "NULL"
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT {}, approved_at, [commit], pixel_diff_pct, {element} \
             FROM {} ORDER BY rowid",
            layout.id, layout.approvals
        ))?;
        data.approvals = stmt
            .query_map([], |row| {
                Ok(LegacyApproval {
                    subject_id: row.get(0)?,
                    approved_at: row.get(1)?,
                    commit: row.get(2)?,
                    pixel_diff_pct: row.get(3)?,
                    element_match_pct: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    Ok(Some(data))
}

fn import_legacy(conn: &Connection, legacy_path: &Path, layout: &Layout) -> Result<(), DevError> {
    if legacy_imported(conn)? {
        return Ok(());
    }
    let Some(data) = read_legacy(legacy_path, layout)? else {
        return Ok(());
    };
    import_legacy_data(conn, layout, &data)
}

fn import_legacy_data(
    conn: &Connection,
    layout: &Layout,
    data: &LegacyData,
) -> Result<(), DevError> {
    if !data.has_tables || legacy_imported(conn)? {
        return Ok(());
    }
    let foreign_keys: i64 = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    conn.pragma_update(None, "foreign_keys", false)?;
    let import = (|| {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<(), DevError> {
            if legacy_imported(conn)? {
                return Ok(());
            }
            insert_legacy_runs(conn, layout, &data.runs)?;
            insert_legacy_results(conn, layout, &data.results)?;
            insert_legacy_approvals(conn, layout, &data.approvals)?;
            conn.execute(
                "INSERT INTO brokkr_imports (migration) VALUES (?1)",
                [LEGACY_IMPORT],
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            conn.execute_batch("ROLLBACK").ok();
            return Err(error);
        }
        if let Err(error) = conn.execute_batch("COMMIT") {
            conn.execute_batch("ROLLBACK").ok();
            return Err(DevError::from(error));
        }
        Ok(())
    })();
    let restored = conn.pragma_update(None, "foreign_keys", foreign_keys);
    import?;
    restored?;
    Ok(())
}

fn insert_legacy_runs(
    conn: &Connection,
    layout: &Layout,
    rows: &[LegacyRun],
) -> rusqlite::Result<()> {
    for run in rows {
        if layout.is_sluggrs() {
            conn.execute(
                &format!(
                    "INSERT INTO {} (run_id, timestamp, [commit], dirty, adapter_name) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    layout.runs
                ),
                rusqlite::params![
                    run.run_id,
                    run.timestamp,
                    run.commit,
                    run.dirty,
                    run.adapter_name
                ],
            )?;
        } else {
            conn.execute(
                &format!(
                    "INSERT INTO {} (run_id, timestamp, [commit], dirty) \
                     VALUES (?1, ?2, ?3, ?4)",
                    layout.runs
                ),
                rusqlite::params![run.run_id, run.timestamp, run.commit, run.dirty],
            )?;
        }
    }
    Ok(())
}

fn insert_legacy_results(
    conn: &Connection,
    layout: &Layout,
    rows: &[LegacyResult],
) -> rusqlite::Result<()> {
    for result in rows {
        if layout.is_litehtml() {
            conn.execute(
                &format!(
                    "INSERT INTO {} \
                     (run_id, {}, pixel_diff_pct, element_match_pct, status) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    layout.results, layout.id
                ),
                rusqlite::params![
                    result.run_id,
                    result.subject_id,
                    result.pixel_diff_pct,
                    result.element_match_pct,
                    result.status
                ],
            )?;
        } else {
            conn.execute(
                &format!(
                    "INSERT INTO {} (run_id, {}, pixel_diff_pct, status) \
                     VALUES (?1, ?2, ?3, ?4)",
                    layout.results, layout.id
                ),
                rusqlite::params![
                    result.run_id,
                    result.subject_id,
                    result.pixel_diff_pct,
                    result.status
                ],
            )?;
        }
    }
    Ok(())
}

fn insert_legacy_approvals(
    conn: &Connection,
    layout: &Layout,
    rows: &[LegacyApproval],
) -> rusqlite::Result<()> {
    for approval in rows {
        if layout.is_litehtml() {
            conn.execute(
                &format!(
                    "INSERT INTO {} \
                     ({}, approved_at, [commit], pixel_diff_pct, element_match_pct) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    layout.approvals, layout.id
                ),
                rusqlite::params![
                    approval.subject_id,
                    approval.approved_at,
                    approval.commit,
                    approval.pixel_diff_pct,
                    approval.element_match_pct
                ],
            )?;
        } else {
            conn.execute(
                &format!(
                    "INSERT INTO {} ({}, approved_at, [commit], pixel_diff_pct) \
                     VALUES (?1, ?2, ?3, ?4)",
                    layout.approvals, layout.id
                ),
                rusqlite::params![
                    approval.subject_id,
                    approval.approved_at,
                    approval.commit,
                    approval.pixel_diff_pct
                ],
            )?;
        }
    }
    Ok(())
}

fn map_approval(row: &Row<'_>) -> rusqlite::Result<Approval> {
    Ok(Approval {
        subject_id: row.get(0)?,
        pixel_diff_pct: row.get(1)?,
        element_match_pct: row.get(2)?,
        viewport_width: row.get(3)?,
        input_digest: row.get(4)?,
    })
}

fn map_run_summary(row: &Row<'_>) -> rusqlite::Result<RunSummary> {
    Ok(RunSummary {
        run_id: row.get(0)?,
        commit: row.get(1)?,
        dirty: row.get::<_, i32>(2)? != 0,
        adapter_name: row.get(3)?,
    })
}

fn map_result_row(row: &Row<'_>) -> rusqlite::Result<ResultRow> {
    let failure = row
        .get::<_, Option<String>>(8)?
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(ResultRow {
        run_id: row.get(0)?,
        subject_id: row.get(1)?,
        pixel_diff_pct: row.get(2)?,
        element_match_pct: row.get(3)?,
        status: row.get(4)?,
        viewport_width: row.get(5)?,
        reference_id: row.get(6)?,
        input_digest: row.get(7)?,
        failure,
        capture_stderr: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_litehtml_run(path: &Path, run_id: &str) -> Result<Connection, DevError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE mechanical_runs (
                run_id TEXT PRIMARY KEY,
                timestamp TEXT NOT NULL DEFAULT (datetime('now')),
                [commit] TEXT NOT NULL,
                dirty INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        conn.execute(
            "INSERT INTO mechanical_runs (run_id, timestamp, [commit])
             VALUES (?1, '2026-01-01', 'abc')",
            [run_id],
        )?;
        Ok(conn)
    }

    #[test]
    fn old_visual_store_upgrades_and_imports_on_a_query_only_copy() -> Result<(), DevError> {
        let dir = crate::test_scratch::scratch("visual-db", "old_store_query");
        let state = ProjectState::new(&dir);
        std::fs::create_dir_all(state.root())?;
        let legacy_path = state.results_db();
        drop(seed_litehtml_run(&legacy_path, "legacy")?);
        let path = state.litehtml_visual_db();
        let old = seed_litehtml_run(&path, "old")?;
        old.pragma_update(None, "user_version", 1)?;
        drop(old);
        let before = std::fs::read(&path)?;
        let legacy_before = std::fs::read(&legacy_path)?;

        let db = VisualDb::open_read_only(&state, DbSubject::Litehtml)?;
        assert_eq!(db.run_report("old")?.completion, RunCompletion::Unknown);
        assert!(db.run_report("legacy")?.summary.is_some());
        assert!(db.mark_run_complete("old").is_err());
        drop(db);
        assert_eq!(std::fs::read(&path)?, before);
        assert_eq!(std::fs::read(&legacy_path)?, legacy_before);

        let db = VisualDb::open(&state, DbSubject::Litehtml)?;
        assert!(legacy_imported(&db.conn)?);
        assert!(db.run_report("legacy")?.summary.is_some());
        db.mark_run_complete("old")?;
        assert_eq!(db.run_completion("old")?, RunCompletion::Complete);
        Ok(())
    }

    #[test]
    fn visual_queries_persist_imports_for_new_and_current_stores() -> Result<(), DevError> {
        let subject = DbSubject::Litehtml;
        for (name, current) in [("first_query_import", false), ("resume_query_import", true)] {
            let dir = crate::test_scratch::scratch("visual-db", name);
            let state = ProjectState::new(&dir);
            std::fs::create_dir_all(state.root())?;
            drop(seed_litehtml_run(&state.results_db(), "legacy")?);
            let path = state.litehtml_visual_db();
            if current {
                drop(open_writable(&path, &Layout::for_subject(subject))?);
            }
            assert_eq!(path.exists(), current);

            let db = VisualDb::open_read_only(&state, subject)?;
            assert!(db.run_report("legacy")?.summary.is_some());
            assert!(db.mark_run_complete("legacy").is_err());
            drop(db);

            let source = crate::db::store::open_read_only(&path)?;
            assert!(legacy_imported(&source)?);
        }
        Ok(())
    }

    #[test]
    fn a_writable_open_refuses_linked_database_and_side_files() -> Result<(), DevError> {
        let layout = Layout::for_subject(DbSubject::Litehtml);
        for (case, suffix) in [
            ("db", ""),
            ("journal", "-journal"),
            ("wal", "-wal"),
            ("shm", "-shm"),
        ] {
            let dir = crate::test_scratch::scratch("visual-db", &format!("linked_{case}"));
            let state = ProjectState::new(&dir);
            std::fs::create_dir_all(state.root())?;
            let target = dir.join("elsewhere");
            std::fs::write(&target, b"keep")?;
            let path = state.litehtml_visual_db();
            let mut entry = path.as_os_str().to_owned();
            entry.push(suffix);
            let entry = PathBuf::from(entry);

            std::os::unix::fs::symlink(&target, &entry)?;
            assert!(open_writable(&path, &layout).is_err(), "{case} symlink");
            std::fs::remove_file(&entry)?;

            std::fs::hard_link(&target, &entry)?;
            assert!(open_writable(&path, &layout).is_err(), "{case} hard link");
            std::fs::remove_file(&entry)?;

            assert_eq!(std::fs::read(&target)?, b"keep");
            assert!(
                std::fs::symlink_metadata(&path).is_err(),
                "{case} created the store"
            );
        }
        Ok(())
    }

    #[test]
    fn latest_result_accepts_legacy_completion_and_skips_open_runs() -> Result<(), DevError> {
        for subject in [DbSubject::Litehtml, DbSubject::Sluggrs] {
            let conn = Connection::open_in_memory()?;
            let layout = Layout::for_subject(subject);
            initialize(&conn, &layout)?;
            conn.execute(
                &format!(
                    "INSERT INTO {} (run_id, timestamp, [commit])
                     VALUES ('legacy', '2000-01-01', 'abc')",
                    layout.runs,
                ),
                [],
            )?;
            let db = VisualDb { conn, layout };
            db.insert_result("legacy", "item", Some(0.0), None, Status::Pass, None)?;
            db.insert_run("current", "abc", false, None)?;
            db.conn.execute(
                &format!(
                    "UPDATE {} SET timestamp = '2000-01-02' WHERE run_id = 'current'",
                    db.layout.runs,
                ),
                [],
            )?;
            db.insert_result("current", "item", None, None, Status::Error, None)?;

            assert_eq!(db.run_completion("legacy")?, RunCompletion::Unknown);
            assert_eq!(db.run_completion("current")?, RunCompletion::Incomplete);
            let latest = db.latest_result_for_subject("item")?;
            assert!(
                matches!(latest, Some(row) if row.run_id == "legacy" && row.status == Status::Pass)
            );

            db.mark_run_complete("current")?;
            assert_eq!(db.run_completion("current")?, RunCompletion::Complete);
            let latest = db.latest_result_for_subject("item")?;
            assert!(
                matches!(latest, Some(row) if row.run_id == "current" && row.status == Status::Error)
            );
        }
        Ok(())
    }

    #[test]
    fn report_resolves_literal_prefixes_and_keeps_empty_runs() -> Result<(), DevError> {
        for subject in [DbSubject::Litehtml, DbSubject::Sluggrs] {
            let conn = Connection::open_in_memory()?;
            let layout = Layout::for_subject(subject);
            initialize(&conn, &layout)?;
            let db = VisualDb { conn, layout };
            db.insert_run("1234567\u{e9}-run", "abc", true, None)?;
            db.insert_run("1234567x-run", "def", false, None)?;
            db.insert_run("%_literal", "def", false, None)?;
            assert_eq!(db.report_selector("1234567\u{e9}-run"), "1234567\u{e9}");

            let report = db.run_report("1234567\u{e9}")?;
            assert_eq!(
                report.summary.as_ref().map(|run| run.run_id.as_str()),
                Some("1234567\u{e9}-run"),
            );
            assert_eq!(report.completion, RunCompletion::Incomplete);
            assert!(report.results.is_empty());
            assert_eq!(
                db.run_report("%_")?
                    .summary
                    .as_ref()
                    .map(|run| run.commit.as_str()),
                Some("def"),
            );

            assert!(
                matches!(db.run_report("1234567"), Err(DevError::Config(message))
                if message.contains("ambiguous run prefix"))
            );
            assert!(matches!(db.run_report("%-"), Err(DevError::Config(message))
                if message.contains("no run found")));

            db.insert_run("1234567", "exact", false, None)?;
            db.insert_result("1234567", "subject", None, None, Status::Error, None)?;
            db.mark_run_complete("1234567")?;
            let report = db.run_report("1234567")?;
            assert_eq!(
                report.summary.as_ref().map(|run| run.commit.as_str()),
                Some("exact"),
            );
            assert_eq!(report.completion, RunCompletion::Complete);
            assert_eq!(report.results.len(), 1);
            assert_eq!(report.results[0].subject_id, "subject");

            db.insert_run("1234567\u{e9}-other", "def", false, None)?;
            assert_eq!(db.report_selector("1234567\u{e9}-run"), "1234567\u{e9}-run");
            // Legacy imports can contain result rows with no run record.
            db.conn.pragma_update(None, "foreign_keys", false)?;
            db.insert_result("1234567x", "legacy", None, None, Status::Error, None)?;
            db.conn.pragma_update(None, "foreign_keys", true)?;
            assert!(db.run_report("1234567x")?.summary.is_none());
            assert_eq!(db.report_selector("1234567x-run"), "1234567x-run");
        }
        Ok(())
    }
}
