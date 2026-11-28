//! Visual baseline approval: `brokkr approve` for litehtml and sluggrs.
use std::collections::HashSet;
use std::path::Path;

use crate::visual::engine::{self, SubjectItem};
use crate::{config::project_config::ProjectConfig, error::DevError, litehtml, sluggrs};

fn approval_items<'a, T: SubjectItem>(
    configured: &'a [T],
    ids: &[String],
    all: bool,
) -> Result<Vec<&'a T>, DevError> {
    if all {
        return Ok(configured.iter().collect());
    }
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for id in ids {
        let item = engine::resolve_prefix(configured, id)?;
        if seen.insert(item.id()) {
            selected.push(item);
        }
    }
    Ok(selected)
}

pub(crate) fn cmd_approve(
    project_config: &ProjectConfig,
    project_root: &Path,
    build_root: &Path,
    included_config_files: &[std::path::PathBuf],
    fixture: &[String],
    all: bool,
) -> Result<(), DevError> {
    // Dispatch has already applied the shared command visibility policy;
    // this match selects the visual backend from its typed project config.
    match project_config {
        ProjectConfig::Litehtml(cfg) => {
            // The backend still validates and writes each fixture in turn.
            // Validate the complete selection before sending it any writes.
            let fixtures = approval_items(&cfg.fixtures, fixture, all)?;
            let total = fixtures.len();
            for (published, item) in fixtures.into_iter().enumerate() {
                litehtml::cmd::approve(
                    project_root,
                    build_root,
                    included_config_files,
                    cfg,
                    item.id(),
                )
                .inspect_err(|_| {
                    engine::report_partial_approval("litehtml", item.id(), published, total);
                })?;
            }
            Ok(())
        }
        ProjectConfig::Sluggrs(cfg) => {
            let snapshots = approval_items(&cfg.snapshots, fixture, all)?;
            sluggrs::cmd::approve(
                project_root,
                build_root,
                included_config_files,
                cfg,
                &snapshots,
            )
        }
        _ => Err(DevError::Internal(
            "approve received a non-visual project config after command visibility gating".into(),
        )),
    }
}
