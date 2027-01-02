//! Top-level and project command dispatch.

use super::bootstrap::{
    ServeRequest, require_detection, run_build, run_clippy, run_deps, run_install, run_man,
    run_program, run_serve, run_wc,
};
use super::check::{CheckConfig, CheckMode, check_before_lock, run_check, run_package_tests};
use super::run_programs::RunRequest;
use crate::bench::runner::{BenchArgs, Request as BenchRequest};
use crate::check_cmd::Next;
use crate::clean::CleanOpts;
use crate::clean::{cargo_clean_package, cmd_clean};
use crate::cli::{Cli, Command};
use crate::command_args::profile_choice;
use crate::config::project_config::ProjectConfig;
use crate::env::cmd_env;
use crate::error::{DevError, ProcessVerdict};
use crate::fmt_cmd::cmd_fmt;
use crate::lock_cmd::{cmd_kill, cmd_lock};
use crate::output::ConsoleSession;
use crate::project::Project;
use crate::request::{ResultsQuery, SidecarQuery};
use crate::visual_approve_cmd::cmd_approve;
use crate::{
    cli, context, crit_cmd, history_cmd, litehtml, lockfile, output, project, results_cmd,
    runnables, sidecar_cmd, sluggrs, test_cmd,
};

#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
pub(super) fn run(
    console: &ConsoleSession,
    cli: Cli,
    detection: Option<&project::Detection>,
    invocation: &crate::run_invocation::RunInvocation,
) -> Result<(), DevError> {
    let spec = cli::invocation()?.spec();
    if spec.config == cli::ConfigNeed::Required {
        spec.require(&require_detection(detection)?.project)?;
    } else if let Some(detection) = detection {
        spec.require(&detection.project)?;
    }
    validate_before_dispatch(&cli.command)?;
    if let Command::Stack(stack) = &cli.command {
        // Listing, down, member stop and forget act on recorded state alone: no
        // state root, project state, lock or log, so a deleted checkout or
        // a broken config cannot strand a stack.
        if stack.reads_no_config() {
            return crate::stack::cli::run_unlocked(console, stack, detection);
        }
        require_detection(detection)?;
    }
    // Takes the lock itself: its command is no project's, so none of the
    // project state, run log or tree policy below applies.
    if let Command::Lock(cli::LockCmd {
        action: Some(cli::LockAction::Run(command)),
        ..
    }) = &cli.command
    {
        return crate::lock_run::cmd_lock_run(console, &command.argv, detection);
    }
    // Before project state, the run log, the lock or tree policy, so none of
    // them can mask the refusal and the empty listing needs no Cargo metadata.
    if let Some(answer) = install_opt_out(&cli.command, detection.map(|d| &d.config)) {
        return answer;
    }
    let run = resolve_start(console, &cli.command, detection)?;
    // Resolve the mode before any project state or lock is created.
    let bench_args = match &cli.command {
        Command::Bench(command) => Some(BenchArgs::from(command)),
        _ => None,
    };
    let bench = bench_args
        .as_ref()
        .map(|args| args.request(&require_detection(detection)?.config.benches))
        .transpose()?;
    // Without a project env only probes the host. It needs no local state or log.
    let reads_only = (detection.is_none() && matches!(cli.command, Command::Env(_)))
        || bench.as_ref().map_or_else(
            || cli::CommandSpec::reads_only(&cli.command),
            BenchRequest::reads_only,
        );
    let fallback_roots = if detection.is_none() && spec.config != cli::ConfigNeed::None {
        Some(project::unconfigured_roots()?)
    } else {
        None
    };
    let roots = detection
        .map(|d| (&d.project_root, &d.build_root))
        .or_else(|| fallback_roots.as_ref().map(|(state, build)| (state, build)));
    let state_root = roots.map(|(state, _)| state);
    let project = detection.map(|d| d.project.clone());
    // Before project state and the run log: a check that ends here leaves
    // neither. The locked run below gets this same config.
    let check_config = match &cli.command {
        Command::Check(_) => Some(CheckConfig::resolve(
            console,
            detection,
            fallback_roots.as_ref(),
        )?),
        _ => None,
    };
    let scans = if let (Command::Check(check), Some(config)) = (&cli.command, &check_config) {
        match check_before_lock(console, check, config.inputs())? {
            Next::Done => return Ok(()),
            Next::Lock => None,
            Next::Verify(scans) => Some(scans),
        }
    } else {
        None
    };
    let graph = matches!(&cli.command, Command::Check(check) if check.graph);
    let inspecting = graph || matches!(&cli.command, Command::Profiling(_));
    let inspects = cli::CommandSpec::inspects_own_files(&cli.command);
    if !inspecting && !inspects && spec.initializes_project_state(&cli.command, reads_only) {
        init_project_state(console, state_root.map(project::ProjectRoot::as_path));
    }
    let lock_policy = spec.lock_for(reads_only);
    // Dispatch owns the reservation through handler and lock cleanup. The first
    // fresh hold that carries this reservation opens and prunes the log.
    let run_log = match spec.run_log_for(reads_only || inspects || inspecting) {
        Some(kind) => {
            let Some(root) = state_root else {
                return Err(DevError::Internal(
                    "logging commands resolve a state root".to_owned(),
                ));
            };
            Some(crate::run_log::RunLog::reserve(
                console,
                root.as_path(),
                kind,
            ))
        }
        None => None,
    };
    // Their output is all brokkr's own and their result is a verdict on the
    // tree. The other commands have effects or data each caller asked for.
    let shared = detection
        .filter(|_| !inspecting)
        .filter(|_| {
            matches!(
                &cli.command,
                Command::Check(_) | Command::Clippy(_) | Command::Test(_)
            )
        })
        .and_then(|detection| lockfile::share::SharedRun::capture(console, detection));
    let mut lock = match lock_policy {
        cli::LockPolicy::None => None,
        cli::LockPolicy::Blocking(_) => {
            let Some((project_root, build_root)) = roots else {
                return Err(DevError::Internal(
                    "locking commands resolve their roots".to_owned(),
                ));
            };
            let ctx = lockfile::LockContext {
                project: project.as_ref().map(Project::name),
                command: cli::invocation()?,
                project_root,
                build_root,
                // Activated explicitly below, so it can be skipped for
                // worktree commands and tracked on the hold.
                tree: None,
                run_log: run_log.as_ref(),
                share: shared.as_ref(),
            };
            // A failed acquisition has no result to share, and its enlisted
            // waiters must not look served.
            let acquired = lockfile::acquire_for_command(console, &ctx)
                .inspect_err(|_| drop(console.take_transcript()))?;
            match acquired {
                lockfile::Acquired::Held(guard) => Some(guard),
                lockfile::Acquired::Delivered(verdict) => {
                    crate::recording::fact("shared", || serde_json::Value::Null);
                    return verdict.replay(console);
                }
            }
        }
    };
    // What fails under the hold before the handler is a result like the
    // handler's own, so identical commands need not repeat it.
    let share_failure = |error: &DevError| {
        if let Some(shared) = &shared {
            shared.commit(console, &ProcessVerdict::from_error(error));
        }
    };
    // A fresh hold's maintenance phase, before the command does anything:
    // what killed brokkr commands left goes now, and nothing this one makes
    // can be swept.
    let upkeep = crate::recording::span("maintenance");
    let maintenance = lock
        .as_mut()
        .filter(|_| !inspecting)
        .and_then(lockfile::LockGuard::take_maintenance)
        .map(|phase| {
            crate::maintenance::run(
                console,
                phase,
                state_root.map(project::ProjectRoot::as_path),
                matches!(&cli.command, Command::Clean(_)),
            )
        })
        .transpose()
        .inspect_err(share_failure)?
        .unwrap_or_default();
    drop(upkeep);
    // Another checkout can be in place once the lock wait ends. Nothing below
    // may act on the plan read before it: the tree policy already edits the
    // checkout, and install stamps and publishes from it.
    if lock.is_some()
        && matches!(
            &cli.command,
            Command::Install(cli::InstallCmd { names: false, .. })
        )
    {
        project::verify_install_config(
            crate::startup::cwd()?,
            detection.map(|d| (d.project_root.as_path(), &d.config_sources)),
        )?;
    }
    // Carry the tree even with an inactive policy, or with no config at all,
    // so activation can recover interrupted edits: the config that asked for
    // them can be gone. Read-only modes only carry it when a Cargo query needs
    // a conditional hold.
    let conditional = cli::CommandSpec::uses_conditional_tree_lock(&cli.command);
    let policy = detection
        .map(|d| crate::tree_policy::TreePolicy::of(&d.config))
        .unwrap_or_default();
    let tree = roots
        .filter(|_| !reads_only || conditional)
        .map(|(_, build)| (build.as_path().to_path_buf(), policy.clone()));
    let needs_tree_lock = conditional
        && tree
            .as_ref()
            .is_some_and(|(dir, policy)| cargo_tree_needs_lock(dir, policy));
    context::set_configured_tree(tree.filter(|_| !reads_only || needs_tree_lock));
    let historical = match &run {
        Some(run) => run.uses_worktree_only(),
        None => spec.uses_worktree(&cli.command)?,
    };
    if let Some(lock) = &lock
        && !inspecting
        && !historical
        && let Some((_, build)) = roots
    {
        // Before the edit. The one Cargo query this can make is from inside a
        // worktree slot, and it runs in the checkout the slot was cut from,
        // which the edit below doesn't touch in either order.
        crate::stray::reap_after_lock(console, build.as_path(), lock)?;
    }
    // The edit borrows the hold, so it is undone before the hold can go.
    let tree_edit = match (&lock, roots) {
        (Some(lock), Some((_, build))) if !historical && !inspects => Some(
            lock.edit_tree(console, build.as_path(), &policy)
                .inspect_err(share_failure)?,
        ),
        _ => None,
    };
    // This hold owns tree activation and restoration for the whole request.
    let cargo_tree_lock = roots
        .filter(|_| needs_tree_lock)
        .map(|(state, build)| {
            context::acquire_cmd_lock(console, project.as_ref(), state, build, run_log.as_ref())
        })
        .transpose()?;
    crate::front::configure(detection).inspect_err(share_failure)?;
    let result = match &cli.command {
        Command::Env(args) => cmd_env(console, args, detection),
        Command::Fmt(cli::FmtCmd { args }) => cmd_fmt(console, args, cargo_tree_lock.as_ref()),
        Command::Man(cli::ManCmd {
            topic,
            sections,
            full,
        }) => run_man(console, topic.as_deref(), sections, *full, detection),
        Command::Lock(cli::LockCmd { json: true, .. }) => crate::lock_cmd::cmd_lock_json(console),
        Command::Lock(cli::LockCmd { live: true, .. }) => crate::lockfile::live::follow(console),
        Command::Lock(cli::LockCmd { full, .. }) => cmd_lock(console, *full),
        Command::Profiling(query) => {
            let config = CheckConfig::resolve(console, detection, fallback_roots.as_ref())?;
            let snapshot = super::check::profiling(console, config.inputs(), query);
            drop(tree_edit);
            drop(lock);
            return crate::cargo_env::seal(snapshot.and_then(|s| s.print(console, query)));
        }
        Command::CheckHistory(query) => {
            let root = state_root
                .ok_or_else(|| DevError::Internal("check history resolves a state root".into()))?;
            crate::check_cmd::runtime_budget::history(console, root.as_path(), query)
        }
        Command::Kill(cli::KillCmd {
            hard,
            project: named,
            all,
        }) => cmd_kill(
            console,
            &crate::lock_cmd::KillScope::resolve(named.as_deref(), *all, detection)?,
            *hard,
        ),
        Command::Strays(cli::StraysCmd { kill }) => crate::stray::cmd_strays(console, *kill),
        Command::Guard(cli::GuardCmd { install, remove }) => {
            crate::guard::cmd_guard(console, *install, *remove)
        }
        Command::Fstrim(cli::FstrimCmd { paths }) => {
            let default = match (paths.is_empty(), detection) {
                (true, Some(d)) => {
                    Some(crate::context::bootstrap_config(&d.config, &d.project_root)?.scratch_dir)
                }
                _ => None,
            };
            crate::fstrim::cmd_fstrim(console, paths, default)
        }
        Command::History(cli::HistoryCmd {
            id,
            command,
            project,
            failed,
            status,
            since,
            until,
            slow,
            limit,
            all,
        }) => history_cmd::cmd_history(
            console,
            history_cmd::HistoryQuery {
                id: *id,
                command: command.clone(),
                project: project.clone(),
                failed: *failed,
                status: *status,
                since: since.clone(),
                until: until.clone(),
                slow: *slow,
                limit: *limit,
                all: *all,
            },
        ),

        Command::Run(_) => run_program(
            console,
            lock.as_ref()
                .ok_or_else(|| DevError::Internal("run requires the lock".into()))?,
            run.ok_or_else(|| DevError::Internal("run was not resolved".into()))?,
            detection,
        ),
        Command::Serve(cli::ServeCmd {
            target,
            name,
            ready,
            ready_timeout,
            grace,
            kill_mode,
            stop,
            forget,
            ..
        }) => {
            if let Some(which) = stop {
                let root = state_root.map(project::ProjectRoot::as_path);
                return crate::serve::cmd_stop(
                    console,
                    Some(which.as_str()).filter(|w| !w.is_empty()),
                    root,
                    *forget,
                );
            }
            if target.is_none() {
                return crate::serve::cmd_list(console);
            }
            run_serve(
                console,
                lock.as_ref().ok_or_else(|| {
                    DevError::Internal("serve start requires the brokkr lock".into())
                })?,
                &ServeRequest {
                    program: run
                        .ok_or_else(|| DevError::Internal("serve start was not resolved".into()))?,
                    name: name.as_deref(),
                    ready: ready.as_deref(),
                    ready_timeout: ready_timeout.map_or(
                        crate::serve::DEFAULT_READY_TIMEOUT,
                        std::time::Duration::from_secs,
                    ),
                    grace: grace
                        .map_or(crate::serve::DEFAULT_GRACE, std::time::Duration::from_secs),
                    kill_mode: kill_mode.unwrap_or_default(),
                    detection,
                },
            )
        }
        Command::Stack(stack) => crate::stack::cli::run_locked(
            console,
            lock.as_ref().ok_or_else(|| {
                DevError::Internal("stack up, restart and start hold the lock".into())
            })?,
            stack,
            require_detection(detection)?,
        ),
        Command::Build(cli::BuildCmd {
            name,
            debug,
            release,
            profile,
            features,
            all_features,
            no_default_features,
            commit,
            to,
        }) => {
            let feat = runnables::BuildArgs {
                features: features.clone(),
                rustflags: Vec::new(),
                all: *all_features,
                no_default: *no_default_features,
            };
            run_build(
                console,
                name.as_deref(),
                profile_choice(*debug, *release, profile.as_ref()),
                &feat,
                commit.as_deref(),
                to.as_deref(),
                detection,
            )
        }
        Command::Install(cli::InstallCmd { names: true, .. }) => {
            let (bin_cfg, build_root) = match detection {
                Some(d) => (d.config.bin.as_ref(), d.build_root.as_path().to_path_buf()),
                None => (None, crate::startup::cwd()?.to_path_buf()),
            };
            runnables::cmd_install_names(console, &build_root, bin_cfg)
        }
        Command::Install(cli::InstallCmd {
            debug,
            release,
            profile,
            unlocked,
            names: false,
            ..
        }) => run_install(
            console,
            profile_choice(*debug, *release, profile.as_ref()),
            *unlocked,
            detection,
        ),
        Command::Wc(cli::WcCmd { threshold }) => run_wc(console, *threshold, detection),
        Command::Crit(cli::CritCmd {
            target,
            commit,
            compare,
            baselines,
            name,
            lenient,
            replace,
            args,
        }) => crit_cmd::run(
            console,
            &crit_cmd::CritArgs {
                target: target.clone(),
                commit: commit.clone(),
                compare: compare
                    .clone()
                    .map(|values| crate::request::compare_pair(values, "--compare"))
                    .transpose()?,
                baselines: *baselines,
                name: name.clone(),
                lenient: *lenient,
                replace: *replace,
                args: args.clone(),
            },
            detection,
            run_log.as_ref(),
        ),
        Command::Bench(_) => bench
            .ok_or_else(|| {
                DevError::Internal("bench request was not parsed before dispatch".into())
            })?
            .run(
                console,
                require_detection(detection)?,
                invocation,
                lock.as_ref(),
            ),
        Command::Deps(deps) => run_deps(console, deps, lock.as_ref(), detection),
        // Startup routes the audit past dispatch.
        Command::Check(check) if check.graph => {
            let inputs = check_config
                .as_ref()
                .ok_or_else(|| DevError::Internal("check resolves its config".into()))?
                .inputs();
            let text = super::check::graph(console, inputs, check);
            drop(tree_edit);
            drop(lock);
            return crate::cargo_env::seal(
                text.and_then(|s| console.write_stdout(&s).map_err(DevError::from)),
            );
        }
        Command::Check(check) => run_check(
            console,
            check,
            CheckMode::Run,
            check_config
                .as_ref()
                .ok_or_else(|| DevError::Internal("check resolves its config".into()))?
                .inputs(),
            scans.as_ref(),
        ),
        Command::Clippy(cli::ClippyCmd {
            package,
            all_features,
            features,
            no_default_features,
            sweep,
            env,
            lib,
        }) => run_clippy(
            console,
            package,
            all_features,
            features,
            no_default_features,
            sweep,
            env,
            lib,
            detection,
        ),
        _ => run_project(
            console,
            cli.command,
            require_detection(detection)?,
            maintenance,
        ),
    };
    let result = crate::cargo_env::seal(result);
    crate::front::release(console);
    // What undoing the edit warns about belongs to the result too.
    drop(tree_edit);
    // Under the lock: once it is free, a run without a verdict has none coming.
    if let Some(shared) = &shared {
        shared.commit(console, &ProcessVerdict::from_result(&result));
    }
    result
}

fn init_project_state(console: &ConsoleSession, root: Option<&std::path::Path>) {
    // Attempt publication before the first writer, including run-log setup.
    // Writers own their I/O and failures. Requiring an initialized state
    // handle here would make an ignore-marker failure fatal even if the
    // command can write to its own destination.
    if let Some(root) = root {
        let state = crate::clean::layout::ProjectState::new(root);
        if let Err(e) = state.ensure_self_ignored() {
            output::with_absolute_paths(|| {
                console.warn(&format!(
                    "could not initialize {}: {e}",
                    output::path(&state.self_ignore_file())
                ));
            });
        }
    }
}

/// Inspect the build root before a normally unlocked Cargo invocation. Only
/// the lock's tree activation may apply policy or recover an interrupted edit.
fn cargo_tree_needs_lock(dir: &std::path::Path, policy: &crate::tree_policy::TreePolicy) -> bool {
    policy.is_active() || crate::tree_policy::edits_stand(dir)
}

/// Tree policy and launch must see the same subcommand-selected peers.
fn resolve_start<'a>(
    console: &ConsoleSession,
    command: &'a Command,
    detection: Option<&'a project::Detection>,
) -> Result<Option<RunRequest<'a>>, DevError> {
    Ok(match command {
        Command::Run(command) => Some(RunRequest::resolve(console, command, detection)?),
        Command::Serve(serve) => serve
            .target
            .as_deref()
            .map(|target| {
                RunRequest::resolve_parts(
                    console,
                    Some(target),
                    None,
                    &serve.program,
                    &serve.args,
                    detection,
                )
            })
            .transpose()?,
        _ => None,
    })
}

/// Reject invalid modes before creating state, opening a log or taking a hold.
fn validate_before_dispatch(command: &Command) -> Result<(), DevError> {
    if let Command::Serve(serve) = command
        && serve.target.is_none()
        && !serve.program.is_empty()
    {
        let message = if serve.stop.is_some() {
            "--stop takes no build flags; it stops a serve already running"
        } else {
            "name the TARGET to serve; bare `brokkr serve` lists the live serves"
        };
        return Err(DevError::Usage(message.into()));
    }
    // A whole-package run is the check's test phase, whose builds, repeats and
    // ceilings none of these shape.
    if let Command::Test(test) = command
        && test.name.is_none()
        && let Some(flag) = test.focused_flag()
    {
        return Err(DevError::Usage(format!(
            "{flag} needs the NAME of a test. Without one, `brokkr test -p PKG` runs the whole \
             package as `brokkr check -p PKG` tests it"
        )));
    }
    // The hidden spellings keep the documented pointer to elivagar-devkit
    // for old invocations. They must never enter the clean handler.
    if let Command::Clean(clean) = command
        && (clean.archives || clean.keep.is_some())
    {
        return Err(DevError::Usage(
            "brokkr clean --archives and --keep are retired: elivagar-devkit's \
             clean prunes elivagar's tilegen archive store"
                .into(),
        ));
    }
    Ok(())
}

// The project command table: one arm per subcommand, so its size tracks the CLI's.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
fn run_project(
    console: &ConsoleSession,
    command: Command,
    detection: &project::Detection,
    maintenance: crate::maintenance::Outcome,
) -> Result<(), DevError> {
    let project = &detection.project;
    let dev_config = &detection.config;
    // The section parsed for `project`. Load already refused a missing
    // required section and any section belonging to another project, so the
    // handlers below match on it instead of re-checking presence.
    let project_config = &detection.project_config;
    // The config dir (brokkr.toml's directory). Anchors data/ and .brokkr/.
    // The code tree is stored separately in `Detection.build_root`.
    let project_root = detection.project_root.as_path();
    // The code tree (cwd), where cargo and git run. Coincides with
    // `project_root` in the common case (config in cwd) and differs only under
    // the one-level-up layout used to drive a foreign checkout.
    let build_root = detection.build_root.as_path();

    match command {
        Command::Lock(_)
        | Command::Kill(_)
        | Command::Strays(_)
        | Command::Guard(_)
        | Command::Fstrim(_)
        | Command::History(_)
        | Command::Profiling(_)
        | Command::CheckHistory(_)
        | Command::Check(_)
        | Command::Clippy(_)
        | Command::Fmt(_)
        | Command::Crit(_)
        | Command::Bench(_)
        | Command::Run(_)
        | Command::Serve(_)
        | Command::Stack(_)
        | Command::Build(_)
        | Command::Install(_)
        | Command::Wc(_)
        | Command::Env(_)
        | Command::Man(_)
        | Command::Deps(_) => {
            unreachable!("top-level command dispatch must not re-enter through run_project")
        }
        Command::Results(cli::ResultsCmd {
            query,
            commit,
            compare,
            invocation: rounds_invocation,
            metric,
            command,
            env,
            param,
            grep,
            grep_v,
            json,
            limit,
            top,
            hidden,
            retire,
            unretire,
            invalidate,
            revalidate,
            rename,
            reason,
        }) => {
            use crate::bench::marking::MarkAction;
            // clap requires --reason with --retire and --invalidate, and
            // allows one mark flag at most.
            let reason = reason.unwrap_or_default();
            let action = if let Some(name) = retire {
                Some(MarkAction::Retire { name, reason })
            } else if let Some(name) = unretire {
                Some(MarkAction::Unretire { name })
            } else if let Some(run) = invalidate {
                Some(MarkAction::Invalidate { run, reason })
            } else if let Some(run) = revalidate {
                Some(MarkAction::Revalidate { run })
            } else if let Some(names) = rename {
                // Clap enforces the arity before dispatch. Keep the check
                // here so a malformed request cannot become a read.
                let (from, to) = crate::request::compare_pair(names, "--rename")?;
                Some(MarkAction::Rename { from, to })
            } else {
                None
            };
            if let Some(action) = action {
                return crate::bench::marking::apply(
                    console,
                    &action,
                    project.name(),
                    dev_config.results_server.as_ref(),
                );
            }
            if json && let Some(prefix) = &query {
                // clap rejects an explicit --top or --limit beside --json.
                return results_cmd::cmd_results_json(console, dev_config, project.name(), prefix);
            }
            let filter = crate::bench::results::BenchFilter {
                commit,
                bench: command,
                env: env
                    .iter()
                    .filter_map(|s| {
                        s.split_once('=')
                            .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    })
                    .collect(),
                params: param,
                grep,
                grep_v,
                hidden,
                limit,
            };
            let view = if let Some(prefix) = rounds_invocation.clone() {
                crate::request::ResultsView::Invocation { prefix, metric }
            } else if let Some(prefix) = query {
                crate::request::ResultsView::Uuid { prefix }
            } else if let Some(values) = compare {
                crate::request::ResultsView::Compare {
                    commits: crate::request::compare_pair(values, "--compare")?,
                }
            } else {
                crate::request::ResultsView::Table
            };
            let rq = ResultsQuery {
                view,
                filter,
                top,
                project: project.name().to_owned(),
            };
            results_cmd::cmd_results(console, dev_config, &rq)
        }
        Command::Sidecar(args) => {
            let query = SidecarQuery::try_from(args)?;
            sidecar_cmd::cmd_sidecar(console, dev_config, project.name(), &query)
        }
        Command::Clean(cli::CleanCmd {
            worktrees,
            cargo,
            all,
            dry_run,
            ..
        }) => {
            let lock = if dry_run {
                None
            } else {
                Some(context::reenter_command_lock(console)?)
            };
            // `--all` folds in the worktrees and cargo sweeps.
            let cargo = if all {
                Some(cargo.unwrap_or(None))
            } else {
                cargo
            };
            let cargo_swept = cargo.is_some();
            // The cargo sweep is independent of the rest: its failure is
            // reported after the routine clean has run, and an interrupt
            // stops both.
            let mut cargo_result = Ok(());
            if let Some(pkg) = cargo {
                let scope = crate::clean::CargoCleanScope::from_flag(pkg);
                if dry_run {
                    console.run_msg(&scope.preview());
                } else {
                    cargo_result = cargo_clean_package(console, dev_config, build_root, &scope);
                }
            }
            if let Err(DevError::Interrupted) = cargo_result {
                return cargo_result;
            }
            let clean = cmd_clean(
                console,
                dev_config,
                project,
                &detection.project_root,
                &detection.build_root,
                CleanOpts {
                    hold: lock.as_ref(),
                    cargo_swept,
                    maintenance,
                    worktrees: worktrees || all,
                    dry_run,
                },
            );
            match (clean, cargo_result) {
                (Err(DevError::Interrupted), _) => Err(DevError::Interrupted),
                (clean, Err(error)) => {
                    if let Err(clean) = clean {
                        console.warn(&clean.to_string());
                    }
                    Err(error)
                }
                (clean, Ok(())) => clean,
            }
        }
        // ----- visual testing commands (litehtml + sluggrs) -----
        Command::Visual(cli::VisualCmd { args, litehtml }) => {
            // `visual` builds the renderer with cargo, so it takes the global
            // lock like every other build path: the lock is what serialises it
            // against a concurrent measured run (whose timings it would
            // otherwise contaminate) and what activates the armed tree
            // policy. It was the one cargo-driving command reaching
            // its handler unlocked.
            let lock = context::reenter_command_lock(console)?;
            // The whole run: build, Chrome capture, renderer children and the
            // scoring between them all poll the flag or finish quickly.
            let _interrupts = crate::shutdown::SigtermGuard::install(console);
            match project_config {
                ProjectConfig::Litehtml(litehtml_config) => litehtml::cmd::test(
                    console,
                    &lock,
                    project_root,
                    build_root,
                    detection.config_sources.included(),
                    litehtml_config,
                    &args,
                    &litehtml,
                ),
                ProjectConfig::Sluggrs(sluggrs_config) => sluggrs::cmd::test(
                    console,
                    &lock,
                    project_root,
                    build_root,
                    detection.config_sources.included(),
                    sluggrs_config,
                    &args,
                ),
                _ => unreachable!("command specification admits visual only for litehtml/sluggrs"),
            }
        }
        // ----- cargo single-test runner -----
        Command::Test(cli::TestCmd {
            name,
            package,
            repeat,
            jobs,
            debug,
            release,
            timeout,
            sweep,
            timings,
        }) => {
            let Some(name) = name else {
                let package = package.ok_or_else(|| {
                    DevError::Internal("a test run has a name or a package".into())
                })?;
                return run_package_tests(console, detection, &package, timings);
            };
            let _lock = context::reenter_command_lock(console)?;
            // cargo runs in the code tree (build_root); brokkr's own
            // `.brokkr` state (hung-test snapshots) belongs under the
            // config dir (project_root), which differs under the
            // one-level-up foreign-checkout layout.
            test_cmd::run(
                console,
                dev_config,
                project.clone(),
                build_root,
                project_root,
                &name,
                package.as_deref(),
                repeat,
                jobs,
                crate::command_args::profile_override(debug, release),
                timeout,
                sweep.as_deref(),
                timings,
            )
        }
        Command::List => match project_config {
            ProjectConfig::Litehtml(cfg) => litehtml::cmd::list(console, project_root, cfg),
            ProjectConfig::Sluggrs(cfg) => sluggrs::cmd::list(console, project_root, cfg),
            _ => unreachable!("command specification admits list only for litehtml/sluggrs"),
        },
        Command::Approve(cli::ApproveCmd { fixture, all }) => cmd_approve(
            console,
            project_config,
            project_root,
            build_root,
            detection.config_sources.included(),
            &fixture,
            all,
        ),
        Command::Report(cli::ReportCmd { run_id }) => match project {
            Project::Litehtml => litehtml::cmd::report(console, project_root, &run_id),
            Project::Sluggrs => sluggrs::cmd::report(console, project_root, &run_id),
            _ => unreachable!("command specification admits report only for litehtml/sluggrs"),
        },
        Command::VisualStatus => match project_config {
            ProjectConfig::Litehtml(cfg) => litehtml::cmd::status(console, project_root, cfg),
            ProjectConfig::Sluggrs(cfg) => sluggrs::cmd::status(console, project_root, cfg),
            _ => {
                unreachable!("command specification admits visual-status only for litehtml/sluggrs")
            }
        },
        // ----- litehtml-only commands -----
        Command::Prepare(cli::PrepareCmd { input, output }) => {
            let ProjectConfig::Litehtml(cfg) = project_config else {
                unreachable!("command specification admits prepare only for litehtml")
            };
            let _interrupts = crate::shutdown::SigtermGuard::install(console);
            let lock = context::reenter_command_lock(console)?;
            litehtml::cmd::prepare(console, &lock, project_root, cfg, &input, &output)
        }
        Command::HtmlExtract(cli::HtmlExtractCmd {
            input,
            selector,
            from,
            to,
            output,
        }) => {
            let lock = context::reenter_command_lock(console)?;
            litehtml::cmd::extract(
                console,
                &lock,
                project_root,
                &input,
                selector.as_deref(),
                from.as_deref(),
                to.as_deref(),
                &output,
            )
        }
        Command::Outline(cli::OutlineCmd {
            input,
            depth,
            full,
            selectors,
        }) => {
            let lock = context::reenter_command_lock(console)?;
            litehtml::cmd::outline(console, &lock, project_root, &input, depth, full, selectors)
        }
    }
}

/// `[bin] install_enabled = false`'s answer to an install command, or `None`
/// to dispatch normally: `--names` lists nothing, `install` is refused
/// whatever its profile flags.
fn install_opt_out(
    command: &Command,
    config: Option<&crate::config::DevConfig>,
) -> Option<Result<(), DevError>> {
    let Command::Install(install) = command else {
        return None;
    };
    let bin = config.and_then(|c| c.bin.as_ref());
    if !bin.is_some_and(crate::config::BinConfig::install_disabled) {
        return None;
    }
    Some(if install.names {
        Ok(())
    } else {
        runnables::require_install_enabled(bin)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn serve_policy_follows_the_selected_peers() {
        let root = crate::test_scratch::SCRATCH.dir("dispatch", "serve_policy");
        std::fs::write(
            root.join("brokkr.toml"),
            r#"
project = "demo"
disable_toolchain = true
[program.api]
bin = "server"
with = ["helper"]
[program.api.command.plain]
with = []
[program.other]
bin = "server"
[program.other.command.extra]
with = ["helper"]
"#,
        )
        .unwrap();
        let console = ConsoleSession::new();
        let detection = project::Detection::load(&console, root.clone(), root).unwrap();
        for (args, historical) in [
            (&["api"][..], false),
            (&["api", "--with", "helper"], false),
            (&["other", "--", "extra"], false),
            (&["api", "--", "plain"], true),
            (&["api", "--with-commit", "HEAD"], true),
        ] {
            let argv = ["brokkr", "serve", "--commit", "HEAD"]
                .into_iter()
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let command = prepared_serve(&argv, &detection).unwrap();
            let request = resolve_start(&console, &command, Some(&detection))
                .unwrap()
                .unwrap();
            assert_eq!(request.uses_worktree_only(), historical, "{argv:?}");
        }
    }

    fn prepared_serve(
        argv: &[String],
        detection: &project::Detection,
    ) -> Result<Command, clap::Error> {
        use clap::{CommandFactory as _, FromArgMatches as _};

        let (schema, prepared) =
            cli::run_programs::prepare(Cli::command(), argv, &detection.config.programs);
        let matches = schema.try_get_matches_from(prepared.as_deref().unwrap_or(argv))?;
        Ok(Cli::from_arg_matches(&matches)?.command)
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn peer_options_cannot_reach_stop_or_list() {
        let root = crate::test_scratch::SCRATCH.dir("dispatch", "serve_stop");
        std::fs::write(
            root.join("brokkr.toml"),
            "project = 'demo'\n[program.api]\nbin = 'server'\n",
        )
        .unwrap();
        let detection =
            project::Detection::load(&ConsoleSession::new(), root.clone(), root).unwrap();
        for flag in [
            "--with-commit=HEAD",
            "--with-features=tracing",
            "--with-all-features",
            "--with-no-default-features",
        ] {
            for selector in [&["--stop", "api"][..], &["--stop", "other"], &[]] {
                let argv = ["brokkr", "serve"]
                    .into_iter()
                    .chain(selector.iter().copied())
                    .chain([flag])
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                assert!(prepared_serve(&argv, &detection).is_err(), "{argv:?}");
                let mut explicit = argv.clone();
                explicit.push("--with=helper".into());
                let mut command = prepared_serve(&explicit, &detection).unwrap();
                assert!(matches!(
                    validate_before_dispatch(&command),
                    Err(DevError::Usage(_))
                ));
                // Exercise the dispatch guard independently of clap's requirement.
                if let Command::Serve(serve) = &mut command {
                    serve.program.with = None;
                }
                assert!(matches!(
                    validate_before_dispatch(&command),
                    Err(DevError::Usage(_))
                ));
            }
        }
    }

    /// Loaded through the config parser, an opted-out project is answered
    /// for an explicit selection and for the sole-bin fallback alike, and
    /// every other command or project dispatches normally.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn install_opt_out_answers_install_and_names_only() {
        let load = |bin: &str| -> crate::config::DevConfig {
            let table: toml::Table = toml::from_str(&format!("[bin]\n{bin}")).unwrap();
            crate::config::parse_table_for_tests(&table).unwrap()
        };
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["brokkr"].into_iter().chain(args.iter().copied()))
                .unwrap()
                .command
        };
        for bin in [
            "install_enabled = false\ninstall = [\"tool\"]",
            "install_enabled = false\ninstall_paths = [\"bins/*\"]",
            "install_enabled = false",
        ] {
            let config = load(bin);
            for args in [
                &["install"][..],
                &["install", "--release"],
                &["install", "--debug"],
            ] {
                let answer = install_opt_out(&parse(args), Some(&config));
                let err = answer.unwrap().unwrap_err().to_string();
                assert!(
                    err.contains("install_enabled = false"),
                    "{bin} {args:?}: {err}"
                );
            }
            assert!(matches!(
                install_opt_out(&parse(&["install", "--names"]), Some(&config)),
                Some(Ok(()))
            ));
            assert!(install_opt_out(&parse(&["wc"]), Some(&config)).is_none());
        }
        for bin in ["install_enabled = true", "install = [\"tool\"]"] {
            let config = load(bin);
            assert!(install_opt_out(&parse(&["install"]), Some(&config)).is_none());
        }
        assert!(install_opt_out(&parse(&["install"]), None).is_none());
    }

    #[test]
    fn queries_and_previews_skip_project_state_setup() -> Result<(), clap::Error> {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("dispatch", "project_state_setup");
        let state = crate::clean::layout::ProjectState::new(&root);
        for (id, args) in [
            (cli::CommandId::Wc, &["wc"][..]),
            (cli::CommandId::Results, &["results"][..]),
            (cli::CommandId::Sidecar, &["sidecar", "abc123"][..]),
            (cli::CommandId::List, &["list"][..]),
            (cli::CommandId::Report, &["report", "abc123"][..]),
            (cli::CommandId::VisualStatus, &["visual-status"][..]),
            (cli::CommandId::Outline, &["outline", "fixture.html"][..]),
            (cli::CommandId::Crit, &["crit", "--baselines"][..]),
            (cli::CommandId::Bench, &["bench"][..]),
            (cli::CommandId::Clean, &["clean", "--dry-run"][..]),
            (cli::CommandId::Install, &["install", "--names"][..]),
            (cli::CommandId::Deps, &["deps", "--metadata"][..]),
            (cli::CommandId::Serve, &["serve"][..]),
        ] {
            let command =
                Cli::try_parse_from(["brokkr"].into_iter().chain(args.iter().copied()))?.command;
            let reads_only = match &command {
                Command::Bench(bench) => BenchArgs::from(bench)
                    .request(&std::collections::BTreeMap::new())
                    .as_ref()
                    .is_ok_and(BenchRequest::reads_only),
                _ => cli::CommandSpec::reads_only(&command),
            };
            if id.spec().initializes_project_state(&command, reads_only) {
                init_project_state(console, Some(&root));
            }
            assert!(
                matches!(
                    std::fs::symlink_metadata(state.root()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                ),
                "{args:?} created project state"
            );
        }

        let command = Cli::try_parse_from(["brokkr", "clean"])?.command;
        let reads_only = cli::CommandSpec::reads_only(&command);
        if cli::CommandId::Clean
            .spec()
            .initializes_project_state(&command, reads_only)
        {
            init_project_state(console, Some(&root));
        }
        assert!(state.self_ignore_file().is_file());
        Ok(())
    }

    #[test]
    fn cargo_readers_skip_the_standard_command_hold() -> Result<(), clap::Error> {
        for (id, args, reads_only) in [
            (cli::CommandId::Fmt, &["fmt"][..], false),
            (cli::CommandId::Env, &["env"][..], false),
            (cli::CommandId::Install, &["install", "--names"][..], true),
            (cli::CommandId::Deps, &["deps", "--metadata"][..], true),
        ] {
            let command =
                Cli::try_parse_from(["brokkr"].into_iter().chain(args.iter().copied()))?.command;
            let spec = id.spec();
            let actual_reads_only = cli::CommandSpec::reads_only(&command);
            assert_eq!(actual_reads_only, reads_only, "{args:?}");
            assert!(
                cli::CommandSpec::uses_conditional_tree_lock(&command),
                "{args:?}"
            );
            assert!(
                spec.lock_for(actual_reads_only) == cli::LockPolicy::None,
                "{args:?}"
            );
            assert_eq!(
                spec.run_log_for(actual_reads_only).is_none(),
                reads_only,
                "{args:?}"
            );
        }

        let install = Cli::try_parse_from(["brokkr", "install"])?.command;
        let spec = cli::CommandId::Install.spec();
        let reads_only = cli::CommandSpec::reads_only(&install);
        assert!(!cli::CommandSpec::uses_conditional_tree_lock(&install));
        let ordinary = cli::LockPolicy::Blocking(cli::QueuePlace::Ordinary);
        assert!(spec.lock_for(reads_only) == ordinary);

        // Listing a package's files resolves, so it holds the lock, with the
        // checkout left as the project has it.
        for (args, inspects) in [(&["deps", "--package-list"][..], true), (&["deps"], false)] {
            let deps = Cli::try_parse_from(["brokkr"].into_iter().chain(args.iter().copied()))?;
            let reads_only = cli::CommandSpec::reads_only(&deps.command);
            let spec = cli::CommandId::Deps.spec();
            assert!(spec.lock_for(reads_only) == ordinary);
            assert!(!cli::CommandSpec::uses_conditional_tree_lock(&deps.command));
            assert_eq!(
                cli::CommandSpec::inspects_own_files(&deps.command),
                inspects
            );
        }
        Ok(())
    }

    #[test]
    fn a_cargo_reader_needs_the_hold_for_policy_or_recovery() -> Result<(), DevError> {
        use crate::cargo_config_strip::{StripSpec, transaction::ORIGINAL};
        use crate::tree_policy::TreePolicy;
        use std::fs;

        let dir = crate::test_scratch::SCRATCH.dir("dispatch", "cargo_tree_lock");
        let cargo_dir = dir.join(".cargo");
        let config = cargo_dir.join("config.toml");
        fs::create_dir(&cargo_dir)?;
        fs::write(&config, "[build]\nrustflags = ['-Dwarnings']\n")?;
        fs::write(
            dir.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = 'stable'\n",
        )?;
        let inactive = TreePolicy::default();
        let strip_only = TreePolicy {
            strip_rustflags: vec![StripSpec::parse(&toml::Value::String("-Dwarnings".into()))?],
            ..TreePolicy::default()
        };
        let toolchain_only = TreePolicy {
            disable_toolchain: true,
            ..TreePolicy::default()
        };
        assert!(!cargo_tree_needs_lock(&dir, &inactive));
        assert!(cargo_tree_needs_lock(&dir, &strip_only));
        assert!(cargo_tree_needs_lock(&dir, &toolchain_only));

        let original = cargo_dir.join(format!("config.toml{ORIGINAL}"));
        fs::rename(&config, &original)?;
        assert!(cargo_tree_needs_lock(&dir, &inactive));
        fs::rename(original, config)?;
        assert!(!cargo_tree_needs_lock(&dir, &inactive));

        for (pin, aside) in crate::toolchain::moved_paths() {
            let aside = dir.join(aside);
            std::os::unix::fs::symlink(dir.join("missing-toolchain"), &aside)?;
            assert!(cargo_tree_needs_lock(&dir, &inactive), "{pin}");
            fs::remove_file(aside)?;
            assert!(!cargo_tree_needs_lock(&dir, &inactive), "{pin}");
        }
        Ok(())
    }

    #[test]
    fn clean_preview_skips_the_lock_and_log_and_retired_flags_are_refused() {
        let preview = cli::CleanCmd {
            worktrees: true,
            cargo: Some(None),
            archives: false,
            keep: None,
            all: false,
            dry_run: true,
        };
        let command = Command::Clean(preview);
        let spec = cli::CommandId::Clean.spec();
        let reads_only = cli::CommandSpec::reads_only(&command);
        assert!(validate_before_dispatch(&command).is_ok());
        assert!(matches!(spec.lock_for(reads_only), cli::LockPolicy::None));
        assert!(spec.run_log_for(reads_only).is_none());

        let Command::Clean(preview) = command else {
            unreachable!();
        };
        for (archives, keep) in [(true, None), (false, Some(0))] {
            let command = Command::Clean(cli::CleanCmd {
                archives,
                keep,
                cargo: None,
                ..preview
            });
            assert!(matches!(
                validate_before_dispatch(&command),
                Err(DevError::Usage(_))
            ));
        }
    }
}
