//! The line pass and its gates.

use super::*;

#[test]
fn displayed_content_marks_truncation() {
    let exact = "\u{e9}".repeat(DISPLAY_CAP);
    assert_eq!(cap(exact.chars()), exact);
    assert_eq!(span_excerpt(&[&exact]), exact);

    let prefix = "\u{e9}".repeat(DISPLAY_CAP - 2);
    assert_eq!(span_excerpt(&[&prefix, "x"]), format!("{prefix} x"));
    let long = format!("{prefix} xy");
    let expected = format!("{}...", "\u{e9}".repeat(DISPLAY_CAP - 3));
    assert_eq!(cap(long.chars()), expected);
    assert_eq!(span_excerpt(&[&prefix, "xy"]), expected);
}

#[test]
fn forbids_a_pattern() {
    assert_eq!(
        run(rule("todo!"), "let x = 1;\ntodo!();\n"),
        vec![(2, "r".into())]
    );
}

#[test]
fn leading_bom_does_not_mis_anchor_line_one() {
    // A file starting with U+FEFF must not shift line 1's first character:
    // a `^use ` rule fires on line 1. Before the BOM strip it silently missed.
    assert_eq!(
        run(rule("^use "), "\u{FEFF}use foo;\n"),
        vec![(1, "r".into())]
    );
}

#[test]
fn non_utf8_text_is_scanned_and_binary_is_skipped() {
    // Latin-1 text: decoded lossily and scanned, not skipped as a pass.
    let latin1 = b"caf\xE9 todo!()\n";
    let text = text_of(latin1).unwrap();
    assert_eq!(run(rule("todo!"), &text), vec![(1, "r".into())]);
    // A NUL in the probe window marks the file binary.
    assert!(text_of(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").is_none());
    assert!(text_of(b"").is_some());
}

#[test]
fn allow_marker_skips_line() {
    let mut r = rule("unwrap\\(\\)");
    r.allow_marker = Some("allow-unwrap".into());
    assert!(run(r, "a.unwrap(); // allow-unwrap\n").is_empty());
}

#[test]
fn except_regex_skips_line() {
    let mut r = rule("panic!");
    r.except = vec!["// in test".into()];
    assert!(run(r, "panic!(); // in test\n").is_empty());
}

#[test]
fn table_row_only_checks_the_first_non_whitespace_character() {
    let mut r = rule("foo-bar");
    r.table_row_only = true;
    let fenced = "```sh\n  | foo-bar\n```\na | foo-bar\n";
    assert_eq!(run(r.clone(), fenced), vec![(2, "r".into())]);
    let src = "a foo-bar in prose\n| cell | foo-bar |\n";
    assert_eq!(run(r, src), vec![(2, "r".into())]);
}

#[test]
fn below_window_does_not_overflow_on_huge_line_distance() {
    let mut r = rule("bad");
    r.require_below = Some(win(usize::MAX, "c"));
    assert_eq!(run(r.clone(), "bad\na\nb\n"), vec![(1, "r".into())]);
    assert!(run(r, "bad\nb\nc\n").is_empty());
}

#[test]
fn header_shaped_values_keep_the_enclosing_section() {
    for delimiter in ["\"\"\"", "'''"] {
        let src = format!(
            "[package]\ndescription = {delimiter}\n[dependencies]\n{delimiter}\n\
             forbidden = true\nitems = [ # ]\n[1]\n]\nforbidden = false\n\
             [dependencies]\nforbidden = true"
        );
        let mut r = rule("forbidden");
        r.in_toml_section = Some("package".into());
        assert_eq!(run(r.clone(), &src), vec![(5, "r".into()), (9, "r".into())]);
        r.in_toml_section = Some("dependencies".into());
        assert_eq!(run(r, &src), vec![(11, "r".into())]);
    }
}

#[test]
fn in_toml_section_gates_to_a_section() {
    let mut r = rule("^tokio");
    r.in_toml_section = Some("dependencies".into());
    let src = "[dependencies]\ntokio = \"1\"\n\n[dev-dependencies]\ntokio = \"1\"\n";
    // Only the `tokio` under [dependencies] (line 2) fires; the one under
    // [dev-dependencies] (line 5) is out of section.
    assert_eq!(run(r, src), vec![(2, "r".into())]);
}

#[test]
fn in_toml_section_recognizes_header_with_trailing_comment() {
    let mut r = rule("^bar");
    r.in_toml_section = Some("dev-dependencies".into());
    let src =
        "[dependencies]\nbar = \"1\"\n\n[dev-dependencies] # workspace test deps\nbar = \"1\"\n";
    // The `bar` under the commented [dev-dependencies] header (line 5) fires;
    // the one under [dependencies] (line 2) is out of section.
    assert_eq!(run(r, src), vec![(5, "r".into())]);
}

#[test]
fn skip_after_exempts_lines_past_the_boundary() {
    let mut r = rule("tokio::spawn\\(");
    r.skip_after = Some("^#\\[cfg\\(test\\)\\]".into());
    // The boundary line itself is still checked; only lines *after* it are
    // exempt. Line 2 fires, line 5 (inside the test module) does not.
    let src = "\
tokio::spawn(a);
let x = 1;
#[cfg(test)]
mod tests {
    tokio::spawn(b);
}
";
    assert_eq!(run(r, src), vec![(1, "r".into())]);
}

#[test]
fn allow_marker_above_suppresses_within_window() {
    let mut r = rule("panic!");
    r.allow_marker = Some("allow-panic".into());
    r.allow_marker_above = 2;
    // Marker two lines above the match -> suppressed.
    assert!(run(r, "// allow-panic\nlet x = 1;\npanic!();\n").is_empty());

    let mut r2 = rule("panic!");
    r2.allow_marker = Some("allow-panic".into());
    r2.allow_marker_above = 1;
    // Marker three lines above but window is only 1 -> still flagged.
    assert_eq!(
        run(r2, "// allow-panic\na;\nb;\npanic!();\n"),
        vec![(4, "r".into())]
    );
}

#[test]
fn allow_marker_above_zero_is_same_line_only() {
    let mut r = rule("panic!");
    r.allow_marker = Some("allow-panic".into());
    // Default window 0: a marker on the line above does not suppress.
    assert_eq!(run(r, "// allow-panic\npanic!();\n"), vec![(2, "r".into())]);
}

#[test]
fn only_if_file_matches_gates_the_whole_file() {
    let mut r = rule("Instant::now\\(\\)");
    r.only_if_file_matches = Some("use std::time::Instant".into());
    // Condition present -> the bare call is flagged.
    let with = "use std::time::Instant;\nlet t = Instant::now();\n";
    assert_eq!(run(r.clone(), with), vec![(2, "r".into())]);
    // Condition absent -> the rule does not fire at all.
    let without = "let t = Instant::now();\n";
    assert!(run(r, without).is_empty());
}

#[test]
fn only_if_file_matches_above_ignores_imports_below_the_match() {
    let mut r = rule("TcpStream::connect");
    r.only_if_file_matches = Some("use\\s+tokio::[^;]*\\bnet\\b".into());
    r.only_if_file_matches_above = true;
    // The seam-correct call on line 1 with the tokio::net import only *below*
    // it (inside a test module) is not armed -> no violation. The whole-file
    // variant would wrongly flag it.
    let src =
        "let s = TcpStream::connect(addr);\nmod tests {\n    use tokio::net::TcpListener;\n}\n";
    assert!(run(r.clone(), src).is_empty());
    // The whole-file (position-blind) variant does flag it.
    let mut blind = r.clone();
    blind.only_if_file_matches_above = false;
    assert_eq!(run(blind, src), vec![(1, "r".into())]);
}

#[test]
fn only_if_file_matches_above_arms_when_import_precedes_the_match() {
    let mut r = rule("TcpStream::connect");
    r.only_if_file_matches = Some("use\\s+tokio::[^;]*\\bnet\\b".into());
    r.only_if_file_matches_above = true;
    // Import above the call -> armed, and the call is flagged.
    let src = "use tokio::net::TcpStream;\nlet s = TcpStream::connect(addr);\n";
    assert_eq!(run(r, src), vec![(2, "r".into())]);
}

#[test]
fn region_code_ignores_matches_in_strings_and_comments() {
    let mut r = rs(rule("todo"));
    r.region = Some("code".into());
    // Only the bare `todo` identifier (line 3) is code; the quoted and
    // commented occurrences are masked out.
    let src = "let s = \"todo later\";\n// todo: nope\nlet todo = 1;\n";
    assert_eq!(run(r, src), vec![(3, "r".into())]);
}

#[test]
fn region_string_targets_message_text_only() {
    let mut r = rs(rule(", got"));
    r.region = Some("string".into());
    // The `, got` inside the message string fires; the one in a comment
    // and the one in a code expression do not.
    let src = "// x, got y\nlet e = \"expected a, got b\";\nfoo(a, got);\n";
    assert_eq!(run(r, src), vec![(2, "r".into())]);
}

#[test]
fn region_comment_targets_comments_only() {
    let mut r = rs(rule("FIXME"));
    r.region = Some("comment".into());
    let src = "let FIXME = 1; // FIXME real\n";
    // Only the comment occurrence is flagged, not the identifier.
    assert_eq!(run(r, src), vec![(1, "r".into())]);
}

#[test]
fn a_file_named_dot_rs_is_in_the_lexical_domain() {
    // `**/*.rs` selects `src/.rs`, which has no extension to Path; the
    // rule's domain is names ending in `.rs`, so the file is lexed.
    let mut r = rs(rule("todo"));
    r.region = Some("code".into());
    assert!(r.paths.iter().all(|glob| glob.ends_with(".rs")));
    let compiled = compile(&[r]).unwrap();
    assert!(compiled[0].paths.is_match("src/.rs"));
    let refs: Vec<&Compiled> = compiled.iter().collect();
    let mut out = Vec::new();
    let src = "// todo\nlet todo = 1;\n";
    scan_file(
        Path::new("src/.rs"),
        src,
        &refs,
        FileClass::default(),
        &mut out,
    );
    assert_eq!(out.iter().map(|v| v.line).collect::<Vec<_>>(), [2]);
}

#[test]
fn skip_after_boundary_line_is_still_checked() {
    // A match on the very boundary line is reported before the latch arms.
    let mut r = rule("MARK");
    r.skip_after = Some("MARK".into());
    let src = "ok\nMARK here\nMARK after\n";
    assert_eq!(run(r, src), vec![(2, "r".into())]);
}

#[test]
fn toml_section_parses_single_and_array_headers() {
    assert_eq!(toml_section("[dependencies]"), Some("dependencies"));
    assert_eq!(toml_section("[[bin]]"), Some("bin"));
    assert_eq!(toml_section("tokio = \"1\""), None);
    // A trailing `# comment` after the closing `]` is ignored.
    assert_eq!(
        toml_section("[dev-dependencies] # workspace test deps"),
        Some("dev-dependencies")
    );
    // A line that merely starts with `[` and contains a `]` is NOT a header:
    // arbitrary trailing text, a markdown reference link, or a slice-pattern
    // match arm must leave the `in_toml_section` latch untouched.
    assert_eq!(toml_section("[foo] bar"), None);
    assert_eq!(toml_section("[label]: http://example.com"), None);
    assert_eq!(toml_section("[a, b] => process(),"), None);
}

#[test]
fn except_above_suppresses_when_pattern_in_window() {
    let mut r = rule("std::thread::spawn");
    r.except_above = Some(win(15, "cfg\\(test\\)"));
    // The `#[cfg(test)]` two lines above is within the 15-line window.
    let src = "#[cfg(test)]\nmod tests {\n    std::thread::spawn(f);\n}\n";
    assert!(run(r, src).is_empty());
}

#[test]
fn except_above_outside_window_still_flags() {
    let mut r = rule("std::thread::spawn");
    // Window of 1: the cfg attribute two lines up is out of reach.
    r.except_above = Some(win(1, "cfg\\(test\\)"));
    let src = "#[cfg(test)]\nlet x = 1;\nstd::thread::spawn(f);\n";
    assert_eq!(run(r, src), vec![(3, "r".into())]);
}

#[test]
fn require_below_flags_unless_token_follows() {
    let mut r = rule("tokio::select!\\s*\\{");
    r.require_below = Some(win(3, "biased;"));
    // `biased;` within 3 lines below -> the select! is disciplined, no hit.
    let ok = "tokio::select! {\n    biased;\n    a = f() => {}\n}\n";
    assert!(run(r.clone(), ok).is_empty());
    // No `biased;` below -> the opener stands as a violation at its line.
    let bad = "tokio::select! {\n    a = f() => {}\n    b = g() => {}\n}\n";
    assert_eq!(run(r, bad), vec![(1, "r".into())]);
}

#[test]
fn window_excludes_the_match_line() {
    let mut r = rule("select");
    // The required token sits only on the match line; the below-window
    // (which excludes it) is clear, so the violation must still stand.
    r.require_below = Some(win(2, "select"));
    let src = "select x\ny;\nz;\n";
    assert_eq!(run(r, src), vec![(1, "r".into())]);
}

#[test]
fn windows_clamp_at_file_boundaries() {
    // A match on the first line with an above-window, and a match on the
    // last line with a below-window: neither over-runs the buffer.
    let mut top = rule("top");
    top.except_above = Some(win(5, "nope"));
    assert_eq!(run(top, "top here\n"), vec![(1, "r".into())]);

    let mut bottom = rule("bottom");
    bottom.require_below = Some(win(5, "nope"));
    assert_eq!(run(bottom, "a;\nbottom here\n"), vec![(2, "r".into())]);
}

#[test]
fn any_matching_context_window_suppresses() {
    let mut base = rule("select");
    base.except_above = Some(win(1, "cfg"));
    base.require_below = Some(win(1, "biased"));
    // cfg above -> suppressed.
    assert!(run(base.clone(), "cfg here\nselect {\n").is_empty());
    // biased below -> suppressed.
    assert!(run(base.clone(), "select {\nbiased;\n").is_empty());
    // Neither window hits -> the violation stands.
    assert_eq!(run(base, "x;\nselect {\ny;\n"), vec![(2, "r".into())]);
}

#[test]
fn region_requires_visible_content_for_admission() {
    let mut r = rs(rule("never"));
    r.region = Some("string".into());
    assert!(!run_classed(r.clone(), "lib.rs", "fn f() {}\n", FileClass::default()).1);
    assert!(run_classed(r, "lib.rs", "fn f() { \"text\"; }\n", FileClass::default()).1);
}

#[test]
fn quoted_toml_header_preserves_hash_and_bracket() {
    let mut r = rule("^bad");
    r.in_toml_section = Some(r#"extra."a#b]c""#.into());
    let source = "[extra.\"a#b]c\"] # header\nbad = 1\n[other]\nbad = 2\n";
    assert_eq!(lines_hit(r, "Cargo.toml", source), vec![2]);
}

#[test]
fn sharing_projections_preserves_rule_order_gates_and_admission() {
    let src = "\u{feff}bad();\r\n// bad\r\ncut\r\n\r\nbad();\r\nbad();\r\n";
    let start = src.rfind("bad").unwrap();
    let spans = std::iter::once(start..src.len()).collect::<Vec<_>>();
    let mask = crate::test_code::FileMask::Production(spans.clone());
    let class = FileClass {
        mask: Some(&mask),
        tests: Some(&spans),
    };
    let code = AuthoredTextlintRule {
        region: Some("code".into()),
        ..rs(rule("bad"))
    };
    let mut rules = Vec::new();
    for multiline in [false, true] {
        for test_code in [TestCode::Skip, TestCode::Only, TestCode::Include] {
            let base = AuthoredTextlintRule {
                multiline,
                test_code,
                ..code.clone()
            };
            rules.extend([
                AuthoredTextlintRule {
                    only_if_file_matches: Some("cut".into()),
                    only_if_file_matches_above: true,
                    ..base.clone()
                },
                AuthoredTextlintRule {
                    skip_after: Some("cut".into()),
                    ..base.clone()
                },
                AuthoredTextlintRule {
                    region: Some("comment".into()),
                    ..base.clone()
                },
                base,
            ]);
        }
    }
    for (i, r) in rules.iter_mut().enumerate() {
        r.name = format!("rule-{i}");
    }
    let compiled = compile(&rules).unwrap();
    let refs: Vec<_> = compiled.iter().collect();
    let path = Path::new("t.rs");
    let mut expected = Vec::new();
    let mut admitted = Vec::new();
    for (i, r) in refs.iter().enumerate() {
        if !scan_file(path, src, &[r], class, &mut expected).is_empty() {
            admitted.push(i);
        }
    }
    let mut actual = Vec::new();
    assert_eq!(scan_file(path, src, &refs, class, &mut actual), admitted);
    assert_eq!(actual, expected);
}
