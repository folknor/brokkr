//! What a bench asks cargo to build: the table's recipe and its `before`
//! entries.

use super::Bench;
use crate::build::RustProfile;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// What a bench asks cargo to build: the part of a bench table that can
/// change with the commit built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildRecipe {
    /// The bin or example target to build; `None` means `[bin] default`.
    pub target: Option<String>,
    pub profile: Option<RustProfile>,
    pub features: Vec<String>,
    /// Whether cargo builds the package's default features; `true` unless the
    /// table sets `default_features = false`.
    pub default_features: bool,
    /// The package's own features that instrument it for hotpath: added to
    /// the build under `brokkr bench --hotpath`, and refused in a timing
    /// run's resolved features. Empty means the build cannot be profiled.
    pub hotpath_features: Vec<String>,
    /// The package's own features that instrument it for hotpath's
    /// allocation tracking: added to the build under `brokkr bench --alloc`,
    /// and refused in a timing run's resolved features. Empty means the
    /// build cannot be alloc-profiled.
    pub alloc_features: Vec<String>,
}

/// Cargo splits commas, but the instrumentation guard compares whole entries.
/// Inspect effective recipes so inherited entries also identify affected builds.
pub(crate) fn profiling_feature_findings(benches: &BTreeMap<String, Bench>) -> Vec<String> {
    let mut findings = Vec::new();
    for (name, bench) in benches {
        let older = bench.before.iter().enumerate().map(|(index, before)| {
            (
                format!("bench.{name}.before[{index}] ({:?})", before.commit),
                &before.recipe,
            )
        });
        let current = (format!("bench.{name}"), &bench.recipe);
        for (site, recipe) in std::iter::once(current).chain(older) {
            for (key, entries) in [
                ("hotpath_features", &recipe.hotpath_features),
                ("alloc_features", &recipe.alloc_features),
            ] {
                for entry in entries.iter().filter(|entry| entry.contains(',')) {
                    findings.push(format!(
                        "{site}: {key} entry {entry:?} contains a comma. Cargo splits it but \
                         the profiling checks compare the whole entry. List each feature separately."
                    ));
                }
            }
        }
    }
    findings
}

/// One `[[bench.NAME.before]]` entry: the recipe a commit builds when it
/// does not contain `commit`, its keys absent from the entry taken from the
/// table's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Before {
    /// The boundary as written: any revision git resolves.
    pub commit: String,
    pub recipe: BuildRecipe,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawBefore {
    commit: String,
    target: Option<String>,
    profile: Option<RustProfile>,
    features: Option<Vec<String>>,
    default_features: Option<bool>,
    hotpath_features: Option<Vec<String>>,
    alloc_features: Option<Vec<String>>,
}

impl RawBefore {
    /// Whether the entry sets anything a recipe holds.
    fn sets_a_recipe_key(&self) -> bool {
        self.target.is_some()
            || self.profile.is_some()
            || self.features.is_some()
            || self.default_features.is_some()
            || self.hotpath_features.is_some()
            || self.alloc_features.is_some()
    }

    /// The entry over the table's recipe: each key it sets replaces the
    /// table's whole, so `features = []` clears the table's list.
    fn over(self, table: &BuildRecipe) -> BuildRecipe {
        BuildRecipe {
            target: self.target.or_else(|| table.target.clone()),
            profile: self.profile.or_else(|| table.profile.clone()),
            features: self.features.unwrap_or_else(|| table.features.clone()),
            default_features: self.default_features.unwrap_or(table.default_features),
            hotpath_features: self
                .hotpath_features
                .unwrap_or_else(|| table.hotpath_features.clone()),
            alloc_features: self
                .alloc_features
                .unwrap_or_else(|| table.alloc_features.clone()),
        }
    }
}

/// The rules every recipe is held to, the table's and each `before`
/// entry's as composed over it.
pub(super) fn check_recipe(recipe: &BuildRecipe) -> Result<(), String> {
    if recipe
        .target
        .as_deref()
        .is_some_and(|t| t.trim().is_empty())
    {
        return Err("target is blank - name a bin target or remove the key".into());
    }
    if recipe.features.iter().any(|f| f.trim().is_empty()) {
        return Err("features has a blank entry".into());
    }
    // The package's own feature names, as cargo reports the package's
    // resolved features: a dependency's (`dep/feat`) or an optional
    // dependency (`dep:name`) is not one brokkr can find in that list.
    for (key, list) in [
        ("hotpath_features", &recipe.hotpath_features),
        ("alloc_features", &recipe.alloc_features),
    ] {
        if let Some(bad) = list.iter().find(|f| {
            f.trim().is_empty() || f.contains(['/', ':']) || f.contains(char::is_whitespace)
        }) {
            return Err(format!(
                "{key} entry {bad:?} is not one of the package's own feature names"
            ));
        }
        if let Some(both) = list.iter().find(|f| recipe.features.contains(f)) {
            return Err(format!(
                "{both:?} is in both features and {key}: a timing run would be instrumented"
            ));
        }
    }
    Ok(())
}

/// The `before` entries over `table`, each held to the recipe rules and
/// to naming a boundary and something to change; a boundary spelled twice
/// is refused here, one reached by two spellings when a run resolves them.
pub(super) fn parse_before(
    raw: Vec<RawBefore>,
    table: &BuildRecipe,
) -> Result<Vec<Before>, String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let commit = entry.commit.clone();
        let at = format!("before entry {commit:?}");
        if commit.trim().is_empty() {
            return Err("a before entry's commit is blank - name the boundary revision".into());
        }
        if !seen.insert(commit.clone()) {
            return Err(format!("before lists commit {commit:?} twice"));
        }
        if !entry.sets_a_recipe_key() {
            return Err(format!(
                "{at} sets none of target, profile, features, default_features, \
                 hotpath_features or alloc_features, so it builds what the table does"
            ));
        }
        let recipe = entry.over(table);
        check_recipe(&recipe).map_err(|why| format!("{at}: {why}"))?;
        out.push(Before { commit, recipe });
    }
    Ok(out)
}
