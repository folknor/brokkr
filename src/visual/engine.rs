//! Shared command mechanics for visual subjects.

use crate::output::ConsoleSession;
use std::path::Path;

use crate::clean::layout::ProjectState;
use crate::error::{DevError, EXIT_FAILURE};
use crate::git::{self, GitInfo};

use super::db::RunReport;
use super::status::{Status, StatusTally};

pub(crate) trait SubjectItem {
    const KIND: &'static str;

    fn id(&self) -> &str;
}

/// Resolve an exact subject ID or a unique prefix.
pub(crate) fn resolve_prefix<'a, T: SubjectItem>(
    items: &'a [T],
    id: &str,
) -> Result<&'a T, DevError> {
    if let Some(item) = items.iter().find(|item| item.id() == id) {
        return Ok(item);
    }
    let matches: Vec<_> = items
        .iter()
        .filter(|item| item.id().starts_with(id))
        .collect();
    match matches.len() {
        0 => Err(DevError::Config(format!("{} not found: {id}", T::KIND))),
        1 => Ok(matches[0]),
        _ => {
            let ids = matches
                .iter()
                .map(|item| item.id())
                .collect::<Vec<_>>()
                .join(", ");
            Err(DevError::Config(format!(
                "ambiguous {} prefix '{id}', matches: {ids}",
                T::KIND
            )))
        }
    }
}

pub(crate) trait Subject {
    type Item;
    type Outcome;

    /// Render and score one item according to this subject's reference policy.
    fn run_item(&mut self, item: &Self::Item) -> Result<Self::Outcome, DevError>;
    fn status(outcome: &Self::Outcome) -> Status;
    fn print_result(&mut self, item: &Self::Item, outcome: &Self::Outcome);
    fn finish(&mut self, tally: &StatusTally) -> Result<(), DevError>;

    fn is_unexpected_pass(_outcome: &Self::Outcome) -> bool {
        false
    }
}

pub(crate) fn check_stop() -> Result<(), DevError> {
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    Ok(())
}

/// Execute and present a selected set using the common tally and stop policy.
pub(crate) fn run<S: Subject>(subject: &mut S, items: &[&S::Item]) -> Result<(), DevError> {
    let mut tally = StatusTally::default();
    for item in items {
        check_stop()?;
        let outcome = subject.run_item(*item)?;
        subject.print_result(*item, &outcome);
        tally.record(S::status(&outcome), S::is_unexpected_pass(&outcome));
    }
    check_stop()?;
    subject.finish(&tally)
}

pub(crate) fn format_pct(value: Option<f64>, decimals: usize) -> String {
    match value {
        Some(value) => format!("{value:.decimals$}%"),
        None => "\u{2014}".into(),
    }
}

pub(crate) fn print_result_header(
    subject_label: &str,
    has_element_scores: bool,
    mut emit: impl FnMut(&str),
) {
    if has_element_scores {
        emit(&format!(
            "  {:<25} {:<9} {:<11} {}",
            subject_label, "Pixels", "Elements", "Status",
        ));
        emit(&format!("  {}", "\u{2500}".repeat(60)));
    } else {
        emit(&format!(
            "  {:<25} {:<9} {}",
            subject_label, "Pixels", "Status",
        ));
        emit(&format!("  {}", "\u{2500}".repeat(50)));
    }
}

/// Print shared report metadata and return whether there are rows to print.
pub(crate) fn print_report_header(report: &RunReport, mut emit: impl FnMut(&str)) -> bool {
    use super::db::RunCompletion;

    let Some(summary) = &report.summary else {
        emit("  note: this run has no stored metadata; completion is unknown");
        return true;
    };
    let dirty = if summary.dirty { ", dirty" } else { "" };
    let adapter = summary
        .adapter_name
        .as_ref()
        .map(|adapter| format!(", adapter: {adapter}"))
        .unwrap_or_default();
    emit(&format!(
        "Run {} (commit {}{dirty}{adapter})",
        summary.run_id, summary.commit,
    ));
    match report.completion {
        RunCompletion::Incomplete => {
            emit("  INCOMPLETE RUN: interrupted or aborted before every subject ran");
        }
        RunCompletion::Unknown => {
            emit("  note: this run predates completion tracking; completion is unknown");
        }
        RunCompletion::Complete => {}
    }
    if report.results.is_empty() {
        emit("  No results recorded.");
        return false;
    }
    true
}

pub(crate) fn format_status_row(
    id: &str,
    approved: &str,
    pixel: &str,
    delta: &str,
    status: &str,
    annotation: &str,
) -> String {
    format!("  {id:<25} {approved:<11} {pixel:<11} {delta:<9} {status}{annotation}",)
}

pub(crate) fn collect_clean_approval(
    console: &ConsoleSession,
    subject: &str,
    build_root: &Path,
    included_config_files: &[std::path::PathBuf],
    approved_baseline_root: Option<&Path>,
) -> Result<GitInfo, DevError> {
    let (commit, cleanliness) = git::observe_measurement(
        console,
        build_root,
        included_config_files,
        approved_baseline_root,
    )?;
    match cleanliness {
        git::Cleanliness::Clean => Ok(GitInfo {
            commit,
            is_clean: true,
        }),
        git::Cleanliness::Dirty => Err(DevError::Verify(format!(
            "{subject} approve requires a clean git tree"
        ))),
        git::Cleanliness::Unknown(git::MeasurementUnknown::CheckoutMoved) => {
            Err(DevError::Verify(format!(
                "the checkout moved while checking {subject} approval provenance; retry approval"
            )))
        }
        git::Cleanliness::Unknown(git::MeasurementUnknown::Git(error)) => Err(error),
    }
}

/// Keep results available when we cannot certify that the checkout stayed
/// clean across the build and render. An interruption still aborts the run.
pub(crate) fn visual_checkout_changed(
    console: &ConsoleSession,
    initial: &GitInfo,
    build_root: &Path,
    included_config_files: &[std::path::PathBuf],
    approved_baseline_root: Option<&Path>,
) -> Result<bool, DevError> {
    if !initial.is_clean {
        return Ok(false);
    }
    match git::collect_with_config_paths(
        console,
        build_root,
        included_config_files,
        approved_baseline_root,
    ) {
        Ok(current) => Ok(!current.is_clean || current.commit != initial.commit),
        Err(DevError::Interrupted) => Err(DevError::Interrupted),
        Err(error) => {
            console.detail(&error.to_string());
            Ok(true)
        }
    }
}

pub(crate) fn report_partial_approval(
    console: &ConsoleSession,
    subject: &str,
    id: &str,
    published: usize,
    total: usize,
) {
    if published != 0 {
        console.result_msg(&format!(
            "published {published} of {total} {subject} approvals before '{id}' failed"
        ));
    }
}

/// Refuse to pin an approval to the current commit unless its image came from
/// a clean run of that same commit.
pub(crate) fn validate_approval_origin(
    subject: &str,
    result_run_id: &str,
    run: Option<&super::db::RunSummary>,
    current_commit: &str,
) -> Result<(), DevError> {
    let run = run.ok_or_else(|| {
        DevError::Verify(format!(
            "latest {subject} result has no run metadata; rerun it before approval"
        ))
    })?;
    if run.run_id != result_run_id {
        return Err(DevError::Verify(format!(
            "latest {subject} result points to run {result_run_id}, but its metadata \
             names {}; rerun before approval",
            run.run_id
        )));
    }
    if run.dirty {
        return Err(DevError::Verify(format!(
            "latest {subject} result came from a dirty run; rerun it from a clean \
             checkout before approval"
        )));
    }
    if run.commit != current_commit {
        return Err(DevError::Verify(format!(
            "latest {subject} result was recorded at commit {}, but the current \
             checkout is {current_commit}; rerun before approval",
            run.commit
        )));
    }
    Ok(())
}

/// Open a subject's visual store. The opener is handed the project state,
/// which names the store.
pub(crate) fn open_visual_db<T>(
    project_root: &Path,
    open: impl FnOnce(&ProjectState) -> Result<T, DevError>,
) -> Result<T, DevError> {
    open(&ProjectState::new(project_root))
}

pub(crate) struct SummaryOptions<'a> {
    pub(crate) divider_width: usize,
    pub(crate) show_unexpected_passes: bool,
    pub(crate) no_baseline_hint: Option<&'a str>,
}

pub(crate) fn print_run_summary(
    tally: &StatusTally,
    options: &SummaryOptions<'_>,
    mut emit: impl FnMut(&str),
) -> Result<(), DevError> {
    emit(&format!("  {}", "\u{2500}".repeat(options.divider_width)));
    let failed = tally.count(Status::FailThreshold) + tally.count(Status::Regression);
    let mut parts = vec![
        (tally.ordinary_passes(), "passed"),
        (failed, "failed"),
        (tally.count(Status::ExpectedFail), "expected fail"),
        (tally.count(Status::Error), "error"),
        (tally.count(Status::NoBaseline), "awaiting approval"),
    ];
    if options.show_unexpected_passes {
        parts.push((tally.unexpected_passes(), "unexpected pass"));
    }
    let summary = parts
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect::<Vec<_>>()
        .join(", ");
    emit(&format!("  {summary}"));

    if tally.count(Status::NoBaseline) > 0
        && let Some(hint) = options.no_baseline_hint
    {
        emit(hint);
    }
    if tally.fails_run() {
        // The rows and tally already describe the failure.
        return Err(DevError::ExitCode(EXIT_FAILURE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProcessVerdict;
    use crate::visual::db::RunSummary;

    #[test]
    fn visual_summary_keeps_its_exit_contract() {
        let options = SummaryOptions {
            divider_width: 1,
            show_unexpected_passes: false,
            no_baseline_hint: None,
        };
        for status in [Status::Pass, Status::NoBaseline, Status::ExpectedFail] {
            let mut tally = StatusTally::default();
            tally.record(status, false);
            assert!(print_run_summary(&tally, &options, |_| {}).is_ok());
        }
        for status in [Status::FailThreshold, Status::Regression, Status::Error] {
            let mut tally = StatusTally::default();
            tally.record(status, false);
            let result = print_run_summary(&tally, &options, |_| {});
            let verdict = ProcessVerdict::from_result(&result);
            assert!(matches!(verdict, ProcessVerdict::SilentExit(1)));
        }
    }

    fn run_summary(commit: &str, dirty: bool) -> RunSummary {
        RunSummary {
            run_id: "run".into(),
            commit: commit.into(),
            dirty,
            adapter_name: None,
        }
    }

    #[test]
    fn report_shows_completion_before_the_empty_results_notice() {
        let report = RunReport {
            summary: Some(run_summary("abc123", true)),
            completion: crate::visual::db::RunCompletion::Incomplete,
            results: Vec::new(),
        };
        let mut lines = Vec::new();
        assert!(!print_report_header(&report, |line| lines.push(line.to_owned())));
        assert_eq!(
            lines,
            [
                "Run run (commit abc123, dirty)",
                "  INCOMPLETE RUN: interrupted or aborted before every subject ran",
                "  No results recorded.",
            ],
        );
    }

    #[test]
    fn approval_origin_requires_a_clean_run_of_the_current_commit() {
        let clean = run_summary("abc123", false);
        assert!(validate_approval_origin("sluggrs", "run", Some(&clean), "abc123").is_ok());
        assert!(validate_approval_origin("sluggrs", "other", Some(&clean), "abc123").is_err());

        let dirty = run_summary("abc123", true);
        assert!(validate_approval_origin("sluggrs", "run", Some(&dirty), "abc123").is_err());

        let old = run_summary("old123", false);
        assert!(validate_approval_origin("sluggrs", "run", Some(&old), "abc123").is_err());
        assert!(validate_approval_origin("sluggrs", "run", None, "abc123").is_err());
    }
}
