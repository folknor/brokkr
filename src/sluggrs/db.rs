//! Database adapter for sluggrs' visual snapshot tables.

use crate::clean::layout::ProjectState;
use crate::error::DevError;
use crate::visual::db::{self, DbSubject, SnapshotBaseline, SnapshotRender, VisualDb};
use crate::visual::failure::VisualFailure;
use crate::visual::status::Status;

pub(crate) type RunSummary = db::RunSummary;
pub(crate) type ResultRow = db::ResultRow;

pub(crate) struct SnapshotDb {
    inner: VisualDb,
}

impl SnapshotDb {
    /// Opens sluggrs' versioned visual store, importing legacy snapshot tables
    /// from the state's `results.db` on first open.
    pub fn open(state: &ProjectState) -> Result<Self, DevError> {
        Ok(Self {
            inner: VisualDb::open(state, DbSubject::Sluggrs)?,
        })
    }

    /// Open sluggrs' visual store for queries (`list`, `visual-status`,
    /// `report`). Opens writable only for migration or legacy import.
    pub fn open_read_only(state: &ProjectState) -> Result<Self, DevError> {
        Ok(Self {
            inner: VisualDb::open_read_only(state, DbSubject::Sluggrs)?,
        })
    }

    pub(crate) fn report_selector(&self, run_id: &str) -> String {
        self.inner.report_selector(run_id)
    }

    pub fn insert_run(
        &self,
        run_id: &str,
        commit: &str,
        dirty: bool,
        adapter_name: Option<&str>,
    ) -> Result<(), DevError> {
        self.inner.insert_run(run_id, commit, dirty, adapter_name)
    }

    #[cfg(test)]
    pub fn insert_result(
        &self,
        run_id: &str,
        snapshot_id: &str,
        pixel_diff_pct: Option<f64>,
        status: Status,
    ) -> Result<(), DevError> {
        self.inner
            .insert_result(run_id, snapshot_id, pixel_diff_pct, None, status, None)
    }

    pub fn insert_failure(
        &self,
        run_id: &str,
        snapshot_id: &str,
        failure: &VisualFailure,
    ) -> Result<(), DevError> {
        self.inner.insert_failure(run_id, snapshot_id, failure)
    }

    pub fn insert_render(
        &self,
        run_id: &str,
        snapshot_id: &str,
        score: Option<f64>,
        status: Status,
        render: &SnapshotRender,
        failure: Option<&VisualFailure>,
    ) -> Result<(), DevError> {
        self.inner
            .insert_snapshot_render(run_id, snapshot_id, score, status, render, failure)
    }

    pub fn render(
        &self,
        run_id: &str,
        snapshot_id: &str,
    ) -> Result<Option<SnapshotRender>, DevError> {
        self.inner.snapshot_render(run_id, snapshot_id)
    }

    pub fn baseline(
        &self,
        snapshot_id: &str,
        digest: Option<&str>,
    ) -> Result<SnapshotBaseline, DevError> {
        self.inner.snapshot_baseline(snapshot_id, digest)
    }

    pub fn stage_approval(
        &self,
        snapshot_id: &str,
        previous_digest: Option<&str>,
    ) -> Result<(), DevError> {
        self.inner
            .stage_snapshot_approval(snapshot_id, previous_digest)
    }

    pub fn confirm_approval(&self, snapshot_id: &str) -> Result<(), DevError> {
        self.inner.confirm_snapshot_approval(snapshot_id)
    }

    /// An observed embedded approval is evidence of publication, including
    /// after a failed confirmation or when a PNG arrives through Git.
    pub fn remember_publication(&self, snapshot_id: &str) -> Result<(), DevError> {
        if self.baseline(snapshot_id, None)? == SnapshotBaseline::Missing {
            self.confirm_approval(snapshot_id)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn mark_run_complete(&self, run_id: &str) -> Result<(), DevError> {
        self.inner.mark_run_complete(run_id)
    }

    pub fn finish_run(&self, run_id: &str, dirty: bool) -> Result<(), DevError> {
        self.inner.finish_run(run_id, dirty)
    }

    pub fn report(&self, id: &str) -> Result<db::RunReport, DevError> {
        // Legacy rows have no end marker. Their completion stays unknown.
        self.inner.run_report(id)
    }

    pub fn run_summary(&self, run_id: &str) -> Result<Option<RunSummary>, DevError> {
        self.inner.run_summary(run_id)
    }

    pub fn latest_result_for_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<ResultRow>, DevError> {
        self.inner.latest_result_for_subject(snapshot_id)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn partial_snapshot_runs_do_not_replace_completed_results() {
        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_db", "snapshot_completion");
        let db = SnapshotDb::open(&ProjectState::new(&dir)).unwrap();
        for run in ["finished", "partial"] {
            db.insert_run(run, "commit", false, None).unwrap();
            db.insert_result(run, "snapshot", Some(0.0), Status::Pass)
                .unwrap();
        }
        db.mark_run_complete("finished").unwrap();
        assert_eq!(
            db.latest_result_for_snapshot("snapshot")
                .unwrap()
                .unwrap()
                .run_id,
            "finished"
        );
        db.mark_run_complete("partial").unwrap();
        assert_eq!(
            db.latest_result_for_snapshot("snapshot")
                .unwrap()
                .unwrap()
                .run_id,
            "partial"
        );
    }

    #[test]
    fn render_identity_and_device_are_per_snapshot() {
        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_db", "render_identity");
        let db = SnapshotDb::open(&ProjectState::new(&dir)).unwrap();
        db.insert_run("run", "commit", false, None).unwrap();
        for (id, adapter, backend) in [("a", "GPU A", "Vulkan"), ("b", "GPU B", "Gl")] {
            db.insert_render(
                "run",
                id,
                None,
                Status::NoBaseline,
                &SnapshotRender {
                    output_digest: id.into(),
                    adapter: adapter.into(),
                    backend: backend.into(),
                    input_digest: None,
                },
                None,
            )
            .unwrap();
            let render = db.render("run", id).unwrap().unwrap();
            assert_eq!(render.output_digest, id);
            assert_eq!(render.adapter, adapter);
            assert_eq!(render.backend, backend);
        }
    }

    #[test]
    fn first_publication_tracks_absence_only_after_confirmation() {
        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_db", "snapshot_publication");
        let db = SnapshotDb::open(&ProjectState::new(&dir)).unwrap();
        db.stage_approval("snapshot", None).unwrap();
        assert_eq!(
            db.baseline("snapshot", None).unwrap(),
            SnapshotBaseline::Missing
        );
        assert_eq!(
            db.baseline("snapshot", Some("orphan")).unwrap(),
            SnapshotBaseline::Invalid
        );
        db.confirm_approval("snapshot").unwrap();
        db.stage_approval("snapshot", None).unwrap();
        assert_eq!(
            db.baseline("snapshot", None).unwrap(),
            SnapshotBaseline::Invalid
        );
    }

    #[test]
    fn visual_stores_coexist_with_the_main_results_database() {
        let dir = crate::test_scratch::SCRATCH.dir("sluggrs_db", "separate_visual_stores");
        let state = ProjectState::new(&dir);

        let snapshots = SnapshotDb::open(&state).unwrap();
        snapshots
            .insert_run("sluggrs-run", "commit", false, Some("adapter"))
            .unwrap();
        snapshots
            .insert_result("sluggrs-run", "snapshot", Some(1.0), Status::Pass)
            .unwrap();
        snapshots.mark_run_complete("sluggrs-run").unwrap();
        drop(snapshots);

        let mechanical = crate::litehtml::db::MechanicalDb::open(&state).unwrap();
        mechanical
            .insert_run("litehtml-run", "commit", false)
            .unwrap();
        mechanical
            .insert_result(
                "litehtml-run",
                "fixture",
                Some(2.0),
                Some(98.0),
                Status::Pass,
                None,
            )
            .unwrap();
        mechanical.mark_run_complete("litehtml-run").unwrap();
        mechanical
            .set_approval("fixture", "commit", 2.0, Some(98.0), 800)
            .unwrap();
        drop(mechanical);

        drop(crate::db::ResultsDb::open(&state.results_db()).unwrap());
        // Three stores side by side in one state directory.
        for store in [
            state.results_db(),
            state.litehtml_visual_db(),
            state.sluggrs_visual_db(),
        ] {
            assert!(store.is_file(), "{}", store.display());
        }

        let snapshots = SnapshotDb::open(&state).unwrap();
        assert_eq!(
            snapshots
                .latest_result_for_snapshot("snapshot")
                .unwrap()
                .unwrap()
                .run_id,
            "sluggrs-run"
        );
        drop(snapshots);

        let mechanical = crate::litehtml::db::MechanicalDb::open(&state).unwrap();
        assert_eq!(
            mechanical
                .latest_result_for_fixture("fixture")
                .unwrap()
                .unwrap()
                .run_id,
            "litehtml-run"
        );
        assert_eq!(
            mechanical
                .get_approval("fixture")
                .unwrap()
                .unwrap()
                .subject_id,
            "fixture"
        );
    }
}
