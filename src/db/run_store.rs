//! Shared identity and selection policy for the results and sidecar stores.

use crate::output::ConsoleSession;
use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::Connection;

use super::{QueryFilter, ResultsDb, StoredRow, sidecar, store, write};
use crate::error::DevError;

/// One canonical UUID shared by the results and sidecar stores.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RunId(String);

impl RunId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn short(&self) -> String {
        super::types::short_uuid(&self.0)
    }

    pub(crate) fn new(uuid: String) -> Self {
        Self(uuid)
    }
}

/// A user-supplied run reference. Resolution always happens through
/// [`RunStore`], which considers both stores and latest-key aliases.
#[derive(Clone, Copy)]
pub(crate) enum RunRef<'a> {
    Uuid(&'a str),
}

/// A selector that may name one or several runs.
#[derive(Clone, Copy)]
pub(crate) enum RunSelector<'a> {
    Uuid(&'a str),
    Commit(&'a str),
}

/// The shared result of resolving a user-supplied run reference.
pub(crate) enum Resolved {
    One(RunId),
    Ambiguous(Vec<RunId>),
    Missing,
}

/// Counts from deleting one exact run identity in both stores.
pub(crate) struct DeleteCounts {
    pub(crate) results_rows: usize,
    pub(crate) sidecar_sessions: usize,
}

/// Facade over the durable results database and the local sidecar database.
/// UUID resolution and selection are centralized here so each command can
/// apply its own policy to `One`, `Ambiguous`, and `Missing`.
pub(crate) struct RunStore {
    results: Option<ResultsDb>,
    sidecar: Option<sidecar::SidecarDb>,
}

impl RunStore {
    /// Pin both files before querying either. A rollback-journal commit
    /// needs exclusive locks on every changed file before publishing, so a
    /// reader sees the whole delete on one side of its snapshot boundary.
    /// Linked files can supply history because both sources are read-only
    /// and any schema upgrades run on private in-memory copies.
    pub(crate) fn open_read_only(
        results_path: &Path,
        sidecar_path: &Path,
    ) -> Result<Self, DevError> {
        let results = store::read_existing(results_path)?;
        let sidecar = store::read_existing(sidecar_path)?;
        for conn in [results.as_ref(), sidecar.as_ref()].into_iter().flatten() {
            store::pin(conn)?;
        }
        Ok(Self {
            results: results.map(ResultsDb::from_source).transpose()?,
            sidecar: sidecar.map(sidecar::SidecarDb::from_source).transpose()?,
        })
    }

    /// No typed stores: a project whose `.brokkr/results.db` belongs to
    /// something else (litehtml's mechanical database) has no typed history.
    pub(crate) fn absent() -> Self {
        Self {
            results: None,
            sidecar: None,
        }
    }

    pub(crate) fn has_results_db(&self) -> bool {
        self.results.is_some()
    }

    pub(crate) fn has_sidecar_db(&self) -> bool {
        self.sidecar.is_some()
    }

    pub(crate) fn results_db(&self) -> Option<&ResultsDb> {
        self.results.as_ref()
    }

    pub(crate) fn query_sidecar_run_info(
        &self,
        id: &RunId,
    ) -> Result<Option<sidecar::RunInfo>, DevError> {
        let Some(mut info) = self.sidecar_required()?.query_run_info_for(id)? else {
            return Ok(None);
        };
        // For ordinary stored measurements, results.db owns the command
        // identity. sidecar_meta.command remains a fallback for sidecar-only
        // dirty/failed runs and for historical rows whose result was removed.
        if let Some(results) = &self.results
            && let Some(command) = results.command_for_uuid(id)?
        {
            info.command = Some(command);
        }
        Ok(Some(info))
    }

    pub(crate) fn query_sidecar_meta(&self, id: &RunId) -> Result<(usize, usize), DevError> {
        self.sidecar_required()?.query_meta_for(id)
    }

    pub(crate) fn query_sidecar_truncated_runs(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<Option<i64>>, DevError> {
        self.sidecar_required()?
            .query_truncated_runs_for(id, run_idx)
    }

    pub(crate) fn query_sidecar_clock_outliers(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<(usize, crate::sidecar::ClockOutliers)>, DevError> {
        self.sidecar_required()?
            .query_clock_outliers_for(id, run_idx)
    }

    pub(crate) fn query_sidecar_samples(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::Sample>, DevError> {
        self.sidecar_required()?.query_samples_for(id, run_idx)
    }

    pub(crate) fn query_sidecar_markers(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::Marker>, DevError> {
        self.sidecar_required()?.query_markers_for(id, run_idx)
    }

    pub(crate) fn query_sidecar_counters(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::Counter>, DevError> {
        self.sidecar_required()?.query_counters_for(id, run_idx)
    }

    pub(crate) fn query_sidecar_calls(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::CallSpan>, DevError> {
        self.sidecar_required()?.query_calls_for(id, run_idx)
    }

    pub(crate) fn query_sidecar_sink_ends(
        &self,
        id: &RunId,
        run_idx: Option<usize>,
    ) -> Result<Vec<crate::sidecar::StoredSinkEnd>, DevError> {
        self.sidecar_required()?.query_sink_ends_for(id, run_idx)
    }

    /// Resolve a UUID or latest-key alias against the union of both stores.
    /// Candidate UUIDs are deduplicated when a run appears in both files.
    pub(crate) fn resolve(&self, run_ref: RunRef<'_>) -> Result<Resolved, DevError> {
        match run_ref {
            RunRef::Uuid(prefix) => {
                super::like::require_prefix(prefix, "uuid")?;
                let prefix = self.resolve_latest(prefix)?;
                super::like::require_prefix(&prefix, "uuid")?;
                let candidates = self.uuids_matching_prefix(&prefix)?;
                let resolution = match candidates.len() {
                    0 => Resolved::Missing,
                    1 => Resolved::One(candidates[0].clone()),
                    _ => Resolved::Ambiguous(candidates),
                };
                Ok(resolution)
            }
        }
    }

    /// Select every run matching a UUID or commit prefix across both stores.
    /// This is intentionally uncapped: callers that delete or audit a set of
    /// runs must never operate on a silently truncated selection.
    pub(crate) fn select_runs(&self, selector: RunSelector<'_>) -> Result<Vec<RunId>, DevError> {
        let candidates = match selector {
            RunSelector::Uuid(prefix) => {
                super::like::require_prefix(prefix, "uuid")?;
                let prefix = self.resolve_latest(prefix)?;
                super::like::require_prefix(&prefix, "uuid")?;
                self.uuids_matching_prefix(&prefix)?
            }
            RunSelector::Commit(prefix) => {
                super::like::require_prefix(prefix, "commit")?;
                let mut ids = BTreeSet::new();
                if let Some(results) = &self.results {
                    ids.extend(results.uuids_matching_commit_prefix(prefix)?);
                }
                if let Some(sidecar) = &self.sidecar {
                    ids.extend(sidecar.uuids_matching_commit_prefix(prefix)?);
                }
                ids.into_iter().map(RunId::new).collect()
            }
        };
        Ok(candidates)
    }

    /// Query rows for already selected identities. Returns the omitted row
    /// count after applying `filter.limit`, so UUID views can disclose the cap.
    pub(crate) fn query_results(
        &self,
        console: &ConsoleSession,
        ids: &[RunId],
        filter: &QueryFilter,
    ) -> Result<(Vec<StoredRow>, usize), DevError> {
        match &self.results {
            Some(results) => results.query_by_run_ids(console, ids, filter),
            None => Ok((Vec::new(), 0)),
        }
    }

    pub(crate) fn has_result(&self, id: &RunId) -> Result<bool, DevError> {
        match &self.results {
            Some(results) => results.has_uuid(id.as_str()),
            None => Ok(false),
        }
    }

    pub(crate) fn result_preview(
        &self,
        console: &ConsoleSession,
        id: &RunId,
    ) -> Result<Option<StoredRow>, DevError> {
        let Some(results) = &self.results else {
            return Ok(None);
        };
        let filter = QueryFilter {
            limit: 1,
            ..QueryFilter::default()
        };
        let (mut rows, _) = results.query_by_run_ids(console, std::slice::from_ref(id), &filter)?;
        Ok(rows.pop())
    }

    pub(crate) fn has_sidecar_data(&self, id: &RunId) -> Result<bool, DevError> {
        match &self.sidecar {
            Some(sidecar) => sidecar.has_data_for(id),
            None => Ok(false),
        }
    }

    fn resolve_latest(&self, value: &str) -> Result<String, DevError> {
        match &self.sidecar {
            Some(sidecar) => sidecar.resolve_latest(value),
            None => Ok(value.to_owned()),
        }
    }

    fn sidecar_required(&self) -> Result<&sidecar::SidecarDb, DevError> {
        self.sidecar
            .as_ref()
            .ok_or_else(|| DevError::Config("sidecar database is not available".into()))
    }

    fn uuids_matching_prefix(&self, prefix: &str) -> Result<Vec<RunId>, DevError> {
        let mut ids = BTreeSet::new();
        if let Some(results) = &self.results {
            ids.extend(results.uuids_matching_prefix(prefix)?);
        }
        if let Some(sidecar) = &self.sidecar {
            ids.extend(sidecar.uuids_matching_prefix(prefix)?);
        }
        Ok(ids.into_iter().map(RunId::new).collect())
    }
}

/// An authorized writer can recover a hot SQLite journal before previewing.
/// Opening read-only would fail if an interrupted commit needs rollback.
pub(crate) fn recover(results_path: &Path, sidecar_path: &Path) -> Result<(), DevError> {
    for path in [results_path, sidecar_path] {
        if let Some(writable) = store::Writable::existing(path)? {
            store::pin(writable.connection())?;
        }
    }
    Ok(())
}

/// Delete the full selection in one transaction. SQLite uses a durable
/// super-journal for multiple on-disk databases in rollback journal mode.
pub(crate) fn delete_runs(
    results_path: &Path,
    sidecar_path: &Path,
    ids: &[RunId],
) -> Result<DeleteCounts, DevError> {
    let results = store::Writable::existing(results_path)?
        .map(ResultsDb::prepare_for_delete)
        .transpose()?;
    let sidecar = store::Writable::existing(sidecar_path)?
        .map(sidecar::SidecarDb::prepare_for_delete)
        .transpose()?;
    let (conn, have_results, profile_schema) = match (results, sidecar) {
        (Some(results), Some(sidecar)) => {
            drop(sidecar);
            store::attach(&results, sidecar_path, "profile", "rw")?;
            let profile = "profile";
            store::set_journal_mode(&results, Some(profile), "DELETE")?;
            (results, true, Some("profile"))
        }
        (Some(results), None) => (results, true, None),
        (None, Some(sidecar)) => (sidecar, false, Some("main")),
        (None, None) => {
            return Ok(DeleteCounts {
                results_rows: 0,
                sidecar_sessions: 0,
            });
        }
    };
    conn.pragma_update(Some("main"), "synchronous", "FULL")?;
    if profile_schema == Some("profile") {
        conn.pragma_update(Some("profile"), "synchronous", "FULL")?;
    }

    store::transaction(&conn, "BEGIN IMMEDIATE", |conn| {
        require_rollback_journal(conn, "main")?;
        if profile_schema == Some("profile") {
            require_rollback_journal(conn, "profile")?;
        }
        let results_children = if have_results {
            write::legacy_result_children(conn)?
        } else {
            Vec::new()
        };
        let profile_tables = profile_schema
            .map(|schema| sidecar::owned_tables(conn, schema))
            .transpose()?;
        let mut counts = DeleteCounts {
            results_rows: 0,
            sidecar_sessions: 0,
        };
        for id in ids {
            if have_results {
                counts.results_rows += write::delete_result(conn, &results_children, id)?;
            }
            if let Some(tables) = &profile_tables {
                counts.sidecar_sessions += sidecar::delete_session(conn, tables, id)?;
            }
        }
        Ok(counts)
    })
}

fn require_rollback_journal(conn: &Connection, database: &str) -> Result<(), DevError> {
    let mode: String = conn.pragma_query_value(Some(database), "journal_mode", |row| row.get(0))?;
    if mode.eq_ignore_ascii_case("delete") {
        Ok(())
    } else {
        Err(DevError::Database(format!(
            "deletion requires DELETE journaling, found {mode}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::RunRowBuilder;

    #[test]
    fn a_failed_delete_rolls_back_both_files_and_the_entire_selection() -> Result<(), DevError> {
        let root = crate::test_scratch::SCRATCH.dir("run-store", "atomic_delete");
        let results_path = root.join("results.db");
        let sidecar_path = root.join("profile #?.db");
        let results = ResultsDb::open(&results_path)?;
        let sidecar = sidecar::SidecarDb::open(&sidecar_path)?;
        let row = RunRowBuilder::new().build();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let (uuid, _) = results.insert(&row)?;
            sidecar.conn().execute(
                "INSERT INTO sidecar_meta (result_uuid) VALUES (?1)",
                [&uuid],
            )?;
            ids.push(RunId::new(uuid));
        }
        sidecar.conn().execute(
            "INSERT INTO sidecar_latest VALUES ('dirty', ?1)",
            [ids[1].as_str()],
        )?;
        sidecar.conn().execute_batch(&format!(
            "CREATE TRIGGER stop_delete BEFORE DELETE ON sidecar_meta
             WHEN old.result_uuid = '{}' BEGIN SELECT RAISE(ABORT, 'test delete failure'); END",
            ids[1].as_str(),
        ))?;
        // Exercise the conversion of historical WAL files before ATTACH.
        store::set_journal_mode(&results.conn, None, "WAL")?;
        store::set_journal_mode(sidecar.conn(), None, "WAL")?;
        drop(results);
        drop(sidecar);

        let error = delete_runs(&results_path, &sidecar_path, &ids).err();
        assert!(error.is_some_and(|error| error.to_string().contains("test delete failure")));
        let reader = RunStore::open_read_only(&results_path, &sidecar_path)?;
        for id in &ids {
            assert!(reader.has_result(id)?);
            assert!(reader.has_sidecar_data(id)?);
        }
        assert!(
            matches!(reader.resolve(RunRef::Uuid("dirty"))?, Resolved::One(id) if id == ids[1])
        );
        drop(reader);

        Connection::open(&sidecar_path)?.execute_batch("DROP TRIGGER stop_delete")?;
        let count = delete_runs(&results_path, &sidecar_path, &ids)?;
        assert_eq!((count.results_rows, count.sidecar_sessions), (2, 2));
        let reader = RunStore::open_read_only(&results_path, &sidecar_path)?;
        for id in &ids {
            assert!(!reader.has_result(id)?);
            assert!(!reader.has_sidecar_data(id)?);
        }
        assert!(matches!(
            reader.resolve(RunRef::Uuid("dirty"))?,
            Resolved::Missing
        ));
        Ok(())
    }

    #[test]
    fn a_plausible_version_does_not_authorize_a_foreign_file() -> Result<(), DevError> {
        let root = crate::test_scratch::SCRATCH.dir("run-store", "foreign_file");
        let results_path = root.join("results.db");
        let sidecar_path = root.join("sidecar.db");
        let conn = Connection::open(&results_path)?;
        conn.execute_batch("CREATE TABLE runs (id INTEGER); PRAGMA user_version = 2")?;
        drop(conn);
        let before = std::fs::read(&results_path)?;

        assert!(
            matches!(RunStore::open_read_only(&results_path, &sidecar_path),
            Err(DevError::Database(message)) if message.contains("unrecognized schema"))
        );
        assert!(matches!(delete_runs(&results_path, &sidecar_path, &[]),
            Err(DevError::Database(message)) if message.contains("unrecognized schema")));
        assert_eq!(std::fs::read(&results_path)?, before);
        assert!(!sidecar_path.try_exists()?);
        Ok(())
    }
}
