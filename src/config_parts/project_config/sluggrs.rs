use crate::output::ConsoleSession;
use std::collections::HashSet;

use serde::Deserialize;

use crate::error::DevError;
use crate::visual::policy::{self, ComparisonPolicy};

/// Sluggrs visual snapshot testing configuration from `[sluggrs]` in brokkr.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SluggrsConfig {
    pub width: u32,
    pub height: u32,
    pub pixel_diff_threshold: f64,
    /// Ratchet slack in percentage points; absent means
    /// [`policy::DEFAULT_REGRESSION_TOLERANCE`].
    #[serde(default)]
    pub regression_tolerance: Option<f64>,
    /// Per-channel pixel tolerance, percent of 0-255; absent means
    /// [`policy::DEFAULT_PIXEL_FUZZ_PERCENT`].
    #[serde(default)]
    pub pixel_fuzz_percent: Option<i64>,
    #[serde(rename = "snapshot")]
    pub snapshots: Vec<SluggrsSnapshot>,
}

/// A single sluggrs snapshot definition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SluggrsSnapshot {
    pub id: String,
    pub description: String,
    pub fonts: Vec<String>,
    #[serde(default)]
    pub optional_fonts: Option<Vec<String>>,
}

impl SluggrsConfig {
    /// Validate snapshot identities at config load, including snapshots that
    /// are not selected by the current command.
    fn validate(&self) -> Result<(), DevError> {
        // Keep accepting the renderer dimensions already allowed by this
        // section. The PNG budget applies to the actual output at read time.
        if let Some(tolerance) = self.regression_tolerance {
            policy::validate_tolerance("sluggrs", "regression_tolerance", tolerance)?;
        }
        if let Some(fuzz) = self.pixel_fuzz_percent {
            policy::validate_fuzz_percent("sluggrs", fuzz)?;
        }
        let mut ids = HashSet::new();
        for snapshot in &self.snapshots {
            crate::visual::compare::validate_artifact_id(&snapshot.id, "snapshot")?;
            if !ids.insert(snapshot.id.as_str()) {
                return Err(DevError::Config(format!(
                    "duplicate sluggrs snapshot ID {:?}",
                    snapshot.id
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn comparison_policy(&self) -> ComparisonPolicy {
        ComparisonPolicy::resolve(self.pixel_fuzz_percent, self.regression_tolerance)
    }
}

/// Parse and validate the required `[sluggrs]` section.
pub(crate) fn parse(
    console: &ConsoleSession,
    value: Option<&toml::Value>,
) -> Result<SluggrsConfig, DevError> {
    let value = value.ok_or_else(|| {
        DevError::Config("missing required [sluggrs] section in brokkr.toml".into())
    })?;
    let config: SluggrsConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("sluggrs: {e}")))?;
    config.validate()?;
    policy::warn_nonfinite_threshold(
        console,
        "[sluggrs].pixel_diff_threshold",
        config.pixel_diff_threshold,
    );
    Ok(config)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::unwrap_in_result)]
    use super::*;

    fn parse_str(
        console: &crate::output::ConsoleSession,
        body: &str,
    ) -> Result<SluggrsConfig, DevError> {
        let table: toml::Table = toml::from_str(body).unwrap();
        parse(console, table.get("sluggrs"))
    }

    const BASE: &str = "[sluggrs]\nwidth = 64\nheight = 64\npixel_diff_threshold = 0.5\n\
                        snapshot = []\n";

    #[test]
    fn historical_dimensions_and_thresholds_still_load() {
        let console = &crate::output::ConsoleSession::new();
        let cfg = parse_str(
            console,
            "[sluggrs]\nwidth = 0\nheight = 4294967295\npixel_diff_threshold = nan\n\
             snapshot = []\n",
        )
        .unwrap();
        assert_eq!((cfg.width, cfg.height), (0, u32::MAX));
        assert!(cfg.pixel_diff_threshold.is_nan());
    }

    #[test]
    fn comparison_policy_defaults_and_validation() {
        let console = &crate::output::ConsoleSession::new();
        let cfg = parse_str(console, BASE).unwrap();
        assert_eq!(cfg.comparison_policy().regression_tolerance, 0.5);
        assert_eq!(cfg.comparison_policy().pixel_fuzz_percent, 5);

        let cfg = parse_str(
            console,
            &format!("{BASE}regression_tolerance = 0.0\npixel_fuzz_percent = 10\n"),
        )
        .unwrap();
        assert_eq!(cfg.comparison_policy().regression_tolerance, 0.0);
        assert_eq!(cfg.comparison_policy().pixel_fuzz_percent, 10);

        for (key, bad) in [
            ("regression_tolerance", "-1.0"),
            ("regression_tolerance", "inf"),
            ("pixel_fuzz_percent", "101"),
            ("pixel_fuzz_percent", "-1"),
        ] {
            let err = parse_str(console, &format!("{BASE}{key} = {bad}\n"))
                .expect_err(&format!("{key} = {bad} accepted"));
            assert!(err.to_string().contains(key), "{key}: {err}");
        }
    }
}
