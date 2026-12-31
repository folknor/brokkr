//! `[[dependency_rule]]`: Cargo dependency boundaries `brokkr check` enforces.

use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::error::DevError;

/// One `[[dependency_rule]]` entry: a direct Cargo dependency that must
/// not exist.
///
/// A rule has one polarity: `forbid` (the listed crates are violations) or
/// `allow` (every crate *not* listed is a violation). `allow` exists because a
/// forbid-list leaf boundary fails open - a crate added later is permitted
/// until someone remembers to extend every list.
///
/// `from` names one or more workspace packages, or the wildcard `"*"` for
/// every workspace package. `forbid` names package dependencies that are
/// illegal for those packages - typically an external crate you want to keep
/// out of a boundary (e.g. `forbid = "tokio"` for sync core crates). `except`
/// removes packages from the `from` set, which pairs with `from = "*"` to
/// express "no crate may depend on X, except these". `from`, `forbid`, and
/// `except` each accept a single string or an array of strings.
///
/// `kinds` and `optional` scope *which* occurrence of a forbidden dependency
/// trips the rule - both filter the same present-dep match (absence is never a
/// violation), so they express manifest conventions like "tokio is fine as a
/// dev-dependency" or "tokio must be optional":
///
/// - `kinds` restricts the rule to specific dependency kinds (`normal` / `dev`
///   / `build`). Unset = every kind (the historical behavior). `kinds =
///   ["normal"]` means a forbidden crate is only a violation as a regular
///   dependency - a `[dev-dependencies]` entry is allowed. Kept an explicit
///   opt-in rather than a default so a rule never silently stops flagging a
///   dev-dep it used to catch.
/// - `optional` (when set) restricts the rule to deps whose `optional` flag
///   equals it. `optional = false` matches only non-optional deps, i.e. "if
///   this crate is present it must be `optional = true`, or it's a violation".
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencyRule {
    /// Optional human label surfaced in violation output.
    pub name: Option<String>,
    /// Workspace package(s) whose direct dependency list is checked, or `"*"`
    /// for all workspace packages. May be empty when `from_paths` is set.
    #[serde(default, deserialize_with = "string_or_vec")]
    pub from: Vec<String>,
    /// Globs over workspace members' package directories, relative to the
    /// cargo workspace root (`crate::member_paths`), adding every member
    /// they select - present or added later - to the `from` set. Each glob
    /// must select at least one member, even beside `from = "*"`.
    #[serde(default, deserialize_with = "string_or_vec")]
    pub from_paths: Vec<String>,
    /// Keep both authored fields so the parser can diagnose a missing or
    /// duplicate polarity. The evaluator uses RulePolarity after validation.
    ///
    /// Package names that may not appear in `from`'s direct dependencies.
    /// Exactly one of `forbid` / `allow` is set (enforced by the parser).
    #[serde(default, deserialize_with = "opt_string_or_vec")]
    pub forbid: Option<Vec<String>>,
    /// The allow-list polarity: every in-scope direct dependency of `from`
    /// whose real package name is not listed is a violation. May be empty
    /// (`allow = []` - no in-scope dependencies at all). Unlisted-but-unused
    /// entries are fine: the list states what is permitted, not required.
    #[serde(default, deserialize_with = "opt_string_or_vec")]
    pub allow: Option<Vec<String>>,
    /// Workspace packages to drop from the `from` set (mainly for
    /// `from = "*"`). Empty by default.
    #[serde(default, deserialize_with = "string_or_vec")]
    pub except: Vec<String>,
    /// Dependency kinds the rule applies to (`normal` / `dev` / `build`). Empty
    /// = all kinds. Parsed at load; a single string or an array.
    #[serde(default, deserialize_with = "dependency_kinds")]
    pub kinds: Vec<crate::deps::DependencyKind>,
    /// When set, only match deps whose `optional` flag equals this. `false`
    /// expresses "must be optional". Unset = match regardless.
    #[serde(default)]
    pub optional: Option<bool>,
    /// A `[[check]]` or `[[lint_sweep]]` name. When set, the rule judges what
    /// that sweep's own cargo would compile - its resolved unit graph under
    /// its packages, features, unification, profile, target and env -
    /// transitively, instead of the declared direct edges
    /// (`crate::dependency_rules::resolved`).
    #[serde(default)]
    pub sweep: Option<String>,
}

/// `kinds`: one kind or a list, each parsed into a [`crate::deps::DependencyKind`]
/// at load, so an unknown spelling fails the config rather than the phase.
fn dependency_kinds<'de, D>(deserializer: D) -> Result<Vec<crate::deps::DependencyKind>, D::Error>
where
    D: Deserializer<'de>,
{
    string_or_vec(deserializer)?
        .iter()
        .map(|kind| {
            crate::deps::DependencyKind::parse_config(kind).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "unknown kind {kind:?} in `kinds`; expected \"normal\", \"dev\" or \"build\""
                ))
            })
        })
        .collect()
}

fn opt_string_or_vec<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    string_or_vec(deserializer).map(Some)
}

fn string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct StringOrVec;

    impl<'de> Visitor<'de> for StringOrVec {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a string or an array of strings")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(vec![value.to_owned()])
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(vec![value])
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut out = Vec::new();
            while let Some(value) = seq.next_element::<String>()? {
                out.push(value);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(StringOrVec)
}

/// Parse the optional `[[dependency_rule]]` array of tables.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<DependencyRule>, DevError> {
    let Some(value) = table.get("dependency_rule") else {
        return Ok(Vec::new());
    };
    if value.is_table() {
        return Err(DevError::Config(
            "[dependency_rule] (table form) is not supported. Use one or \
             more `[[dependency_rule]]` array-of-table entries with `from` \
             and `forbid` or `allow`."
                .into(),
        ));
    }

    let rules: Vec<DependencyRule> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[dependency_rule]]: {e}")))?;

    for (idx, rule) in rules.iter().enumerate() {
        let label = crate::dependency_rules::rule_label(rule, idx);
        if rule
            .name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has empty `name`"
            )));
        }
        if rule.from.is_empty() && rule.from_paths.is_empty() {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has empty `from` list and no `from_paths`"
            )));
        }
        if rule.from.iter().any(|value| value.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {label} has blank string in `from`"
            )));
        }
        crate::member_paths::validate(
            &rule.from_paths,
            &format!("[[dependency_rule]] {label} `from_paths`"),
        )?;
        crate::dependency_rules::RulePolarity::from_config(rule, &label)?;
        if let Some(sweep) = &rule.sweep {
            validate_resolved(rule, sweep, &label)?;
        }
    }

    Ok(rules)
}

/// The keys a resolved (`sweep`) rule refuses, and why each would mislead.
fn validate_resolved(rule: &DependencyRule, sweep: &str, label: &str) -> Result<(), DevError> {
    use crate::deps::DependencyKind;
    if sweep.trim().is_empty() {
        return Err(DevError::Config(format!(
            "[[dependency_rule]] {label} has blank `sweep`"
        )));
    }
    if rule.allow.is_some() {
        return Err(DevError::Config(format!(
            "[[dependency_rule]] {label} sets `sweep` and `allow`. A resolved rule judges every \
             package the sweep reaches, so an allow list would have to name the whole transitive \
             graph. Use `forbid`, or omit `sweep` to allow-list the declared direct dependencies."
        )));
    }
    if rule.optional.is_some() {
        return Err(DevError::Config(format!(
            "[[dependency_rule]] {label} sets `sweep` and `optional`. A resolved graph holds only \
             the dependencies the sweep's features activate, so no edge in it is optional. Omit \
             `sweep` to judge the manifest's optional flags."
        )));
    }
    let has = |kind| rule.kinds.contains(&kind);
    if has(DependencyKind::Dev) && !has(DependencyKind::Normal) {
        return Err(DevError::Config(format!(
            "[[dependency_rule]] {label} sets `sweep` and includes dev without normal. Cargo's \
             unit graph does not tell every dev edge from a normal one: a crate declared both \
             ways is one edge, and a test harness looks like its library. Include normal, or \
             omit `sweep` to check declared direct dependencies across all targets."
        )));
    }
    Ok(())
}

/// Every resolved rule's `sweep` must name a configured `[[check]]` or
/// `[[lint_sweep]]`. Run after both catalogues are parsed.
pub(super) fn validate_sweep_names(
    rules: &[DependencyRule],
    checks: &[super::check::CheckEntry],
    lint_sweeps: &[super::check::LintSweep],
) -> Result<(), DevError> {
    for (idx, rule) in rules.iter().enumerate() {
        let Some(sweep) = &rule.sweep else {
            continue;
        };
        let known =
            checks.iter().any(|c| &c.name == sweep) || lint_sweeps.iter().any(|l| &l.name == sweep);
        if !known {
            let mut names: Vec<&str> = checks
                .iter()
                .map(|c| c.name.as_str())
                .chain(lint_sweeps.iter().map(|l| l.name.as_str()))
                .collect();
            names.sort_unstable();
            let configured = if names.is_empty() {
                "none is configured".to_owned()
            } else {
                format!("configured: {}", names.join(", "))
            };
            return Err(DevError::Config(format!(
                "[[dependency_rule]] {} names sweep {sweep:?}, which is no [[check]] or \
                 [[lint_sweep]] ({configured})",
                crate::dependency_rules::rule_label(rule, idx)
            )));
        }
    }
    Ok(())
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
    fn parse_dependency_rules_accepts_single_or_array_values() {
        let table = root_table(
            r#"
project = "ratatoskr"

[[dependency_rule]]
name = "app-db"
from = "app"
forbid = ["db", "service-state"]
"#,
        );
        let rules = parse(&table).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name.as_deref(), Some("app-db"));
        assert_eq!(rules[0].from, vec!["app"]);
        assert_eq!(
            rules[0].forbid.as_deref(),
            Some(&["db".to_owned(), "service-state".to_owned()][..])
        );
        assert!(rules[0].allow.is_none());
    }

    #[test]
    fn parse_dependency_rules_accepts_allow_including_empty() {
        let table = root_table(
            r#"
project = "ratatoskr"

[[dependency_rule]]
from = ["a", "b"]
allow = "libc"

[[dependency_rule]]
from = "c"
allow = []
"#,
        );
        let rules = parse(&table).unwrap();
        assert_eq!(rules[0].allow.as_deref(), Some(&["libc".to_owned()][..]));
        assert_eq!(rules[1].allow.as_deref(), Some(&[][..]));
    }

    #[test]
    fn parse_dependency_rules_requires_exactly_one_polarity() {
        let both = root_table(
            r#"
project = "ratatoskr"

[[dependency_rule]]
from = "a"
forbid = "db"
allow = "libc"
"#,
        );
        let err = parse(&both).unwrap_err().to_string();
        assert!(err.contains("both `forbid` and `allow`"), "got: {err}");

        let neither = root_table(
            r#"
project = "ratatoskr"

[[dependency_rule]]
from = "a"
"#,
        );
        let err = parse(&neither).unwrap_err().to_string();
        assert!(err.contains("`forbid` or `allow`"), "got: {err}");
    }

    fn parse_err(body: &str) -> String {
        let table = root_table(&format!("project = \"ratatoskr\"\n{body}"));
        parse(&table).unwrap_err().to_string()
    }

    #[test]
    fn a_resolved_rule_refuses_allow_optional_and_dev_without_normal() {
        let err = parse_err("[[dependency_rule]]\nsweep = \"core\"\nfrom = \"a\"\nallow = []\n");
        assert!(err.contains("`sweep` and `allow`"), "got: {err}");
        let err = parse_err(
            "[[dependency_rule]]\nsweep = \"core\"\nfrom = \"a\"\nforbid = \"b\"\noptional = false\n",
        );
        assert!(err.contains("`sweep` and `optional`"), "got: {err}");
        for kinds in ["[\"dev\"]", "[\"dev\", \"build\"]"] {
            let err = parse_err(&format!(
                "[[dependency_rule]]\nsweep = \"core\"\nfrom = \"a\"\nforbid = \"b\"\nkinds = {kinds}\n"
            ));
            assert!(err.contains("dev without normal"), "got: {err}");
        }
        let err = parse_err("[[dependency_rule]]\nsweep = \" \"\nfrom = \"a\"\nforbid = \"b\"\n");
        assert!(err.contains("blank `sweep`"), "got: {err}");
    }

    #[test]
    fn a_resolved_rule_accepts_every_kind_set_with_normal_or_without_dev() {
        for kinds in [
            "[]",
            "[\"normal\"]",
            "[\"build\"]",
            "[\"normal\", \"build\"]",
            "[\"normal\", \"dev\"]",
            "[\"normal\", \"dev\", \"build\"]",
        ] {
            let table = root_table(&format!(
                "project = \"ratatoskr\"\n[[dependency_rule]]\nsweep = \"core\"\nfrom = \"a\"\nforbid = \"b\"\nkinds = {kinds}\n"
            ));
            let rules = parse(&table).unwrap();
            assert_eq!(rules[0].sweep.as_deref(), Some("core"));
        }
    }

    #[test]
    fn a_resolved_rule_must_name_a_configured_sweep() {
        let table = root_table(
            "project = \"ratatoskr\"\n[[dependency_rule]]\nsweep = \"core\"\nfrom = \"a\"\nforbid = \"b\"\n",
        );
        let rules = parse(&table).unwrap();
        let err = validate_sweep_names(&rules, &[], &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("names sweep \"core\"") && err.contains("none is configured"),
            "{err}"
        );
        let known = root_table(
            "project = \"ratatoskr\"\n[[check]]\nname = \"core\"\nresolve = \"workspace\"\n[[dependency_rule]]\nsweep = \"core\"\nfrom = \"a\"\nforbid = \"b\"\n",
        );
        let config = parse_dev_config(&known);
        assert!(config.is_ok(), "{:?}", config.err());
        let unknown = root_table(
            "project = \"ratatoskr\"\n[[check]]\nname = \"core\"\nresolve = \"workspace\"\n[[dependency_rule]]\nsweep = \"cor\"\nfrom = \"a\"\nforbid = \"b\"\n",
        );
        let err = parse_dev_config(&unknown).err().unwrap().to_string();
        assert!(err.contains("configured: core"), "{err}");
    }

    #[test]
    fn parse_dependency_rules_rejects_empty_lists() {
        let table = root_table(
            r#"
project = "ratatoskr"

[[dependency_rule]]
from = []
forbid = "db"
"#,
        );
        let err = parse(&table).unwrap_err().to_string();
        assert!(err.contains("empty `from`"), "got: {err}");
    }
}
