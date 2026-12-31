//! A stack's once steps: built, verified and launched directly under the
//! operation's hold, and accounted for afterwards.
//!
//! A Cargo member is built and snapshotted the way `brokkr build` does it,
//! and its launch probe verifies the snapshot against the build and records
//! Cargo's launch environment, refusing a configured runner. The snapshot
//! is then executed directly, never through `cargo run`, which could build
//! again at launch. A command member is resolved against the `PATH` of the
//! environment it will actually get, from the directory it runs in.
//!
//! Peers. Each declared peer slot gets its snapshot pinned for the
//! instance's life under `.brokkr/stack/<stack>/<instance>/<member>/peer-N/`,
//! so a path a step writes into config outlives the step and the artifact
//! store `brokkr clean` empties. `{peer:TARGET}` in the member's own args
//! and env, and `BROKKR_WITH_ARTIFACT`, name the pin; `BROKKR_WITH_EXE` names
//! a peer launcher that lives only as long as the step, since its saved plan
//! carries hold-bound state. The member's env applies to the peer's launch as
//! well as the step's. A step runs with the libraries its program was built
//! with (`crate::serve::libraries`), whatever the operation has built since; a
//! pinned path alone brings none. Instance directories the record no longer names are
//! swept when a step pins, once every earlier launch is accounted for.
//!
//! Ownership. Every process of a step carries `BROKKR_STACK_OP=<operation
//! id>`, under serve's carrier contract (`crate::serve::carriers`): keep it,
//! stay readable in `/proc`, stay in the launcher's PID namespace. Before
//! the spawn the operation durably records that it launches, with its
//! process scope ([`Guard::mark_launch`]); after the step ends,
//! however it ends, its group and every carrier are killed, and only a census
//! that then finds none retires that entry. Anything less fails the step and
//! leaves the entry for the next acquirer of the stack lock to account for.
//! The direct child also dies with the controller.
//!
//! Cancellation. A cancel request is checked after preparation, just before
//! the spawn and on every supervisor tick; it stops the step with one SIGTERM
//! to its group and SIGKILL after [`CANCEL_GRACE`]. A failed cancel read
//! stops the step too.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use brokkr_child_env::STACK_OP_ENV;

use super::state::{Guard, StateError};
use super::{Launch, Plan, PlannedMember};
use crate::config::{MemberKind, Segment, peer_template};
use crate::error::DevError;
use crate::launch::peers::{BuiltProgram, bind_peers};
use crate::launch::probed::{FrozenEnv, PeerLauncher};
use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use crate::output::child::{Ending, Wake};
use crate::project::Detection;
use crate::serve::carriers::{self, Exempt, Scan};
use crate::serve::libraries::Captured;

brokkr_policy::declare! {
    pub(crate) ONCE_POLICIES in "src/stack/once.rs" {
        /// How long a cancelled once step's group gets to honour SIGTERM.
        const CANCEL_GRACE: Seconds = 5;
        "Stack once-step cancel grace";
    }
}

/// The probed snapshots one operation built, one per build recipe, so a
/// target several members name is built and probed once. Each consumer still
/// pins and launches its own copy.
#[derive(Default)]
pub(crate) struct Builds {
    built: HashMap<(String, String, crate::runnables::BuildArgs), BuiltProgram>,
    /// As they were when each was built, for the programs started later.
    libraries: Option<Captured>,
}

impl Builds {
    /// The probed snapshot of `bin` under `profile`, built on first use.
    pub(super) fn get(
        &mut self,
        console: &ConsoleSession,
        lock: &LockGuard,
        detection: &Detection,
        bin: &str,
        profile: &crate::build::RustProfile,
        build: &crate::runnables::BuildArgs,
    ) -> Result<BuiltProgram, DevError> {
        let key = (bin.to_owned(), profile.label().to_owned(), build.clone());
        if let Some(program) = self.built.get(&key) {
            return Ok(program.clone());
        }
        let state = crate::clean::layout::ProjectState::new(detection.project_root.as_path());
        let store = state.artifacts_dir();
        build.announce(console, bin);
        let pending = crate::runnables::cmd_build_probed(
            console,
            lock,
            detection.build_root.as_path(),
            &store,
            detection.config.bin.as_ref(),
            crate::runnables::TargetName::Named(Some(bin)),
            Some(profile.clone()),
            build,
        )?
        .ok_or_else(|| DevError::Internal(format!("the stack build did not resolve {bin}")))?;
        let mut program = pending.probe(console, lock)?;
        let libraries = match &mut self.libraries {
            Some(libraries) => libraries,
            none => none.insert(Captured::new(console, &state)?),
        };
        libraries.capture(&mut program.program.env)?;
        self.built.insert(key, program.clone());
        Ok(program)
    }
}

/// What one operation needs to launch its once steps.
pub(crate) struct Steps<'a> {
    pub(crate) console: &'a ConsoleSession,
    pub(crate) lock: &'a LockGuard,
    pub(crate) detection: &'a Detection,
    pub(crate) builds: Builds,
}

/// The prepared launch of one step.
struct Prepared {
    exe: PathBuf,
    args: Vec<OsString>,
    cwd: PathBuf,
    env: crate::process::spawn::FullEnv,
    /// Kept until the step has ended: the peers' launch plans.
    _launchers: Vec<PeerLauncher>,
}

impl Steps<'_> {
    /// Run once member `member` of `plan` to completion under `guard`'s
    /// operation. `Ok` only when it exited 0 and none of its processes is
    /// left; a cancel is [`DevError::Interrupted`].
    pub(crate) fn run(
        &mut self,
        guard: &mut Guard<'_>,
        plan: &Plan,
        member: &str,
    ) -> Result<(), DevError> {
        let planned = plan.members.get(member).ok_or_else(|| {
            DevError::Internal(format!("stack {} has no member {member}", plan.stack))
        })?;
        if planned.kind != MemberKind::Once {
            return Err(DevError::Internal(format!(
                "member {member} is a serve, not a once step"
            )));
        }
        let instance = guard
            .instance()
            .map(|instance| instance.id.clone())
            .ok_or_else(|| {
                DevError::Internal(format!("once step {member} launched with no instance"))
            })?;
        cancelled(guard)?;
        let op = guard.operation().id.as_str().to_owned();
        let prepared = self.prepare(guard, plan, instance.as_str(), member, planned, &op)?;
        cancelled(guard)?;
        guard.mark_launch().map_err(state_error)?;

        self.console
            .run_msg(&format!("stack {}: running once step {member}", plan.stack));
        let mut cancel_failed = None;
        let launched = crate::output::child::run_passthrough_observed(
            self.console,
            &prepared.exe,
            &prepared.args,
            &prepared.cwd,
            &prepared.env,
            self.lock,
            CANCEL_GRACE,
            |_: Wake| match guard.cancel_requested() {
                Ok(false) => None,
                Ok(true) => Some("a down cancelled the operation".into()),
                Err(error) => {
                    let why = format!("cannot read the cancel request: {error}");
                    cancel_failed = Some(why.clone());
                    Some(why)
                }
            },
        );
        drop(prepared);
        // However the step ended, nothing it started may outlive it
        // unaccounted for: the census decides, not the exit status.
        let unresolved = account(self.console, guard, &op);
        let (ending, elapsed) = launched?;
        if let Some(why) = unresolved {
            return Err(DevError::Refused(format!("once step {member}: {why}")));
        }
        match ending {
            Ending::Exited(0) => {
                self.console.run_msg(&format!(
                    "once step {member} finished after {}",
                    crate::output::format_duration(elapsed)
                ));
                Ok(())
            }
            Ending::Exited(code) => Err(DevError::Refused(format!(
                "once step {member} failed (exit {code})"
            ))),
            Ending::Signalled(signal) => Err(DevError::Refused(format!(
                "once step {member} was killed by signal {signal}"
            ))),
            Ending::StopMarker(_) => match cancel_failed {
                Some(why) => Err(DevError::Refused(format!(
                    "once step {member} stopped: {why}"
                ))),
                None => Err(DevError::Interrupted),
            },
            Ending::Interrupted => Err(DevError::Interrupted),
            Ending::Deadline(_) | Ending::WaitFailed(_) => Err(DevError::Refused(format!(
                "once step {member} could not be supervised to its end"
            ))),
        }
    }

    fn prepare(
        &mut self,
        guard: &Guard<'_>,
        plan: &Plan,
        instance: &str,
        member: &str,
        planned: &PlannedMember,
        op: &str,
    ) -> Result<Prepared, DevError> {
        let detection = self.detection;
        match &planned.launch {
            Launch::Command { argv } => {
                let Some((name, fixed)) = argv.split_first() else {
                    return Err(DevError::Internal(
                        "configured command has no executable".into(),
                    ));
                };
                let env = launch_env(&FrozenEnv::inherited(), planned, &BTreeMap::new(), [], op)?;
                let cwd = detection.project_root.as_path().to_path_buf();
                let exe = crate::process::spawn::lookup_executable(
                    name,
                    &cwd,
                    env.get(OsStr::new("PATH")).map(OsString::as_os_str),
                )
                .map_err(|why| {
                    DevError::Refused(format!("once step {member} ({}): {why}", planned.program))
                })?;
                let args = fixed
                    .iter()
                    .map(OsString::from)
                    .chain(literal_then_expanded(planned, &BTreeMap::new())?)
                    .collect();
                Ok(Prepared {
                    exe: std::path::absolute(exe)?,
                    args,
                    cwd,
                    env,
                    _launchers: Vec::new(),
                })
            }
            Launch::Cargo {
                bin,
                profile,
                peers,
                build,
            } => {
                let mut outer = self
                    .builds
                    .get(self.console, self.lock, detection, bin, profile, build)?
                    .program;
                let mut built = Vec::with_capacity(peers.len());
                for peer in peers {
                    built.push(self.builds.get(
                        self.console,
                        self.lock,
                        detection,
                        peer,
                        profile,
                        &Default::default(),
                    )?);
                }
                let pins = Pins::new(detection, &plan.stack, instance);
                if !built.is_empty() {
                    if guard.unresolved_launches().next().is_none() {
                        pins.sweep_others(self.console);
                    }
                    for (slot, peer) in built.iter_mut().enumerate() {
                        peer.program.path = pins.pin(member, slot, &peer.program.path)?;
                    }
                }
                let by_target: BTreeMap<&str, PathBuf> = peers
                    .iter()
                    .zip(&built)
                    .rev()
                    .map(|(name, peer)| (name.as_str(), peer.program.path.clone()))
                    .collect();
                let launchers = built
                    .iter()
                    .map(|_| PeerLauncher::new(self.console))
                    .collect::<Result<Vec<_>, _>>()?;
                let bindings = bind_peers(
                    &mut outer.env,
                    &mut built,
                    launchers.iter().map(|launcher| launcher.path.as_path()),
                )?;
                let env = launch_env(&outer.env, planned, &by_target, bindings, op)?;
                for (launcher, peer) in launchers.iter().zip(&mut built) {
                    peer_env(&mut peer.program.env, planned, &by_target, op)?;
                    launcher.install(self.console, &peer.program, &env)?;
                }
                Ok(Prepared {
                    exe: outer.path.clone(),
                    args: literal_then_expanded(planned, &by_target)?,
                    cwd: detection.build_root.as_path().to_path_buf(),
                    env,
                    _launchers: launchers,
                })
            }
        }
    }
}

/// The step's environment: the base without other members' private
/// variables, the generated peer bindings, the member's env, then the
/// operation mark. The config refuses every `BROKKR_` key in a member's env,
/// so neither the mark, the bindings nor the hold's stamps can be overridden
/// by it, and keeps another member's private names out of it.
fn launch_env(
    base: &FrozenEnv,
    planned: &PlannedMember,
    peers: &BTreeMap<&str, PathBuf>,
    bindings: impl IntoIterator<Item = (OsString, OsString)>,
    op: &str,
) -> Result<crate::process::spawn::FullEnv, DevError> {
    let additions: Vec<(OsString, OsString)> = bindings
        .into_iter()
        .chain(member_env(planned, peers)?)
        .chain([(STACK_OP_ENV.into(), op.into())])
        .collect();
    let mut base = base.clone();
    base.remove_all(&planned.env_excluded);
    Ok(base.with_additions(additions))
}

/// A peer's own record, which its plan saves beside the step's base: the
/// member's exclusions and env apply to it too, and it carries the
/// operation's mark.
fn peer_env(
    env: &mut FrozenEnv,
    planned: &PlannedMember,
    peers: &BTreeMap<&str, PathBuf>,
    op: &str,
) -> Result<(), DevError> {
    env.remove_all(&planned.env_excluded);
    for (key, value) in member_env(planned, peers)? {
        env.set(key, value);
    }
    env.set(STACK_OP_ENV, op);
    Ok(())
}

pub(super) fn member_env(
    planned: &PlannedMember,
    peers: &BTreeMap<&str, PathBuf>,
) -> Result<Vec<(OsString, OsString)>, DevError> {
    planned
        .env
        .iter()
        .map(|(key, value)| Ok((OsString::from(key), expand(value, peers)?)))
        .collect()
}

/// The program's fixed args as written, then the member's, expanded.
pub(super) fn literal_then_expanded(
    planned: &PlannedMember,
    peers: &BTreeMap<&str, PathBuf>,
) -> Result<Vec<OsString>, DevError> {
    planned
        .fixed_args
        .iter()
        .map(|arg| Ok(OsString::from(arg)))
        .chain(planned.args.iter().map(|arg| expand(arg, peers)))
        .collect()
}

/// Expand `{peer:TARGET}` to the member's own pinned peer path, keeping the
/// path's bytes.
fn expand(value: &str, peers: &BTreeMap<&str, PathBuf>) -> Result<OsString, DevError> {
    let mut out = OsString::new();
    for segment in peer_template(value).map_err(DevError::Config)? {
        match segment {
            Segment::Text(text) => out.push(text),
            Segment::Peer(target) => out.push(peers.get(target).ok_or_else(|| {
                DevError::Internal(format!(
                    "{{peer:{target}}} has no peer slot, which the load refuses"
                ))
            })?),
        }
    }
    Ok(out)
}

/// Kill whatever of the operation's once steps is left and retire its
/// launch entry on a clean census. `Some(why)` when it cannot be retired.
fn account(console: &ConsoleSession, guard: &mut Guard<'_>, op: &str) -> Option<String> {
    // The controller never carries the mark (a descendant of the operation
    // is refused before it acquires), so every carrier is the step's.
    match carriers::sweep_marked(console, STACK_OP_ENV, op, Exempt::Nothing) {
        Scan::Known(left) if left.is_empty() => match guard.settle_launch() {
            Ok(()) => None,
            Err(error) => Some(format!("its launch could not be retired: {error}")),
        },
        Scan::Known(left) => Some(format!(
            "{} of its processes outlived it and could not be killed ({})",
            left.len(),
            carriers::describe_sample(&left)
        )),
        Scan::Unknown(why) => Some(format!(
            "whether its processes are gone cannot be told ({why})"
        )),
    }
}

pub(super) fn cancelled(guard: &Guard<'_>) -> Result<(), DevError> {
    crate::shutdown::check_stop()?;
    match guard.cancel_requested() {
        Ok(false) => Ok(()),
        Ok(true) => Err(DevError::Interrupted),
        Err(error) => Err(DevError::Refused(format!(
            "cannot read the stack's cancel request: {error}"
        ))),
    }
}

pub(super) fn state_error(error: StateError) -> DevError {
    match error {
        StateError::Io(error) => DevError::Io(error),
        other => DevError::Refused(other.to_string()),
    }
}

/// Remove a retired instance's pinned once-step peers, under the stack
/// lock once the record no longer names the instance. A failure is a
/// warning: the next pin sweeps what is left.
pub(super) fn remove_pins(console: &ConsoleSession, root: &Path, stack: &str, instance: &str) {
    let state = crate::clean::layout::ProjectState::new(root);
    let dir = state.stack_dir().join(stack).join(instance);
    // The checkout can change under a recorded root: only a real directory
    // chain below it, no link on the way, is removed through.
    match state.existing_store_dir(&dir) {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            console.warn(&format!(
                "leaving stack pins {}: {e}",
                crate::output::path(&dir)
            ));
            return;
        }
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => console.warn(&format!(
            "could not remove retired stack pins {}: {e}",
            crate::output::path(&dir)
        )),
    }
}

/// One instance's pinned peer snapshots.
struct Pins {
    state: crate::clean::layout::ProjectState,
    stack: PathBuf,
    instance: PathBuf,
}

impl Pins {
    fn new(detection: &Detection, stack: &str, instance: &str) -> Self {
        let state = crate::clean::layout::ProjectState::new(detection.project_root.as_path());
        let stack = state.stack_dir().join(stack);
        let instance = stack.join(instance);
        Self {
            state,
            stack,
            instance,
        }
    }

    /// Pin `snapshot` as `member`'s peer slot `slot`, in a slot directory
    /// created exclusively, so nothing is written through an existing file.
    /// The copy and every directory on the way are synced before its path
    /// is handed out.
    fn pin(&self, member: &str, slot: usize, snapshot: &Path) -> Result<PathBuf, DevError> {
        self.pin_with_sync(member, slot, snapshot, |path| {
            std::fs::File::open(path)
                .and_then(|file| crate::fs_sync::sync_all(&file))
                .map_err(|e| DevError::io_at("cannot sync the peer pin", path, e))
        })
    }

    fn pin_with_sync(
        &self,
        member: &str,
        slot: usize,
        snapshot: &Path,
        mut sync: impl FnMut(&Path) -> Result<(), DevError>,
    ) -> Result<PathBuf, DevError> {
        let name = snapshot
            .file_name()
            .ok_or_else(|| DevError::Internal("a peer snapshot has no file name".into()))?;
        let member_dir = self.instance.join(member);
        self.state.store_dir(&member_dir).map_err(|e| {
            DevError::io_at("cannot create the stack pin directory", &member_dir, e)
        })?;
        let slot_dir = member_dir.join(format!("peer-{}", slot + 1));
        std::fs::create_dir(&slot_dir)
            .map_err(|e| DevError::io_at("cannot create the peer pin", &slot_dir, e))?;
        let pinned = slot_dir.join(name);
        if std::fs::hard_link(snapshot, &pinned).is_err() {
            std::fs::copy(snapshot, &pinned)
                .map_err(|e| DevError::io_at("cannot pin the peer snapshot at", &pinned, e))?;
        }
        // A previous attempt may have created any prefix without syncing
        // its parent. Confirm every entry up to the checkout on every pin.
        let project = self
            .state
            .root()
            .parent()
            .ok_or_else(|| DevError::Internal("stack state has no project directory".into()))?;
        for path in pinned.ancestors() {
            sync(path)?;
            if path == project {
                break;
            }
        }
        Ok(std::path::absolute(pinned)?)
    }

    /// Remove the stack's instance directories other than this one. Only
    /// called under the stack lock with every launch accounted for, when the
    /// record names this instance alone.
    fn sweep_others(&self, console: &ConsoleSession) {
        let Ok(entries) = std::fs::read_dir(&self.stack) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_token = entry
                .file_name()
                .to_str()
                .and_then(brokkr_lock::RunToken::parse)
                .is_some();
            if path != self.instance
                && is_token
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && let Err(error) = std::fs::remove_dir_all(&path)
            {
                console.warn(&format!(
                    "could not remove retired stack pins {}: {error}",
                    crate::output::path(&path)
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    fn member(fixed: &[&str], args: &[&str], env: &[(&str, &str)]) -> PlannedMember {
        PlannedMember {
            program: "app".into(),
            launch: Launch::Command {
                argv: vec!["tool".into()],
            },
            fixed_args: fixed.iter().map(|&s| s.into()).collect(),
            args: args.iter().map(|&s| s.into()).collect(),
            env: env.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
            env_private: std::collections::BTreeSet::new(),
            env_excluded: std::collections::BTreeSet::new(),
            prerequisites: std::collections::BTreeSet::new(),
            kind: MemberKind::Once,
        }
    }

    /// Another member's private variable is dropped from the inherited base
    /// and the step keeps the rest.
    #[test]
    fn another_members_private_variable_is_dropped() {
        let mut base = crate::launch::probed::test_env();
        base.set("TOKEN", "secret");
        base.set("HOME", "/home/u");
        let mut planned = member(&[], &[], &[]);
        let env = launch_env(&base, &planned, &BTreeMap::new(), [], "op").unwrap();
        assert_eq!(env.get(OsStr::new("TOKEN")), Some(&"secret".into()));
        planned.env_excluded.insert("TOKEN".into());
        let env = launch_env(&base, &planned, &BTreeMap::new(), [], "op").unwrap();
        assert!(env.get(OsStr::new("TOKEN")).is_none());
        assert_eq!(env.get(OsStr::new("HOME")), Some(&"/home/u".into()));

        // A peer's own record, saved beside that base, loses it too, so the
        // peer launcher's merge cannot bring it back.
        let mut peer = crate::launch::probed::test_env();
        peer.set("TOKEN", "secret");
        peer_env(&mut peer, &planned, &BTreeMap::new(), "op").unwrap();
        let saved = peer.with_additions(Vec::<(OsString, OsString)>::new());
        assert!(saved.get(OsStr::new("TOKEN")).is_none());
        assert_eq!(saved.get(OsStr::new(STACK_OP_ENV)), Some(&"op".into()));
    }

    #[test]
    fn only_the_members_own_args_expand_and_paths_keep_their_bytes() {
        let pin = PathBuf::from(OsStr::from_bytes(b"/pins/peer-1/svg\xff"));
        let peers = BTreeMap::from([("svg", pin.clone())]);
        let planned = member(&["{peer:svg}"], &["--svg={peer:svg}", "plain"], &[]);
        let args = literal_then_expanded(&planned, &peers).unwrap();
        assert_eq!(args[0], OsStr::new("{peer:svg}"));
        assert_eq!(args[1].as_bytes(), b"--svg=/pins/peer-1/svg\xff");
        assert_eq!(args[2], OsStr::new("plain"));
    }

    #[test]
    fn the_operation_mark_and_bindings_follow_the_member_env() {
        let pin = PathBuf::from("/pins/peer-1/svg");
        let peers = BTreeMap::from([("svg", pin.clone())]);
        let planned = member(&[], &[], &[("SVG", "{peer:svg}"), ("PATH", "/bin")]);
        let env = launch_env(
            &crate::launch::probed::test_env(),
            &planned,
            &peers,
            [("BROKKR_WITH_ARTIFACT".into(), pin.clone().into_os_string())],
            "op-id",
        )
        .unwrap();
        let get = |key: &str| env.get(OsStr::new(key)).cloned();
        assert_eq!(get("SVG"), Some("/pins/peer-1/svg".into()));
        assert_eq!(get("PATH"), Some("/bin".into()));
        assert_eq!(get(STACK_OP_ENV), Some("op-id".into()));
        assert_eq!(get("BROKKR_WITH_ARTIFACT"), Some(pin.into_os_string()));
    }

    #[test]
    fn a_pin_is_a_fresh_synced_copy_per_slot() {
        let root = crate::test_scratch::SCRATCH.dir("stack_once", "pins");
        let snapshot = root.join("svg");
        std::fs::write(&snapshot, b"exe").unwrap();
        let state = crate::clean::layout::ProjectState::new(&root);
        let stack = state.stack_dir().join("dev");
        let instance = brokkr_lock::RunToken::try_mint().unwrap();
        let pins = Pins {
            state,
            instance: stack.join(instance.as_str()),
            stack: stack.clone(),
        };
        assert!(!stack.exists());
        for slot in 0..2 {
            let mut synced = Vec::new();
            let result = pins.pin_with_sync("layout", slot, &snapshot, |path| {
                synced.push(path.to_path_buf());
                if slot == 0 && path == stack {
                    return Err(DevError::Internal("interrupted sync".into()));
                }
                Ok(())
            });
            let member = pins.instance.join("layout");
            let dir = member.join(format!("peer-{}", slot + 1));
            let mut expected = vec![
                dir.join("svg"),
                dir,
                member,
                pins.instance.clone(),
                stack.clone(),
            ];
            if slot == 0 {
                assert!(result.is_err());
            } else {
                assert!(result.is_ok());
                expected.extend([
                    pins.state.stack_dir(),
                    pins.state.root().to_path_buf(),
                    root.clone(),
                ]);
            }
            assert_eq!(synced, expected);
        }
        let first = pins.pin("layout", 2, &snapshot).unwrap();
        let second = pins.pin("layout", 3, &snapshot).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&second).unwrap(), b"exe");
        // A slot is never reused within an instance.
        assert!(pins.pin("layout", 2, &snapshot).is_err());

        let retired = brokkr_lock::RunToken::try_mint().unwrap();
        std::fs::create_dir_all(stack.join(retired.as_str())).unwrap();
        std::fs::create_dir_all(stack.join("not-a-token")).unwrap();
        pins.sweep_others(&ConsoleSession::new());
        assert!(!stack.join(retired.as_str()).exists());
        assert!(stack.join("not-a-token").exists());
        assert!(first.exists());
    }
}
