//! Exercise admission through the check trailer, including journal replay.

use super::{Any, Lab, write};
use serde_json::Value;

fn check(seed: u64, lanes: &str, a: &str, b: &str) -> Value {
    let lab = Lab::new(seed);
    lab.config(lanes);
    for (name, body) in [("a", a), ("b", b), ("c", ""), ("d", "")] {
        write(
            &lab.root.join(format!("app/tests/{name}.rs")),
            &format!("#[test] fn test_{name}() {{ {body} }}"),
        );
    }
    let log = lab.expect_exit(&["check", "--json", "-p", "app"], "", Any, 1);
    let report: Value = log
        .lines()
        .find_map(|s| serde_json::from_str(s).ok())
        .unwrap();
    let inventory = &report["diagnostic_continuation"]["inventory"];
    assert_eq!(inventory["journal_closed"], true, "{log}");
    assert_eq!(report["termination"]["kind"], "fail_fast", "{report}");
    assert_eq!(report["termination"]["scope"], "two", "{report}");
    report
}

const OVERLAP: &str = "
[[check]]
name='one'
resolve='workspace'
packages=['app']
tests=['a']
parallel={budget=2,overlap=true}
[[check]]
name='two'
resolve='workspace'
packages=['app']
tests=['b','c','d']
parallel={budget=2,overlap=true}
";

const RED: &str = r#"
    for _ in 0..300 {
        if std::path::Path::new("ready").exists() { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!std::path::Path::new("ready").exists());
"#;

fn candidate(report: &Value, name: &str, outcome: &str, detail: Option<&str>) {
    let rows = report["diagnostic_continuation"]["candidates"]
        .as_array()
        .unwrap();
    let row = rows.iter().find(|r| r["test"] == name).unwrap();
    assert_eq!(row["outcome"], outcome, "{report}");
    assert_eq!(row["detail"], serde_json::json!(detail), "{report}");
}

#[test]
fn refused_peers_do_not_explain_a_crashed_binary() {
    let report = check(
        22,
        OVERLAP,
        RED,
        r#"
        std::fs::write("ready", "").unwrap();
        // Both refusals must reach disk while B is still running.
        let run = std::fs::read_dir("../.brokkr/accounting").unwrap().next().unwrap().unwrap();
        let file = run.path().join("journal.jsonl");
        for _ in 0..300 {
            if std::fs::read_to_string(&file).unwrap().matches("fail_fast").count() == 2 {
                std::process::abort();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    #[test] fn test_z() {
    "#,
    );
    candidate(&report, "test_b", "interrupted", Some("signal"));
    candidate(&report, "test_z", "unobserved", None);
    for name in ["test_c", "test_d"] {
        candidate(&report, name, "unobserved", Some("fail_fast"));
    }
}

#[test]
fn without_overlap_the_whole_second_lane_stays_unstarted() {
    let lanes = OVERLAP.replace(",overlap=true", "").replace(
        "name='two'",
        "name='excluded'
resolve='workspace'
packages=['shared']
[[check]]
name='two'",
    );
    let report = check(23, &lanes, "assert_eq!(std::env::args().count(), 0);", "");
    for name in ["test_b", "test_c", "test_d"] {
        candidate(&report, name, "unobserved", Some("fail_fast"));
    }
}

#[test]
fn a_later_sweep_can_close_its_own_queue_before_the_first_starts() {
    // With one slot and no history, ties go by binary key. A fails,
    // refusing B in the same sweep, then C and D in the earlier sweep.
    let lanes = OVERLAP
        .replace("budget=2", "budget=1")
        .replace("tests=['a']", "tests=['c','d']")
        .replace("tests=['b','c','d']", "tests=['a','b']");
    let report = check(24, &lanes, "assert_eq!(std::env::args().count(), 0);", "");
    for name in ["test_b", "test_c", "test_d"] {
        candidate(&report, name, "unobserved", Some("fail_fast"));
    }
}

#[test]
fn a_doctest_runs_between_opted_in_sweeps() {
    let lab = Lab::new(25);
    lab.config(
        &OVERLAP
            .replace(
                "name='two'",
                "name='docs'
resolve='workspace'
packages=['shared']
doc_only=true
[[check]]
name='two'",
            )
            .replace("tests=['b','c','d']", "tests=['b']"),
    );
    write(
        &lab.root.join("app/tests/a.rs"),
        r#"#[test] fn first() { shared::record("first"); }"#,
    );
    write(
        &lab.root.join("app/tests/b.rs"),
        r#"#[test] fn last() { shared::record("last"); }"#,
    );
    lab.run(&["check"], "first-1-false doc-1-false last-1-false", Any);
    assert_eq!(
        std::fs::read_to_string(lab.home.join("ran")).unwrap(),
        "first-1-false\ndoc-1-false\nlast-1-false\n"
    );
}

#[test]
fn a_single_opted_in_sweep_continues_after_failure() {
    let lab = Lab::new(26);
    lab.config(
        "
[[check]]
name='alone'
resolve='workspace'
packages=['app']
tests=['a','b']
parallel={budget=1,overlap=true}
",
    );
    write(
        &lab.root.join("app/tests/a.rs"),
        "#[test] fn first() { panic!(); }",
    );
    write(
        &lab.root.join("app/tests/b.rs"),
        r#"#[test] fn last() { shared::record("last"); }"#,
    );
    lab.expect_exit(&["check", "--json"], "last-1-false", Any, 1);
}
