//! Implementation of the `results` command: query this project's
//! script-bench runs in the bench store (the configured results server,
//! else the per-user `bench.db`) through `bench::results`.
//! Report values go to stdout. Notices such as empty matches go through the
//! console and use stderr in this command.

use crate::output::ConsoleSession;

use crate::bench::results::{BenchReader, Found, Lookup};
use crate::config::DevConfig;
use crate::error::DevError;
use crate::request::{ResultsQuery, ResultsView, require_prefix};

fn validate_operands(q: &ResultsQuery) -> Result<(), DevError> {
    match &q.view {
        ResultsView::Uuid { prefix } => require_prefix(prefix, "uuid")?,
        ResultsView::Invocation { prefix, .. } => require_prefix(prefix, "invocation")?,
        ResultsView::Compare { commits: (a, b) } => {
            require_prefix(a, "commit")?;
            require_prefix(b, "commit")?;
        }
        ResultsView::Table => {}
    }
    if let Some(commit) = &q.filter.commit {
        require_prefix(commit, "commit")?;
    }
    Ok(())
}

pub(crate) fn cmd_results(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    q: &ResultsQuery,
) -> Result<(), DevError> {
    validate_operands(q)?;
    // A store that exists but cannot be read, or a server that cannot be
    // reached, fails the command: an unanswerable query is not an empty
    // answer.
    let bench = BenchReader::open(&q.project, dev_config.results_server.as_ref())?;
    if let ResultsView::Invocation { prefix, metric } = &q.view {
        return show_invocation(console, bench.as_ref(), prefix, metric.as_deref());
    }
    let Some(bench) = bench else {
        match &q.view {
            ResultsView::Uuid { .. } => console.result_msg("no matching results"),
            ResultsView::Compare { .. } => console.try_data_stdout("(no results)")?,
            ResultsView::Table | ResultsView::Invocation { .. } => {
                console.result_msg("no results yet (run a benchmark first)");
            }
        }
        return Ok(());
    };
    // UUID lookups have their own empty answer. Probe for an empty project
    // only when listing.
    if matches!(&q.view, ResultsView::Table) && !bench.has_runs()? {
        console.result_msg("no results yet (run a benchmark first)");
        return Ok(());
    }

    match &q.view {
        ResultsView::Uuid { prefix } => {
            show_uuid(console, &bench.lookup(prefix, &q.filter)?, q.top)?;
        }
        ResultsView::Compare {
            commits: (commit_a, commit_b),
        } => {
            let comparison = bench.compare_sides(commit_a, commit_b, &q.filter)?;
            console.try_data_stdout(&crate::bench::results::format_compare(
                commit_a,
                commit_b,
                &comparison,
                q.top,
            ))?;
        }
        ResultsView::Invocation { .. } => {}
        ResultsView::Table => show_table(console, &bench.table(&q.filter)?)?,
    }
    Ok(())
}

/// `results UUID --json`: one script-bench run as JSON on stdout.
pub(crate) fn cmd_results_json(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    project: &str,
    prefix: &str,
) -> Result<(), DevError> {
    require_prefix(prefix, "uuid")?;
    let Some(bench) = BenchReader::open(project, dev_config.results_server.as_ref())? else {
        return Err(DevError::Usage(format!(
            "no script-bench run of this project starts with {prefix}: there is no bench store"
        )));
    };
    console.try_data_stdout(&crate::bench::results::run_json(&bench, prefix)?)?;
    Ok(())
}

/// `--invocation ID`: one `--rounds` invocation's summary.
fn show_invocation(
    console: &ConsoleSession,
    bench: Option<&BenchReader>,
    prefix: &str,
    metric: Option<&str>,
) -> Result<(), DevError> {
    match bench {
        Some(bench) => console.try_data_stdout(&crate::bench::results::format_rounds(
            prefix,
            &bench.invocation(prefix, metric)?,
        ))?,
        None => console.try_data_stdout(&format!(
            "no --rounds invocation of this project starts with {prefix}"
        ))?,
    }
    Ok(())
}

/// The table view.
fn show_table(
    console: &ConsoleSession,
    listing: &crate::bench::results::Listing,
) -> Result<(), DevError> {
    if !listing.runs.is_empty() {
        console.try_data_stdout(&crate::bench::results::format_table(
            &listing.runs,
            &listing.marks,
            &listing.ids,
        ))?;
    }
    if listing.omitted > 0 {
        let more = if listing.runs.is_empty() { "" } else { " more" };
        console.result_msg(&format!(
            "{}{more} matching script-bench run(s) not shown - raise --limit",
            listing.omitted
        ));
    } else if listing.runs.is_empty() {
        console.result_msg("no matching results");
    }
    Ok(())
}

/// A uuid lookup: one run's block when the prefix named exactly one run,
/// the table otherwise.
fn show_uuid(console: &ConsoleSession, lookup: &Lookup, top: usize) -> Result<(), DevError> {
    let shown = match &lookup.found {
        Found::One(run) => {
            console.try_data_stdout(&crate::bench::results::format_single(
                run,
                &lookup.marks,
                &lookup.ids,
                top,
            ))?;
            true
        }
        Found::Listed(runs) if !runs.is_empty() => {
            console.try_data_stdout(&crate::bench::results::format_table(
                runs,
                &lookup.marks,
                &lookup.ids,
            ))?;
            true
        }
        Found::Listed(_) => false,
    };
    if lookup.omitted > 0 {
        let more = if shown { " more" } else { "" };
        console.result_msg(&format!(
            "{}{more} matching script-bench run(s) not shown - raise --limit",
            lookup.omitted
        ));
    }
    let found = shown || lookup.omitted > 0;
    if !found && lookup.elsewhere.is_empty() {
        console.result_msg("no matching results");
    }
    for (uuid, project) in &lookup.elsewhere {
        console.result_msg(&format!(
            "script-bench run {uuid} belongs to project {project}; `brokkr results` shows the current project's runs"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ResultsQuery, ResultsView, validate_operands};

    #[test]
    fn empty_operands_fail_before_opening_a_store() {
        let mut query = ResultsQuery {
            project: "pbfhogg".into(),
            view: ResultsView::Table,
            filter: Default::default(),
            top: 10,
        };
        for view in [
            ResultsView::Uuid {
                prefix: String::new(),
            },
            ResultsView::Invocation {
                prefix: String::new(),
                metric: None,
            },
            ResultsView::Compare {
                commits: ("a".into(), String::new()),
            },
        ] {
            query.view = view;
            assert!(validate_operands(&query).is_err());
        }
        query.view = ResultsView::Table;
        query.filter.commit = Some(String::new());
        assert!(validate_operands(&query).is_err());
    }
}
