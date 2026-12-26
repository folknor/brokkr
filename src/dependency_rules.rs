//! Cargo dependency-boundary checks for `brokkr check`.
//!
//! Rules come from `[[dependency_rule]]` entries in `brokkr.toml`. A rule
//! without `sweep` judges the declared direct dependencies of one or more
//! workspace packages, against a `forbid` list (listed names are violations)
//! or an `allow` list (unlisted names are violations). A rule with `sweep`
//! judges what that sweep would compile, transitively ([`resolved`]); this
//! module resolves its selectors and hands its roots to the check-side
//! driver that asks cargo for the graph.
//!
//! The rules read the shared Cargo metadata and `DependencyKind`.
//! `selector_findings` lists every bad `from` or `except`, and every resolved
//! root outside its sweep's packages, for `check --audit` through the phase's
//! resolver. The phase resolves all selectors before checking edges and keeps
//! findings from valid rules alongside the first refusal.

pub mod resolved;

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::cargo::metadata::{CargoMetadata, CargoPackage};
use crate::config::DependencyRule;
use crate::error::DevError;

pub use crate::deps::DependencyKind;

/// Each configured sweep's own package selection, by name: the packages it
/// names, or empty for cargo's default members. Resolved rules' roots must
/// lie inside it.
pub struct SweepScopes(BTreeMap<String, Vec<String>>);

impl SweepScopes {
    pub fn new(
        checks: &[crate::config::CheckEntry],
        lint_sweeps: &[crate::config::LintSweep],
    ) -> Self {
        Self(
            checks
                .iter()
                .map(|c| (c.name.clone(), c.packages.clone()))
                .chain(
                    lint_sweeps
                        .iter()
                        .map(|l| (l.name.clone(), l.as_check_entry().packages)),
                )
                .collect(),
        )
    }

    /// The package names `sweep` selects in `metadata`'s workspace.
    fn selected(&self, sweep: &str, metadata: &CargoMetadata) -> Option<BTreeSet<String>> {
        let packages = self.0.get(sweep)?;
        if !packages.is_empty() {
            return Some(
                packages
                    .iter()
                    .map(|spec| spec_name(spec).to_owned())
                    .collect(),
            );
        }
        let defaults: BTreeSet<String> = metadata.default_member_ids().into_iter().collect();
        Some(
            metadata
                .packages
                .iter()
                .filter(|p| defaults.contains(&p.id.to_string()))
                .map(|p| p.name.clone())
                .collect(),
        )
    }
}

/// The package name a sweep's `packages` entry selects. An entry is a cargo
/// package ID spec, passed to cargo as `-p`: `name`, `name@version`, or a
/// URL whose fragment is `name@version`, or only the version when the name
/// is the URL's last path segment.
fn spec_name(spec: &str) -> &str {
    let Some((url, fragment)) = spec.rsplit_once('#') else {
        if spec.contains("://") {
            return last_segment(spec);
        }
        return spec.split_once('@').map_or(spec, |(name, _)| name);
    };
    if let Some((name, _)) = fragment.split_once('@') {
        return name;
    }
    if fragment.starts_with(|c: char| c.is_ascii_digit()) {
        return last_segment(url);
    }
    fragment
}

/// A URL's last path segment, query dropped.
fn last_segment(url: &str) -> &str {
    let path = url.split('?').next().unwrap_or(url);
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path)
}

/// A resolved rule whose selectors resolved: what the check-side driver
/// needs to ask cargo and judge the answer.
#[derive(Debug, Clone)]
pub struct ResolvedJob {
    /// Index into the configured rules.
    pub index: usize,
    pub label: String,
    /// Each root's package ID and name.
    pub roots: Vec<(String, String)>,
}

/// A forbidden package a resolved rule's sweep reaches.
#[derive(Debug, Clone)]
pub struct ResolvedViolation {
    pub rule: Option<String>,
    pub sweep: String,
    /// The resolution the graph came from: unification and target.
    pub shape: String,
    pub witness: resolved::Witness,
}

pub fn format_resolved_violation(v: &ResolvedViolation) -> String {
    let mut out = String::new();
    if let Some(rule) = &v.rule {
        out.push_str(&format!("[{rule}] "));
    }
    out.push_str(&format!(
        "sweep {} ({}): {}",
        v.sweep,
        v.shape,
        resolved::render_path(&v.witness)
    ));
    out
}

#[derive(Debug, Clone)]
pub struct DependencyViolation {
    pub rule: Option<String>,
    pub from: String,
    pub to: String,
    pub alias: Option<String>,
    pub kind: DependencyKind,
    pub target: Option<String>,
    pub optional: bool,
}

pub(crate) enum RulePolarity<'a> {
    Forbid(BTreeSet<&'a str>),
    Allow(BTreeSet<&'a str>),
}

impl<'a> RulePolarity<'a> {
    pub(crate) fn from_config(rule: &'a DependencyRule, label: &str) -> Result<Self, DevError> {
        let polarity = match (&rule.forbid, &rule.allow) {
            (Some(names), None) => Self::Forbid(names.iter().map(String::as_str).collect()),
            (None, Some(names)) => Self::Allow(names.iter().map(String::as_str).collect()),
            (Some(_), Some(_)) => {
                return Err(DevError::Config(format!(
                    "[[dependency_rule]] {label} sets both `forbid` and `allow`; a rule has one polarity"
                )));
            }
            (None, None) => {
                return Err(DevError::Config(format!(
                    "[[dependency_rule]] {label} needs `forbid` or `allow`"
                )));
            }
        };
        let (field, names) = match &polarity {
            Self::Forbid(names) => {
                if names.is_empty() {
                    return Err(DevError::Config(format!(
                        "[[dependency_rule]] {label} has empty `forbid` list"
                    )));
                }
                ("forbid", names)
            }
            // Empty allow means no dependencies are permitted.
            Self::Allow(names) => ("allow", names),
        };
        if names.iter().any(|name| name.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has blank string in `{field}`"
            )));
        }
        Ok(polarity)
    }

    fn violates(&self, name: &str) -> bool {
        match self {
            Self::Forbid(names) => names.contains(name),
            Self::Allow(names) => !names.contains(name),
        }
    }
}

pub(crate) fn rule_label(rule: &DependencyRule, index: usize) -> String {
    rule.name
        .as_deref()
        .map_or_else(|| format!("#{}", index + 1), |name| format!("{name:?}"))
}

#[derive(Debug)]
pub struct DependencyReport {
    pub rules: usize,
    pub checked_packages: usize,
    pub violations: Vec<DependencyViolation>,
    /// The resolved rules whose selectors resolved, for the driver.
    pub resolved: Vec<ResolvedJob>,
    pub refusal: Option<DevError>,
}

pub fn check(
    console: &ConsoleSession,
    project_root: &Path,
    rules: &[DependencyRule],
    scopes: &SweepScopes,
) -> Result<DependencyReport, DevError> {
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        None,
    )?;
    evaluate_metadata(&metadata, rules, scopes)
}

#[cfg(test)]
fn check_metadata(
    metadata: &CargoMetadata,
    rules: &[DependencyRule],
) -> Result<DependencyReport, DevError> {
    let mut report = evaluate_metadata(metadata, rules, &SweepScopes(BTreeMap::new()))?;
    match report.refusal.take() {
        Some(error) => Err(error),
        None => Ok(report),
    }
}

fn evaluate_metadata(
    metadata: &CargoMetadata,
    rules: &[DependencyRule],
    scopes: &SweepScopes,
) -> Result<DependencyReport, DevError> {
    let workspace = WorkspacePackages::new(metadata);
    let mut direct = Vec::new();
    let mut jobs = Vec::new();
    let mut refusal = None;
    let mut checked = BTreeSet::new();
    for (index, rule) in rules.iter().enumerate() {
        let label = rule_label(rule, index);
        let polarity = RulePolarity::from_config(rule, &label)?;
        match workspace.resolve_scoped(rule, &label, scopes) {
            Ok(packages) if rule.sweep.is_some() => {
                checked.extend(packages.iter().map(|p| p.name.as_str()));
                jobs.push(ResolvedJob {
                    index,
                    label,
                    roots: packages
                        .iter()
                        .map(|p| (p.id.to_string(), p.name.clone()))
                        .collect(),
                });
            }
            Ok(packages) => direct.push((rule, polarity, packages)),
            Err(errors) => {
                if let Some(error) = errors.into_iter().next() {
                    refusal.get_or_insert(DevError::Config(error));
                }
            }
        }
    }

    let mut violations = Vec::new();
    for (rule, polarity, packages) in direct {
        for pkg in packages {
            checked.insert(pkg.name.as_str());
            check_package(pkg, rule, &polarity, &mut violations, &mut refusal);
        }
    }

    Ok(DependencyReport {
        rules: rules.len(),
        checked_packages: checked.len(),
        violations,
        resolved: jobs,
        refusal,
    })
}

fn check_package(
    pkg: &CargoPackage,
    rule: &DependencyRule,
    polarity: &RulePolarity<'_>,
    violations: &mut Vec<DependencyViolation>,
    refusal: &mut Option<DevError>,
) {
    for dep in &pkg.dependencies {
        // Cargo gives the package name and the manifest rename separately.
        if !polarity.violates(&dep.name) || rule.optional.is_some_and(|want| dep.optional != want) {
            continue;
        }
        if !rule.kinds.is_empty() {
            // A kind filter needs a known kind to decide this edge. With
            // every kind in scope, the decision only needs the name and
            // optional flag.
            if dep.kind == DependencyKind::Unknown {
                refusal.get_or_insert_with(|| {
                    dep.unknown_kind_error(&pkg.name, "applying a `kinds` filter")
                });
                continue;
            }
            if !rule.kinds.contains(&dep.kind) {
                continue;
            }
        }
        violations.push(DependencyViolation {
            rule: rule.name.clone(),
            from: pkg.name.clone(),
            to: dep.name.clone(),
            alias: dep.rename.clone(),
            kind: dep.kind,
            target: dep.target.clone(),
            optional: dep.optional,
        });
    }
}

struct WorkspacePackages<'a> {
    metadata: &'a CargoMetadata,
    all: Vec<&'a CargoPackage>,
    by_name: BTreeMap<&'a str, &'a CargoPackage>,
}

impl<'a> WorkspacePackages<'a> {
    fn new(metadata: &'a CargoMetadata) -> Self {
        let all: Vec<_> = metadata
            .packages
            .iter()
            .filter(|pkg| metadata.is_member(&pkg.id))
            .collect();
        let by_name = all.iter().map(|pkg| (pkg.name.as_str(), *pkg)).collect();
        Self {
            metadata,
            all,
            by_name,
        }
    }

    /// One rule's `from` and `from_paths` set with `except` applied, alongside every
    /// selector error.
    fn resolve(
        &self,
        rule: &'a DependencyRule,
        label: &str,
    ) -> (Vec<&'a CargoPackage>, Vec<String>) {
        let mut errors = Vec::new();
        let mut selected = BTreeSet::new();
        // The union with "*" already contains the entire workspace. Preserve
        // existing mixed selectors, including spare names for other trees.
        let mut candidates = if rule.from.iter().any(|name| name == "*") {
            selected.extend(self.by_name.keys().copied());
            self.all.clone()
        } else {
            let mut pkgs = Vec::new();
            let mut seen = BTreeSet::new();
            for from in &rule.from {
                if !seen.insert(from.as_str()) {
                    continue;
                }
                match self.by_name.get(from.as_str()) {
                    Some(pkg) => {
                        selected.insert(pkg.name.as_str());
                        pkgs.push(*pkg);
                    }
                    None => errors.push(format!(
                        "[[dependency_rule]] {label} references package '{from}' in `from`, \
                         but cargo metadata has no workspace package with that name"
                    )),
                }
            }
            pkgs
        };
        // Every path glob must select a member, even beside "*": a typo must
        // not leave the rule armed only by the wildcard.
        let field = format!("[[dependency_rule]] {label} `from_paths`");
        match crate::member_paths::match_members(self.metadata, &rule.from_paths, &field) {
            Ok(matches) => {
                for matched in matches {
                    if matched.members.is_empty() {
                        errors.push(crate::member_paths::dead_glob(&field, matched.glob));
                    }
                    for pkg in matched.members {
                        if selected.insert(pkg.name.as_str()) {
                            candidates.push(pkg);
                        }
                    }
                }
            }
            Err(error) => errors.push(error.to_string()),
        }
        // Check against the names that did resolve so a missing `from` cannot
        // hide a bad `except`. Preserve the authored order of the first error.
        let mut except = BTreeSet::new();
        for name in &rule.except {
            if except.insert(name.as_str()) && !selected.contains(name.as_str()) {
                errors.push(format!(
                    "[[dependency_rule]] {label} except entry {name:?} matches no package selected by `from`"
                ));
            }
        }
        candidates.retain(|pkg| !except.contains(pkg.name.as_str()));
        (candidates, errors)
    }

    /// [`Self::resolve`], then, for a resolved rule, every root its sweep
    /// does not select. The sweep's whole selection is resolved together, so
    /// a root outside it would be judged in a graph the sweep never builds.
    fn resolve_scoped(
        &self,
        rule: &'a DependencyRule,
        label: &str,
        scopes: &SweepScopes,
    ) -> Result<Vec<&'a CargoPackage>, Vec<String>> {
        let (packages, mut errors) = self.resolve(rule, label);
        if let Some(sweep) = &rule.sweep {
            let Some(selected) = scopes.selected(sweep, self.metadata) else {
                errors.push(format!(
                    "[[dependency_rule]] {label} names sweep {sweep:?}, which is no [[check]] or [[lint_sweep]]"
                ));
                return Err(errors);
            };
            for package in &packages {
                if selected.contains(&package.name) {
                    continue;
                }
                let selection = if selected.is_empty() {
                    "no package".to_owned()
                } else {
                    selected.iter().cloned().collect::<Vec<_>>().join(", ")
                };
                errors.push(format!(
                    "[[dependency_rule]] {label} roots package '{}' outside sweep {sweep:?}, which selects {selection}",
                    package.name
                ));
            }
        }
        if errors.is_empty() {
            Ok(packages)
        } else {
            Err(errors)
        }
    }
}

/// Every selector error across `rules`, for `brokkr check --audit`: the
/// refusals the dependency-rules phase would raise, all of them rather than
/// the first. Names in `forbid`/`allow` matching no dependency are not
/// findings - absence is never a violation.
pub fn selector_findings(
    metadata: &CargoMetadata,
    rules: &[DependencyRule],
    scopes: &SweepScopes,
) -> Vec<String> {
    let workspace = WorkspacePackages::new(metadata);
    rules
        .iter()
        .enumerate()
        .filter_map(|(index, rule)| {
            workspace
                .resolve_scoped(rule, &rule_label(rule, index), scopes)
                .err()
        })
        .flatten()
        .collect()
}

pub fn format_violation(v: &DependencyViolation) -> String {
    let mut out = String::new();
    if let Some(rule) = &v.rule {
        out.push_str(&format!("[{rule}] "));
    }
    out.push_str(&format!("{} -> {}", v.from, v.to));
    if let Some(alias) = &v.alias {
        out.push_str(&format!(" as {alias}"));
    }
    out.push_str(&format!(" ({})", v.kind.as_str()));
    if let Some(target) = &v.target {
        out.push_str(&format!(" target {target}"));
    }
    if v.optional {
        out.push_str(" optional");
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn metadata() -> CargoMetadata {
        serde_json::from_str(
            r#"{
  "packages": [
    {
      "name": "app",
      "id": "path+file:///repo/crates/app#0.1.0",
      "dependencies": [
        {
          "name": "db",
          "rename": null,
          "kind": null,
          "target": null,
          "optional": false
        },
        {
          "name": "service-state",
          "rename": "service_state",
          "kind": "dev",
          "target": "cfg(unix)",
          "optional": true
        }
      ]
    },
    {
      "name": "db",
      "id": "path+file:///repo/crates/db#0.1.0",
      "dependencies": []
    },
    {
      "name": "service-state",
      "id": "path+file:///repo/crates/service-state#0.1.0",
      "dependencies": []
    }
  ],
  "workspace_members": [
    "path+file:///repo/crates/app#0.1.0",
    "path+file:///repo/crates/db#0.1.0",
    "path+file:///repo/crates/service-state#0.1.0"
  ]
}"#,
        )
        .unwrap()
    }

    #[test]
    fn direct_forbidden_dependency_is_reported() {
        let rules = vec![DependencyRule {
            name: Some("app-db-boundary".into()),
            from: vec!["app".into()],
            forbid: Some(vec!["db".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: Vec::new(),
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }];
        let report = check_metadata(&metadata(), &rules).unwrap();
        assert_eq!(report.violations.len(), 1);
        let violation = &report.violations[0];
        assert_eq!(violation.from, "app");
        assert_eq!(violation.to, "db");
        assert_eq!(violation.kind, DependencyKind::Normal);
    }

    fn no_sweeps() -> SweepScopes {
        SweepScopes(BTreeMap::new())
    }

    fn sweeps(entries: &[(&str, &[&str])]) -> SweepScopes {
        SweepScopes(
            entries
                .iter()
                .map(|(name, packages)| {
                    (
                        (*name).to_owned(),
                        packages.iter().map(|p| (*p).to_owned()).collect(),
                    )
                })
                .collect(),
        )
    }

    fn resolved_rule(from: &[&str], sweep: &str) -> DependencyRule {
        DependencyRule {
            sweep: Some(sweep.into()),
            ..selector_rule(from, &[])
        }
    }

    #[test]
    fn a_resolved_rule_becomes_a_job_and_judges_no_direct_edge() {
        let rules = [resolved_rule(&["app"], "core")];
        let report =
            evaluate_metadata(&metadata(), &rules, &sweeps(&[("core", &["app", "db"])])).unwrap();
        assert!(report.refusal.is_none());
        // app depends on db directly, but a resolved rule leaves that to the
        // sweep's graph.
        assert!(report.violations.is_empty());
        assert_eq!(report.resolved.len(), 1);
        assert_eq!(
            report.resolved[0].roots,
            [(
                "path+file:///repo/crates/app#0.1.0".to_owned(),
                "app".to_owned()
            )]
        );
        assert_eq!(report.checked_packages, 1);
    }

    #[test]
    fn audit_checks_remaining_roots_after_selector_errors() {
        let mut rule = resolved_rule(&["lib-a", "missing", "lib-b"], "core");
        rule.from_paths = vec!["absent/*".into()];
        rule.except = vec!["lib-b".into(), "unknown".into()];
        let scopes = sweeps(&[("core", &["tool"])]);
        let findings = selector_findings(&path_metadata(), &[rule], &scopes);
        assert!(findings.iter().any(|f| f.contains("missing")));
        assert!(findings.iter().any(|f| f.contains("absent/*")));
        assert!(findings.iter().any(|f| f.contains("unknown")));
        assert!(findings.iter().any(|f| f.contains("'lib-a' outside sweep")));
        assert!(!findings.iter().any(|f| f.contains("'lib-b' outside sweep")));
    }

    #[test]
    fn a_resolved_root_outside_its_sweep_is_a_selector_error() {
        let rules = [resolved_rule(&["app", "db"], "core")];
        let scopes = sweeps(&[("core", &["app"])]);
        let findings = selector_findings(&metadata(), &rules, &scopes);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].contains("'db' outside sweep \"core\""),
            "{findings:?}"
        );
        let report = evaluate_metadata(&metadata(), &rules, &scopes).unwrap();
        assert!(report.refusal.is_some() && report.resolved.is_empty());
    }

    #[test]
    fn a_sweep_package_spec_selects_its_package_by_name() {
        for (spec, name) in [
            ("app", "app"),
            ("app@0.1.0", "app"),
            (
                "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0",
                "serde",
            ),
            ("path+file:///repo/crates/app#0.1.0", "app"),
            ("https://github.com/x/app", "app"),
            ("git+https://github.com/x/repo?rev=abc#app", "app"),
        ] {
            assert_eq!(spec_name(spec), name, "{spec}");
        }
        let rules = [resolved_rule(&["app"], "core")];
        let scopes = sweeps(&[("core", &["app@0.1.0"])]);
        assert!(selector_findings(&metadata(), &rules, &scopes).is_empty());
    }

    #[test]
    fn an_unscoped_sweep_selects_the_default_members() {
        let mut metadata = metadata();
        metadata.workspace_default_members = Some(vec![metadata.workspace_members[0].clone()]);
        let scopes = sweeps(&[("all", &[])]);
        let inside = [resolved_rule(&["app"], "all")];
        assert!(selector_findings(&metadata, &inside, &scopes).is_empty());
        let outside = [resolved_rule(&["db"], "all")];
        let findings = selector_findings(&metadata, &outside, &scopes);
        assert!(findings[0].contains("which selects app"), "{findings:?}");
    }

    fn selector_rule(from: &[&str], except: &[&str]) -> DependencyRule {
        DependencyRule {
            name: None,
            from: from.iter().map(|s| (*s).to_owned()).collect(),
            forbid: Some(vec!["db".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: except.iter().map(|s| (*s).to_owned()).collect(),
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }
    }

    /// A workspace with libraries under crates/ and a binary under bins/,
    /// each depending on anyhow.
    fn path_metadata() -> CargoMetadata {
        let pkg = |name: &str, dir: &str| {
            format!(
                r#"{{"name": "{name}", "id": "{name}", "manifest_path": "/repo/{dir}/Cargo.toml",
                "dependencies": [{{"name": "anyhow", "rename": null, "kind": null, "target": null, "optional": false}}]}}"#
            )
        };
        serde_json::from_str(&format!(
            r#"{{"workspace_root": "/repo", "packages": [{}, {}, {}],
            "workspace_members": ["lib-a", "lib-b", "tool"]}}"#,
            pkg("lib-a", "crates/a"),
            pkg("lib-b", "crates/b"),
            pkg("tool", "bins/tool"),
        ))
        .unwrap()
    }

    fn path_rule(from: &[&str], from_paths: &[&str], except: &[&str]) -> DependencyRule {
        DependencyRule {
            from_paths: from_paths.iter().map(|s| (*s).to_owned()).collect(),
            forbid: Some(vec!["anyhow".into()]),
            ..selector_rule(from, except)
        }
    }

    fn flagged(rule: DependencyRule) -> Vec<String> {
        let report = check_metadata(&path_metadata(), &[rule]).unwrap();
        report.violations.into_iter().map(|v| v.from).collect()
    }

    #[test]
    fn from_paths_selects_members_by_package_directory() {
        assert_eq!(
            flagged(path_rule(&[], &["crates/*"], &[])),
            ["lib-a", "lib-b"]
        );
        // Unioned with names, each package once.
        assert_eq!(
            flagged(path_rule(&["tool", "lib-a"], &["crates/*"], &[])),
            ["tool", "lib-a", "lib-b"]
        );
        // `except` names still apply to what the paths selected.
        assert_eq!(
            flagged(path_rule(&[], &["crates/*"], &["lib-b"])),
            ["lib-a"]
        );
    }

    #[test]
    fn a_from_paths_glob_selecting_no_member_is_refused_even_beside_the_wildcard() {
        for from in [&[][..], &["*"][..]] {
            let rule = path_rule(from, &["crates/*", "cratess/*"], &[]);
            let rules = [rule];
            let error = check_metadata(&path_metadata(), &rules)
                .unwrap_err()
                .to_string();
            assert!(error.contains("\"cratess/*\""), "{error}");
            let findings = selector_findings(&path_metadata(), &rules, &no_sweeps());
            assert_eq!(findings.len(), 1, "{findings:?}");
        }
    }

    #[test]
    fn selector_findings_report_every_bad_selector_and_keep_the_wildcard() {
        let rules = vec![
            // Two missing `from` names, and an except outside what did resolve.
            selector_rule(&["ghost", "app", "phantom"], &["nowhere"]),
            // `*` is the whole workspace; the extra name is not looked up.
            selector_rule(&["*", "ghost"], &["db"]),
            // An except outside `from`.
            selector_rule(&["app"], &["db"]),
        ];
        let findings = selector_findings(&metadata(), &rules, &no_sweeps());
        assert_eq!(findings.len(), 4, "{findings:?}");
        assert!(findings[0].contains("'ghost'") && findings[1].contains("'phantom'"));
        assert!(findings[2].contains("except entry \"nowhere\""));
        assert!(findings[3].contains("except entry \"db\""));
        // The phase still refuses with the first of them.
        let err = check_metadata(&metadata(), &rules).unwrap_err().to_string();
        assert!(err.contains("'ghost'"), "{err}");
    }

    #[test]
    fn rule_can_forbid_multiple_dependencies() {
        let rules = vec![DependencyRule {
            name: None,
            from: vec!["app".into()],
            forbid: Some(vec!["db".into(), "service-state".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: Vec::new(),
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }];
        let report = check_metadata(&metadata(), &rules).unwrap();
        assert_eq!(report.violations.len(), 2);
        assert_eq!(report.violations[1].alias.as_deref(), Some("service_state"));
        assert_eq!(report.violations[1].kind, DependencyKind::Dev);
        assert!(report.violations[1].optional);
    }

    #[test]
    fn missing_from_package_is_a_config_error() {
        let rules = vec![DependencyRule {
            name: None,
            from: vec!["missing".into()],
            forbid: Some(vec!["db".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: Vec::new(),
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }];
        let err = check_metadata(&metadata(), &rules).unwrap_err().to_string();
        assert!(err.contains("missing"), "got: {err}");
    }

    #[test]
    fn wildcard_from_scans_all_workspace_packages_minus_except() {
        // Only `app` depends on `db`. `from = "*"` scans every workspace
        // package and flags it; `except = ["app"]` then clears it.
        let rules = vec![DependencyRule {
            name: None,
            from: vec!["*".into()],
            forbid: Some(vec!["db".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: Vec::new(),
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }];
        assert_eq!(
            check_metadata(&metadata(), &rules)
                .unwrap()
                .violations
                .len(),
            1
        );

        let excepted = vec![DependencyRule {
            name: None,
            from: vec!["*".into()],
            forbid: Some(vec!["db".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: vec!["app".into()],
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }];
        assert!(
            check_metadata(&metadata(), &excepted)
                .unwrap()
                .violations
                .is_empty()
        );
    }

    #[test]
    fn unmatched_except_is_a_config_error() {
        let rules = vec![DependencyRule {
            name: None,
            from: vec!["*".into()],
            forbid: Some(vec!["db".into()]),
            allow: None,
            from_paths: Vec::new(),
            except: vec!["missing".into()],
            kinds: Vec::new(),
            optional: None,
            sweep: None,
        }];
        let error = check_metadata(&metadata(), &rules).unwrap_err().to_string();
        assert!(error.contains("except entry \"missing\""), "got: {error}");
    }

    /// Build an `app` rule forbidding `to`, scoped by `kinds` / `optional`.
    fn app_rule(to: &str, kinds: Vec<DependencyKind>, optional: Option<bool>) -> DependencyRule {
        DependencyRule {
            name: None,
            from: vec!["app".into()],
            forbid: Some(vec![to.into()]),
            allow: None,
            from_paths: Vec::new(),
            except: Vec::new(),
            kinds,
            optional,
            sweep: None,
        }
    }

    #[test]
    fn kinds_normal_allows_a_dev_dependency() {
        // `service-state` is a dev-dependency of `app`; `kinds = ["normal"]`
        // means the dev-dep is fine, while a normal dep (`db`) still trips.
        let dev = vec![app_rule(
            "service-state",
            vec![DependencyKind::Normal],
            None,
        )];
        assert!(
            check_metadata(&metadata(), &dev)
                .unwrap()
                .violations
                .is_empty()
        );

        let normal = vec![app_rule("db", vec![DependencyKind::Normal], None)];
        assert_eq!(
            check_metadata(&metadata(), &normal)
                .unwrap()
                .violations
                .len(),
            1
        );
    }

    #[test]
    fn kinds_dev_matches_only_the_dev_dependency() {
        // The inverse scope: `kinds = ["dev"]` catches `service-state` (dev)
        // but not `db` (normal).
        let dev = vec![app_rule("service-state", vec![DependencyKind::Dev], None)];
        assert_eq!(
            check_metadata(&metadata(), &dev).unwrap().violations.len(),
            1
        );

        let normal = vec![app_rule("db", vec![DependencyKind::Dev], None)];
        assert!(
            check_metadata(&metadata(), &normal)
                .unwrap()
                .violations
                .is_empty()
        );
    }

    #[test]
    fn optional_false_matches_only_non_optional_deps() {
        // `optional = false` matches only non-optional deps: `db` (optional
        // false) trips, `service-state` (optional true) does not - i.e. the
        // rule fires on deps that are declared non-optional.
        let db = vec![app_rule("db", Vec::new(), Some(false))];
        assert_eq!(
            check_metadata(&metadata(), &db).unwrap().violations.len(),
            1
        );

        let svc = vec![app_rule("service-state", Vec::new(), Some(false))];
        assert!(
            check_metadata(&metadata(), &svc)
                .unwrap()
                .violations
                .is_empty()
        );
    }

    /// Build an allow-list rule over `from`.
    fn allow_rule(from: &[&str], allow: &[&str], kinds: Vec<DependencyKind>) -> DependencyRule {
        DependencyRule {
            name: Some("leaf".into()),
            from: from.iter().map(|s| (*s).to_owned()).collect(),
            forbid: None,
            allow: Some(allow.iter().map(|s| (*s).to_owned()).collect()),
            from_paths: Vec::new(),
            except: Vec::new(),
            kinds,
            optional: None,
            sweep: None,
        }
    }

    #[test]
    fn allow_flags_every_unlisted_dependency() {
        // `app` depends on `db` (normal) and `service-state` (dev); allowing
        // only `db` flags `service-state`, reported by real name + rename.
        let rules = vec![allow_rule(&["app"], &["db"], Vec::new())];
        let report = check_metadata(&metadata(), &rules).unwrap();
        assert_eq!(report.violations.len(), 1);
        let v = &report.violations[0];
        assert_eq!(v.rule.as_deref(), Some("leaf"));
        assert_eq!(v.to, "service-state");
        assert_eq!(v.alias.as_deref(), Some("service_state"));
    }

    #[test]
    fn allow_is_judged_by_real_name_not_rename() {
        // Listing the rename key does not permit the renamed package.
        let rules = vec![allow_rule(&["app"], &["db", "service_state"], Vec::new())];
        assert_eq!(
            check_metadata(&metadata(), &rules)
                .unwrap()
                .violations
                .len(),
            1
        );
    }

    #[test]
    fn allow_scoped_by_kinds_leaves_dev_deps_unconstrained() {
        let rules = vec![allow_rule(&["app"], &["db"], vec![DependencyKind::Normal])];
        assert!(
            check_metadata(&metadata(), &rules)
                .unwrap()
                .violations
                .is_empty()
        );
    }

    #[test]
    fn allow_empty_list_and_unused_entries() {
        // `allow = []` means no dependencies at all: both of `app`'s edges trip.
        let none = vec![allow_rule(&["app"], &[], Vec::new())];
        assert_eq!(
            check_metadata(&metadata(), &none).unwrap().violations.len(),
            2
        );

        // An entry nothing depends on is not an error; leaves pass trivially.
        let unused = vec![allow_rule(&["db", "service-state"], &["libc"], Vec::new())];
        assert!(
            check_metadata(&metadata(), &unused)
                .unwrap()
                .violations
                .is_empty()
        );
    }

    #[test]
    fn allow_with_wildcard_from_and_except() {
        let rules = vec![DependencyRule {
            from_paths: Vec::new(),
            except: vec!["app".into()],
            ..allow_rule(&["*"], &[], Vec::new())
        }];
        assert!(
            check_metadata(&metadata(), &rules)
                .unwrap()
                .violations
                .is_empty()
        );
    }

    // An unknown kind never reaches the phase: the config loader refuses it.
    #[test]
    fn unknown_kind_is_a_config_error() {
        let err = toml::from_str::<DependencyRule>(
            "from = \"app\"\nforbid = [\"db\"]\nkinds = [\"regular\"]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("regular"), "got: {err}");
        assert!(err.contains("normal"), "got: {err}");
        let one = toml::from_str::<DependencyRule>(
            "from = \"app\"\nforbid = [\"db\"]\nkinds = \"dev\"\n",
        )
        .unwrap();
        assert_eq!(one.kinds, vec![DependencyKind::Dev]);
    }
}
