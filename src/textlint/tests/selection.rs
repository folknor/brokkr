//! Path selectors, dead scope and `must_scan`.

use super::*;

#[test]
fn must_scan_reports_each_path_the_rule_did_not_scan() {
    let mut r = rule("never");
    r.paths = vec!["src/**".into()];
    r.must_scan = vec!["src/a.rs".into(), "src/b.rs".into(), "docs/c.md".into()];
    let compiled = compile(&[r]).unwrap();
    let files = vec![
        PathBuf::from("src/a.rs"),
        PathBuf::from("src/b.rs"),
        PathBuf::from("docs/c.md"),
    ];
    let admitted = vec![HashSet::from([PathBuf::from("src/a.rs")])];
    let missing: Vec<PathBuf> =
        must_scan_violations(&[&compiled[0]], &admitted, &files, &Withheld::Nothing)
            .map(|v| v.file)
            .collect();
    assert_eq!(
        missing,
        vec![PathBuf::from("src/b.rs"), PathBuf::from("docs/c.md")]
    );
}

fn selection_of(r: AuthoredTextlintRule, files: &[&str], absent: &[&str]) -> Selection {
    let compiled = compile(&[r]).unwrap();
    let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
    let present = |rel: &Path| Ok(!absent.iter().any(|a| rel == Path::new(a)));
    select(&compiled[0], &files, &present).unwrap()
}

#[test]
fn selection_judges_each_paths_glob_and_the_excludes_together() {
    let mut r = rule("never");
    r.paths = vec!["src/**".into(), "benches/**".into(), "src/lib.rs".into()];
    r.exclude = vec!["src/a.rs".into(), "gen/**".into()];
    let s = selection_of(r, &["src/a.rs", "src/lib.rs", "docs/x.md"], &[]);
    // Overlapping globs each count as live; a live sibling hides no dead one.
    assert_eq!(s.dead_paths, vec!["benches/**".to_owned()]);
    assert_eq!(s.dead_excludes, vec!["gen/**".to_owned()]);
    assert_eq!((s.selected, s.remaining), (2, 1));
    assert!(!s.excuses_everything());

    // Two excludes, neither excusing everything alone, excuse it together.
    let mut r = rule("never");
    r.paths = vec!["src/**".into()];
    r.exclude = vec!["src/a.rs".into(), "src/b.rs".into()];
    let s = selection_of(r, &["src/a.rs", "src/b.rs"], &[]);
    assert!(s.dead_paths.is_empty());
    assert!(s.excuses_everything());
}

#[test]
fn an_absent_listed_path_keeps_no_glob_live() {
    // Git keeps listing an unstaged deletion; it selects nothing.
    let mut r = rule("never");
    r.paths = vec!["benches/**".into()];
    let s = selection_of(r, &["benches/a.rs"], &["benches/a.rs"]);
    assert_eq!(s.dead_paths, vec!["benches/**".to_owned()]);
    assert_eq!(s.selected, 0);
    // An empty selection is dead paths, not an exclude excusing all.
    assert!(!s.excuses_everything());
}

#[test]
fn require_live_paths_fails_dead_paths_and_total_exclusion_but_not_a_dead_exclude() {
    let mut r = rule("never");
    r.require_live_paths = true;
    r.exclude = vec!["reserved/**".into()];
    let live = selection_of(r.clone(), &["src/a.rs"], &[]);
    assert_eq!(live.dead_excludes, vec!["reserved/**".to_owned()]);
    assert!(live.dead_scope().is_empty());

    r.paths = vec!["src/**".into(), "benches/**".into()];
    r.exclude = vec!["src/**".into()];
    let messages: Vec<String> = selection_of(r, &["src/a.rs"], &[])
        .dead_scope()
        .into_iter()
        .map(|d| d.message)
        .collect();
    assert_eq!(
        messages,
        vec![
            "require_live_paths: paths glob \"benches/**\" selects no present file".to_owned(),
            "require_live_paths: exclude excuses all 1 file paths selects".to_owned(),
        ]
    );
}

#[test]
fn scan_reports_dead_scope_only_for_rules_that_opt_in() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "dead_scope");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn f() {}\n").unwrap();
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let mut quiet = rule("never");
    quiet.name = "quiet".into();
    quiet.paths = vec!["benches/**".into()];
    let mut strict = quiet.clone();
    strict.name = "strict".into();
    strict.require_live_paths = true;
    let result = scan(console, &tree, &executable(vec![quiet, strict])).unwrap();
    assert!(result.violations.is_empty());
    assert_eq!(
        result.dead_scope,
        vec![DeadScope {
            rule: "strict".into(),
            message: "require_live_paths: paths glob \"benches/**\" selects no present file".into(),
        }]
    );
    assert!(!tree.presence(Path::new("benches/gone.rs")).unwrap());
    assert!(tree.presence(Path::new("src/lib.rs")).unwrap());
}

#[test]
fn exclude_glob_excuses_matching_files() {
    let mut r = rule("panic!");
    r.paths = vec!["crates/**/*.rs".into()];
    r.exclude = vec!["**/*ANYHOW*".into(), "**/anyhow_style_guide*".into()];
    let compiled = compile(&[r]).unwrap();
    let c = &compiled[0];
    // A normal source file is scanned; the style-guide docs are excused.
    assert!(applies(c, Path::new("crates/core/src/lib.rs")));
    assert!(!applies(c, Path::new("crates/core/src/ANYHOW.rs")));
    assert!(!applies(
        c,
        Path::new("crates/core/docs/anyhow_style_guide.rs")
    ));
    // Outside `paths` entirely -> not applicable regardless of exclude.
    assert!(!applies(c, Path::new("examples/demo.rs")));
}
