//! `build_packages` support builds: the pre-build a sweep runs for the
//! executables its tests reach through `BROKKR_TEST_BIN_DIR`, the support
//! artifacts read back out of its stream, and their fingerprint, which
//! `check` and `brokkr test` both hold a lane's plan to.

use std::path::Path;

use super::artifacts::ArtifactStream;
use super::cargo_call::run_check_build;
use super::diagnostics::{
    note_build_warnings, owned_build_diagnostics, render_build_diagnostics,
    stderr_without_manifest_lints,
};
use super::report::{cargo_line, failing_command};
use super::selection::support_selection_args;
use crate::build_purpose::requests::SupportRequest;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;

/// The `cargo build` argv for one `build_packages` pre-build.
///
/// The pre-build resolves as the sweep does, so the binaries the tests spawn
/// come from the same feature graph as the tests themselves. A package outside
/// a group, or of a sweep that resolves each package alone, resolves by itself.
pub(super) fn pre_build_args(
    sweep: &PlannedSweep,
    req: &SupportRequest,
    config_args: &[String],
) -> Vec<String> {
    // One JSON stream carries both the support executables and typed compiler
    // diagnostics. The message format does not enter cargo's fingerprint.
    let mut args: Vec<String> = vec!["build".into(), "--message-format=json".into()];
    args.extend(config_args.iter().cloned());
    // The profile must match BROKKR_TEST_BIN_DIR, and the support request
    // carries only features its package can resolve.
    args.extend(support_selection_args(sweep, req, sweep.cargo_profile()));
    args
}

/// One executable a `build_packages` pre-build produced: what a test reaches
/// through `BROKKR_TEST_BIN_DIR`, which no test build's artifact stream names
/// when the package sits outside the test selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupportArtifact {
    /// Full cargo package id from the artifact stream.
    pub(crate) package: String,
    pub(crate) target: String,
    pub(crate) executable: String,
}

fn collect_support_artifacts<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<SupportArtifact> {
    #[derive(serde::Deserialize)]
    struct Artifact {
        reason: String,
        package_id: String,
        #[serde(default)]
        target: Option<Target>,
        #[serde(default)]
        executable: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Target {
        name: String,
        #[serde(default)]
        kind: Vec<String>,
    }
    let mut out: Vec<SupportArtifact> = Vec::new();
    for line in lines {
        let Ok(a) = serde_json::from_str::<Artifact>(line) else {
            continue;
        };
        if a.reason != "compiler-artifact" {
            continue;
        }
        let (Some(target), Some(executable)) = (a.target, a.executable) else {
            continue;
        };
        // A dependency's build script is the build's machinery, not a
        // support executable anything at test time reads.
        if target.kind.iter().any(|k| k == "custom-build") {
            continue;
        }
        let art = SupportArtifact {
            package: a.package_id,
            target: target.name,
            executable,
        };
        if !out.contains(&art) {
            out.push(art);
        }
    }
    out
}

/// Hold a support build to the directory its tests will look in. The predicted
/// directory is only as good as brokkr's reading of the Cargo config, and an
/// earlier build's copy there would run in place of the one just built. A
/// sweep whose own env sets the variable chose the directory itself, so there
/// is no prediction to check.
pub(crate) fn verify_runtime_dir(
    sweep: &PlannedSweep,
    artifacts: Vec<SupportArtifact>,
    env: &[(&str, &str)],
) -> Result<Vec<SupportArtifact>, DevError> {
    if sweep.env.contains_key(brokkr_child_env::TEST_BIN_DIR_ENV) {
        return Ok(artifacts);
    }
    let expected = env.iter().find_map(|&(key, value)| {
        (key == brokkr_child_env::TEST_BIN_DIR_ENV).then_some(Path::new(value))
    });
    for artifact in &artifacts {
        let actual = Path::new(&artifact.executable).parent();
        if !expected.zip(actual).is_some_and(|(dir, parent)| {
            dir == parent
                || dir
                    .canonicalize()
                    .is_ok_and(|path| parent.canonicalize().ok() == Some(path))
        }) {
            return Err(DevError::Build(format!(
                "support executable {} is outside BROKKR_TEST_BIN_DIR ({})",
                artifact.executable,
                expected.map_or_else(
                    || "unset".to_owned(),
                    |dir| crate::output::path(dir).to_string(),
                )
            )));
        }
    }
    Ok(artifacts)
}

/// Require an authoritative build stream before using any support artifacts.
pub(crate) fn checked_support_artifacts(
    stdout: &str,
    package: &str,
) -> Result<Vec<SupportArtifact>, DevError> {
    let Ok((stream, finished)) =
        ArtifactStream::completed(stdout, |_| Ok::<(), std::convert::Infallible>(()));
    if finished == Some(Ok(true)) && !stream.malformed {
        return Ok(collect_support_artifacts(stdout.lines()));
    }
    Err(DevError::Build(format!(
        "incomplete support artifact stream for package '{package}': \
         expected valid artifact records and a successful build-finished record"
    )))
}

/// A shared uplift path can hold only one support executable at launch.
pub(super) fn verify_support_paths(artifacts: &[SupportArtifact]) -> Result<(), DevError> {
    let mut by_path = std::collections::HashMap::new();
    for artifact in artifacts {
        if let Some(first) = by_path.insert(&artifact.executable, artifact)
            && first != artifact
        {
            return Err(DevError::Build(format!(
                "support executables {} ({}) and {} ({}) share the path {}",
                first.target, first.package, artifact.target, artifact.package, artifact.executable
            )));
        }
    }
    Ok(())
}

/// The support executables' identities as fingerprint lines: package,
/// target, path and content hash, sorted. Hashed when called - after the
/// lane's own builds, which can re-uplift a support bin over the pre-build's,
/// so the file hashed is the one the lane's tests will read.
pub(crate) fn support_fingerprint(artifacts: &[SupportArtifact]) -> Result<Vec<String>, DevError> {
    support_fingerprint_with(artifacts, &mut |exe| {
        crate::test_runner::hash_file_at(crate::test_runner::HashSite::Support, Path::new(exe))
            .map_err(|e| DevError::io_at("cannot hash a support executable", Path::new(exe), e))
    })
}

/// [`support_fingerprint`] with each executable's digest from `digest`: the
/// lane's snapshot on the checked route, so the plan's support identities are
/// the observation the post-listing check accepted, not a later read.
pub(crate) fn support_fingerprint_with(
    artifacts: &[SupportArtifact],
    digest: &mut dyn FnMut(&str) -> Result<String, DevError>,
) -> Result<Vec<String>, DevError> {
    // Cargo reports link-search directories separately from executable paths.
    // Hashing their contents would include unrelated files and still miss
    // libraries resolved through inherited loader paths.
    verify_support_paths(artifacts)?;
    let mut out = Vec::with_capacity(artifacts.len());
    for a in artifacts {
        let hash = digest(&a.executable)?;
        out.push(format!(
            "support {} {} {} {hash}",
            a.package, a.target, a.executable
        ));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Build one binary package with the sweep's feature flags, returning the
/// executables it produced. Compiler messages and manifest lints use the same
/// structured diagnostic path as clippy and rustdoc.
#[allow(
    clippy::too_many_arguments,
    reason = "The build uses both the support request and its enclosing sweep."
)]
pub(super) fn run_sweep_pre_build(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    req: &SupportRequest,
    env: &[(String, String)],
    config_args: &[String],
    owners: &crate::diagnostic::OwnerIndex,
    commands: bool,
) -> Result<Vec<SupportArtifact>, DevError> {
    let package = req.package();
    let args = pre_build_args(sweep, req, config_args);

    // A pre-build is part of its sweep's shape: logged, shown as the status,
    // printed only under `--commands`.
    let shape = format!("build {package} (sweep: {})", sweep.label);
    console.status(&shape);
    console.detail(&shape);
    let command = output::CommandLine {
        program: "cargo".as_ref(),
        args: &args,
        cwd: project_root,
    };
    cargo_line(
        console,
        commands,
        &format!("{command} # sweep build {:?}", sweep.label),
    );

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let owner = sweep.owner("check", sweep.part_of(package));
    let captured = run_check_build(console, &arg_refs, project_root, &env_refs, &owner)?.captured;

    let stdout = String::from_utf8_lossy(&captured.stdout);
    let stderr = String::from_utf8_lossy(&captured.stderr);
    if captured.success() {
        note_build_warnings(
            console,
            "cargo build",
            &sweep.label,
            &stdout,
            &stderr,
            owners,
        );
        let artifacts = checked_support_artifacts(&stdout, package)?;
        return verify_runtime_dir(sweep, artifacts, &env_refs);
    }

    // Printed even under `--commands`: the streamed line is neither adjacent
    // to this failure nor attributable among several runs.
    let report = pre_build_failure_report(
        console,
        package,
        &sweep.label,
        &command,
        &stdout,
        &stderr,
        owners,
    );
    let messages = std::iter::once(report.headline).chain(report.body);
    Err(DevError::ReportedDiagnostic(
        console.report_errors(messages),
    ))
}

/// What a support pre-build cargo exited nonzero on reports, in print order.
#[derive(Debug)]
struct PreBuildFailure {
    /// The package and sweep lead the report and identify the failed build.
    headline: String,
    /// One `output::error` message each, possibly multi-line: the failing
    /// command, the typed diagnostics when one is visible, the rest of stderr
    /// with its manifest lints taken out, then the non-record stdout.
    body: Vec<String>,
}

fn pre_build_failure_report(
    console: &ConsoleSession,
    package: &str,
    sweep_label: &str,
    command: &output::CommandLine<'_>,
    stdout: &str,
    stderr: &str,
    owners: &crate::diagnostic::OwnerIndex,
) -> PreBuildFailure {
    let headline = format!("build failed for package '{package}' in sweep '{sweep_label}'");
    let command = failing_command(console, &format!("failing command: {command}"), "");
    let mut body: Vec<String> = Some(command)
        .filter(|line| !line.is_empty())
        .into_iter()
        .collect();
    let diagnostics = owned_build_diagnostics(console, stdout, stderr, owners);
    if let Some(rendered) = render_build_diagnostics("cargo build", &diagnostics, false) {
        body.push(rendered);
    }
    let remaining_stderr = stderr_without_manifest_lints(stderr);
    if !remaining_stderr.trim().is_empty() {
        body.push(remaining_stderr.trim().to_owned());
    }
    let tool_stdout = crate::cargo_json::non_record_lines(stdout);
    if !tool_stdout.trim().is_empty() {
        body.push(tool_stdout.trim_end().to_owned());
    }
    PreBuildFailure { headline, body }
}

#[cfg(test)]
mod pre_build_failure_tests {
    use super::pre_build_failure_report;
    use crate::output::CommandLine;
    use std::path::Path;

    const ERROR: &str = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[{"file_name":"core/src/a.rs","line_start":1,"column_start":1,"line_end":1,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-E0425"}}"#;
    const DEP_ERROR: &str = r#"{"reason":"compiler-message","package_id":"registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types in dep","spans":[{"file_name":"/registry/regex/src/d.rs","line_start":4,"column_start":1,"line_end":4,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-DEP-ERROR"}}"#;
    const DEP_WARNING: &str = r#"{"reason":"compiler-message","package_id":"registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1","message":{"level":"warning","code":{"code":"unused_variables"},"message":"unused variable `dep_w`","spans":[{"file_name":"/registry/regex/src/c.rs","line_start":3,"column_start":1,"line_end":3,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-DEP"}}"#;
    const BROKEN_RECORD: &str = r#"{"reason":"compiler-message","message":{"rendered":"cut"#;
    const FAILED_BUILD: &str = r#"{"reason":"build-finished","success":false}"#;
    const MANIFEST_LINT: &str = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
";

    fn owners() -> crate::diagnostic::OwnerIndex {
        crate::diagnostic::OwnerIndex::from_metadata_at(
            std::path::Path::new("/ws"),
            std::path::Path::new("/ws"),
            &[("id-core".to_owned(), "core".to_owned())].into(),
            &[(
                std::path::PathBuf::from("/ws/core/Cargo.toml"),
                "id-core".to_owned(),
            )]
            .into(),
        )
    }

    fn args() -> Vec<String> {
        vec![
            "build".into(),
            "--message-format=json".into(),
            "-p".into(),
            "tool".into(),
        ]
    }

    fn command(args: &[String]) -> CommandLine<'_> {
        CommandLine {
            program: "cargo".as_ref(),
            args,
            cwd: Path::new("/ws"),
        }
    }

    #[test]
    fn the_report_leads_with_its_identity_then_command_diagnostics_stderr_and_stdout() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!(
            "{ERROR}\n{ERROR}\n{DEP_ERROR}\n{DEP_WARNING}\n{BROKEN_RECORD}\n{{not a record\ntool print\n{FAILED_BUILD}\n"
        );
        let stderr = format!("{MANIFEST_LINT}error: could not compile `core`\n");
        let report = pre_build_failure_report(
            console,
            "tool",
            "default",
            &command(&args()),
            &stdout,
            &stderr,
            &owners(),
        );
        assert_eq!(
            report.headline,
            "build failed for package 'tool' in sweep 'default'"
        );
        let body = &report.body;
        assert_eq!(
            body[0],
            "failing command: (cd -- /ws && cargo build '--message-format=json' -p tool)"
        );
        let typed = &body[1];
        assert!(typed.starts_with("cargo build:"), "{typed}");
        // Duplicates collapse; a dependency's error stays and its warning
        // goes; the manifest lint is typed in once; a broken record with the
        // reason prefix is reported by line number.
        assert_eq!(typed.matches("cannot find value").count(), 1, "{typed}");
        assert!(typed.contains("mismatched types in dep"), "{typed}");
        assert!(!typed.contains("dep_w"), "{typed}");
        assert_eq!(typed.matches("core/Cargo.toml:25:1").count(), 1, "{typed}");
        assert!(typed.contains("stdout line 5"), "{typed}");
        assert!(!typed.contains("cut"), "{typed}");
        // The rest of stderr, the typed lint taken out of it.
        assert_eq!(body[2], "error: could not compile `core`");
        // Plain stdout last: the unprefixed broken line is tool output.
        assert_eq!(body[3], "{not a record\ntool print");
        assert_eq!(body.len(), 4, "{body:?}");
    }

    /// Text that follows the lint with no header between stays in the
    /// replayed stderr, progress and all; only the lint's own lines go.
    #[test]
    fn text_after_a_manifest_lint_stays_in_the_replayed_stderr() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{ERROR}\n{FAILED_BUILD}\n");
        let stderr = format!(
            "{MANIFEST_LINT}   Compiling core v0.1.0\nbuild script says hi\nerror: could not compile `core`\n"
        );
        let report = pre_build_failure_report(
            console,
            "tool",
            "default",
            &command(&args()),
            &stdout,
            &stderr,
            &owners(),
        );
        let body = &report.body;
        // The report trims each part, so the status line loses its indent.
        assert_eq!(
            body[2],
            "Compiling core v0.1.0\nbuild script says hi\nerror: could not compile `core`"
        );
        assert_eq!(body.len(), 3, "{body:?}");
    }

    #[test]
    fn blank_streams_report_only_the_identity_and_command() {
        let console = &crate::output::ConsoleSession::new();
        let report = pre_build_failure_report(
            console,
            "tool",
            "u",
            &command(&args()),
            &format!("{FAILED_BUILD}\n"),
            " \n",
            &owners(),
        );
        assert_eq!(
            report.headline,
            "build failed for package 'tool' in sweep 'u'"
        );
        assert_eq!(
            report.body,
            ["failing command: (cd -- /ws && cargo build '--message-format=json' -p tool)"]
        );
    }

    #[test]
    fn only_hidden_diagnostics_print_no_summary() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{DEP_WARNING}\n{FAILED_BUILD}\n");
        let report = pre_build_failure_report(
            console,
            "tool",
            "u",
            &command(&args()),
            &stdout,
            "\n",
            &owners(),
        );
        assert_eq!(
            report.body,
            ["failing command: (cd -- /ws && cargo build '--message-format=json' -p tool)"]
        );
    }
}

#[cfg(test)]
mod support_artifact_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn a_stale_tool_cannot_validate_another_output_directory() {
        let root = crate::test_scratch::SCRATCH.dir("support", "output_root");
        let plain = root.join("debug");
        let configured = root.join("x86_64-unknown-linux-gnu/debug");
        std::fs::create_dir_all(&configured).unwrap();
        let tool = configured.join("tool");
        std::fs::write(&tool, "new").unwrap();
        let artifact = SupportArtifact {
            package: "tools".into(),
            target: "tool".into(),
            executable: tool.to_str().unwrap().into(),
        };
        let key = brokkr_child_env::TEST_BIN_DIR_ENV;
        let sweep = PlannedSweep::from(crate::profile::SweepDecl::default());
        let own = PlannedSweep::from(crate::profile::SweepDecl {
            env: [(key.to_owned(), "elsewhere".to_owned())].into(),
            ..Default::default()
        });
        verify_runtime_dir(&own, vec![artifact.clone()], &[(key, "elsewhere")]).unwrap();
        for stale in [false, true] {
            if stale {
                std::fs::create_dir_all(&plain).unwrap();
                std::fs::write(plain.join("tool"), "old").unwrap();
            }
            let wrong = [(key, plain.to_str().unwrap())];
            assert!(verify_runtime_dir(&sweep, vec![artifact.clone()], &wrong).is_err());
            let right = [(key, configured.to_str().unwrap())];
            verify_runtime_dir(&sweep, vec![artifact.clone()], &right).unwrap();
            assert_eq!(
                std::fs::read_to_string(Path::new(right[0].1).join("tool")).unwrap(),
                "new"
            );
        }
    }

    /// A pre-build's stream yields its executables - a dependency's lib and
    /// build script are not support executables - and their fingerprint
    /// follows content.
    #[test]
    fn a_pre_build_reports_its_executables() {
        let dir = crate::test_scratch::SCRATCH.dir("output", "support_artifacts");
        let exe = dir.join("server");
        std::fs::write(&exe, b"v1").unwrap();
        let stdout = format!(
            "{}\n{}\n{}\n{}\n",
            r#"{"reason":"compiler-artifact","package_id":"dep","target":{"name":"dep","kind":["lib"]},"profile":{"test":false},"executable":null}"#,
            r#"{"reason":"compiler-artifact","package_id":"dep","target":{"name":"build-script-build","kind":["custom-build"]},"profile":{"test":false},"executable":"/t/build/x/build-script-build"}"#,
            format_args!(
                r#"{{"reason":"compiler-artifact","package_id":"path+file:///x/server#server@1.0.0","target":{{"name":"server","kind":["bin"]}},"profile":{{"test":false}},"executable":"{}"}}"#,
                exe.display()
            ),
            r#"{"reason":"build-finished","success":true}"#,
        );
        let arts = checked_support_artifacts(&stdout, "requested-pkg").unwrap();
        assert_eq!(arts.len(), 1, "{arts:?}");
        assert_eq!(arts[0].package, "path+file:///x/server#server@1.0.0");
        assert_eq!(arts[0].target, "server");
        let before = support_fingerprint(&arts).unwrap();
        std::fs::write(&exe, b"v2").unwrap();
        assert_ne!(before, support_fingerprint(&arts).unwrap());
    }

    #[test]
    fn a_support_build_requires_valid_artifacts_and_a_success_record() {
        let finished = r#"{"reason":"build-finished","success":true}"#;
        let valid = r#"{"reason":"compiler-artifact","package_id":"server","target":{"name":"server","kind":["bin"]},"profile":{"test":false},"executable":"/t/debug/server"}"#;
        let missing_executable = r#"{"reason":"compiler-artifact","package_id":"other","target":{"name":"other","kind":["bin"]},"profile":{"test":false}}"#;
        for stdout in [
            format!("{valid}\n{missing_executable}\n{finished}\n"),
            format!("{valid}\n{{\"reason\":\"compiler-artifact\"}}\n{finished}\n"),
            format!("{valid}\n"),
            format!("{valid}\n{finished}\n{{\"reason\":\"build-finished\"}}\n"),
            format!("{valid}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"),
            format!("{finished}\n{valid}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"),
            // A malformed artifact after an early lookalike still counts.
            format!("{valid}\n{finished}\n{missing_executable}\n{finished}\n"),
        ] {
            let error = checked_support_artifacts(&stdout, "requested-pkg").unwrap_err();
            assert!(error.to_string().contains("requested-pkg"), "{error}");
        }
        assert!(
            checked_support_artifacts(&format!("unstructured output\n{finished}\n"), "lib")
                .unwrap()
                .is_empty()
        );
        // A proc macro's lookalike terminator ahead of cargo's does not cut
        // the inventory short: the last terminator is cargo's.
        let later = r#"{"reason":"compiler-artifact","package_id":"client","target":{"name":"client","kind":["bin"]},"profile":{"test":false},"executable":"/t/debug/client"}"#;
        assert_eq!(
            checked_support_artifacts(
                &format!("{finished}\n{valid}\n{later}\n{finished}\n"),
                "server"
            )
            .unwrap()
            .len(),
            2
        );
    }

    #[test]
    fn distinct_support_identities_cannot_share_an_uplift_path() {
        let first = SupportArtifact {
            package: "path+file:///x/first#1.0.0".into(),
            target: "server".into(),
            executable: "/t/debug/server".into(),
        };
        assert!(verify_support_paths(&[first.clone(), first.clone()]).is_ok());
        let second = SupportArtifact {
            package: "path+file:///x/second#1.0.0".into(),
            ..first.clone()
        };
        let err = verify_support_paths(&[first, second]).unwrap_err();
        assert!(err.to_string().contains("share the path /t/debug/server"));
    }
}
