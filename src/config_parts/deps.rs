//! `[deps]`: tuning for the `brokkr deps` audit.

use serde::Deserialize;

use crate::error::DevError;

/// `[deps]` section: tuning for the `brokkr deps` audit.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DepsConfig {
    /// Workspace-dependency names the unused-workspace-dep phase should not
    /// flag even when no member references them - dev tools and top-level
    /// members whose use cargo metadata does not attribute. Empty by default.
    #[serde(default)]
    pub workspace_dep_ignore: Vec<String>,
}

/// Parse the optional `[deps]` section. Absent -> `None`.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<DepsConfig>, DevError> {
    let Some(value) = table.get("deps") else {
        return Ok(None);
    };
    let cfg: DepsConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[deps]: {e}")))?;
    Ok(Some(cfg))
}
