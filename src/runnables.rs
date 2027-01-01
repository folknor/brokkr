//! `brokkr run` / `brokkr install`: workspace runnable discovery + dispatch.
//!
//! Both commands discover their targets from `cargo metadata --no-deps`
//! rather than requiring config: every workspace member's bin targets (and,
//! for `run`, executable example targets) are runnable by target name. The `[bin]`
//! section curates what discovery leaves ambiguous - a `default` for bare
//! `brokkr run`, an `install` package list for multi-bin workspaces, and a
//! `profile`/`debug` default shared by both commands (release when unset,
//! matching `brokkr test`; `--debug`/`--release`/`--profile` override).

use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::build_info::InstallRoot;
use crate::build_purpose::environment::worktree_env;
use crate::cargo::metadata::{self, PackageId, Query};
use crate::config::BinConfig;
use crate::error::{DevError, EXIT_SUCCESS};
use crate::launch::{Prepared, Receipt};
use crate::output;
use crate::output::child::PassthroughOutput;
use crate::process::spawn::CargoInputs;

// Script benches use the same fallback when they have no profile of their own.
pub(crate) use crate::build_purpose::profile as build_profile;

/// Cargo features and additional compiler flags for one runnable.
///
/// Brokkr stays out of feature resolution: the value of `--features` goes to
/// cargo unparsed, so cargo's grammar and cargo's error message both apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct BuildArgs {
    /// Extra rustc tokens for this target's Cargo invocation.
    pub rustflags: Vec<String>,
    /// Each `--features` occurrence, in order.
    pub features: Vec<String>,
    /// `--all-features` (clap-exclusive with `features`).
    pub all: bool,
    /// `--no-default-features`.
    pub no_default: bool,
}

impl BuildArgs {
    pub(crate) fn announce(&self, console: &ConsoleSession, bin: &str) {
        if !self.features.is_empty() || !self.rustflags.is_empty() {
            console.run_msg(&format!(
                "{bin} features = {:?}, extra rustflags = {:?}",
                self.features, self.rustflags
            ));
        }
    }
}

/// One discovered runnable target.
struct Runnable {
    /// Target name (`cargo run`'s `--bin`/`--example` namespace).
    name: String,
    /// Owning package name (the `-p` selector).
    package: String,
    /// Opaque package identity for matching compiler-artifact records.
    package_id: PackageId,
    /// Directory containing the owning package's `Cargo.toml` (the
    /// `cargo install --path` target).
    package_dir: PathBuf,
    /// True for an example target, false for a bin.
    example: bool,
}

/// An example target that builds a library (`crate-type` naming anything but
/// `bin`): it has no executable, so cargo's `run --example` refuses it and no
/// command here has anything to run or snapshot. Kept only so naming one is
/// refused for what it is rather than as an unknown name.
struct LibraryExample {
    name: String,
    package: String,
    crate_types: Vec<String>,
}

/// One snapshot's discovery: the executable targets, the library examples
/// set aside, and metadata's `workspace_root` - the directory cargo reads
/// `Cargo.lock` from for every member, wherever the invocation started.
struct Discovered {
    runnables: Vec<Runnable>,
    library_examples: Vec<LibraryExample>,
    workspace_root: PathBuf,
}

/// Discover every bin and executable example target in the workspace via
/// `cargo metadata --no-deps`.
///
/// Discovery covers the project root's workspace only, by decision. Extra
/// nested workspaces for tool targets were proposed and refused: the one
/// consumer that asked made its tool a root-workspace member fenced by a
/// `dependency_rule` instead. A second workspace would also need its own
/// cargo invocation root, output layout and lockfile seeding for `--commit`
/// worktrees, so revisit only for a consumer that needs independent
/// resolution and cannot settle for package selection.
fn discover(
    console: &ConsoleSession,
    project_root: &Path,
    env: &[(String, String)],
) -> Result<Discovered, DevError> {
    let env: Vec<_> = env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let metadata = metadata::load(console, project_root, Query::workspace(), &env, None)?;
    runnables_of(&metadata)
}

/// An explicit program name can shadow a bin in the live workspace.
pub(crate) fn warn_shadowed_bin(console: &ConsoleSession, root: &Path, name: &str) {
    // A command may also run in a project without readable Cargo metadata.
    if let Ok(workspace) = discover(console, root, &[])
        && workspace
            .runnables
            .iter()
            .any(|target| !target.example && target.name == name)
    {
        console.warn(&format!(
            "program '{name}' shadows Cargo bin '{name}'; use `brokkr run --bin {name}` to run the bin"
        ));
    }
}

/// Whether an example target builds an executable. Cargo classifies an
/// example as a binary exactly when every declared crate type is `bin`, an
/// absent declaration included (metadata then reports `["bin"]`).
fn example_is_executable(crate_types: &[String]) -> bool {
    crate_types.iter().all(|t| t == "bin")
}

/// Every bin and executable example target, the library examples, and the
/// workspace root, of one snapshot.
fn runnables_of(metadata: &crate::cargo::metadata::CargoMetadata) -> Result<Discovered, DevError> {
    let workspace_root = PathBuf::from(&metadata.workspace_root);

    let mut out = Vec::new();
    let mut library_examples = Vec::new();
    for pkg in &metadata.packages {
        let package_dir = Path::new(&pkg.manifest_path)
            .parent()
            .ok_or_else(|| {
                DevError::Build(format!(
                    "manifest path has no parent: {}",
                    pkg.manifest_path
                ))
            })?
            .to_owned();
        for target in &pkg.targets {
            let example = target.kind.iter().any(|kind| kind == "example");
            if !example && !target.kind.iter().any(|kind| kind == "bin") {
                continue;
            }
            if example && !example_is_executable(&target.crate_types) {
                library_examples.push(LibraryExample {
                    name: target.name.clone(),
                    package: pkg.name.clone(),
                    crate_types: target.crate_types.clone(),
                });
                continue;
            }
            out.push(Runnable {
                name: target.name.clone(),
                package: pkg.name.clone(),
                package_id: pkg.id.clone(),
                package_dir: package_dir.clone(),
                example,
            });
        }
    }
    Ok(Discovered {
        runnables: out,
        library_examples,
        workspace_root,
    })
}

/// One index line per runnable: `name (bin, pkg)` / `name (example, pkg)`.
fn index_line(r: &Runnable) -> String {
    let kind = if r.example { "example" } else { "bin" };
    if r.name == r.package {
        format!("  {} ({kind})", r.name)
    } else {
        format!("  {} ({kind}, {})", r.name, r.package)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TargetName<'a> {
    Named(Option<&'a str>),
    Bin(&'a str),
}

/// Resolve `run`'s target: `name` > `[bin] default` > the sole runnable.
/// `None` means the bare index was printed and there is nothing to run.
///
/// Library examples are never candidates: a name matching only library
/// examples is refused naming them, and one shared with an executable
/// target resolves to that target.
fn resolve_target<'a>(
    console: &ConsoleSession,
    discovered: &'a Discovered,
    cfg: Option<&BinConfig>,
    name: TargetName<'_>,
) -> Result<Option<&'a Runnable>, DevError> {
    let name = match name {
        TargetName::Named(name) => name,
        TargetName::Bin(name) => return unique_bin(discovered, name).map(Some),
    };
    let runnables = discovered.runnables.as_slice();
    let default = cfg.and_then(|c| c.default.as_deref());
    let wanted = name.or(default);
    let target = match wanted {
        Some(n) => {
            let matches: Vec<&Runnable> = runnables.iter().filter(|r| r.name == n).collect();
            match matches.as_slice() {
                [] => {
                    let origin = if name.is_none() {
                        " ([bin] default)"
                    } else {
                        ""
                    };
                    let libs: Vec<&LibraryExample> = discovered
                        .library_examples
                        .iter()
                        .filter(|l| l.name == n)
                        .collect();
                    if !libs.is_empty() {
                        let mut msg = format!(
                            "'{n}'{origin} names a library example, which has nothing to run:\n"
                        );
                        for l in libs {
                            msg.push_str(&format!(
                                "  {} (example, {}, crate-type {})\n",
                                l.name,
                                l.package,
                                l.crate_types.join(", ")
                            ));
                        }
                        msg.push_str("only bin targets and examples of crate-type bin run");
                        return Err(DevError::Refused(msg));
                    }
                    return Err(DevError::Refused(format!(
                        "no bin or example target named '{n}'{origin}; bare \
                         `brokkr run` lists what exists"
                    )));
                }
                [one] => *one,
                many => return Err(ambiguous_target(n, many)),
            }
        }
        None if runnables.is_empty() => {
            return Err(DevError::Refused(
                "no bin or executable example targets in this workspace - nothing to run".into(),
            ));
        }
        None if runnables.len() == 1 => &runnables[0],
        None => {
            // Bare-is-an-index: several candidates and no default is a
            // listing, not an error (the sync/service shape).
            let mut msg = target_index(runnables);
            msg.push_str("run one with `brokkr run <name>`, or set [bin] default");
            console.run_msg(msg.trim_end());
            return Ok(None);
        }
    };
    Ok(Some(target))
}

fn target_index(runnables: &[Runnable]) -> String {
    let mut msg = format!("{} runnable targets:\n", runnables.len());
    for target in runnables {
        msg.push_str(&index_line(target));
        msg.push('\n');
    }
    msg
}

fn unique_bin<'a>(discovered: &'a Discovered, name: &str) -> Result<&'a Runnable, DevError> {
    let bins: Vec<_> = discovered
        .runnables
        .iter()
        .filter(|target| !target.example && target.name == name)
        .collect();
    match bins.as_slice() {
        [bin] => Ok(bin),
        [] => Err(DevError::Refused(format!("no bin target named '{name}'"))),
        many => Err(ambiguous_target(name, many)),
    }
}

fn ambiguous_target(name: &str, targets: &[&Runnable]) -> DevError {
    let mut msg = format!("'{name}' names {} targets:\n", targets.len());
    for target in targets {
        msg.push_str(&index_line(target));
        msg.push('\n');
    }
    msg.push_str("disambiguate the target names in Cargo.toml");
    DevError::Refused(msg)
}

/// `brokkr run [NAME]` and `brokkr run --commit REF [NAME]`: resolve the
/// runnable in `build_root`, build it with cargo's output captured, then let
/// cargo launch it through `brokkr-launch`, which runs it in `run_dir`
/// (`crate::launch`).
///
/// `build_root` is the live tree for a plain run and the commit's worktree
/// under `--commit`, so the commit's manifests, lockfile and `.cargo` config
/// decide what is built and how cargo launches it; `run_dir` is where `brokkr
/// run` was invoked, so relative paths in `args` resolve as they do for the
/// live run it is compared against. Targets are discovered in `build_root`:
/// the commit may predate a target, or carry one the live tree dropped.
#[allow(clippy::too_many_arguments)]
pub fn cmd_run(
    console: &ConsoleSession,
    build_root: &Path,
    run_dir: &Path,
    cfg: Option<&BinConfig>,
    name: TargetName<'_>,
    choice: Option<crate::build::RustProfile>,
    feat: &BuildArgs,
    args: &[String],
    lock: &LockGuard,
) -> Result<(), DevError> {
    // Discovery, the captured build and the launching Cargo share the pins.
    let mut env = worktree_env(console, build_root)?;
    let discovered = discover(console, build_root, &env)?;
    let Some(target) = resolve_target(console, &discovered, cfg, name)? else {
        return Ok(());
    };

    env.extend(crate::rustflags::program_env(
        console,
        build_root,
        &feat.rustflags,
    )?);
    let purpose = crate::build_purpose::Purpose::Run;
    let shape = crate::build_purpose::resolve(crate::build_purpose::Request {
        purpose,
        profile: build_profile(console, cfg, choice).into(),
        packages: vec!["-p".into(), target.package.clone()],
        features: crate::build_purpose::Features::values(&feat.features, feat.all, feat.no_default),
        resolve: Vec::new(),
        targets: Vec::new(),
        env,
    });
    // Always name the target explicitly. `-p` alone leaves a multi-bin
    // package ambiguous, and cargo bails rather than guessing.
    let mut selection = shape.args;
    selection.push(if target.example { "--example" } else { "--bin" }.into());
    selection.push(target.name.clone());

    // Build first with the output captured, then let a quiet `cargo run` of
    // the same recipe launch it. The run finds the units fresh, so it
    // compiles nothing as a rule. `--color=never` keeps the captured stderr
    // parseable whatever `CARGO_TERM_COLOR` says.
    let mut build_args: Vec<String> = vec!["build".into(), "--color=never".into()];
    build_args.extend(selection.iter().cloned());
    build_args.push("--message-format=json".into());
    // Cover evaluation, preflight and the handoff between the two cargos.
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    let inputs = CargoInputs::prepare(console, &build_args, build_root, &shape.env)?;
    let launch = prepare_launch(console, build_root, run_dir, &inputs)?;
    let (_, cargo_dir) = crate::build::cargo_captured(
        console,
        lock,
        &build_args,
        crate::build::CargoCaptureEnv::Prepared(&inputs, &shape.env),
        build_root,
        "cargo build failed",
        crate::build::CompilerWarnings::LeaveToRun,
    )?;
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }

    let mut cargo_args: Vec<String> = vec!["run".into(), "--quiet".into()];
    crate::front::pin_program_resolver(&mut cargo_args, build_root, inputs.env())?;
    let prepared = match launch {
        RunLaunch::ThroughHelper(prepared) => {
            cargo_args.extend(prepared.config_args());
            Some(prepared)
        }
        RunLaunch::Plain(why) => {
            console.run_msg(&format!(
                "{why}, so brokkr cannot place its launch helper; launching with plain cargo run"
            ));
            None
        }
    };
    let pins = prebuild_pins(cargo_dir, &mut cargo_args)?;
    cargo_args.extend(selection);
    if !args.is_empty() {
        cargo_args.push("--".into());
        cargo_args.extend(args.iter().cloned());
    }
    let mut env = inputs.env().clone();
    env.extend(
        pins.into_iter()
            .map(|(key, value)| (key.into(), value.into())),
    );
    // The program's own exit code is the command's: cargo has nothing of its
    // own to add once the program ran, so echoing it as a brokkr error and
    // exiting 1 only lost the code.
    let arg_refs: Vec<&str> = cargo_args.iter().map(String::as_str).collect();
    let ended = output::child::run_passthrough_full_env(
        console,
        Path::new("cargo"),
        &arg_refs,
        build_root,
        &env,
        lock,
    );
    finish_run(console, &target.name, ended, prepared.as_ref())
}

/// The launch that preflight admitted. The plain fallback uses Cargo's
/// runner and only applies when the build and launch directories agree.
enum RunLaunch {
    ThroughHelper(Prepared),
    Plain(String),
}

fn prepare_launch(
    console: &ConsoleSession,
    build_root: &Path,
    run_dir: &Path,
    inputs: &CargoInputs,
) -> Result<RunLaunch, DevError> {
    use crate::launch::runner::Preflight;
    // This validates the admitted environment and the current Cargo config.
    // Cargo reads the config files again on launch, after the captured build.
    match crate::launch::runner::preflight(
        console,
        build_root,
        crate::rustflags::EffectiveEnv::full(inputs.env()),
    )? {
        Preflight::Ready {
            triple,
            runner,
            string,
        } => {
            // Only `--commit` changes directory: a plain run already runs
            // where cargo does, and changing nothing keeps the executable
            // path exactly as cargo hands it over.
            let plan = crate::launch::CargoPlan {
                cwd: (build_root != run_dir).then(|| run_dir.to_path_buf()),
                runner,
            };
            Prepared::new(console, &plan, &triple, string).map(RunLaunch::ThroughHelper)
        }
        Preflight::Blocked(why) if build_root == run_dir => Ok(RunLaunch::Plain(why)),
        Preflight::Blocked(why) => Err(DevError::Refused(format!(
            "run --commit launches through cargo with brokkr's runner override, which this \
             cargo configuration would defeat: {why}"
        ))),
    }
}

/// Classify the receipt before giving the child status a runtime label.
fn runtime_line(
    name: &str,
    code: i32,
    elapsed: Duration,
    receipt: Option<&Receipt>,
) -> Result<String, DevError> {
    let duration = output::format_duration(elapsed);
    match receipt {
        None | Some(Receipt::Exec) => Ok(format!("{name} finished after {duration} (exit {code})")),
        // The helper owns its inherited stderr. Its receipt supplies the
        // first brokkr diagnostic about which program failed to start.
        Some(Receipt::SetupFailed | Receipt::ExecFailed) => Err(DevError::Diagnostic(format!(
            "brokkr-launch could not start {name}"
        ))),
        Some(Receipt::Arrived) => Err(DevError::Internal(format!(
            "brokkr-launch recorded arrival for {name} without an exec or failure marker (exit {code})"
        ))),
        // Preserve Cargo's own exit code. Without a receipt, 101 alone
        // cannot identify whether Cargo, the helper or another program ran.
        Some(Receipt::Missing) if code == CARGO_FAILED => Ok(format!(
            "cargo ended after {duration} with no launch receipt for {name} (exit {code})"
        )),
        Some(Receipt::Missing) => Err(DevError::Internal(format!(
            "cargo ended (exit {code}) with no brokkr-launch receipt for {name}, so what ran and \
             in which environment is unknown"
        ))),
    }
}

/// The exit status cargo itself ends with on a failure of its own.
const CARGO_FAILED: i32 = 101;

/// Report the run's elapsed time and forward the exit code once the receipt,
/// if expected, permits it. The supervisor handles signal deaths and stops.
fn finish_run(
    console: &ConsoleSession,
    name: &str,
    ended: Result<PassthroughOutput, DevError>,
    prepared: Option<&Prepared>,
) -> Result<(), DevError> {
    if matches!(ended, Err(DevError::Interrupted)) {
        console.run_msg(&format!("{name} interrupted"));
    }
    let ended = ended?;
    let code = ended.ending.exit_code().unwrap_or(EXIT_SUCCESS);
    let receipt = prepared.map(Prepared::receipt).transpose()?;
    console.run_msg(&runtime_line(name, code, ended.elapsed, receipt.as_ref())?);
    match code {
        EXIT_SUCCESS => Ok(()),
        code => Err(DevError::ExitCode(code)),
    }
}

/// A snapshot with its build recipe still available for a launch probe.
pub(crate) struct PendingLaunch {
    path: PathBuf,
    built: crate::build::BuiltArtifact,
    provenance: crate::launch::peers::Provenance,
}

impl PendingLaunch {
    pub(crate) fn probe(
        self,
        console: &ConsoleSession,
        lock: &LockGuard,
    ) -> Result<crate::launch::peers::BuiltProgram, DevError> {
        let env = self.built.probe(console, lock, &self.path)?;
        Ok(crate::launch::peers::BuiltProgram {
            program: crate::launch::probed::Program {
                path: self.path,
                env,
            },
            provenance: self.provenance,
        })
    }
}

/// Build and snapshot a target that will be launched directly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_build_probed(
    console: &ConsoleSession,
    lock: &LockGuard,
    build_root: &Path,
    store: &Path,
    cfg: Option<&BinConfig>,
    name: TargetName<'_>,
    choice: Option<crate::build::RustProfile>,
    feat: &BuildArgs,
) -> Result<Option<PendingLaunch>, DevError> {
    let discovered = discover(console, build_root, &worktree_env(console, build_root)?)?;
    let Some(target) = resolve_target(console, &discovered, cfg, name)? else {
        return Ok(None);
    };
    let config = build_config(target, build_profile(console, cfg, choice), feat);
    let ledger = crate::build_ledger::dir_beside(store);
    let flags = crate::rustflags::program_env(console, build_root, &feat.rustflags)?;
    // Every build, whatever its role: a stack launches one build both as a
    // server and as another member's peer.
    let checkout = crate::git::observe_checkout(console, build_root)?;
    let mut built = crate::build::cargo_build_probed(
        console,
        lock,
        &config,
        build_root,
        crate::build::ProbedFlags::Program(flags),
        Some(&ledger),
    )?;
    let (path, _) = built.snapshot(console, lock, build_root, store)?;
    let path = std::path::absolute(path)?;
    let provenance = crate::launch::peers::Provenance {
        checkout,
        profile: config.profile.label().to_owned(),
        features: built.unit_features.clone(),
        feature_flags: crate::build_purpose::Features::values(
            &feat.features,
            feat.all,
            feat.no_default,
        )
        .into_args(),
    };
    Ok(Some(PendingLaunch {
        path,
        built,
        provenance,
    }))
}

/// Run an argv command directly from the project root.
pub(crate) fn cmd_run_command(
    console: &ConsoleSession,
    name: &str,
    argv: &[String],
    args: &[String],
    root: &Path,
    lock: &LockGuard,
) -> Result<(), DevError> {
    let Some((exe, fixed)) = argv.split_first() else {
        return Err(DevError::Internal(
            "configured command has no executable".into(),
        ));
    };
    let args: Vec<&str> = fixed.iter().chain(args).map(String::as_str).collect();
    let ended = output::child::run_passthrough_group(console, exe, &args, root, lock);
    finish_run(console, name, ended, None)
}

/// Probe the peers, probe the outer program, and run the outer snapshot
/// from the live invocation directory.
pub(crate) fn cmd_run_built(
    console: &ConsoleSession,
    peers: Vec<PendingLaunch>,
    outer: PendingLaunch,
    run_dir: &Path,
    args: &[String],
    lock: &crate::lockfile::LockGuard,
) -> Result<(), DevError> {
    use crate::launch::{peers::bind_peers, probed::PeerLauncher};

    let name = outer.built.target.clone();
    let mut peers = peers
        .into_iter()
        .map(|peer| peer.probe(console, lock))
        .collect::<Result<Vec<_>, _>>()?;
    let mut outer = outer.probe(console, lock)?.program;
    let launchers = peers
        .iter()
        .map(|_| PeerLauncher::new(console))
        .collect::<Result<Vec<_>, _>>()?;
    let bindings = bind_peers(
        &mut outer.env,
        &mut peers,
        launchers.iter().map(|launcher| launcher.path.as_path()),
    )?;
    let env = outer.env.with_additions(bindings);
    // The same map the outer program starts with is each peer plan's base.
    for (launcher, peer) in launchers.iter().zip(&peers) {
        launcher.install(console, &peer.program, &env)?;
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let ended = output::child::run_passthrough_full_env(
        console,
        &outer.path,
        &arg_refs,
        run_dir,
        &env,
        lock,
    );
    finish_run(console, &name, ended, None)
}

/// `brokkr build [NAME]`: build the target in `build_root` - the live tree,
/// or a `--commit` worktree - and copy the executable into `store`, returning
/// the copy's path.
///
/// NAME resolves as for `run`, except that a bare form with several
/// candidates is a refusal after the index: a command whose output is a path
/// has nothing to print when it chose nothing, and exiting 0 would hand a
/// script an empty value.
#[allow(clippy::too_many_arguments)]
pub fn cmd_build(
    console: &ConsoleSession,
    lock: &LockGuard,
    build_root: &Path,
    store: &Path,
    cfg: Option<&BinConfig>,
    name: Option<&str>,
    choice: Option<crate::build::RustProfile>,
    feat: &BuildArgs,
) -> Result<PathBuf, DevError> {
    let discovered = discover(console, build_root, &worktree_env(console, build_root)?)?;
    let Some(target) = resolve_target(console, &discovered, cfg, TargetName::Named(name))
        .inspect_err(|_| {
            console.run_msg(target_index(&discovered.runnables).trim_end());
        })?
    else {
        return Err(DevError::Refused(
            "no target chosen: name one (`brokkr build <name>`) or set [bin] default".into(),
        ));
    };
    let build = build_config(target, build_profile(console, cfg, choice), feat);
    let ledger = crate::build_ledger::dir_beside(store);
    let mut exe = crate::build::cargo_build(console, lock, &build, build_root, Some(&ledger))?;
    exe.snapshot(console, lock, build_root, store)
        .map(|(path, _)| path)
}

/// Spare every program in a launch before building the first. Features
/// replace a program's build and so don't enter the owner's name.
pub(crate) fn protect_programs<'a>(
    console: &ConsoleSession,
    root: &Path,
    cfg: Option<&BinConfig>,
    programs: impl IntoIterator<Item = (TargetName<'a>, crate::build::RustProfile)>,
) -> Result<(), DevError> {
    let mut programs = programs.into_iter().peekable();
    if programs.peek().is_none() {
        return Ok(());
    }
    let discovered = discover(console, root, &worktree_env(console, root)?)?;
    let mut sweeps = Vec::new();
    for (name, profile) in programs {
        // Leave the bare index to the launch itself.
        if matches!(name, TargetName::Named(None))
            && cfg.and_then(|bin| bin.default.as_ref()).is_none()
            && discovered.runnables.len() != 1
        {
            continue;
        }
        if let Some(target) = resolve_target(console, &discovered, cfg, name)? {
            sweeps.push(build_config(target, profile, &BuildArgs::default()).program_sweep()?);
        }
    }
    crate::front::active(root, sweeps);
    Ok(())
}

fn build_config(
    target: &Runnable,
    profile: crate::build::RustProfile,
    feat: &BuildArgs,
) -> crate::build::BuildConfig {
    crate::build::BuildConfig {
        package: Some(crate::build::BuildPackage::discovered(
            target.package.clone(),
            target.package_id.clone(),
        )),
        bin: (!target.example).then(|| target.name.clone()),
        example: target.example.then(|| target.name.clone()),
        features: feat.features.clone(),
        default_features: !feat.no_default,
        all_features: feat.all,
        profile,
    }
}

/// Target and workspace from the same fresh Cargo query.
pub(crate) struct BenchTarget {
    pub package: crate::build::BuildPackage,
    pub target: String,
    pub example: bool,
    pub workspace_root: PathBuf,
}

/// A script bench's build target, resolved as `brokkr build` resolves NAME
/// (`name` > `[bin] default` > the sole runnable) in `build_root`. The
/// package retains its ID from this discovery for the artifact lookup.
///
/// Read fresh rather than through the invocation's metadata cache: a bench
/// resolves once per arm, and the cache keeps the first successful snapshot,
/// so a live-tree edit between arms (a second package gaining the same
/// target name, which must refuse) would go unseen, even by an arm whose own
/// tree reads clean. A failed query is not cached either way.
/// This query supplies the target identity. A bench's rustflags subdirectory
/// is selected later, when the build recipe is known.
pub(crate) fn resolve_build_target(
    console: &ConsoleSession,
    build_root: &Path,
    cfg: Option<&BinConfig>,
    name: Option<&str>,
) -> Result<BenchTarget, DevError> {
    let pins = worktree_env(console, build_root)?;
    let env: Vec<_> = pins
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let metadata = metadata::load_fresh(console, build_root, &Query::workspace(), &env, None)?;
    let discovered = runnables_of(&metadata)?;
    let Some(target) = resolve_target(console, &discovered, cfg, TargetName::Named(name))? else {
        return Err(DevError::Refused(
            "no target chosen: name one in the bench's `target` or set [bin] default".into(),
        ));
    };
    Ok(BenchTarget {
        package: crate::build::BuildPackage::discovered(
            target.package.clone(),
            target.package_id.clone(),
        ),
        target: target.name.clone(),
        example: target.example,
        workspace_root: PathBuf::from(&metadata.workspace_root),
    })
}

/// Copy `exe` to `store/<xxh128>/<file name>` and return that path and the
/// digest naming its directory.
///
/// The cargo-uplifted path is rewritten by the next build of anything sharing
/// it, so a script holding it runs whatever was built last. The snapshot is
/// keyed by its own content: the copy is hashed, then renamed into its
/// digest directory. An earlier regular file with matching bytes and
/// permissions is reused. The file keeps its name, so it is the same executable
/// under another directory - which is all it is: a program that looks beside
/// itself for siblings or resources sees the snapshot directory. The hold
/// serializes publication with other writers and maintenance.
///
/// Also returns the source file's generation, read from the descriptor the
/// copy came from, or `None` when it changed while being copied
/// (`crate::build_ledger`).
pub(crate) fn snapshot_executable(
    console: &ConsoleSession,
    _hold: &LockGuard,
    exe: &Path,
    store: &Path,
) -> Result<(PathBuf, String, Option<crate::build_ledger::Generation>), DevError> {
    use crate::build_ledger::Generation;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let file_name = exe.file_name().ok_or_else(|| {
        DevError::Build(format!(
            "built executable has no file name: {}",
            output::path(exe)
        ))
    })?;
    let mut source = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(exe)
        .map_err(|e| DevError::io_at("cannot open executable for snapshot", exe, e))?;
    let metadata = source
        .metadata()
        .map_err(|e| DevError::io_at("cannot inspect executable for snapshot", exe, e))?;
    if !metadata.is_file() {
        return Err(DevError::Build(format!(
            "built executable is not a regular file: {}",
            output::path(exe)
        )));
    }
    // Validate the state layout before probing the filesystem to which the
    // staging copy will write. A new store can use its existing ancestor.
    let state = store.parent().unwrap_or(store);
    crate::clean::layout::ProjectState::existing_store_dir_under(state, store)?;
    crate::disk_gate::check_paths(console, &[("executable snapshot staging", store)])?;
    crate::clean::layout::store_dir_under(state, store)?;
    let permissions = metadata.permissions();
    let (staging, mut copy) = Staging::create(console, store)?;
    std::io::copy(&mut source, &mut copy).map_err(|e| {
        DevError::io_at(
            "cannot copy executable into snapshot stage",
            staging.path(),
            e,
        )
    })?;
    let generation = source
        .metadata()
        .ok()
        .map(|after| Generation::of(&after))
        .filter(|after| *after == Generation::of(&metadata));
    let digest = crate::preflight::compute_file_digest(staging.path())?;
    let digest_name = digest.to_string();
    let dir = store.join(&digest_name);
    let dest = dir.join(file_name);
    // The brokkr lock serializes cache writers. Reuse and launch by path
    // assume other processes leave this project-owned cache alone.
    ensure_cache_dir(&dir)?;
    let matching_mode = std::fs::symlink_metadata(&dest)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() == permissions.mode());
    if matching_mode
        && crate::preflight::compute_file_digest(&dest).is_ok_and(|existing| existing == digest)
    {
        crate::snapshots::hand_out(&dir)?;
        return Ok((dest, digest_name, generation));
    }
    copy.set_permissions(permissions)
        .map_err(|e| DevError::io_at("cannot set snapshot permissions", staging.path(), e))?;
    staging.publish(&copy, &dest)?;
    Ok((dest, digest_name, generation))
}

/// The canonical directory name used by the snapshot writer.
pub(crate) fn is_snapshot_dir_name(name: &str) -> bool {
    name.parse::<crate::preflight::FileDigest>()
        .is_ok_and(|digest| digest.to_string() == name)
}

/// Make a cache directory or reuse a real directory already at that path.
pub(crate) fn ensure_cache_dir(dir: &Path) -> Result<(), DevError> {
    match std::fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(dir)
                .map_err(|e| DevError::io_at("cannot inspect cache directory", dir, e))?;
            if meta.is_dir() {
                Ok(())
            } else {
                Err(DevError::io_at("cache directory is occupied at", dir, e))
            }
        }
        Err(e) => Err(DevError::io_at("cannot create cache directory", dir, e)),
    }
}

/// Whether `name` is a staging copy [`snapshot_executable`] makes,
/// `.staging-PID-N`: what a killed snapshot leaves in the artifact store,
/// which store maintenance removes (`crate::maintenance`).
/// The suffix also accepts older staging names left on disk.
pub(crate) fn is_staging_copy_name(name: &str) -> bool {
    name.strip_prefix(".staging-")
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(pid, file)| {
            !file.is_empty() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())
        })
}

/// An exclusive staging file for a snapshot or embedded launch helper.
/// Drop removes a partial or unused copy. Publication renames it into place
/// through [`crate::atomic_write::publish_prepared`], from the directory the
/// stage was created in. The stage stays private at `0600` until the caller
/// sets its final mode; the copy is rebuildable, so it is not synced.
pub(crate) struct Staging {
    console: ConsoleSession,
    path: PathBuf,
    dir: std::fs::File,
}

impl Staging {
    pub(crate) fn create(
        console: &ConsoleSession,
        dir: &Path,
    ) -> Result<(Self, std::fs::File), DevError> {
        use std::os::unix::fs::OpenOptionsExt;

        let dir_handle = open_directory(dir)
            .map_err(|e| DevError::io_at("cannot open staging directory", dir, e))?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".staging-{}-{sequence}", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            console: console.clone(),
                            path,
                            dir: dir_handle,
                        },
                        file,
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(DevError::io_at("cannot create staging file", &path, e)),
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Rename the still-open `staged` copy to `dest`. The stage is cleared
    /// only after the rename succeeds; on failure Drop removes it.
    pub(crate) fn publish(mut self, staged: &std::fs::File, dest: &Path) -> Result<(), DevError> {
        let name = |path: &Path| {
            path.file_name()
                .map(std::ffi::OsStr::to_owned)
                .ok_or_else(|| DevError::Internal(format!("{} names no file", output::path(path))))
        };
        let from = name(&self.path)?;
        let to = name(dest)?;
        let parent = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let parent = parent.unwrap_or_else(|| Path::new("."));
        let to_dir = open_directory(parent)
            .map_err(|e| DevError::io_at("cannot open publication directory", parent, e))?;
        crate::atomic_write::publish_prepared(&self.dir, &from, staged, &to_dir, &to)
            .map_err(|e| DevError::io_at("cannot publish staged executable at", dest, e))?;
        self.path.clear();
        Ok(())
    }
}

fn open_directory(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)
}

impl Drop for Staging {
    fn drop(&mut self) {
        let console = &self.console;
        if self.path.as_os_str().is_empty() {
            return;
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => console.warn(&format!(
                "could not remove executable staging copy {}: {e}",
                output::path(&self.path)
            )),
        }
    }
}

struct InstallPackage {
    name: String,
    /// Cargo's package ID, which install matches against the artifact
    /// records of its own `cargo install`.
    id: crate::cargo::metadata::PackageId,
    package_dir: PathBuf,
    /// The bins `cargo install` is predicted to install for it, or why
    /// brokkr cannot name them ([`crate::build_info::installable_bins`]).
    bins: Result<Vec<String>, DevError>,
}

/// Resolve configured install package names against one metadata snapshot:
/// package names, never bin names or directory basenames, and an unknown
/// package refused.
///
/// A package listed twice is resolved twice, so install runs it twice and
/// `--names` lists its bins twice. Collapsing repeats would change what an
/// existing `[bin] install` list does: each run evaluates `[cargo_env]` and
/// builds again, so the final files need not match a single run.
fn resolve_install_packages(
    metadata: &crate::cargo::metadata::CargoMetadata,
    runnables: &[Runnable],
    install: &[String],
) -> Result<Vec<InstallPackage>, DevError> {
    let mut out = Vec::new();
    for pkg in install {
        let selected: Vec<&Runnable> = runnables
            .iter()
            .filter(|r| !r.example && &r.package == pkg)
            .collect();
        let Some(first) = selected.first() else {
            return Err(DevError::Refused(install_entry_refusal(
                metadata, runnables, pkg,
            )));
        };
        let package = metadata
            .packages
            .iter()
            .find(|p| {
                &p.name == pkg
                    && Path::new(&p.manifest_path).parent() == Some(first.package_dir.as_path())
            })
            .ok_or_else(|| {
                DevError::Internal(format!("package '{pkg}' left the metadata snapshot"))
            })?;
        out.push(InstallPackage {
            name: pkg.clone(),
            id: package.id.clone(),
            package_dir: first.package_dir.clone(),
            bins: crate::build_info::installable_bins(package),
        });
    }
    Ok(out)
}

/// Why a `[bin] install` entry selects no bin package. Entries are package
/// names. A workspace package of that name is the entry's meaning, so its
/// missing bins lead; a bin target of that name in a package named
/// otherwise is a conditional hint, since selecting that package installs
/// every bin it has.
fn install_entry_refusal(
    metadata: &crate::cargo::metadata::CargoMetadata,
    runnables: &[Runnable],
    entry: &str,
) -> String {
    let is_member = metadata
        .packages
        .iter()
        .any(|p| p.name == entry && metadata.workspace_members.contains(&p.id));
    let mut owners: Vec<&str> = runnables
        .iter()
        .filter(|r| !r.example && r.name == entry)
        .map(|r| r.package.as_str())
        .collect();
    owners.sort_unstable();
    owners.dedup();
    let lead = if is_member {
        format!("[bin] install names package '{entry}', which has no bin target")
    } else {
        format!("[bin] install names '{entry}', which is no package in this workspace")
    };
    let quoted = |names: &[&str]| {
        names
            .iter()
            .map(|p| format!("'{p}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match owners.as_slice() {
        [] => lead,
        [owner] => format!(
            "{lead}; if you meant the bin target '{entry}', select its package \
             '{owner}', which installs every bin that package has"
        ),
        many => format!(
            "{lead}; a bin target '{entry}' is in packages {}, and install \
             entries select packages",
            quoted(many)
        ),
    }
}

/// The configured install selection before exclusions, in install order:
/// the `install` names as authored, repeats included, then every
/// bin-carrying member `install_paths` selects that `install` does not name,
/// once each, ordered by package directory.
///
/// Each glob must select a member, and one carrying a bin target; members
/// it selects without one are left out, as the key promises bin packages.
fn configured_install(
    metadata: &crate::cargo::metadata::CargoMetadata,
    runnables: &[Runnable],
    cfg: &BinConfig,
) -> Result<Vec<String>, DevError> {
    let field = "[bin] install_paths";
    let carries_bins = |name: &str| runnables.iter().any(|r| !r.example && r.package == name);
    let mut discovered = Vec::new();
    for matched in crate::member_paths::match_members(metadata, &cfg.install_paths, field)? {
        if matched.members.is_empty() {
            return Err(DevError::Refused(crate::member_paths::dead_glob(
                field,
                matched.glob,
            )));
        }
        let bins: Vec<_> = matched
            .members
            .into_iter()
            .filter(|pkg| carries_bins(&pkg.name))
            .collect();
        if bins.is_empty() {
            return Err(DevError::Refused(format!(
                "{field} entry {:?} selects workspace members, but none carries a bin target",
                matched.glob
            )));
        }
        discovered.extend(bins);
    }
    discovered.retain(|pkg| !cfg.install.contains(&pkg.name));
    discovered.sort_by_key(|pkg| crate::member_paths::relative_dir(&metadata.workspace_root, pkg));
    discovered.dedup_by(|a, b| a.id == b.id);
    let mut out = cfg.install.clone();
    out.extend(discovered.into_iter().map(|pkg| pkg.name.clone()));
    Ok(out)
}

/// Drop `install_except`'s packages from a resolved selection. Each entry
/// must name a package the selection holds, and something must remain.
fn apply_install_except<T>(
    selected: Vec<T>,
    name: impl Fn(&T) -> &str,
    except: &[String],
) -> Result<Vec<T>, DevError> {
    if let Some(stale) = except
        .iter()
        .find(|pkg| !selected.iter().any(|s| name(s) == pkg.as_str()))
    {
        return Err(DevError::Refused(format!(
            "[bin] install_except names '{stale}', which [bin] install and \
             install_paths do not select"
        )));
    }
    let kept: Vec<T> = selected
        .into_iter()
        .filter(|s| !except.iter().any(|pkg| pkg == name(s)))
        .collect();
    if kept.is_empty() {
        return Err(DevError::Refused(
            "[bin] install_except removes every package [bin] install and \
             install_paths select - nothing is left to install"
                .into(),
        ));
    }
    Ok(kept)
}

/// The package names `brokkr install` installs under a configuration that
/// uses `install_paths` or `install_except`, once each in install order, for
/// the member check that install implies. Resolved and validated as install
/// resolves them.
pub(crate) fn install_member_names(
    metadata: &crate::cargo::metadata::CargoMetadata,
    cfg: &BinConfig,
) -> Result<Vec<String>, DevError> {
    let Discovered { runnables, .. } = runnables_of(metadata)?;
    let configured = configured_install(metadata, &runnables, cfg)?;
    let resolved = resolve_install_packages(metadata, &runnables, &configured)?;
    let mut names = Vec::new();
    for package in apply_install_except(resolved, |p| &p.name, &cfg.install_except)? {
        if !names.contains(&package.name) {
            names.push(package.name);
        }
    }
    Ok(names)
}

/// The packages `install` installs: `[bin] install` and `install_paths` less
/// `install_except`, or the workspace's sole bin-carrying package; and
/// metadata's `workspace_root`.
fn select_install_packages(
    console: &ConsoleSession,
    build_root: &Path,
    cfg: Option<&BinConfig>,
) -> Result<(Vec<InstallPackage>, PathBuf), DevError> {
    let metadata = metadata::load(console, build_root, Query::workspace(), &[], None)?;
    let Discovered {
        runnables,
        workspace_root,
        ..
    } = runnables_of(&metadata)?;
    let bins: Vec<&Runnable> = runnables.iter().filter(|r| !r.example).collect();

    if let Some(cfg) = cfg.filter(|c| c.selects_install()) {
        // Every configured package resolves before any is excluded, so an
        // exclusion cannot hide a stale name.
        let configured = configured_install(&metadata, &runnables, cfg)?;
        let resolved = resolve_install_packages(&metadata, &runnables, &configured)?;
        let selected = apply_install_except(resolved, |p| &p.name, &cfg.install_except)?;
        return Ok((selected, workspace_root));
    }
    // Auto: exactly one package with bin targets.
    let mut pkgs: Vec<&Runnable> = Vec::new();
    for r in &bins {
        if !pkgs.iter().any(|p| p.package == r.package) {
            pkgs.push(r);
        }
    }
    let install = match pkgs.as_slice() {
        [] => {
            return Err(DevError::Refused(
                "no bin targets in this workspace - nothing to install".into(),
            ));
        }
        [one] => vec![one.package.clone()],
        many => {
            let mut msg = format!("{} packages carry bin targets:\n", many.len());
            for r in many {
                msg.push_str(&format!("  {}\n", r.package));
            }
            msg.push_str(
                "list the ones to install under [bin] install, or select them by \
                 directory with [bin] install_paths",
            );
            return Err(DevError::Refused(msg));
        }
    };
    let selected = resolve_install_packages(&metadata, &runnables, &install)?;
    Ok((selected, workspace_root))
}

/// Include the separate front-end workspace in both the audit and the install.
/// Resolve it from its own directory so cargo reads its release channel.
fn install_selection(
    console: &ConsoleSession,
    build_root: &Path,
    cfg: Option<&BinConfig>,
) -> Result<(Vec<InstallPackage>, PathBuf), DevError> {
    let (mut packages, root) = select_install_packages(console, build_root, cfg)?;
    if cfg.is_some_and(|c| c.bootstrap_cargo_front) {
        let dir = root.join("cargo-front");
        let (mut front, workspace) = select_install_packages(console, &dir, None)?;
        if workspace != dir
            || !matches!(front.as_slice(), [p] if p.name == brokkr_build_plan::FRONT_END)
        {
            return Err(DevError::Refused(
                "expected the brokkr-cargo workspace in cargo-front/".into(),
            ));
        }
        front.append(&mut packages);
        packages = front;
    }
    Ok((packages, root))
}

/// Refuse `brokkr install` for a project whose `[bin] install_enabled` is
/// `false`, whatever its selection keys say. Dispatch calls it before the
/// lock, and answers `install --names` with an empty listing instead.
pub fn require_install_enabled(cfg: Option<&BinConfig>) -> Result<(), DevError> {
    if cfg.is_some_and(BinConfig::install_disabled) {
        return Err(DevError::Refused(
            "[bin] install_enabled = false - this project is not installed with brokkr install"
                .into(),
        ));
    }
    Ok(())
}

/// `brokkr install --names`: the bin names `install` installs, one per line
/// on stdout, in package order. Dispatch handles the tree policy needed for
/// metadata. A package whose bins brokkr cannot name refuses the whole listing:
/// a partial one would hide a binary from whoever audits the list.
pub fn cmd_install_names(
    console: &ConsoleSession,
    build_root: &Path,
    cfg: Option<&BinConfig>,
) -> Result<(), DevError> {
    let (selected, _) = install_selection(console, build_root, cfg)?;
    let mut names = Vec::new();
    for package in selected {
        names.extend(package.bins?);
    }
    // Best-effort, like the version banner: a reader that closes early
    // (`| head`) has what it asked for, and failing the listing there would
    // change a status scripts already rely on. Each failed record warns.
    for name in names {
        console.data_stdout(&name);
    }
    Ok(())
}

/// `brokkr install`: install `[bin] install`'s packages, or the sole
/// bin-carrying package, via `cargo install [--debug] --locked --path
/// <pkg dir>`.
///
/// `--locked` is the default because `cargo install --path` otherwise
/// ignores the workspace `Cargo.lock` entirely and re-resolves every
/// dependency to the newest semver-compatible version. Every other brokkr
/// path - `check`, `test`, `run`, the member-check phase - reads the
/// lockfile, so without it `install` is the one command that ships a
/// dependency set no gate ever validated, and an upstream crate publishing
/// a breaking minor breaks the deploy of a tree nobody touched. Whatever
/// `check` was green on is what gets installed.
///
/// `unlocked` restores cargo's default. A tree with no `Cargo.lock` is
/// re-resolved either way - cargo refuses `--locked` without one - and says
/// so rather than failing.
///
/// `steps` are the project's `[[install]]` steps: checked (and interrupted
/// copies recovered) before the first package, run in order after the last
/// one succeeded. See [`crate::install_step`].
pub fn cmd_install(
    console: &ConsoleSession,
    build_root: &Path,
    cfg: Option<&BinConfig>,
    steps: Option<crate::install_step::Steps<'_>>,
    choice: Option<crate::build::RustProfile>,
    unlocked: bool,
    lock: &LockGuard,
) -> Result<(), DevError> {
    // Resolve the profile once and share it across all install packages.
    let profile = crate::build_purpose::Profile::from(crate::build_purpose::install_profile(
        console, cfg, choice,
    ));
    let (selected, workspace_root) = install_selection(console, build_root, cfg)?;
    // Sampled here, under the lock and before anything installs: each
    // package's stamp names its own checkout, which need not be the build
    // root's (`crate::build_info`).
    let mut stamps = Vec::with_capacity(selected.len());
    for package in &selected {
        stamps.push(crate::build_info::sample(
            console,
            &package.package_dir,
            build_root,
        )?);
    }
    let plan = crate::install_step::preflight(console, lock, steps, build_root)?;

    // A lock cargo cannot find is a lock `--locked` would only make it abort
    // over. Look where cargo does: each regular package is a member
    // of one workspace, and `cargo install --path <member>` reads that
    // workspace's `Cargo.lock` at metadata's `workspace_root` - not the member
    // directory, and not wherever brokkr happened to be invoked from.
    // Stable Cargo has no other lockfile location for a workspace member.
    let has_lock = workspace_root.join("Cargo.lock").is_file();
    // Plan every package before the first `cargo install` publishes
    // anything: arguments, root and whether objcopy is needed, so a path
    // Cargo cannot take, a config read that fails or a host without objcopy
    // stops the install while nothing has changed. What Cargo decides
    // itself (a bin another package already owns, a failed build) still
    // surfaces in the loop, and a failure there leaves earlier packages
    // installed. There is no resume record: a rerun is a fresh install from
    // the inputs of that moment over whatever the failed run left, which is
    // what Cargo itself does after it replaces some bins and fails on one.
    let (own_front, bootstrap_front) = front_install(&selected, &workspace_root, cfg);
    let mut planned = Vec::with_capacity(selected.len());
    let mut needs_objcopy = false;
    for (index, (package, stamp)) in selected.into_iter().zip(stamps).enumerate() {
        let bootstrap = index == 0 && bootstrap_front;
        let (cwd, install_profile, locked) = if bootstrap {
            (
                package.package_dir.clone(),
                &crate::build_purpose::Profile::Release,
                true,
            )
        } else {
            (build_root.to_owned(), &profile, !unlocked && has_lock)
        };
        let (cargo_args, env, publication) =
            install_args(&cwd, &package.package_dir, install_profile, locked)?;
        // A prediction of no bins, or none brokkr can make, does not
        // require objcopy up front: Cargo may publish nothing, and that
        // install succeeds without binutils today.
        needs_objcopy |= stamp.is_some()
            && matches!(publication, Publication::Known { stamp: true, .. })
            && package.bins.as_ref().is_ok_and(|bins| !bins.is_empty());
        planned.push((package, stamp, publication, cargo_args, env, cwd, bootstrap));
    }
    check_install_publication(
        console,
        planned.iter().map(|(_, _, publication, ..)| publication),
    )?;
    let mut objcopy = if needs_objcopy {
        Some(crate::build_info::objcopy()?)
    } else {
        None
    };

    let mut front_dir = None;
    let mut cli_dir = None;
    for (package, stamp, publication, mut cargo_args, mut env, cwd, bootstrap) in planned {
        if !bootstrap && !unlocked && !has_lock {
            console.run_msg(&format!(
                "no Cargo.lock for {} - installing with cargo's own \
                 dependency resolution, not the one check validated",
                package.name
            ));
        }
        // Plain cargo install must work without any usable front end.
        let _scratch = if bootstrap {
            Some(crate::front::bootstrap(console, &cwd, &mut env)?)
        } else {
            let pins = build_for_install(
                console,
                lock,
                &package.name,
                &profile,
                !unlocked && has_lock,
                &env,
                build_root,
            )?;
            env.extend(prebuild_pins(pins, &mut cargo_args)?);
            None
        };
        let (stdout, _) = crate::build::cargo_captured(
            console,
            lock,
            &cargo_args,
            crate::build::CargoCaptureEnv::Evaluate(&env),
            &cwd,
            &format!("cargo install failed for {}", package.name),
            crate::build::CompilerWarnings::LeaveToRun,
        )?;
        stamp_installed(
            console,
            &package,
            stamp.as_ref(),
            &publication,
            &stdout,
            &mut objcopy,
        )?;
        if own_front && let Publication::Known { bin, .. } = publication {
            if package.name == brokkr_build_plan::FRONT_END {
                front_dir = Some(bin);
            } else if package.name == "brokkr" && package.package_dir == workspace_root {
                cli_dir = Some(bin);
            }
        }
    }
    plan.execute(console, lock)?;
    finish_front_install(console, front_dir.as_deref(), cli_dir.as_deref());
    Ok(())
}

fn finish_front_install(
    console: &ConsoleSession,
    front_dir: Option<&Path>,
    cli_dir: Option<&Path>,
) {
    if let Some(dir) = front_dir {
        if cli_dir == Some(dir) {
            crate::restart::publish(console, dir);
        }
        if let Err(error) = expire_fronts(dir) {
            console.warn(&format!("cannot retire old cargo front ends: {error}"));
        }
    }
}

/// Whether we are installing brokkr's own front end and whether plain
/// Cargo must install the first package.
fn front_install(
    selected: &[InstallPackage],
    workspace_root: &Path,
    cfg: Option<&BinConfig>,
) -> (bool, bool) {
    let own = selected.first().is_some_and(|p| {
        p.name == brokkr_build_plan::FRONT_END
            && p.package_dir == workspace_root.join("cargo-front")
            && crate::main_parts::own_manifests(workspace_root)
    });
    // A manual install of brokkr alone has no matching planner yet.
    let bootstrap_front = cfg.is_some_and(|c| c.bootstrap_cargo_front)
        || (own
            && !crate::front::program().is_ok_and(|p| p.ends_with(brokkr_build_plan::COMPATIBLE)));
    (own, bootstrap_front)
}

/// Replacing the plain name drops a hard link and advances ctime. Even a
/// years-old installation therefore gets the entire grace period.
fn expire_fronts(dir: &Path) -> Result<(), DevError> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    retire_before(
        dir,
        i64::try_from(now.as_secs()).unwrap_or_default() - 30 * 24 * 60 * 60,
    )
}

fn retire_before(dir: &Path, cutoff: i64) -> Result<(), DevError> {
    use std::os::unix::fs::MetadataExt as _;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != brokkr_build_plan::COMPATIBLE
            && name
                .to_str()
                .is_some_and(brokkr_build_plan::compatibility_name)
        {
            let meta = entry.metadata()?;
            if meta.is_file() && meta.nlink() == 1 && meta.ctime() < cutoff {
                std::fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

/// Install the root package without a front end. Pin the destination so the
/// caller can exec the replacement even when PATH points at another brokkr.
pub(crate) fn install_self(
    console: &ConsoleSession,
    lock: &LockGuard,
    dir: &Path,
) -> Result<PathBuf, DevError> {
    let (args, mut env, publication) =
        install_args(dir, dir, &crate::build_purpose::Profile::Release, true)?;
    let bin = match &publication {
        Publication::Known { bin, .. } => bin,
        Publication::Unknown(why) => {
            return Err(DevError::Refused(format!(
                "cannot locate the replacement brokkr ({why}) - set CARGO_INSTALL_ROOT"
            )));
        }
    };
    check_install_publication(console, std::iter::once(&publication))?;
    let _scratch = crate::front::bootstrap(console, dir, &mut env)?;
    crate::build::cargo_captured(
        console,
        lock,
        &args,
        crate::build::CargoCaptureEnv::Evaluate(&env),
        dir,
        "brokkr self-install failed",
        crate::build::CompilerWarnings::LeaveToRun,
    )?;
    Ok(bin.join("brokkr"))
}

/// Cargo arguments, environment changes and publication directories.
type InstallArgs = (Vec<String>, Vec<(String, String)>, Publication);

/// `cargo install` of the package in `dir`.
fn install_args(
    cwd: &Path,
    dir: &Path,
    profile: &crate::build_purpose::Profile,
    locked: bool,
) -> Result<InstallArgs, DevError> {
    let mut args = vec![
        "install".into(),
        "--color=never".into(),
        "--message-format=json".into(),
    ];
    // Cargo always reinstalls a successful --path install, even when its build
    // artifacts are fresh, so stamping sees the new file.
    let shape = crate::build_purpose::resolve(crate::build_purpose::Request {
        purpose: crate::build_purpose::Purpose::Install,
        profile: profile.clone(),
        // Cargo parses --path and --root as UTF-8. Pass the original spelling
        // or report the path before Cargo can install elsewhere.
        packages: vec!["--path".into(), crate::utf8_path::path_string(dir)?],
        features: crate::build_purpose::Features::default(),
        resolve: Vec::new(),
        targets: Vec::new(),
        env: Vec::new(),
    });
    args.extend(shape.args);
    if locked {
        args.push("--locked".into());
    }
    // [cargo_env] cannot supply CARGO_INSTALL_ROOT or change Cargo's home.
    let env_refs: Vec<_> = shape
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let root =
        crate::build_info::install_root(cwd, dir, crate::rustflags::EffectiveEnv::new(&env_refs))?;
    if let InstallRoot::Default(path) = &root {
        args.push("--root".into());
        args.push(crate::utf8_path::path_string(path)?);
    }
    Ok((args, shape.env, Publication::new(root)))
}

/// Build a package's programs through the front end, where cargo's own install
/// then finds them fresh.
fn build_for_install(
    console: &ConsoleSession,
    lock: &LockGuard,
    package: &str,
    profile: &crate::build_purpose::Profile,
    locked: bool,
    env: &[(String, String)],
    build_root: &Path,
) -> Result<Option<crate::build::Prebuild>, DevError> {
    let mut args: Vec<String> = vec![
        "build".into(),
        "--color=never".into(),
        "--message-format=json".into(),
    ];
    args.extend(crate::build_purpose::profile_args(
        crate::build_purpose::Purpose::Build,
        profile,
    ));
    args.extend(["-p".into(), package.to_owned(), "--bins".into()]);
    if locked {
        args.push("--locked".into());
    }
    let (_, cargo_dir) = crate::build::cargo_captured(
        console,
        lock,
        &args,
        crate::build::CargoCaptureEnv::Evaluate(env),
        build_root,
        &format!("cargo build failed for {package}"),
        crate::build::CompilerWarnings::Print,
    )?;
    Ok(cargo_dir)
}

fn prebuild_pins(
    dir: Option<crate::build::Prebuild>,
    args: &mut Vec<String>,
) -> Result<Vec<(String, String)>, DevError> {
    let dir = dir.ok_or_else(|| DevError::Internal("missing prebuild directory".into()))?;
    crate::front::pin_freshness(args, dir.checksums);
    crate::front::pins(&dir.dir)
}

enum Publication {
    Known {
        ledger: PathBuf,
        bin: PathBuf,
        stamp: bool,
    },
    Unknown(String),
}

impl Publication {
    fn new(root: InstallRoot) -> Self {
        let (ledger, stamp) = match root {
            InstallRoot::Default(path) => (path, true),
            InstallRoot::Environment(path) => (path, false),
            InstallRoot::Overridden(why) => return Self::Unknown(why),
        };
        // Cargo 39eba940b: InstallTracker::load opens the ledger under the
        // spelled root. install_one normalizes root/bin
        // lexically before staging and renaming, even across symlink/..
        let bin = crate::rustflags::lexical_normalize(&ledger.join("bin"));
        Self::Known { ledger, bin, stamp }
    }
}

/// Check each known publication root before the first package installs.
/// Cargo writes its ledger at the root and stages binaries in bin, which
/// can reach a separate mount. Cargo's stable CLI has no read-only query
/// for the effective publication root of an install recipe.
fn check_install_publication<'a>(
    console: &ConsoleSession,
    planned: impl Iterator<Item = &'a Publication>,
) -> Result<(), DevError> {
    let mut paths = Vec::new();
    for publication in planned {
        match publication {
            Publication::Unknown(why) => console.warn(&format!(
                "could not resolve Cargo install publication directories ({why})"
            )),
            Publication::Known { ledger, bin, stamp } => {
                let binaries = ("Cargo install binaries", bin.as_path());
                if *stamp && !paths.contains(&binaries) {
                    // Reclaim killed stamps' stages before checking space.
                    crate::build_info::sweep_stages(console, bin);
                }
                for entry in [("Cargo install ledger", ledger.as_path()), binaries] {
                    if !paths.contains(&entry) {
                        paths.push(entry);
                    }
                }
            }
        }
    }
    crate::disk_gate::check_paths(console, &paths)
}

/// Stamp the bins cargo just installed for `package`, or say why they carry
/// no stamp. A stamp brokkr should write and cannot fails the install: the
/// file is already in place, unstamped, and a fleet audit reads it as
/// unknown, so the failure has to be as loud as a failed build.
///
/// The bins are the ones Cargo's own artifact records name for the package's
/// ID, at the normalized `ROOT/bin/` under the executable's file name, which is what Cargo
/// copies; the feature model behind `--names` is only compared, never
/// trusted. Every destination is bound, opened and checked, before the first
/// is stamped, and each is replaced only while its name still holds the
/// bound file (`crate::build_info::BinDir`). That the bound file is the one
/// this `cargo install` wrote rests on the precondition that nothing else
/// installs into the root while a brokkr command runs; Cargo's tracker lock
/// ends with its own run.
fn stamp_installed(
    console: &ConsoleSession,
    package: &InstallPackage,
    stamp: Option<&crate::build_info::Stamp>,
    publication: &Publication,
    cargo_stdout: &[u8],
    objcopy: &mut Option<PathBuf>,
) -> Result<(), DevError> {
    let Some(stamp) = stamp else {
        console.run_msg(&format!(
            "{} is not in a git checkout with a commit - its bins carry no build stamp",
            package.name
        ));
        return Ok(());
    };
    let bin_path = match publication {
        Publication::Known {
            bin, stamp: true, ..
        } => bin,
        other => {
            let why = match other {
                Publication::Known { .. } => "CARGO_INSTALL_ROOT is set",
                Publication::Unknown(why) => why.as_str(),
            };
            console.warn(&format!(
                "{why}, so cargo chose where {}'s bins went - they carry no build stamp",
                package.name
            ));
            return Ok(());
        }
    };
    let built = crate::executable_artifact::package_bins(cargo_stdout, &package.id)?;
    let mut names: Vec<&str> = built.iter().map(|a| a.target.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    if let Ok(predicted) = &package.bins {
        let mut predicted: Vec<&str> = predicted.iter().map(String::as_str).collect();
        predicted.sort_unstable();
        if predicted != names {
            console.warn(&format!(
                "cargo built {} for {}, where install --names lists {}; \
                 the listing is wrong for this package",
                list_or_none(&names),
                package.name,
                list_or_none(&predicted)
            ));
        }
    }
    let bin_dir = if built.is_empty() {
        None
    } else {
        crate::build_info::BinDir::open(bin_path)?
    };
    let mut targets = Vec::with_capacity(built.len());
    for artifact in &built {
        let bin = &artifact.target;
        let file = artifact.path.file_name().ok_or_else(|| {
            DevError::Build(format!(
                "cargo reported bin {bin} of {} at {}, which has no file name",
                package.name,
                output::path(&artifact.path)
            ))
        })?;
        let Some(dir) = &bin_dir else {
            return Err(DevError::Build(format!(
                "cargo built {bin} for {}, but {} is not there to stamp",
                package.name,
                output::path(&bin_path.join(file))
            )));
        };
        let bound = dir.bind(file).map_err(|why| {
            DevError::Build(format!(
                "{bin} is installed but unstamped, so it reads as unknown: {why}"
            ))
        })?;
        targets.push((bin, bound));
    }
    let Some(bin_dir) = &bin_dir else {
        return Ok(());
    };
    if targets.is_empty() {
        return Ok(());
    }
    let objcopy = match objcopy {
        Some(path) => path.clone(),
        None => objcopy.insert(crate::build_info::objcopy()?).clone(),
    };
    for (bin, bound) in &mut targets {
        bin_dir
            .stamp(console, &objcopy, bound, stamp.content.as_bytes())
            .map_err(|e| {
                DevError::Build(format!(
                    "{bin} is installed but unstamped, so it reads as unknown: {e}"
                ))
            })?;
    }
    console.run_msg(&format!(
        "stamped {} with {}",
        names.join(", "),
        stamp.content.trim_end()
    ));
    Ok(())
}

fn list_or_none(names: &[&str]) -> String {
    if names.is_empty() {
        "no bins".to_owned()
    } else {
        names.join(", ")
    }
}

/// Spawn cargo with inherited stdio and return its exit code. A signal death
/// is an `Err` (`DevError::Subprocess`, from the passthrough runner); a
/// non-zero exit is the caller's to map, since `run` propagates it and
/// `install` reports it.
///
/// Goes through [`output::run_passthrough_in`] (cargo spawn profile) rather than a bare
/// `Command::status()`. A `brokkr run` child is a real, long-running workload,
/// and a bare status call leaves brokkr with the default SIGTERM disposition:
/// `brokkr kill` signals brokkr's PID alone, so brokkr dies and the child is
/// orphaned and keeps running. The passthrough runner installs a `SigtermGuard`,
/// marks the child for the OOM killer ahead of brokkr, and publishes its PID
/// into the lockfile so `kill --hard` and `brokkr lock` can see it.
///
/// No `current_dir`: the build root is the process's working directory.
pub(crate) fn run_cargo(
    console: &ConsoleSession,
    args: &[String],
    lock: Option<&crate::lockfile::LockGuard>,
) -> Result<i32, DevError> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    output::run_passthrough_in(
        console,
        "cargo",
        &arg_refs,
        None,
        &[],
        output::SpawnProfile::Cargo { phase: None },
        lock,
    )
    .map(|out| out.ending.exit_code().unwrap_or(EXIT_SUCCESS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProcessVerdict;

    #[test]
    fn only_retired_fronts_age_out() -> Result<(), DevError> {
        let dir = crate::test_scratch::SCRATCH.dir("runnables", "retire");
        let old = dir.join(format!("brokkr-cargo-{}", "0".repeat(64)));
        let current = dir.join(format!("brokkr-cargo-{}", "1".repeat(64)));
        let own = dir.join(brokkr_build_plan::COMPATIBLE);
        let other = dir.join("brokkr-cargo-other");
        for file in [&old, &current, &own, &other] {
            std::fs::write(file, "")?;
        }
        std::fs::hard_link(&current, dir.join("brokkr-cargo"))?;
        retire_before(&dir, 0)?;
        assert!(old.exists());
        retire_before(&dir, i64::MAX)?;
        assert!(!old.exists());
        assert!(own.exists() && current.exists() && other.exists());
        Ok(())
    }

    #[test]
    fn publication_keeps_the_ledger_spelling_and_normalizes_only_bins() -> std::io::Result<()> {
        let cwd = crate::test_scratch::SCRATCH.dir("runnables", "publication");
        std::fs::create_dir_all(cwd.join("storage/nested"))?;
        std::fs::create_dir_all(cwd.join("storage/registry/bin"))?;
        std::fs::create_dir_all(cwd.join("registry/bin"))?;
        std::os::unix::fs::symlink("storage/nested", cwd.join("linked"))?;
        let root = cwd.join("linked/../registry");
        for (choice, expected_stamp) in [
            (InstallRoot::Default(root.clone()), true),
            (InstallRoot::Environment(root.clone()), false),
        ] {
            let Publication::Known { ledger, bin, stamp } = Publication::new(choice) else {
                panic!("known install root");
            };
            assert_eq!(stamp, expected_stamp);
            assert_eq!(ledger, root);
            assert_eq!(
                ledger.canonicalize()?,
                cwd.join("storage/registry").canonicalize()?
            );
            assert_eq!(bin, cwd.join("registry/bin"));
            assert_ne!(bin.canonicalize()?, ledger.join("bin").canonicalize()?);
        }
        Ok(())
    }

    #[test]
    fn plain_and_confirmed_launches_forward_the_program_exit() {
        let console = &crate::output::ConsoleSession::new();
        let elapsed = Duration::from_millis(42);
        for code in [0, 1, 10, 42, 101, 124, 127, 130, 255] {
            for receipt in [None, Some(Receipt::Exec)] {
                assert_eq!(
                    runtime_line("app", code, elapsed, receipt.as_ref()).ok(),
                    Some(format!("app finished after 42ms (exit {code})"))
                );
            }
            let ended = PassthroughOutput {
                ending: output::child::Ending::Exited(code),
                elapsed,
            };
            let result = finish_run(console, "app", Ok(ended), None);
            let verdict = ProcessVerdict::from_result(&result);
            assert_eq!(verdict.code(), code);
        }
    }

    #[test]
    fn unverified_handoffs_never_narrate_the_program_finishing() {
        let elapsed = Duration::from_millis(42);
        let line = |code, receipt| runtime_line("app", code, elapsed, Some(&receipt));
        assert_eq!(
            line(101, Receipt::Missing).as_deref().ok(),
            Some("cargo ended after 42ms with no launch receipt for app (exit 101)")
        );
        for state in [Receipt::SetupFailed, Receipt::ExecFailed] {
            assert!(matches!(
                line(127, state),
                Err(DevError::Diagnostic(message)) if message == "brokkr-launch could not start app"
            ));
        }
        for code in [0, 42, 127] {
            assert!(matches!(
                line(code, Receipt::Missing),
                Err(DevError::Internal(message))
                    if message.contains("no brokkr-launch receipt")
                        && message.contains(&format!("(exit {code})"))
            ));
        }
        assert!(matches!(
            line(101, Receipt::Arrived),
            Err(DevError::Internal(message)) if message.contains("recorded arrival")
        ));
    }

    /// One package `app` with the given `(name, kind, crate_types)` targets.
    #[allow(clippy::unwrap_used)]
    fn discovered(targets: &[(&str, &str, &[&str])]) -> Discovered {
        let targets: Vec<serde_json::Value> = targets
            .iter()
            .map(|(name, kind, crate_types)| {
                serde_json::json!({ "name": name, "kind": [kind], "crate_types": crate_types })
            })
            .collect();
        let meta = serde_json::json!({
            "packages": [{
                "id": "path+file:///x/app#app@0.1.0", "name": "app",
                "manifest_path": "/x/app/Cargo.toml", "targets": targets,
            }],
            "workspace_members": ["path+file:///x/app#app@0.1.0"],
            "workspace_root": "/x",
        });
        let meta: crate::cargo::metadata::CargoMetadata = serde_json::from_value(meta).unwrap();
        runnables_of(&meta).unwrap()
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn install_entry_refusal_leads_with_the_package_and_hints_at_bin_owners() {
        let pkg = |name: &str, targets: serde_json::Value| {
            serde_json::json!({
                "id": name, "name": name,
                "manifest_path": format!("/x/{name}/Cargo.toml"),
                "targets": targets,
            })
        };
        let bin = |name: &str| serde_json::json!({ "name": name, "kind": ["bin"], "crate_types": ["bin"] });
        let example = |name: &str| serde_json::json!({ "name": name, "kind": ["example"], "crate_types": ["bin"] });
        let lib = |name: &str| serde_json::json!({ "name": name, "kind": ["lib"], "crate_types": ["lib"] });
        let meta = serde_json::json!({
            "packages": [
                pkg("cli", serde_json::json!([bin("whistle"), bin("dup"), example("demo")])),
                pkg("other", serde_json::json!([bin("dup")])),
                pkg("core", serde_json::json!([lib("core"), bin("tool")])),
                pkg("tool", serde_json::json!([lib("tool")])),
            ],
            "workspace_members": ["cli", "other", "core", "tool"],
            "workspace_root": "/x",
        });
        let meta: crate::cargo::metadata::CargoMetadata = serde_json::from_value(meta).unwrap();
        let found = runnables_of(&meta).unwrap();
        let refusal = |entry| install_entry_refusal(&meta, &found.runnables, entry);
        assert_eq!(
            refusal("whistle"),
            "[bin] install names 'whistle', which is no package in this workspace; \
             if you meant the bin target 'whistle', select its package 'cli', \
             which installs every bin that package has"
        );
        assert_eq!(
            refusal("tool"),
            "[bin] install names package 'tool', which has no bin target; \
             if you meant the bin target 'tool', select its package 'core', \
             which installs every bin that package has"
        );
        assert_eq!(
            refusal("dup"),
            "[bin] install names 'dup', which is no package in this workspace; \
             a bin target 'dup' is in packages 'cli', 'other', and install \
             entries select packages"
        );
        for entry in ["demo", "nothing"] {
            assert_eq!(
                refusal(entry),
                format!("[bin] install names '{entry}', which is no package in this workspace")
            );
        }
    }

    /// A workspace for install selection: bins under bins/ (one a library),
    /// a library under crates/, a tool bin outside both.
    #[allow(clippy::unwrap_used)]
    fn install_workspace() -> crate::cargo::metadata::CargoMetadata {
        let pkg = |name: &str, dir: &str, kind: &str| {
            serde_json::json!({
                "id": name, "name": name,
                "manifest_path": format!("/x/{dir}/Cargo.toml"),
                "targets": [{ "name": name, "kind": [kind], "crate_types": [kind] }],
            })
        };
        let meta = serde_json::json!({
            "packages": [
                pkg("zeta", "bins/zeta", "bin"),
                pkg("alpha", "bins/alpha", "bin"),
                pkg("helper", "bins/helper", "lib"),
                pkg("core", "crates/core", "lib"),
                pkg("tool", "tools/tool", "bin"),
            ],
            "workspace_members": ["zeta", "alpha", "helper", "core", "tool"],
            "workspace_root": "/x",
        });
        serde_json::from_value(meta).unwrap()
    }

    fn install_cfg(install: &[&str], paths: &[&str], except: &[&str]) -> BinConfig {
        let list = |s: &[&str]| s.iter().map(|s| (*s).to_owned()).collect();
        BinConfig {
            install: list(install),
            install_paths: list(paths),
            install_except: list(except),
            ..BinConfig::default()
        }
    }

    fn configured(install: &[&str], paths: &[&str]) -> Result<Vec<String>, DevError> {
        let meta = install_workspace();
        let d = runnables_of(&meta)?;
        configured_install(&meta, &d.runnables, &install_cfg(install, paths, &[]))
    }

    /// Names first as authored, repeats kept; then each bin member the
    /// globs select, once, by directory, skipping libraries and named ones.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn install_paths_append_bin_members_once_by_directory() {
        assert_eq!(configured(&[], &["bins/*"]).unwrap(), ["alpha", "zeta"]);
        assert_eq!(
            configured(&["tool", "tool", "zeta"], &["bins/*", "bins/a*"]).unwrap(),
            ["tool", "tool", "zeta", "alpha"]
        );
        let dead = configured(&[], &["bin/*"]).unwrap_err().to_string();
        assert!(dead.contains("matches no workspace member"), "{dead}");
        let libs = configured(&[], &["crates/*"]).unwrap_err().to_string();
        assert!(libs.contains("none carries a bin target"), "{libs}");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn install_except_narrows_the_selection_and_must_leave_something() {
        let meta = install_workspace();
        let names = |install: &[&str], paths: &[&str], except: &[&str]| {
            install_member_names(&meta, &install_cfg(install, paths, except))
        };
        assert_eq!(names(&[], &["bins/*"], &["zeta"]).unwrap(), ["alpha"]);
        // Every occurrence goes, and the member check needs no repeats.
        assert_eq!(
            names(&["tool", "tool", "alpha"], &[], &["alpha"]).unwrap(),
            ["tool"]
        );
        let stale = names(&[], &["bins/*"], &["tool"]).unwrap_err().to_string();
        assert!(stale.contains("do not select"), "{stale}");
        let empty = names(&["alpha"], &[], &["alpha"]).unwrap_err().to_string();
        assert!(empty.contains("nothing is left"), "{empty}");
        // A stale explicit name is refused even when excluded.
        let hidden = names(&["ghost", "alpha"], &[], &["ghost"])
            .unwrap_err()
            .to_string();
        assert!(hidden.contains("ghost"), "{hidden}");
    }

    /// A library example has no executable: it is no candidate for the
    /// index, the sole-runnable shortcut or a shared name, and naming it
    /// alone refuses at resolution rather than after a build.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_library_example_is_never_a_runnable() {
        let console = &crate::output::ConsoleSession::new();
        let d = discovered(&[
            ("app", "bin", &["bin"]),
            ("plugin", "example", &["cdylib"]),
            ("app", "example", &["rlib"]),
            ("mixed", "example", &["bin", "rlib"]),
            ("demo", "example", &["bin"]),
        ]);
        let names: Vec<(&str, bool)> = d
            .runnables
            .iter()
            .map(|r| (r.name.as_str(), r.example))
            .collect();
        assert_eq!(names, [("app", false), ("demo", true)]);
        let index = target_index(&d.runnables);
        assert!(index.starts_with("2 runnable targets:\n"));
        assert!(index.contains("demo"));
        assert!(!index.contains("plugin"));

        let shared = resolve_target(console, &d, None, TargetName::Named(Some("app")))
            .unwrap()
            .unwrap();
        assert!(
            !shared.example,
            "a name shared with a library example is the bin's"
        );
        for lib in ["plugin", "mixed"] {
            let err = resolve_target(console, &d, None, TargetName::Named(Some(lib)))
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("library example"), "{lib}: {err}");
        }

        let only_lib = discovered(&[("plugin", "example", &["cdylib"])]);
        let err = resolve_target(console, &only_lib, None, TargetName::Named(Some("plugin")))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("library example"), "{err}");
        let sole = discovered(&[("app", "bin", &["bin"]), ("plugin", "example", &["lib"])]);
        assert_eq!(
            resolve_target(console, &sole, None, TargetName::Named(None))
                .unwrap()
                .unwrap()
                .name,
            "app"
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_snapshot_is_keyed_by_content_and_survives_a_rebuild() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::{PermissionsExt, symlink};

        let _serial = crate::test_scratch::process_global_lock();
        let (project, build) = crate::project::detect_roots().unwrap();
        let lock = &crate::lockfile::test_hold(console, &project, &build);
        let root = crate::test_scratch::SCRATCH.dir("runnables", "snapshot");
        let exe = root.join("target/release/tool");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let store = crate::clean::layout::ProjectState::new(&root).artifacts_dir();

        std::fs::write(&exe, b"first build").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (first, digest, generation) = snapshot_executable(console, lock, &exe, &store).unwrap();
        assert!(generation.is_some(), "an unchanged source has a generation");
        assert_eq!(first.file_name().unwrap(), "tool", "the name is kept");
        assert_eq!(
            first.parent().unwrap(),
            store.join(&digest),
            "named by its digest"
        );
        // The same bytes again reuse the snapshot rather than rewrite it.
        assert_eq!(
            snapshot_executable(console, lock, &exe, &store).unwrap().0,
            first
        );

        std::fs::write(&first, b"edited snapshot").unwrap();
        assert_eq!(
            snapshot_executable(console, lock, &exe, &store).unwrap().0,
            first
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"first build");

        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            snapshot_executable(console, lock, &exe, &store).unwrap().0,
            first
        );
        assert_eq!(
            std::fs::metadata(&first).unwrap().permissions().mode() & 0o7777,
            0o755
        );

        std::fs::remove_file(&first).unwrap();
        symlink(&exe, &first).unwrap();
        assert_eq!(
            snapshot_executable(console, lock, &exe, &store).unwrap().0,
            first
        );
        assert!(std::fs::symlink_metadata(&first).unwrap().is_file());

        // A rebuild replaces the uplifted file; the snapshot a script holds
        // keeps the bytes it was handed, and the new build gets its own.
        std::fs::write(&exe, b"second build").unwrap();
        let (second, _, _) = snapshot_executable(console, lock, &exe, &store).unwrap();
        assert_ne!(second, first);
        assert_eq!(std::fs::read(&first).unwrap(), b"first build");
        assert_eq!(std::fs::read(&second).unwrap(), b"second build");

        // No staging copy is left behind.
        let staged = |store: &Path| -> usize {
            std::fs::read_dir(store)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
                .count()
        };
        assert_eq!(staged(&store), 0);

        // Nor by a snapshot that fails after the copy: a file sitting where
        // its digest directory belongs makes the publish step fail.
        std::fs::write(&exe, b"third build").unwrap();
        let digest = crate::preflight::compute_file_digest(&exe).unwrap();
        std::fs::write(store.join(digest.to_string()), b"in the way").unwrap();
        assert!(snapshot_executable(console, lock, &exe, &store).is_err());
        assert_eq!(
            staged(&store),
            0,
            "a failed snapshot leaves no staging copy"
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn concurrent_staging_files_have_distinct_names() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("runnables", "staging");
        let (first, _first_file) = Staging::create(console, &dir).unwrap();
        let (second, _second_file) = Staging::create(console, &dir).unwrap();
        assert_ne!(first.path, second.path);
        for entry in std::fs::read_dir(&dir).unwrap() {
            assert!(is_staging_copy_name(
                entry.unwrap().file_name().to_str().unwrap()
            ));
        }
    }
}
