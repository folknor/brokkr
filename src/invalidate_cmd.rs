//! Implementation of the `invalidate` command - hard-delete benchmark results
//! and their sidecar profile data by UUID prefix or commit prefix, through
//! `db::RunStore`. An empty prefix is refused; without `--force` both stores
//! are opened read-only and the deletion is only previewed.

use crate::output::ConsoleSession;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::clean::layout::ProjectState;

use crate::db::paths::{results_db_path, sidecar_db_path};
use crate::db::{self, RunId, RunSelector, RunStore};
use crate::error::DevError;

pub(crate) fn cmd_invalidate(
    console: &ConsoleSession,
    project_root: &Path,
    uuid_prefix: Option<&str>,
    commit_prefix: Option<&str>,
    force: bool,
) -> Result<(), DevError> {
    // An empty prefix is `LIKE '%'` - every row in both databases, which
    // `brokkr invalidate "" -f` used to delete. Refused before anything opens.
    if let Some(uuid) = uuid_prefix {
        db::like::require_prefix(uuid, "uuid")?;
    }
    if let Some(commit) = commit_prefix {
        db::like::require_prefix(commit, "commit")?;
    }

    // Preview reads older schemas through private snapshots. Only an explicit
    // `--force` reopens the source files for deletion.
    let (results_path, sidecar_path) =
        (results_db_path(project_root), sidecar_db_path(project_root));
    let state = ProjectState::new(project_root);
    let check_write_paths = || typed_write_paths(&state, [&results_path, &sidecar_path]);
    let open = || RunStore::open_read_only(&results_path, &sidecar_path);
    let store = match open() {
        Err(DevError::Sqlite(ref error))
            if force
                && matches!(
                    error.as_ref(),
                    rusqlite::Error::SqliteFailure(code, _) if code.extended_code.get() == rusqlite::ffi::SQLITE_READONLY_ROLLBACK
                ) =>
        {
            check_write_paths()?;
            db::recover(&results_path, &sidecar_path)?;
            open()?
        }
        result => result?,
    };
    if !store.has_results_db() && !store.has_sidecar_db() {
        console.result_msg("no results.db or sidecar.db found - nothing to invalidate");
        return Ok(());
    }

    let (selector, descriptor) = match (uuid_prefix, commit_prefix) {
        (Some(uuid), _) => (RunSelector::Uuid(uuid), format!("uuid prefix '{uuid}'")),
        (None, Some(commit)) => (
            RunSelector::Commit(commit),
            format!("commit prefix '{commit}'"),
        ),
        // Clap's required_unless_present guarantees one of the two is set.
        (None, None) => {
            return Err(DevError::Config(
                "invalidate: supply a UUID prefix or --commit <hash>".into(),
            ));
        }
    };

    let targets = store.select_runs(selector)?;
    if targets.is_empty() {
        console.result_msg(&format!("no matching rows for {descriptor}"));
        return Ok(());
    }

    preview(console, &targets, &store, &descriptor)?;
    if !force {
        console.result_msg("dry-run - re-run with -f / --force to delete");
        return Ok(());
    }

    drop(store);
    check_write_paths()?;
    let deleted = db::delete_runs(&results_path, &sidecar_path, &targets)?;
    let results_removed = deleted.results_rows;
    let sidecar_sessions_removed = deleted.sidecar_sessions;
    console.result_msg(&format!(
        "deleted {results_removed} results row(s), {sidecar_sessions_removed} sidecar session(s)",
    ));
    Ok(())
}

/// Check both destinations before recovery or migration can write either.
fn typed_write_paths(state: &ProjectState, paths: [&Path; 2]) -> Result<(), DevError> {
    if !state.existing_store_dir(state.root())? {
        return Ok(());
    }
    for path in paths {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => {}
            Ok(_) => {
                return Err(DevError::Database(format!(
                    "cannot invalidate {}: expected a regular file with one link",
                    crate::output::path(path)
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(DevError::io_at("cannot inspect database", path, e)),
        }
    }
    Ok(())
}

fn preview(
    console: &ConsoleSession,
    ids: &[RunId],
    store: &RunStore,
    descriptor: &str,
) -> Result<(), DevError> {
    console.result_msg(&format!("{} UUID(s) match {descriptor}:", ids.len()));
    for id in ids {
        // Full UUIDs keep colliding short selectors distinguishable.
        let uuid = id.as_str();
        let results_row = store.result_preview(console, id)?;
        let sidecar_present = store.has_sidecar_data(id)?;
        let detail = match results_row {
            Some(row) => {
                let commit = row.commit.to_string();
                format!(
                    "{commit} {} {} (elapsed {})",
                    row.command,
                    if row.mode.is_empty() {
                        "-"
                    } else {
                        row.mode.as_str()
                    },
                    db::format_wall(row.elapsed),
                )
            }
            None => String::from("(sidecar-only, no results row)"),
        };
        let sc_tag = if sidecar_present { " [+sidecar]" } else { "" };
        console.result_msg(&format!("  {uuid}  {detail}{sc_tag}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ProjectState, typed_write_paths};

    #[test]
    fn typed_write_paths_refuse_links_to_another_store() -> std::io::Result<()> {
        let root = crate::test_scratch::SCRATCH.dir("invalidate", "linked_databases");
        let state = ProjectState::new(&root);
        std::fs::create_dir(state.root())?;
        let results = state.results_db();
        let sidecar = state.sidecar_db();
        let other = root.join("other.db");
        std::fs::write(&other, b"other checkout")?;
        let check = || typed_write_paths(&state, [&results, &sidecar]);

        assert!(check().is_ok());
        std::os::unix::fs::symlink(&other, &results)?;
        assert!(check().is_err());
        std::fs::remove_file(&results)?;
        std::fs::write(&results, b"local results")?;
        std::fs::hard_link(&other, &sidecar)?;
        assert!(check().is_err());
        std::fs::remove_file(&sidecar)?;
        std::fs::write(&sidecar, b"local sidecar")?;
        assert!(check().is_ok());
        Ok(())
    }
}
