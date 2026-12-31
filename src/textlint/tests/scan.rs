//! Whole scans over a Git tree.

use super::*;

#[test]
fn no_rules_scans_nothing_and_says_so() {
    let console = &crate::output::ConsoleSession::new();
    // The early return must not report a file count it never earned - the
    // green line's whole value is that the number is falsifiable.
    let root = crate::scope::test_git_tree(console, "textlint", "no_rules");
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let scan = scan(console, &tree, &[]).unwrap();
    assert!(scan.violations.is_empty());
    assert_eq!(scan.files, 0);
}

#[test]
fn scan_walks_git_files_and_applies_rule_globs() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "scan_tree");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "unsafe { work(); }\n").unwrap();

    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let result = scan(console, &tree, &executable(vec![rule("unsafe")])).unwrap();
    assert_eq!(result.files, 1);
    assert_eq!(result.violations.len(), 1);
    assert_eq!(result.violations[0].file, PathBuf::from("src/lib.rs"));
}

#[test]
fn file_count_requires_admission() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "file_admission");
    std::fs::write(root.join("sample.rs"), "fn visible() {}\n").unwrap();
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let mut r = rule("visible");
    r.only_if_file_matches = Some("absent".into());
    let result = scan(console, &tree, &executable(vec![r])).unwrap();
    assert_eq!(result.files, 0);
    assert!(result.violations.is_empty());
}

#[test]
fn large_binary_prefix_is_skipped_and_large_text_is_incomplete() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "source_limits");
    let binary = std::fs::File::create(root.join("asset.bin")).unwrap();
    binary.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
    let rules = executable(vec![rule("xxx")]);
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let result = scan(console, &tree, &rules).unwrap();
    assert!(result.incomplete.is_none());
    assert_eq!(result.files, 0);

    std::fs::write(root.join("asset.txt"), vec![b'x'; MAX_FILE_BYTES + 1]).unwrap();
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
    let result = scan(console, &tree, &rules).unwrap();
    let message = result.incomplete.unwrap().to_string();
    assert!(message.contains("textlint scan incomplete"), "{message}");
    assert!(message.contains("asset.txt"), "{message}");
}

/// Near the start of a file the repair marker reads as binary content, and
/// past the probe the text is a mixture of both versions.
#[test]
fn an_unfinished_repair_makes_the_scan_incomplete() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "unfinished_repair");
    std::fs::write(root.join("other.md"), "forbidden\n").unwrap();
    let rules = executable(vec![rule("forbidden")]);
    let path = root.join("torn.md");
    let scan = || {
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        scan(console, &tree, &rules).unwrap()
    };
    for filler in [0, BINARY_PROBE] {
        let original = format!("\u{2014} forbidden\n{}", "x\n".repeat(filler));
        let intended = original.replace('\u{2014}', "-");
        std::fs::write(&path, &original).unwrap();
        crate::scope::leave_unfinished(&path, intended.as_bytes(), 1);
        let torn = scan();
        assert_eq!(hits(&torn), vec![hit("r", "other.md", 1)]);
        let message = torn.incomplete.unwrap().to_string();
        assert!(message.contains("torn.md"), "{message}");
        assert!(message.contains("cut short"), "{message}");

        // An edit of the torn file can keep the marker.
        let mut edited = std::fs::read(&path).unwrap();
        edited.extend_from_slice(b"edit\n");
        std::fs::write(&path, edited).unwrap();
        assert!(scan().incomplete.is_some());

        // A whole version is judged, whatever backup is left.
        std::fs::write(&path, &intended).unwrap();
        let whole = scan();
        assert!(whole.incomplete.is_none());
        assert_eq!(whole.violations.len(), 2);
        crate::scope::recover_repair(&path).unwrap();
    }
}

#[test]
fn project_rules_catch_a_violation_in_their_authored_scope() {
    let config = toml::from_str(include_str!("../../../brokkr.toml")).unwrap();
    for rule in crate::config::parse_textlint(&config).unwrap() {
        let (rel, source) = violating_fixture(&rule.name);
        let compiled = rule.compiled();
        let rel = Path::new(rel);
        assert!(
            applies(compiled, rel),
            "{:?} excludes its fixture",
            rule.name
        );
        let mut violations = Vec::new();
        scan_file(
            rel,
            source,
            &[compiled],
            FileClass::default(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "{:?} did not catch one violation",
            rule.name
        );
    }
}

// Exercise the real selector and matcher for every repo rule. Some
// fixtures split their spelling to stay inert in the enclosing source.
fn violating_fixture(name: &str) -> (&str, &str) {
    let rust = "src/example.rs";
    let schema = "src/cli/schema.rs";
    match name {
        "docs-cite-no-line-numbers" => ("README.md", "See app.rs:12."),
        "docs-never-cite-notes" => ("README.md", "See notes/internal.md."),
        "docs-never-cite-reference" => ("docs/commands/check.md", "See reference/internal.md."),
        "durable-docs-avoid-machine-local-paths" => ("README.md", "Read /home/person/input."),
        "owned-source-comments-have-durable-context" => (schema, "// TODO #123"),
        "owned-source-strings-have-durable-context" => {
            (schema, r#"const MSG: &str = "TODO #123";"#)
        }
        "dataset-defaults-have-one-owner" => (schema, r#"#[arg(default_value = "denmark")]"#),
        "comments-never-cite-notes" => (rust, "// See notes/internal.md."),
        "brokkr-state-paths-use-layouts" => (rust, concat!("let _ = \".", "brokkr/state\";")),
        "cargo-home-has-one-resolver" => (rust, concat!("env::var_os(", r#""CARGO_HOME")"#)),
        "cargo-config-names-have-one-owner" => (rust, r#"path.join("config.toml")"#),
        "child-environment-keys-use-catalogue" => (rust, r#"const KEY: &str = "BROKKR_EXAMPLE";"#),
        "git-commands-have-one-constructor" => {
            (rust, concat!("ChildPolicy::plain_command(", r#""git")"#))
        }
        "launch-paths-keep-their-spelling" => ("src/runnables.rs", "path.display().to_string()"),
        "startup-arguments-and-environment-use-snapshot" => (rust, "env::args_os()"),
        "startup-working-directory-use-snapshot" => ("src/project.rs", "env::current_dir()"),
        "rustc-version-probe-has-one-owner" => (rust, concat!(r#"cmd.arg("-v"#, r#"V")"#)),
        "dellingr-crate-through-the-seam" => (rust, "use ::dellingr::Vm;"),
        "reserved-mutations-through-the-gate" => ("src/atomic_write.rs", "fs::remove_file(path)"),
        "procfs-clock-tick-source" => (rust, "libc::_SC_CLK_TCK"),
        "no-system-temp" => ("crates/example/src/lib.rs", "std::env::temp_dir()"),
        "no-system-temp-literal" => (rust, concat!("let _ = \"/t", "mp/x\";")),
        "operator-prefixes-use-output" => (rust, concat!("println!", r#"("[run] hello")"#)),
        "padded-operator-prefixes-use-output" => (rust, concat!("let _ = \"[", "run]  hello\";")),
        // A crate path, so the fixture proves the rule reaches crates/.
        "diagnostic-paths-use-output" => ("crates/example/src/lib.rs", "path\n    .display()"),
        "standard-streams-use-output" => (rust, "std::io::stdout()"),
        "warnings-use-output-levels" => (rust, concat!("let _ = \"WARN", "ING: example\";")),
        "preserve-io-error-causes" => (
            "src/scope/tree/repair.rs",
            "io::Error::new(e.kind(), e.to_string())",
        ),
        "catalogued-time-budgets-have-one-owner" => ("src/bench/lua.rs", "Duration::from_secs(2)"),
        "cargo-env-capture-budgets-have-one-owner" => {
            ("src/cargo_env.rs", "Budget { stdout: 512 }")
        }
        "catalogued-capture-budgets-have-one-owner" => (
            "src/output/child.rs",
            "const DEFAULT_CAPTURE_BYTES: usize = 10;",
        ),
        "litehtml-script-budgets-have-one-owner" => {
            ("src/litehtml/capture.js", "const MAX_IMAGE_BYTES = 100;")
        }
        _ => panic!("missing violating fixture for {name:?}"),
    }
}

#[test]
fn large_rust_module_completes_with_multiline_rules_and_gates() {
    use std::fmt::Write as _;

    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "large_rust_module");
    let path = "src/readers.rs";
    let mut source = String::from(
        r#"//! Readers for the fields of a binary record.
use std::io;
fn legacy_error(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("legacy header"))
}
"#,
    );
    for field in 0..2_999 {
        writeln!(
            source,
            r#"
/// Read field {field} of the record.
fn read_{field}(input: &[u8]) -> io::Result<u32> {{
    parse_field(input, {field}).map_err(|e| {{
        // The wire error needs the field name.
        io::Error::new(
            e.kind(), format!("café field {field}: {{e}}"),
        )
    }})
}}"#
        )
        .unwrap();
    }
    source.push_str(
        r#"fn read_tail(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("tail"))
}
#[cfg(test)]
fn test_error(e: io::Error) { io::Error::new(e.kind(), format!("test")); }
"#,
    );
    assert_eq!(source.lines().count(), 30_000);
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join(path), source).unwrap();
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();

    let mut errors = multiline(RESTRING);
    errors.name = "preserve-io-error-source".into();
    errors.only_if_file_matches = Some(r"^/// Read field 0\b".into());
    errors.only_if_file_matches_above = true;
    errors.skip_after = Some(r"^#\[cfg\(test\)\]".into());
    errors.except_above = Some(win(2, "wire error needs the field name"));
    errors.must_scan = vec![path.into()];

    let mut index = rs(multiline(r"\bparse_field\(\s*input,\s*\d+\s*\)"));
    index.name = "field-index-must-use-schema".into();
    index.require_above = Some(win(2, r"^/// Read field \d+"));
    index.region = Some("code".into());

    let mut annotate = multiline(r"\.map_err\(\s*\|\w+\|\s*\{");
    annotate.name = "use-error-context-helper".into();
    annotate.require_below = Some(win(2, "wire error needs the field name"));

    let rules = executable(vec![
        errors,
        index,
        annotate,
        AuthoredTextlintRule {
            name: "no-debug-output".into(),
            ..rule(r"\b(?:dbg|println)!\(")
        },
        AuthoredTextlintRule {
            name: "no-unsafe-in-readers".into(),
            ..rule(r"\bunsafe\s*\{")
        },
        AuthoredTextlintRule {
            name: "borrow-input".into(),
            ..multiline(r"\binput\s*\.\s*to_vec\(\)")
        },
    ]);
    let scan = scan(console, &tree, &rules).unwrap();
    assert!(scan.incomplete.is_none(), "{:?}", scan.incomplete);
    assert_eq!(scan.files, 1);
    assert_eq!(
        hits(&scan),
        vec![hit("preserve-io-error-source", path, 29_997)]
    );
}

#[test]
fn multiline_work_exhaustion_preserves_previous_findings() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::scope::test_git_tree(console, "textlint", "quadratic_multiline");
    let path = "input.txt";
    std::fs::write(root.join(path), "A".repeat(512 * 1024)).unwrap();
    let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();

    // The first alternative searches to the end on every attempt before
    // the second alternative matches one letter. The marker suppresses
    // those matches, so the finding limit cannot end the scan first.
    let mut quadratic = multiline(r".*[^A-Z]|[A-Z]");
    quadratic.name = "quadratic".into();
    quadratic.allow_marker = Some("AAAA".into());
    let rules = executable(vec![rule("^AAAA"), quadratic]);
    let scan = scan(console, &tree, &rules).unwrap();
    let message = scan.incomplete.as_ref().unwrap().to_string();
    assert!(
        message.contains("matching work budget exhausted"),
        "{message}"
    );
    assert_eq!(hits(&scan), vec![hit("r", path, 1)]);
}
