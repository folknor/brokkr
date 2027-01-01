//! Prepare and publish a serve generation, then wait for startup and readiness.

use crate::output::ConsoleSession;
use std::io::PipeReader;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::registry::{self, Intent, Phase, Status};
use super::stop::stop;
use super::{
    Deadline, KillMode, LAUNCH_ENV_FILE, LIBRARY_SLOT, MAX_NAME_BYTES, POLL, PROGRAM_SLOT,
    START_BUDGET, SUPERVISOR_ARG, StackTag, WITH_SLOT, io, libraries, log, registry_dir,
    retire_ended, sweep_retired_generations, unix_now,
};
use crate::error::DevError;
use crate::launch::peers::{BuiltProgram, bind_peers};
use crate::launch::probed;
use crate::lockfile::schema::Scope;
use crate::output;
use crate::process::HostScope;
use brokkr_child_env::SERVE_ENV;
use brokkr_lock::RunToken;

/// What `brokkr serve TARGET` starts.
pub(crate) struct StartRequest<'a> {
    pub(crate) project: &'a str,
    /// Whether `project` is a `brokkr.toml` key.
    pub(crate) configured: bool,
    /// The state root: with the name, the identity a start replaces.
    pub(crate) root: &'a Path,
    /// The program's working directory, as for `run`.
    pub(crate) cwd: &'a Path,
    /// `--name`; the target's name when absent.
    pub(crate) name: Option<&'a str>,
    /// What the supervisor starts.
    pub(crate) program: Launch,
    /// Built peers, in the artifact store with their validated cargo
    /// records, in slot order.
    pub(crate) with: Vec<BuiltProgram>,
    /// The `--commit` worktree slots the program and peer were built in
    /// ([`Intent::worktrees`]).
    pub(crate) worktrees: Vec<PathBuf>,
    pub(crate) args: Args<'a>,
    pub(crate) grace: Duration,
    pub(crate) kill_mode: KillMode,
    /// Variables removed from the server's and every peer's environment:
    /// other stack members' private ones.
    pub(crate) env_excluded: std::collections::BTreeSet<String>,
    /// Variables removed from the supervisor's own environment: every
    /// private variable of the stack.
    pub(crate) supervisor_env_removed: std::collections::BTreeSet<String>,
    pub(crate) ready: Option<&'a str>,
    pub(crate) ready_timeout: Duration,
    /// The stack instance the generation belongs to, for a stack member.
    pub(crate) stack: Option<StackTag>,
}

/// The server's arguments, and any environment additions bound to the
/// generation's pinned peer paths.
pub(crate) enum Args<'a> {
    Literal(&'a [String]),
    /// Called with the pinned peer paths in slot order once they are placed.
    Bound(&'a dyn Fn(&[PathBuf]) -> Result<Bound, DevError>),
}

/// What [`Args::Bound`] returns. `env` is added to the server's and every
/// peer's environment.
pub(crate) struct Bound {
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

/// The served executable.
pub(crate) enum Launch {
    /// A snapshot in the artifact store with its validated cargo record,
    /// linked into the generation so it outlives the store.
    Built(BuiltProgram),
    /// A command program's executable, resolved to an absolute path and run
    /// in place with the invoking environment, as `run` would.
    Command {
        exe: PathBuf,
        env: probed::FrozenEnv,
    },
}

/// Refuse a start from inside a served program before anything is built: its
/// work would leave the generation that owns it.
pub(crate) fn refuse_nested_start() -> Result<(), DevError> {
    if crate::startup::var_os(SERVE_ENV).is_some() {
        return Err(DevError::Refused(format!(
            "a served program cannot start another serve (this process carries {SERVE_ENV})"
        )));
    }
    Ok(())
}

/// A served instance's name: a cargo-target-shaped word, since it names a
/// directory and is typed back to `--stop`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Facts a start can check before choosing any worktree or launching Cargo.
pub(crate) struct StartHost {
    dir: PathBuf,
    scope: HostScope,
}

pub(crate) fn preflight_start(name: Option<&str>) -> Result<StartHost, DevError> {
    refuse_nested_start()?;
    if let Some(name) = name {
        validate_name(name)?;
    }
    Ok(StartHost {
        dir: registry_dir()?,
        scope: local_scope()?,
    })
}

fn validate_name(name: &str) -> Result<(), DevError> {
    if valid_name(name) {
        return Ok(());
    }
    Err(DevError::Usage(format!(
        "serve name '{name}' must be 1 to 64 ASCII letters, digits, '-' or '_'"
    )))
}

pub(super) fn local_scope() -> Result<HostScope, DevError> {
    HostScope::current().ok_or_else(|| {
        DevError::Refused(
            "this host's boot id or this process's PID or time namespace cannot be read, so a \
             serve started here could never be judged gone; refusing to start one"
                .into(),
        )
    })
}

/// Start a generation, replacing one of the same identity. Runs under the
/// dispatch hold, which it needs: a generation is published only under it.
pub(crate) fn start(console: &ConsoleSession, req: StartRequest<'_>) -> Result<(), DevError> {
    let pending = prepare(console, req)?;
    // Before the supervisor exists: a stop from here on is a request the
    // waits below poll, so it takes the started server down through `stop`
    // rather than killing this process and leaving the supervisor running.
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    // Prepare the new generation before stopping the live one. Publish it
    // after the stop so each registered name selects one generation. The new
    // server can need the old one's port, so spawn is also after the stop.
    // What is stopped is exactly what admission found and allowed: the hold
    // keeps any other start of the identity out until publication.
    for old in &pending.replaces {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        console.serve_msg(&format!("replacing {}", old.describe));
        stop(console, &pending.dir, &old.token)?;
    }
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    pending.launch(console, &|| None)
}

/// A prepared, unpublished generation: its executables and launch files are
/// in place and its intent is built, but no registry entry names it, so
/// dropping it removes its directory. A stack prepares every member this
/// way before it disrupts anything.
pub(crate) struct Pending {
    dir: PathBuf,
    root: PathBuf,
    intent: Intent,
    /// The live generations of the identity that admission allows this
    /// start to replace. A plain start stops them; a stack stops its
    /// recorded generations instead.
    replaces: Vec<crate::stack::ownership::Replaced>,
    command: Command,
    ready: Option<(PipeReader, String, Duration)>,
    generation: UnpublishedGeneration,
}

/// Prepare a generation without publishing it or touching any live one.
/// Runs under the dispatch hold.
pub(crate) fn prepare(
    console: &ConsoleSession,
    mut req: StartRequest<'_>,
) -> Result<Pending, DevError> {
    let StartHost { dir, scope: host } = preflight_start(req.name)?;
    crate::lockfile::require_hold(console, || {
        DevError::Internal("a serve started without holding the brokkr lock".into())
    })?;
    let (path, exec) = match &req.program {
        Launch::Built(built) => (&built.program.path, None),
        Launch::Command { exe, .. } => (exe, Some(exe.clone())),
    };
    let target = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            DevError::Refused(format!(
                "the served executable {} has no UTF-8 file name",
                crate::output::path(path)
            ))
        })?
        .to_owned();
    let name = req.name.unwrap_or(&target).to_owned();
    // The implicit name comes from Cargo's emitted executable filename.
    // Keep that identity for existing callers, including renamed artifacts.
    validate_name(&name)?;
    // The decisive ownership check: under the hold, with the final name
    // (Cargo's executable name when no other was given).
    let replaces = crate::stack::ownership::admit(
        req.root,
        &name,
        req.stack.as_ref().map(|tag| tag.stack.as_str()),
    )?;
    std::fs::create_dir_all(&dir).map_err(io("cannot create the serve registry"))?;

    let token = RunToken::mint()
        .ok_or_else(|| DevError::Internal("no entropy for a serve token".into()))?;
    let generation =
        UnpublishedGeneration::new(console, registry::generation_path(req.root, &name, &token))?;
    let args = prepare_generation(console, &generation.path, &token, &mut req)?;
    let (mut command, ready) = prepare_supervisor(&dir, &token, &generation.path, req.ready)?;
    for name in &req.supervisor_env_removed {
        command.env_remove(name);
    }
    let intent = Intent {
        token,
        scope: Scope::new(req.configured.then_some(req.project), req.root),
        name,
        target,
        exec,
        args,
        worktrees: std::mem::take(&mut req.worktrees),
        cwd: req.cwd.to_owned(),
        grace: req.grace,
        kill_mode: req.kill_mode,
        host: host.into(),
        launched: None,
        awaits_ready: req.ready.is_some(),
        stack: req.stack.take(),
    };
    // Exercise the publication codec before any replacement can stop a server.
    intent
        .encode()
        .map_err(io("cannot encode the serve intent"))?;
    if intent.stack.is_none()
        && let Err(error) = retire_ended(console, &dir, req.root, &intent.name)
    {
        console.warn(&format!(
            "could not retire ended serves for {}: {error}",
            intent.name
        ));
    }
    Ok(Pending {
        dir,
        root: req.root.to_owned(),
        intent,
        replaces,
        command,
        ready: ready
            .zip(req.ready)
            .map(|(reader, text)| (reader, text.to_owned(), req.ready_timeout)),
        generation,
    })
}

impl Pending {
    pub(crate) fn token(&self) -> &RunToken {
        &self.intent.token
    }

    /// Publish the generation, spawn its supervisor and wait for the server
    /// to start and, with ready text, to be ready. `interrupt` is polled
    /// with the waits; what it returns fails the start. A failed start stops
    /// what it published, and an error says so when it could not.
    pub(crate) fn launch(
        self,
        console: &ConsoleSession,
        interrupt: &dyn Fn() -> Option<DevError>,
    ) -> Result<(), DevError> {
        let Self {
            dir,
            root,
            mut intent,
            replaces: _,
            mut command,
            ready,
            mut generation,
        } = self;
        let token = intent.token.clone();
        let name = intent.name.clone();
        // The supervisor creates the log itself, exclusively, before the server.
        let log = generation.path.join(log::LOG);
        let started = Instant::now();
        let start_deadline = Deadline::new(started, START_BUDGET);
        intent.mark_launch(unix_now());
        let owner = registry::publish(console, &dir, &intent, Some(start_deadline))
            .map_err(io("cannot publish the serve"))?;
        generation.published = true;
        command.arg(owner.as_raw_fd().to_string());
        let spawned = crate::process::spawn::spawn_detached(console, command, owner.as_raw_fd());
        // From here the supervisor, if it was spawned, owns the generation alone.
        drop(owner);
        let result = spawned.and_then(|_| wait_started(&dir, &intent, start_deadline, interrupt));
        match result.and_then(|server| {
            if let Some((reader, text, timeout)) = ready {
                let budget = started.elapsed().min(START_BUDGET).saturating_add(timeout);
                let deadline = Deadline::new(started, budget);
                wait_ready(&dir, &intent, reader, &text, timeout, deadline, interrupt)?;
            }
            let state = crate::clean::layout::ProjectState::new(&root);
            sweep_retired_generations(console, &state.serve_dir(), &name, &generation.path);
            if crate::shutdown::should_unwind() {
                return Err(DevError::Interrupted);
            }
            Ok(server)
        }) {
            Ok(server) => {
                console.serve_msg(&format!(
                    "serving {}/{name} [{}], PID {server}; log {}",
                    intent.project(),
                    intent.short_id(),
                    crate::output::path(&log)
                ));
                console.serve_msg(&format!(
                    "stop it with `brokkr serve --stop id:{}`; measurements refuse until then",
                    token.as_str()
                ));
                Ok(())
            }
            Err(e) => {
                if let Err(stop_error) = stop(console, &dir, &token) {
                    console.error(&format!(
                        "could not take the failed serve down: {stop_error}\n\
                     retry with `brokkr serve --stop id:{}`",
                        token.as_str()
                    ));
                }
                Err(with_failure_tail(&intent, e))
            }
        }
    }
}

/// Until the intent is published, the launcher owns setup and cleanup.
struct UnpublishedGeneration {
    console: ConsoleSession,
    path: PathBuf,
    published: bool,
}

impl UnpublishedGeneration {
    fn new(console: &ConsoleSession, path: PathBuf) -> Result<Self, DevError> {
        let parent = path.parent().ok_or_else(|| {
            DevError::Internal("the serve generation has no parent directory".into())
        })?;
        // `parent` is the state root's `serve`; neither may be a symlink.
        crate::clean::layout::store_dir_under(parent.parent().unwrap_or(parent), parent)?;
        std::fs::create_dir(&path)?;
        Ok(Self {
            console: console.clone(),
            path,
            published: false,
        })
    }
}

impl Drop for UnpublishedGeneration {
    fn drop(&mut self) {
        let console = &self.console;
        if !self.published
            && let Err(error) = std::fs::remove_dir_all(&self.path)
        {
            console.warn(&format!(
                "could not remove unpublished serve generation: {error}"
            ));
        }
    }
}

fn prepare_generation(
    console: &ConsoleSession,
    generation: &Path,
    token: &RunToken,
    req: &mut StartRequest<'_>,
) -> Result<Vec<String>, DevError> {
    let slots = generation.join(LIBRARY_SLOT);
    let program_env = match &mut req.program {
        Launch::Built(built) => {
            place(&built.program.path, &generation.join(PROGRAM_SLOT))?;
            libraries::pin(&mut built.program.env, &slots.join(PROGRAM_SLOT))?;
            &mut built.program.env
        }
        // Run where it is installed: a copy could break an interpreter or a
        // program that finds its files relative to its own path.
        Launch::Command { env, .. } => env,
    };
    // Both outlive the hold the probes ran under.
    program_env.detach();
    program_env.remove_all(&req.env_excluded);
    // Peer slot N is `with/N/`, pinned for the generation's life: a path a
    // member template names dies only with the generation.
    let mut peers = std::mem::take(&mut req.with);
    for (index, built) in peers.iter_mut().enumerate() {
        let peer = &mut built.program;
        let slot = generation.join(WITH_SLOT).join((index + 1).to_string());
        peer.path = place(&peer.path, &slot)?;
        libraries::pin(&mut peer.env, &slots.join((index + 1).to_string()))?;
        peer.env.detach();
        // The peer plan saves the peer's own assignments beside the base:
        // filtering only the base would let them bring a variable back.
        peer.env.remove_all(&req.env_excluded);
    }
    let paths: Vec<PathBuf> = peers.iter().map(|peer| peer.program.path.clone()).collect();
    let bound = match req.args {
        Args::Literal(args) => Bound {
            args: args.to_vec(),
            env: Vec::new(),
        },
        Args::Bound(bind) => bind(&paths)?,
    };
    let dirs = paths
        .iter()
        .map(|path| probed::peer_directory(path))
        .collect::<Result<Vec<_>, _>>()?;
    let launchers: Vec<PathBuf> = dirs
        .iter()
        .map(|dir| probed::peer_launcher_path(dir))
        .collect();
    let bindings = bind_peers(
        program_env,
        &mut peers,
        launchers.iter().map(PathBuf::as_path),
    )?;
    for peer in &mut peers {
        // The member's env is the peer's own launch environment too: the
        // peer launcher applies only what the server's base changed.
        for (key, value) in &bound.env {
            peer.program.env.set(key.clone(), value.clone());
        }
        peer.program.env.set(SERVE_ENV, token.as_str());
    }
    let mut additions = vec![(SERVE_ENV.into(), token.as_str().into())];
    additions.extend(bindings);
    additions.extend(bound.env);
    // Detached composition adds no jobserver variables: the server outlives
    // the make job whose tokens they name, so neither the saved server
    // environment nor the peer base keeps them.
    let mut env = program_env.with_additions(additions);
    // The additions are brokkr's and the member's own, which the config
    // keeps off another member's private names; this holds it regardless.
    for name in &req.env_excluded {
        env.remove(std::ffi::OsStr::new(name));
    }
    // The libraries are pinned, but not what a server reads through a path
    // its build embedded, such as one from `CARGO_MANIFEST_DIR`. For those, a
    // `--commit` slot recorded in the intent is not removed while the
    // generation is outstanding (`pinning`).
    // `launch.env` stores the composed server environment as a map of unique
    // OS assignments. The supervisor uses it as the entire server environment
    // and the peer plan uses it as its base.
    for (peer, dir) in peers.iter().zip(&dirs) {
        probed::place_peer(console, &peer.program, dir, &env)?;
    }
    probed::save_env(&generation.join(LAUNCH_ENV_FILE), &env)?;
    Ok(bound.args)
}

/// Link `exe` into `slot` (a copy where a hard link is refused), so the
/// served file outlives `brokkr clean` removing the snapshot store.
fn place(exe: &Path, slot: &Path) -> Result<PathBuf, DevError> {
    let file = exe
        .file_name()
        .ok_or_else(|| DevError::Internal("a snapshot has no file name".into()))?;
    std::fs::create_dir_all(slot).map_err(io("cannot create a serve generation directory"))?;
    let dest = slot.join(file);
    if std::fs::hard_link(exe, &dest).is_err() {
        std::fs::copy(exe, &dest).map_err(io("cannot place the served executable"))?;
    }
    Ok(dest)
}

fn prepare_supervisor(
    dir: &Path,
    token: &RunToken,
    generation: &Path,
    ready: Option<&str>,
) -> Result<(Command, Option<PipeReader>), DevError> {
    // A queued start can outlive the pathname it was invoked through.
    let exe = brokkr_build_stamp::RUNNING_EXE;
    let status = std::fs::OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(generation.join(log::STATUS))
        .map_err(io("cannot create the serve supervisor log"))?;
    let mut cmd = crate::process::spawn::ChildPolicy::plain_command(exe);
    cmd.arg(SUPERVISOR_ARG)
        .arg(registry::lock_path(dir, token))
        .current_dir(dir)
        .env_remove(SERVE_ENV)
        .stdin(std::process::Stdio::null())
        .stderr(status)
        .stdout(std::process::Stdio::null());
    let reader = if let Some(text) = ready {
        let input =
            log::pattern_input(generation, text).map_err(io("cannot prepare the ready pattern"))?;
        let (reader, writer) =
            std::io::pipe().map_err(io("cannot create a serve readiness pipe"))?;
        log::nonblocking(reader.as_raw_fd()).map_err(io("cannot read the readiness pipe"))?;
        cmd.stdin(input).stdout(writer);
        Some(reader)
    } else {
        None
    };
    Ok((cmd, reader))
}

/// Wait for the supervisor to report its server spawned; the server's PID.
fn wait_started(
    dir: &Path,
    intent: &Intent,
    deadline: Deadline,
    interrupt: &dyn Fn() -> Option<DevError>,
) -> Result<u32, DevError> {
    loop {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        if let Some(error) = interrupt() {
            return Err(error);
        }
        let entry =
            registry::read_entry(dir, &intent.token).map_err(io("cannot read the serve entry"))?;
        match entry.map(|entry| entry.status) {
            Some(Status::Owned(Some(state))) => match (state.phase, state.server) {
                (Phase::Serving, Some(server)) => return Ok(server.pid().get()),
                (Phase::Ended, _) => return Err(not_running(intent, "the server exited at once")),
                _ => {}
            },
            Some(Status::Owned(None)) => {}
            Some(Status::Corrupt(why)) => return Err(not_running(intent, &why)),
            _ => return Err(not_running(intent, "the supervisor exited before serving")),
        }
        if !deadline.sleep(POLL) {
            return Err(not_running(
                intent,
                "the supervisor reported no server in time",
            ));
        }
    }
}

/// Wait for the supervisor's streaming match of the server's output.
fn wait_ready(
    dir: &Path,
    intent: &Intent,
    mut reader: PipeReader,
    text: &str,
    timeout: Duration,
    deadline: Deadline,
    interrupt: &dyn Fn() -> Option<DevError>,
) -> Result<(), DevError> {
    loop {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        if let Some(error) = interrupt() {
            return Err(error);
        }
        let found = log::read_ready(&mut reader)
            .map_err(|e| not_running(intent, &format!("cannot read readiness: {e}")))?;
        let entry =
            registry::read_entry(dir, &intent.token).map_err(io("cannot read the serve entry"))?;
        let ended = match entry.map(|entry| entry.status) {
            Some(Status::Owned(state)) => state.is_some_and(|state| state.phase == Phase::Ended),
            Some(Status::Corrupt(why)) => return Err(not_running(intent, &why)),
            Some(Status::Released) | None => true,
        };
        if found && !ended {
            return Ok(());
        }
        if ended {
            return Err(not_running(
                intent,
                "the server ended before it printed the ready text",
            ));
        }
        if !deadline.sleep(POLL) {
            return Err(not_running(
                intent,
                &format!(
                    "'{text}' did not appear in its output within {}",
                    output::format_duration(timeout)
                ),
            ));
        }
    }
}

fn not_running(intent: &Intent, why: &str) -> DevError {
    DevError::Refused(format!(
        "{}/{}: {why}; log {}",
        intent.project(),
        intent.name,
        crate::output::path(&intent.log())
    ))
}

/// Read after cleanup, so the server's last output and the supervisor's
/// own startup error are present even when startup failed before spawn.
fn with_failure_tail(intent: &Intent, error: DevError) -> DevError {
    let DevError::Refused(mut message) = error else {
        return error;
    };
    let tail = log::failure_tail(&intent.generation());
    if !tail.is_empty() {
        message.push('\n');
        message.push_str(&tail);
    }
    DevError::Refused(message)
}
