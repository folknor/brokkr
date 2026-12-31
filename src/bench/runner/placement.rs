//! Resolve iteration scratch paths and keep them outside project state.

use super::host;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::project::Detection;
use std::path::{Path, PathBuf};

/// Where this host's iterations make their directories:
/// `<scratch>/bench-iterations`, on the drive the typed commands write to.
/// Check for collisions with the project state root before returning the
/// configured spelling.
/// The preflight or build can still prepare the directory, so obstacles
/// that prevent resolving its location are left to the normal warning.
pub(super) fn iteration_container(
    console: &ConsoleSession,
    detection: &Detection,
    hostname: &str,
) -> Result<PathBuf, DevError> {
    let root = detection.project_root.as_path();
    let scratch = crate::config::resolve_paths(&detection.config, hostname, root).scratch_dir;
    let container = crate::clean::layout::bench_iterations_container(&scratch);
    check_iteration_placement(root, &container)?;
    if let Some(obstacle) = host::container_obstacle(&container) {
        console.warn(&obstacle);
    }
    Ok(container)
}

pub(super) fn check_iteration_placement(root: &Path, container: &Path) -> Result<(), DevError> {
    let folded_container = fold(container);
    let state = crate::clean::layout::ProjectState::new(root);
    let folded_state = fold(state.root());
    if let Some(resolved) = resolve_placement(container)
        && let Some(state_root) = resolve_placement(state.root())
        && resolved.starts_with(&state_root)
        && resolved != crate::clean::layout::bench_iterations_container(&state_root)
    {
        return Err(DevError::Config(format!(
            "bench iterations at {} would be inside brokkr's state root {}: point scratch \
             outside that root or at {} itself",
            crate::output::path(&resolved),
            crate::output::path(&state_root),
            crate::output::path(&state_root)
        )));
    }
    // At the state root's own container, every directory from the root down
    // must be real, as for brokkr's other stores there: a linked root or
    // `bench-iterations` would put leases and their deletions in another tree.
    // The folded spelling is the one checked, so an alias such as
    // `.brokkr/alias -> .` is caught on the way rather than resolved past.
    if folded_container.starts_with(&folded_state)
        && let Err(e) = crate::clean::layout::ProjectState::existing_store_dir_under(
            &folded_state,
            &folded_container,
        )
    {
        return Err(DevError::Config(format!(
            "scratch puts bench iterations in brokkr's state root, but {e}"
        )));
    }
    // And the spelling admission opens: through `.brokkr/alias/..` the folded
    // path is real while the opened one goes wherever `alias` leads.
    if let Ok(rest) = container.strip_prefix(state.root()) {
        let mut walked = state.root().to_path_buf();
        for component in std::iter::once(None).chain(rest.components().map(Some)) {
            if let Some(component) = component {
                walked.push(component);
            }
            if std::fs::symlink_metadata(&walked).is_ok_and(|meta| meta.is_symlink()) {
                return Err(DevError::Config(format!(
                    "scratch passes through {}, a symlink inside brokkr's \
                     state root: brokkr state directories must be real directories",
                    crate::output::path(&walked)
                )));
            }
        }
    }
    Ok(())
}

/// Follow each existing symlink before processing a later `..`. Treat
/// missing names as directories that can be created. An inaccessible path,
/// non-directory, or dangling symlink leaves placement unknown.
fn resolve_placement(path: &Path) -> Option<PathBuf> {
    use std::io::ErrorKind::NotFound;
    use std::path::Component;

    let mut resolved = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::fs::canonicalize(".").ok()?
    };
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                match resolved.symlink_metadata() {
                    Ok(meta) if meta.is_symlink() => {
                        resolved = resolved.canonicalize().ok()?;
                        if !resolved.is_dir() {
                            return None;
                        }
                    }
                    Ok(meta) if meta.is_dir() => {}
                    Err(error) if error.kind() == NotFound => {}
                    _ => return None,
                }
            }
            root => resolved.push(root),
        }
    }
    Some(resolved)
}

/// `path` with `.` and `..` folded lexically.
fn fold(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other),
        }
    }
    folded
}
