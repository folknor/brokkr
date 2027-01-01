//! `brokkr check` from parsed flags to its handlers: the locked run, the
//! audit, and the early pass's own process.
//!
//! Each process resolves the config it judges by once ([`CheckConfig`]) and
//! passes it on. In a tree without `brokkr.toml` that is the user-wide layer
//! alone, whose file can change, or be a pipe that answers only once.

use super::bootstrap::parse_cli;
use crate::cli::Command;
use crate::config::{ConfigSources, DevConfig};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::project::{BuildRoot, Detection, Project, ProjectRoot};
use crate::{check_cmd, cli, config, context, output, project, startup};
use std::ffi::OsString;

/// What `run_check` does with the inputs it resolves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckMode {
    Run,
    /// The test phase alone.
    Tests,
    Audit,
    /// The phases that need no lock, in their own process.
    Early,
}

/// The one config this process checks by.
pub(super) enum CheckConfig<'a> {
    Project(&'a Detection),
    /// No `brokkr.toml`: the user-wide layer on its own. A repo without one is
    /// exactly where a personal convention may be the only rule in force.
    User {
        config: Box<DevConfig>,
        sources: Box<ConfigSources>,
        roots: &'a (ProjectRoot, BuildRoot),
    },
}

/// [`CheckConfig`] as its readers see it. Only the user-wide keys can be set
/// in an unconfigured tree, so every other section has its empty default and
/// nothing below asks which case it is in.
#[derive(Clone, Copy)]
pub(super) struct CheckInputs<'a> {
    project: Option<&'a Project>,
    config: &'a DevConfig,
    sources: &'a ConfigSources,
    /// Anchors check's `.brokkr` state.
    project_root: &'a ProjectRoot,
    /// Where cargo and git run. It differs from the project root when
    /// `brokkr.toml` is one level up.
    build_root: &'a BuildRoot,
}

impl<'a> CheckConfig<'a> {
    /// `roots` are the caller's for a tree without a config, so that the lock,
    /// the state and the check cannot disagree about them.
    pub(super) fn resolve(
        console: &ConsoleSession,
        detection: Option<&'a Detection>,
        roots: Option<&'a (ProjectRoot, BuildRoot)>,
    ) -> Result<Self, DevError> {
        if let Some(detection) = detection {
            return Ok(Self::Project(detection));
        }
        let roots = roots.ok_or_else(|| {
            DevError::Internal("an unconfigured check resolves its roots".to_owned())
        })?;
        let (config, sources) = config::load_user_only(console)?;
        Ok(Self::User {
            config: Box::new(config),
            sources: Box::new(sources),
            roots,
        })
    }

    pub(super) fn inputs(&self) -> CheckInputs<'_> {
        match self {
            Self::Project(d) => CheckInputs {
                project: Some(&d.project),
                config: &d.config,
                sources: &d.config_sources,
                project_root: &d.project_root,
                build_root: &d.build_root,
            },
            Self::User {
                config,
                sources,
                roots,
            } => CheckInputs {
                project: None,
                config,
                sources,
                project_root: &roots.0,
                build_root: &roots.1,
            },
        }
    }
}

impl CheckInputs<'_> {
    /// Identifies the config a check judges by: everything composed, the
    /// user-wide layer included, and the two roots. Both sides run this same
    /// executable, so the hash only has to be stable within it.
    fn fingerprint(&self) -> String {
        use std::hash::{DefaultHasher, Hash as _, Hasher as _};

        let mut hasher = DefaultHasher::new();
        self.project.is_some().hash(&mut hasher);
        self.project_root.as_path().hash(&mut hasher);
        self.build_root.as_path().hash(&mut hasher);
        for origin in self.sources.origins() {
            origin.hash(&mut hasher);
        }
        self.config.resolved_benches().hash(&mut hasher);
        let composed = blake3::hash(self.sources.composed().to_string().as_bytes());
        format!("{}-{composed}", hasher.finish())
    }
}

/// The private process of `check`'s early pass (`check_cmd::preflight`): the
/// fingerprint of the parent's config, then the parent's argv. It never goes
/// through `run_cli`, so it leaves no history, run log or project state.
pub(super) fn run_early_check(console: &ConsoleSession, args: &[OsString]) -> Result<(), DevError> {
    crate::process::early::restrict();
    startup::prepare_audit_environment();
    // Stdout carries the parent's records and nothing else.
    console.reserve_stdout();
    let argv: Option<Vec<String>> = args
        .iter()
        .map(|arg| arg.to_str().map(str::to_owned))
        .collect();
    let Some((expected, argv)) = argv.as_deref().and_then(<[String]>::split_first) else {
        return Err(DevError::Internal(
            "early checks need their arguments".into(),
        ));
    };
    crate::user_dirs::checked_home()?;
    let detection = project::detect_optional(console, |_, _| {})?;
    let cwd = startup::cwd()?;
    let root = detection.as_ref().map_or(cwd, |d| d.project_root.as_path());
    output::set_path_anchor(cwd, root);
    let (cli, command_id) = parse_cli(detection.as_ref(), argv);
    cli::set_invocation(command_id);
    let Command::Check(check) = &cli.command else {
        return Err(DevError::Internal(
            "early checks run for `check` only".into(),
        ));
    };
    let roots = project::unconfigured_roots()?;
    let config = CheckConfig::resolve(console, detection.as_ref(), Some(&roots))?;
    let inputs = config.inputs();
    if inputs.fingerprint() != *expected {
        return Ok(());
    }
    if let Some(project) = inputs.project {
        command_id.spec().require(project)?;
    }
    run_check(console, check, CheckMode::Early, inputs, None)
}

fn plan_inputs<'a>(check: &'a cli::CheckCmd, inputs: CheckInputs<'a>) -> check_cmd::PlanInputs<'a> {
    let config = inputs.config;
    check_cmd::PlanInputs {
        project_root: inputs.build_root.as_path(),
        check_entries: &config.check,
        lint_sweeps: &config.lint_sweeps,
        quarantine: &config.quarantine,
        test_cfg: config.test.as_ref(),
        gated: check_cmd::GatedPhases {
            member_check: config.member_check.as_ref(),
            fixture_lints: &config.fixture_lints,
        },
        script_checks: &config.script_checks,
        rustdoc_configured: config.rustdoc.is_some(),
        features: &check.features,
        no_default_features: check.no_default_features,
        packages: &check.package,
        resolve: check.resolve(),
        profile_name: check.profile.as_deref(),
        gate: check.gate,
        force_rust: check.force_rust,
        extra_args: &check.args,
        tests_only: false,
    }
}

pub(super) fn profiling(
    console: &ConsoleSession,
    inputs: CheckInputs<'_>,
    query: &cli::ProfilingCmd,
) -> Result<check_cmd::FanoutSnapshot, DevError> {
    let check = cli::CheckCmd {
        profile: match &query.action {
            Some(cli::ProfilingAction::Fanout(fanout)) => fanout.profile.clone(),
            _ => query.profile.clone(),
        },
        ..Default::default()
    };
    check_cmd::profiling(
        console,
        inputs.project_root.as_path(),
        &plan_inputs(&check, inputs),
        inputs.config,
        query,
    )
}

pub(super) fn graph(
    console: &ConsoleSession,
    inputs: CheckInputs<'_>,
    check: &cli::CheckCmd,
) -> Result<String, DevError> {
    let mut ceiling = check_cmd::CheckWatchdog::arm(console, check_cmd::CHECK_CEILING)?;
    let config = inputs.config;
    let graph = check_cmd::cmd_check_graph(
        console,
        &plan_inputs(check, inputs),
        config.rustdoc.as_ref(),
        config
            .lints
            .as_ref()
            .unwrap_or(&config::LintsConfig::default()),
    );
    ceiling.settle()?;
    graph
}

/// What a check can settle before it queues for the lock: a name no entry has,
/// raw libtest arguments a selected nextest sweep refuses, a failure in its
/// first seconds, or a whole selection of named entries.
pub(super) fn check_before_lock(
    console: &ConsoleSession,
    check: &cli::CheckCmd,
    inputs: CheckInputs<'_>,
) -> Result<check_cmd::Next, DevError> {
    let selected = if check.textlint_names.is_empty() && check.script_names.is_empty() {
        None
    } else {
        Some(check_cmd::select_entries(
            &inputs.config.textlint,
            &inputs.config.script_checks,
            &check.textlint_names,
            &check.script_names,
        )?)
    };
    if selected.is_none() && !check.graph && check.args.iter().any(|arg| arg == "--") {
        plan_inputs(check, inputs).check_nextest_args()?;
    }
    if !check_cmd::early_pass_applies(check) {
        return Ok(check_cmd::Next::Lock);
    }
    // Dispatch hides brokkr's own state from Git after this point, so until
    // then a scan could judge files the locked run never sees.
    if inputs.project_root.state().owes_self_ignore() {
        if selected.is_some() {
            console.run_msg(
                "brokkr's state is not hidden from Git yet, so the selection waits for the lock",
            );
        }
        return Ok(check_cmd::Next::Lock);
    }
    let Some(argv) = startup::cli_argv() else {
        return Ok(check_cmd::Next::Lock);
    };
    let no_lints = config::LintsConfig::default();
    check_cmd::ask_early(
        console,
        check,
        selected.as_ref(),
        argv,
        &inputs.fingerprint(),
        inputs.config.lints.as_ref().unwrap_or(&no_lints),
    )
}

pub(super) fn run_audit_command(
    console: &ConsoleSession,
    check: &cli::CheckCmd,
    detection: Option<&Detection>,
) -> Result<(), DevError> {
    if let Some(detection) = detection {
        cli::CommandId::Check.spec().require(&detection.project)?;
    }
    let roots = project::unconfigured_roots()?;
    let config = CheckConfig::resolve(console, detection, Some(&roots))?;
    run_check(console, check, CheckMode::Audit, config.inputs(), None)
}

/// `check` builds, scans, and diffs the code tree, so it anchors on the build
/// root (cwd). The config values it uses (`[[check]]` sweeps, dependency rules,
/// gremlin excludes) come from wherever brokkr.toml was found, in cwd or one
/// level up.
#[allow(clippy::too_many_lines)]
pub(super) fn run_check(
    console: &ConsoleSession,
    check: &cli::CheckCmd,
    mode: CheckMode,
    inputs: CheckInputs<'_>,
    reuse: Option<&check_cmd::Scans>,
) -> Result<(), DevError> {
    let config = inputs.config;
    let project_root = inputs.build_root.as_path();
    let state_root = inputs.project_root.as_path();
    let plan = plan_inputs(check, inputs);
    let gated = plan.gated;
    let benches = check_cmd::Benches {
        benches: &config.benches,
        registry: config.bench_registry.as_ref(),
        tests: config.bench_tests.as_deref(),
        composed: Some(inputs.sources.composed()),
        project_root: state_root,
        library: config.bench_lib.as_deref(),
    };
    // A tree without a `[lints]` config allows nothing.
    let no_lints = config::LintsConfig::default();
    let lints = config.lints.as_ref().unwrap_or(&no_lints);
    if matches!(mode, CheckMode::Audit | CheckMode::Early) {
        let policy = crate::tree_policy::TreePolicy::of(config);
        if mode == CheckMode::Early {
            if let Some(why) = policy.owed_edit(project_root) {
                crate::process::early::block_cargo(why);
            }
            if !check.textlint_names.is_empty() || !check.script_names.is_empty() {
                let selected = check_cmd::select_entries(
                    &config.textlint,
                    &config.script_checks,
                    &check.textlint_names,
                    &check.script_names,
                )?;
                return check_cmd::run_early_selection(console, project_root, &policy, &selected);
            }
        }
        if mode == CheckMode::Early {
            return check_cmd::run_early(
                console,
                &check_cmd::EarlyInputs {
                    plan,
                    gremlins_cfg: config.gremlins.as_ref(),
                    header_cfg: config.header.as_ref(),
                    textlint_rules: &config.textlint,
                    manifest_cfg: config.manifest.as_ref(),
                    dependency_rules: &config.dependency_rules,
                    tree_policy: &policy,
                },
            );
        }
        return check_cmd::cmd_check_audit(
            console,
            &plan,
            &check_cmd::AuditInputs {
                gremlins_cfg: config.gremlins.as_ref(),
                header_cfg: config.header.as_ref(),
                textlint_rules: &config.textlint,
                manifest_cfg: config.manifest.as_ref(),
                benches,
                dependency_rules: &config.dependency_rules,
                lints,
                tree_policy: &policy,
            },
        );
    }
    let _lock = context::reenter_command_lock(console)?;
    // Charge the whole-run ceiling after the lock wait. Disarm it before
    // releasing the hold that owns the tree policy.
    let mut ceiling = check_cmd::CheckWatchdog::arm(console, check_cmd::CHECK_CEILING)?;
    if !check.textlint_names.is_empty() || !check.script_names.is_empty() {
        let selected = check_cmd::cmd_check_selected(
            console,
            project_root,
            state_root,
            &config.textlint,
            &config.script_checks,
            &check.textlint_names,
            &check.script_names,
        );
        return ceiling.conclude(selected);
    }
    let checked = check_cmd::cmd_check(
        console,
        inputs.project.cloned(),
        project_root,
        state_root,
        config.test.as_ref().and_then(|test| test.check_runtime),
        &config.check,
        &config.lint_sweeps,
        &config.dependency_rules,
        &config.quarantine,
        config.test.as_ref(),
        gated,
        config.gremlins.as_ref(),
        config.header.as_ref(),
        &config.textlint,
        &config.script_checks,
        config.manifest.as_ref(),
        benches,
        config.rustdoc.as_ref(),
        lints,
        &check.features,
        check.no_default_features,
        &check.package,
        check.resolve(),
        check.profile.as_deref(),
        check.gate,
        check.force_rust,
        check.json,
        check.timings,
        check.commands,
        &check.args,
        mode == CheckMode::Tests,
        reuse,
    );
    ceiling.conclude(checked)
}

/// `brokkr test -p PKG` without a name: what `check -p PKG` does in its test
/// phase, and nothing else of it.
pub(super) fn run_package_tests(
    console: &ConsoleSession,
    detection: &Detection,
    package: &str,
    timings: bool,
) -> Result<(), DevError> {
    let check = cli::CheckCmd {
        package: vec![package.to_owned()],
        timings,
        ..cli::CheckCmd::default()
    };
    let config = CheckConfig::Project(detection);
    run_check(console, &check, CheckMode::Tests, config.inputs(), None)
}
