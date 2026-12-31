//! The rule builders and scan runners the tests below share.

#![allow(clippy::unwrap_used)]

use super::matcher::{span_excerpt, toml_section};
use super::*;
use crate::config::{AuthoredTextlintRule, TestCode};

mod compile;
mod imports;
mod lines;
mod multiline;
mod scan;
mod selection;
mod test_code;

fn scan_file(
    rel: &Path,
    content: &str,
    rules: &[&Compiled],
    class: FileClass<'_>,
    out: &mut Vec<TextlintViolation>,
) -> Vec<usize> {
    matcher::scan_file(rel, content, rules, class, &mut ScanBudget::new(), out).unwrap()
}

fn compile(rules: &[AuthoredTextlintRule]) -> Result<Vec<Compiled>, DevError> {
    rules.iter().map(compile_rule).collect()
}

fn executable(rules: Vec<AuthoredTextlintRule>) -> Vec<TextlintRule> {
    rules
        .into_iter()
        .map(|rule| TextlintRule::new(rule).unwrap())
        .collect()
}

/// Scan `src` with one rule under a test-code mask; return the hit lines
/// and whether the rule admitted the file (`must_scan`'s notion).
fn run_masked(
    rule: AuthoredTextlintRule,
    src: &str,
    mask: &crate::test_code::FileMask,
) -> (Vec<usize>, bool) {
    let class = FileClass {
        mask: Some(mask),
        tests: None,
    };
    run_classed(rule, "t.rs", src, class)
}

fn run_classed(
    rule: AuthoredTextlintRule,
    rel: &str,
    src: &str,
    class: FileClass<'_>,
) -> (Vec<usize>, bool) {
    let compiled = compile(&[rule]).unwrap();
    let refs: Vec<&Compiled> = compiled.iter().collect();
    let mut out = Vec::new();
    let admitted = scan_file(Path::new(rel), src, &refs, class, &mut out);
    (out.iter().map(|v| v.line).collect(), admitted == vec![0])
}

/// (rule, file, line) of every violation, sorted; a `must_scan` failure
/// is line 0.
fn hits(scan: &TextlintScan) -> Vec<(String, String, usize)> {
    let mut out: Vec<(String, String, usize)> = scan
        .violations
        .iter()
        .map(|v| (v.rule.clone(), v.file.display().to_string(), v.line))
        .collect();
    out.sort();
    out
}

fn hit(rule: &str, file: &str, line: usize) -> (String, String, usize) {
    (rule.into(), file.into(), line)
}

/// Compile one rule and scan a source string; return (line, rule) hits.
fn run(rule: AuthoredTextlintRule, src: &str) -> Vec<(usize, String)> {
    let compiled = compile(&[rule]).unwrap();
    let refs: Vec<&Compiled> = compiled.iter().collect();
    let mut out = Vec::new();
    scan_file(
        Path::new("t.rs"),
        src,
        &refs,
        FileClass::default(),
        &mut out,
    );
    out.iter().map(|v| (v.line, v.rule.clone())).collect()
}

fn rule(pattern: &str) -> AuthoredTextlintRule {
    AuthoredTextlintRule {
        name: "r".into(),
        pattern: pattern.into(),
        paths: vec!["**/*".into()],
        exclude: Vec::new(),
        message: "m".into(),
        allow_marker: None,
        allow_marker_above: 0,
        except: Vec::new(),
        in_toml_section: None,
        table_row_only: false,
        skip_after: None,
        only_if_file_matches: None,
        only_if_file_matches_above: false,
        region: None,
        join_wrapped_use: false,
        multiline: false,
        except_above: None,
        except_below: None,
        require_above: None,
        require_below: None,
        test_code: TestCode::Include,
        must_scan: Vec::new(),
        require_live_paths: false,
    }
}

/// `rule` scoped to Rust files, as `region` and `join_wrapped_use` require.
fn rs(rule: AuthoredTextlintRule) -> AuthoredTextlintRule {
    AuthoredTextlintRule {
        paths: vec!["**/*.rs".into()],
        ..rule
    }
}

fn multiline(pattern: &str) -> AuthoredTextlintRule {
    AuthoredTextlintRule {
        multiline: true,
        ..rule(pattern)
    }
}

fn lines_hit(rule: AuthoredTextlintRule, rel: &str, src: &str) -> Vec<usize> {
    run_classed(rule, rel, src, FileClass::default()).0
}

const RESTRING: &str = r"\bio::Error::new\(\s*\w+\.kind\(\)\s*,\s*(?:\w+\.to_string\(\)|format!)";

fn win(lines: usize, pattern: &str) -> crate::config::ContextWindow {
    crate::config::ContextWindow {
        lines,
        pattern: pattern.into(),
    }
}
