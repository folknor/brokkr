//! `multiline`.

use super::*;

#[test]
fn multiline_matches_a_rustfmt_wrapped_call_at_its_first_line() {
    let src = "fn f() {\n    let e = io::Error::new(\n        e.kind(),\n        format!(\"x\"),\n    );\n}\n";
    assert_eq!(lines_hit(multiline(RESTRING), "a.rs", src), vec![2]);
    // The per-line rule is blind to it, which is the ticket.
    assert!(lines_hit(rule(RESTRING), "a.rs", src).is_empty());
}

#[test]
fn multiline_reads_crlf_as_lf() {
    let lf = "a\nio::Error::new(\n e.kind(),\n format!(\"x\"))\n";
    let crlf = lf.replace('\n', "\r\n");
    assert_eq!(lines_hit(multiline(RESTRING), "a.rs", lf), vec![2]);
    assert_eq!(lines_hit(multiline(RESTRING), "a.rs", &crlf), vec![2]);
    // An explicit \n and a $ anchor read the same in both.
    assert_eq!(
        lines_hit(multiline(r"one$\ntwo"), "a.txt", "one\r\ntwo\r\n"),
        vec![1]
    );
    assert_eq!(
        lines_hit(multiline(r"one$\ntwo"), "a.txt", "one\ntwo\n"),
        vec![1]
    );
}

#[test]
fn multiline_treats_a_lone_cr_as_text_like_the_line_pass() {
    // `str::lines` does not split on a lone CR, so neither does the view.
    assert!(lines_hit(multiline("^bad$"), "a.txt", "ok\rbad\n").is_empty());
    assert!(lines_hit(rule("^bad$"), "a.txt", "ok\rbad\n").is_empty());
}

#[test]
fn multiline_reports_the_first_visible_line_and_drops_blank_matches() {
    // A leading \s* may start the match on a blank line above.
    assert_eq!(
        lines_hit(multiline(r"^\s*bad\(\)"), "a.txt", "\n\n    bad()\n"),
        vec![3]
    );
    // An anchor-only or all-whitespace match has nothing to point at.
    assert!(lines_hit(multiline("^$"), "a.txt", "a\n\nb\n").is_empty());
    assert!(lines_hit(multiline(r"\n\s*\n"), "a.txt", "a\n\n\nb\n").is_empty());
}

#[test]
fn multiline_reports_every_match_once() {
    let src = "bad(\n)\nok\nbad(\n)\n";
    assert_eq!(
        lines_hit(multiline(r"bad\(\s*\)"), "a.txt", src),
        vec![1, 4]
    );
}

#[test]
fn multiline_region_blanks_a_comment_that_whitespace_then_crosses() {
    let src = "io::Error::new( // why\n    e.kind(), /* note */ format!(\"x\"))\n";
    let r = AuthoredTextlintRule {
        region: Some("code".into()),
        ..rs(multiline(RESTRING))
    };
    assert_eq!(lines_hit(r, "a.rs", src), vec![1]);
    // A match quoted in a comment is out of the code region.
    let quoted = "// io::Error::new(\n//   e.kind(), format!(\"x\"))\n";
    let r = AuthoredTextlintRule {
        region: Some("code".into()),
        ..rs(multiline(RESTRING))
    };
    assert!(lines_hit(r, "a.rs", quoted).is_empty());
}

#[test]
fn multiline_skip_after_bounds_what_a_match_consumes() {
    let r = AuthoredTextlintRule {
        skip_after: Some("^STOP".into()),
        ..multiline(r"first\s+second")
    };
    // The boundary line stays in scope, the lines after it do not.
    assert!(lines_hit(r.clone(), "a.txt", "STOP first\nsecond\n").is_empty());
    assert_eq!(
        lines_hit(r.clone(), "a.txt", "first\nsecond\nSTOP\n"),
        vec![1]
    );
    assert!(lines_hit(r, "a.txt", "STOP\nfirst\nsecond\n").is_empty());
}

#[test]
fn multiline_cannot_consume_test_code_but_its_assertions_see_it() {
    let src = "first();\n#[cfg(test)]\nfn t() {}\nlast();\n";
    let hidden_start = src.find("#[cfg").unwrap();
    let hidden_end = src.find("last").unwrap();
    let hidden: Vec<std::ops::Range<usize>> = std::iter::once(hidden_start..hidden_end).collect();
    let mask = crate::test_code::FileMask::Production(hidden);
    let skip = |pattern: &str| AuthoredTextlintRule {
        test_code: TestCode::Skip,
        ..multiline(pattern)
    };
    // A match may not bridge the hidden test item.
    assert!(
        run_masked(skip(r"first\(\);[\s\S]*last\(\);"), src, &mask)
            .0
            .is_empty()
    );
    // Production text on either side still matches.
    assert_eq!(run_masked(skip(r"last\(\);"), src, &mask).0, vec![4]);
    // `^` after the hidden span sees the real line start.
    assert_eq!(run_masked(skip(r"^last"), src, &mask).0, vec![4]);
}

#[test]
fn multiline_bounds_are_not_synthetic_line_or_file_edges() {
    // A hidden statement mid-line: a sliced search would see `bad` at a
    // line start; the bounded one reads the real text before it.
    let src = "fn f() { helper(); bad(); }\n";
    let start = src.find("helper").unwrap();
    let end = src.find("bad").unwrap();
    let hidden: Vec<std::ops::Range<usize>> = std::iter::once(start..end).collect();
    let mask = crate::test_code::FileMask::Production(hidden);
    let skip = |pattern: &str| AuthoredTextlintRule {
        test_code: TestCode::Skip,
        ..multiline(pattern)
    };
    assert!(run_masked(skip(r"^\s*bad"), src, &mask).0.is_empty());
    assert_eq!(run_masked(skip(r"\bbad"), src, &mask).0, vec![1]);
    // The skip_after cut is not the end of the file.
    let cut = AuthoredTextlintRule {
        skip_after: Some("^STOP".into()),
        ..multiline(r"STOP\n\z")
    };
    assert!(lines_hit(cut.clone(), "a.txt", "STOP\nmore\n").is_empty());
    assert_eq!(lines_hit(cut, "a.txt", "x\nSTOP\n"), vec![2]);
}

#[test]
fn multiline_positional_precondition_uses_the_first_visible_line() {
    let r = AuthoredTextlintRule {
        only_if_file_matches: Some("^use x".into()),
        only_if_file_matches_above: true,
        ..multiline(r"bad\(\s*\)")
    };
    assert_eq!(
        lines_hit(r.clone(), "a.txt", "bad(\n)\nuse x\nbad(\n)\n"),
        vec![4]
    );
    assert!(lines_hit(r, "a.txt", "bad(\n)\n").is_empty());
}

#[test]
fn multiline_gates_anchor_to_the_span() {
    let src = "x(\n  y) // ok-here\n";
    let marked = AuthoredTextlintRule {
        allow_marker: Some("ok-here".into()),
        ..multiline(r"x\(\s*y\)")
    };
    assert!(lines_hit(marked, "a.txt", src).is_empty());
    let excepted = AuthoredTextlintRule {
        except: vec!["ok-here".into()],
        ..multiline(r"x\(\s*y\)")
    };
    assert!(lines_hit(excepted, "a.txt", src).is_empty());
    // A marker below the span's last visible line does not count.
    let below = AuthoredTextlintRule {
        allow_marker: Some("ok-here".into()),
        ..multiline(r"a\s*b")
    };
    assert_eq!(lines_hit(below, "a.txt", "a\nb\n// ok-here\n"), vec![1]);
}

#[test]
fn multiline_keeps_line_numbers_across_multibyte_text_and_a_bom() {
    let src = "\u{FEFF}// ééé\nbad(\n)\n";
    let r = AuthoredTextlintRule {
        region: Some("code".into()),
        ..rs(multiline(r"bad\(\s*\)"))
    };
    assert_eq!(lines_hit(r, "a.rs", src), vec![2]);
}
