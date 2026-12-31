//! What a rule may and may not combine.

use super::*;

#[test]
fn skip_test_with_join_wrapped_use_is_a_config_error() {
    let mut r = rule("use a");
    r.test_code = TestCode::Skip;
    r.join_wrapped_use = true;
    assert!(compile(&[r]).is_err());
}

#[test]
fn multiline_refuses_line_predicates_and_join() {
    for (r, field) in [
        (
            AuthoredTextlintRule {
                join_wrapped_use: true,
                ..multiline("use")
            },
            "join_wrapped_use",
        ),
        (
            AuthoredTextlintRule {
                table_row_only: true,
                ..multiline("x")
            },
            "table_row_only",
        ),
        (
            AuthoredTextlintRule {
                in_toml_section: Some("deps".into()),
                ..multiline("x")
            },
            "in_toml_section",
        ),
    ] {
        let error = compile(&[r]).unwrap_err().to_string();
        assert!(
            error.contains(field) && error.contains("multiline"),
            "{error}"
        );
    }
}

#[test]
fn only_if_file_matches_above_without_base_is_a_config_error() {
    let mut r = rule("x");
    r.only_if_file_matches_above = true;
    assert!(compile(&[r]).is_err());
}

#[test]
fn lexical_modes_refuse_a_glob_that_can_select_other_file_types() {
    for glob in ["src/**", "**/*.ts", "**/*.{rs,ts}", "docs/*.md"] {
        let mut region = rule("x");
        region.region = Some("code".into());
        region.paths = vec!["src/**/*.rs".into(), glob.into()];
        let err = compile(&[region]).unwrap_err().to_string();
        assert!(err.contains("region") && err.contains(glob), "{err}");

        let mut join = rule("use x");
        join.join_wrapped_use = true;
        join.paths = vec![glob.into()];
        let err = compile(&[join]).unwrap_err().to_string();
        assert!(
            err.contains("join_wrapped_use") && err.contains(glob),
            "{err}"
        );
    }
    // Without a lexical mode any glob stays legal.
    assert!(compile(&[rule("x")]).is_ok());
}

#[test]
fn unknown_region_is_a_config_error() {
    let mut r = rule("x");
    r.region = Some("doc".into());
    assert!(compile(&[r]).is_err());
}

#[test]
fn allow_marker_above_without_marker_is_a_config_error() {
    let mut r = rule("panic!");
    r.allow_marker_above = 3;
    assert!(compile(&[r]).is_err());
}

#[test]
fn join_wrapped_use_with_specific_except_is_allowed() {
    // A genuine import rule may except one *specific* import without tripping
    // the guard - the probe `use a::b;` does not match a narrow pattern.
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    r.except = vec!["use tracing::info".into()];
    assert!(compile(&[r]).is_ok());
}

#[test]
fn join_wrapped_use_with_region_is_a_config_error() {
    // `region` scopes the per-line pass; the join pass matches joined `use`
    // statements (always code), so the predicate can only no-op the rule.
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    r.region = Some("code".into());
    assert!(compile(&[r]).is_err());
}

#[test]
fn join_wrapped_use_with_table_row_only_is_a_config_error() {
    // A `use` statement is never a markdown table row.
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    r.table_row_only = true;
    assert!(compile(&[r]).is_err());
}

#[test]
fn join_wrapped_use_with_in_toml_section_is_a_config_error() {
    // A `use` statement is never inside a TOML `[section]`.
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    r.in_toml_section = Some("dependencies".into());
    assert!(compile(&[r]).is_err());
}

#[test]
fn except_use_lines_without_join_is_fine() {
    // Without join_wrapped_use the rule scans every physical line, so
    // excepting `use` lines is the ordinary, valid way to skip imports.
    let mut r = rule("nautilus_[a-z_]+::.*::[A-Z]");
    r.except = vec![r"^\s*use\s".into()];
    assert!(compile(&[r]).is_ok());
}

#[test]
fn zero_line_window_is_a_config_error() {
    let mut r = rule("x");
    r.require_below = Some(win(0, "y"));
    assert!(compile(&[r]).is_err());
}

#[test]
fn invalid_window_pattern_is_a_config_error() {
    let mut r = rule("x");
    r.except_above = Some(win(3, "["));
    assert!(compile(&[r]).is_err());
}
