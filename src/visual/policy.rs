//! Shared configuration for pixel fuzz and the approval ratchet.

use crate::error::DevError;
use crate::output::ConsoleSession;

pub(crate) const DEFAULT_PIXEL_FUZZ_PERCENT: u8 = 5;
pub(crate) const DEFAULT_REGRESSION_TOLERANCE: f64 = 0.5;

#[derive(Clone, Copy)]
pub(crate) struct ComparisonPolicy {
    /// Per-channel tolerance as a percent of the 0-255 range.
    pub(crate) pixel_fuzz_percent: u8,
    /// Ratchet slack in percentage points.
    pub(crate) regression_tolerance: f64,
}

impl ComparisonPolicy {
    pub(crate) fn resolve(fuzz_percent: Option<i64>, regression_tolerance: Option<f64>) -> Self {
        Self {
            pixel_fuzz_percent: fuzz_percent
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or(DEFAULT_PIXEL_FUZZ_PERCENT),
            regression_tolerance: regression_tolerance.unwrap_or(DEFAULT_REGRESSION_TOLERANCE),
        }
    }
}

/// Validate a whole per-channel percentage.
pub(crate) fn validate_fuzz_percent(section: &str, value: i64) -> Result<(), DevError> {
    if (0..=100).contains(&value) {
        Ok(())
    } else {
        Err(DevError::Config(format!(
            "[{section}].pixel_fuzz_percent must be between 0 and 100, got {value}"
        )))
    }
}

/// Validate a finite non-negative tolerance in the field's configured units.
pub(crate) fn validate_tolerance(section: &str, key: &str, value: f64) -> Result<(), DevError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(DevError::Config(format!(
            "[{section}].{key} must be a finite number >= 0, got {value}"
        )))
    }
}

/// Keep the configured comparison, including out-of-range sentinels.
pub(crate) fn warn_nonfinite_threshold(
    console: &ConsoleSession,
    field: impl std::fmt::Display,
    value: f64,
) {
    if !value.is_finite() {
        console.startup_warn(&format!(
            "{field} is nonfinite ({value}). Visual scores are finite percentages."
        ));
    }
}
