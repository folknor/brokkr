//! `[header]`: the required-header check's selection and text.

use serde::Deserialize;

use crate::error::DevError;

/// `[header]` section: required text anywhere in selected files, with a current-year check.
///
/// A file matching `paths` (and not `exempt`) must contain `pattern`, with
/// `{year}` expanded to the current UTC year. A missing header and a stale
/// year both fail the same check. See [`crate::header`].
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderConfig {
    /// Globs for files that must carry the header (e.g. `crates/**/*.rs`).
    pub paths: Vec<String>,
    /// The required header text. `{year}` expands to the current UTC year.
    pub pattern: String,
    /// Globs for files excused from the check. Empty by default.
    #[serde(default)]
    pub exempt: Vec<String>,
}

/// Parse the optional `[header]` section. Absent -> `None`. Requires a
/// non-empty `paths` list and `pattern`.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<HeaderConfig>, DevError> {
    let Some(value) = table.get("header") else {
        return Ok(None);
    };
    let cfg: HeaderConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[header]: {e}")))?;
    if cfg.paths.is_empty() {
        return Err(DevError::Config(
            "[header] requires a non-empty `paths` list".into(),
        ));
    }
    if cfg.pattern.trim().is_empty() {
        return Err(DevError::Config(
            "[header] requires a non-empty `pattern`".into(),
        ));
    }
    crate::header::selection(&cfg)?;
    Ok(Some(cfg))
}
