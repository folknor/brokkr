//! `[[textlint]]` and `[textlint_preset.*]`: the authored rule schema, the
//! preset field policy the schema macro derives from it, and the preset
//! merge that runs before a rule deserializes.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::DevError;

/// A context-window gate on a `[[textlint]]` match: filter an already-produced
/// pattern hit by the raw physical lines around it. `lines` is the window depth
/// N (must be >= 1); `pattern` is a regex matched against each raw line in the
/// window (`is_match` per line, no region filtering, no `use`-joining).
///
/// All four gate fields (`except_above` / `except_below` / `require_above` /
/// `require_below`) have the same behavior: the match is suppressed iff the
/// pattern is found in the window; the names differ only to document intent.
///
/// Because the check is per-line, a context pattern that only matches a full
/// single-line attribute can miss a rustfmt-wrapped one
/// (`#[cfg(\n    not(madsim)\n)]`). Write context patterns fragment-tolerant
/// (match `madsim` or `cfg\(test\)`, not the whole attribute) so a wrapped
/// attribute still suppresses within the window. This is the same per-line
/// blindness as the upstream awk hooks, so parity holds.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextWindow {
    /// Window depth: how many physical lines above/below the match to scan.
    /// Must be >= 1 (validated when the rule compiles).
    pub lines: usize,
    /// Regex matched against each raw physical line in the window.
    pub pattern: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextlintPresetField {
    Identity,
    List,
    Scalar,
}

macro_rules! textlint_schema {
    ($($(#[$meta:meta])* $kind:ident $field:ident: $ty:ty,)*) => {
        /// The authored representation after applying presets.
        #[derive(Debug, Clone, Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        pub struct AuthoredTextlintRule {
            $($(#[$meta])* pub $field: $ty,)*
        }

        fn textlint_preset_field(key: &str) -> Option<TextlintPresetField> {
            match key {
                $(stringify!($field) => Some(TextlintPresetField::$kind),)*
                // The parser normalizes the legacy spelling after precedence.
                "skip_test" => Some(TextlintPresetField::Scalar),
                _ => None,
            }
        }
    };
}

textlint_schema! {
    /// Human label surfaced in violation output.
    Identity name: String,
    /// The forbidden pattern (a linear-time `regex`). A match is a violation.
    Identity pattern: String,
    /// Globs for the files this rule scans.
    List paths: Vec<String>,
    /// Globs for files excused from this rule (checked after `paths`). Use it
    /// to skip docs that deliberately show the forbidden pattern, e.g. a style
    /// guide. Empty by default.
    #[serde(default)]
    List exclude: Vec<String>,
    /// Message shown for each violation.
    Identity message: String,
    /// Inline escape hatch: a line containing this literal substring (typically
    /// an author's `// allow-...` comment) is skipped. Optional.
    #[serde(default)]
    Scalar allow_marker: Option<String>,
    /// Widen `allow_marker` to also suppress a match when the marker appears on
    /// one of the N lines *above* it (0 = same line only, the default). For
    /// markers a rustfmt-wrapped construct pushes off the offending line, e.g.
    /// `// log-period-ok` within 3 lines. Requires `allow_marker`.
    #[serde(default)]
    Scalar allow_marker_above: usize,
    /// Lines matching any of these regexes are exempt. Optional.
    #[serde(default)]
    List except: Vec<String>,
    /// Region predicate: only consider lines while the last-seen TOML section
    /// header (`[section]`) equals this. Optional; for `Cargo.toml` rules.
    #[serde(default)]
    Scalar in_toml_section: Option<String>,
    /// Line predicate: only consider lines whose first non-whitespace
    /// character is `|`. Off by default.
    #[serde(default)]
    Scalar table_row_only: bool,
    /// Region predicate: once a line in a file matches this regex, every
    /// *following* line in that file is exempt (the matching line itself is
    /// still checked). Expresses "ignore everything after `#[cfg(test)]`" for
    /// rules that should not fire inside test modules. Optional.
    #[serde(default)]
    Scalar skip_after: Option<String>,
    /// File-scope precondition: the rule only fires in files where at least one
    /// line matches this regex. Expresses "flag bare `Instant::now()` only in
    /// files that import `Instant`" - a cheap stand-in for import-awareness.
    /// Optional.
    #[serde(default)]
    Scalar only_if_file_matches: Option<String>,
    /// Restrict `only_if_file_matches` to lines at or above each candidate match
    /// (mirroring the upstream hook's `sed -n "1,<line>p"`), instead of scanning
    /// the whole file. A match must start on or below the first such line: an import
    /// that only appears *below* the match line - e.g. a `use tokio::net::...`
    /// inside a test module further down - no longer arms the rule for correct
    /// production code above it. Requires `only_if_file_matches`. Off by default
    /// (whole-file scan).
    #[serde(default)]
    Scalar only_if_file_matches_above: bool,
    /// Lexical region the `pattern` is scoped to: `code`, `string`, or
    /// `comment`. Tokenized with Rust syntax, so every `paths` glob must end
    /// in `.rs` (refused at load otherwise). Off = match the whole line. `code` never flags a pattern quoted in a comment/string;
    /// `string` targets message text (e.g. a `", got"` phrasing rule). Only
    /// `pattern` is scoped - `allow_marker`, `except`, and the reported line
    /// stay the physical line. Optional.
    #[serde(default)]
    Scalar region: Option<String>,
    /// Match `pattern` against whole `use ...;` statements instead of physical
    /// lines: a rustfmt-wrapped import is reconstructed onto one line (comments
    /// stripped) before matching, so patterns like `use tracing::.*warn` catch
    /// a multi-line `use` block. The violation is reported at the `use` line,
    /// and `allow_marker` matches on any physical line of the statement.
    /// Reads import-shaped Rust tokens, so every `paths` glob must end in
    /// `.rs`, as for `region`.
    /// Off by default.
    #[serde(default)]
    Scalar join_wrapped_use: bool,
    /// Match `pattern` against the whole file instead of each physical line,
    /// so `\s` and negated classes cross line breaks (a rustfmt-wrapped call).
    /// `^` and `$` still mean line start and end, CRLF reads as LF, and a
    /// violation is reported at the line of the match's first non-whitespace
    /// character. `test_code` and `skip_after` bound what a match may
    /// consume; `region` blanks out-of-region text as the line pass does.
    /// Refused beside `join_wrapped_use`, `table_row_only` and
    /// `in_toml_section`. Off by default.
    #[serde(default)]
    Scalar multiline: bool,
    /// Context gate: suppress the match iff `pattern` is found within `lines`
    /// physical lines *above* it (excluding the match line, clamped at the file
    /// top). All four gates have the same behavior: the match is suppressed iff
    /// the pattern is found in the window; the names differ only to document
    /// intent. Reads raw physical text (no region/join). Optional. Its customer
    /// is a preceding `#[cfg(...)]` attribute exempting the site - write the
    /// pattern fragment-tolerant so a rustfmt-wrapped attribute still matches.
    #[serde(default)]
    Scalar except_above: Option<ContextWindow>,
    /// Context gate: suppress the match iff `pattern` is found within `lines`
    /// physical lines *below* it (excluding the match line, clamped at the file
    /// bottom). All four gates have the same behavior: the match is suppressed
    /// iff the pattern is found in the window; the names differ only to document
    /// intent. Reads raw physical text (no region/join). Optional.
    #[serde(default)]
    Scalar except_below: Option<ContextWindow>,
    /// Context gate: suppress the match iff `pattern` is found within `lines`
    /// physical lines *above* it (excluding the match line, clamped at the file
    /// top). All four gates have the same behavior: the match is suppressed iff
    /// the pattern is found in the window; the names differ only to document
    /// intent. Reads raw physical text (no region/join). Optional.
    #[serde(default)]
    Scalar require_above: Option<ContextWindow>,
    /// Context gate: suppress the match iff `pattern` is found within `lines`
    /// physical lines *below* it (excluding the match line, clamped at the file
    /// bottom). All four gates have the same behavior: the match is suppressed
    /// iff the pattern is found in the window; the names differ only to document
    /// intent. Reads raw physical text (no region/join). Optional. Its customer
    /// is a required token that must follow the match (e.g. `biased;` inside a
    /// `tokio::select!` block), a violation unless it appears in the window.
    #[serde(default)]
    Scalar require_below: Option<ContextWindow>,
    /// Which Rust code `pattern` sees, by the test-code classifier
    /// (`crate::test_code`). `skip` blanks bytes proven absent from every
    /// non-test build - out-of-line `#[cfg(test)]` modules and everything below
    /// them, inline `#[cfg(test)]` items, integration-test targets. `only`
    /// blanks everything else, and also what is proven absent from test builds
    /// too. Composes with `region`; `allow_marker`, `except` and the context
    /// windows still read the raw physical line. Needs a Cargo workspace;
    /// refuses when the workspace holds a construct outside the classifier's
    /// source model. The legacy `skip_test = true` is read as `skip` (see
    /// the textlint parser). Defaults to `include`.
    #[serde(default)]
    Scalar test_code: TestCode,
    /// Exact paths (relative to the project root) this rule must actually
    /// scan: each must be a present, readable text file selected by `paths`
    /// and not `exclude`, admitted by `only_if_file_matches`, and - under
    /// `test_code` - left with some selected code. A listed path that is
    /// not scanned is a violation. The guard against a rule whose scope has
    /// silently stopped covering the files it was written for. Empty by
    /// default.
    #[serde(default)]
    Scalar must_scan: Vec<String>,
    /// Make dead scope a violation of this rule in the textlint phase: every
    /// `paths` glob must select a present file, and `exclude` must leave at
    /// least one of the files `paths` selects. Judged by path over the
    /// snapshot's file list less paths observed absent, never by content, so
    /// it says the selectors are live, not that a file was scanned (that is
    /// `must_scan`). A dead `exclude` glob stays legal: an exclusion may
    /// reserve a path that is absent today. Off by default, which leaves dead
    /// scope a `check --audit` finding only.
    #[serde(default)]
    Scalar require_live_paths: bool,
}

/// A validated textlint rule. Its authored fields and executable form are
/// immutable together, and serialization uses only the authored fields.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct TextlintRule {
    authored: AuthoredTextlintRule,
    #[serde(skip)]
    compiled: crate::textlint::Compiled,
}

impl TextlintRule {
    pub(crate) fn new(authored: AuthoredTextlintRule) -> Result<Self, DevError> {
        let compiled = crate::textlint::compile_rule(&authored)?;
        Ok(Self { authored, compiled })
    }

    pub(crate) fn compiled(&self) -> &crate::textlint::Compiled {
        &self.compiled
    }
}

impl std::ops::Deref for TextlintRule {
    type Target = AuthoredTextlintRule;

    fn deref(&self) -> &Self::Target {
        &self.authored
    }
}

/// A `[[textlint]]` rule's `test_code` scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TestCode {
    /// Match every byte.
    #[default]
    Include,
    /// Match only bytes not proven test-only.
    Skip,
    /// Match only bytes proven test-only and not proven absent from test
    /// builds; nothing in a file that is not Rust.
    Only,
}

/// `skip_test` is the legacy spelling of `test_code`: the two keys are one
/// scalar slot. The other spelling of `key`, if it has one.
fn textlint_alias(key: &str) -> Option<&'static str> {
    match key {
        "skip_test" => Some("test_code"),
        "test_code" => Some("skip_test"),
        _ => None,
    }
}

/// Whether `table` already fills `key`'s slot, under either spelling.
fn textlint_slot_taken(table: &toml::value::Table, key: &str) -> bool {
    table.contains_key(key) || textlint_alias(key).is_some_and(|a| table.contains_key(a))
}

/// One authored table - a rule or a preset - may spell the `test_code` slot
/// only one way.
fn reject_both_spellings(body: &toml::value::Table, label: &str) -> Result<(), DevError> {
    if body.contains_key("skip_test") && body.contains_key("test_code") {
        return Err(DevError::Config(format!(
            "{label} sets both `skip_test` and `test_code`; keep `test_code`"
        )));
    }
    Ok(())
}

/// Read a legacy `skip_test` left in a fully merged rule as `test_code`:
/// `true` is `"skip"`, `false` is `"include"`. Runs after presets merge, so a
/// malformed value a nearer table overrides never reaches it, as before.
fn normalize_skip_test(body: &mut toml::value::Table, label: &str) -> Result<(), DevError> {
    let Some(value) = body.remove("skip_test") else {
        return Ok(());
    };
    let skip = value
        .as_bool()
        .ok_or_else(|| DevError::Config(format!("{label}: `skip_test` must be a boolean")))?;
    let scope = if skip { "skip" } else { "include" };
    body.insert(
        "test_code".to_owned(),
        toml::Value::String(scope.to_owned()),
    );
    Ok(())
}

/// Parse the optional `[textlint_preset.<name>]` blocks into raw TOML tables,
/// keyed by name. They are merged into rules by [`apply_textlint_preset`]
/// *before* deserialization, so a rule that explicitly sets a field back to its
/// default (`join_wrapped_use = false`) still overrides the preset - something
/// a post-deserialization merge cannot see.
fn parse_textlint_presets(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<HashMap<String, toml::value::Table>, DevError> {
    let Some(value) = table.get("textlint_preset") else {
        return Ok(HashMap::new());
    };
    let map = value.as_table().ok_or_else(|| {
        DevError::Config(
            "[textlint_preset] must be a table of named blocks, e.g. \
             `[textlint_preset.dst-scope]`"
                .into(),
        )
    })?;
    let mut out = HashMap::new();
    for (name, body) in map {
        let body = body
            .as_table()
            .ok_or_else(|| DevError::Config(format!("[textlint_preset.{name}] must be a table")))?;
        for key in body.keys() {
            if textlint_preset_field(key) == Some(TextlintPresetField::Identity) {
                return Err(DevError::Config(format!(
                    "[textlint_preset.{name}] may not set `{key}` - it identifies a \
                     single rule, not a shared scope"
                )));
            }
            if textlint_preset_field(key).is_none() {
                return Err(DevError::Config(format!(
                    "[textlint_preset.{name}] has unknown field `{key}`"
                )));
            }
        }
        reject_both_spellings(body, &format!("[textlint_preset.{name}]"))?;
        out.insert(name.clone(), body.clone());
    }
    Ok(out)
}

/// Fold one preset into the running *combined* preset a multi-preset rule
/// resolves against, in declaration order. Scalars: the first preset to set a
/// key wins (an earlier-listed preset is never overridden by a later one), so
/// precedence follows declaration order. Lists concatenate in declaration order
/// (`preset = ["a", "b"]` -> `a`'s entries then `b`'s). The combined table is
/// then layered under the rule by [`apply_textlint_preset`], which keeps every
/// preset entry ahead of the rule's own - so the final list is
/// `a ++ b ++ rule`, matching the first-listed-wins order scalars already use.
fn merge_preset_into_combined(combined: &mut toml::value::Table, preset: &toml::value::Table) {
    for (key, preset_value) in preset {
        if textlint_preset_field(key) == Some(TextlintPresetField::List) {
            // Preserve the established fallback for malformed lists: an
            // array already accumulated ignores a non-array, and an array
            // can replace an earlier malformed value.
            if let Some(toml::Value::Array(existing)) = combined.get_mut(key) {
                if let Some(add) = preset_value.as_array() {
                    existing.extend(add.iter().cloned());
                }
            } else {
                combined.insert(key.clone(), preset_value.clone());
            }
        } else if !textlint_slot_taken(combined, key) {
            // First-listed preset wins for scalars.
            combined.insert(key.clone(), preset_value.clone());
        }
    }
}

/// Layer `preset` underneath `rule`: nearest value wins, so a key the rule sets
/// itself is left alone. The string-list fields are the exception and
/// concatenate preset-first. `preset` is the already-combined table when a rule
/// names several (see [`merge_preset_into_combined`]).
fn apply_textlint_preset(rule: &mut toml::value::Table, preset: &toml::value::Table) {
    for (key, preset_value) in preset {
        let Some(rule_value) = rule.get(key) else {
            if !textlint_slot_taken(rule, key) {
                rule.insert(key.clone(), preset_value.clone());
            }
            continue;
        };
        if textlint_preset_field(key) != Some(TextlintPresetField::List) {
            continue;
        }
        if let (Some(from_preset), Some(from_rule)) =
            (preset_value.as_array(), rule_value.as_array())
        {
            let mut merged = from_preset.clone();
            merged.extend(from_rule.iter().cloned());
            rule.insert(key.clone(), toml::Value::Array(merged));
        }
    }
}

/// Pull the `preset` key off a raw rule table, accepting either a single name
/// or a list of them. Removing it keeps the authored rule's `deny_unknown_fields`
/// intact - the merged table it eventually sees has no `preset` field.
fn take_textlint_presets(
    body: &mut toml::value::Table,
    label: &str,
) -> Result<Vec<String>, DevError> {
    let Some(value) = body.remove("preset") else {
        return Ok(Vec::new());
    };
    match value {
        toml::Value::String(s) => Ok(vec![s]),
        toml::Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    DevError::Config(format!(
                        "[[textlint]] {label}: `preset` list entries must be strings"
                    ))
                })
            })
            .collect(),
        _ => Err(DevError::Config(format!(
            "[[textlint]] {label}: `preset` must be a preset name or a list of them"
        ))),
    }
}

/// Error for a `[textlint_preset.<name>]` block that no rule references. Dead
/// config that loads clean is exactly what this parser rejects everywhere else,
/// so an unused preset is a load-time error too.
fn unreferenced_preset_err(name: &str) -> DevError {
    DevError::Config(format!(
        "[textlint_preset.{name}] is defined but no `[[textlint]]` rule \
         references it (via `preset = \"{name}\"`). Reference it from a rule or \
         delete the block."
    ))
}

/// Parse the optional `[[textlint]]` array of rules. Absent -> empty. Each rule
/// needs a `name`, `pattern`, and non-empty `paths`. A rule may name one or
/// more `[textlint_preset.<name>]` blocks via `preset`; those are combined in
/// declaration order (see [`merge_preset_into_combined`]) and layered under the
/// rule (see [`apply_textlint_preset`]), so `paths` may come from the preset.
/// A remaining preset that no rule references is rejected. Composition drops
/// unreferenced user-only preset tables before parsing to preserve load behavior.
pub(crate) fn parse_textlint(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<TextlintRule>, DevError> {
    let presets = parse_textlint_presets(table)?;
    // Presets referenced by at least one rule; anything left over is dead.
    let mut referenced: HashSet<String> = HashSet::new();
    let Some(value) = table.get("textlint") else {
        // No rules at all, so any defined preset is unreferenced.
        if let Some(name) = presets.keys().next() {
            return Err(unreferenced_preset_err(name));
        }
        return Ok(Vec::new());
    };
    if value.is_table() {
        return Err(DevError::Config(
            "[textlint] (table form) is not supported. Use one or more \
             `[[textlint]]` array-of-table entries."
                .into(),
        ));
    }
    let entries = value.as_array().ok_or_else(|| {
        DevError::Config("[[textlint]] must be a sequence of array-of-table entries".into())
    })?;
    let mut rules: Vec<AuthoredTextlintRule> = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut body = entry
            .as_table()
            .cloned()
            .ok_or_else(|| DevError::Config("[[textlint]] entry is not a table".into()))?;
        let label = body
            .get("name")
            .and_then(|v| v.as_str())
            .map_or_else(|| "<unnamed>".to_owned(), |n| format!("{n:?}"));
        reject_both_spellings(&body, &format!("[[textlint]] {label}"))?;
        // Combine the named presets in declaration order into one table, then
        // layer that under the rule - so a later preset never reorders an
        // earlier one's list entries ahead of it.
        let mut combined = toml::value::Table::new();
        for name in take_textlint_presets(&mut body, &label)? {
            let preset = presets.get(&name).ok_or_else(|| {
                DevError::Config(format!(
                    "[[textlint]] {label} references unknown preset {name:?}; \
                     define it as [textlint_preset.{name}]"
                ))
            })?;
            merge_preset_into_combined(&mut combined, preset);
            referenced.insert(name);
        }
        apply_textlint_preset(&mut body, &combined);
        normalize_skip_test(&mut body, &format!("[[textlint]] {label}"))?;
        let rule: AuthoredTextlintRule = toml::Value::Table(body)
            .try_into()
            .map_err(|e: toml::de::Error| DevError::Config(format!("[[textlint]] {label}: {e}")))?;
        rules.push(rule);
    }
    for rule in &rules {
        if rule.name.trim().is_empty() {
            return Err(DevError::Config(
                "[[textlint]] entry has empty `name`".into(),
            ));
        }
        if rule.pattern.is_empty() {
            return Err(DevError::Config(format!(
                "[[textlint]] {:?} has empty `pattern`",
                rule.name
            )));
        }
        if rule.paths.is_empty() {
            return Err(DevError::Config(format!(
                "[[textlint]] {:?} has empty `paths`",
                rule.name
            )));
        }
    }
    // Every defined preset must have been drawn on by a rule above.
    for name in presets.keys() {
        if !referenced.contains(name) {
            return Err(unreferenced_preset_err(name));
        }
    }
    rules.into_iter().map(TextlintRule::new).collect()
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

    fn textlint_of(src: &str) -> Result<Vec<TextlintRule>, DevError> {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(src).unwrap();
        parse_textlint(&table)
    }

    #[test]
    fn textlint_preset_fields_track_rule_fields() {
        let rules = textlint_of(
            "[[textlint]]\nname = \"r\"\npattern = \"p\"\npaths = [\"**\"]\nmessage = \"m\"\n",
        )
        .unwrap();
        let rule_fields: std::collections::BTreeSet<String> = serde_json::to_value(&rules[0])
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| !matches!(key.as_str(), "name" | "pattern" | "message"))
            .cloned()
            .collect();
        // `skip_test` is the legacy spelling of `test_code`, rewritten before
        // the rule deserializes, so the rule itself has no such field.
        assert_eq!(
            textlint_preset_field("skip_test"),
            textlint_preset_field("test_code")
        );
        assert!(rule_fields.iter().all(|field| matches!(
            textlint_preset_field(field),
            Some(TextlintPresetField::List | TextlintPresetField::Scalar)
        )));
        assert_eq!(
            textlint_preset_field("paths"),
            Some(TextlintPresetField::List)
        );
        assert_eq!(
            textlint_preset_field("must_scan"),
            Some(TextlintPresetField::Scalar)
        );
    }

    #[test]
    fn textlint_skip_test_reads_as_test_code_per_table_before_presets() {
        let rules = textlint_of(
            r#"
[textlint_preset.legacy]
paths = ["src/**/*.rs"]
skip_test = true

[[textlint]]
name = "inherits"
pattern = "p"
message = "m"
preset = "legacy"

[[textlint]]
name = "overrides-with-new-key"
pattern = "p"
message = "m"
preset = "legacy"
test_code = "only"

[[textlint]]
name = "overrides-with-old-key"
pattern = "p"
message = "m"
preset = "legacy"
skip_test = false
"#,
        )
        .unwrap();
        assert_eq!(rules[0].test_code, TestCode::Skip);
        assert_eq!(rules[1].test_code, TestCode::Only);
        assert_eq!(rules[2].test_code, TestCode::Include);

        // A malformed preset value a nearer table overrides never loads,
        // which is how it behaved before `test_code` existed.
        let overridden = textlint_of(
            r#"
[textlint_preset.junk]
paths = ["src/**/*.rs"]
skip_test = "unused"

[[textlint]]
name = "r"
pattern = "p"
message = "m"
preset = "junk"
skip_test = false
"#,
        )
        .unwrap();
        assert_eq!(overridden[0].test_code, TestCode::Include);

        let both = textlint_of(
            "[[textlint]]\nname = \"r\"\npattern = \"p\"\npaths = [\"**\"]\nmessage = \"m\"\nskip_test = true\ntest_code = \"skip\"\n",
        )
        .unwrap_err();
        assert!(both.to_string().contains("both"), "unexpected: {both}");
        let unknown = textlint_of(
            "[[textlint]]\nname = \"r\"\npattern = \"p\"\npaths = [\"**\"]\nmessage = \"m\"\ntest_code = \"tests\"\n",
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn textlint_preset_supplies_scope_and_rule_overrides_scalars() {
        let rules = textlint_of(
            r#"
[textlint_preset.dst-scope]
paths = ["crates/*/src/**/*.rs"]
exclude = ["crates/adapters/**"]
region = "code"
allow_marker = "dst-ok"
only_if_file_matches = "Instant"
only_if_file_matches_above = true

[[textlint]]
name = "inherits"
pattern = "Instant::now"
message = "m"
preset = "dst-scope"

[[textlint]]
name = "overrides"
pattern = "Utc::now"
message = "m"
preset = "dst-scope"
allow_marker = "clock-ok"
only_if_file_matches_above = false
"#,
        )
        .unwrap();

        assert_eq!(rules[0].paths, vec!["crates/*/src/**/*.rs".to_owned()]);
        assert_eq!(rules[0].region.as_deref(), Some("code"));
        assert_eq!(rules[0].allow_marker.as_deref(), Some("dst-ok"));
        assert!(rules[0].only_if_file_matches_above);

        // Nearest value wins - including one explicitly set back to the field's
        // own default, which a post-deserialization merge could not distinguish
        // from "unset".
        assert_eq!(rules[1].allow_marker.as_deref(), Some("clock-ok"));
        assert!(!rules[1].only_if_file_matches_above);
    }

    #[test]
    fn textlint_require_live_paths_rides_a_preset_and_a_rule_can_turn_it_off() {
        let rules = textlint_of(
            r#"
[textlint_preset.strict]
paths = ["src/**"]
require_live_paths = true

[[textlint]]
name = "inherits"
pattern = "p"
message = "m"
preset = "strict"

[[textlint]]
name = "declines"
pattern = "p"
message = "m"
preset = "strict"
require_live_paths = false

[[textlint]]
name = "plain"
pattern = "p"
paths = ["src/**"]
message = "m"
"#,
        )
        .unwrap();
        let on: Vec<bool> = rules.iter().map(|r| r.require_live_paths).collect();
        assert_eq!(on, vec![true, false, false]);
    }

    #[test]
    fn textlint_preset_lists_concatenate_preset_first() {
        let rules = textlint_of(
            r#"
[textlint_preset.scope]
exclude = ["crates/adapters/**", "**/tests/**"]
except = ["^\\s*use\\s"]

[[textlint]]
name = "adds"
pattern = "p"
message = "m"
paths = ["crates/**/*.rs"]
preset = "scope"
exclude = ["crates/network/src/net.rs"]
"#,
        )
        .unwrap();

        assert_eq!(
            rules[0].exclude,
            vec![
                "crates/adapters/**".to_owned(),
                "**/tests/**".to_owned(),
                "crates/network/src/net.rs".to_owned(),
            ]
        );
        assert_eq!(rules[0].except, vec!["^\\s*use\\s".to_owned()]);
    }

    #[test]
    fn textlint_multiple_presets_scalars_first_lists_declaration_order() {
        let rules = textlint_of(
            r#"
[textlint_preset.a]
paths = ["a/**/*.rs"]
region = "code"

[textlint_preset.b]
paths = ["b/**/*.rs"]
region = "comment"
skip_after = "cfg\\(test"

[[textlint]]
name = "both"
pattern = "p"
message = "m"
preset = ["a", "b"]
"#,
        )
        .unwrap();

        // The earlier-listed preset wins for scalars *and its list
        // entries come first, so lists and scalars agree on `preset = ["a",
        // "b"]` meaning "a before b" (before the fix, lists came out reversed:
        // ["b/**/*.rs", "a/**/*.rs"]).
        assert_eq!(rules[0].region.as_deref(), Some("code"));
        assert_eq!(rules[0].skip_after.as_deref(), Some("cfg\\(test"));
        assert_eq!(
            rules[0].paths,
            vec!["a/**/*.rs".to_owned(), "b/**/*.rs".to_owned()]
        );
    }

    #[test]
    fn textlint_multiple_presets_rule_list_comes_last() {
        // A rule adding its own path keeps the full order: preset a, preset b,
        // then the rule's own entry - the rule *adds* to the shared lists.
        let rules = textlint_of(
            r#"
[textlint_preset.a]
paths = ["a/**"]

[textlint_preset.b]
paths = ["b/**"]

[[textlint]]
name = "both"
pattern = "p"
message = "m"
paths = ["own/**"]
preset = ["a", "b"]
"#,
        )
        .unwrap();
        assert_eq!(
            rules[0].paths,
            vec!["a/**".to_owned(), "b/**".to_owned(), "own/**".to_owned()]
        );
    }

    #[test]
    fn textlint_keeps_array_precedence_over_malformed_preset_lists() {
        let rules = textlint_of(
            r#"
[textlint_preset.array]
paths = ["src/**"]

[textlint_preset.scalar]
paths = "unused when an array supplies paths"

[[textlint]]
name = "array first"
pattern = "p"
message = "m"
preset = ["array", "scalar"]

[[textlint]]
name = "array last"
pattern = "p"
message = "m"
preset = ["scalar", "array"]
"#,
        )
        .unwrap();
        assert_eq!(rules[0].paths, ["src/**"]);
        assert_eq!(rules[1].paths, ["src/**"]);
    }

    #[test]
    fn textlint_unreferenced_preset_rejected() {
        // A preset no rule draws on is dead config - reject it, whether
        // or not any rules exist.
        assert!(
            textlint_of(
                "[textlint_preset.unused]\npaths = [\"**\"]\n\n[[textlint]]\n\
             name = \"r\"\npattern = \"p\"\nmessage = \"m\"\npaths = [\"src/**\"]\n"
            )
            .is_err()
        );
        // A defined preset with no `[[textlint]]` at all is also unreferenced.
        assert!(textlint_of("[textlint_preset.lonely]\npaths = [\"**\"]\n").is_err());
        // A referenced preset stays fine.
        assert!(
            textlint_of(
                "[textlint_preset.used]\npaths = [\"**\"]\n\n[[textlint]]\n\
             name = \"r\"\npattern = \"p\"\nmessage = \"m\"\npreset = \"used\"\n"
            )
            .is_ok()
        );
    }

    #[test]
    fn textlint_preset_errors() {
        // Unknown preset name.
        assert!(
            textlint_of(
                "[[textlint]]\nname = \"r\"\npattern = \"p\"\nmessage = \"m\"\n\
             paths = [\"**\"]\npreset = \"nope\"\n"
            )
            .is_err()
        );

        // A preset may not carry a rule's identity.
        assert!(
            textlint_of(
                "[textlint_preset.p]\npattern = \"x\"\n\n[[textlint]]\nname = \"r\"\n\
             pattern = \"p\"\nmessage = \"m\"\npaths = [\"**\"]\npreset = \"p\"\n"
            )
            .is_err()
        );

        // Typo in a preset field is caught even though the rule looks fine.
        assert!(textlint_of("[textlint_preset.p]\nexcludes = [\"x\"]\n").is_err());

        // `preset` must be a string or list of strings.
        assert!(
            textlint_of(
                "[textlint_preset.p]\npaths = [\"**\"]\n\n[[textlint]]\nname = \"r\"\n\
             pattern = \"p\"\nmessage = \"m\"\npreset = 3\n"
            )
            .is_err()
        );

        // A rule drawing no `paths` from anywhere is still rejected.
        assert!(
            textlint_of(
                "[textlint_preset.p]\nregion = \"code\"\n\n[[textlint]]\nname = \"r\"\n\
             pattern = \"p\"\nmessage = \"m\"\npreset = \"p\"\n"
            )
            .is_err()
        );

        // `preset` itself never reaches the rule struct's deny_unknown_fields.
        assert!(
            textlint_of(
                "[textlint_preset.p]\npaths = [\"**\"]\n\n[[textlint]]\nname = \"r\"\n\
             pattern = \"p\"\nmessage = \"m\"\npreset = \"p\"\n"
            )
            .is_ok()
        );
    }
}
