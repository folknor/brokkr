//! `[manifest]`: the native `Cargo.toml` convention checks and their
//! selectors.

use serde::Deserialize;

use crate::error::DevError;

/// `[manifest]` section: native structural `Cargo.toml` conventions checked by
/// `brokkr check` as discrete named toggles, not a rule
/// DSL. Inert unless at least one check is enabled. Each check reads a manifest
/// with `toml_edit` (comment- and order-preserving), so it can see structure a
/// value-only parse discards (blank-line groups, key order).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ManifestConfig {
    /// Globs for the manifests to check. Empty = `["**/Cargo.toml"]`.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Globs for manifests excused from every check. Empty by default.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Globs for manifests excused from the *structural* checks only (the same
    /// set a `cargo-fuzz = true` stub skips: `section_order`,
    /// `crate_type_order`, `package_field_order`, `lints_workspace_required`,
    /// and the `[[bin]]`/`[[example]]` flag checks). Unlike `exclude` (which
    /// skips the file entirely), a manifest listed here is still content-checked;
    /// notably `sort_dependencies` still runs. For a placeholder crate whose
    /// section layout is deliberately non-conventional but whose deps should
    /// still be sorted. Empty by default.
    #[serde(default)]
    pub shape_exclude: Vec<String>,
    /// Require dependency keys to be sorted within each blank-line-separated
    /// group of a `[dependencies]` / `[dev-dependencies]` /
    /// `[build-dependencies]` / `[workspace.dependencies]` table (target-cfg
    /// variants included). Off by default.
    #[serde(default)]
    pub sort_dependencies: bool,
    /// Required relative order of top-level sections. Only sections present and
    /// named here are constrained (others may appear anywhere); a listed
    /// section appearing before an earlier-listed one is a violation. Empty =
    /// off. `cargo-fuzz = true` crates are exempt.
    #[serde(default)]
    pub section_order: Vec<String>,
    /// Required relative order of `[lib] crate-type` entries (e.g.
    /// `["rlib", "staticlib", "cdylib"]`). Only listed values are constrained.
    /// Empty = off. `cargo-fuzz = true` crates are exempt.
    #[serde(default)]
    pub crate_type_order: Vec<String>,
    /// Required relative order of `[package]` keys (e.g. `["name", "version",
    /// "edition", ...]`). Only listed keys are constrained. Empty = off.
    /// `cargo-fuzz = true` crates are exempt.
    #[serde(default)]
    pub package_field_order: Vec<String>,
    /// When a `[lib]` or `[[bin]]` target is present, require `[lints] workspace
    /// = true`. Off by default. `cargo-fuzz = true` crates are exempt.
    #[serde(default)]
    pub lints_workspace_required: bool,
    /// Require every `[[bin]]` to set `doc = false`. Off by default.
    #[serde(default)]
    pub bin_doc_false: bool,
    /// Require every `[[bin]]` to set `test = false`. Off by default.
    #[serde(default)]
    pub bin_test_false: bool,
    /// Require every `[[example]]` to set `doc = false`. Off by default.
    #[serde(default)]
    pub example_doc_false: bool,
    /// Require `[package.metadata.cargo-machete] ignored` entries to each name a
    /// declared dependency (in any dependency table). Off by default.
    #[serde(default)]
    pub cargo_machete_ignored_declared: bool,
    /// `[[manifest.version_align]]` groups: sets of crates whose version
    /// requirements must agree at a chosen granularity. Empty by default.
    #[serde(default)]
    pub version_align: Vec<VersionAlign>,
    /// `[manifest.adapter_group]`: a comment-labelled group inside the
    /// workspace root's `[workspace.dependencies]` whose members must not be
    /// used by the named crates. `None` when absent.
    #[serde(default)]
    pub adapter_group: Option<AdapterGroup>,
}

/// `[manifest.adapter_group]`: forbid a comment-delimited workspace-dependency
/// group from being used by a set of crates (cargo-conv check 9).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AdapterGroup {
    /// Substring of the comment header that opens the group in
    /// `[workspace.dependencies]` (e.g. `"Adapter dependencies"`).
    pub marker: String,
    /// Package names that must not depend on any crate in that group.
    #[serde(default)]
    pub forbidden_in: Vec<String>,
}

/// One `[[manifest.version_align]]` group.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct VersionAlign {
    /// Crate names whose versions must agree. Absent crates are skipped, so a
    /// group only fires when two or more of them are actually present.
    #[serde(default)]
    pub crates: Vec<String>,
    /// `"major"` or `"minor"` (default). How much of the version must match.
    #[serde(default)]
    pub granularity: String,
}

/// Parse the optional `[manifest]` section. Validate even inactive selectors.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<ManifestConfig>, DevError> {
    let Some(value) = table.get("manifest") else {
        return Ok(None);
    };
    let cfg: ManifestConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[manifest]: {e}")))?;
    crate::manifest::validate_config(&cfg)?;
    if let Some(ag) = &cfg.adapter_group {
        // The engine's `labelled_group_keys` finds the group whose header
        // comment `contains(marker)`, and `contains("")` is always true - a
        // blank marker binds to the *first* comment-labelled group in the
        // manifest rather than the intended one. Reject it here.
        if ag.marker.trim().is_empty() {
            return Err(DevError::Config(
                "[manifest.adapter_group] has an empty `marker` - it would match \
                 the first comment-labelled dependency group rather than the \
                 intended one. Name a substring of the group's header comment."
                    .into(),
            ));
        }
        // With an empty `forbidden_in`, `check_adapter_group` skips every
        // manifest (`forbidden_in.iter().any(...)` is always false), so the
        // whole check is a guaranteed no-op. Reject it as pointless config.
        if ag.forbidden_in.is_empty() {
            return Err(DevError::Config(
                "[manifest.adapter_group] has an empty `forbidden_in` - the check \
                 would never flag anything. List the package names that must not \
                 depend on the adapter group."
                    .into(),
            ));
        }
        for pkg in &ag.forbidden_in {
            if pkg.trim().is_empty() {
                return Err(DevError::Config(
                    "[manifest.adapter_group] has a blank string in `forbidden_in`.".into(),
                ));
            }
        }
    }
    Ok(Some(cfg))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::needless_pass_by_value,
        clippy::useless_vec
    )]
    use super::*;
    use crate::config::test_support::*;

    #[test]
    fn parse_manifest_rejects_empty_adapter_marker() {
        let table = root_table(
            r#"
project = "ratatoskr"
[manifest]
[manifest.adapter_group]
marker = ""
forbidden_in = ["core"]
"#,
        );
        let err = parse(&table).unwrap_err().to_string();
        assert!(err.contains("empty `marker`"), "got: {err}");
    }

    #[test]
    fn parse_manifest_rejects_empty_forbidden_in() {
        let table = root_table(
            r#"
project = "ratatoskr"
[manifest]
[manifest.adapter_group]
marker = "Adapter dependencies"
forbidden_in = []
"#,
        );
        let err = parse(&table).unwrap_err().to_string();
        assert!(err.contains("forbidden_in"), "got: {err}");
    }
}
