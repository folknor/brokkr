//! `[[fixture_lint]]`: fixture crates linted against expectation manifests.

use serde::Deserialize;

use super::check::Cadence;
use crate::error::DevError;

/// One `[[fixture_lint]]` entry: lint an in-tree fixture crate with clippy
/// and compare its diagnostics against a manifest, once per variant. See
/// `docs/brokkr.toml.conventions.md`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureLint {
    pub name: String,
    /// The fixture crate's directory, relative to the project root. Its
    /// `Cargo.toml` must be its own single-package workspace.
    pub path: std::path::PathBuf,
    /// The expectation manifest, relative to the project root.
    pub manifest: std::path::PathBuf,
    /// Copy the main workspace's `Cargo.lock` into the fixture before the
    /// run, so the fixture resolves the product's dependency versions.
    #[serde(default)]
    pub seed_lock: bool,
    /// Lint-level flags passed to clippy after `--`, e.g. `-W
    /// clippy::disallowed_methods`. The run must compile, so expected
    /// diagnostics are warnings.
    #[serde(default)]
    pub lint_args: Vec<String>,
    #[serde(default)]
    pub when: Cadence,
    /// Environment variants; the lint runs once per variant.
    #[serde(rename = "variant")]
    pub variants: Vec<FixtureVariant>,
}

/// One environment the fixture is linted under. `{root}` in an `env` value
/// is the build root, expanded at detection (`DevConfig::expand_root`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureVariant {
    pub name: String,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Variables removed from the inherited environment.
    #[serde(default)]
    pub unset: Vec<String>,
}

/// Parse the `[[fixture_lint]]` array. Shape rules only; everything that
/// needs the filesystem or cargo (the fixture's workspace, the gitignored
/// lock, the manifest) is checked when the phase runs.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<FixtureLint>, DevError> {
    // Keep gate cadence valid in shared configs that also reach projects
    // without a complete profile. Reachability belongs to the check audit.
    let Some(value) = table.get("fixture_lint") else {
        return Ok(Vec::new());
    };
    let entries: Vec<FixtureLint> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[fixture_lint]]: {e}")))?;
    let mut names = std::collections::BTreeSet::new();
    for e in &entries {
        let at = format!("[[fixture_lint]] {:?}", e.name);
        // The name becomes one plain target-dir component
        // (`crate::target_namespace::fixture_leaf`). Names differing only in
        // case stay accepted: refusing them would break a loading config, and
        // the leaf hashes a mixed-case name so the two never share a
        // directory on a case-folding store.
        if e.name.is_empty()
            || !e
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(DevError::Config(format!(
                "[[fixture_lint]] name {:?}: use letters, digits, `-` and `_` only.",
                e.name
            )));
        }
        if !names.insert(e.name.as_str()) {
            return Err(DevError::Config(format!("{at}: the name is used twice.")));
        }
        for (key, p) in [("path", &e.path), ("manifest", &e.manifest)] {
            if p.as_os_str().is_empty() || p.is_absolute() {
                return Err(DevError::Config(format!(
                    "{at}: `{key}` must be a non-empty path relative to the project root."
                )));
            }
        }
        if e.variants.is_empty() {
            return Err(DevError::Config(format!(
                "{at}: declare at least one [[fixture_lint.variant]] - the lint runs once per variant."
            )));
        }
        let mut variant_names = std::collections::BTreeSet::new();
        for v in &e.variants {
            if v.name.trim().is_empty() || !variant_names.insert(v.name.as_str()) {
                return Err(DevError::Config(format!(
                    "{at}: variant names must be non-blank and unique."
                )));
            }
            if let Some(both) = v.unset.iter().find(|n| v.env.contains_key(*n)) {
                return Err(DevError::Config(format!(
                    "{at} variant {:?}: {both} is both set and unset.",
                    v.name
                )));
            }
            // PATH and CARGO_HOME are also used to choose intentional variant
            // toolchains and wrappers. Only reserve brokkr's launch plumbing.
            if let Some(bad) = v.env.keys().chain(&v.unset).find(|n| {
                n.starts_with(brokkr_child_env::BROKKR_PREFIX) || n.as_str() == "CARGO_TARGET_DIR"
            }) {
                return Err(DevError::Config(format!(
                    "{at} variant {:?}: {bad} is brokkr's own plumbing and cannot be varied.",
                    v.name
                )));
            }
        }
        for arg in &e.lint_args {
            if arg.starts_with("-D")
                || arg.starts_with("--deny")
                || arg.starts_with("-F")
                || arg.starts_with("--forbid")
            {
                return Err(DevError::Config(format!(
                    "{at}: lint_args {arg:?} turns a lint into an error, but the phase requires the \
                     fixture to compile (a completed compile is its proof the whole crate was \
                     analysed) - use -W, so expected diagnostics arrive as warnings."
                )));
            }
        }
    }
    Ok(entries)
}
