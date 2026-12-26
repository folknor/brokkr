//! Status policy and typed outcomes shared by visual subjects.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Status {
    Pass,
    /// Rendered fine, but there is no approved baseline to compare against.
    /// This is the expected state of a new subject and does not fail a run.
    NoBaseline,
    FailThreshold,
    Regression,
    ExpectedFail,
    Error,
}

impl Status {
    const ALL: [Self; 6] = [
        Self::Pass,
        Self::NoBaseline,
        Self::FailThreshold,
        Self::Regression,
        Self::ExpectedFail,
        Self::Error,
    ];

    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::NoBaseline => "NO_BASELINE",
            Status::FailThreshold => "FAIL_THRESHOLD",
            Status::Regression => "REGRESSION",
            Status::ExpectedFail => "EXPECTED_FAIL",
            Status::Error => "ERROR",
        }
    }

    pub(crate) fn fails_run(self) -> bool {
        matches!(
            self,
            Status::FailThreshold | Status::Regression | Status::Error
        )
    }

    fn annotation(
        self,
        current_pixel_diff: Option<f64>,
        approved_pixel_diff: Option<f64>,
        element_delta: Option<f64>,
        show_unapproved_pass: bool,
        regression_tolerance: f64,
    ) -> &'static str {
        match self {
            Status::Pass
                if improved(
                    current_pixel_diff,
                    approved_pixel_diff,
                    element_delta,
                    regression_tolerance,
                ) =>
            {
                " (improved)"
            }
            // Only a pass with no approval to compare against is unapproved;
            // an approved pass that did not improve carries no annotation.
            Status::Pass if show_unapproved_pass && approved_pixel_diff.is_none() => {
                " (unapproved)"
            }
            Status::NoBaseline if approved_pixel_diff.is_none() => " (run `brokkr approve --all`)",
            _ => "",
        }
    }
}

/// Allow for binary rounding in the operands and their subtraction. Carry
/// the original scale when cancellation can leave a much smaller delta.
pub(crate) fn exceeds(value: f64, limit: f64, scale: f64) -> bool {
    let magnitude = scale.max(value.abs()).max(limit.abs());
    value > limit && value - limit > 4.0 * f64::EPSILON * magnitude
}

/// Require at least one improvement beyond tolerance and no worsening
/// beyond tolerance among the metrics that have a baseline.
fn improved(
    current_pixel_diff: Option<f64>,
    approved_pixel_diff: Option<f64>,
    element_delta: Option<f64>,
    tolerance: f64,
) -> bool {
    let (Some(current), Some(approved)) = (current_pixel_diff, approved_pixel_diff) else {
        return false;
    };
    let element_delta = element_delta.unwrap_or(0.0);
    // The element column supplies only the difference of two percentages.
    !exceeds(current - approved, tolerance, approved)
        && !exceeds(-element_delta, tolerance, 100.0)
        && (exceeds(approved - current, tolerance, approved)
            || exceeds(element_delta, tolerance, 100.0))
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub(crate) struct UnknownStatus(String);

impl fmt::Display for UnknownStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown visual result status {:?}", self.0)
    }
}

impl std::error::Error for UnknownStatus {}

impl FromStr for Status {
    type Err = UnknownStatus;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|status| status.as_str() == value)
            .ok_or_else(|| UnknownStatus(value.to_owned()))
    }
}

impl rusqlite::types::FromSql for Status {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
    }
}

/// Stable count model shared by all visual runners.
#[derive(Default)]
pub(crate) struct StatusTally {
    counts: BTreeMap<Status, u32>,
    unexpected_passes: u32,
}

impl StatusTally {
    pub(crate) fn record(&mut self, status: Status, unexpected_pass: bool) {
        *self.counts.entry(status).or_default() += 1;
        if unexpected_pass && status == Status::Pass {
            self.unexpected_passes += 1;
        }
    }

    pub(crate) fn count(&self, status: Status) -> u32 {
        self.counts.get(&status).copied().unwrap_or_default()
    }

    pub(crate) fn ordinary_passes(&self) -> u32 {
        self.count(Status::Pass) - self.unexpected_passes
    }

    pub(crate) fn unexpected_passes(&self) -> u32 {
        self.unexpected_passes
    }

    pub(crate) fn fails_run(&self) -> bool {
        self.counts
            .iter()
            .any(|(status, count)| *count > 0 && status.fails_run())
    }
}

/// Below the `{:+.1}` display quantum, a delta prints as no change. Tied to
/// the format, so not configurable.
const DISPLAY_DELTA_TOLERANCE: f64 = 0.05;

pub(crate) struct ComparisonThresholds {
    /// Maximum share of differing pixels, as a percentage.
    pub(crate) pixel: f64,
    /// Minimum share of matching layout boxes, as a percentage when enabled.
    pub(crate) element: Option<f64>,
    /// Allowed drift from the approval, in percentage points.
    pub(crate) regression_tolerance: f64,
}

pub(crate) struct ApprovedScores {
    pub(crate) pixel: Option<f64>,
    pub(crate) element: Option<f64>,
}

pub(crate) struct StatusInput {
    pub(crate) pixel_diff_pct: f64,
    pub(crate) element_match_pct: Option<f64>,
    pub(crate) thresholds: ComparisonThresholds,
    pub(crate) expected_fail: bool,
    pub(crate) approved: ApprovedScores,
}

pub(crate) fn determine_status(input: &StatusInput) -> Status {
    let pixel_exceeds = exceeds(input.pixel_diff_pct, input.thresholds.pixel, 0.0);
    let element_below = match (input.element_match_pct, input.thresholds.element) {
        (Some(match_pct), Some(threshold)) => exceeds(threshold, match_pct, 0.0),
        _ => false,
    };
    let threshold_exceeded = pixel_exceeds || element_below;

    // The absolute limits are checked before the approval ratchet.
    if input.expected_fail && threshold_exceeded {
        return Status::ExpectedFail;
    }
    if threshold_exceeded {
        return Status::FailThreshold;
    }
    if let Some(approved) = input.approved.pixel
        && exceeds(
            input.pixel_diff_pct - approved,
            input.thresholds.regression_tolerance,
            approved,
        )
    {
        return Status::Regression;
    }
    if let (Some(current), Some(approved)) = (input.element_match_pct, input.approved.element)
        && exceeds(
            approved - current,
            input.thresholds.regression_tolerance,
            approved,
        )
    {
        return Status::Regression;
    }
    Status::Pass
}

pub(crate) fn format_delta(current: Option<f64>, approved: Option<f64>) -> String {
    match (current, approved) {
        (Some(current), Some(approved)) => {
            let delta = current - approved;
            if delta.abs() < DISPLAY_DELTA_TOLERANCE {
                "\u{2014}".into()
            } else {
                format!("{delta:+.1}%")
            }
        }
        _ => "\u{2014}".into(),
    }
}

pub(crate) struct StatusColumns {
    pub(crate) pixel: String,
    pub(crate) delta: String,
    pub(crate) status: String,
    pub(crate) annotation: String,
}

impl StatusColumns {
    /// A display-only judgment about a historical result's comparison.
    pub(crate) fn stale(annotation: String) -> Self {
        Self {
            pixel: "\u{2014}".into(),
            delta: "\u{2014}".into(),
            status: "STALE".into(),
            annotation,
        }
    }
}

pub(crate) fn status_columns(
    status: Option<Status>,
    current_pixel_diff: Option<f64>,
    approved_pixel_diff: Option<f64>,
    element_delta: Option<f64>,
    show_unapproved_pass: bool,
    regression_tolerance: f64,
) -> StatusColumns {
    let Some(status) = status else {
        return StatusColumns {
            pixel: "\u{2014}".into(),
            delta: "\u{2014}".into(),
            status: "\u{2014}".into(),
            annotation: String::new(),
        };
    };

    StatusColumns {
        pixel: current_pixel_diff.map_or_else(|| "\u{2014}".into(), |value| format!("{value:.1}%")),
        delta: format_delta(current_pixel_diff, approved_pixel_diff),
        status: status.as_str().to_owned(),
        annotation: status
            .annotation(
                current_pixel_diff,
                approved_pixel_diff,
                element_delta,
                show_unapproved_pass,
                regression_tolerance,
            )
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_spellings_round_trip_and_stale_is_display_only() {
        for (status, spelling) in [
            (Status::Pass, "PASS"),
            (Status::NoBaseline, "NO_BASELINE"),
            (Status::FailThreshold, "FAIL_THRESHOLD"),
            (Status::Regression, "REGRESSION"),
            (Status::ExpectedFail, "EXPECTED_FAIL"),
            (Status::Error, "ERROR"),
        ] {
            assert_eq!(status.as_str(), spelling);
            assert!(matches!(spelling.parse::<Status>(), Ok(value) if value == status));
        }
        let columns = StatusColumns::stale(" (reference replaced)".into());
        assert_eq!(columns.status, "STALE");
        assert!(columns.status.parse::<Status>().is_err());
        assert_eq!(columns.annotation, " (reference replaced)");
    }

    #[test]
    fn inclusive_limits_survive_percentage_rounding() {
        let mut input = StatusInput {
            pixel_diff_pct: 0.7_f64.next_up(),
            element_match_pct: Some(99.3_f64.next_down()),
            thresholds: ComparisonThresholds {
                pixel: 0.7,
                element: Some(99.3),
                regression_tolerance: 0.5,
            },
            expected_fail: false,
            approved: ApprovedScores {
                pixel: Some(0.2),
                element: Some(99.8),
            },
        };
        assert_eq!(determine_status(&input), Status::Pass);
        input.pixel_diff_pct = 0.700001;
        assert_eq!(determine_status(&input), Status::FailThreshold);
        input.thresholds.pixel = 1.0;
        assert_eq!(determine_status(&input), Status::Regression);
        input.pixel_diff_pct = 0.7;
        input.element_match_pct = Some(99.299999);
        assert_eq!(determine_status(&input), Status::FailThreshold);
        input.thresholds.element = None;
        assert_eq!(determine_status(&input), Status::Regression);
        assert!(!improved(Some(0.2), Some(0.7_f64.next_up()), None, 0.5));
        assert!(improved(Some(0.2), Some(0.700001), None, 0.5));
    }

    #[test]
    fn improvement_considers_both_metrics() {
        let annotate = |pixel, element_delta| {
            status_columns(
                Some(Status::Pass),
                Some(pixel),
                Some(2.0),
                element_delta,
                true,
                0.5,
            )
            .annotation
        };
        assert_eq!(annotate(2.0, Some(1.0)), " (improved)");
        assert_eq!(annotate(1.0, Some(-0.25)), " (improved)");
        assert_eq!(annotate(1.0, Some(-1.0)), "");
        assert_eq!(annotate(3.0, Some(1.0)), "");
        assert_eq!(annotate(2.0, Some(0.5)), "");
    }

    #[test]
    fn no_baseline_hint_supplies_an_approval_selector() {
        let columns = status_columns(Some(Status::NoBaseline), None, None, None, false, 0.5);
        assert_eq!(columns.annotation, " (run `brokkr approve --all`)");
    }
}
