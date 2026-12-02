#[cfg(test)]
mod serial_shim_tests {
    use super::{ForwardedArgs, serial_shim_fallback};

    #[test]
    fn forwarded_target_and_config_force_first_failure_mode() {
        let console = &crate::output::ConsoleSession::new();
        // Discovery resolves the physical cwd, so the root must exist.
        let root = crate::test_scratch::scratch("serial_shim", "forwarded");
        for arg in [
            "--target",
            "--target=other",
            "--config",
            "--config=target.x.runner=tool",
        ] {
            let reason = serial_shim_fallback(
                console,
                &root,
                &ForwardedArgs::parse(&[arg.into()]),
                &[],
                &Default::default(),
                false,
            )
            .expect("forwarded override must disable shim");
            assert!(reason.contains("forwarded"));
        }
    }

    #[test]
    fn explicit_target_env_forces_first_failure_mode() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("serial_shim", "target_env");
        let reason = serial_shim_fallback(
            console,
            &root,
            &ForwardedArgs::parse(&[]),
            &[("CARGO_BUILD_TARGET".into(), "other".into())],
            &Default::default(),
            false,
        )
        .expect("target env must disable shim");
        assert!(reason.contains("CARGO_BUILD_TARGET"));
    }

    #[test]
    fn a_target_sweeps_own_triple_overrides_an_ambient_build_target() {
        let console = &crate::output::ConsoleSession::new();
        // The sweep's `--target` wins over CARGO_BUILD_TARGET, so the ambient
        // value is no reason to give up the shim.
        let reason = serial_shim_fallback(
            console,
            std::path::Path::new("/nonexistent"),
            &ForwardedArgs::parse(&[]),
            &[("CARGO_BUILD_TARGET".into(), "other".into())],
            &Default::default(),
            true,
        );
        assert!(!reason.is_some_and(|r| r.contains("CARGO_BUILD_TARGET")));
    }
}

/// The serial sweep's end as `run_one_test_sweep` reaches it: what cargo's
/// exit and the typed record decide, and the ordered error calls, with the
/// production diagnostic assembly behind the report.
#[cfg(test)]
mod serial_sweep_end_tests {
    use super::{SerialSweepEnd, serial_sweep_end};
    use crate::error::DevError;
    use crate::test_runner::{
        ExecutionOutcome, LaneVerdict, ObsEvent, StreamEnd, StreamSource, TestResult, lane_verdict,
    };

    const CMD: &str = "cargo test --workspace";
    const ERROR: &str = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[{"file_name":"core/src/a.rs","line_start":1,"column_start":1,"line_end":1,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-E0425"}}"#;
    const MEMBER_WARNING: &str = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"warning","code":{"code":"unused_variables"},"message":"unused variable `member_w`","spans":[{"file_name":"core/src/b.rs","line_start":2,"column_start":1,"line_end":2,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-MEMBER"}}"#;
    const DEP_WARNING: &str = r#"{"reason":"compiler-message","package_id":"registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1","message":{"level":"warning","code":{"code":"unused_variables"},"message":"unused variable `dep_w`","spans":[{"file_name":"/registry/regex/src/c.rs","line_start":3,"column_start":1,"line_end":3,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-DEP"}}"#;
    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;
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

    fn harness() -> StreamSource {
        StreamSource::Harness {
            executable: "core".into(),
        }
    }

    /// One harness that ran a single test to `result`, its stream at EOF.
    /// Cargo's own stream records a clean exit; `cargo_ended` also closes
    /// it, and without that the record is incomplete.
    fn outcome(result: TestResult, cargo_ended: bool) -> ExecutionOutcome {
        let mut outcome = ExecutionOutcome::default();
        let failed = u64::from(result != TestResult::Ok);
        for event in [
            ObsEvent::SuiteStarted { test_count: 1 },
            ObsEvent::Started { name: "t".into() },
            ObsEvent::Finished {
                name: "t".into(),
                result,
            },
            ObsEvent::SuiteFinished {
                passed: 1 - failed,
                failed,
                ignored: 0,
            },
            ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            },
        ] {
            outcome.observe_event(2, harness(), &event);
        }
        if cargo_ended {
            outcome.observe_event(
                1,
                StreamSource::Cargo,
                &ObsEvent::StreamEnded {
                    end: StreamEnd::Eof,
                },
            );
        }
        outcome.observe_event(
            1,
            StreamSource::Cargo,
            &ObsEvent::Exited {
                code: Some(0),
                signal: None,
            },
        );
        outcome
    }

    fn failed(end: SerialSweepEnd) -> (Vec<String>, Result<bool, DevError>) {
        match end {
            SerialSweepEnd::Failed { errors, result } => (errors, result),
            _ => panic!("expected an ordinary sweep failure"),
        }
    }

    #[test]
    fn a_failed_build_reports_owned_diagnostics_then_the_record() {
        let console = &crate::output::ConsoleSession::new();
        // Cargo never reached a test: an empty record, a failed terminator.
        let stdout = format!(
            "{ERROR}\n{ERROR}\n{MEMBER_WARNING}\n{DEP_WARNING}\ntool print\n{FAILED_BUILD}\n"
        );
        let stderr = format!("{MANIFEST_LINT}error: could not compile `core`\n");
        let empty = ExecutionOutcome::default();
        assert_eq!(lane_verdict(&empty), LaneVerdict::Incomplete);
        let (errors, result) = failed(serial_sweep_end(
            console,
            false,
            &empty,
            &stdout,
            &stderr,
            &owners(),
            CMD,
            "default",
            Ok(()),
        ));
        assert!(matches!(result, Ok(false)));
        assert_eq!(errors[0], CMD);
        let typed = &errors[1];
        // Duplicate records collapse; the member's warning stays and the
        // dependency's goes; the stderr-only manifest lint is typed in.
        assert_eq!(typed.matches("cannot find value").count(), 1, "{typed}");
        assert!(typed.contains("member_w"), "{typed}");
        assert!(!typed.contains("dep_w"), "{typed}");
        assert!(typed.contains("core/Cargo.toml:25:1"), "{typed}");
        // The rest of stderr, the listed lint taken out of it.
        assert!(errors[2].contains("could not compile"), "{errors:?}");
        assert!(!errors[2].contains("consider removing"), "{errors:?}");
        assert_eq!(errors[3], "tool print");
        assert_eq!(
            errors[4],
            "test record: no libtest suite or terminal test record was observed"
        );
        assert_eq!(errors.len(), 5, "{errors:?}");
    }

    #[test]
    fn a_serial_link_failure_keeps_each_targets_linker_output_and_its_hint() {
        let console = &crate::output::ConsoleSession::new();
        let link = |target: &str, note: &str| {
            format!(
                r#"{{"reason":"compiler-message","package_id":"path+file:///x/core#core@0.1.0","target":{{"name":"{target}","kind":["test"]}},"message":{{"level":"error","code":null,"message":"linking with `cc` failed: exit status: 1","spans":[],"children":[{{"level":"note","message":"{note}","spans":[]}}],"rendered":"rendered"}}}}"#
            )
        };
        let native = link(
            "core",
            "/usr/bin/ld: main.o: undefined reference to `sqlite3_open'",
        );
        let stale = link(
            "suite",
            "wild: error: Undefined symbol suite::x, referenced by /t/suite-1.a.rcgu.o",
        );
        let stdout = format!("{native}\n{stale}\n{FAILED_BUILD}\n");
        let empty = ExecutionOutcome::default();
        let (errors, _) = failed(serial_sweep_end(
            console,
            false,
            &empty,
            &stdout,
            "error: could not compile `core`\n",
            &owners(),
            CMD,
            "default",
            Ok(()),
        ));
        let typed = &errors[1];
        assert!(typed.contains("sqlite3_open"), "{typed}");
        assert!(typed.contains("suite::x"), "{typed}");
        assert_eq!(
            typed.matches("brokkr clean --cargo core").count(),
            1,
            "{typed}"
        );
    }

    #[test]
    fn a_failed_exit_fails_a_typed_pass() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::Ok, true);
        assert_eq!(lane_verdict(&record), LaneVerdict::Pass);
        let stdout =
            format!("{FINISHED}\nrunning 1 test\ntest t ... ok\ntest result: ok. 1 passed\n");
        let (errors, result) = failed(serial_sweep_end(
            console,
            false,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ));
        assert!(matches!(result, Ok(false)));
        assert_eq!(errors[0], CMD);
        assert!(errors.len() >= 2, "{errors:?}");
        assert!(
            !errors.iter().any(|e| e.starts_with("test record:")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_clean_exit_with_an_incomplete_record_fails_after_its_structural_reasons() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::Ok, false);
        assert_eq!(lane_verdict(&record), LaneVerdict::Incomplete);
        let stdout = format!("{FINISHED}\ntest result: ok. 1 passed\n");
        let (errors, result) = failed(serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ));
        assert!(matches!(result, Ok(false)));
        assert_eq!(
            errors.last().map(String::as_str),
            Some("test record: a test observation stream never recorded how it ended")
        );
    }

    #[test]
    fn a_blown_budget_ends_the_run_after_the_report() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::TimedOut, true);
        assert_eq!(lane_verdict(&record), LaneVerdict::BudgetBlown);
        let stdout =
            format!("{FINISHED}\ntest t ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n");
        let SerialSweepEnd::BudgetBlown(errors) = serial_sweep_end(
            console,
            false,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ) else {
            panic!("expected a deadline report");
        };
        let message = "a test execution exceeded its deadline in sweep 'u'";
        assert_eq!(errors[0], CMD);
        assert_eq!(errors.last().map(String::as_str), Some(message));
    }

    #[test]
    fn a_green_sweep_keeps_its_owned_warnings() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::Ok, true);
        let stdout =
            format!("{MEMBER_WARNING}\n{DEP_WARNING}\n{FINISHED}\ntest result: ok. 1 passed\n");
        let SerialSweepEnd::Green(diagnostics) = serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            MANIFEST_LINT,
            &owners(),
            CMD,
            "u",
            Ok(()),
        ) else {
            panic!("a passing sweep must be green");
        };
        // The member's compiler warning and manifest lint; the dependency's
        // warning is dropped with the owner filter.
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(
            !diagnostics.iter().any(|d| d.message.contains("dep_w")),
            "{diagnostics:?}"
        );
    }

    /// A site-less warning a dependency emits first and a member emits
    /// second with the same text: the key holds no owner, so the dependency
    /// copy must go before the dedupe or the member's never prints.
    #[test]
    fn a_dependency_copy_seen_first_does_not_hide_a_members_warning() {
        let console = &crate::output::ConsoleSession::new();
        let siteless = |package: &str| {
            format!(
                r#"{{"reason":"compiler-message","package_id":"{package}","message":{{"level":"warning","code":null,"message":"shared site-less warning","spans":[],"children":[],"rendered":"r"}}}}"#
            )
        };
        let dep = siteless("registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1");
        let member = siteless("id-core");
        let record = outcome(TestResult::Ok, true);
        let stdout = format!("{dep}\n{member}\n{FINISHED}\ntest result: ok. 1 passed\n");
        let SerialSweepEnd::Green(diagnostics) = serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ) else {
            panic!("a passing sweep must be green");
        };
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].package_id.as_deref(), Some("id-core"));
        let rendered = super::render_build_diagnostics("cargo test", &diagnostics, true)
            .expect("the member's warning prints");
        assert!(rendered.contains("shared site-less warning"), "{rendered}");
    }

    #[test]
    fn a_failed_gate_ends_the_run_after_the_report() {
        let console = &crate::output::ConsoleSession::new();
        // A typed pass and a clean exit, but the build could not be verified:
        // the command and what cargo printed lead, then the gate's error ends
        // the run.
        let record = outcome(TestResult::Ok, true);
        let stdout = format!("{ERROR}\ntool print\n{FINISHED}\ntest result: ok. 1 passed\n");
        let gate = Err(DevError::Build("unverified".into()));
        let (errors, result) = failed(serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            gate,
        ));
        assert!(matches!(result, Err(DevError::Build(ref m)) if m == "unverified"));
        assert_eq!(errors[0], CMD);
        assert!(
            errors.iter().any(|e| e.contains("cannot find value")),
            "{errors:?}"
        );
        assert!(errors.iter().any(|e| e == "tool print"), "{errors:?}");
        // The tail replays raw; the renderer's summary never appears.
        assert_eq!(
            errors.last().map(String::as_str),
            Some("test result: ok. 1 passed")
        );
        assert!(
            !errors.iter().any(|e| e.contains("cargo test: 1 passed")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_blown_budget_outranks_a_failed_gate() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::TimedOut, true);
        let gate = Err(DevError::Build("unverified".into()));
        assert!(matches!(
            serial_sweep_end(console, false, &record, "", "", &owners(), CMD, "u", gate),
            SerialSweepEnd::BudgetBlown(_)
        ));
    }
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
mod serial_stdout_tests {
    use super::{SerialStdout, serial_failure_report};

    const ARTIFACT: &str = r#"{"reason":"compiler-artifact","target":{"name":"FAILED_crate"}}"#;
    const BROKEN: &str = r#"{"reason":"compiler-message","message":{"rendered":"secret FAILED"#;
    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;
    const FAILED_BUILD: &str = r#"{"reason":"build-finished","success":false}"#;

    fn report(console: &crate::output::ConsoleSession, stdout: &str, stderr: &str) -> String {
        report_gated(console, stdout, stderr, true)
    }

    fn report_gated(
        console: &crate::output::ConsoleSession,
        stdout: &str,
        stderr: &str,
        gate_accepted: bool,
    ) -> String {
        let streams = SerialStdout::split(stdout);
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            std::path::Path::new("/ws"),
            std::path::Path::new("/ws"),
            &Default::default(),
            &Default::default(),
        );
        let diagnostics = super::owned_build_diagnostics(console, streams.build, stderr, &owners);
        serial_failure_report(&streams, &diagnostics, stderr, gate_accepted).join("\n")
    }

    #[test]
    fn a_refused_build_replays_its_output_without_a_test_headline() {
        let console = &crate::output::ConsoleSession::new();
        // A confirmed terminator and a summary-shaped tail, but the gate
        // refused the build: nothing proves a harness ran, so the tail and
        // stderr replay raw and the build tool's stdout is kept.
        let stdout = format!("tool print\n{FINISHED}\ntest result: ok. 1 passed\n");
        let stderr = "error: test failed, to rerun pass `--lib`\n";
        let text = report_gated(console, &stdout, stderr, false);
        assert!(text.contains("tool print"), "{text}");
        assert!(text.contains("error: test failed"), "{text}");
        assert!(text.contains("test result: ok. 1 passed"), "{text}");
        assert!(!text.contains("exited non-zero"), "{text}");
        assert!(!text.contains("cargo test:"), "{text}");
    }

    #[test]
    fn cargo_records_never_reach_the_test_renderer() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{ARTIFACT}\n{BROKEN}\ntool print\n{FINISHED}\nrunning 1 test\n");
        let streams = SerialStdout::split(&stdout);
        assert!(streams.build.ends_with(&format!("{FINISHED}\n")));
        assert_eq!(streams.tests, "running 1 test\n");
        assert!(streams.build_confirmed());
        let rendered = report(console, &stdout, "");
        assert!(!rendered.contains("secret"), "{rendered}");
        assert!(!rendered.contains("compiler-artifact"), "{rendered}");
        // The undecodable record is a build error, so the tool's line is
        // evidence and prints once.
        assert_eq!(rendered.matches("tool print").count(), 1, "{rendered}");
    }

    #[test]
    fn a_tests_own_cargo_shaped_line_stays_test_output() {
        let own = r#"{"reason":"fixture check FAILED"}"#;
        let stdout = format!("{FINISHED}\n{own}\n");
        let streams = SerialStdout::split(&stdout);
        assert_eq!(streams.tests, format!("{own}\n"));
    }

    #[test]
    fn no_terminator_keeps_everything_build_side() {
        let stdout = format!("{ARTIFACT}\n{BROKEN}\n");
        let streams = SerialStdout::split(&stdout);
        assert_eq!(streams.build, stdout);
        assert_eq!(streams.tests, "");
        assert_eq!(streams.status, None);
        assert!(!streams.build_confirmed());
    }

    #[test]
    fn an_undecodable_success_is_flagged() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = "{\"reason\":\"build-finished\",\"success\":\"true\"}\nrunning 1 test\n";
        let streams = SerialStdout::split(stdout);
        assert_eq!(streams.status, Some(Err(())));
        assert!(!streams.build_confirmed());
        assert_eq!(streams.tests, "running 1 test\n");
        assert!(report(console, stdout, "").contains("malformed build-finished"));
        let tail = format!("{stdout}fixture FAILED\n");
        assert!(report(console, &tail, "").contains("fixture FAILED"));
    }

    #[test]
    fn a_build_error_without_a_summary_keeps_the_tools_stdout() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{BROKEN}\nproc macro says why\n{FAILED_BUILD}\n");
        let rendered = report(console, &stdout, "error: could not compile `x`\n");
        assert!(rendered.contains("proc macro says why"), "{rendered}");
        assert!(rendered.contains("could not compile"), "{rendered}");
        assert!(!rendered.contains("secret"), "{rendered}");
    }

    #[test]
    fn a_stderr_only_build_failure_keeps_the_tools_stdout() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("wrapper note\n{FAILED_BUILD}\n");
        let rendered = report(
            console,
            &stdout,
            "error: failed to run custom build command\n",
        );
        assert_eq!(rendered.matches("wrapper note").count(), 1, "{rendered}");
        assert!(
            rendered.contains("failed to run custom build command"),
            "{rendered}"
        );
    }

    #[test]
    fn a_failed_build_never_headlines_zero_failures() {
        let console = &crate::output::ConsoleSession::new();
        let rendered = report(console, &format!("wrapper note\n{FAILED_BUILD}\n"), "");
        assert!(!rendered.contains("0 failures"), "{rendered}");
        assert!(rendered.contains("wrapper note"), "{rendered}");
    }

    #[test]
    fn a_confirmed_build_keeps_tool_text_out_of_a_test_failure() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("tool FAILED print\n{FINISHED}\nrunning 1 test\ntest t ... FAILED\n");
        let rendered = report(console, &stdout, "");
        assert!(!rendered.contains("tool FAILED print"), "{rendered}");
    }

    #[test]
    fn a_stderr_error_block_after_a_confirmed_build_keeps_the_test_part() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{FINISHED}\nrunning 1 test\ntest src/lib.rs - a (line 1) ... ok\n");
        let stderr = "error[E0425]: cannot find value `x` in this scope\n --> src/lib.rs:3:13\n\nerror: doctest failed, to rerun pass `--doc`\n";
        let rendered = report(console, &stdout, stderr);
        assert!(rendered.contains("no test summary"), "{rendered}");
        assert!(
            rendered.contains("test src/lib.rs - a (line 1) ... ok"),
            "{rendered}"
        );
        assert!(rendered.contains("error[E0425]"), "{rendered}");
    }
}

#[cfg(test)]
mod serial_record_tests {
    #![allow(clippy::expect_used)]

    use crate::test_runner::{
        Ceilings, LaneVerdict, Launch, LibtestArgs, LibtestInvocation, Observe, RunContext,
        StopSignal, lane_verdict, parse_test_output, run_libtest,
    };

    #[test]
    fn green_summary_before_cancelled_drain_is_incomplete() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("serial_record", "cancelled_drain");
        std::fs::write(
            root.join("harness.sh"),
            r#"printf '%s\n' \
  '{"type":"suite","event":"started","test_count":1}' \
  '{"type":"test","event":"started","name":"example"}' \
  '{"type":"test","event":"ok","name":"example"}' \
  '{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}'
sleep 10 </dev/null 2>/dev/null &
exit 0
"#,
        )
        .expect("write harness fixture");
        let launch = Launch::Direct { program: "/bin/sh" };
        let run = run_libtest(
            console,
            launch,
            LibtestInvocation {
                args: LibtestArgs::from_argv(launch, &["harness.sh"]).expect("fixture argv"),
                cwd: &root,
                state_root: &root,
                env: crate::test_runner::LibtestEnv::Direct(&[]),
                context: RunContext::new(StopSignal::new(|| false), |_| {}),
                abort: None,
            },
            Ceilings::shared_harness(),
            &Observe::default(),
            |_| {},
            |_| {},
            |_| {},
        )
        .expect("run harness fixture");
        assert!(run.captured.success());
        assert!(run.hung.is_none());
        let stdout = String::from_utf8_lossy(&run.captured.stdout);
        let parsed = parse_test_output(&stdout.lines().collect::<Vec<_>>());
        assert!(parsed.is_complete());
        assert_eq!(parsed.passed, 1);
        assert_eq!(run.outcome.summary_counts(), (1, 0));
        assert_eq!(lane_verdict(&run.outcome), LaneVerdict::Incomplete);
        assert!(
            run.outcome
                .incomplete_reason()
                .contains("before it reached EOF")
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn decide_active_sweeps_legacy_default_when_nothing_configured() {
        let sweeps = decide_active_sweeps(&[], None, None, &[], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        // The legacy-fallback label tracks the cargo flag so callers
        // that need to recognize this branch don't have to compare
        // feature-arg vectors. Don't change without updating
        // `brokkr test` (it relied on this distinction pre-fix).
        assert_eq!(sweeps[0].label, "all-features");
        assert_eq!(sweeps[0].features.configured_key(), vec!["--all-features"]);
        assert!(sweeps[0].build_packages.is_empty());
        assert!(sweeps[0].filters.libtest_args().is_empty());
    }

    #[test]
    fn decide_active_sweeps_cli_features_create_ad_hoc() {
        // --features commands → single ad-hoc sweep, taking no `[[check]]`
        // entry. (It still inherits profile run shaping when a `[test]`
        // section exists - see the ad_hoc_inherits_* tests below.)
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: vec!["pbfhogg-cli".into()],
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, None, None, &["commands".to_owned()], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert_eq!(sweeps[0].label, "default");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--features", "commands"]
        );
        // The invocation named them: never projected onto a `-p` selection.
        assert!(sweeps[0].features.invocation_explicit);
        // No build_packages on ad-hoc - the user is spot-checking.
        assert!(sweeps[0].build_packages.is_empty());
    }

    #[test]
    fn decide_active_sweeps_no_default_features_alone_is_ad_hoc() {
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let sweeps = decide_active_sweeps(&entries, None, None, &[], true).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert_eq!(sweeps[0].label, "default");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--no-default-features"]
        );
    }

    #[test]
    fn decide_active_sweeps_check_entries_no_profile() {
        let entries = vec![
            CheckEntry {
                name: "all".into(),
                features: vec!["a".into(), "b".into()],
                no_default_features: false,
                build_packages: vec!["pbfhogg-cli".into()],
                ..Default::default()
            },
            CheckEntry {
                name: "consumer".into(),
                features: vec!["commands".into()],
                no_default_features: true,
                build_packages: vec!["pbfhogg-cli".into()],
                ..Default::default()
            },
        ];
        let sweeps = decide_active_sweeps(&entries, None, None, &[], false).unwrap();
        assert_eq!(sweeps.len(), 2);
        assert_eq!(sweeps[0].label, "all");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--features", "a,b"]
        );
        assert_eq!(sweeps[0].build_packages, vec!["pbfhogg-cli"]);
        assert!(sweeps[0].filters.libtest_args().is_empty());
        assert_eq!(sweeps[1].label, "consumer");
    }

    #[test]
    fn decide_active_sweeps_default_profile_when_no_explicit() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
skip = ["tier2::"]
include_ignored = false
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: vec!["pbfhogg-cli".into()],
            ..Default::default()
        }];
        let sweeps = decide_active_sweeps(&entries, Some(&test_cfg), None, &[], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert_eq!(sweeps[0].label, "all");
        assert_eq!(sweeps[0].filters.libtest_args(), vec!["--skip", "tier2::"]);
    }

    #[test]
    fn decide_active_sweeps_explicit_profile_overrides_default() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]

[profiles.full]
sweeps = ["all"]
include_ignored = true
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), Some("full"), &[], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert!(
            sweeps[0]
                .filters
                .libtest_args()
                .contains(&"--include-ignored".into())
        );
    }

    /// The regression this whole split exists for: `check -p <pkg>
    /// --features x` used to issue a bare `cargo test` with no `--skip` at
    /// all, because the ad-hoc branch dropped the profile's run shaping
    /// along with its sweep selection. It then failed on tests the default
    /// profile had always excluded (nautilus: 8 `serial_tests::` + 2
    /// `logging::macros::`, deterministic), reporting a red that reads as a
    /// code failure.
    #[test]
    fn ad_hoc_inherits_default_profile_run_shaping() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
skip = ["serial_tests::", "logging::macros::"]
test_threads = 0
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: vec!["ignored".into()],
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), None, &["defi".to_owned()], false)
                .unwrap();
        assert_eq!(sweeps.len(), 1);
        // Sweep selection IS overridden: the ad-hoc feature set, and no
        // `[[check]]` entry (hence no build_packages).
        assert_eq!(sweeps[0].label, "default");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--features", "defi"]
        );
        assert!(sweeps[0].build_packages.is_empty());
        // Run shaping is NOT: the profile's filters and thread policy ride along.
        assert_eq!(
            sweeps[0].filters.libtest_args(),
            vec!["--skip", "serial_tests::", "--skip", "logging::macros::"]
        );
        assert_eq!(
            sweeps[0].lane_exec,
            crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::CargoDefault
            }
        );
    }

    /// The quiet half of the same defect: entry-level `env` is a
    /// build-affecting invariant (the `HIGH_PRECISION` class), and an ad-hoc
    /// run dropping it went green having compiled a different width than the
    /// gate. `brokkr clippy`'s ad-hoc path already unioned it; `check` now
    /// takes the same union from the same function, so the two commands can't
    /// resolve different widths from one config.
    #[test]
    fn ad_hoc_inherits_unioned_check_entry_env() {
        let entries = vec![
            CheckEntry {
                name: "default".into(),
                env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            CheckEntry {
                name: "cli".into(),
                env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ];
        let sweeps =
            decide_active_sweeps(&entries, None, None, &["defi".to_owned()], false).unwrap();
        assert_eq!(
            sweeps[0].env.get("HIGH_PRECISION").map(String::as_str),
            Some("1")
        );
    }

    /// Disagreement is a hard error naming the key, never a coin flip - the
    /// property that makes the union safe to take implicitly.
    #[test]
    fn ad_hoc_env_conflict_across_entries_errors() {
        let entries = vec![
            CheckEntry {
                name: "high".into(),
                env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            CheckEntry {
                name: "std".into(),
                env: [("HIGH_PRECISION".to_owned(), "0".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ];
        let err = decide_active_sweeps(&entries, None, None, &["defi".to_owned()], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("HIGH_PRECISION"), "got: {err}");
        // The remedy must name flags `check` actually has - not clippy's
        // `--env` / `--sweep`.
        assert!(err.contains("run a profile"), "got: {err}");
    }

    /// Entry env overlays profile env on a key collision, matching
    /// `build_resolved_sweep`'s precedence for non-ad-hoc sweeps.
    #[test]
    fn ad_hoc_entry_env_overlays_profile_env() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
env = { HIGH_PRECISION = "0", ONLY_PROFILE = "p" }
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                .into_iter()
                .collect(),
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), None, &["defi".to_owned()], false)
                .unwrap();
        assert_eq!(
            sweeps[0].env.get("HIGH_PRECISION").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            sweeps[0].env.get("ONLY_PROFILE").map(String::as_str),
            Some("p")
        );
    }

    /// `test_exclude_packages` stays out of the union: a selection
    /// workaround, not an invariant, so inheriting it would narrow what a
    /// scoped run tests while the rest of the run claims to be wider.
    #[test]
    fn ad_hoc_does_not_inherit_test_exclude_packages() {
        let entries = vec![CheckEntry {
            name: "default".into(),
            test_exclude_packages: vec!["nautilus-pyo3".into()],
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, None, None, &["defi".to_owned()], false).unwrap();
        assert!(sweeps[0].test_exclude_packages.is_empty());
    }

    /// A `lanes` profile shapes nothing of its own, so an ad-hoc run under
    /// one inherits no filters rather than silently borrowing one lane's.
    #[test]
    fn ad_hoc_under_lanes_profile_inherits_nothing() {
        let toml_text = r#"
default_profile = "gate"

[profiles.gate]
lanes = ["tier1"]

[profiles.tier1]
sweeps = ["all"]
skip = ["serial_tests::"]
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), None, &["defi".to_owned()], false)
                .unwrap();
        assert_eq!(sweeps.len(), 1);
        assert!(sweeps[0].filters.libtest_args().is_empty());
    }

    /// `--profile` still selects which shaping an ad-hoc run inherits.
    #[test]
    fn ad_hoc_honours_explicit_profile_for_shaping() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
skip = ["tier1_only::"]

[profiles.edit]
sweeps = ["all"]
skip = ["edit_only::"]
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            ..Default::default()
        }];
        let sweeps = decide_active_sweeps(
            &entries,
            Some(&test_cfg),
            Some("edit"),
            &["defi".to_owned()],
            false,
        )
        .unwrap();
        assert_eq!(
            sweeps[0].filters.libtest_args(),
            vec!["--skip", "edit_only::"]
        );
    }

    /// No `[test]` section at all: nothing to inherit, and the ad-hoc sweep
    /// stays exactly as it was.
    #[test]
    fn ad_hoc_without_test_config_is_unshaped() {
        let sweeps = decide_active_sweeps(&[], None, None, &["defi".to_owned()], false).unwrap();
        assert!(sweeps[0].filters.libtest_args().is_empty());
        assert_eq!(sweeps[0].lane_exec, crate::profile::LaneExec::default());
    }

    #[test]
    fn decide_active_sweeps_profile_without_test_section_errors() {
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let err = decide_active_sweeps(&entries, None, Some("tier1"), &[], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--profile tier1"), "got: {err}");
    }

    #[test]
    fn sweep_tag_formats() {
        assert_eq!(sweep_tag(&[], 1), None);
        assert_eq!(
            sweep_tag(&["consumer".into()], 2),
            Some("[consumer]".into())
        );
        // Hit in both of two active sweeps -> `[both]` is honest.
        assert_eq!(
            sweep_tag(&["all-features".into(), "consumer".into()], 2),
            Some("[both]".into())
        );
    }

    #[test]
    fn sweep_tag_avoids_both_when_more_than_two_sweeps_active() {
        // B5: `[both]` with three active sweeps would hide which two
        // actually triggered the hit. Fall through to the explicit
        // joined form so the reader sees the real pair.
        assert_eq!(
            sweep_tag(&["a".into(), "b".into()], 3),
            Some("[a+b]".into())
        );
    }

    fn run(label: &str, selected: Option<&[&str]>) -> SweepResult {
        SweepResult {
            label: label.into(),
            shape: String::new(),
            command: String::new(),
            stdout: String::new(),
            stderr: String::new(),
            success: true,
            selected: selected.map(|s| s.iter().map(|p| (*p).to_owned()).collect()),
            diagnostics: Vec::new(),
            suppressed_manifest_blocks: Vec::new(),
            listed_manifest_errors: Vec::new(),
        }
    }

    /// `r` with its manifest lints attributed, as the clippy phase does.
    fn attributed(mut r: SweepResult, info: &crate::build::ProjectInfo) -> SweepResult {
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            &info.workspace_root,
            &info.workspace_root,
            &info.workspace_members,
            &info.member_manifests,
        );
        r.suppressed_manifest_blocks =
            cargo_json::manifest_lints_by_block(&cargo_json::stderr_blocks(&r.stderr))
                .into_iter()
                .filter_map(|(block, diagnostic)| diagnostic.is_warning().then_some(block))
                .collect();
        for (block, diagnostic) in attribute_manifest_lints(&r, info, &owners) {
            if diagnostic.is_error() {
                r.listed_manifest_errors.push((block, diagnostic.clone()));
            }
            r.diagnostics.push(diagnostic);
        }
        r
    }

    /// A clippy run that failed in a build script, as cargo reports it: stdout
    /// is JSON records only, stderr carries a manifest lint, its tally, a
    /// build-script error, cargo's status line and a build script's own
    /// warnings. The report lists the manifest lint as a diagnostic, keeps the
    /// error block minus the build script's directives, drops every JSON
    /// record, and counts only the warnings it really withheld.
    #[test]
    fn failed_build_script_run_reports_manifest_lints_and_the_error() {
        let console = &crate::output::ConsoleSession::new();
        let info = two_member_info();
        let mut r = run("default", None);
        r.success = false;
        r.stdout = [
            r#"{"reason":"compiler-artifact","package_id":"registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1","filenames":["a"]}"#,
            r#"{"reason":"build-script-executed","package_id":"registry+https://github.com/rust-lang/crates.io-index#libm@0.2.15"}"#,
            r#"{"reason":"build-finished","success":false}"#,
        ]
        .join("\n");
        r.stderr = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
warning: `core` (manifest) generated 1 warning
   Compiling fontconfig-sys v6.0.1
error: failed to run custom build command for `fontconfig-sys v6.0.1`

Caused by:
  process didn't exit successfully: `build_script_build` (exit status: 101)
  --- stdout
  cargo:rerun-if-env-changed=PKG_CONFIG
  cargo:rerun-if-env-changed=PKG_CONFIG_PATH
  cargo:warning=probing fontconfig

  --- stderr
  The system library `fontconfig` required by crate `fontconfig-sys` was not found.
warning: build failed, waiting for other jobs to finish...
warning: desktop: Exported component 'A' doesn't inherit Window
warning: desktop: Exported component 'B' doesn't inherit Window
"
        .to_owned();
        let r = attributed(r, &info);

        let root = crate::test_scratch::scratch("check-output", "failed_build_script_run");
        let out = format_clippy_multi(
            console,
            "cargo clippy",
            &[r],
            Some(&info),
            &root,
            1,
            &|_| true,
        );

        assert!(out.starts_with("cargo clippy: 1 error\n"), "{out}");
        assert!(
            out.contains(
                "error[cargo::unused_dependencies] core/Cargo.toml:25:1 unused dependency `anyhow`"
            ),
            "{out}"
        );
        assert!(
            out.contains("error: failed to run custom build command"),
            "{out}"
        );
        assert!(out.contains("`fontconfig` required by crate"), "{out}");
        assert!(!out.contains("\"reason\""), "{out}");
        // The listed lint is not repeated from the stream: its excerpt's
        // column-zero line number (`25 | ...`) is part of the diagnostic, not
        // foreign text that would force the block to print.
        assert!(!out.contains("consider removing"), "{out}");
        // A build script's directives go; its messages stay.
        assert!(!out.contains("rerun-if-env-changed"), "{out}");
        assert!(out.contains("cargo:warning=probing fontconfig"), "{out}");
        assert!(
            out.contains("(2 build-script directives not shown)"),
            "{out}"
        );
        // Withheld: the two build-script warnings. Not the listed manifest
        // lint, not the tally, not cargo's `build failed` status.
        assert!(out.contains("2 warnings not shown"), "{out}");
        assert!(!out.contains("Exported component"), "{out}");
    }

    /// Text that follows a listed manifest lint with no header between is not
    /// the lint's: a build script's indented line prints, and cargo's own
    /// `Compiling` line alone would not.
    #[test]
    fn text_after_a_listed_manifest_lint_is_not_dropped_with_it() {
        let console = &crate::output::ConsoleSession::new();
        let info = two_member_info();
        let mut r = run("default", None);
        r.success = false;
        r.stderr = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
   Compiling core v0.1.0
  probe: libfoo not found
error: could not compile `core`
"
        .to_owned();
        let r = attributed(r, &info);
        let root =
            crate::test_scratch::scratch("check-output", "text_after_a_listed_manifest_lint");
        let out = format_clippy_multi(
            console,
            "cargo clippy",
            &[r],
            Some(&info),
            &root,
            1,
            &|_| true,
        );
        assert!(out.contains("probe: libfoo not found"), "{out}");
        assert!(!out.contains("consider removing"), "{out}");

        let mut progress = run("default", None);
        progress.success = false;
        progress.stderr = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
   Compiling core v0.1.0
"
        .to_owned();
        let progress = attributed(progress, &info);
        assert!(!has_unlisted_stderr_error(&progress, &|_| true));
    }

    /// Under `--keep-going` one run can carry a rustc error the list shows and
    /// a build-script panic it cannot: the panic prints too, and the listed
    /// error is not repeated. A run whose only stderr error is cargo's
    /// `could not compile` summary prints nothing beyond the list.
    #[test]
    fn a_build_script_panic_beside_a_listed_error_is_shown() {
        let console = &crate::output::ConsoleSession::new();
        let error = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[{"file_name":"core/src/a.rs","line_start":1,"column_start":1,"line_end":1,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-E0425"}}"#;
        let root = crate::test_scratch::scratch("check-output", "a_build_script_panic_beside");

        let mut r = run("default", None);
        r.success = false;
        r.stdout = error.to_owned();
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        r.stderr = "\
error: failed to run custom build command for `x-sys v1.0.0`

Caused by:
  boom
error: could not compile `core` (lib) due to 1 previous error
"
        .to_owned();
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(
            out.contains("error[E0425] core/src/a.rs:1:1 cannot find value `x`"),
            "{out}"
        );
        assert!(
            out.contains("failed to run custom build command for `x-sys"),
            "{out}"
        );
        assert!(!out.contains("RENDERED-E0425"), "{out}");

        let mut r = run("default", None);
        r.success = false;
        r.stdout = error.to_owned();
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        r.stderr = "error: could not compile `core` (lib) due to 1 previous error\n".to_owned();
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(!out.contains("could not compile"), "{out}");
    }

    #[test]
    fn a_deep_macro_diagnostic_survives_the_cargo_json_limit() {
        let console = &crate::output::ConsoleSession::new();
        let backtrace = format!("{}null{}", r#"{"expansion": "#.repeat(160), "}".repeat(160));
        let deep = format!(
            r#"{{"reason":"compiler-message","message":{{"level":"error","message":"recursion limit reached while expanding json_internal","spans":[{backtrace}]}}}}"#
        );
        let next = r#"{"reason":"compiler-message","message":{"level":"error","message":"another compiler error"}}"#;
        let mut r = run("default", None);
        r.success = false;
        r.stdout = format!("{deep}\n{next}\n");
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        r.stderr = "error: failed to run custom build command for `x-sys v1.0.0`\n".to_owned();

        let root = crate::test_scratch::scratch("check-output", "deep_macro_diagnostic");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(out.contains("malformed cargo JSON on stdout line 1: recursion limit exceeded"));
        assert!(!out.contains(&deep));
        assert!(out.contains("error another compiler error"));
        assert!(out.contains("failed to run custom build command for `x-sys"));
    }

    #[test]
    fn cargo_status_lines_are_not_warnings() {
        for status in [
            "warning: `a` (lib) generated 3 warnings",
            "warning: `a` (lib) generated 1 warning",
            "warning: `a` (lib) generated 3 warnings (1 duplicate)",
            "warning: `a` (lib test) generated 2 warnings (run `cargo clippy --fix --lib -p a --tests` to apply 2 suggestions)",
            "warning: `a` (manifest) generated 2 warnings",
            "warning: build failed, waiting for other jobs to finish...",
        ] {
            assert!(is_cargo_status(status), "{status}");
        }
        for warning in [
            "warning: unused dependency `a`",
            "warning: desktop: the build (x) generated output",
        ] {
            assert!(!is_cargo_status(warning), "{warning}");
        }

        fn is_cargo_status(line: &str) -> bool {
            crate::rustc_text::classify_line(line) == crate::rustc_text::BlockKind::CargoStatus
        }
    }

    /// An error an allow filtered from the list is still why cargo failed: the
    /// report renders its typed fields rather than cargo's rendered duplicate.
    #[test]
    fn a_filtered_error_still_explains_the_failure() {
        let console = &crate::output::ConsoleSession::new();
        let mut r = run("default", None);
        r.success = false;
        r.stdout = [
            r#"{"reason":"compiler-message","package_id":"p","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[],"children":[],"rendered":"error[E0425]: cannot find value `x` in this scope\n --> src/a.rs:1:1\n"}}"#,
            r#"{"reason":"compiler-artifact","package_id":"q","filenames":["a"]}"#,
        ]
        .join("\n");
        r.diagnostics = cargo_json::parse_cargo_diagnostics(console, &r.stdout);
        let root = crate::test_scratch::scratch("check-output", "a_filtered_error");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| false);
        assert!(out.contains("error[E0425] cannot find value `x`"), "{out}");
        assert!(!out.contains("compiler-artifact"), "{out}");
    }

    /// Text a warning header swallowed only because no header followed it is
    /// printed, not withheld with the warning.
    #[test]
    fn a_warning_block_with_foreign_text_is_printed() {
        let console = &crate::output::ConsoleSession::new();
        let mut r = run("default", None);
        r.success = false;
        r.stderr = "\
warning: relaying tool output
TOOL CRASHED: out of disk
error: could not compile `a`
warning: plain one-liner
"
        .to_owned();
        let root =
            crate::test_scratch::scratch("check-output", "a_warning_block_with_foreign_text");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| true);
        assert!(out.contains("TOOL CRASHED: out of disk"), "{out}");
        assert!(out.contains("error: could not compile"), "{out}");
        assert!(!out.contains("plain one-liner"), "{out}");
        assert!(out.contains("1 warning not shown"), "{out}");
    }

    /// A denied cargo lint an allow filtered is cargo's reason for failing: its
    /// error block prints. And a tally that swallowed foreign text prints
    /// whole, like any other warning block.
    #[test]
    fn a_filtered_manifest_error_and_a_swallowing_tally_both_print() {
        let console = &crate::output::ConsoleSession::new();
        let mut r = run("default", None);
        r.success = false;
        r.stderr = "\
error: unused dependency `anyhow`
  --> a/Cargo.toml:25:1
   = note: `cargo::unused_dependencies` is set to `deny` in `[lints]`
warning: `a` (manifest) generated 1 warning
TOOL CRASHED: out of disk
warning: `b` (manifest) generated 1 warning
"
        .to_owned();
        let r = attributed(r, &two_member_info());
        let root = crate::test_scratch::scratch("check-output", "a_filtered_manifest_error");
        let out = format_clippy_multi(console, "cargo clippy", &[r], None, &root, 1, &|_| false);
        assert!(out.contains("error: unused dependency `anyhow`"), "{out}");
        assert!(out.contains("TOOL CRASHED: out of disk"), "{out}");
        // The self-contained tally is dropped, and never counted.
        assert!(!out.contains("`b` (manifest)"), "{out}");
        assert!(!out.contains("not shown"), "{out}");
    }

    /// A manifest lint is attributed by the `Cargo.toml` it names, resolved
    /// against the workspace root: a member's follows the run's selection,
    /// the root manifest's is every run's, and any other manifest - outside
    /// the tree or inside it but not a member - is a dependency's, whose
    /// warning does not fail the gate.
    #[test]
    fn manifest_lints_are_attributed_by_manifest() {
        let info = two_member_info();
        let lint = |file: &str| {
            format!(
                "warning: unused dependency `x`\n  --> {file}:1:1\n   = note: `cargo::unused_dependencies` is set to `warn` by default\n"
            )
        };
        let stderr = [
            "core/Cargo.toml",
            "./daemon/../core/Cargo.toml",
            "Cargo.toml",
            "../sibling/Cargo.toml",
            "vendor/x/Cargo.toml",
        ]
        .map(lint)
        .concat();
        let owners = |selected: Option<&[&str]>| -> Vec<(String, crate::diagnostic::Owner)> {
            let mut r = run("r", selected);
            r.stderr.clone_from(&stderr);
            let owner_index = crate::diagnostic::OwnerIndex::from_metadata_at(
                &info.workspace_root,
                &info.workspace_root,
                &info.workspace_members,
                &info.member_manifests,
            );
            attribute_manifest_lints(&r, &info, &owner_index)
                .into_iter()
                .map(|(_, e)| {
                    (
                        e.site
                            .as_ref()
                            .map_or_else(String::new, |site| site.file.display().to_string()),
                        e.owner,
                    )
                })
                .collect()
        };
        assert_eq!(
            owners(None),
            [
                (
                    "core/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::Member("id-core".into())
                ),
                (
                    "./daemon/../core/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::Member("id-core".into())
                ),
                (
                    "Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::WorkspaceRoot
                ),
                (
                    "../sibling/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::NonMember(crate::diagnostic::NonMemberOwner::Path(
                        "/sibling/Cargo.toml".into(),
                    )),
                ),
                (
                    "vendor/x/Cargo.toml".to_owned(),
                    crate::diagnostic::Owner::NonMember(crate::diagnostic::NonMemberOwner::Path(
                        "/ws/vendor/x/Cargo.toml".into(),
                    )),
                ),
            ]
        );
        // `-p daemon`: core's manifest is not this run's; the root's still is.
        let narrowed: Vec<String> = owners(Some(&["daemon"]))
            .into_iter()
            .map(|(f, _)| f)
            .collect();
        assert_eq!(
            narrowed,
            ["Cargo.toml", "../sibling/Cargo.toml", "vendor/x/Cargo.toml"]
        );

        let dependency = |file: &str| {
            let r = attributed(
                SweepResult {
                    stderr: lint(file),
                    ..run("r", None)
                },
                &info,
            );
            r.diagnostics[0].is_dependency_warning()
        };
        assert!(!dependency("core/Cargo.toml"));
        assert!(!dependency("Cargo.toml"));
        assert!(dependency("../sibling/Cargo.toml"));
        assert!(dependency("vendor/x/Cargo.toml"));
        let external = attributed(
            SweepResult {
                stderr: lint("../sibling/Cargo.toml"),
                ..run("r", None)
            },
            &info,
        );
        assert!(external.diagnostics[0].package_id.is_none());
    }

    /// Two members, both default: `core` and `daemon`.
    fn two_member_info() -> crate::build::ProjectInfo {
        crate::build::ProjectInfo {
            target_dir: std::path::PathBuf::from("target"),
            bare_selection_is_whole_workspace: true,
            workspace_members: [
                ("id-core".to_owned(), "core".to_owned()),
                ("id-daemon".to_owned(), "daemon".to_owned()),
            ]
            .into(),
            default_members: ["id-core".to_owned(), "id-daemon".to_owned()].into(),
            workspace_root: std::path::PathBuf::from("/ws"),
            member_manifests: [
                (
                    std::path::PathBuf::from("/ws/core/Cargo.toml"),
                    "id-core".to_owned(),
                ),
                (
                    std::path::PathBuf::from("/ws/daemon/Cargo.toml"),
                    "id-daemon".to_owned(),
                ),
            ]
            .into(),
        }
    }

    /// Shape of the reporting run: a workspace sweep plus a sweep of one
    /// package. A daemon diagnostic both report is the code's, not a shape's.
    #[test]
    fn no_tag_when_every_covering_sweep_reported_it() {
        let info = two_member_info();
        let results = [run("default", None), run("daemon-shape", Some(&["daemon"]))];
        let both = ["default".to_owned(), "daemon-shape".to_owned()];
        assert_eq!(
            coverage_tag(&both, Some("id-daemon"), &results, Some(&info), 2),
            None
        );
        // A core diagnostic from the workspace sweep alone: the daemon sweep
        // never selected core, so nothing covering it stayed silent.
        let default_only = ["default".to_owned()];
        assert_eq!(
            coverage_tag(&default_only, Some("id-core"), &results, Some(&info), 2),
            None
        );
    }

    /// The case the tag exists for: a shape-specific diagnostic, here one the
    /// package's own sweep found and the workspace sweep did not.
    #[test]
    fn tag_when_a_covering_sweep_did_not_report_it() {
        let info = two_member_info();
        let results = [run("default", None), run("daemon-shape", Some(&["daemon"]))];
        let shape_only = ["daemon-shape".to_owned()];
        assert_eq!(
            coverage_tag(&shape_only, Some("id-daemon"), &results, Some(&info), 2),
            Some("[daemon-shape]".into())
        );
    }

    /// Without a package id, every run counts as covering.
    #[test]
    fn unknown_package_falls_back_to_every_run() {
        let info = two_member_info();
        let results = [run("default", None), run("daemon-shape", Some(&["daemon"]))];
        let default_only = ["default".to_owned()];
        assert_eq!(
            coverage_tag(&default_only, None, &results, Some(&info), 2),
            Some("[default]".into())
        );
    }

    #[test]
    fn merge_clippy_dedups_and_combines_sweeps() {
        let console = &crate::output::ConsoleSession::new();
        let json_a = [
            json_compiler_message("warning", Some("unused_variables"), "x", "src/foo.rs", 1, 1),
            json_compiler_message(
                "warning",
                Some("needless_pass_by_value"),
                "y",
                "src/bar.rs",
                2,
                1,
            ),
        ]
        .join("\n");
        let json_b = [
            json_compiler_message("warning", Some("unused_variables"), "x", "src/foo.rs", 1, 1),
            json_compiler_message("warning", Some("too_many_lines"), "z", "src/baz.rs", 3, 1),
        ]
        .join("\n");
        let parses = vec![
            (
                "all-features".to_owned(),
                parse_clippy_from_json(console, &json_a, false, &[]),
            ),
            (
                "consumer".to_owned(),
                parse_clippy_from_json(console, &json_b, false, &[]),
            ),
        ];
        let merged = merge_clippy(&parses);
        // 3 unique diagnostics: foo (both), bar (a), baz (b).
        assert_eq!(merged.len(), 3);
        let foo = merged
            .iter()
            .find(|m| m.diag.path().unwrap().to_string_lossy().contains("foo.rs"))
            .unwrap();
        assert_eq!(foo.sweeps, vec!["all-features", "consumer"]);
        let bar = merged
            .iter()
            .find(|m| m.diag.path().unwrap().to_string_lossy().contains("bar.rs"))
            .unwrap();
        assert_eq!(bar.sweeps, vec!["all-features"]);
        let baz = merged
            .iter()
            .find(|m| m.diag.path().unwrap().to_string_lossy().contains("baz.rs"))
            .unwrap();
        assert_eq!(baz.sweeps, vec!["consumer"]);
    }

    fn json_compiler_message(
        level: &str,
        code: Option<&str>,
        message: &str,
        file: &str,
        line: u64,
        col: u64,
    ) -> String {
        let code_field = match code {
            Some(c) => format!(r#""code":{{"code":"{c}"}},"#),
            None => "\"code\":null,".to_string(),
        };
        format!(
            r#"{{"reason":"compiler-message","message":{{{code_field}"level":"{level}","message":"{message}","spans":[{{"file_name":"{file}","line_start":{line},"column_start":{col},"line_end":{line},"column_end":{col},"is_primary":true}}],"children":[],"rendered":"rendered"}}}}"#
        )
    }

    #[test]
    fn json_to_clippy_uses_code_for_every_occurrence() {
        let console = &crate::output::ConsoleSession::new();
        // Regression: in cargo's pretty-printed text, only the first
        // occurrence of each lint per crate carries a `= note: #[warn(rule)]`
        // line, so the old text scraper left subsequent warnings as bare
        // `warning`. With JSON ingestion every diagnostic carries
        // `message.code.code`, so they all keep the rule in the header.
        let mut input = json_compiler_message(
            "warning",
            Some("clippy::collapsible_if"),
            "this `if` statement can be collapsed",
            "src/compose.rs",
            219,
            9,
        );
        input.push('\n');
        input.push_str(&json_compiler_message(
            "warning",
            Some("clippy::collapsible_if"),
            "this `if` statement can be collapsed",
            "src/compose.rs",
            228,
            9,
        ));

        let parsed = parse_clippy_from_json(console, &input, false, &[]);
        assert!(!parsed.parse_failed);
        assert_eq!(parsed.diagnostics.len(), 2);
        for d in &parsed.diagnostics {
            assert!(
                d.format_as(crate::rustc_text::Level::Error)
                    .starts_with("error[clippy::collapsible_if] src/compose.rs:")
            );
        }
    }

    #[test]
    fn json_to_clippy_uses_primary_label_for_detail() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types","spans":[{"file_name":"src/foo.rs","line_start":20,"column_start":5,"line_end":20,"column_end":10,"is_primary":true,"label":"expected `i32`, found `&str`"}],"children":[],"rendered":"rendered"}}"#;
        let parsed = parse_clippy_from_json(console, input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        let d = &parsed.diagnostics[0];
        assert_eq!(
            d.format_as(crate::rustc_text::Level::Error)
                .split(' ')
                .next(),
            Some("error[E0308]")
        );
        assert_eq!(
            d.format_as(crate::rustc_text::Level::Error),
            "error[E0308] src/foo.rs:20:5 mismatched types - expected `i32`, found `&str`"
        );
    }

    #[test]
    fn json_to_clippy_falls_back_to_child_note_for_detail() {
        let console = &crate::output::ConsoleSession::new();
        let input = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types","spans":[{"file_name":"src/lib.rs","line_start":42,"column_start":12,"line_end":42,"column_end":15,"is_primary":true,"label":"arguments to this function are incorrect"}],"children":[{"level":"note","message":"expected reference `&Vec<u8>`\n   found reference `&Vec<i32>`","spans":[]}],"rendered":"rendered"}}"#;
        let parsed = parse_clippy_from_json(console, input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        let d = &parsed.diagnostics[0];
        assert!(
            d.format_one()
                .contains("- expected reference `&Vec<u8>`, found reference `&Vec<i32>`"),
            "got: {}",
            d.format_one()
        );
    }

    #[test]
    fn json_to_clippy_no_code_falls_back_to_bare_level() {
        let console = &crate::output::ConsoleSession::new();
        // Some diagnostics lack a code (e.g. cargo-emitted notes). The
        // header degrades gracefully to a bare `error`.
        let input =
            json_compiler_message("warning", None, "something happened", "src/foo.rs", 10, 5);
        let parsed = parse_clippy_from_json(console, &input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0]
                .format_as(crate::rustc_text::Level::Error)
                .split(' ')
                .next(),
            Some("error")
        );
    }

    /// Only a warning from outside the workspace is exempt. The same warning
    /// from a member, one with no package id, and a dependency's error all
    /// count - and with no member list nothing is a dependency.
    #[test]
    fn only_a_dependency_warning_is_not_an_error() {
        let console = &crate::output::ConsoleSession::new();
        let event = |level: &str, package: Option<&str>| {
            let mut json =
                json_compiler_message(level, Some("unused_imports"), "unused", "src/a.rs", 1, 1);
            if let Some(id) = package {
                json = json.replacen(
                    "{\"reason\"",
                    &format!("{{\"package_id\":\"{id}\",\"reason\""),
                    1,
                );
            }
            cargo_json::parse_cargo_diagnostics(console, &json).remove(0)
        };
        let members: HashMap<String, String> =
            [("member#a@1.0.0".to_owned(), "a".to_owned())].into();
        let dep = "path+file:///elsewhere#b@1.0.0";

        // The warning with no package id sits at `src/a.rs`, which only the
        // member's manifest directory makes the workspace's own.
        let manifests: HashMap<std::path::PathBuf, String> = [(
            std::path::PathBuf::from("/ws/Cargo.toml"),
            "member#a@1.0.0".to_owned(),
        )]
        .into();
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            Path::new("/ws"),
            Path::new("/ws"),
            &members,
            &manifests,
        );
        let is_dependency_warning = |mut diagnostic: crate::diagnostic::Diagnostic| {
            diagnostic.classify_owner(&owners);
            diagnostic.is_dependency_warning()
        };
        assert!(is_dependency_warning(event("warning", Some(dep))));
        assert!(!is_dependency_warning(event(
            "warning",
            Some("member#a@1.0.0")
        )));
        assert!(!is_dependency_warning(event("warning", None)));
        assert!(!is_dependency_warning(event("error", Some(dep))));
    }

    #[test]
    fn a_capped_lint_is_reported_as_an_error() {
        let console = &crate::output::ConsoleSession::new();
        // Under `--cap-lints=warn` a deny lint arrives at `warning` level; it is
        // an error all the same, in the flag and the header.
        let input = json_compiler_message(
            "warning",
            Some("clippy::manual_string_new"),
            "empty String is being created manually",
            "src/a.rs",
            3,
            5,
        );
        let parsed = parse_clippy_from_json(console, &input, false, &[]);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].level,
            crate::rustc_text::Level::Warning
        );
        assert_eq!(
            parsed.diagnostics[0]
                .format_as(crate::rustc_text::Level::Error)
                .split(' ')
                .next(),
            Some("error[clippy::manual_string_new]")
        );
    }

    #[test]
    fn allow_exact_drops_matching_diagnostic_at_ingestion() {
        let console = &crate::output::ConsoleSession::new();
        // The sited allow acts after clippy has spoken: even an error-level
        // diagnostic (the `#[expect]`-sibling shape that defeats `-A`) is
        // filtered when lint and file both match. A bare lint name in config
        // matches the `clippy::`-qualified code cargo emits.
        let input = json_compiler_message(
            "error",
            Some("clippy::unused_async_trait_impl"),
            "unused `async` for async trait impl function",
            "crates/system/src/kernel.rs",
            747,
            5,
        );
        let sited =
            [SitedAllow::parse("unused_async_trait_impl@crates/system/src/kernel.rs").unwrap()];
        let parsed = parse_clippy_from_json(console, &input, false, &sited);
        assert!(parsed.diagnostics.is_empty());
        assert!(!parsed.parse_failed);
    }

    #[test]
    fn allow_exact_is_file_scoped_not_workspace_wide() {
        let console = &crate::output::ConsoleSession::new();
        // Same lint in a different file must survive - the whole point of the
        // sited form over `allow`.
        let mut input = json_compiler_message(
            "warning",
            Some("clippy::unused_async"),
            "unused `async`",
            "src/a.rs",
            1,
            1,
        );
        input.push('\n');
        input.push_str(&json_compiler_message(
            "warning",
            Some("clippy::unused_async"),
            "unused `async`",
            "src/b.rs",
            2,
            2,
        ));
        let sited = [SitedAllow::parse("clippy::unused_async@src/a.rs").unwrap()];
        let parsed = parse_clippy_from_json(console, &input, false, &sited);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].location().as_deref(),
            Some("src/b.rs:2:2")
        );
    }

    #[test]
    fn allow_exact_does_not_touch_other_lints_in_the_file() {
        let console = &crate::output::ConsoleSession::new();
        let input = json_compiler_message(
            "warning",
            Some("clippy::needless_return"),
            "unneeded return statement",
            "src/a.rs",
            3,
            5,
        );
        let sited = [SitedAllow::parse("clippy::unused_async@src/a.rs").unwrap()];
        let parsed = parse_clippy_from_json(console, &input, false, &sited);
        assert_eq!(parsed.diagnostics.len(), 1);
    }

    #[test]
    fn json_to_clippy_sets_parse_failed_when_sweep_failed_with_no_events() {
        let console = &crate::output::ConsoleSession::new();
        // cargo crashed before producing any compiler-message events.
        let parsed = parse_clippy_from_json(console, "", true, &[]);
        assert!(parsed.parse_failed);
        assert!(parsed.diagnostics.is_empty());
    }

    #[test]
    fn json_to_clippy_no_parse_failed_when_sweep_succeeded() {
        let console = &crate::output::ConsoleSession::new();
        // Empty stdout but successful exit (clean compile). Not a parse
        // failure - just nothing to report.
        let parsed = parse_clippy_from_json(console, "", false, &[]);
        assert!(!parsed.parse_failed);
        assert!(parsed.diagnostics.is_empty());
    }

    fn diag(header: &str, location: &str) -> crate::diagnostic::Diagnostic {
        let level = if header.starts_with("error") {
            crate::rustc_text::Level::Error
        } else {
            crate::rustc_text::Level::Warning
        };
        let code = header.find('[').and_then(|start| {
            header[start + 1..]
                .find(']')
                .map(|end| header[start + 1..start + 1 + end].to_owned())
        });
        let mut diagnostic = crate::diagnostic::Diagnostic::new(level, code, "msg".into());
        let mut parts = location.rsplitn(3, ':');
        let column = parts.next().and_then(|part| part.parse().ok());
        let line = parts.next().and_then(|part| part.parse().ok());
        let file = parts.next().unwrap_or(location);
        diagnostic.site = Some(crate::diagnostic::Site {
            file: file.into(),
            line,
            column,
        });
        diagnostic
    }

    #[test]
    fn clippy_sort_key_orders_errors_before_warnings() {
        let warn = diag("warning[clippy::aaaa]", "src/a.rs:1:1");
        let err = diag("error[E0308]", "src/z.rs:99:99");
        assert!(clippy_sort_key(&err) < clippy_sort_key(&warn));
    }

    #[test]
    fn clippy_sort_key_groups_same_lint_together() {
        // Three warnings - two with the same lint code on different files,
        // one with a different code in between alphabetically. After sort,
        // the same-lint pair should be adjacent.
        let mut diags = vec![
            diag("warning[clippy::collapsible_if]", "src/b.rs:1:1"),
            diag("warning[clippy::needless_return]", "src/a.rs:1:1"),
            diag("warning[clippy::collapsible_if]", "src/a.rs:1:1"),
        ];
        diags.sort_by_cached_key(clippy_sort_key);
        assert_eq!(diags[0].code.as_deref(), Some("clippy::collapsible_if"));
        assert_eq!(diags[1].code.as_deref(), Some("clippy::collapsible_if"));
        assert_eq!(diags[2].code.as_deref(), Some("clippy::needless_return"));
        // Within the same lint, file order kicks in: a.rs before b.rs.
        assert_eq!(diags[0].location().as_deref(), Some("src/a.rs:1:1"));
        assert_eq!(diags[1].location().as_deref(), Some("src/b.rs:1:1"));
    }

    #[test]
    fn clippy_sort_key_orders_lines_numerically() {
        // Same lint, same file: line 9 before line 100 (lexical sort
        // would put 100 first - check we're parsing the integer).
        let mut diags = vec![
            diag("warning[clippy::xxx]", "src/a.rs:100:1"),
            diag("warning[clippy::xxx]", "src/a.rs:9:1"),
        ];
        diags.sort_by_cached_key(clippy_sort_key);
        assert_eq!(diags[0].location().as_deref(), Some("src/a.rs:9:1"));
        assert_eq!(diags[1].location().as_deref(), Some("src/a.rs:100:1"));
    }

    #[test]
    fn clippy_sort_key_pushes_bare_level_to_end() {
        // A bare `warning` (no code) should sort after every coded
        // warning, since there's no useful key to group it with.
        let mut diags = vec![
            diag("warning", "src/a.rs:1:1"),
            diag("warning[clippy::zzz]", "src/b.rs:1:1"),
            diag("warning[clippy::aaa]", "src/c.rs:1:1"),
        ];
        diags.sort_by_cached_key(clippy_sort_key);
        assert_eq!(diags[0].code.as_deref(), Some("clippy::aaa"));
        assert_eq!(diags[1].code.as_deref(), Some("clippy::zzz"));
        assert_eq!(diags[2].code, None);
    }

    fn s(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn format_override_is_refused_before_runner_rendering() {
        let launch = test_runner::Launch::Direct { program: "test" };
        // Protocol flags are generated by the runner, never accepted from a
        // caller, even when the caller asks for JSON itself.
        for argv in [
            vec!["--format", "json"],
            vec!["--format", "json", "--format", "pretty"],
            vec!["--format", "json", "--format=pretty"],
            vec!["--format=pretty"],
        ] {
            assert!(test_runner::LibtestArgs::from_argv(launch, &argv).is_err());
        }
        let invocation =
            test_runner::LibtestArgs::from_argv(launch, &["--nocapture", "--test-threads=1"])
                .unwrap();
        let argv = invocation.render(launch);
        assert_eq!(
            &argv[argv.len() - 4..],
            ["-Z", "unstable-options", "--format", "json"]
        );
    }

    #[test]
    fn forwarded_args_split_no_separator_all_cargo_level() {
        // `brokkr check -- --test read_paths` (clap consumed the leading
        // `--`, leaving us with the two tokens). Cargo gets `--test
        // read_paths`; nothing crosses to libtest.
        let extra = s(&["--test", "read_paths"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert_eq!(cargo, &["--test", "read_paths"]);
        assert!(libtest.is_empty());
    }

    #[test]
    fn forwarded_args_split_double_dash_routes_to_libtest() {
        // `brokkr check -- -- --ignored`: clap consumed the first `--`,
        // we see `["--", "--ignored"]`. The literal `--` we observe is
        // the *cargo/libtest* boundary - everything after it is libtest.
        let extra = s(&["--", "--ignored"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert!(cargo.is_empty());
        assert_eq!(libtest, &["--ignored"]);
    }

    #[test]
    fn forwarded_args_split_mixed_form_routes_each_side() {
        // `brokkr check -- --test cli -- --ignored --nocapture`: cargo
        // gets the test filter, libtest gets the runtime flags.
        let extra = s(&["--test", "cli", "--", "--ignored", "--nocapture"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert_eq!(cargo, &["--test", "cli"]);
        assert_eq!(libtest, &["--ignored", "--nocapture"]);
    }

    #[test]
    fn forwarded_args_split_empty_input() {
        let extra: Vec<String> = Vec::new();
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert!(cargo.is_empty());
        assert!(libtest.is_empty());
    }

    #[test]
    fn forwarded_target_selector_detects_explicit_targets() {
        // A profile's `--test <name>` scope, or any user-supplied target
        // flag, means doctests are already off and `--tests` must not be
        // appended on top.
        assert!(ForwardedArgs::parse(&s(&["test", "--test", "cli_sort"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--tests"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--lib"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--bins"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--bin=foo"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--doc"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--all-targets"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--example", "e"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--bench", "b"])).has_target_selector());
    }

    #[test]
    fn forwarded_target_selector_ignores_non_target_flags() {
        // The default sweep shape: feature scoping + package, no target
        // selector - so `--tests` is what suppresses doctests here.
        assert!(
            !ForwardedArgs::parse(&s(&[
                "test",
                "-p",
                "pkg",
                "--features",
                "a,b",
                "--message-format=json",
            ]))
            .has_target_selector()
        );
        assert!(
            !ForwardedArgs::parse(&s(&["test", "--workspace", "--exclude", "slow",]))
                .has_target_selector()
        );
    }

    #[test]
    fn build_test_env_emits_absolute_paths() {
        // B8: CARGO_TARGET_TMPDIR used to be the literal string
        // "target/tmp", which only resolves correctly when the cargo
        // subprocess inherits cwd=project_root. Make sure the helper
        // emits an absolute path joined onto the cargo-resolved
        // target_dir.
        let target = Path::new("/home/u/proj/target");
        let env = build_test_env(Some(&Project::Nidhogg), target, "debug");
        let tmp = env
            .iter()
            .find(|(k, _)| k == "CARGO_TARGET_TMPDIR")
            .map(|(_, v)| v.as_str())
            .expect("CARGO_TARGET_TMPDIR set for nidhogg");
        assert_eq!(tmp, "/home/u/proj/target/tmp");
        let bin = env
            .iter()
            .find(|(k, _)| k == "BROKKR_TEST_BIN_DIR")
            .map(|(_, v)| v.as_str())
            .expect("BROKKR_TEST_BIN_DIR set");
        assert_eq!(bin, "/home/u/proj/target/debug");
    }

    #[test]
    fn build_test_env_no_tmpdir_for_non_nidhogg() {
        let env = build_test_env(Some(&Project::Pbfhogg), Path::new("/x/target"), "release");
        assert!(env.iter().all(|(k, _)| k != "CARGO_TARGET_TMPDIR"));
        assert_eq!(
            env.iter()
                .find(|(k, _)| k == "BROKKR_TEST_BIN_DIR")
                .map(|(_, v)| v.as_str()),
            Some("/x/target/release"),
        );
    }

    fn rustflags_sweep() -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            rustflags: vec!["--cfg".into(), "madsim".into()],
            ..crate::profile::SweepDecl::default()
        })
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn rustflags_value(env: &[(String, String)]) -> Option<&str> {
        get(env, "RUSTFLAGS").or_else(|| get(env, "CARGO_ENCODED_RUSTFLAGS"))
    }

    #[test]
    fn sweep_runtime_env_isolates_target_dir_for_rustflags() {
        let sweep = rustflags_sweep();
        let key = crate::config::check::rustflags_target_key(&sweep.rustflags).unwrap();
        let env = sweep_runtime_env(
            &sweep,
            Some(&Project::Pbfhogg),
            Path::new("/meta/target"),
            "debug",
            &[],
        )
        .unwrap();
        // S3-20: the isolated dir sits under cargo's resolved target dir, not
        // under an assumed `<project_root>/target`.
        let dir = format!("/meta/target/.brokkr-targets/.rustflags-{key}");
        assert_eq!(get(&env, "CARGO_TARGET_DIR"), Some(dir.as_str()));
        // BROKKR_TEST_BIN_DIR tracks the isolated dir, not the plain one.
        assert_eq!(
            get(&env, "BROKKR_TEST_BIN_DIR"),
            Some(format!("{dir}/debug").as_str())
        );
        // RUSTFLAGS carries the sweep's flags (composed with any inherited).
        let rf = rustflags_value(&env).expect("rustflags env set");
        assert!(rf.contains("--cfg") && rf.contains("madsim"), "got: {rf}");
    }

    #[test]
    fn sweep_runtime_env_isolated_dir_follows_offroot_target() {
        // S3-20 regression: a workspace `.cargo/config.toml` can put the target
        // dir on another drive. The isolated dir must land there, not on the
        // project root's drive (where `brokkr clean` never reclaims it).
        let sweep = rustflags_sweep();
        let key = crate::config::check::rustflags_target_key(&sweep.rustflags).unwrap();
        let env = sweep_runtime_env(
            &sweep,
            Some(&Project::Pbfhogg),
            Path::new("/media/folk/Banan/cargo"),
            "debug",
            &[],
        )
        .unwrap();
        assert_eq!(
            get(&env, "CARGO_TARGET_DIR"),
            Some(format!("/media/folk/Banan/cargo/.brokkr-targets/.rustflags-{key}").as_str())
        );
    }

    #[test]
    fn sweep_runtime_env_plain_sweep_uses_metadata_target() {
        let env = sweep_runtime_env(
            &crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default()),
            Some(&Project::Pbfhogg),
            Path::new("/meta/target"),
            "debug",
            &[],
        )
        .unwrap();
        assert_eq!(get(&env, "BROKKR_TEST_BIN_DIR"), Some("/meta/target/debug"));
        assert!(get(&env, "CARGO_TARGET_DIR").is_none());
        assert!(rustflags_value(&env).is_none());
    }

    #[test]
    fn sweep_cargo_env_omits_bin_dir() {
        let key = crate::config::check::rustflags_target_key(&rustflags_sweep().rustflags).unwrap();
        let env = sweep_cargo_env(&rustflags_sweep(), Path::new("/meta/target"), &[]).unwrap();
        // Clippy shares the same isolated dir the test phase builds into.
        assert_eq!(
            get(&env, "CARGO_TARGET_DIR"),
            Some(format!("/meta/target/.brokkr-targets/.rustflags-{key}").as_str())
        );
        assert!(rustflags_value(&env).is_some());
        // Clippy has no test binary to spawn.
        assert!(get(&env, "BROKKR_TEST_BIN_DIR").is_none());
        // A plain sweep contributes nothing.
        assert!(
            sweep_cargo_env(
                &crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default()),
                Path::new("/meta/target"),
                &[]
            )
            .unwrap()
            .is_empty()
        );
        // A plain sweep with env-sink lint allows carries them and nothing else.
        let allows = vec!["-Aclippy::assert_is_empty".to_owned()];
        let env = sweep_cargo_env(
            &crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default()),
            Path::new("/meta/target"),
            &allows,
        )
        .unwrap();
        assert!(get(&env, "CARGO_TARGET_DIR").is_none());
        assert!(
            rustflags_value(&env)
                .expect("allow flags reach the env")
                .contains("-Aclippy::assert_is_empty")
        );
    }

    #[test]
    fn a_sweeps_cfg_rustflags_reach_its_own_rustdocflags() {
        let console = &crate::output::ConsoleSession::new();
        // brokkr#172: the sweep's own RUSTDOCFLAGS is the live source, so the
        // cfg is appended to it and the composed pair replaces the key - the
        // rustdoc phase and every test-lane cargo run take this env as is.
        let sweep = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: "hooks".into(),
            rustflags: vec!["--cfg".into(), "hooks".into(), "-Dwarnings".into()],
            ..crate::profile::SweepDecl::default()
        });
        let mut env = vec![
            ("RUSTDOCFLAGS".to_owned(), "--cfg docsrs".to_owned()),
            ("OTHER".to_owned(), "1".to_owned()),
        ];
        let mut args = vec![
            "--config".to_owned(),
            "build.rustflags=[\"-Ax\"]".to_owned(),
        ];
        let placed = crate::build_purpose::environment::place_sweep_rustdocflags(
            console,
            Path::new("."),
            &sweep,
            || Ok(None),
            &["--check"],
            &mut env,
            &mut args,
            None,
        )
        .unwrap();
        let want = (
            "RUSTDOCFLAGS".to_owned(),
            "--cfg docsrs --cfg hooks --check".to_owned(),
        );
        assert_eq!(placed, Some(want.clone()));
        assert_eq!(env.iter().filter(|(k, _)| k == "RUSTDOCFLAGS").count(), 1);
        assert!(env.contains(&want));
        assert_eq!(args.len(), 2, "an env placement adds no --config: {args:?}");

        // A sweep with no cfg rustflags and no extras places nothing, and
        // queries no target facts: the target supplier is never called.
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default());
        let before = env.clone();
        assert_eq!(
            crate::build_purpose::environment::place_sweep_rustdocflags(
                console,
                Path::new("."),
                &plain,
                || Err(DevError::Internal(
                    "target facts asked for with nothing to place".into()
                )),
                &[],
                &mut env,
                &mut args,
                None,
            )
            .unwrap(),
            None
        );
        assert_eq!(env, before);
    }

    /// The one request a sweep's own selection runs as in `phase`.
    fn only_run(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        phase: SelectionPhase,
    ) -> ResolutionRun {
        let sel = PhaseSelection::for_check(
            console,
            phase,
            std::slice::from_ref(sweep),
            &[],
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        sel.attempt(LaneIdx::new(0)).unwrap().runs()[0].clone()
    }

    /// The support request for `package`, built as the selection builds it.
    fn support_req(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        package: &str,
    ) -> SupportRequest {
        let with = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            build_packages: vec![package.to_owned()],
            ..sweep.declaration().clone()
        });
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            std::slice::from_ref(&with),
            &[],
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        sel.attempt(LaneIdx::new(0)).unwrap().support()[0].clone()
    }

    fn release_sweep() -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: "timing".into(),
            profile_pin: crate::config::ProfilePin::Pinned(crate::config::SweepProfile::Release),
            ..crate::profile::SweepDecl::default()
        })
    }

    #[test]
    fn a_pinned_profile_reaches_every_compiling_path() {
        let console = &crate::output::ConsoleSession::new();
        // The invariant the key stands on: clippy, the test invocation, the
        // process-isolated selection and the coverage enumeration all compile
        // the same sweep, and a profile that reached only some of them would
        // mean linting one build, running another, and auditing a third.
        let sweep = release_sweep();
        assert_eq!(sweep.cargo_profile().cargo_args(), ["--release"]);

        let run = only_run(console, &sweep, SelectionPhase::Test);
        let test_args = cargo_selection_args(
            &sweep,
            &run,
            sweep.cargo_profile(),
            CargoSelectionPurpose::TestLane,
        );
        assert_eq!(test_args.first().map(String::as_str), Some("--release"));

        let clippy = clippy_args(
            &sweep,
            &only_run(console, &sweep, SelectionPhase::Clippy),
            &crate::config::LintsConfig::default(),
        );
        assert!(clippy.iter().any(|a| a == "--release"), "got: {clippy:?}");

        let enumeration = cargo_selection_args(
            &sweep,
            &run,
            sweep.cargo_profile(),
            CargoSelectionPurpose::Shape,
        );
        assert_eq!(enumeration.first().map(String::as_str), Some("--release"));

        // `--release` must not read as a target selector - that would suppress
        // the `--tests` scoping and let doctests back into the sweep.
        assert!(!ForwardedArgs::parse(&test_args).has_target_selector());
    }

    #[test]
    fn a_pinned_unification_reaches_every_compiling_path() {
        let console = &crate::output::ConsoleSession::new();
        // The twin of the profile invariant above, and the one that shipped
        // broken: the ordinary test path never emitted the pin, so a lane was
        // labelled `unification package`, isolated into its own target dir,
        // and then compiled under workspace resolution. It ran 839 green tests
        // against a defect it was created to catch. Assert the flags on every
        // compiling path, not the label.
        let pkg = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: vec!["daemon".to_owned()],
            feature_unification: crate::config::FeatureUnification::Package,
            ..crate::profile::SweepDecl::default()
        });
        let pin = "resolver.feature-unification=\"package\"";

        let daemon = only_run(console, &pkg, SelectionPhase::Test);
        assert_eq!(
            daemon.selection,
            Selection::Explicit(vec!["daemon".to_owned()])
        );
        let test_args = cargo_selection_args(
            &pkg,
            &daemon,
            pkg.cargo_profile(),
            CargoSelectionPurpose::TestLane,
        );
        assert!(
            test_args.iter().any(|a| a == "-Zfeature-unification"),
            "test: {test_args:?}"
        );
        assert!(test_args.iter().any(|a| a == pin), "test: {test_args:?}");

        let clippy = clippy_args(&pkg, &daemon, &crate::config::LintsConfig::default());
        assert!(clippy.iter().any(|a| a == pin), "clippy: {clippy:?}");

        let enumeration = cargo_selection_args(
            &pkg,
            &daemon,
            pkg.cargo_profile(),
            CargoSelectionPurpose::Shape,
        );
        assert!(
            enumeration.iter().any(|a| a == pin),
            "audit: {enumeration:?}"
        );

        // The `build_packages` pre-build and the rustdoc phase compile the
        // sweep too; both once went out without the pin.
        let pre_build = pre_build_args(&pkg, &support_req(console, &pkg, "daemon"), &[]);
        assert!(
            pre_build.iter().any(|a| a == pin),
            "pre-build: {pre_build:?}"
        );
        // And it reports what it built, so a complete plan can hash it.
        assert!(
            pre_build.iter().any(|a| a == "--message-format=json"),
            "{pre_build:?}"
        );

        let doc = doc_args(&pkg, &daemon, &crate::config::RustdocConfig::default());
        assert!(doc.iter().any(|a| a == pin), "rustdoc: {doc:?}");

        // The pin is a cargo option, so it must land before the `--` split or
        // libtest receives it.
        if let Some(split) = test_args.iter().position(|a| a == "--") {
            let z = test_args.iter().position(|a| a == "-Zfeature-unification");
            assert!(
                z.is_some_and(|i| i < split),
                "pin after `--`: {test_args:?}"
            );
        }
    }

    /// A pre-build's stream yields its executables - a dependency's lib and
    /// build script are not support executables - and their fingerprint
    /// follows content.
    #[test]
    fn a_pre_build_reports_its_executables() {
        let dir = crate::test_scratch::scratch("output", "support_artifacts");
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

    #[test]
    fn an_unpinned_sweep_is_untouched() {
        let console = &crate::output::ConsoleSession::new();
        // Every repo that never sets the key must produce byte-identical argv
        // to what it produced before the key existed.
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default());
        let run = only_run(console, &plain, SelectionPhase::Test);
        assert!(plain.cargo_profile().cargo_args().is_empty());
        assert!(
            !cargo_selection_args(
                &plain,
                &run,
                plain.cargo_profile(),
                CargoSelectionPurpose::TestLane,
            )
            .iter()
            .any(|a| a == "--release")
        );
        assert!(
            !clippy_args(&plain, &run, &crate::config::LintsConfig::default())
                .iter()
                .any(|a| a == "--release")
        );
        assert!(
            !cargo_selection_args(
                &plain,
                &run,
                plain.cargo_profile(),
                CargoSelectionPurpose::Shape,
            )
            .iter()
            .any(|a| a == "--release")
        );
        // Same for unification: `auto` un-promoted pins nothing anywhere.
        for args in [
            cargo_selection_args(
                &plain,
                &run,
                plain.cargo_profile(),
                CargoSelectionPurpose::TestLane,
            ),
            clippy_args(&plain, &run, &crate::config::LintsConfig::default()),
            cargo_selection_args(
                &plain,
                &run,
                plain.cargo_profile(),
                CargoSelectionPurpose::Shape,
            ),
            pre_build_args(&plain, &support_req(console, &plain, "bin"), &[]),
        ] {
            assert!(
                !args.iter().any(|a| a == "-Zfeature-unification"),
                "got: {args:?}"
            );
        }
    }

    /// rustc knows no `cargo` lint tool: a `cargo::` allow is applied at
    /// ingestion, never passed to clippy as `-A`.
    #[test]
    fn clippy_args_leave_cargo_lints_out_of_the_allow_flags() {
        let console = &crate::output::ConsoleSession::new();
        let allow = crate::config::LintsConfig {
            allow: ["clippy::unused_async", "cargo::unused_dependencies"]
                .map(crate::config::check::LintName::parse)
                .to_vec(),
            allow_exact: Vec::new(),
        };
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default());
        let args = clippy_args(
            &plain,
            &only_run(console, &plain, SelectionPhase::Clippy),
            &allow,
        );
        assert!(args.iter().any(|a| a == "clippy::unused_async"), "{args:?}");
        assert!(!args.iter().any(|a| a.starts_with("cargo::")), "{args:?}");
    }

    /// A `cargo::` `allow_exact` entry never reaches a build, so the verdict
    /// line does not claim it widens there - not even beside entries that do.
    #[test]
    fn the_verdict_line_calls_cargo_allow_exact_entries_sited() {
        let sited = |s: &str| SitedAllow::parse(s).unwrap();
        let lints = |exact: Vec<SitedAllow>| crate::config::LintsConfig {
            allow: Vec::new(),
            allow_exact: exact,
        };
        let cargo_only = verdict_context(
            &None,
            1,
            &lints(vec![sited("cargo::unused_dependencies@a/Cargo.toml")]),
        );
        assert!(
            cargo_only.contains("allow_exact: cargo::unused_dependencies (sited)"),
            "{cargo_only}"
        );
        let mixed = verdict_context(
            &None,
            1,
            &lints(vec![
                sited("cargo::unused_dependencies@a/Cargo.toml"),
                sited("dead_code@src/a.rs"),
            ]),
        );
        assert!(
            mixed.contains("allow_exact: dead_code, cargo::unused_dependencies (sited)"),
            "{mixed}"
        );
    }

    #[test]
    fn the_shape_line_names_a_pinned_profile() {
        // Same reason `rustflags` is surfaced: it redirects the sweep to
        // another target subdirectory and buys a full recompile there, and an
        // unexplained rebuild is what the collapsed log must not hide.
        let line = describe(&release_sweep(), true, &Selection::Bare);
        assert!(line.contains("profile release"), "got: {line}");
        // An unpinned sweep says nothing - it is the command's default.
        assert!(
            !describe(
                &crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default()),
                true,
                &Selection::Bare
            )
            .contains("profile")
        );
    }

    #[test]
    fn forwarded_args_split_only_dashes_separator() {
        // Just `-- --` after the brokkr `--`. First `--` is consumed by
        // clap, the second is our split point: both sides empty.
        let extra = s(&["--"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert!(cargo.is_empty());
        assert!(libtest.is_empty());
    }

    fn sweep(label: &str) -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: label.into(),
            ..crate::profile::SweepDecl::default()
        })
    }

    /// [`describe_sweep`] with the sweep's configured features - what a run
    /// over the sweep's own selection carries.
    fn describe(sweep: &PlannedSweep, for_test: bool, selection: &Selection) -> String {
        describe_sweep(sweep, for_test, selection, &sweep.features.configured_key())
    }

    #[test]
    fn describe_sweep_reports_package_scope() {
        // No package flags: cargo's default selection, never called the
        // workspace.
        assert_eq!(
            describe(&sweep("default"), false, &Selection::Bare),
            "default selection"
        );

        // The sweep's own `packages` list; one package is named.
        let scoped = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: s(&["nautilus-core", "nautilus-model"]),
            ..sweep("ffi").declaration().clone()
        });
        let own = Selection::configured(&scoped, SelectionPhase::Clippy);
        assert_eq!(describe(&scoped, false, &own), "2 pkgs");
        assert_eq!(
            describe(&scoped, false, &Selection::Explicit(s(&["nautilus-core"]))),
            "-p nautilus-core"
        );

        // `--workspace --exclude` is a test-phase-only shape; the clippy line
        // describes the clippy selection, matching what actually runs.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["nautilus-pyo3", "nautilus-cli"]),
            ..sweep("default").declaration().clone()
        });
        let clippy = Selection::configured(&excluded, SelectionPhase::Clippy);
        assert_eq!(describe(&excluded, false, &clippy), "default selection");
        let test = Selection::configured(&excluded, SelectionPhase::Test);
        assert_eq!(
            describe(&excluded, true, &test),
            "workspace -2 pkgs, serial"
        );
    }

    #[test]
    fn describe_sweep_reads_features_back_out_of_argv() {
        let all = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                all_features: true,
                ..Default::default()
            },
            ..sweep("all").declaration().clone()
        });
        assert_eq!(
            describe(&all, false, &Selection::Bare),
            "default selection, all-features"
        );

        let consumer = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                tokens: s(&["commands"]),
                no_default_features: true,
                ..Default::default()
            },
            ..sweep("consumer").declaration().clone()
        });
        assert_eq!(
            describe(&consumer, false, &Selection::Bare),
            "default selection, no-default +commands"
        );

        // The `--features=x,y` spelling is equivalent.
        assert_eq!(
            describe_features(&s(&["--features=ffi,live"])).as_deref(),
            Some("+ffi,live")
        );
    }

    /// The line renders the features a run carries, not the configured list:
    /// a `-p` run that dropped a token does not claim to have built it.
    #[test]
    fn describe_sweep_renders_the_projected_features() {
        let s0 = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                tokens: s(&["a/x", "b/y"]),
                ..Default::default()
            },
            ..sweep("two").declaration().clone()
        });
        assert_eq!(
            describe_sweep(&s0, false, &override_of(&["a"]), &s(&["--features", "a/x"])),
            "-p a, +a/x"
        );
    }

    #[test]
    fn describe_sweep_does_not_restate_the_label() {
        // The legacy no-`[[check]]` path names its synthesized sweep after the
        // feature shape, which would otherwise print twice on one line.
        let legacy = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            features: crate::profile::FeatureConfig {
                all_features: true,
                ..Default::default()
            },
            ..sweep("all-features").declaration().clone()
        });
        assert_eq!(
            describe(&legacy, false, &Selection::Bare),
            "default selection"
        );
    }

    #[test]
    fn describe_sweep_surfaces_rustflags_and_isolation() {
        // rustflags silently redirect the sweep to its own target dir; the
        // collapsed form must not hide the cause of a full recompile.
        let sim = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            rustflags: s(&["--cfg", "madsim"]),
            ..sweep("sim").declaration().clone()
        });
        assert!(describe(&sim, false, &Selection::Bare).contains("rustflags --cfg madsim"));
        assert!(describe(&sim, false, &Selection::Bare).contains("isolated target"));
    }

    #[test]
    fn describe_sweep_summarises_libtest_filters_by_count() {
        // The 14-skip list is the bulk of nautilus's command line and is
        // identical across its three sweeps - a count is the whole signal.
        let skips = ["a", "b", "c"]
            .into_iter()
            .map(|name| crate::profile::Filter {
                kind: crate::profile::FilterKind::Skip,
                pattern: name.to_owned(),
                package: None,
                origin: crate::profile::FilterOrigin::Profile("tier1".into()),
            })
            .collect();
        let tier = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: crate::profile::LaneFilters {
                filters: skips,
                targets: Vec::new(),
                exclude: Vec::new(),
                include_ignored: true,
            },
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::CargoDefault,
            },
            ..sweep("tier1").declaration().clone()
        });
        assert_eq!(
            describe(&tier, true, &Selection::Bare),
            "default selection, 3 skips, include-ignored, parallel"
        );
        // Clippy never takes libtest filters, so its line omits them.
        assert_eq!(
            describe(&tier, false, &Selection::Bare),
            "default selection"
        );
    }

    #[test]
    fn describe_sweep_joins_test_filter_pairs() {
        // Cargo renders a target selector as the pair `--test cli_sort`; the
        // shape must show each target as one item, not `--test` and the bare
        // name as two comma-separated fragments.
        let targets = |names: &[&str]| crate::profile::LaneFilters {
            targets: names
                .iter()
                .map(|n| crate::profile::TargetSelector::Test(crate::profile::TargetName::new(*n)))
                .collect(),
            ..Default::default()
        };
        let one = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: targets(&["cli_sort"]),
            ..sweep("sort").declaration().clone()
        });
        assert_eq!(
            describe(&one, true, &Selection::Bare),
            "default selection, --test cli_sort, serial"
        );

        // Two filters stay two distinct items, each self-contained.
        let two = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            filters: targets(&["cli_sort", "cli_env"]),
            ..sweep("sort").declaration().clone()
        });
        assert_eq!(
            describe(&two, true, &Selection::Bare),
            "default selection, --test cli_sort, --test cli_env, serial"
        );

        // Clippy never takes cargo test filters, so its line omits them.
        assert_eq!(describe(&one, false, &Selection::Bare), "default selection");
    }

    #[test]
    fn describe_sweep_thread_policy_tracks_watchdog_lane() {
        // The watchdogged serial lane (`test_threads` unset or 1) says serial;
        // libtest-mediated threads (`test_threads` 0 or above 1) say parallel.
        let serial = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            lane_exec: crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::Watchdogged,
            },
            ..sweep("serial").declaration().clone()
        });
        assert_eq!(
            describe(&serial, true, &Selection::Bare),
            "default selection, serial"
        );
        let four = std::num::NonZeroU32::new(4).unwrap();
        for threads in [
            crate::profile::Threads::CargoDefault,
            crate::profile::Threads::Cargo(four),
        ] {
            let parallel = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
                lane_exec: crate::profile::LaneExec::Serial { threads },
                ..sweep("par").declaration().clone()
            });
            assert_eq!(
                describe(&parallel, true, &Selection::Bare),
                "default selection, parallel"
            );
        }
    }

    /// One sweep's entry in one `check` phase under a CLI `-p` set.
    fn entry(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        phase: SelectionPhase,
        cli: &[&str],
    ) -> LaneEntry {
        let sel = PhaseSelection::for_check(
            console,
            phase,
            std::slice::from_ref(sweep),
            &s(cli),
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        sel.entry(LaneIdx::new(0)).unwrap().clone()
    }

    fn override_of(packages: &[&str]) -> Selection {
        Selection::Override {
            packages: s(packages),
            provenance: crate::check_cmd::selection::Provenance::Cli,
        }
    }

    #[test]
    fn cli_package_replaces_sweep_selection_or_skips() {
        let console = &crate::output::ConsoleSession::new();
        // Default-selection sweep: `-p` applies; without `-p` the sweep stands.
        let plain = sweep("default");
        assert_eq!(
            entry(console, &plain, SelectionPhase::Test, &["x"])
                .attempt()
                .unwrap()
                .selection(),
            &override_of(&["x"])
        );
        assert_eq!(
            entry(console, &plain, SelectionPhase::Test, &[])
                .attempt()
                .unwrap()
                .selection(),
            &Selection::Bare
        );

        // The exclusion list rules the package out - but only for the test
        // phase; clippy ignores test_exclude_packages by design.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["x"]),
            ..sweep("default").declaration().clone()
        });
        assert!(matches!(
            entry(console, &excluded, SelectionPhase::Test, &["x"]),
            LaneEntry::Excluded(_)
        ));
        assert_eq!(
            entry(console, &excluded, SelectionPhase::Clippy, &["x"])
                .attempt()
                .unwrap()
                .selection(),
            &override_of(&["x"])
        );

        // A `packages` list admits members and skips everything else.
        let scoped = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: s(&["a", "b"]),
            ..sweep("ffi").declaration().clone()
        });
        assert_eq!(
            entry(console, &scoped, SelectionPhase::Test, &["a"])
                .attempt()
                .unwrap()
                .selection(),
            &override_of(&["a"])
        );
        assert!(matches!(
            entry(console, &scoped, SelectionPhase::Clippy, &["x"]),
            LaneEntry::Excluded(_)
        ));
    }

    #[test]
    fn cli_package_set_intersects_per_sweep() {
        let console = &crate::output::ConsoleSession::new();
        // A multi `-p` set runs the in-scope subset with a note per dropped
        // package; the sweep is excluded only when nothing survives.
        let scoped = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: s(&["a", "b"]),
            ..sweep("ffi").declaration().clone()
        });
        let mixed = entry(console, &scoped, SelectionPhase::Test, &["a", "x"]);
        assert_eq!(mixed.attempt().unwrap().selection(), &override_of(&["a"]));
        assert_eq!(mixed.notes().len(), 1);
        assert!(mixed.notes()[0].to_string().contains("-p x"));
        assert!(matches!(
            entry(console, &scoped, SelectionPhase::Test, &["x", "y"]),
            LaneEntry::Excluded(_)
        ));

        // Test-phase exclusion drops per package too.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["x"]),
            ..sweep("default").declaration().clone()
        });
        let mixed = entry(console, &excluded, SelectionPhase::Test, &["a", "x"]);
        assert_eq!(mixed.attempt().unwrap().selection(), &override_of(&["a"]));
        assert_eq!(mixed.notes().len(), 1);
    }

    #[test]
    fn cli_package_excluded_from_doc_only_sweep_skips_the_lane() {
        let console = &crate::output::ConsoleSession::new();
        // A documented contract, not an accident: downstream configs close a
        // bin-only crate's doctest failure with `test_exclude_packages` on a
        // `doc_only` sweep, and `check -p <that crate>` must then skip the
        // doctest lane rather than run `cargo test --doc -p <crate>`.
        let doctests = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            lane_exec: crate::profile::LaneExec::doc_only(),
            test_exclude_packages: s(&["bin-only"]),
            ..sweep("doctests").declaration().clone()
        });
        assert!(matches!(
            entry(console, &doctests, SelectionPhase::Test, &["bin-only"]),
            LaneEntry::Excluded(_)
        ));
        let mixed = entry(
            console,
            &doctests,
            SelectionPhase::Test,
            &["bin-only", "lib"],
        );
        assert_eq!(mixed.attempt().unwrap().selection(), &override_of(&["lib"]));
        assert_eq!(mixed.notes().len(), 1);
    }

    #[test]
    fn describe_sweep_reports_cli_package_scope() {
        // The nautilus bug shape: an exclude-carrying sweep under CLI `-p`
        // must say `-p x`, not `workspace -2 pkgs` - the shape describes
        // what runs, and the CLI scope replaced the sweep's selection.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["a", "b"]),
            ..sweep("default").declaration().clone()
        });
        assert_eq!(
            describe(&excluded, true, &override_of(&["x"])),
            "-p x, serial"
        );
        assert_eq!(describe(&excluded, false, &override_of(&["x"])), "-p x");
        assert_eq!(
            describe(&excluded, false, &override_of(&["x", "y"])),
            "-p x -p y"
        );
    }
}

#[cfg(test)]
mod serial_observe_tests {
    use super::*;
    use crate::test_runner::{ObsEvent, Observation, StreamSource};

    fn plan(strict: bool) -> (SerialPlan, BinaryUnit) {
        let b = test_binary_for_tests("core", "test", "suite");
        let unit = BinaryUnit::of(&b);
        let plan = SerialPlan {
            resolution: None,
            units: HashMap::from([(b.executable.clone(), unit.clone())]),
            hashes: HashMap::new(),
            expected: Vec::new(),
            rustdoc: false,
            rustdoc_admission: None,
            strict,
            gate: None,
        };
        (plan, unit)
    }

    fn hear(observe: &SerialObserve<'_>, executable: &str) {
        (observe.sink())(Observation {
            stream: 1,
            source: StreamSource::Harness {
                executable: executable.into(),
            },
            event: ObsEvent::Started { name: "t".into() },
        });
    }

    /// A lane with an inventory attributes its harness streams to the planned
    /// binaries whether or not the run is certifying: the plan attributes, and
    /// only a strict plan also refuses. A harness the plan does not hold is an
    /// unattributed stream, not an attribution to the wrong binary.
    #[test]
    fn a_plan_attributes_harness_streams_without_being_strict() {
        let tap = LaneTap::new(41_001);
        let (p, unit) = plan(false);
        let observe = SerialObserve {
            tap: &tap,
            plan: Some(p),
        };
        hear(&observe, "/t/debug/deps/suite-1");
        assert!(
            tap.seen_units().contains(&unit),
            "the planned harness is attributed to its binary"
        );
        let other = LaneTap::new(41_002);
        let (p, _) = plan(false);
        let observe = SerialObserve {
            tap: &other,
            plan: Some(p),
        };
        hear(&observe, "/t/debug/deps/unknown-9");
        assert!(
            other.seen_units().is_empty(),
            "an unplanned harness is not attributed"
        );
    }
}

#[cfg(test)]
mod build_gate_tests {
    use super::*;
    use crate::test_runner::{BuildGate, GateState};
    use std::sync::Arc;

    /// A planned test executable on disk, the plan's record of it, and the
    /// cargo artifact line that names it.
    fn planned(name: &str) -> (String, PlannedArtifact, String) {
        let dir = crate::test_scratch::scratch("build_gate", name);
        let path = dir.join("suite-1");
        std::fs::write(&path, b"the planned build").expect("write");
        let exe = path.to_string_lossy().into_owned();
        let b = test_binary_for_tests("core", "test", "suite");
        let planned = PlannedArtifact::new(
            None,
            BinaryUnit::of(&b),
            exe.clone(),
            crate::test_runner::hash_file(&path).expect("hash"),
        );
        let line = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": "path+file:///x/core#core@0.1.0",
            "manifest_path": "/x/core/Cargo.toml",
            "target": { "name": "suite", "kind": ["test"] },
            "profile": { "test": true },
            "executable": exe,
        })
        .to_string();
        (exe, planned, line)
    }

    fn verifier(artifact: PlannedArtifact, strict: bool) -> (BuildVerifier, Arc<BuildGate>) {
        let gate = Arc::new(BuildGate::default());
        let v = BuildVerifier {
            check: Some(GateCheck {
                artifacts: vec![artifact],
                target_filters: Vec::new(),
                runtime_fingerprint: Some(Vec::new()),
                support_fingerprint: Vec::new(),
                support: Vec::new(),
            }),
            resolution: None,
            gate: Arc::clone(&gate),
            tap: LaneTap::new(42_001),
            strict,
            stream: Some(ArtifactStream::default()),
            last: None,
        };
        (v, gate)
    }

    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;
    const NEVER: &dyn Fn() -> bool = &|| false;

    /// The run's own build stream is what the gate judges: the planned file
    /// is clean, the same path with other content is drift, and nothing is
    /// decided before the stream ends, a `build-finished` line included.
    #[test]
    fn the_gate_judges_the_runs_own_build() {
        let (_, artifact, line) = planned("clean");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(FINISHED);
        assert_eq!(
            gate.state(),
            GateState::Pending,
            "a terminator line decides nothing"
        );
        v.drained(false, NEVER);
        assert_eq!(gate.state(), GateState::Clean);

        let (exe, artifact, line) = planned("drift");
        std::fs::write(&exe, b"another shape's build").expect("rebuild");
        let (mut v, gate) = verifier(artifact, false);
        v.line(&line);
        v.line(FINISHED);
        v.at_eof(NEVER);
        assert!(
            matches!(gate.state(), GateState::Drift(d) if d.iter().any(|l| l.contains("different content")))
        );
    }

    /// A lookalike terminator a proc macro printed ahead of cargo's neither
    /// ends the stream nor hides the records after it: an executable the plan
    /// never held, built after the copy, is still drift.
    #[test]
    fn a_lookalike_terminator_does_not_end_the_build_stream() {
        let (_, artifact, line) = planned("lookalike");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(FINISHED);
        let (_, _, late) = planned("lookalike-late");
        v.line(&late);
        v.line(FINISHED);
        v.drained(false, NEVER);
        assert!(
            matches!(gate.state(), GateState::Drift(d) if d.iter().any(|l| l.contains("not in the plan")))
        );

        // The last terminator decides: an earlier failure copy does not.
        let (_, artifact, line) = planned("lookalike-failed");
        let (mut v, gate) = verifier(artifact, true);
        v.line(r#"{"reason":"build-finished","success":false}"#);
        v.line(&line);
        v.line(FINISHED);
        v.drained(false, NEVER);
        assert_eq!(gate.state(), GateState::Clean);
    }

    /// A stream that ends with no terminator, or inside a line, is not a
    /// build the gate can vouch for.
    #[test]
    fn an_unterminated_or_unframed_stream_fails_the_gate() {
        let (_, artifact, line) = planned("unterminated");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.drained(false, NEVER);
        assert!(matches!(gate.state(), GateState::Failed(d) if d.contains("no build-finished")));

        let (_, artifact, line) = planned("unframed");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(FINISHED);
        v.drained(true, NEVER);
        assert!(matches!(gate.state(), GateState::Failed(d) if d.contains("inside a line")));
    }

    #[test]
    fn malformed_artifacts_fail_the_gate_even_with_a_success_record() {
        let (_, artifact, line) = planned("malformed");
        let (mut verifier, gate) = verifier(artifact, false);
        verifier.line(r#"{"reason":"compiler-artifact"}"#);
        verifier.line(&line);
        verifier.line(FINISHED);
        verifier.drained(false, NEVER);
        assert!(matches!(gate.state(), GateState::Failed(detail) if detail.contains("malformed")));
    }

    /// A build the plan does not hold - a new executable, a runtime envelope
    /// that changed - is drift too: the comparison is the whole rebuild check.
    #[test]
    fn an_unplanned_executable_or_envelope_is_drift() {
        let (_, artifact, line) = planned("envelope");
        let (mut v, gate) = verifier(artifact, true);
        v.check.as_mut().expect("check").runtime_fingerprint = Some(vec![
            "build-script core out_dir=None linked=[] env=0000000000000000".into(),
        ]);
        v.line(&line);
        v.line(FINISHED);
        v.drained(false, NEVER);
        assert!(
            matches!(gate.state(), GateState::Drift(d) if d.iter().any(|l| l.contains("launch envelope")))
        );
    }

    /// A failed build compares nothing, and what is printed once the stream
    /// has ended never amends a verdict.
    #[test]
    fn a_failed_build_compares_nothing_and_later_output_is_ignored() {
        let (_, artifact, line) = planned("failed");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(r#"{"reason":"build-finished","success":false}"#);
        v.drained(false, NEVER);
        assert_eq!(gate.state(), GateState::BuildFailed);
        v.line(FINISHED);
        v.drained(false, NEVER);
        v.at_eof(NEVER);
        assert_eq!(gate.state(), GateState::BuildFailed);
    }

    /// After the run: a certifying lane fails on anything but a clean or a
    /// failed build; one that is not is never refused - its inventory is
    /// superseded - except where the comparison itself could not be made.
    #[test]
    fn the_gate_outcome_follows_the_claim() {
        let console = &crate::output::ConsoleSession::new();
        let tap = LaneTap::new(42_002);
        let drift = GateState::Drift(vec!["x was rebuilt".into()]);
        assert!(gate_outcome(console, &GateState::Clean, true, true, "u", &tap).is_ok());
        assert!(gate_outcome(console, &GateState::BuildFailed, true, false, "u", &tap).is_ok());
        assert!(gate_outcome(console, &GateState::BuildFailed, false, true, "u", &tap).is_err());
        assert!(
            gate_outcome(console, &GateState::Pending, true, false, "u", &tap).is_ok(),
            "cargo's own failure"
        );
        assert!(gate_outcome(console, &drift, true, true, "u", &tap).is_err());
        assert!(gate_outcome(console, &GateState::Expired, true, true, "u", &tap).is_err());
        assert!(gate_outcome(console, &GateState::Pending, true, true, "u", &tap).is_err());
        assert!(gate_outcome(console, &drift, false, true, "u", &tap).is_ok());
        assert!(gate_outcome(console, &GateState::Expired, false, true, "u", &tap).is_ok());
        assert!(
            gate_outcome(
                console,
                &GateState::Failed("gone".into()),
                false,
                true,
                "u",
                &tap
            )
            .is_err()
        );
    }

    /// The serial lane's target args are the one spelling its preparation
    /// and its run share.
    #[test]
    fn serial_target_args_follow_doctests_and_selectors() {
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: "default".into(),
            ..crate::profile::SweepDecl::default()
        });
        let none = ForwardedArgs::parse(&[]);
        assert_eq!(
            serial_target_args(&plain, false, &none),
            vec!["--tests".to_owned()]
        );
        assert!(serial_target_args(&plain, true, &none).is_empty());
        let selected = ForwardedArgs::parse(&["--test".to_owned(), "x".to_owned()]);
        assert!(serial_target_args(&plain, false, &selected).is_empty());
    }

    #[test]
    fn doctest_accounting_follows_serial_cargo_selection() {
        let sweep = PlannedSweep::from(crate::profile::SweepDecl::default());
        for (args, inline, runs, only) in [
            (&[][..], false, false, false),
            (&[][..], true, true, false),
            (&["--test", "integration"][..], true, false, false),
            (&["--test=integration"][..], true, false, false),
            (&["matching_test"][..], true, true, false),
            (&["--features", "serde"][..], true, true, false),
            (
                &["--config", "build.jobs=2", "matching_test"][..],
                true,
                true,
                false,
            ),
            (&["--", "matching_test"][..], true, true, false),
            (&["--doc"][..], false, true, true),
            (&["--doc", "matching_test"][..], false, true, true),
            (&["--no-run"][..], true, false, false),
        ] {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let forwarded = ForwardedArgs::parse(&args);
            assert_eq!(
                lane_runs_doctests_with_args(&sweep, inline, &forwarded),
                runs,
                "{args:?}"
            );
            assert_eq!(
                lane_selects_only_doctests(&sweep, &forwarded),
                only,
                "{args:?}"
            );
        }
    }

    #[test]
    fn carrier_derivation_checks_each_sweeps_doctest_facts() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = |label: &str| {
            PlannedSweep::from(crate::profile::SweepDecl {
                label: label.into(),
                packages: vec!["lib".into()],
                env: [("RUSTUP_TOOLCHAIN".into(), label.into())]
                    .into_iter()
                    .collect(),
                ..crate::profile::SweepDecl::default()
            })
        };
        let sweeps = [sweep("without-docs"), sweep("with-docs")];
        let carriers = derive_doctest_carriers(
            console,
            &sweeps,
            &[],
            |source, attempt| {
                let facts = DocFacts::for_members(&[("lib", source.label == "with-docs")]);
                Ok(!facts.obliged_resolutions(attempt).is_empty())
            },
            &FeatureOracle::unavailable(),
        )
        .expect("derive from the lane's facts");
        assert_eq!(carriers.len(), 1);
        assert_eq!(carriers[0].label, "with-docs (doctests)");
        assert_eq!(carriers[0].env, sweeps[1].env);
    }
}
