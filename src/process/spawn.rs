//! The subprocess construction policy shared by brokkr's spawn choke points.
//!
//! Callers choose a policy by purpose instead of repeating cargo environment,
//! OOM, parent-death, orphan-token, and hold-capability setup. The environment
//! renderer is also used by nextest's generated Cargo config, whose engine
//! builds process commands without exposing them to brokkr: nextest gets one
//! `BROKKR_EXEC` cohort per lane.
//!
//! The hold capability is stamped last, after caller env, so nothing
//! displaces it. A script check is the one child that must not have it:
//! [`spawn_script_check`] removes it after the last stamp.
//! `output::child::command_output` applies the policy after caller
//! configuration for probes and downloads with their own command builders.
//! The test-only `command_status` does the same for the scope fixture's
//! `git init` with inherited streams. Process-group isolation
//! (`ChildIsolation::ProcessGroup`) can be chosen only while a `SigtermGuard`
//! is borrowed.
//!
//! Every launch through [`spawn`], [`spawn_exact`] and [`spawn_detached`] is
//! checked for shutdown in the parent before the fork and in the child just
//! before exec ([`LaunchGuard`]). A stop invalidates permits issued before it,
//! including when a guard later clears a scoped request.

use crate::output::ConsoleSession;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::cargo_env::{self, Admission, Phase, SpawnProfile as CargoProfile};
use brokkr_child_env::{
    CAPABILITY_ENV, EXEC_ENV, HOLD_CWD_ENV, HOLD_HOME_ENV, LOCK_RUN_ENV, SCRIPT_CHECK_ENV,
    detached_keys,
};

use super::landlocked::Landlocked;
use super::read_only::{REFUSAL_BYTES, ReadOnlyView, ViewRefused};

/// The capability's entries, replaced or removed as one unit.
const CAPABILITY_KEYS: [&str; 3] = [CAPABILITY_ENV, HOLD_HOME_ENV, HOLD_CWD_ENV];
use crate::error::{DevError, Program};
use crate::lockfile::activity::LaunchContext;
use crate::shutdown::ChildIsolation;

#[derive(Clone, Copy)]
enum ChildKind {
    Plain,
    TestProcess,
}

/// The named process policy: `Plain`, `Cargo`, `TestProcess`, or a
/// cargo-launched test process (`cargo_test`).
#[derive(Clone, Copy)]
pub(crate) struct ChildPolicy {
    cargo: CargoProfile,
    kind: ChildKind,
}

/// A complete environment, with admission retained for a prepared Cargo
/// recipe. Plain snapshots and decoded environments carry no admission.
#[derive(Clone, Debug, Default)]
pub(crate) struct FullEnv {
    values: BTreeMap<OsString, OsString>,
    admission: Admission,
    // Cargo inputs are shared across spawns. Their launch cohorts are per
    // child, unlike the ownership values that belong to a program snapshot.
    stamp_launch: bool,
}

impl FullEnv {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn inherited() -> Self {
        Self {
            values: crate::startup::environment().clone(),
            ..Self::default()
        }
    }

    /// Read the complete map from a command seeded by `plain_command`.
    /// Once inheritance is cleared, `env_remove` deletes the entry from
    /// `get_envs` entirely.
    pub(crate) fn from_snapshot_command(command: &Command) -> Self {
        command
            .get_envs()
            .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
            .collect()
    }

    /// Give the child spawned from this map its own launch cohort and the
    /// current hold's capability, over whatever the map carries.
    pub(crate) fn stamp_at_spawn(&mut self) {
        self.stamp_launch = true;
    }

    /// Overlay explicit changes, including unsets, on the captured base.
    pub(crate) fn apply(&mut self, command: &Command) {
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                self.values.insert(name.to_owned(), value.to_owned());
            } else {
                self.values.remove(name);
            }
        }
    }
}

impl Deref for FullEnv {
    type Target = BTreeMap<OsString, OsString>;

    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl DerefMut for FullEnv {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.values
    }
}

impl<'a> IntoIterator for &'a FullEnv {
    type Item = (&'a OsString, &'a OsString);
    type IntoIter = std::collections::btree_map::Iter<'a, OsString, OsString>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.iter()
    }
}

impl FromIterator<(OsString, OsString)> for FullEnv {
    fn from_iter<T: IntoIterator<Item = (OsString, OsString)>>(iter: T) -> Self {
        Self {
            values: iter.into_iter().collect(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
impl<const N: usize> From<[(OsString, OsString); N]> for FullEnv {
    fn from(values: [(OsString, OsString); N]) -> Self {
        values.into_iter().collect()
    }
}

#[cfg(test)]
impl PartialEq for FullEnv {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

/// Preserve the admission across the caller's command and stream setup.
pub(crate) struct PreparedCommand {
    inner: Command,
    admission: Admission,
}

impl From<Command> for PreparedCommand {
    fn from(inner: Command) -> Self {
        Self {
            inner,
            admission: Admission::default(),
        }
    }
}

impl Deref for PreparedCommand {
    type Target = Command;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for PreparedCommand {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl PreparedCommand {
    /// Start `program` with `arg` instead, with everything that was prepared
    /// for the original: its environment, removals, directory and admission.
    /// Streams are still to be set. `isolation` is the original's.
    pub(crate) fn redirected(
        self,
        program: &Path,
        arg: &Path,
        isolation: ChildIsolation<'_>,
    ) -> Self {
        let mut inner = Command::new(program);
        inner.arg(arg);
        if let Some(cwd) = self.inner.get_current_dir() {
            inner.current_dir(cwd);
        }
        for (key, value) in self.inner.get_envs() {
            match value {
                Some(value) => inner.env(key, value),
                None => inner.env_remove(key),
            };
        }
        if isolation.is_process_group() {
            use std::os::unix::process::CommandExt as _;
            inner.process_group(0);
        }
        Self {
            inner,
            admission: self.admission,
        }
    }
}

/// A command whose environment is supplied in full, including any brokkr
/// variables its caller explicitly adds.
pub(crate) struct FullEnvCommand {
    pub(crate) inner: Command,
    admission: Admission,
    stamp_launch: bool,
}

/// A path that neither exec nor the child cwd can reinterpret as a lookup.
#[derive(Debug)]
pub(crate) struct AbsoluteExecutable(PathBuf);

impl AbsoluteExecutable {
    pub(crate) fn new(path: PathBuf) -> Option<Self> {
        path.is_absolute().then_some(Self(path))
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Find the first regular, executable file using the caller's cwd and PATH.
/// A slash bypasses PATH. Callers supply their own policy for an unset PATH.
/// This probes candidates without executing them, so the kernel still
/// decides whether the selected file and its interpreter can run.
pub(crate) fn lookup_executable(
    name: &str,
    cwd: &Path,
    path: Option<&OsStr>,
) -> Result<PathBuf, String> {
    resolve_executable(name, cwd, path).map_err(|error| error.reason)
}

#[derive(Debug)]
pub(crate) struct LookupError {
    pub(crate) reason: String,
    pub(crate) errno: Option<i32>,
    pub(crate) found: bool,
}

/// Keep the direct probe's errno. A PATH search summarizes multiple probes.
pub(crate) fn resolve_executable(
    name: &str,
    cwd: &Path,
    path: Option<&OsStr>,
) -> Result<PathBuf, LookupError> {
    if name.contains('/') {
        let candidate = cwd.join(name);
        check_executable(&candidate).map_err(|why| LookupError {
            reason: format!("{}: {why}", crate::output::path(&candidate)),
            errno: why.errno(),
            found: !matches!(why, ExecutableRefusal::Absent(_)),
        })?;
        return Ok(candidate);
    }
    let Some(path) = path else {
        return Err(LookupError {
            reason: format!("{name} cannot be looked up: the child has no PATH"),
            errno: None,
            found: false,
        });
    };
    let mut refused = Vec::new();
    for entry in std::env::split_paths(path) {
        let candidate = cwd.join(entry).join(name);
        match check_executable(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(ExecutableRefusal::Absent(_)) => {}
            Err(why) => refused.push(format!("{} {why}", crate::output::path(&candidate))),
        }
    }
    let mut reason = format!("{name} is not on PATH ({})", path.to_string_lossy());
    if !refused.is_empty() {
        reason.push_str(&format!("; found but not runnable: {}", refused.join(", ")));
    }
    Err(LookupError {
        reason,
        errno: None,
        found: !refused.is_empty(),
    })
}

enum ExecutableRefusal {
    Absent(std::io::Error),
    NotRegular,
    NotExecutable(std::io::Error),
    Unreadable(std::io::Error),
}

impl ExecutableRefusal {
    fn errno(&self) -> Option<i32> {
        match self {
            Self::Absent(e) | Self::Unreadable(e) | Self::NotExecutable(e) => e.raw_os_error(),
            Self::NotRegular => None,
        }
    }
}

impl std::fmt::Display for ExecutableRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(_) => f.write_str("does not exist"),
            Self::NotRegular => f.write_str("is not a regular file"),
            Self::NotExecutable(_) => f.write_str("is not executable by this user"),
            Self::Unreadable(e) => write!(f, "cannot be inspected: {e}"),
        }
    }
}

fn check_executable(candidate: &Path) -> Result<(), ExecutableRefusal> {
    let meta = match std::fs::metadata(candidate) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ExecutableRefusal::Absent(e));
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {
            return Err(ExecutableRefusal::Absent(e));
        }
        Err(e) => return Err(ExecutableRefusal::Unreadable(e)),
    };
    if !meta.is_file() {
        return Err(ExecutableRefusal::NotRegular);
    }
    let Ok(path) = std::ffi::CString::new(candidate.as_os_str().as_bytes()) else {
        return Err(ExecutableRefusal::Absent(std::io::Error::from(
            std::io::ErrorKind::InvalidInput,
        )));
    };
    // SAFETY: a valid C string for the call's duration.
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
        return Err(ExecutableRefusal::NotExecutable(
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

impl ChildPolicy {
    pub(crate) const fn plain() -> Self {
        Self {
            cargo: CargoProfile::Plain,
            kind: ChildKind::Plain,
        }
    }

    pub(crate) const fn cargo(phase: Option<Phase>) -> Self {
        Self {
            cargo: CargoProfile::Cargo { phase },
            kind: ChildKind::Plain,
        }
    }

    pub(crate) const fn test_process() -> Self {
        Self {
            cargo: CargoProfile::Plain,
            kind: ChildKind::TestProcess,
        }
    }

    pub(crate) const fn from_cargo_profile(profile: CargoProfile) -> Self {
        match profile {
            CargoProfile::Plain => Self::plain(),
            CargoProfile::Cargo { phase } => Self::cargo(phase),
        }
    }

    /// The brokkr-owned environment carried by this policy. Used when a
    /// subprocess engine, such as nextest, constructs the child itself.
    ///
    /// The engine starts every process from this one rendering, so they all
    /// share one launch cohort (`BROKKR_EXEC`), labelled `label`: `brokkr
    /// lock` attributes them to the lane, not to each process.
    pub(crate) fn render_env(self, console: &ConsoleSession, label: &str) -> Vec<(String, String)> {
        let launch = crate::lockfile::activity::launch_context(label);
        let mut env = crate::hold::child_env();
        if let Some(launch) = launch {
            // The capability of the same hold the cohort names.
            env.retain(|(name, _)| !CAPABILITY_KEYS.contains(&name.as_str()));
            if let Some(capability) = launch.capability {
                env.extend(capability.env());
            }
            env.push((EXEC_ENV.to_owned(), launch.exec));
        }
        if self.carries_orphan_token()
            && let Some((name, value)) = crate::test_orphans::child_env(console)
        {
            env.push((name.to_owned(), value.to_owned()));
        }
        env
    }

    /// Build and configure one child command. Caller-provided environment is
    /// applied first; brokkr's capability policy is applied last so it cannot
    /// be displaced by a caller pair.
    pub(crate) fn command(
        self,
        console: &ConsoleSession,
        program: impl AsRef<std::ffi::OsStr>,
        args: &[&str],
        cwd: Option<&Path>,
        env: &[(&str, &str)],
        isolation: ChildIsolation<'_>,
    ) -> Result<PreparedCommand, DevError> {
        self.command_unsetting(console, program, args, cwd, env, &[], isolation)
    }

    /// Let Cargo's config scan and evaluators see the same caller removals
    /// as the final child. Removals take precedence over caller pairs and
    /// computed Cargo values.
    #[allow(
        clippy::too_many_arguments,
        reason = "The caller supplies complete launch inputs including environment removals."
    )]
    pub(crate) fn command_unsetting(
        self,
        console: &ConsoleSession,
        program: impl AsRef<std::ffi::OsStr>,
        args: &[&str],
        cwd: Option<&Path>,
        env: &[(&str, &str)],
        unset: &[&str],
        isolation: ChildIsolation<'_>,
    ) -> Result<PreparedCommand, DevError> {
        self.configure(
            console,
            Self::plain_command(program),
            args,
            cwd,
            env,
            unset,
            isolation,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Apply the same full launch inputs to every command constructor."
    )]
    fn configure(
        self,
        console: &ConsoleSession,
        mut cmd: Command,
        args: &[&str],
        cwd: Option<&Path>,
        env: &[(&str, &str)],
        unset: &[&str],
        isolation: ChildIsolation<'_>,
    ) -> Result<PreparedCommand, DevError> {
        cmd.args(args);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        for &(name, value) in env {
            cmd.env(name, value);
        }

        let admission =
            cargo_env::apply_unsetting(console, &mut cmd, self.cargo, args, cwd, env, unset)?;
        self.apply_runtime_policy(console, &mut cmd);
        for name in unset {
            cmd.env_remove(name);
        }

        if isolation.is_process_group() {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        Ok(PreparedCommand {
            inner: cmd,
            admission,
        })
    }

    /// [`ChildPolicy::command`] for [`spawn_exact`], with the inherited
    /// environment captured by the caller at executable lookup. The caller
    /// can still set streams and add variables.
    #[allow(
        clippy::too_many_arguments,
        reason = "Exact lookup supplies executable identity together with a frozen base environment."
    )]
    pub(crate) fn exact(
        self,
        console: &ConsoleSession,
        program: &AbsoluteExecutable,
        args: &[&str],
        cwd: Option<&Path>,
        env: &[(&str, &str)],
        inherited: FullEnv,
        isolation: ChildIsolation<'_>,
    ) -> Result<ExactCommand, DevError> {
        // spawn_exact applies these command overrides to the caller's base
        // before execve. Keep the shared base out of that overlay.
        let command = self.configure(
            console,
            Command::new(program.as_path()),
            args,
            cwd,
            env,
            &[],
            isolation,
        )?;
        Ok(ExactCommand {
            command,
            inherited,
            arg0: None,
        })
    }

    /// Clear inheritance and keep the plain child's non-environment policy.
    pub(crate) fn full_env(
        program: impl AsRef<OsStr>,
        args: &[&str],
        cwd: Option<&Path>,
        env: &FullEnv,
        isolation: ChildIsolation<'_>,
    ) -> FullEnvCommand {
        use std::os::unix::process::CommandExt as _;

        let mut inner = Command::new(program);
        inner.args(args).env_clear().envs(env);
        if let Some(cwd) = cwd {
            inner.current_dir(cwd);
        }
        if isolation.is_process_group() {
            inner.process_group(0);
        }
        FullEnvCommand {
            inner,
            admission: env.admission.clone(),
            stamp_launch: env.stamp_launch,
        }
    }

    /// Prepare a plain captured child whose program and appended arguments
    /// can be OS strings. Keep inheritance and stamp the launch at spawn.
    pub(crate) fn plain_capture(
        console: &ConsoleSession,
        program: &OsStr,
        cwd: &Path,
        env: &[(&str, &OsStr)],
    ) -> FullEnvCommand {
        let mut cmd = Self::full_env(
            program,
            &[],
            Some(cwd),
            &FullEnv::inherited(),
            ChildIsolation::Inherit,
        );
        cmd.inner.envs(env.iter().copied());
        Self::plain().apply_runtime_policy(console, &mut cmd.inner);
        cmd.stamp_launch = true;
        cmd
    }

    /// Apply capability and lifecycle policy after the caller finishes its
    /// command environment. Cargo evaluation remains in `command`.
    pub(crate) fn apply_runtime_policy(self, console: &ConsoleSession, cmd: &mut Command) {
        if self.needs_parent_death() {
            crate::shutdown::die_with_parent(cmd);
        }
        if self.carries_orphan_token() {
            crate::test_orphans::stamp(console, cmd);
        }
        crate::hold::stamp(cmd);
    }

    /// Construct a plain command for callers needing non-text arguments or
    /// custom streams. `output::child::command_output` and the test-only
    /// `command_status` apply the policy after all caller configuration.
    pub(crate) fn plain_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(crate::startup::environment());
        command
    }

    fn needs_parent_death(self) -> bool {
        matches!(self.kind, ChildKind::TestProcess)
    }

    fn carries_orphan_token(self) -> bool {
        matches!(self.kind, ChildKind::TestProcess)
    }
}

/// Spawn a configured child and publish its PID to the caller immediately.
/// The caller's callback owns the lifetime of that publication and clears it
/// after the child has been reaped.
///
/// Under a hold, this is where the child's launch cohort is allocated and
/// stamped (`BROKKR_EXEC`), together with the capability of the same hold -
/// at the final boundary, so a command built earlier and spawned later is
/// attributed to the activity and acquisition it actually ran under. Without
/// a hold, both are left as the command already carries them (an inherited
/// cohort stays: the child still belongs to it).
///
/// Every launch through here is checked for shutdown
/// ([`LaunchGuard`]): refused before the fork, and again by the child as the
/// last step before its exec, as [`DevError::Interrupted`].
pub(crate) fn spawn(
    console: &ConsoleSession,
    command: impl Into<PreparedCommand>,
    on_spawn: Option<&dyn Fn(u32)>,
) -> Result<std::process::Child, DevError> {
    let PreparedCommand {
        mut inner,
        admission,
    } = command.into();
    stamp_launch_context(&mut inner);
    spawn_command(console, inner, &admission, on_spawn, None)
}

/// Whether a child may write files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileAccess {
    ReadWrite,
    /// Every mount is read-only to the child and its descendants, enforced by
    /// the kernel (`super::read_only`).
    ReadOnly,
    /// The same writes refused where the kernel allows no mount view
    /// (`super::landlocked`). Never for a child that could have had the view.
    Landlocked,
}

/// What a child that may not write enters before its exec.
enum Restriction {
    Mounts(ReadOnlyView),
    Landlock(Landlocked),
}

impl Restriction {
    fn enter(&self) -> Result<(), ViewRefused> {
        match self {
            Self::Mounts(view) => view.enter(),
            Self::Landlock(landlocked) => landlocked.enter(),
        }
    }
}

/// [`spawn`] for a `[[script_check]]` command (`crate::script_check`). Its file
/// access is an argument here and not a property of the command, so no other
/// launch path can be handed a restricted command and drop the restriction.
///
/// A read-only child gets `/dev/null` as stdin and no other descriptor but
/// its output streams, since one the caller opened for writing would still
/// write. The jobserver variables name descriptors, so they go too. When the
/// kernel refuses the view nothing starts, and the [`DevError::Spawn`] holds a
/// [`ViewRefused`].
///
/// Whatever its access, a script check may not compile or take the lock
/// ([`mark_script_check`]).
pub(crate) fn spawn_script_check(
    console: &ConsoleSession,
    command: impl Into<PreparedCommand>,
    access: FileAccess,
) -> Result<Child, DevError> {
    let PreparedCommand {
        mut inner,
        admission,
    } = command.into();
    let view = match access {
        FileAccess::ReadWrite => None,
        FileAccess::ReadOnly => Some(Restriction::Mounts(ReadOnlyView::prepare())),
        FileAccess::Landlocked => {
            let landlocked = Landlocked::prepare().map_err(|refused| DevError::Spawn {
                program: Program::Executable(inner.get_program().into()),
                error: std::io::Error::other(refused),
            })?;
            Some(Restriction::Landlock(landlocked))
        }
    };
    if view.is_some() {
        inner.stdin(Stdio::null());
        for name in brokkr_child_env::JOBSERVER_KEYS {
            inner.env_remove(name);
        }
    }
    if super::early::active() {
        crate::startup::undo_probe_environment(&mut inner);
    }
    let launch = crate::lockfile::activity::launch_context(&launch_label(&inner));
    mark_script_check(&mut inner, launch);
    spawn_command(console, inner, &admission, None, view)
}

pub(crate) fn spawn_full_env(
    console: &ConsoleSession,
    mut command: FullEnvCommand,
    on_spawn: Option<&dyn Fn(u32)>,
) -> Result<std::process::Child, DevError> {
    if command.stamp_launch {
        stamp_launch_context(&mut command.inner);
    }
    spawn_command(console, command.inner, &command.admission, on_spawn, None)
}

fn spawn_command(
    console: &ConsoleSession,
    mut command: Command,
    admission: &Admission,
    on_spawn: Option<&dyn Fn(u32)>,
    view: Option<Restriction>,
) -> Result<std::process::Child, DevError> {
    // The one other child of the early checks is a read-only script check.
    if view.is_none() {
        super::early::admit(&command)?;
    }
    let program = Program::Executable(command.get_program().into());
    let gate = LaunchGuard::arm(&mut command, &program, true, view)?;
    let child = match admission.at_spawn(|| command.spawn())? {
        Ok(child) => child,
        Err(error) => return Err(gate.classify(console, DevError::Spawn { program, error })),
    };
    if let Some(on_spawn) = on_spawn {
        on_spawn(child.id());
    }
    // A successful spawn cannot have a gate refusal. Read its optional OOM
    // outcome after publishing the child to its supervisor.
    drop(read_launch_marker(console, &gate.reader, &program));
    Ok(child)
}

/// The byte a child writes to its gate pipe when the launch gate refuses it.
const GATE_REFUSED: u8 = b's';
const EXEC_REACHED: u8 = b'x';
const OOM_FAILED: u8 = b'o';
/// Followed by the refusal's own bytes, in the same write.
const VIEW_REFUSED: u8 = b'r';

/// The admission of one launch against a stop.
///
/// The stop state and launch generation share one atomic value. The parent
/// issues a permit before it forks. The child checks that permit just before
/// exec and writes [`GATE_REFUSED`] to a close-on-exec pipe if it was
/// invalidated. A child whose load precedes the stop is an ordinary tracked
/// child. Stopping never waits for a fork or exec.
///
/// Only the refusal marker distinguishes a stop from another spawn error.
/// For ordinary children this pipe also carries the optional OOM outcome and,
/// for a read-only child, why its view could not be set up.
struct LaunchGuard {
    reader: std::os::fd::OwnedFd,
}

impl LaunchGuard {
    /// Refuse a launch during a stop, else register the child's gate
    /// as the command's last `pre_exec` step.
    fn arm(
        command: &mut Command,
        program: &Program,
        adjust_oom: bool,
        view: Option<Restriction>,
    ) -> Result<Self, DevError> {
        use std::os::unix::process::CommandExt as _;
        let (permit, reader, writer) = gate_parts(program)?;
        let signal = writer.as_raw_fd();
        // SAFETY: the closure runs between fork and exec and calls only an
        // OOM adjustment, the restriction's system calls on memory
        // rendered before the fork, and the gate's atomic load and writes to
        // a descriptor prepared before the fork. The close-on-exec writer is
        // dropped by the parent with the command, after the spawn.
        unsafe {
            command.pre_exec(move || {
                let _keep = &writer;
                // Before the view, which makes procfs read-only.
                if adjust_oom {
                    adjust_child_oom(signal);
                }
                if let Some(view) = &view {
                    enter_view(view, signal)?;
                }
                check_launch_permit(permit.allowed(), signal)
            });
        }
        Ok(Self { reader })
    }

    /// A failed spawn's error: [`DevError::Interrupted`] when the child's
    /// gate refused it, the [`ViewRefused`] when its read-only view could not
    /// be set up, else `error` as it is.
    fn classify(&self, console: &ConsoleSession, error: DevError) -> DevError {
        let DevError::Spawn { program, .. } = &error else {
            return error;
        };
        match read_launch_marker(console, &self.reader, program) {
            Ok(Some(GATE_REFUSED)) => return DevError::Interrupted,
            Ok(Some(VIEW_REFUSED)) => {
                return DevError::Spawn {
                    program: program.clone(),
                    error: read_view_refusal(&self.reader),
                };
            }
            Err(read_error) => {
                console.warn(&format!("cannot read the launch marker: {read_error}"));
            }
            Ok(_) => {}
        }
        error
    }
}

/// The permit a launch checks and a non-blocking close-on-exec pipe for the
/// child's marker, after refusing a launch while a stop is pending.
/// Non-blocking: a child another thread forks meanwhile may inherit the write
/// end, so a closed write end in this process is no promise of EOF.
fn gate_parts(
    program: &Program,
) -> Result<
    (
        crate::shutdown::LaunchPermit,
        std::os::fd::OwnedFd,
        std::os::fd::OwnedFd,
    ),
    DevError,
> {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    let permit = crate::shutdown::launch_permit()
        .map_err(|error| DevError::Spawn {
            program: program.clone(),
            error,
        })?
        .ok_or(DevError::Interrupted)?;
    let mut fds = [0; 2];
    // SAFETY: a valid two-element buffer for the call's duration.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(DevError::Spawn {
            program: program.clone(),
            error: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: pipe2 just returned these two descriptors, owned by nobody else.
    let (reader, writer) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    Ok((permit, reader, writer))
}

fn check_launch_permit(allowed: bool, writer: std::os::fd::RawFd) -> std::io::Result<()> {
    if allowed {
        return Ok(());
    }
    write_marker(writer, GATE_REFUSED)?;
    Err(std::io::Error::from_raw_os_error(libc::ECANCELED))
}

/// Enter the child's restriction, or say why not and refuse the launch.
fn enter_view(view: &Restriction, writer: RawFd) -> std::io::Result<()> {
    let Err(refused) = view.enter() else {
        return Ok(());
    };
    let mut packet = [VIEW_REFUSED; 1 + REFUSAL_BYTES];
    packet[1..].copy_from_slice(&refused.to_bytes());
    write_launch_record(writer, &packet)?;
    Err(refused.errno())
}

/// The refusal behind a [`VIEW_REFUSED`] marker, as an I/O error a caller can
/// find a [`ViewRefused`] in.
fn read_view_refusal(reader: &std::os::fd::OwnedFd) -> std::io::Error {
    let mut bytes = [0; REFUSAL_BYTES];
    for byte in &mut bytes {
        match read_marker(reader) {
            Ok(Some(read)) => *byte = read,
            Ok(None) => return std::io::Error::other("incomplete read-only view refusal"),
            Err(error) => return error,
        }
    }
    std::io::Error::other(ViewRefused::from_bytes(bytes))
}

/// Send an optional OOM error before the gate or exact-exec marker. The
/// complete packet fits in one atomic pipe write and never refuses a launch.
fn adjust_child_oom(writer: RawFd) {
    if let Err(error) = crate::oom::protect_child() {
        let errno = error.raw_os_error().unwrap_or(libc::EIO);
        let mut packet = [OOM_FAILED; 1 + std::mem::size_of::<libc::c_int>()];
        packet[1..].copy_from_slice(&errno.to_ne_bytes());
        write_launch_record(writer, &packet).ok();
    }
}

fn read_launch_marker(
    console: &ConsoleSession,
    reader: &std::os::fd::OwnedFd,
    program: &Program,
) -> std::io::Result<Option<u8>> {
    let marker = read_marker(reader)?;
    if marker != Some(OOM_FAILED) {
        return Ok(marker);
    }
    let mut bytes = [0; std::mem::size_of::<libc::c_int>()];
    for byte in &mut bytes {
        *byte = read_marker(reader)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "incomplete OOM score outcome",
            )
        })?;
    }
    crate::oom::report_failure(
        console,
        &program.to_string(),
        libc::c_int::from_ne_bytes(bytes),
    );
    read_marker(reader)
}

/// Write the child-side marker without allocating or blocking after fork.
/// An interrupted write made no progress. Any other failure is a spawn
/// setup error, and the child still cannot reach exec.
fn write_marker(writer: std::os::fd::RawFd, byte: u8) -> std::io::Result<()> {
    write_launch_record(writer, &[byte])
}

fn write_launch_record(writer: RawFd, record: &[u8]) -> std::io::Result<()> {
    retry_marker_write(|| {
        // SAFETY: the record is live for the call and write checks the fd.
        let result = unsafe { libc::write(writer, record.as_ptr().cast(), record.len()) };
        match usize::try_from(result) {
            Ok(n) if n == record.len() => Ok(()),
            Ok(_) => Err(std::io::Error::from_raw_os_error(libc::EIO)),
            Err(_) => Err(std::io::Error::last_os_error()),
        }
    })
}

fn retry_marker_write(mut write: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    loop {
        match write() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Read one byte of the launch record. Once spawn has returned, the child's
/// records are already in the pipe. EOF and an empty non-blocking pipe both
/// mean there are no bytes left to read.
fn read_marker(reader: &std::os::fd::OwnedFd) -> std::io::Result<Option<u8>> {
    let mut byte = [0u8; 1];
    loop {
        // SAFETY: a valid one-byte buffer and a borrowed descriptor.
        match unsafe { libc::read(reader.as_raw_fd(), byte.as_mut_ptr().cast(), 1) } {
            1 => return Ok(Some(byte[0])),
            0 => return Ok(None),
            _ => {}
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => {}
            std::io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}

/// Spawn a process meant to outlive the current hold: the `brokkr serve`
/// supervisor (`crate::serve`). It bypasses [`stamp_launch_context`] and
/// the caller supplies a command without runtime policy. Before it
/// execs, the child leaves brokkr's session and process group (`setsid`), so
/// no terminal signal and no group signal of brokkr's reaches it, and, where
/// the hold runs inside its own accounting cgroup, moves into the holder's
/// original cgroup; a move that fails fails the spawn, since a process left
/// in the hold's group would keep it populated after the hold.
///
/// `keep` is the one descriptor the child inherits beyond its streams; every
/// other descriptor brokkr opens is close-on-exec.
pub(crate) fn spawn_detached(
    console: &ConsoleSession,
    mut command: Command,
    keep: std::os::fd::RawFd,
) -> Result<std::process::Child, DevError> {
    use std::os::unix::process::CommandExt as _;

    if super::early::active() {
        return Err(super::early::refuse("starting a detached process"));
    }
    let program = Program::Executable(command.get_program().into());
    // The supervisor outlives the make job whose tokens jobserver variables
    // name, so it gets none, like the server's saved map.
    for name in detached_keys().chain(brokkr_child_env::JOBSERVER_KEYS) {
        command.env_remove(name);
    }
    let cgroup =
        crate::lockfile::current_hold_cgroup_parent().map_err(|error| DevError::Spawn {
            program: program.clone(),
            error,
        })?;
    let cgroup_fd = cgroup.as_ref().map(AsRawFd::as_raw_fd);
    // SAFETY: the closure runs between fork and exec and calls only
    // async-signal-safe functions (setsid, fcntl, openat, write, close) on
    // descriptors and a literal prepared before the fork.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            brokkr_exec_fd::clear_close_on_exec(keep)?;
            if let Some(dir) = cgroup_fd {
                let procs = libc::openat(
                    dir,
                    c"cgroup.procs".as_ptr(),
                    libc::O_WRONLY | libc::O_CLOEXEC,
                );
                if procs < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let written = libc::write(procs, b"0".as_ptr().cast(), 1);
                let error = std::io::Error::last_os_error();
                libc::close(procs);
                if written != 1 {
                    return Err(error);
                }
            }
            Ok(())
        });
    }
    // Detachment decides who owns the process, not whether it may start: a
    // serve launched during a stop is refused like any launch.
    let gate = LaunchGuard::arm(&mut command, &program, false, None)?;
    let child = command
        .spawn()
        .map_err(|error| gate.classify(console, DevError::Spawn { program, error }))?;
    drop(cgroup);
    Ok(child)
}

/// A reservation that can lend its descriptor to one child.
pub(crate) trait SpawnLease {
    fn child_fd(&self) -> Option<BorrowedFd<'_>>;
}

/// The spawned child and the lease to release after supervising it.
#[derive(Debug)]
pub(crate) struct ReservedChild<L> {
    child: Child,
    lease: L,
}

impl<L> ReservedChild<L> {
    /// Supervise the child through reaping, then release its lease. The
    /// release can use the supervisor's state, for example to drain a FIFO.
    pub(crate) fn supervise<R, F>(
        self,
        supervise: impl FnOnce(Child) -> R,
        finish: impl FnOnce(L, &mut R) -> F,
    ) -> (R, F) {
        let mut run = supervise(self.child);
        let finished = finish(self.lease, &mut run);
        (run, finished)
    }

    #[cfg(test)]
    pub(crate) fn into_parts_for_test(self) -> (Child, L) {
        (self.child, self.lease)
    }
}

fn spawn_with_lease<L: SpawnLease, E>(
    lease: L,
    setup_error: impl FnOnce(DevError) -> E,
    spawn: impl FnOnce(RawFd) -> Result<Child, E>,
) -> Result<ReservedChild<L>, (E, L)> {
    let Some(fd) = lease.child_fd() else {
        let error = DevError::Internal("a reserved launch has no lease descriptor".into());
        return Err((setup_error(error), lease));
    };
    // The lease stays owned here until the command's spawn returns.
    match spawn(fd.as_raw_fd()) {
        Ok(child) => Ok(ReservedChild { child, lease }),
        Err(error) => Err((error, lease)),
    }
}

fn inherit_reservation(console: &ConsoleSession, command: &mut Command, fd: RawFd) {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: fcntl is async-signal-safe and touches only the child's copy
    // of the descriptor table. spawn_with_lease owns the lease until
    // the command's spawn returns.
    unsafe {
        command.pre_exec(move || brokkr_exec_fd::clear_close_on_exec(fd));
    }
    crate::shutdown::die_with_parent(command);
    crate::test_orphans::stamp(console, command);
}

/// Spawn a command while its caller retains the reservation for a larger
/// operation, such as a Git removal followed by filesystem cleanup.
pub(crate) fn spawn_borrowing(
    console: &ConsoleSession,
    command: impl Into<PreparedCommand>,
    lease: &impl SpawnLease,
) -> Result<Child, DevError> {
    let mut command = command.into();
    if let Some(fd) = lease.child_fd() {
        inherit_reservation(console, &mut command, fd.as_raw_fd());
    }
    spawn(console, command, None)
}

#[cfg(test)]
pub(crate) fn spawn_reserved_for_test<L: SpawnLease>(
    console: &ConsoleSession,
    mut command: Command,
    lease: L,
) -> Result<ReservedChild<L>, (DevError, L)> {
    spawn_with_lease(lease, std::convert::identity, |fd| {
        inherit_reservation(console, &mut command, fd);
        spawn(console, command, None)
    })
}

/// Give a script check the cohort of its launch and [`SCRIPT_CHECK_ENV`], and
/// take the hold's capability away. The rustc guard refuses on the marker, and
/// a brokkr that has it takes no lock. A descendant that lost the marker is
/// still refused by a guard that can see the hold, since it has no capability.
fn mark_script_check(command: &mut Command, launch: Option<LaunchContext>) {
    stamp_launch(command, launch);
    withhold_capability(command, SCRIPT_CHECK_ENV);
}

/// Give a stamped command `marker` instead of the hold's capability. After the
/// stamp, which would bring the capability back.
fn withhold_capability(command: &mut Command, marker: &str) {
    for name in CAPABILITY_KEYS {
        command.env_remove(name);
    }
    command.env(marker, "1");
}

fn stamp_launch_context(command: &mut Command) {
    let launch = crate::lockfile::activity::launch_context(&launch_label(command));
    stamp_launch(command, launch);
}

fn stamp_launch(command: &mut Command, launch: Option<LaunchContext>) {
    if let Some(launch) = launch {
        command.env(EXEC_ENV, launch.exec);
        match launch.capability {
            Some(capability) => {
                for (name, value) in capability.env() {
                    command.env(name, value);
                }
            }
            None => {
                for name in CAPABILITY_KEYS {
                    command.env_remove(name);
                }
            }
        }
    }
}

/// Retain all inputs of a prepared Cargo command, including policy stamps
/// and explicit unsets, so its build and probe spawn from the same value.
/// The cohort is frozen too, deliberately: build and probe are one Cargo
/// transaction, and a crate reading `BROKKR_EXEC` through `env!` would make
/// a per-spawn cohort a changed input, so the probe would find its build
/// stale. The probed snapshot is restamped at its own spawn instead
/// (`crate::launch::probed::FrozenEnv`).
pub(crate) fn freeze_env(mut command: Command, admission: Admission) -> FullEnv {
    crate::hold::stamp(&mut command);
    stamp_launch_context(&mut command);
    collect_env(&command, admission, false)
}

/// The environment a captured build and its launching Cargo invocation share.
/// Evaluation uses the build's arguments and does not run again at launch.
pub(crate) struct CargoInputs(FullEnv);

impl CargoInputs {
    pub(crate) fn prepare(
        console: &ConsoleSession,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<Self, DevError> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let cmd = ChildPolicy::cargo(None).command(
            console,
            "cargo",
            &args,
            Some(cwd),
            &env,
            ChildIsolation::Inherit,
        )?;
        Ok(Self(collect_env(&cmd.inner, cmd.admission, true)))
    }

    pub(crate) fn env(&self) -> &FullEnv {
        &self.0
    }
}

fn collect_env(command: &Command, admission: Admission, stamp_launch: bool) -> FullEnv {
    let mut env = FullEnv::from_snapshot_command(command);
    env.admission = admission;
    env.stamp_launch = stamp_launch;
    env
}

/// Why [`spawn_exact`] started nothing.
#[derive(Debug)]
pub(crate) enum ExactSpawnError {
    /// Everything before the exec failed: the working directory, brokkr's
    /// own setup in the child, the fork. brokkr's failure, not the
    /// program's.
    Setup(DevError),
    /// `execve` of the program itself refused it: not there, not
    /// permitted, no format the kernel runs, an interpreter its `#!` names
    /// that is missing. The program's failure.
    Exec(std::io::Error),
}

/// [`spawn`] for a command whose program is an absolute path to run exactly:
/// the child calls `execve` itself as the last step of its setup, with the
/// environment the command carries, so libc's lookup and its `/bin/sh`
/// fallback for a file in no executable format never apply. Which stage
/// failed is told apart by a close-on-exec pipe the child writes one byte to
/// as it reaches the exec: an `x` means the exec itself refused. The launch
/// gate ([`LaunchGuard`]) runs just before that write and marks its refusal
/// with a byte of its own, which is [`DevError::Interrupted`].
pub(crate) fn spawn_exact(
    console: &ConsoleSession,
    command: ExactCommand,
) -> Result<std::process::Child, ExactSpawnError> {
    spawn_exact_inner(console, command, false)
}

/// Only the lock command commits the hangup policy at final admission. It gets
/// [`LOCK_RUN_ENV`] instead of the hold's capability: the rustc guard refuses
/// its compiles on that marker, and a brokkr beneath it takes no lock.
pub(crate) fn spawn_lock_command(
    console: &ConsoleSession,
    command: ExactCommand,
) -> Result<std::process::Child, ExactSpawnError> {
    spawn_exact_inner(console, command, true)
}

fn spawn_exact_inner(
    console: &ConsoleSession,
    command: ExactCommand,
    lock_command: bool,
) -> Result<std::process::Child, ExactSpawnError> {
    use std::os::unix::process::CommandExt as _;

    if super::early::active() {
        return Err(ExactSpawnError::Setup(super::early::refuse(
            "starting a program",
        )));
    }
    let ExactCommand {
        command,
        mut inherited,
        arg0,
    } = command;
    let PreparedCommand {
        inner: mut command,
        admission,
    } = command;
    let program = Program::Executable(command.get_program().into());
    let setup = |error: std::io::Error| {
        ExactSpawnError::Setup(DevError::Spawn {
            program: program.clone(),
            error,
        })
    };
    stamp_launch_context(&mut command);
    if lock_command {
        withhold_capability(&mut command, LOCK_RUN_ENV);
    }
    inherited.apply(&command);
    let exact = Exact::of(&command, &inherited, arg0.as_deref()).map_err(setup)?;
    // The launch gate ([`LaunchGuard`]) shares this pipe: a refusal writes
    // its own byte where the exec stage writes `x`.
    let (permit, reader, writer) = gate_parts(&program).map_err(ExactSpawnError::Setup)?;
    let signal = writer.as_raw_fd();
    // SAFETY: the closure runs between fork and exec and calls only
    // async-signal-safe functions on memory prepared before the fork. This
    // hook is last. A missing required marker means a setup failure, while
    // reporting the OOM adjustment is best effort.
    unsafe {
        command.pre_exec(move || {
            adjust_child_oom(signal);
            let allowed = if lock_command {
                permit.admit_command()
            } else {
                permit.allowed()
            };
            check_launch_permit(allowed, signal)?;
            write_marker(signal, EXEC_REACHED)?;
            libc::execve(exact.path(), exact.argv(), exact.envp());
            Err(std::io::Error::last_os_error())
        });
    }
    let spawned = admission
        .at_spawn(|| command.spawn())
        .map_err(ExactSpawnError::Setup)?;
    drop(writer);
    let marker = read_launch_marker(console, &reader, &program);
    spawned.map_err(|error| classify_exact_failure(marker, error, setup))
}

fn classify_exact_failure(
    marker: std::io::Result<Option<u8>>,
    error: std::io::Error,
    setup: impl FnOnce(std::io::Error) -> ExactSpawnError,
) -> ExactSpawnError {
    // After the optional OOM outcome, two marker bytes identify the stage.
    // Anything else leaves it unestablished, so treat it as a setup failure.
    match marker {
        Ok(Some(GATE_REFUSED)) => ExactSpawnError::Setup(DevError::Interrupted),
        Ok(Some(EXEC_REACHED)) => ExactSpawnError::Exec(error),
        Ok(None) => setup(error),
        Ok(Some(byte)) => setup(std::io::Error::other(format!(
            "{error} (unexpected launch marker byte {byte:#04x})"
        ))),
        Err(read_error) => setup(std::io::Error::other(format!(
            "{error} (cannot read the launch marker: {read_error})"
        ))),
    }
}

/// A command [`spawn_exact`] runs, made by [`ChildPolicy::exact`]: only its
/// streams, added variables and invocation spelling can be set. A variable added
/// here (a byte-valued path such as the marker FIFO) sits outside the policy.
pub(crate) struct ExactCommand {
    command: PreparedCommand,
    inherited: FullEnv,
    arg0: Option<OsString>,
}

impl ExactCommand {
    pub(crate) fn arg0(&mut self, name: &str) {
        self.arg0 = Some(name.into());
    }

    pub(crate) fn spawn_reserved<L: SpawnLease>(
        mut self,
        console: &ConsoleSession,
        lease: L,
    ) -> Result<ReservedChild<L>, (ExactSpawnError, L)> {
        spawn_with_lease(lease, ExactSpawnError::Setup, |fd| {
            inherit_reservation(console, &mut self.command, fd);
            spawn_exact(console, self)
        })
    }

    /// SIGKILL the program if brokkr dies first (`shutdown::die_with_parent`).
    pub(crate) fn die_with_parent(&mut self) {
        crate::shutdown::die_with_parent(&mut self.command);
    }

    pub(crate) fn env(&mut self, name: &str, value: &OsStr) -> &mut Self {
        self.command.env(name, value);
        self
    }

    pub(crate) fn stdin(&mut self, stdio: Stdio) -> &mut Self {
        self.command.stdin(stdio);
        self
    }

    pub(crate) fn stdout(&mut self, stdio: Stdio) -> &mut Self {
        self.command.stdout(stdio);
        self
    }

    pub(crate) fn stderr(&mut self, stdio: Stdio) -> &mut Self {
        self.command.stderr(stdio);
        self
    }
}

impl FullEnvCommand {
    pub(crate) fn spawn_reserved<L: SpawnLease>(
        mut self,
        console: &ConsoleSession,
        lease: L,
    ) -> Result<ReservedChild<L>, (DevError, L)> {
        spawn_with_lease(lease, std::convert::identity, |fd| {
            inherit_reservation(console, &mut self.inner, fd);
            spawn_full_env(console, self, None)
        })
    }
}

/// The program, argv and environment of a command as C strings, with the
/// pointer arrays `execve` takes, made before the fork so the child
/// allocates nothing.
struct Exact {
    _strings: Vec<std::ffi::CString>,
    path: *const libc::c_char,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}

// SAFETY: the pointers point into `_strings`, owned by the same value and
// never mutated; the value is only read, by the child after the fork.
unsafe impl Send for Exact {}
// SAFETY: as for Send: shared reads of immutable memory.
unsafe impl Sync for Exact {}

impl Exact {
    fn of(command: &Command, env: &FullEnv, arg0: Option<&OsStr>) -> std::io::Result<Self> {
        let c = |bytes: &[u8]| {
            std::ffi::CString::new(bytes)
                .map_err(|_| std::io::Error::other("an argument or variable holds a NUL byte"))
        };
        let mut strings = vec![c(command.get_program().as_bytes())?];
        strings.push(c(arg0.unwrap_or_else(|| command.get_program()).as_bytes())?);
        for arg in command.get_args() {
            strings.push(c(arg.as_bytes())?);
        }
        let argc = strings.len() - 1;
        for (name, value) in env {
            let mut pair = name.as_bytes().to_vec();
            pair.push(b'=');
            pair.extend_from_slice(value.as_bytes());
            strings.push(c(&pair)?);
        }
        let path = strings[0].as_ptr();
        let mut argv: Vec<*const libc::c_char> =
            strings[1..=argc].iter().map(|s| s.as_ptr()).collect();
        argv.push(std::ptr::null());
        let mut envp: Vec<*const libc::c_char> =
            strings[argc + 1..].iter().map(|s| s.as_ptr()).collect();
        envp.push(std::ptr::null());
        Ok(Self {
            _strings: strings,
            path,
            argv,
            envp,
        })
    }

    fn path(&self) -> *const libc::c_char {
        self.path
    }

    fn argv(&self) -> *const *const libc::c_char {
        self.argv.as_ptr()
    }

    fn envp(&self) -> *const *const libc::c_char {
        self.envp.as_ptr()
    }
}

/// The launch label `brokkr lock` shows for a child: the program's file name
/// and its first few arguments.
fn launch_label(command: &Command) -> String {
    let argv = std::iter::once(command.get_program())
        .chain(command.get_args().take(3))
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    crate::history::launch_argv(argv)
}

/// Configure a captured command's streams after the common process policy.
pub(crate) fn capture_stdio(command: &mut Command) {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
}

#[cfg(test)]
mod exact_tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    #[test]
    fn invocation_spelling_is_independent_of_the_exec_path() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c");
        for name in ["sh", "./sh"] {
            let exact = Exact::of(&command, &FullEnv::new(), Some(OsStr::new(name))).unwrap();
            assert_eq!(exact._strings[0].as_bytes(), b"/bin/sh");
            assert_eq!(exact._strings[1].as_bytes(), name.as_bytes());
            assert_eq!(exact._strings[2].as_bytes(), b"-c");
            assert_eq!(exact.argv[0], exact._strings[1].as_ptr());
        }
    }

    #[test]
    fn marker_write_retries_only_interruption() {
        for result in [Ok(()), Err(std::io::Error::from_raw_os_error(libc::EIO))] {
            let errno = result.as_ref().err().and_then(std::io::Error::raw_os_error);
            let interrupted = Err(std::io::Error::from_raw_os_error(libc::EINTR));
            let mut writes = [interrupted, result].into_iter();
            let observed = retry_marker_write(|| writes.next().expect("one retry"));
            assert_eq!(observed.err().and_then(|error| error.raw_os_error()), errno);
            assert!(writes.next().is_none());
        }
    }

    #[test]
    fn marker_writes_preserve_the_byte_and_a_permanent_errno() {
        let (reader, writer) = std::io::pipe().unwrap();
        write_marker(writer.as_raw_fd(), GATE_REFUSED).unwrap();
        drop(writer);
        assert_eq!(read_marker(&reader.into()).unwrap(), Some(GATE_REFUSED));
        let error = write_marker(-1, GATE_REFUSED).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn unexpected_or_unreadable_markers_are_setup_failures() {
        let classify = |marker| {
            classify_exact_failure(
                marker,
                std::io::Error::from_raw_os_error(libc::ENOEXEC),
                |error| {
                    ExactSpawnError::Setup(DevError::Spawn {
                        program: "test program".into(),
                        error,
                    })
                },
            )
        };
        let write_only: std::os::fd::OwnedFd = std::fs::File::options()
            .write(true)
            .open("/dev/null")
            .unwrap()
            .into();
        for (marker, diagnostic) in [
            (Ok(Some(b'?')), "unexpected launch marker byte 0x3f"),
            (read_marker(&write_only), "cannot read the launch marker"),
        ] {
            match classify(marker) {
                ExactSpawnError::Setup(DevError::Spawn { error, .. }) => {
                    assert!(error.to_string().contains(diagnostic));
                }
                other => panic!("expected a setup failure: {other:?}"),
            }
        }
    }

    fn exact(
        console: &crate::output::ConsoleSession,
        program: &str,
        args: &[&str],
        cwd: &Path,
    ) -> ExactCommand {
        let program = AbsoluteExecutable::new(program.into()).unwrap();
        let mut command = ChildPolicy::plain()
            .exact(
                console,
                &program,
                args,
                Some(cwd),
                &[("BROKKR_EXACT_TEST", "set")],
                FullEnv::inherited(),
                ChildIsolation::Inherit,
            )
            .unwrap();
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    /// The child gets the command's environment over the inherited one and
    /// runs in its directory, its argv as given.
    #[test]
    fn the_exec_carries_the_commands_environment_and_argv() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("spawn_exact", "env");
        let mut command = exact(
            console,
            "/bin/sh",
            &[
                "-c",
                "printf '%s|%s|%s|%s' \"$BROKKR_EXACT_TEST\" \"$1\" \"$PWD\" \"$PATH\"",
                "sh",
                "arg",
            ],
            &dir,
        );
        command
            .inherited
            .insert("PATH".into(), "/caller-bin".into());
        let output = spawn_exact(console, command)
            .unwrap()
            .wait_with_output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        // $PWD is the directory as the kernel resolved it, through any link.
        let canonical = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(text, format!("set|arg|{}|/caller-bin", canonical.display()));
    }

    #[test]
    fn a_removed_snapshot_key_stays_absent_when_frozen() {
        let mut command = ChildPolicy::plain_command("/usr/bin/env");
        let key = OsStr::new("PATH");
        assert!(FullEnv::from_snapshot_command(&command).contains_key(key));
        command.env_remove(key);
        assert!(!freeze_env(command, Admission::default()).contains_key(key));
    }

    #[test]
    fn detached_spawn_drops_hold_and_harness_values() {
        let console = &crate::output::ConsoleSession::new();
        use brokkr_child_env::{HARNESS_ARTEFACT_DIR_ENV, RUSTC_INFO_CACHE_ENV};

        let mut cmd = ChildPolicy::plain_command("/usr/bin/env");
        cmd.env_clear()
            .env(CAPABILITY_ENV, "inherited nonce")
            .env(HARNESS_ARTEFACT_DIR_ENV, "")
            .env(RUSTC_INFO_CACHE_ENV, "0")
            .stdout(Stdio::piped());
        let output = spawn_detached(console, cmd, libc::STDERR_FILENO)
            .unwrap()
            .wait_with_output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            format!("{RUSTC_INFO_CACHE_ENV}=0\n").as_bytes()
        );
    }

    /// Under a hold that has a capability, which the ordinary test hold
    /// doesn't mint.
    #[test]
    fn a_script_check_keeps_its_cohort_and_loses_the_capability() {
        let nonce = brokkr_lock::Nonce::parse("0123456789abcdef0123456789abcdef").unwrap();
        let mut command = ChildPolicy::plain_command("true");
        command.env(CAPABILITY_ENV, "inherited nonce");
        mark_script_check(
            &mut command,
            Some(LaunchContext {
                exec: "acquisition.1".into(),
                capability: Some(crate::hold::Capability::new(nonce)),
            }),
        );
        let env = FullEnv::from_snapshot_command(&command);
        let value = |name: &str| env.get(OsStr::new(name)).and_then(|value| value.to_str());
        assert_eq!(value(EXEC_ENV), Some("acquisition.1"));
        assert_eq!(value(SCRIPT_CHECK_ENV), Some("1"));
        for name in CAPABILITY_KEYS {
            assert_eq!(value(name), None, "{name}");
        }
    }

    /// The reason crosses the launch pipe, also behind a failed OOM
    /// adjustment, and stays recognisable to the caller.
    #[test]
    fn a_refused_read_only_view_starts_nothing_and_says_why() {
        let console = &crate::output::ConsoleSession::new();
        let marker = crate::test_scratch::SCRATCH
            .dir("spawn_gate", "refused_view")
            .join("ran");
        let mut command = ChildPolicy::plain_command("touch");
        command.arg(&marker);
        let error = spawn_command(
            console,
            command,
            &Admission::default(),
            None,
            Some(Restriction::Mounts(ReadOnlyView::refused_for_test())),
        )
        .unwrap_err();
        let DevError::Spawn { error, .. } = error else {
            panic!("not a launch error");
        };
        let refused = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<ViewRefused>());
        // A sandbox around the tests refuses the step before the ID map.
        let expected = ["map the user", "create a user and mount namespace"];
        assert!(
            refused.is_some_and(|refused| {
                let refused = refused.to_string();
                expected.iter().any(|step| refused.contains(step))
            }),
            "{error}"
        );
        assert!(!marker.exists());

        let program = Program::from("probe");
        let (_permit, reader, writer) = gate_parts(&program).unwrap();
        let mut oom = [OOM_FAILED; 1 + size_of::<libc::c_int>()];
        oom[1..].copy_from_slice(&libc::EACCES.to_ne_bytes());
        write_launch_record(writer.as_raw_fd(), &oom).unwrap();
        let mut packet = [VIEW_REFUSED; 1 + REFUSAL_BYTES];
        packet[1..].copy_from_slice(&refused.unwrap().to_bytes());
        write_launch_record(writer.as_raw_fd(), &packet).unwrap();
        assert_eq!(
            read_launch_marker(console, &reader, &program).unwrap(),
            Some(VIEW_REFUSED)
        );
        assert_eq!(read_view_refusal(&reader).to_string(), error.to_string());
    }

    /// Park a forked child until a scoped stop has arrived and cleared.
    /// Socket timeouts bound a test failure on either side of the handshake.
    fn park_before_stop(
        console: &crate::output::ConsoleSession,
        command: &mut Command,
        stop: fn(),
    ) -> std::thread::JoinHandle<()> {
        use std::io::{Read as _, Write as _};
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt as _;

        let (mut parent, child) = UnixStream::pair().unwrap();
        let timeout = Some(std::time::Duration::from_secs(5));
        for stream in [&parent, &child] {
            stream.set_read_timeout(timeout).unwrap();
            stream.set_write_timeout(timeout).unwrap();
        }
        let child = OwnedFd::from(child);
        // SAFETY: the hook calls only descriptor I/O on the endpoint it
        // owns. The bytes are from a one-byte handshake.
        unsafe {
            command.pre_exec(move || {
                write_marker(child.as_raw_fd(), b'f')?;
                if read_marker(&child)? == Some(b'r') {
                    Ok(())
                } else {
                    Err(std::io::Error::from_raw_os_error(libc::EIO))
                }
            });
        }
        let guard = crate::shutdown::SigtermGuard::install(console);
        std::thread::spawn(move || {
            let mut byte = [0];
            parent.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [b'f']);
            stop();
            assert!(crate::shutdown::launch_permit().unwrap().is_none());
            assert!(guard.leave());
            assert!(crate::shutdown::launch_permit().unwrap().is_some());
            parent.write_all(b"r").unwrap();
        })
    }

    /// The stop state is process-wide, so run the scenarios in a subprocess.
    const GATE_CHILD: &str = "BROKKR_TEST_LAUNCH_GATE_CHILD";

    #[test]
    fn a_closed_launch_gate_refuses_the_child_before_its_exec() {
        let console = &crate::output::ConsoleSession::new();
        if std::env::var_os(GATE_CHILD).is_some() {
            let dir = crate::test_scratch::SCRATCH.dir("spawn_gate", "child");
            let ran = dir.join("ran");
            let args = ["-c", "touch \"$1\"", "sh", ran.to_str().unwrap()];

            let mut open = ChildPolicy::plain_command("/bin/sh");
            open.args(["-c", "true"]);
            let guard = crate::shutdown::SigtermGuard::install(console);
            // A signal to the forked child alone must not close the parent's
            // shared state through the handler inherited at fork.
            // SAFETY: raise is async-signal-safe.
            unsafe {
                use std::os::unix::process::CommandExt as _;
                open.pre_exec(|| {
                    libc::raise(libc::SIGINT);
                    Ok(())
                });
            }
            assert!(
                spawn(console, open, None)
                    .unwrap()
                    .wait()
                    .unwrap()
                    .success()
            );
            assert!(!guard.leave());

            let mut plain = ChildPolicy::plain_command("/bin/sh");
            plain.args(args);
            let stopper = park_before_stop(console, &mut plain, crate::shutdown::request_shutdown);
            assert!(matches!(
                spawn(console, plain, None),
                Err(DevError::Interrupted)
            ));
            stopper.join().unwrap();

            let mut exact = exact(console, "/bin/sh", &args, &dir);
            let stopper = park_before_stop(console, &mut exact.command.inner, || {
                // SAFETY: a guarded SIGINT to this test subprocess.
                assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
            });
            assert!(matches!(
                spawn_exact(console, exact),
                Err(ExactSpawnError::Setup(DevError::Interrupted))
            ));
            stopper.join().unwrap();

            let mut detached = ChildPolicy::plain_command("/bin/sh");
            detached.args(args);
            let stopper =
                park_before_stop(console, &mut detached, crate::shutdown::request_shutdown);
            assert!(matches!(
                spawn_detached(console, detached, libc::STDERR_FILENO),
                Err(DevError::Interrupted)
            ));
            stopper.join().unwrap();

            crate::shutdown::commit_stop();
            let mut late = ChildPolicy::plain_command("/bin/sh");
            late.args(args);
            assert!(matches!(
                spawn(console, late, None),
                Err(DevError::Interrupted)
            ));
            assert!(!ran.exists(), "a refused child never runs its program");
            return;
        }
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process::spawn::exact_tests::a_closed_launch_gate_refuses_the_child_before_its_exec",
                "--nocapture",
            ])
            .env(GATE_CHILD, "1")
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
    }

    /// A file exec refuses is the exec's refusal, never run through a shell;
    /// a working directory that is gone fails the setup before it.
    #[test]
    fn the_exec_stage_is_told_from_the_setup_before_it() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::test_scratch::SCRATCH.dir("spawn_exact", "stages");
        let junk = dir.join("junk");
        std::fs::write(&junk, b"echo through a shell\n").unwrap();
        std::fs::set_permissions(&junk, std::fs::Permissions::from_mode(0o755)).unwrap();
        match spawn_exact(
            console,
            exact(console, &junk.display().to_string(), &[], &dir),
        ) {
            Err(ExactSpawnError::Exec(error)) => {
                assert_eq!(error.raw_os_error(), Some(libc::ENOEXEC));
            }
            other => panic!("expected the exec's refusal: {other:?}"),
        }
        match spawn_exact(
            console,
            exact(console, "/bin/sh", &["-c", "true"], &dir.join("gone")),
        ) {
            Err(ExactSpawnError::Setup(_)) => {}
            other => panic!("expected a setup failure: {other:?}"),
        }
    }
}
