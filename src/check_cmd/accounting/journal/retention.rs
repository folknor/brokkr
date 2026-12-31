//! Measure retained accounting runs and reserve room for the opening run.

use std::io;
use std::path::Path;

use super::{ACCOUNTING_BYTES_KEPT, ACCOUNTING_RUN_BYTES, WATCHDOG_FILE, is_run_id};
use crate::error::DevError;
use crate::output;

/// The wall-clock milliseconds a run id starts with.
pub(super) fn run_id_millis(name: &str) -> u128 {
    name.split_once('-')
        .and_then(|(ms, _)| ms.parse::<u128>().ok())
        .unwrap_or(0)
}

/// Which runs retention removes, with a slot reserved for the opening run.
#[cfg(test)]
pub(in crate::check_cmd::accounting) fn runs_to_prune(
    names: &[String],
    opening: &str,
    keep: usize,
) -> Vec<String> {
    select_accounting_prune(
        &names
            .iter()
            .map(|name| (name.clone(), 0))
            .collect::<Vec<_>>(),
        opening,
        keep,
        u64::MAX,
    )
}

pub(super) fn select_accounting_prune(
    runs: &[(String, u64)],
    opening: &str,
    keep: usize,
    mut bytes_left: u64,
) -> Vec<String> {
    let mut ordered: Vec<_> = runs.iter().collect();
    ordered.sort_unstable_by_key(|&(name, _)| std::cmp::Reverse((run_id_millis(name), name)));
    let mut slots = keep.saturating_sub(usize::from(runs.iter().any(|(name, _)| name == opening)));
    ordered
        .into_iter()
        .filter_map(|(name, bytes)| {
            if name == opening {
                return None;
            }
            if slots == 0 || *bytes > bytes_left {
                return Some(name.clone());
            }
            slots -= 1;
            bytes_left -= *bytes;
            None
        })
        .collect()
}

/// Measure the files brokkr can write in a run directory, including a plan
/// staging file left by a killed writer. Ignore non-files and foreign names.
fn accounting_run_bytes(dir: &Path) -> io::Result<u64> {
    let mut bytes = 0_u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| {
            matches!(name, "plan.json" | "journal.jsonl" | WATCHDOG_FILE)
                || name.starts_with(".plan.json.tmp-")
        }) && entry.file_type()?.is_file()
        {
            bytes = bytes.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(bytes)
}

/// Prune older accounting runs under the brokkr lock. Leave space for the
/// current run's full allowance and report any inspection or removal failure.
pub(in crate::check_cmd::accounting) fn prune_accounting_runs(
    base: &Path,
    opening: &str,
    keep: usize,
) -> Vec<String> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) => return vec![format!("could not list {}: {e}", output::path(base))],
    };
    let mut failures = Vec::new();
    let mut runs = Vec::new();
    for entry in entries {
        let run = (|| -> Result<_, DevError> {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| is_run_id(name)) else {
                return Ok(None);
            };
            if !entry.file_type()?.is_dir() {
                return Ok(None);
            }
            let bytes = if name == opening {
                0
            } else {
                let path = entry.path();
                accounting_run_bytes(&path)
                    .map_err(|e| DevError::io_at("cannot size accounting run", &path, e))?
            };
            Ok(Some((name.to_owned(), bytes)))
        })();
        match run {
            Ok(Some(run)) => runs.push(run),
            Ok(None) => {}
            Err(e) => failures.push(format!(
                "could not inspect an accounting run in {}: {e}",
                output::path(base)
            )),
        }
    }
    let budget = ACCOUNTING_BYTES_KEPT - ACCOUNTING_RUN_BYTES;
    for name in select_accounting_prune(&runs, opening, keep, budget) {
        let path = base.join(name);
        if let Err(e) = std::fs::remove_dir_all(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            failures.push(format!("could not prune {}: {e}", output::path(&path)));
        }
    }
    failures
}
