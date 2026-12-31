//! Compiling an authored rule: its regexes, globs and context windows, and
//! the combinations of keys that are refused because no scan could honour them.

use std::path::PathBuf;

use regex::Regex;

use crate::config::{AuthoredTextlintRule, TestCode};
use crate::error::DevError;
use crate::{globs, lex};

/// A compiled context-window gate: scan `lines` raw physical lines above/below
/// a match for `re`; a hit suppresses the match. The direction and which anchor
/// it counts from live in the call site; every orientation shares this one
/// "is the pattern present in the window" test.
#[derive(Debug, Clone)]
pub(super) struct Window {
    pub(super) lines: usize,
    pub(super) re: Regex,
}

/// A rule with its regexes and glob set compiled once, up front.
#[derive(Debug, Clone)]
pub(crate) struct Compiled {
    pub(super) name: String,
    pub(super) pattern: Regex,
    pub(super) paths: globset::GlobSet,
    pub(super) exclude: globset::GlobSet,
    /// The globs `paths` and `exclude` were built from, in insertion order,
    /// so a `GlobSet::matches` index names its glob.
    pub(super) path_globs: Vec<String>,
    pub(super) exclude_globs: Vec<String>,
    pub(super) require_live_paths: bool,
    pub(super) message: String,
    pub(super) allow_marker: Option<String>,
    pub(super) allow_marker_above: usize,
    pub(super) except: Vec<Regex>,
    pub(super) in_toml_section: Option<String>,
    pub(super) table_row_only: bool,
    pub(super) skip_after: Option<Regex>,
    pub(super) only_if_file_matches: Option<Regex>,
    pub(super) only_if_file_matches_above: bool,
    pub(super) region: Option<lex::Region>,
    pub(super) join_wrapped_use: bool,
    /// `multiline = true`: `pattern` compiled for the whole-file search, in
    /// multi-line mode, CRLF off (the view folds CRLF to LF).
    pub(super) multiline: Option<regex_automata::meta::Regex>,
    pub(super) except_above: Option<Window>,
    pub(super) except_below: Option<Window>,
    pub(super) require_above: Option<Window>,
    pub(super) require_below: Option<Window>,
    pub(super) test_code: TestCode,
    pub(super) must_scan: Vec<PathBuf>,
}

#[allow(clippy::too_many_lines)] // one pass compiling every optional pattern of a rule
pub(crate) fn compile_rule(rule: &AuthoredTextlintRule) -> Result<Compiled, DevError> {
    let pattern = Regex::new(&rule.pattern).map_err(|e| {
        DevError::Config(format!(
            "[[textlint]] {:?}: invalid pattern: {e}",
            rule.name
        ))
    })?;
    let mut except = Vec::with_capacity(rule.except.len());
    for ex in &rule.except {
        except.push(Regex::new(ex).map_err(|e| {
            DevError::Config(format!(
                "[[textlint]] {:?}: invalid except pattern: {e}",
                rule.name
            ))
        })?);
    }
    // A sample import cannot establish that an exception exempts all
    // imports. Coverage belongs in fixtures exercising the rule's policy.
    if rule.join_wrapped_use
        && let Some(field) = join_incompatible_predicate(rule)
    {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: {field} cannot combine with join_wrapped_use, which matches \
             whole reconstructed `use` statements (always code, never a markdown table row \
             or TOML section). The predicate would silently make the rule a no-op; drop it, \
             or drop join_wrapped_use.",
            rule.name,
        )));
    }
    // A whole-file match has no one line for a line predicate to judge,
    // and a join rule reads reconstructed statements: neither combines.
    if rule.multiline
        && let Some(field) = multiline_incompatible(rule)
    {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: {field} cannot combine with multiline, which matches the \
             whole file rather than one line or statement; drop one of them.",
            rule.name,
        )));
    }
    let multiline = if rule.multiline {
        Some(
            regex_automata::meta::Regex::builder()
                .syntax(regex_automata::util::syntax::Config::new().multi_line(true))
                .build(&rule.pattern)
                .map_err(|e| {
                    DevError::Config(format!(
                        "[[textlint]] {:?}: invalid pattern: {e}",
                        rule.name
                    ))
                })?,
        )
    } else {
        None
    };
    let paths_field = format!("[[textlint]] {:?} paths", rule.name);
    let paths = globs::build_set(&rule.paths, &paths_field)?;
    let exclude_field = format!("[[textlint]] {:?} exclude", rule.name);
    let exclude = globs::build_set(&rule.exclude, &exclude_field)?;
    let skip_after = match &rule.skip_after {
        Some(p) => Some(Regex::new(p).map_err(|e| {
            DevError::Config(format!(
                "[[textlint]] {:?}: invalid skip_after pattern: {e}",
                rule.name
            ))
        })?),
        None => None,
    };
    let only_if_file_matches = match &rule.only_if_file_matches {
        Some(p) => Some(Regex::new(p).map_err(|e| {
            DevError::Config(format!(
                "[[textlint]] {:?}: invalid only_if_file_matches pattern: {e}",
                rule.name
            ))
        })?),
        None => None,
    };
    if rule.allow_marker_above > 0 && rule.allow_marker.is_none() {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: allow_marker_above needs allow_marker to be set",
            rule.name
        )));
    }
    if rule.only_if_file_matches_above && rule.only_if_file_matches.is_none() {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: only_if_file_matches_above needs only_if_file_matches to be set",
            rule.name
        )));
    }
    let region = match &rule.region {
        Some(r) => Some(lex::Region::parse(r).ok_or_else(|| {
            DevError::Config(format!(
                "[[textlint]] {:?}: unknown region {r:?}; expected \"code\", \"string\", \
                 or \"comment\"",
                rule.name
            ))
        })?),
        None => None,
    };
    if let Some(field) = lexical_mode(rule)
        && let Some(glob) = rule.paths.iter().find(|glob| !glob.ends_with(".rs"))
    {
        return Err(DevError::Config(format!(
            "[[textlint]] {:?}: {field} reads Rust tokens, so every `paths` glob must end \
             in `.rs`, and {glob:?} does not. Narrow the glob to Rust files, or check \
             other file types with a [[script_check]].",
            rule.name,
        )));
    }
    let except_above = compile_window(&rule.except_above, &rule.name, "except_above")?;
    let except_below = compile_window(&rule.except_below, &rule.name, "except_below")?;
    let require_above = compile_window(&rule.require_above, &rule.name, "require_above")?;
    let require_below = compile_window(&rule.require_below, &rule.name, "require_below")?;
    Ok(Compiled {
        name: rule.name.clone(),
        pattern,
        paths,
        exclude,
        path_globs: rule.paths.clone(),
        exclude_globs: rule.exclude.clone(),
        require_live_paths: rule.require_live_paths,
        message: rule.message.clone(),
        allow_marker: rule.allow_marker.clone(),
        allow_marker_above: rule.allow_marker_above,
        except,
        in_toml_section: rule.in_toml_section.clone(),
        table_row_only: rule.table_row_only,
        skip_after,
        only_if_file_matches,
        only_if_file_matches_above: rule.only_if_file_matches_above,
        region,
        join_wrapped_use: rule.join_wrapped_use,
        multiline,
        except_above,
        except_below,
        require_above,
        require_below,
        test_code: rule.test_code,
        must_scan: rule.must_scan.iter().map(PathBuf::from).collect(),
    })
}

/// Compile one optional context-window gate, rejecting a zero-line window (the
/// window would be empty and the gate a no-op) and an invalid regex.
pub(super) fn compile_window(
    win: &Option<crate::config::ContextWindow>,
    rule_name: &str,
    field: &str,
) -> Result<Option<Window>, DevError> {
    let Some(win) = win else {
        return Ok(None);
    };
    if win.lines < 1 {
        return Err(DevError::Config(format!(
            "[[textlint]] {rule_name:?}: {field}.lines must be >= 1"
        )));
    }
    let re = Regex::new(&win.pattern).map_err(|e| {
        DevError::Config(format!(
            "[[textlint]] {rule_name:?}: invalid {field} pattern: {e}"
        ))
    })?;
    Ok(Some(Window {
        lines: win.lines,
        re,
    }))
}

/// The key that makes a rule read the Rust lexer's tokens, if any.
///
/// The domain such a rule may select is "names ending in `.rs`": a glob whose
/// pattern ends in the literal `.rs` matches only such names, so the check is
/// on spelling alone and holds the same in every tree, user-wide rules
/// included. A basename of just `.rs` is in that domain and lexed as Rust;
/// `is_rust` judges `test_code` only.
pub(super) fn lexical_mode(rule: &AuthoredTextlintRule) -> Option<&'static str> {
    if rule.region.is_some() {
        Some("region")
    } else if rule.join_wrapped_use {
        Some("join_wrapped_use")
    } else {
        None
    }
}

/// The name of a line/region predicate that is incoherent with
/// `join_wrapped_use` (they scope the *per-line* pass, which the join pass does
/// not run), or `None` if the rule sets none of them. Used only for the
/// compile-time rejection above.
pub(super) fn join_incompatible_predicate(rule: &AuthoredTextlintRule) -> Option<&'static str> {
    if rule.region.is_some() {
        Some("region")
    } else if rule.test_code != TestCode::Include {
        // The join pass reconstructs imports lexically, so `use` text inside
        // macro input would be read as an import; no rule needs both.
        Some("test_code")
    } else if rule.table_row_only {
        Some("table_row_only")
    } else if rule.in_toml_section.is_some() {
        Some("in_toml_section")
    } else {
        None
    }
}

/// The field that cannot combine with `multiline`, or `None`.
pub(super) fn multiline_incompatible(rule: &AuthoredTextlintRule) -> Option<&'static str> {
    if rule.join_wrapped_use {
        Some("join_wrapped_use")
    } else if rule.table_row_only {
        Some("table_row_only")
    } else if rule.in_toml_section.is_some() {
        Some("in_toml_section")
    } else {
        None
    }
}
