//! `[lints]` and its `[clippy]` alias: lint suppressions, the lint names they
//! carry, and the `-A` flags the test phase injects for them.

use std::path::Path;

use serde::Deserialize;

use crate::error::DevError;

/// `[lints]` section: lint suppressions, applied to every phase that compiles.
///
/// Spelled `[clippy]` historically, and that spelling still parses (the two are
/// unioned). The rename is the honest name for what the section does: a lint
/// that stops a *build* is not a clippy-phase concern. A suppression that
/// cleared clippy but not the test build left `brokkr check` green on one phase
/// and red on the other for the identical diagnostic, with no key that reached
/// the second - so both phases now read this one section.
///
/// - `allow` - lint names suppressed on every sweep. The clippy phase passes
///   them as `-A <lint>` after `--cap-lints=warn`; the test phase, which has no
///   rustc passthrough of its own, routes them through
///   [`crate::rustflags`]. The escape hatch for driving a project whose own
///   tooling runs a *pinned* toolchain: under `disable_toolchain` brokkr builds
///   on the host's (newer) compiler, which surfaces lints upstream's CI cannot
///   see and upstream code cannot be expected to satisfy - and under a project
///   `-Dwarnings` those arrive as hard compile errors. Suppression happens at
///   the compiler, so the any-diagnostic-fails rule needs no carve-outs; each
///   phase announces the allowed lints up front so a narrowed gate never reads
///   as a full one. Accepts both `clippy::` lints and plain rustc names.
/// - `allow_exact` - sited suppressions, `"lint@path"` entries filtered on
///   brokkr's side of the pipe. `allow` acts at the compiler CLI level, and a
///   source site carrying its own lint-level attribute can defeat it (the
///   `#[expect]`-sibling interaction documented in `docs/commands/check.md`).
///   An `allow_exact` entry instead drops matching diagnostics at JSON
///   ingestion - after clippy has spoken, before the pass/fail decision - so
///   it holds regardless of attribute games at the site. Deliberately narrow:
///   one lint in one file (every occurrence in that file), never
///   workspace-wide, and no `-A` is injected for it.
///
///   **In the test phase the file scoping cannot be honoured.** A lint that
///   fails the build fails it during compilation, before any diagnostic reaches
///   brokkr to be filtered, and `-A` has no path-scoped form. So the test phase
///   takes the *lint name* of each entry and suppresses it across that build,
///   and says so on the notice line. The narrow guarantee still holds where it
///   can be enforced (the clippy phase); the alternative was an `allow_exact`
///   that silently does nothing about the failure it was written for.
#[derive(Debug, Clone, Default)]
pub struct LintsConfig {
    /// Parsed lint names to suppress (`-A <lint>`) on every sweep, both phases.
    pub allow: Vec<LintName>,
    /// Sited suppressions (`"lint@path"`), filtered at diagnostic ingestion in
    /// the clippy phase, degraded to a build-wide `-A <lint>` in the test phase.
    pub allow_exact: Vec<SitedAllow>,
}

impl LintsConfig {
    /// Union of two parsed sections, for the `[lints]` / `[clippy]` alias.
    pub fn merge(&mut self, other: Self) {
        self.allow.extend(other.allow);
        self.allow_exact.extend(other.allow_exact);
    }
}

/// One `[lints] allow_exact` entry: a lint suppressed in one file only.
///
/// Parsed from the `"lint@path"` string form; the split and both halves are
/// validated during configuration loading, so a constructed value is always
/// well-formed. `path` is relative to the tree cargo compiles in (the build
/// root) - exactly the path clippy's own diagnostics carry.
#[derive(Debug, Clone)]
pub struct SitedAllow {
    /// Parsed lint name (`clippy::`-qualified or plain rustc name).
    pub lint: LintName,
    /// Build-root-relative file the suppression is scoped to.
    pub path: String,
}

impl SitedAllow {
    /// Parse the `"lint@path"` form, rejecting anything that isn't a bare
    /// lint name plus a relative path - the same flag-smuggling guards as
    /// `allow`, and an explicit rejection of the `@`-less form so a blanket
    /// allow can't land in the sited key by accident.
    pub fn parse(s: &str) -> Result<Self, String> {
        let Some((lint, path)) = s.split_once('@') else {
            return Err(format!(
                "allow_exact entry '{s}' has no '@' - the form is \
                 \"lint@path\" (for a workspace-wide suppression use `allow`)."
            ));
        };
        if lint.is_empty() || lint.starts_with('-') || lint.chars().any(char::is_whitespace) {
            return Err(format!(
                "allow_exact entry '{s}' does not start with a bare lint name \
                 (e.g. \"clippy::unused_async@src/lib.rs\")."
            ));
        }
        if path.is_empty()
            || Path::new(path).is_absolute()
            || path.chars().any(char::is_whitespace)
            || path.contains('@')
        {
            return Err(format!(
                "allow_exact entry '{s}' does not end with a single relative \
                 path (e.g. \"clippy::unused_async@src/lib.rs\")."
            ));
        }
        Ok(Self {
            lint: LintName::parse(lint),
            path: path.to_string(),
        })
    }
}

impl std::fmt::Display for SitedAllow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.lint.as_str(), self.path)
    }
}

impl<'de> Deserialize<'de> for SitedAllow {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Parse the optional `[lints]` section and its `[clippy]` alias, unioned.
/// Neither present -> `None`.
///
/// The alias is a true alias, not a fallback: a project part-way through the
/// rename must not have one section silently shadow the other, so both are
/// parsed and their lists concatenated.
///
/// Entries must be bare lint names: a leading `-` or embedded whitespace means
/// the user is trying to smuggle arbitrary flags through what is a lint list.
/// That guard matters more now than it did when this fed clippy's argv alone -
/// the same names are assembled into a cargo `--config` rustflags expression
/// for the test phase.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<LintsConfig>, DevError> {
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields, default)]
    struct RawLintsConfig {
        allow: Vec<String>,
        allow_exact: Vec<SitedAllow>,
    }

    let mut merged: Option<LintsConfig> = None;
    for key in ["lints", "clippy"] {
        let Some(value) = table.get(key) else {
            continue;
        };
        let raw: RawLintsConfig = value
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| DevError::Config(format!("[{key}]: {e}")))?;
        let mut cfg = LintsConfig {
            allow: Vec::with_capacity(raw.allow.len()),
            allow_exact: raw.allow_exact,
        };
        for lint in raw.allow {
            if lint.trim().is_empty() {
                return Err(DevError::Config(format!(
                    "[{key}] allow has a blank entry - name a lint (e.g. \
                     \"clippy::unused_async\")."
                )));
            }
            if lint.starts_with('-') || lint.chars().any(char::is_whitespace) {
                return Err(DevError::Config(format!(
                    "[{key}] allow entry '{lint}' is not a bare lint name - list \
                     lint names only (e.g. \"clippy::unused_async\"), not flags."
                )));
            }
            cfg.allow.push(LintName::parse(&lint));
        }
        match &mut merged {
            Some(acc) => acc.merge(cfg),
            None => merged = Some(cfg),
        }
    }
    Ok(merged)
}

/// The `-A <lint>` flag pairs the test phase injects into the build's
/// rustflags: `allow` plus the lint names behind `allow_exact`, deduped and
/// order-preserving.
///
/// Only lints rustc itself can raise are kept. Rustflags are part of every
/// unit's fingerprint, so a flag here makes the test phase's artifacts
/// different from what a plain `cargo build`, or rust-analyzer, builds in the
/// same target dir - each then rebuilds the whole graph over the other's. A
/// flag that cannot change a diagnostic is pure cost, so these are left out:
///
/// - `clippy::` and `rustdoc::` names: rustc accepts tool-qualified flags for
///   tools it knows, but raises none of their lints in a build. (A lint shared
///   by clippy and rustc is written unqualified.)
/// - cargo's own lints ([`is_cargo_lint`]): rustc knows no `cargo` lint tool,
///   so `-A cargo::...` would itself raise a diagnostic.
///
/// A free function taking the complete config so callers cannot accidentally
/// separate the blanket and sited entries while deciding what reaches a build.
pub fn test_phase_allow_flags(lints: &LintsConfig) -> Vec<String> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut out = Vec::new();
    let names = lints
        .allow
        .iter()
        .chain(lints.allow_exact.iter().map(|s| &s.lint))
        .filter(|name| name.reaches_test_build());
    for name in names {
        if seen.insert(name.as_str()) {
            out.push("-A".to_string());
            out.push(name.as_str().to_string());
        }
    }
    out
}

/// The tool that owns a lint's namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LintTool {
    Rustc,
    Clippy,
    Rustdoc,
    Cargo,
}

/// An owned lint identity. Config stores this parsed form so namespace checks
/// do not repeat for each phase or diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LintName {
    tool: LintTool,
    name: String,
    spelling: String,
}

impl LintName {
    pub fn parse(text: &str) -> Self {
        for (prefix, tool) in [
            ("clippy::", LintTool::Clippy),
            ("rustdoc::", LintTool::Rustdoc),
            ("cargo::", LintTool::Cargo),
        ] {
            if let Some(name) = text.strip_prefix(prefix) {
                return Self {
                    tool,
                    name: name.to_owned(),
                    spelling: text.to_owned(),
                };
            }
        }
        Self {
            tool: LintTool::Rustc,
            name: text.to_owned(),
            spelling: text.to_owned(),
        }
    }

    /// The exact spelling supplied by config or reported by cargo.
    pub fn as_str(&self) -> &str {
        &self.spelling
    }

    pub fn tool(&self) -> LintTool {
        self.tool
    }

    pub fn reaches_test_build(&self) -> bool {
        self.tool == LintTool::Rustc
    }

    /// Clippy accepts an unqualified spelling too. Rustdoc and cargo names
    /// must retain their namespaces; lint groups do not match member codes.
    pub fn matches(&self, code: &Self) -> bool {
        self.name == code.name
            && (self.tool == code.tool
                || matches!(
                    (self.tool, code.tool),
                    (LintTool::Rustc, LintTool::Clippy) | (LintTool::Clippy, LintTool::Rustc)
                ))
    }

    /// Match a fixture expectation, which requires the same namespace and
    /// treats dashes and underscores as alternate spellings of the name.
    pub(crate) fn matches_fixture_code(&self, code: &Self) -> bool {
        let normalized = |byte| if byte == b'-' { b'_' } else { byte };
        self.tool == code.tool
            && self
                .name
                .bytes()
                .map(normalized)
                .eq(code.name.bytes().map(normalized))
    }
}

/// Whether an allow becomes a test-phase build flag: only a lint
/// rustc itself raises does ([`test_phase_allow_flags`]).
pub fn reaches_test_build(name: &LintName) -> bool {
    name.reaches_test_build()
}

/// Whether a lint name belongs to cargo's own namespace (`[lints.cargo]`:
/// `cargo::unused_dependencies`, ...). Cargo reports these itself, on stderr,
/// so an allow for one acts only where brokkr ingests diagnostics, never as a
/// rustc `-A` flag.
pub fn is_cargo_lint(name: &LintName) -> bool {
    name.tool() == LintTool::Cargo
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

    #[test]
    fn clippy_allow_parses() {
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[clippy]\nallow = [\"clippy::unused_async\", \"dead_code\"]").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(
            cfg.allow.iter().map(LintName::as_str).collect::<Vec<_>>(),
            vec!["clippy::unused_async", "dead_code"]
        );
    }

    #[test]
    fn clippy_allow_rejects_non_lint_entries() {
        // The list feeds `-A <lint>` argv slots: a leading dash or embedded
        // whitespace is flag smuggling, not a lint name.
        for bad in [
            "[clippy]\nallow = [\"-W clippy::pedantic\"]",
            "[clippy]\nallow = [\" \"]",
        ] {
            let table: toml::map::Map<String, toml::Value> = toml::from_str(bad).unwrap();
            assert!(parse(&table).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn clippy_allow_exact_parses() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[clippy]\nallow_exact = [\"clippy::unused_async@src/lib.rs\", \"dead_code@src/a.rs\"]",
        )
        .unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(cfg.allow_exact.len(), 2);
        assert_eq!(cfg.allow_exact[0].lint.as_str(), "clippy::unused_async");
        assert_eq!(cfg.allow_exact[0].path, "src/lib.rs");
        assert_eq!(cfg.allow_exact[1].to_string(), "dead_code@src/a.rs");
    }

    #[test]
    fn clippy_allow_exact_rejects_malformed_entries() {
        // No '@' (a blanket allow belongs in `allow`), empty halves, flag
        // smuggling, whitespace, an absolute path, and a second '@' are errors.
        for bad in [
            "clippy::unused_async",
            "@src/lib.rs",
            "clippy::unused_async@",
            "-W clippy::pedantic@src/lib.rs",
            "dead_code@src/a b.rs",
            "dead_code@src@lib.rs",
            "dead_code@/tmp/outside.rs",
        ] {
            let src = format!("[clippy]\nallow_exact = [\"{bad}\"]");
            let table: toml::map::Map<String, toml::Value> = toml::from_str(&src).unwrap();
            assert!(parse(&table).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn lints_section_parses_under_its_own_name() {
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[lints]\nallow = [\"deprecated\"]").unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(cfg.allow[0].as_str(), "deprecated");
    }

    #[test]
    fn lints_and_clippy_alias_union_rather_than_shadow() {
        // A project mid-rename must not have one section silently swallow the
        // other - that would drop a live suppression on a schema change.
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[lints]\nallow = [\"deprecated\"]\n\
             [clippy]\nallow = [\"dead_code\"]\nallow_exact = [\"unused@src/a.rs\"]",
        )
        .unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(
            cfg.allow.iter().map(LintName::as_str).collect::<Vec<_>>(),
            vec!["deprecated", "dead_code"]
        );
        assert_eq!(cfg.allow_exact.len(), 1);
    }

    #[test]
    fn lints_validation_names_the_section_it_read() {
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[lints]\nallow = [\"-Wpedantic\"]").unwrap();
        let err = parse(&table).unwrap_err().to_string();
        assert!(err.contains("[lints]"), "got: {err}");
    }

    #[test]
    fn test_phase_flags_fold_allow_exact_in_and_dedupe() {
        // The test phase cannot scope by file, so an allow_exact contributes
        // its lint name; a name present in both lists appears once.
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[lints]\nallow = [\"deprecated\"]\n\
             allow_exact = [\"deprecated@src/a.rs\", \"dead_code@src/b.rs\"]",
        )
        .unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(
            test_phase_allow_flags(&cfg),
            vec!["-A", "deprecated", "-A", "dead_code"]
        );
    }

    /// rustc knows no `cargo` lint tool: a cargo lint's allow, in either list,
    /// never becomes a build flag.
    #[test]
    fn test_phase_flags_leave_out_cargo_lints() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[lints]\nallow = [\"cargo::unused_dependencies\", \"deprecated\"]\n\
             allow_exact = [\"cargo::unused_workspace_dependencies@Cargo.toml\"]",
        )
        .unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(test_phase_allow_flags(&cfg), vec!["-A", "deprecated"]);
    }

    /// A clippy or rustdoc lint is never raised by a rustc build, so its allow
    /// would only split the test build's fingerprint from a plain cargo's.
    #[test]
    fn test_phase_flags_leave_out_tool_lints() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[lints]\nallow = [\"rustdoc::private_intra_doc_links\", \"clippy::too_many_lines\", \"deprecated\"]\n\
             allow_exact = [\"clippy::unwrap_used@src/a.rs\"]",
        )
        .unwrap();
        let cfg = parse(&table).unwrap().unwrap();
        assert_eq!(test_phase_allow_flags(&cfg), vec!["-A", "deprecated"]);
    }

    #[test]
    fn test_phase_flags_empty_without_config() {
        assert!(test_phase_allow_flags(&LintsConfig::default()).is_empty());
    }
}
