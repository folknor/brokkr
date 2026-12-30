//! What failed in a check run, by name: the list the run closes with and the
//! `failures` of its `--json` trailer.
//!
//! Entries are noted where a failure is observed, apart from the output that
//! describes it. Output is held to a budget and can be huge, and a reader who
//! keeps only the end of a run has to find every name there. A test that a
//! stop or a sibling's failure took down is no failure of its own and is not
//! here. Neither is anything no runner observed: a build that failed is its
//! sweep's entry, without tests.

use super::phase_type::Phase;
use super::verdict::FailureKind;
use crate::output;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailedHow {
    Failed,
    TimedOut,
}

/// One failed test, or with no test one failed sweep of a phase.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(super) struct Failure {
    pub(super) phase: Phase,
    pub(super) sweep: String,
    /// The package a per-package sweep was running for.
    pub(super) resolution: Option<String>,
    pub(super) test: Option<String>,
    pub(super) how: FailedHow,
}

impl Failure {
    fn group(&self) -> String {
        let resolution = self
            .resolution
            .as_ref()
            .map_or_else(String::new, |r| format!(" ({r})"));
        format!("{} in {}{resolution}", self.phase.label(), self.sweep)
    }
}

#[derive(Default)]
pub(super) struct Failures(Vec<Failure>);

impl Failures {
    /// An entry without a test says nothing once something more exact is known
    /// about the same run: a test, or the package it was running for.
    pub(super) fn note(&mut self, failure: Failure) {
        let says_less = |a: &Failure, b: &Failure| {
            a.test.is_none()
                && (a.phase, &a.sweep) == (b.phase, &b.sweep)
                && (a.resolution.is_none() || a.resolution == b.resolution)
        };
        if self
            .0
            .iter()
            .any(|known| *known == failure || says_less(&failure, known))
        {
            return;
        }
        self.0.retain(|known| !says_less(known, &failure));
        self.0.push(failure);
    }

    pub(super) fn into_vec(self) -> Vec<Failure> {
        self.0
    }
}

/// The closing lines of a failed run: why it ended, then each failed sweep
/// with its tests. `phase` is the verdict's. A stop can name another phase
/// than the failures were in, so both are said, and neither borrows the
/// other's.
pub(super) fn digest(
    failures: &[Failure],
    kind: FailureKind,
    phase: Option<Phase>,
    over_budget: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    match (kind, phase) {
        (FailureKind::Deadline, Some(phase)) => {
            lines.push(format!("stopped by the time ceiling of {}", phase.label()));
        }
        (FailureKind::Deadline, None) => {
            lines.push("stopped by the time ceiling of the whole run".into());
        }
        (FailureKind::Interrupt, _) => {}
        (FailureKind::Error, _) if over_budget => {
            lines.push("failed: the check runtime budget".into());
        }
        // The failures say more than the phase alone.
        (FailureKind::Error, Some(phase)) if !failures.iter().any(|f| f.phase == phase) => {
            lines.push(format!("failed: {}", phase.label()));
        }
        (FailureKind::Error, _) => {}
    }
    let mut groups: Vec<(String, Vec<&Failure>)> = Vec::new();
    for failure in failures {
        let group = failure.group();
        match groups.iter_mut().find(|(known, _)| *known == group) {
            Some((_, members)) => members.push(failure),
            None => groups.push((group, vec![failure])),
        }
    }
    for (group, members) in groups {
        let tests: Vec<&&Failure> = members.iter().filter(|f| f.test.is_some()).collect();
        if tests.is_empty() {
            lines.push(format!("failed: {group}"));
            continue;
        }
        lines.push(format!(
            "failed: {group}, {}",
            output::count(tests.len(), "test")
        ));
        lines.extend(tests.into_iter().map(|failure| {
            let how = match failure.how {
                FailedHow::Failed => "",
                FailedHow::TimedOut => " (timed out)",
            };
            format!("  {}{how}", failure.test.as_deref().unwrap_or_default())
        }));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(phase: Phase, sweep: &str, test: Option<&str>) -> Failure {
        Failure {
            phase,
            sweep: sweep.into(),
            resolution: None,
            test: test.map(str::to_owned),
            how: FailedHow::Failed,
        }
    }

    #[test]
    fn the_digest_names_every_test_under_its_sweep() {
        let mut failures = Failures::default();
        failures.note(failure(Phase::Test, "all", None));
        failures.note(failure(Phase::Test, "all", Some("a::one")));
        failures.note(Failure {
            how: FailedHow::TimedOut,
            ..failure(Phase::Test, "all", Some("a::two"))
        });
        failures.note(failure(Phase::Test, "all", Some("a::one")));
        failures.note(failure(Phase::Test, "all", None));
        failures.note(Failure {
            resolution: Some("leaf".into()),
            ..failure(Phase::Test, "alone", None)
        });
        let lines = digest(
            &failures.into_vec(),
            FailureKind::Error,
            Some(Phase::Test),
            false,
        );
        assert_eq!(
            lines,
            [
                "failed: test in all, 2 tests",
                "  a::one",
                "  a::two (timed out)",
                "failed: test in alone (leaf)",
            ]
        );
    }

    /// The failure keeps its own phase when a ceiling ended the run in another.
    #[test]
    fn a_stop_and_an_observed_failure_keep_their_own_phases() {
        let failures = [failure(Phase::Clippy, "all", None)];
        assert_eq!(
            digest(
                &failures,
                FailureKind::Deadline,
                Some(Phase::Prepare),
                false
            ),
            [
                "stopped by the time ceiling of prepare",
                "failed: clippy in all"
            ]
        );
        assert_eq!(
            digest(&failures, FailureKind::Interrupt, None, false),
            ["failed: clippy in all"]
        );
    }

    #[test]
    fn a_run_with_no_failed_sweep_still_says_why_it_failed() {
        let why = |kind, phase, budget| digest(&[], kind, phase, budget);
        assert_eq!(
            why(FailureKind::Error, Some(Phase::Textlint), false),
            ["failed: textlint"]
        );
        assert_eq!(
            why(FailureKind::Error, None, true),
            ["failed: the check runtime budget"]
        );
        assert_eq!(
            why(FailureKind::Deadline, None, false),
            ["stopped by the time ceiling of the whole run"]
        );
        assert!(why(FailureKind::Interrupt, None, false).is_empty());
    }
}
