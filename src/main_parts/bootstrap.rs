//! Startup, parsing and command-context helpers.

use super::dispatch::run;
use super::run_programs::{CargoRun, RunRequest};
use crate::cli::{Cli, Command};
use crate::command_args::parse_env_overrides;
use crate::error::{DevError, EXIT_SUCCESS, ProcessVerdict};
use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use crate::output::duration_ms;
use crate::project::Project;
use crate::{
    check_cmd, cli, config, context, deps, history_cmd, man, output, project, runnables, shutdown,
    startup, test_runner, wc,
};
use std::ffi::OsString;
use std::path::Path;
use std::time::{Instant, SystemTime};

/// Parse argv, with subcommands that don't apply to the detected project
/// hidden from `--help`.
///
/// Clap owns parsing exits, including help and argument errors. Those paths
/// finish before command dispatch and have no history row.
///
/// Hidden is not disabled: a hidden subcommand still parses and still reaches
/// dispatch, which checks the same specification before entering the handler.
/// The help menu and the command refusal therefore use the same applicability
/// rule.
///
/// The shared visual command has a separate `LitehtmlVisualArgs` group. Those
/// options are hidden from sluggrs help and rejected during parsing there, so
/// sluggrs dispatch never needs to receive or interpret them.
///
/// Fails open in every direction. Detection runs before parsing, so it cannot
/// use the CLI, and any failure to detect - no `brokkr.toml`, a malformed one,
/// an unreadable cwd - leaves the full command list visible rather than
/// hiding commands on the strength of a guess. A `brokkr.toml` so broken that
/// the project is unknown must not also cost the user their `--help`.
fn parse_cli(detection: Option<&project::Detection>, raw_argv: &[String]) -> (Cli, cli::CommandId) {
    let project = detection.map(|d| &d.project);
    let mut cmd = <Cli as clap::CommandFactory>::command();
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_owned())
        .collect();

    for name in names {
        let Some(command_id) = cli::CommandId::from_name(&name) else {
            clap::Error::raw(
                clap::error::ErrorKind::InvalidSubcommand,
                "every clap command has an exhaustive command specification",
            )
            .exit();
        };
        let spec = command_id.spec();
        let prefix = spec.help_prefix();
        cmd = cmd.mut_subcommand(&name, |sub| {
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            sub.about(format!("{prefix}{about}"))
                .hide(project.is_some_and(|project| !cli::visible_to(&spec.applies, project)))
        });
    }
    if matches!(project, Some(Project::Sluggrs)) {
        cmd = cmd.mut_subcommand("visual", |visual| {
            visual
                .mut_arg("suite", |arg| arg.hide(true))
                .mut_arg("recapture", |arg| arg.hide(true))
        });
    }

    let (mut cmd, prepared) = if let Some(d) = detection.filter(|d| !d.config.programs.is_empty()) {
        let cmd = cli::run_programs::add_help(cmd, &d.config.programs);
        cli::run_programs::prepare(cmd, raw_argv, &d.config.programs)
    } else {
        (cmd, None)
    };
    let argv = prepared.as_deref().unwrap_or(raw_argv);
    let matches = match cmd.try_get_matches_from_mut(argv.iter().map(String::as_str)) {
        Ok(matches) => matches,
        Err(e) => e.exit(),
    };
    let Some(command_id) = matches
        .subcommand_name()
        .and_then(cli::CommandId::from_name)
    else {
        clap::Error::raw(
            clap::error::ErrorKind::InvalidSubcommand,
            "parsed subcommand is missing from the command specification",
        )
        .exit();
    };
    let cli = match <Cli as clap::FromArgMatches>::from_arg_matches(&matches) {
        Ok(cli) => cli,
        // The matches came from the same derived command, so a conversion
        // failure is a clap-internal contract break, not user error: let clap
        // render and exit exactly as `parse()` would.
        Err(e) => e.exit(),
    };
    if matches!(project, Some(Project::Sluggrs))
        && let Command::Visual(cli::VisualCmd { litehtml, .. }) = &cli.command
        && (litehtml.suite.is_some() || litehtml.recapture)
    {
        let flag = if litehtml.suite.is_some() {
            "--suite"
        } else {
            "--recapture"
        };
        clap::Error::raw(
            clap::error::ErrorKind::UnknownArgument,
            format!("unexpected argument '{flag}' for sluggrs visual tests"),
        )
        .exit();
    }
    (cli, command_id)
}

enum InvocationMode<'a> {
    Harness(test_runner::ShimInvocation<'a>),
    ServeSupervisor(&'a [OsString]),
    EarlyCheck(&'a [OsString]),
    Version,
    Cli,
}

impl<'a> InvocationMode<'a> {
    fn from_argv(argv: &'a [OsString]) -> Self {
        let Some((program, args)) = argv.split_first() else {
            return Self::Cli;
        };
        if Path::new(program)
            .file_name()
            .is_some_and(|name| name == test_runner::RUSTDOC_LINK)
        {
            return Self::Harness(test_runner::ShimInvocation::Rustdoc(args));
        }
        match args {
            [flag, rest @ ..] if flag == test_runner::RUNNER_ARG => {
                Self::Harness(test_runner::ShimInvocation::Harness(rest))
            }
            [flag, rest @ ..] if flag == crate::serve::SUPERVISOR_ARG => {
                Self::ServeSupervisor(rest)
            }
            [flag, rest @ ..] if flag == check_cmd::WORKER_ARG => Self::EarlyCheck(rest),
            [flag] if flag == "--version" || flag == "-V" => Self::Version,
            _ => Self::Cli,
        }
    }
}

/// Clear invocation-specific environment at command startup.
/// Embedded nextest constructs its own listing and test commands. Its Cargo
/// env overlay only sets values, so filtering the snapshot alone would let
/// those commands inherit stale attachment keys. Retire the process scrub
/// when nextest can launch with the filtered environment or remove its keys.
/// The harness shim forwards its own environment to the program Cargo meant
/// to run.
fn shed_inherited_run_env() {
    let first = brokkr_child_env::INSTALL_FIRST_ENV;
    crate::lockfile::set_install_first(std::env::var_os(first).is_some_and(|value| value == "1"));
    for name in brokkr_child_env::INVOCATION_ENV.iter().chain([&first]) {
        // SAFETY: called from `main` before brokkr starts any thread, so no
        // other thread can read or write the environment concurrently.
        unsafe { std::env::remove_var(name) };
    }
}

pub(crate) fn main() {
    crate::shutdown::require_waitable_children();
    let console = ConsoleSession::new();
    let mode = InvocationMode::from_argv(startup::argv());
    if matches!(
        mode,
        InvocationMode::Cli | InvocationMode::Version | InvocationMode::EarlyCheck(_)
    ) {
        shed_inherited_run_env();
    }
    startup::environment();
    match mode {
        InvocationMode::Harness(invocation) => {
            std::process::exit(test_runner::run_harness_shim(invocation));
        }
        InvocationMode::ServeSupervisor(args) => {
            std::process::exit(crate::serve::run_supervisor(&console, args));
        }
        InvocationMode::EarlyCheck(args) => {
            let code = match run_early_check(&console, args) {
                Ok(()) => EXIT_SUCCESS,
                Err(DevError::ExitCode(code)) => code,
                Err(error) => {
                    console.error(&error.to_string());
                    crate::error::EXIT_FAILURE
                }
            };
            std::process::exit(code);
        }
        // The banner skips project detection and history. It warns on a
        // stdout failure without changing its documented exit status.
        InvocationMode::Version => {
            crate::version_cmd::print_version(&console);
            std::process::exit(EXIT_SUCCESS);
        }
        InvocationMode::Cli => run_cli(&console),
    }
}

fn run_cli(console: &ConsoleSession) {
    // The CLI and its history use UTF-8. Validate before any downstream
    // consumer uses the shared text arguments.
    let Some(raw_argv) = startup::cli_argv() else {
        clap::Error::raw(
            clap::error::ErrorKind::InvalidUtf8,
            "command-line arguments must be valid UTF-8",
        )
        .exit();
    };
    let raw_args = raw_argv.get(1..).unwrap_or_default();
    let start = Instant::now();

    // Resolve the project once for help filtering, the toolchain setting, command
    // dispatch and history. Help still fails open on a bad config;
    // the command decides below whether that detection error is fatal.
    // Detection reads the user config, so only run it after validating HOME.
    // Clap can still print help without detection or access to per-user state.
    let home = crate::user_dirs::checked_home();
    // Lead our own process group before spawning children or acquiring the lock.
    shutdown::isolate_process_group();
    let mut skipped_configs = Vec::new();
    let detection = if home.is_ok() {
        project::detect_optional(console, |path, error| skipped_configs.push((path, error)))
    } else {
        Ok(None)
    };
    let (detection, detection_error) = match detection {
        Ok(detection) => (detection, None),
        Err(error) => (None, Some(error)),
    };
    if let Ok(cwd) = startup::cwd() {
        let root = detection.as_ref().map_or(cwd, |d| d.project_root.as_path());
        output::set_path_anchor(cwd, root);
    }
    let (cli, command_id) = parse_cli(detection.as_ref(), raw_argv);
    let invocation = crate::run_invocation::RunInvocation::from_argv(raw_argv.to_vec());
    cli::set_invocation(command_id);
    if command_id.spec().reserves_stdout(&cli.command) {
        console.reserve_stdout();
    }
    for (path, error) in skipped_configs {
        console.startup_warn(&format!(
            "could not inspect {}, skipping it ({error})",
            output::path(&path)
        ));
    }
    if let Err(error) = home {
        let error = match &cli.command {
            Command::Lock(cli::LockCmd {
                action: Some(_), ..
            }) => crate::lock_run::refuse(console, error),
            _ => error,
        };
        ProcessVerdict::from_error(&error).render(console).exit();
        return;
    }
    let audit = match &cli.command {
        Command::Check(check) if check.audit => {
            startup::prepare_audit_environment();
            Some(check)
        }
        _ => None,
    };

    // Keep recovery and inspection independent of history I/O. Lock and
    // bare guard only inspect, and kill's authority is for cancellation and
    // signalling. Guard enrolment and removal are administrative writes.
    // Read-only commands outside these exceptions still record their
    // completion so global history preserves the sequence of commands
    // between measurements.
    let record_history = audit.is_none()
        && !matches!(
            cli.command,
            Command::History(_)
                | Command::CheckHistory(_)
                | Command::Clean(cli::CleanCmd { dry_run: true, .. })
                | Command::Lock(cli::LockCmd { action: None, .. })
                | Command::Kill(_)
                | Command::Guard(cli::GuardCmd {
                    install: false,
                    remove: false,
                })
        );

    // Handlers return errors rather than exiting: all command-owned guards
    // (lock, disabled toolchain, scratch and streams) drop before we record
    // history and choose the process exit, including propagated child codes.
    // A `[cargo_env]` failure some path tolerated still fails the command.
    let result = crate::cargo_env::seal(match (detection_error, audit) {
        (Some(error), _) if !detection_error_is_ignored(command_id, &cli.command) => Err(error),
        // Dispatch's write setup precedes the check handler. Route the
        // audit before that setup so it never creates state or applies policy.
        (_, Some(check)) => run_audit_command(console, check, detection.as_ref()),
        (_, None) => run(console, cli, detection.as_ref(), &invocation),
    });
    let ended_at = record_history.then(SystemTime::now);
    let elapsed_ms = duration_ms(start.elapsed());

    let verdict = ProcessVerdict::from_result(&result);

    if let Some(ended_at) = ended_at {
        history_cmd::record_history(
            console,
            raw_args,
            ended_at,
            elapsed_ms,
            verdict.code(),
            detection.as_ref(),
        );
    }

    // A measured attempt discards its scratch on interrupt under its hold.
    // A sweep here would run after the lock dropped and remove retained
    // hung-test snapshots, failure artefacts and caches.
    verdict.render(console).exit();
}

/// What `run_check` does with the inputs it resolves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckMode {
    Run,
    Audit,
    /// The phases that need no lock, in their own process.
    Early,
}

/// The private process of `check`'s early pass (`check_cmd::preflight`): the
/// fingerprint of the parent's config, then the parent's argv. It never goes
/// through `run_cli`, so it leaves no history, run log or project state.
fn run_early_check(console: &ConsoleSession, args: &[OsString]) -> Result<(), DevError> {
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
    if config_fingerprint(console, detection.as_ref())?.to_string() != *expected {
        return Ok(());
    }
    if let Some(detection) = &detection {
        command_id.spec().require(&detection.project)?;
    }
    check_as(console, check, CheckMode::Early, detection.as_ref())
}

/// Identifies the config a check judges by: everything composed, the user-wide
/// layer included, and the two roots. Both sides run this same executable, so
/// the hash only has to be stable within it.
fn config_fingerprint(
    console: &ConsoleSession,
    detection: Option<&project::Detection>,
) -> Result<u64, DevError> {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    let mut hasher = DefaultHasher::new();
    match detection {
        Some(d) => {
            d.project_root.as_path().hash(&mut hasher);
            d.build_root.as_path().hash(&mut hasher);
            d.config_sources.composed().to_string().hash(&mut hasher);
        }
        None => {
            startup::cwd()?.hash(&mut hasher);
            let user = config::compose::compose_user_only(console)?;
            user.composed().to_string().hash(&mut hasher);
        }
    }
    Ok(hasher.finish())
}

/// What a check can settle before it queues for the lock: a name no entry has,
/// a failure in its first seconds, or a whole textlint selection.
pub(super) fn check_before_lock(
    console: &ConsoleSession,
    check: &cli::CheckCmd,
    detection: Option<&project::Detection>,
    state_root: &project::ProjectRoot,
) -> Result<check_cmd::Next, DevError> {
    if !check.textlint_names.is_empty() || !check.script_names.is_empty() {
        let user;
        let config = match detection {
            Some(d) => &d.config,
            None => {
                user = config::load_user_only(console)?;
                &user
            }
        };
        check_cmd::select_entries(
            &config.textlint,
            &config.script_checks,
            &check.textlint_names,
            &check.script_names,
        )?;
    }
    if !check_cmd::early_pass_applies(check) {
        return Ok(check_cmd::Next::Lock);
    }
    // Dispatch hides brokkr's own state from Git after this point, so until
    // then a scan could judge files the locked run never sees.
    if state_root.state().owes_self_ignore() {
        if !check.textlint_names.is_empty() {
            console.run_msg(
                "brokkr's state is not hidden from Git yet, so the selection waits for the lock",
            );
        }
        return Ok(check_cmd::Next::Lock);
    }
    let (Some(argv), Ok(fingerprint)) =
        (startup::cli_argv(), config_fingerprint(console, detection))
    else {
        return Ok(check_cmd::Next::Lock);
    };
    let no_lints = config::LintsConfig::default();
    let lints = detection.and_then(|d| d.config.lints.as_ref());
    check_cmd::ask_early(
        console,
        check,
        argv,
        fingerprint,
        lints.unwrap_or(&no_lints),
    )
}

fn run_audit_command(
    console: &ConsoleSession,
    check: &cli::CheckCmd,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let spec = cli::CommandId::Check.spec();
    if let Some(detection) = detection {
        spec.require(&detection.project)?;
    }
    check_as(console, check, CheckMode::Audit, detection)
}

fn check_as(
    console: &ConsoleSession,
    check: &cli::CheckCmd,
    mode: CheckMode,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    run_check(
        console,
        &check.features,
        &check.no_default_features,
        &check.package,
        &check.profile,
        &check.gate,
        &check.force_rust,
        &check.json,
        &check.timings,
        &check.commands,
        &check.textlint_names,
        &check.script_names,
        mode,
        &check.args,
        detection,
    )
}

/// Only commands that never read a project config run past a detection error.
/// `Optional` means a command can run when no config file exists; it does not
/// mean a malformed file may be ignored. Otherwise `check` could run without
/// the project's gates and report green. The stack modes that work from
/// recorded state alone (listing, down, member stop) never read it either:
/// a broken config must not strand a running stack.
fn detection_error_is_ignored(id: cli::CommandId, command: &Command) -> bool {
    id.spec().config == cli::ConfigNeed::None
        || matches!(command, Command::Stack(stack) if stack.reads_no_config())
}

pub(super) fn require_detection(
    detection: Option<&project::Detection>,
) -> Result<&project::Detection, DevError> {
    match detection {
        Some(detection) => Ok(detection),
        None => {
            let cwd = startup::cwd().map_err(|e| {
                DevError::Config(format!("cannot determine current directory: {e}"))
            })?;
            Err(DevError::Config(format!(
                "no brokkr.toml found in {} or its parent directory",
                output::path(cwd)
            )))
        }
    }
}

/// Reading the docs must work in a tree brokkr knows nothing about, so a
/// missing or malformed config lists the project-agnostic topics. No lock:
/// this reads compiled-in strings and touches nothing on disk.
pub(super) fn run_man(
    console: &ConsoleSession,
    topic: Option<&str>,
    sections: &[String],
    full: bool,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let project = detection.map(|d| d.project.clone());
    man::run(console, topic, sections, full, project)
}

/// Like `run`, `install` builds the code tree (cwd), riding the same lock +
/// toolchain-disable window. The session-workflow closer: install the
/// workspace's bins without reaching for raw cargo. Dispatch has already held
/// the plan to the checkout found after the lock wait
/// (`project::verify_install_config`), before it applied the tree policy.
pub(super) fn run_install(
    console: &ConsoleSession,
    choice: Option<crate::build::RustProfile>,
    unlocked: bool,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let (bin_cfg, build_root) = match detection {
        Some(d) => (d.config.bin.as_ref(), d.build_root.as_path().to_path_buf()),
        None => (None, startup::cwd()?.to_path_buf()),
    };
    let steps = detection.map(|d| crate::install_step::Steps {
        steps: &d.config.install_steps,
        project: d.project.name(),
        project_root: d.project_root.as_path(),
    });
    let lock = context::reenter_command_lock(console)?;
    runnables::cmd_install(
        console,
        &build_root,
        bin_cfg,
        steps,
        choice,
        unlocked,
        &lock,
    )
}

/// `wc` lists source files in the code tree (cwd).
pub(super) fn run_wc(
    console: &ConsoleSession,
    threshold: usize,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    match detection {
        Some(d) => wc::run(console, d.build_root.as_path(), threshold),
        None => wc::run(console, startup::cwd()?, threshold),
    }
}

/// Launch a named command at the project root, or build and run a Cargo
/// target from the invocation's build root or a worktree.
pub(super) fn run_program(
    console: &ConsoleSession,
    lock: &LockGuard,
    request: RunRequest<'_>,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let request = match request {
        RunRequest::Cargo(request) => request,
        RunRequest::Command { name, argv, args } => {
            let project = require_detection(detection)?;
            runnables::warn_shadowed_bin(console, project.build_root.as_path(), name);
            return runnables::cmd_run_command(
                console,
                name,
                argv,
                &args,
                project.project_root.as_path(),
                lock,
            );
        }
    };
    if let Some(alias) = request.alias {
        let project = require_detection(detection)?;
        runnables::warn_shadowed_bin(console, project.build_root.as_path(), alias);
    }

    let fallback = project::detect_roots()?;
    let trees = ProgramTrees::resolve(detection, &fallback);
    if request.peers.is_empty() {
        // Plain and commit-only runs let Cargo hand off the executable.
        // Its launching cargo run can rebuild or recreate the uplifted file.
        return trees.with_root(console, request.commit, |root| {
            runnables::cmd_run(
                console,
                root.as_path(),
                trees.live.as_path(),
                trees.bin,
                request.target,
                request.profile,
                &request.build,
                &request.args,
                lock,
            )
        });
    }

    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    trees.with_build_roots(
        console,
        request.commit,
        request.peers.first(),
        |outer_root, peer_root| run_with(console, lock, &trees, &request, outer_root, peer_root),
    )
}

fn run_with(
    console: &ConsoleSession,
    lock: &LockGuard,
    trees: &ProgramTrees<'_>,
    request: &CargoRun<'_>,
    outer_root: &project::BuildRoot,
    peer_root: Option<&project::BuildRoot>,
) -> Result<(), DevError> {
    // Keep the configured output layout and build order. Cargo can reuse
    // one uplift path for different recipes, so a later probe can refuse
    // after a collision.
    let peers = request
        .peers
        .iter()
        .map(|peer| {
            trees.build_peer(
                console,
                lock,
                peer_root.map(project::BuildRoot::as_path),
                peer,
                request.profile.clone(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let outer = trees.build_probed(
        console,
        lock,
        outer_root.as_path(),
        request.target,
        request.profile.clone(),
        &request.build,
    )?;
    match outer {
        Some(outer) => runnables::cmd_run_built(
            console,
            peers,
            outer,
            trees.live.as_path(),
            &request.args,
            lock,
        ),
        None => Ok(()),
    }
}

/// Serve a command program: nothing to build, so resolve its executable now,
/// as `run` would find it from the project root, and hand it to the
/// supervisor with the invoking environment.
fn serve_command(
    console: &ConsoleSession,
    req: &ServeRequest<'_>,
    name: &str,
    argv: &[String],
    args: &[String],
) -> Result<(), DevError> {
    let served = req.name.unwrap_or(name);
    crate::serve::preflight_start(Some(served))?;
    let project = require_detection(req.detection)?;
    crate::stack::ownership::admit(project.project_root.as_path(), served, None)?;
    runnables::warn_shadowed_bin(console, project.build_root.as_path(), name);
    let Some((exe, fixed)) = argv.split_first() else {
        return Err(DevError::Internal(
            "configured command has no executable".into(),
        ));
    };
    let root = project.project_root.as_path();
    let exe = crate::process::spawn::lookup_executable(exe, root, crate::startup::lookup_path())
        .map_err(|why| DevError::Refused(format!("program '{name}': {why}")))?;
    let exe = std::path::absolute(exe)?;
    let args: Vec<String> = fixed.iter().chain(args).cloned().collect();
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    crate::serve::start(
        console,
        crate::serve::StartRequest {
            project: project.project.name(),
            configured: true,
            root: project.project_root.as_path(),
            cwd: root,
            name: Some(served),
            program: crate::serve::Launch::Command {
                exe,
                env: crate::launch::probed::FrozenEnv::inherited(),
            },
            with: Vec::new(),
            worktrees: Vec::new(),
            args: crate::serve::Args::Literal(&args),
            grace: req.grace,
            kill_mode: req.kill_mode,
            env_excluded: std::collections::BTreeSet::new(),
            supervisor_env_removed: std::collections::BTreeSet::new(),
            ready: req.ready,
            ready_timeout: req.ready_timeout,
            stack: None,
        },
    )
}

/// `brokkr serve TARGET`: what dispatch parsed.
pub(super) struct ServeRequest<'a> {
    /// The resolved server: a configured program or a bin or example target.
    pub(super) program: RunRequest<'a>,
    pub(super) name: Option<&'a str>,
    pub(super) ready: Option<&'a str>,
    pub(super) ready_timeout: std::time::Duration,
    pub(super) grace: std::time::Duration,
    pub(super) kill_mode: crate::serve::KillMode,
    pub(super) detection: Option<&'a project::Detection>,
}

/// Build and probe the server and any peer under the dispatch hold, then
/// hand their snapshots and recorded environments to the serve supervisor.
pub(super) fn run_serve(
    console: &ConsoleSession,
    lock: &LockGuard,
    req: &ServeRequest<'_>,
) -> Result<(), DevError> {
    let request = match &req.program {
        RunRequest::Cargo(cargo) => cargo,
        RunRequest::Command { name, argv, args } => {
            return serve_command(console, req, name, argv, args);
        }
    };
    let with = match request.peers.as_slice() {
        [] => None,
        [peer] => Some(peer),
        _ => {
            return Err(DevError::Refused(format!(
                "program '{}' declares {} with targets; serve takes one",
                request.alias.unwrap_or_default(),
                request.peers.len()
            )));
        }
    };
    // A configured program serves under its own name unless --name says otherwise.
    let name = req.name.or(request.alias);
    crate::serve::preflight_start(name)?;
    if let Some(alias) = request.alias {
        let project = require_detection(req.detection)?;
        runnables::warn_shadowed_bin(console, project.build_root.as_path(), alias);
    }
    let fallback = project::detect_roots()?;
    let trees = ProgramTrees::resolve(req.detection, &fallback);
    // Before building, when the name is known; `serve::prepare` repeats it
    // with the final name.
    if let Some(name) = name {
        crate::stack::ownership::admit(trees.state.as_path(), name, None)?;
    }
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    trees.with_build_roots(console, request.commit, with, |outer_root, peer_root| {
        let with = with
            .map(|with| {
                trees.build_peer(
                    console,
                    lock,
                    peer_root.map(project::BuildRoot::as_path),
                    with,
                    request.profile.clone(),
                )
            })
            .transpose()?;
        let program = trees
            .build_probed(
                console,
                lock,
                outer_root.as_path(),
                request.target,
                request.profile.clone(),
                &request.build,
            )?
            .ok_or_else(|| DevError::Internal("serve did not resolve its target".into()))?;
        let with = with
            .map(|pending| pending.probe(console, lock))
            .transpose()?;
        let program = program.probe(console, lock)?;
        let project = trees.project.map_or("brokkr", Project::name);
        // The slots admission chose, held off removal for the generation's
        // life, not only while these roots are active.
        let mut worktrees: Vec<std::path::PathBuf> = Vec::new();
        for slot in std::iter::once(outer_root)
            .chain(peer_root)
            .filter_map(project::BuildRoot::worktree_slot)
        {
            if !worktrees.iter().any(|known| known == slot) {
                worktrees.push(slot.to_owned());
            }
        }
        crate::serve::start(
            console,
            crate::serve::StartRequest {
                project,
                configured: req.detection.is_some(),
                root: trees.state.as_path(),
                cwd: trees.live.as_path(),
                name,
                program: crate::serve::Launch::Built(program),
                with: with.into_iter().collect(),
                worktrees,
                args: crate::serve::Args::Literal(&request.args),
                grace: req.grace,
                kill_mode: req.kill_mode,
                env_excluded: std::collections::BTreeSet::new(),
                supervisor_env_removed: std::collections::BTreeSet::new(),
                ready: req.ready,
                ready_timeout: req.ready_timeout,
                stack: None,
            },
        )
    })
}

/// Both build roots stay active until both probes finish. Two refs naming
/// the same commit share one worktree activation. Worktree activation alone
/// cannot isolate recipes that Cargo resolves to the same output layout.
struct ProgramTrees<'a> {
    project: Option<&'a Project>,
    bin: Option<&'a config::BinConfig>,
    state: &'a project::ProjectRoot,
    live: &'a project::BuildRoot,
    tree: crate::tree_policy::TreePolicy,
    config: Option<&'a config::DevConfig>,
}

impl<'a> ProgramTrees<'a> {
    fn resolve(
        detection: Option<&'a project::Detection>,
        fallback: &'a (project::ProjectRoot, project::BuildRoot),
    ) -> Self {
        match detection {
            Some(d) => Self {
                project: Some(&d.project),
                bin: d.config.bin.as_ref(),
                state: &d.project_root,
                live: &d.build_root,
                tree: crate::tree_policy::TreePolicy::of(&d.config),
                config: Some(&d.config),
            },
            None => Self {
                project: None,
                bin: None,
                state: &fallback.0,
                live: &fallback.1,
                tree: crate::tree_policy::TreePolicy::default(),
                config: None,
            },
        }
    }

    fn with_root<T>(
        &self,
        console: &ConsoleSession,
        commit: Option<&str>,
        f: impl FnOnce(&project::BuildRoot) -> Result<T, DevError>,
    ) -> Result<T, DevError> {
        let Some(commit) = commit else {
            return f(self.live);
        };
        let keep = self
            .config
            .map(context::worktree_keep)
            .transpose()?
            .unwrap_or(crate::worktree_record::DEFAULT_KEEP);
        context::with_worktree(
            console,
            self.project,
            self.state,
            self.live,
            Some(commit),
            false,
            &self.tree,
            keep,
            None,
            f,
        )
    }

    fn with_build_roots(
        &self,
        console: &ConsoleSession,
        outer: Option<&str>,
        peer: Option<&WithTarget<'_>>,
        f: impl FnOnce(&project::BuildRoot, Option<&project::BuildRoot>) -> Result<(), DevError>,
    ) -> Result<(), DevError> {
        let Some(peer) = peer else {
            return self.with_root(console, outer, |root| f(root, None));
        };
        let resolve = |commit: Option<&str>| {
            commit
                .map(|r| crate::git::resolve_commit(console, self.live.as_path(), r))
                .transpose()
        };
        let (peer_commit, outer_commit) = (resolve(peer.commit)?, resolve(outer)?);
        self.with_root(
            console,
            peer_commit.as_ref().map(crate::git::Commit::as_str),
            |peer_root| {
                if peer_commit == outer_commit {
                    return f(peer_root, Some(peer_root));
                }
                self.with_root(
                    console,
                    outer_commit.as_ref().map(crate::git::Commit::as_str),
                    |outer_root| f(outer_root, Some(peer_root)),
                )
            },
        )
    }

    fn build_probed(
        &self,
        console: &ConsoleSession,
        lock: &LockGuard,
        root: &std::path::Path,
        name: runnables::TargetName<'_>,
        choice: Option<crate::build::RustProfile>,
        feat: &runnables::BuildArgs,
    ) -> Result<Option<runnables::PendingLaunch>, DevError> {
        runnables::cmd_build_probed(
            console,
            lock,
            root,
            &self.state.state().artifacts_dir(),
            self.bin,
            name,
            choice,
            feat,
        )
    }

    fn build_peer(
        &self,
        console: &ConsoleSession,
        lock: &LockGuard,
        root: Option<&std::path::Path>,
        with: &WithTarget<'_>,
        choice: Option<crate::build::RustProfile>,
    ) -> Result<runnables::PendingLaunch, DevError> {
        let root =
            root.ok_or_else(|| DevError::Internal("a peer must have a build root".into()))?;
        self.build_probed(
            console,
            lock,
            root,
            runnables::TargetName::Named(Some(with.name)),
            choice,
            &with.feat,
        )?
        .ok_or_else(|| DevError::Internal("the launch did not resolve its peer target".into()))
    }
}

/// `run --with TARGET`: the second target, built as `brokkr build` builds it,
/// with its own commit and features and the program's profile.
pub(super) struct WithTarget<'a> {
    pub(super) name: &'a str,
    pub(super) commit: Option<&'a str>,
    pub(super) feat: runnables::BuildArgs,
}

impl<'a> WithTarget<'a> {
    pub(super) fn new(name: &'a str, flags: &'a cli::ProgramArgs) -> Self {
        Self {
            name,
            commit: flags.with_commit.as_deref(),
            feat: runnables::BuildArgs {
                features: flags.with_features.clone(),
                rustflags: Vec::new(),
                all: flags.with_all_features,
                no_default: flags.with_no_default_features,
            },
        }
    }
}

/// `build` builds the code tree (cwd), or a `--commit` worktree of it, and
/// prints the snapshot's path as its only stdout record (startup reserved stdout
/// for it). The snapshot store is the project's own `.brokkr/artifacts`
/// whichever tree was built, so `brokkr clean` finds every snapshot.
pub(super) fn run_build(
    console: &ConsoleSession,
    name: Option<&str>,
    choice: Option<crate::build::RustProfile>,
    feat: &runnables::BuildArgs,
    commit: Option<&str>,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let path = build_snapshot(console, name, choice, feat, commit, detection)?;
    console.try_path_stdout(&path)?;
    Ok(())
}

/// `build`'s work without the stdout record: build the live tree or a
/// `--commit` worktree and return the snapshot's path.
fn build_snapshot(
    console: &ConsoleSession,
    name: Option<&str>,
    choice: Option<crate::build::RustProfile>,
    feat: &runnables::BuildArgs,
    commit: Option<&str>,
    detection: Option<&project::Detection>,
) -> Result<std::path::PathBuf, DevError> {
    let fallback_roots = project::detect_roots()?;
    let (project, bin_cfg, project_root, build_root, tree, keep) = match detection {
        Some(d) => (
            Some(&d.project),
            d.config.bin.as_ref(),
            &d.project_root,
            &d.build_root,
            crate::tree_policy::TreePolicy::of(&d.config),
            context::worktree_keep(&d.config)?,
        ),
        None => (
            None,
            None,
            &fallback_roots.0,
            &fallback_roots.1,
            crate::tree_policy::TreePolicy::default(),
            crate::worktree_record::DEFAULT_KEEP,
        ),
    };
    let store = crate::clean::layout::ProjectState::new(project_root.as_path()).artifacts_dir();
    match commit {
        None => {
            let lock = context::reenter_command_lock(console)?;
            runnables::cmd_build(
                console,
                &lock,
                build_root.as_path(),
                &store,
                bin_cfg,
                name,
                choice,
                feat,
            )
        }
        Some(commit) => context::with_worktree(
            console,
            project,
            project_root,
            build_root,
            Some(commit),
            false,
            &tree,
            keep,
            None,
            |wt| {
                let lock = context::reenter_command_lock(console)?;
                runnables::cmd_build(
                    console,
                    &lock,
                    wt.as_path(),
                    &store,
                    bin_cfg,
                    name,
                    choice,
                    feat,
                )
            },
        ),
    }
}

/// `check` builds, scans, and diffs the code tree, so it anchors on the build
/// root (cwd). The config values it uses (`[[check]]` sweeps, dependency rules,
/// gremlin excludes) come from wherever brokkr.toml was found, in cwd or one
/// level up; the no-config path still composes the user-wide rules on their
/// own.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(super) fn run_check(
    console: &ConsoleSession,
    features: &[String],
    no_default_features: &bool,
    package: &[String],
    profile: &Option<String>,
    gate: &bool,
    force_rust: &bool,
    json: &bool,
    timings: &bool,
    commands: &bool,
    textlint_names: &[String],
    script_names: &[String],
    mode: CheckMode,
    args: &[String],
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let no_config_roots = project::detect_roots()?;
    let user_config = if detection.is_none() {
        Some(config::load_user_only(console)?)
    } else {
        None
    };
    let project = detection.map(|d| d.project.clone());
    let (
        check_entries,
        lint_sweeps,
        dependency_rules,
        quarantine,
        test_cfg,
        gated,
        gremlins_cfg,
        header_cfg,
        textlint_rules,
        script_checks,
        manifest_cfg,
        benches,
        rustdoc_cfg,
        clippy_cfg,
    ) = if let Some(d) = detection {
        (
            d.config.check.as_slice(),
            d.config.lint_sweeps.as_slice(),
            d.config.dependency_rules.as_slice(),
            d.config.quarantine.as_slice(),
            d.config.test.as_ref(),
            check_cmd::GatedPhases {
                member_check: d.config.member_check.as_ref(),
                fixture_lints: d.config.fixture_lints.as_slice(),
            },
            d.config.gremlins.as_ref(),
            d.config.header.as_ref(),
            d.config.textlint.as_slice(),
            d.config.script_checks.as_slice(),
            d.config.manifest.as_ref(),
            check_cmd::Benches {
                benches: &d.config.benches,
                registry: d.config.bench_registry.as_ref(),
                tests: d.config.bench_tests.as_deref(),
                composed: Some(d.config_sources.composed()),
                project_root: d.project_root.as_path(),
                library: d.config.bench_lib.as_deref(),
            },
            d.config.rustdoc.as_ref(),
            d.config.lints.as_ref(),
        )
    } else {
        // No project config, but the user-wide layer applies to any tree
        // brokkr checks. A repo without brokkr.toml is exactly where a
        // personal convention may be the only rule in force.
        let Some(user) = user_config.as_ref() else {
            return Err(DevError::Internal(
                "the unconfigured branch loaded user config".to_owned(),
            ));
        };
        (
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            None,
            check_cmd::GatedPhases::default(),
            None,
            None,
            user.textlint.as_slice(),
            user.script_checks.as_slice(),
            None,
            check_cmd::Benches {
                benches: &user.benches,
                registry: user.bench_registry.as_ref(),
                tests: user.bench_tests.as_deref(),
                composed: None,
                project_root: no_config_roots.0.as_path(),
                library: None,
            },
            None,
            None,
        )
    };
    // cargo/git run in the code tree; check's `.brokkr` state anchors to
    // the config dir. They differ under the one-level-up layout.
    let (project_root, state_root) = match detection {
        Some(d) => (d.build_root.as_path(), d.project_root.as_path()),
        None => (no_config_roots.1.as_path(), no_config_roots.0.as_path()),
    };
    // The `[lints]` config, loaded once; a tree without one allows nothing.
    let no_lints = config::LintsConfig::default();
    let lints = clippy_cfg.unwrap_or(&no_lints);
    if mode != CheckMode::Run {
        let policy = detection.map_or_else(crate::tree_policy::TreePolicy::default, |d| {
            crate::tree_policy::TreePolicy::of(&d.config)
        });
        if mode == CheckMode::Early {
            let block = match policy.audit_probe_block(project_root) {
                Ok(why) => why.map(str::to_owned),
                Err(error) => Some(error.to_string()),
            };
            if let Some(why) = block {
                crate::process::early::block_cargo(why);
            }
            if !textlint_names.is_empty() {
                return check_cmd::run_early_selection(
                    console,
                    project_root,
                    textlint_rules,
                    textlint_names,
                );
            }
        }
        let plan = check_cmd::PlanInputs {
            project_root,
            check_entries,
            lint_sweeps,
            quarantine,
            test_cfg,
            gated,
            script_checks,
            rustdoc_configured: rustdoc_cfg.is_some(),
            features,
            no_default_features: *no_default_features,
            packages: package,
            profile_name: profile.as_deref(),
            gate: *gate,
            force_rust: *force_rust,
            extra_args: args,
        };
        if mode == CheckMode::Early {
            return check_cmd::run_early(
                console,
                &check_cmd::EarlyInputs {
                    plan,
                    gremlins_cfg,
                    header_cfg,
                    textlint_rules,
                    manifest_cfg,
                    dependency_rules,
                    tree_edits_owed: super::dispatch::cargo_tree_needs_lock(project_root, &policy),
                },
            );
        }
        return check_cmd::cmd_check_audit(
            console,
            &plan,
            &check_cmd::AuditInputs {
                gremlins_cfg,
                header_cfg,
                textlint_rules,
                manifest_cfg,
                benches,
                dependency_rules,
                lints,
                tree_policy: &policy,
            },
        );
    }
    let _lock = context::reenter_command_lock(console)?;
    // Charge the whole-run ceiling after the lock wait. Disarm it before
    // releasing the hold that owns the tree policy.
    let _ceiling = check_cmd::CheckWatchdog::arm(console, check_cmd::CHECK_CEILING)?;
    if !textlint_names.is_empty() || !script_names.is_empty() {
        return check_cmd::cmd_check_selected(
            console,
            project_root,
            state_root,
            textlint_rules,
            script_checks,
            textlint_names,
            script_names,
        );
    }
    check_cmd::cmd_check(
        console,
        project,
        project_root,
        state_root,
        test_cfg
            .and_then(|config| config.check_runtime)
            .unwrap_or_default(),
        check_entries,
        lint_sweeps,
        dependency_rules,
        quarantine,
        test_cfg,
        gated,
        gremlins_cfg,
        header_cfg,
        textlint_rules,
        script_checks,
        manifest_cfg,
        benches,
        rustdoc_cfg,
        lints,
        features,
        *no_default_features,
        package,
        profile.as_deref(),
        *gate,
        *force_rust,
        *json,
        *timings,
        *commands,
        args,
    )
}

/// Like `check`, `clippy` builds the code tree (cwd), reading `[[check]]`
/// env/features from wherever brokkr.toml was found. The disable dir armed in
/// `run` activates when `acquire_cmd_lock_opt` takes the global lock below, so
/// the clippy build honours pin-suppression. Detection is optional - `clippy`
/// runs in any Rust+git repo with no config.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_clippy(
    console: &ConsoleSession,
    package: &[String],
    all_features: &bool,
    features: &[String],
    no_default_features: &bool,
    sweep: &Option<String>,
    env: &[String],
    lib: &bool,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let no_config_roots = project::detect_roots()?;
    let (check_entries, lint_sweeps, clippy_cfg, project_root) = match detection {
        Some(d) => (
            d.config.check.as_slice(),
            d.config.lint_sweeps.as_slice(),
            d.config.lints.as_ref(),
            d.build_root.as_path(),
        ),
        None => (&[][..], &[][..], None, no_config_roots.1.as_path()),
    };
    let env_overrides = parse_env_overrides(env)?;
    let _lock = context::reenter_command_lock(console)?;
    let no_lints = config::LintsConfig::default();
    check_cmd::cmd_clippy(
        console,
        project_root,
        check_entries,
        lint_sweeps,
        package,
        *all_features,
        features,
        *no_default_features,
        sweep.as_deref(),
        *lib,
        &env_overrides,
        clippy_cfg.unwrap_or(&no_lints),
    )
}

/// `deps` audits the code tree's Cargo.lock / metadata (cwd). It shells out to
/// `cargo metadata` and `ccu`/`rustc`, all rustup-mediated, so it must take the
/// global lock like the other build paths: the lock is what activates the armed
/// toolchain-disable, moving a foreign checkout's uninstalled pin aside for the
/// window these tools run in.
pub(super) fn run_deps(
    console: &ConsoleSession,
    json: bool,
    no_fail: bool,
    focus: Option<String>,
    detection: Option<&project::Detection>,
) -> Result<(), DevError> {
    let (project_root, workspace_dep_ignore) = match detection {
        Some(d) => (
            d.build_root.as_path().to_path_buf(),
            d.config
                .deps
                .as_ref()
                .map(|c| c.workspace_dep_ignore.clone())
                .unwrap_or_default(),
        ),
        None => (startup::cwd()?.to_path_buf(), Vec::new()),
    };
    let _lock = context::reenter_command_lock(console)?;
    deps::run(
        console,
        &project_root,
        &deps::DepsArgs {
            json,
            no_fail,
            focus,
            workspace_dep_ignore,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn retired_section_preserves_reserved_stdout() {
        const CHILD: &str = "BROKKR_TEST_RETIRED_SECTION";
        if std::env::var_os(CHILD).is_some() {
            let console = ConsoleSession::new();
            let detection = project::detect_optional(&console, |_, error| panic!("{error}"))
                .unwrap()
                .unwrap();
            let argv = ["brokkr", "lock", "--json"].map(String::from);
            let (cli, id) = parse_cli(Some(&detection), &argv);
            assert!(id.spec().reserves_stdout(&cli.command));
            console.reserve_stdout();
            return;
        }

        let root = crate::test_scratch::SCRATCH.dir("bootstrap", "retired_section");
        std::fs::write(root.join("brokkr.toml"), "project = 'piners'\n[piners]\n").unwrap();
        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["retired_section_preserves_reserved_stdout", "--nocapture"])
            .current_dir(&root)
            .env("HOME", &root)
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&captured.stdout);
        let stderr = String::from_utf8_lossy(&captured.stderr);
        assert!(captured.status.success(), "{stdout} {stderr}");
        assert!(!stdout.contains("[piners]"), "{stdout}");
        assert!(stderr.contains("[piners] is retired"), "{stderr}");
    }

    #[test]
    fn data_commands_reserve_stdout() {
        for (args, reserved) in [
            (&["env"][..], true),
            (&["history"][..], true),
            (&["results"][..], true),
            (&["results", "abc", "--json"][..], true),
            (&["outline", "input.html"][..], true),
            (&["sidecar", "abc"][..], true),
            (&["sidecar", "abc", "--human"][..], true),
            (&["sidecar", "--compare", "abc", "def"][..], true),
            (&["deps", "--json"][..], true),
            (&["deps", "pkg", "--json"][..], true),
            (&["deps"][..], false),
            (&["deps", "pkg"][..], false),
            (&["install", "--names"][..], true),
            (&["install"][..], false),
            (&["lock"][..], false),
            (&["lock", "--json"][..], true),
            (&["lock", "run", "--", "sh", "-c", "true"][..], true),
        ] {
            let parsed = Cli::try_parse_from(["brokkr"].into_iter().chain(args.iter().copied()));
            let id = cli::CommandId::from_name(args[0]);
            assert!(matches!((parsed, id), (Ok(cli), Some(id))
                if id.spec().reserves_stdout(&cli.command) == reserved));
        }
    }
}
