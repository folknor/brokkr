//! The script-bench table: one line per run, newest first.

use super::{display_bench, hidden_by, ms, params_summary, summary_commit, timestamp, verdict};
use crate::bench::run_ids::RunIds;
use brokkr_bench_store::{MarkView, RunOutcome, RunSummary};

brokkr_policy::declare! {
    pub(crate) RESULT_TABLE_POLICIES in "src/bench/results/table.rs" {
        /// Widest a params or env cell grows before it is cut with `...`.
        const CELL_MAX: Chars(usize) = 40;
        "Bench results cell width";
    }
}

fn cut(text: String) -> String {
    if text.chars().count() <= CELL_MAX {
        return text;
    }
    let mut out: String = text.chars().take(CELL_MAX - 3).collect();
    out.push_str("...");
    out
}

/// A run's result cell: the best wall, or the outcome of a run without one.
fn result_cell(run: &RunSummary) -> String {
    match (&run.outcome, &run.result) {
        (RunOutcome::Completed, Some(result)) => ms(result.wall_us),
        (RunOutcome::Completed, None) => "completed".to_owned(),
        (RunOutcome::Failed { .. }, _) => "failed".to_owned(),
        (RunOutcome::Interrupted, _) => "interrupted".to_owned(),
    }
}

fn env_cell(run: &RunSummary) -> String {
    let env = &run.captured_env;
    cut(env
        .iter()
        .map(|(k, v)| format!("{}={}", super::one_line(k), super::one_line(v)))
        .collect::<Vec<_>>()
        .join(","))
}

/// Render runs as an aligned table, resolved against `marks`, the marks
/// they were selected under. The verdict, env and hidden columns appear only
/// when some row has a verdict other than nil, a captured variable, or a
/// mark hiding it.
pub(crate) fn format_table(runs: &[RunSummary], marks: &MarkView, ids: &RunIds) -> String {
    let hidden = |run: &RunSummary| {
        hidden_by(marks, &run.uuid, &run.bench)
            .iter()
            .map(|(kind, _)| *kind)
            .collect::<Vec<_>>()
            .join(",")
    };
    let with_hidden = runs.iter().any(|r| !hidden(r).is_empty());
    let with_verdict = runs
        .iter()
        .any(|r| r.result.as_ref().is_some_and(|r| r.verdict.is_some()));
    let with_env = runs.iter().any(|r| !r.captured_env.is_empty());
    let mut header = vec!["uuid", "timestamp", "commit", "bench", "result", "params"];
    if with_verdict {
        header.push("verdict");
    }
    if with_env {
        header.push("env");
    }
    if with_hidden {
        header.push("hidden");
    }
    let mut rows: Vec<Vec<String>> = vec![header.iter().map(|h| (*h).to_owned()).collect()];
    for run in runs {
        let mut row = vec![
            ids.short(&run.uuid).to_owned(),
            timestamp(run.started_unix_ms),
            summary_commit(run),
            display_bench(marks, &run.bench),
            result_cell(run),
            cut(params_summary(&run.params)),
        ];
        if with_verdict {
            row.push(
                run.result
                    .as_ref()
                    .map_or_else(String::new, |r| verdict(r.verdict.as_ref())),
            );
        }
        if with_env {
            row.push(env_cell(run));
        }
        if with_hidden {
            row.push(hidden(run));
        }
        rows.push(row);
    }
    let columns = rows[0].len();
    let widths: Vec<usize> = (0..columns)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    // The result column is right-aligned, as walls are in every view.
    let result_column = 4;
    rows.iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(c, cell)| {
                    let pad = widths[c].saturating_sub(cell.chars().count());
                    if c == result_column {
                        format!("{}{cell}", " ".repeat(pad))
                    } else if c + 1 == columns {
                        cell.clone()
                    } else {
                        format!("{cell}{}", " ".repeat(pad))
                    }
                })
                .collect();
            cells.join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
