//! `test_code`: masks, admission and what a classifier failure withholds.

use super::*;

/// Scan `src` with one rule given a test selection of the spans of
/// `needles`.
fn run_selected(rule: AuthoredTextlintRule, src: &str, needles: &[&str]) -> (Vec<usize>, bool) {
    let spans: Vec<std::ops::Range<usize>> = needles
        .iter()
        .map(|n| {
            let start = src.find(n).unwrap();
            start..start + n.len()
        })
        .collect();
    let class = FileClass {
        mask: None,
        tests: Some(&spans),
    };
    run_classed(rule, "t.rs", src, class)
}

#[test]
fn only_test_matches_inside_the_selection_alone() {
    let src = "fn p() { sleep(); }\n#[cfg(test)]\nmod tests {\n    fn t() { sleep(); }\n}\n";
    let mut r = rs(rule("sleep"));
    r.test_code = TestCode::Only;
    r.region = Some("code".into());
    let test_mod = "#[cfg(test)]\nmod tests {\n    fn t() { sleep(); }\n}";
    assert_eq!(run_selected(r.clone(), src, &[test_mod]), (vec![4], true));
    // Nothing selected: nothing matches and the file is not admitted.
    assert_eq!(run_selected(r.clone(), src, &[]), (vec![], false));
    // A whitespace-shaped pattern never fires on hidden production lines.
    let mut blank = rule(r"^\s*$");
    blank.test_code = TestCode::Only;
    assert_eq!(
        run_selected(blank, "fn p() {}\n\n", &[]).0,
        Vec::<usize>::new()
    );
}

#[test]
fn only_test_scans_no_file_without_a_selection() {
    // Not Rust, or not classified: an `only` rule has nothing in scope,
    // while a `skip` rule scans the file whole.
    let mut only = rule("sleep");
    only.test_code = TestCode::Only;
    assert_eq!(
        run_classed(only, "notes.md", "sleep\n", FileClass::default()),
        (vec![], false)
    );
    let mut skip = rule("sleep");
    skip.test_code = TestCode::Skip;
    assert_eq!(
        run_classed(skip, "notes.md", "sleep\n", FileClass::default()),
        (vec![1], true)
    );
}

fn masked_span(src: &str, needle: &str) -> crate::test_code::FileMask {
    let start = src.find(needle).unwrap();
    let span = start..start + needle.len();
    crate::test_code::FileMask::Production(std::iter::once(span).collect())
}

#[test]
fn skip_test_blanks_test_bytes_and_composes_with_region() {
    let src = "fn p() { forbidden(); } fn q() { \"forbidden\"; }\n#[cfg(test)]\nfn t() { forbidden(); }\n";
    let mask = masked_span(src, "#[cfg(test)]\nfn t() { forbidden(); }");
    let mut r = rs(rule("forbidden"));
    r.test_code = TestCode::Skip;
    r.region = Some("code".into());
    assert_eq!(run_masked(r.clone(), src, &mask), (vec![1], true));
    // Without skip_test the mask is ignored.
    r.test_code = TestCode::Include;
    assert_eq!(run_masked(r, src, &mask).0, vec![1, 3]);
}

#[test]
fn a_wholly_test_file_is_not_admitted() {
    let mut r = rule("forbidden");
    r.test_code = TestCode::Skip;
    let src = "fn t() { forbidden(); }\n";
    assert_eq!(
        run_masked(r, src, &crate::test_code::FileMask::Test),
        (vec![], false)
    );
}

#[test]
fn blanked_test_lines_never_reach_the_pattern() {
    let mut r = rule(r"^\s+$");
    r.test_code = TestCode::Skip;
    let src = "fn t() { forbidden(); }\n";
    assert_eq!(
        run_masked(r.clone(), src, &crate::test_code::FileMask::Test).0,
        Vec::<usize>::new()
    );
    let mixed = "fn p() {}\n#[cfg(test)]\nfn t() {}\n";
    let mask = masked_span(mixed, "#[cfg(test)]\nfn t() {}");
    assert_eq!(run_masked(r.clone(), mixed, &mask).0, Vec::<usize>::new());
    // An indented masked statement leaves its indentation unmasked.
    let indented = "fn p() {\n    #[cfg(test)] let fixture = 1;\n}\n";
    let mask = masked_span(indented, "#[cfg(test)] let fixture = 1;");
    assert_eq!(
        run_masked(r.clone(), indented, &mask).0,
        Vec::<usize>::new()
    );
    // Blank lines inside a masked module are test code; blank lines
    // between production items are not.
    let blanks = "fn p() {}\n    \n#[cfg(test)]\nmod tests {\n    \n\n}\n";
    let mask = masked_span(blanks, "#[cfg(test)]\nmod tests {\n    \n\n}");
    assert_eq!(run_masked(r.clone(), blanks, &mask).0, vec![2]);
    let mut empty = rule("^$");
    empty.test_code = TestCode::Skip;
    assert_eq!(
        run_masked(empty.clone(), blanks, &mask).0,
        Vec::<usize>::new()
    );
    assert_eq!(
        run_masked(empty, "a\n\nb\n", &crate::test_code::FileMask::Test).0,
        Vec::<usize>::new()
    );
}

#[test]
fn a_comment_beside_masked_code_does_not_admit_the_file() {
    let src = "// explanation\n#[cfg(test)]\nmod fixtures {}\n";
    let mask = masked_span(src, "#[cfg(test)]\nmod fixtures {}");
    let mut r = rule("never");
    r.test_code = TestCode::Skip;
    assert!(!run_masked(r, src, &mask).1);
}

#[test]
fn an_unsatisfied_positional_precondition_does_not_admit_the_file() {
    let mut r = rule("never");
    r.only_if_file_matches = Some("^use x".into());
    r.only_if_file_matches_above = true;
    let none = crate::test_code::FileMask::Production(Vec::new());
    assert!(!run_masked(r.clone(), "fn p() {}\n", &none).1);
    assert!(run_masked(r, "use x;\nfn p() {}\n", &none).1);
}

fn tripwire_notes(selecting: TestCode) -> Vec<String> {
    let mut excluded = rule("forbidden");
    excluded.test_code = TestCode::Skip;
    excluded.exclude = vec!["src/*_tests.rs".into()];
    let mut other = rule("forbidden");
    other.test_code = selecting;
    let compiled = compile(&[excluded, other]).unwrap();
    let compiled: Vec<_> = compiled.iter().collect();
    let mut classification = crate::test_code::Classification::default();
    classification.notes.push((
        Some(PathBuf::from("src/config_tests.rs")),
        "scanned as production".into(),
    ));
    classification_notes(&classification, &compiled)
        .map(str::to_owned)
        .collect()
}

#[test]
fn tripwire_is_silent_when_no_scoped_rule_selects_the_file() {
    assert!(tripwire_notes(TestCode::Include).is_empty());
}

#[test]
fn tripwire_warns_when_a_scoped_rule_selects_the_file() {
    for scoped in [TestCode::Skip, TestCode::Only] {
        assert_eq!(tripwire_notes(scoped), vec!["scanned as production"]);
    }
}

/// `src/b.rs`: `forbidden` in production on line 1 and in a test module
/// on line 3.
const MIXED: &str = "fn p() { forbidden(); }\n#[cfg(test)]\nmod t { fn x() { forbidden(); } }\n";

/// The rules a scan over `src/lib.rs`, `src/b.rs` ([`MIXED`]) and
/// `notes.md`, each holding `forbidden`, is judged by: one per `test_code`
/// scope, each naming `src/lib.rs` in `must_scan`, plus a
/// `require_live_paths` rule over an absent directory.
fn classifier_fixture(
    console: &crate::output::ConsoleSession,
    name: &str,
) -> (crate::scope::TreeSnapshot, Vec<TextlintRule>) {
    let root = crate::scope::test_git_tree(console, "textlint", name);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn f() { forbidden(); }\n").unwrap();
    std::fs::write(root.join("src/b.rs"), MIXED).unwrap();
    std::fs::write(root.join("notes.md"), "forbidden\n").unwrap();
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let mut rules = Vec::new();
    for (name, test_code) in [
        ("plain", TestCode::Include),
        ("skip", TestCode::Skip),
        ("only", TestCode::Only),
    ] {
        let mut r = rule("forbidden");
        r.name = name.into();
        r.test_code = test_code;
        r.must_scan = vec!["src/lib.rs".into(), "src/gone.rs".into()];
        rules.push(r);
    }
    let mut strict = rule("never");
    strict.name = "strict".into();
    strict.paths = vec!["benches/**".into()];
    strict.require_live_paths = true;
    rules.push(strict);
    (tree, executable(rules))
}

/// A classifier that fails outright withholds every `test_code` rule's
/// Rust files and nothing else: the plain rule, the `skip` rule's
/// non-Rust file, dead scope and the selector-only `must_scan` failures
/// are all still reported, beside the classifier's own error, kind kept
/// (a metadata failure is not turned into a refusal).
#[test]
fn a_failed_classification_withholds_only_what_needs_it() {
    let console = &crate::output::ConsoleSession::new();
    let (tree, rules) = classifier_fixture(console, "classifier_failed");
    let failing: &Classify = &|_, _, _| Err(DevError::Config("metadata failed".into()));
    let scan = scan_with(console, &tree, &rules, failing).unwrap();
    assert!(matches!(
        scan.classifier_error,
        Some(DevError::Config(ref m)) if m == "metadata failed"
    ));
    assert_eq!(scan.dead_scope.len(), 1);
    assert_eq!(scan.dead_scope[0].rule, "strict");
    assert_eq!(
        hits(&scan),
        vec![
            hit("only", "src/gone.rs", 0),
            hit("plain", "notes.md", 1),
            hit("plain", "src/b.rs", 1),
            hit("plain", "src/b.rs", 3),
            hit("plain", "src/gone.rs", 0),
            hit("plain", "src/lib.rs", 1),
            hit("skip", "notes.md", 1),
            hit("skip", "src/gone.rs", 0),
        ]
    );

    // An interruption is not deferred behind the rest of the scan.
    let interrupted: &Classify = &|_, _, _| Err(DevError::Interrupted);
    assert!(matches!(
        scan_with(console, &tree, &rules, interrupted),
        Err(DevError::Interrupted)
    ));
}

/// An unresolved bare `#[test]` withholds exactly the `only` rule's pair
/// with the unresolved file: the same rule still selects the test module
/// of a resolved file, the `skip` rule still masks it, and the withheld
/// `must_scan` path is not reported as unscanned.
#[test]
fn an_unresolved_refusal_withholds_only_its_pairs() {
    let console = &crate::output::ConsoleSession::new();
    let (tree, rules) = classifier_fixture(console, "classifier_unresolved");
    let unresolved: &Classify = &|_, _, _| {
        let start = MIXED.find("#[cfg(test)]").unwrap();
        let span = start..MIXED.len();
        Ok(Some(crate::test_code::Classification::for_tests(
            vec![(
                "src/b.rs",
                crate::test_code::FileMask::Production(vec![span.clone()]),
                vec![span],
            )],
            &["src/lib.rs"],
            &["src/lib.rs: use x as test"],
        )))
    };
    let scan = scan_with(console, &tree, &rules, unresolved).unwrap();
    let Some(DevError::Refused(message)) = &scan.classifier_error else {
        panic!(
            "expected a refusal, got {:?}",
            scan.classifier_error.is_some()
        );
    };
    assert!(message.contains("src/lib.rs (rule \"only\")"), "{message}");
    assert_eq!(scan.dead_scope.len(), 1);
    assert_eq!(
        hits(&scan),
        vec![
            hit("only", "src/b.rs", 3),
            hit("only", "src/gone.rs", 0),
            hit("plain", "notes.md", 1),
            hit("plain", "src/b.rs", 1),
            hit("plain", "src/b.rs", 3),
            hit("plain", "src/gone.rs", 0),
            hit("plain", "src/lib.rs", 1),
            hit("skip", "notes.md", 1),
            hit("skip", "src/b.rs", 1),
            hit("skip", "src/gone.rs", 0),
            hit("skip", "src/lib.rs", 1),
        ]
    );
}
