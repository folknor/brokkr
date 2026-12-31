//! `brokkr serve`: long-lived dev servers that do not hold the global lock.
//!
//! A start runs under the dispatch hold: it builds the program (and a `--with`
//! target) as snapshots, replaces a live generation of the same identity
//! (state root plus name) once `stack::ownership` admits the start (a
//! stack's reservation or member refuses a plain start), publishes a new generation in the per-user
//! registry (`registry`), spawns a detached brokkr supervisor that owns the
//! server (`supervisor`), and returns, releasing the hold. From then on the
//! generation is a bench-lock: every measurement refuses while one is
//! outstanding ([`refuse_measurement`]), every other locked command only
//! warns ([`warn_if_live`]), and listing and stopping take no lock at all.
//! The snapshots are linked into the generation directory
//! `.brokkr/serve/NAME.TOKEN/` under the state root, with copies of the
//! libraries they may load from the target directory.
//!
//! Listings and warnings observe the registry without changing it.
//! Measurement and clean reconcile released entries. Stop and replacement
//! act on the selected generations. Corrupt records and scope gaps remain
//! outstanding. [`lock_report`] and [`kill_report`] render the lock and kill
//! commands' lines.
//!
//! # What is guaranteed
//!
//! While a generation's supervisor executes its protocol, the generation's
//! ownership lock is held and every measurement refuses. The supervisor
//! releases ownership after trying to reap its server, SIGKILL its process
//! group, and sweep its carriers. Measurement checks and publication both
//! run under the global hold, so ownership exclusion is strict.
//!
//! After the supervisor is gone - it exited, or something SIGKILLed it - the
//! generation stays outstanding until a carrier scan in its namespace finds
//! none of its processes (`carriers`), and every process the scan finds is
//! SIGKILLed. That part is best effort, conservative on every uncertainty it
//! can see: a process that drops `BROKKR_SERVE`, turns undumpable, leaves the
//! namespace, or is forked unobserved while a scan passes escapes it. A
//! kernel-contained generation (its own delegated cgroup) is what would make
//! it strict.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::DevError;
use crate::output;
use brokkr_child_env::SERVE_ENV;
use brokkr_lock::RunToken;

pub(crate) mod carriers;
pub(crate) mod libraries;
mod log;
pub(crate) use log::SERVE_LOG_POLICIES;
mod registry;
pub(crate) use registry::{
    REGISTRY_POLICIES, Scope as RecordedScope, StackTag, foreign_pid_namespace, scope_of_recorded,
};
mod report;
mod start;
mod stop;
mod supervisor;
#[cfg(test)]
mod tests;

pub(crate) use report::{
    Listed, cmd_list, kill_report, listing, lock_report, lock_summary, pinning, refuse_measurement,
    warn_if_live,
};
pub(crate) use start::{
    Args, Bound, Launch, Pending, StartRequest, preflight_start, prepare, refuse_nested_start,
    start, valid_name,
};
pub(crate) use stop::{cmd_stop, stop_generation};
pub(crate) use supervisor::{SUPERVISOR_ARG, run_invocation as run_supervisor};

use carriers::{Carrier, Scan};
use registry::{Entry, Intent, Phase, State, Status};

/// The generation directory's slot for the served program.
const PROGRAM_SLOT: &str = "program";
/// The generation directory's slot for the `--with` executable.
const WITH_SLOT: &str = "with";
/// The generation directory's slot for copies of shared libraries: one
/// directory for the program and one per peer, each as `libraries::pin`
/// lays it out.
const LIBRARY_SLOT: &str = "lib";
/// A private file with the complete environment for this generation.
const LAUNCH_ENV_FILE: &str = "launch.env";

brokkr_policy::declare! {
    pub(crate) SERVE_POLICIES in "src/serve.rs" {
        /// The default SIGTERM grace a server gets before its group is SIGKILLed.
        pub(crate) const DEFAULT_GRACE: Seconds = 5;
        "Serve TERM grace" => "serve --grace";
        /// The default `--ready` wait.
        pub(crate) const DEFAULT_READY_TIMEOUT: Seconds = 60;
        "Serve readiness timeout" => "serve --ready-timeout";
        /// How long a start waits for the supervisor to report its server spawned.
        const START_BUDGET: Seconds = 15;
        "Serve start budget";
        /// How long a stop waits for a starting supervisor to publish its identity.
        const STATE_WAIT: Seconds = 5;
        "Serve state publication wait";
        /// What a stop allows the supervisor beyond the server's grace: the group
        /// SIGKILL, the reap and its own carrier sweep.
        const STOP_MARGIN: Seconds = 10;
        "Serve stop wait margin";
        /// How long a stop waits after SIGKILLing a supervisor that would not exit.
        const KILL_WAIT: Seconds = 3;
        "Serve kill confirmation wait";
        /// Remaining carrier checks and retirement after the supervisor's wait.
        const CLEANUP_WAIT: Seconds = 5;
        "Serve cleanup wait";
        const POLL: Milliseconds = 50;
        "Serve lifecycle poll";
        const MAX_NAME_BYTES: Bytes(usize) = 64;
        "Serve name length cap";
    }
}
/// Largest whole-second grace the registry's u64 millisecond field can hold.
pub(crate) const MAX_GRACE_SECS: u64 = u64::MAX / 1000;

/// A monotonic origin plus a budget, without adding an arbitrary CLI timeout
/// to an Instant that might not represent it.
/// This bounds wait loops and flock acquisition. Filesystem and procfs calls
/// may still block in the kernel.
#[derive(Clone, Copy)]
struct Deadline {
    started: Instant,
    budget: Duration,
}

impl Deadline {
    fn new(started: Instant, budget: Duration) -> Self {
        Self { started, budget }
    }

    fn remaining(self) -> Duration {
        self.budget.saturating_sub(self.started.elapsed())
    }

    fn sleep(self, poll: Duration) -> bool {
        let left = self.remaining();
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(poll));
        true
    }
}

/// Where one outstanding generation stands.
#[derive(Debug)]
enum Standing {
    /// Its flock is held but its supervisor has published nothing yet.
    Starting,
    /// Its supervisor executes the protocol.
    Supervised(State),
    /// Its supervisor is gone and these carriers are still visible.
    Abandoned(Vec<Carrier>),
    /// Nothing can be established about it from here.
    Unknown(String),
    /// The intent or live supervisor snapshot cannot be trusted.
    Corrupt(String),
}

/// An outstanding generation: one whose responsibility is not retired.
#[derive(Debug)]
struct Outstanding {
    token: RunToken,
    intent: Option<Intent>,
    standing: Standing,
}

impl Outstanding {
    /// Project and serve name, and the stack whose member it is, so every
    /// report says what owns the generation.
    fn name(&self) -> String {
        match &self.intent {
            Some(i) => match &i.stack {
                Some(tag) => format!("{}/{} (stack {})", i.project(), i.name, tag.stack),
                None => format!("{}/{}", i.project(), i.name),
            },
            None => "unreadable serve".into(),
        }
    }

    fn short_id(&self) -> &str {
        registry::short_id(&self.token)
    }

    /// Listing IDs double as stop selectors. A bare short ID can match
    /// another token or a name, so use the explicit token if either matches.
    /// A stack member's generation is stopped alone only by its exact id,
    /// any shorter selector being refused for it, so it is listed by that.
    fn listed_id(&self, live: &[Self]) -> String {
        if matches!(self.standing, Standing::Corrupt(_))
            || self.intent.as_ref().is_some_and(|i| i.stack.is_some())
        {
            return self.selector();
        }
        let short = self.short_id();
        if live.iter().any(|other| {
            other.token != self.token
                && (other.token.as_str().starts_with(short)
                    || other
                        .intent
                        .as_ref()
                        .is_some_and(|intent| intent.name == short))
        }) {
            format!("id:{}", self.token.as_str())
        } else {
            short.to_owned()
        }
    }

    fn selector(&self) -> String {
        format!("id:{}", self.token.as_str())
    }

    fn describe(&self) -> String {
        self.describe_with_id(&self.selector())
    }

    fn describe_with_id(&self, id: &str) -> String {
        let standing = match &self.standing {
            Standing::Starting => "starting".to_owned(),
            Standing::Supervised(state) => match (state.phase, state.server) {
                (Phase::Serving, Some(server)) => {
                    let ready = match &self.intent {
                        Some(intent) if intent.awaits_ready => {
                            if log::ready_recorded(&intent.generation()) {
                                ", ready"
                            } else {
                                ", not ready"
                            }
                        }
                        _ => "",
                    };
                    format!("serving{ready}, PID {}", server.pid().get())
                }
                (Phase::Ended, _) => "stopping".to_owned(),
                _ => "starting".to_owned(),
            },
            Standing::Abandoned(left) => format!(
                "supervisor gone, {} left ({})",
                output::count(left.len(), "process"),
                carriers::describe_sample(left)
            ),
            Standing::Unknown(why) => format!("unknown: {why}"),
            Standing::Corrupt(why) => format!("corrupt registry entry: {why}"),
        };
        format!("{} [{id}] {standing}", self.name())
    }
}

fn registry_dir() -> Result<PathBuf, DevError> {
    registry::dir().ok_or_else(|| {
        DevError::Config("$HOME is not set or is empty - cannot locate the serve registry".into())
    })
}

fn io(context: &str) -> impl FnOnce(std::io::Error) -> DevError + '_ {
    move |e| DevError::Config(format!("{context}: {e}"))
}

/// Observe every outstanding generation without signalling or retiring it.
fn inspect(dir: &Path) -> Result<Vec<Outstanding>, DevError> {
    collect_matching(dir, |_| true)
}

fn collect_matching(
    dir: &Path,
    matches: impl Fn(&Entry) -> bool,
) -> Result<Vec<Outstanding>, DevError> {
    let entries = registry::entries(dir).map_err(io("cannot read the serve registry"))?;
    Ok(entries
        .into_iter()
        .filter(matches)
        .filter_map(|entry| match assess(entry, None) {
            Assessment::Outstanding(one) => Some(one),
            Assessment::Quiescent(_) => None,
        })
        .collect())
}

/// An observation or a cleanup pass has the same outcomes. Only a quiescent
/// generation supplies validated intent to retirement.
enum Assessment {
    Outstanding(Outstanding),
    Quiescent(Intent),
}

fn assess(entry: Entry, sweep: Option<&ConsoleSession>) -> Assessment {
    let Entry {
        token,
        intent,
        status,
    } = entry;
    let standing = match status {
        Status::Owned(state) => state.map_or(Standing::Starting, Standing::Supervised),
        Status::Corrupt(why) => Standing::Corrupt(why),
        Status::Released => match intent {
            Some(intent) => {
                return assess_released(intent, |token| match sweep {
                    Some(console) => carriers::sweep(console, token, carriers::Exempt::Family),
                    None => carriers::scan(token, carriers::Exempt::Family),
                });
            }
            None => Standing::Corrupt("released generation has no intent".into()),
        },
    };
    Assessment::Outstanding(Outstanding {
        token,
        intent,
        standing,
    })
}

const UNKNOWN_SCOPE: &str = "started in another PID namespace, or its scope cannot be read here";

fn assess_released(intent: Intent, census: impl FnOnce(&str) -> Scan) -> Assessment {
    let standing = match registry::scope_of(&intent) {
        registry::Scope::EarlierBoot => return Assessment::Quiescent(intent),
        registry::Scope::Unknown => Standing::Unknown(UNKNOWN_SCOPE.into()),
        registry::Scope::Here => match census(intent.token.as_str()) {
            Scan::Known(left) if left.is_empty() => return Assessment::Quiescent(intent),
            Scan::Known(left) => Standing::Abandoned(left),
            Scan::Unknown(why) => Standing::Unknown(why),
        },
    };
    Assessment::Outstanding(Outstanding {
        token: intent.token.clone(),
        intent: Some(intent),
        standing,
    })
}

/// Measurement and clean may sweep all released generations. The global
/// hold excludes publication and lets us discard interrupted intent stages.
fn outstanding(console: &ConsoleSession, dir: &Path) -> Result<Vec<Outstanding>, DevError> {
    registry::clear_pending(console, dir);
    let entries = registry::entries(dir).map_err(io("cannot read the serve registry"))?;
    reconcile(console, dir, entries)
}

fn reconcile(
    console: &ConsoleSession,
    dir: &Path,
    entries: impl IntoIterator<Item = Entry>,
) -> Result<Vec<Outstanding>, DevError> {
    let mut live = Vec::new();
    for entry in entries {
        match assess(entry, Some(console)) {
            Assessment::Outstanding(one) => live.push(one),
            Assessment::Quiescent(intent) => registry::retire(console, dir, &intent, None)
                .map_err(io("cannot retire a serve entry"))?,
        }
    }
    Ok(live)
}

/// Whole seconds since the Unix epoch; `None` when the clock reads before it.
fn unix_now() -> Option<u64> {
    crate::wall_clock::since_unix_epoch(std::time::SystemTime::now())
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

/// Where a stop's first SIGTERM goes. The grace, the final group SIGKILL and
/// the token sweep are the same in both.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum KillMode {
    /// The server's whole process group.
    #[default]
    Group,
    /// The server alone, so children it means to outlive its own SIGTERM
    /// (draining work) keep running until it exits or the grace ends.
    Mixed,
}

impl KillMode {
    pub(crate) fn is_group(&self) -> bool {
        *self == Self::Group
    }
}

/// Where a generation a stack records stands, judged by its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Health {
    /// Supervised and serving with a known server, and ready when its start
    /// gave ready text.
    Healthy,
    /// Not serving.
    Unhealthy(Down),
    /// Supervised and serving, but its ready mark is not found. A
    /// generation a stack committed was ready, so for one the mark was lost
    /// under a live server, which a start must not stop. Rendered by
    /// [`UNREADY`].
    Unready,
    /// Corrupt, or not inspectable: nothing may be launched over it. The
    /// text follows a colon or sits in parentheses, never after "is".
    Unknown(String),
}

impl Health {
    /// Why it is not healthy, as one rendering every message shares;
    /// `None` when healthy.
    pub(crate) fn reason(&self) -> Option<String> {
        match self {
            Self::Healthy => None,
            Self::Unhealthy(down) => Some(down.to_string()),
            Self::Unready => Some(UNREADY.to_owned()),
            Self::Unknown(why) => Some(why.clone()),
        }
    }
}

/// What [`Health::Unready`] renders as: a state, as [`Down`]'s are.
pub(crate) const UNREADY: &str = "serving without its ready mark";

/// Why a generation is not serving. Each renders as a state that reads
/// after "is" and inside parentheses ("member web is starting"), never as
/// a clause of its own; a new cause keeps that shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Down {
    Starting,
    Stopping,
    /// No registry entry names it, or nothing was published.
    NotRunning,
    /// Its supervisor exited or was killed.
    Unsupervised,
}

impl std::fmt::Display for Down {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Starting => "starting",
            Self::Stopping => "stopping",
            Self::NotRunning => "not running",
            Self::Unsupervised => "without its supervisor",
        })
    }
}

/// One registry entry, as a stack sees it.
#[derive(Debug)]
pub(crate) struct Observed {
    /// The intent's state root, serve name and stack tag, when it decodes.
    pub(crate) affiliation: Option<(PathBuf, String, Option<StackTag>)>,
    pub(crate) health: Health,
}

/// The generation `token` names, or `None` once no entry names it. Absence
/// is observed first and then made durable by syncing the registry, so an
/// unlink some other retirement made cannot come back after the caller has
/// forgotten the token.
pub(crate) fn observe(token: &RunToken) -> Result<Option<Observed>, DevError> {
    let dir = registry_dir()?;
    let Some(entry) = registry::read_entry(&dir, token).map_err(io("cannot read a serve entry"))?
    else {
        registry::sync_dir(&dir).map_err(io("cannot sync the serve registry"))?;
        return Ok(None);
    };
    let health = match &entry.status {
        Status::Corrupt(why) => Health::Unknown(format!("corrupt registry entry: {why}")),
        Status::Released => Health::Unhealthy(Down::Unsupervised),
        Status::Owned(None) => Health::Unhealthy(Down::Starting),
        Status::Owned(Some(state)) => match (state.phase, state.server, &entry.intent) {
            (Phase::Serving, Some(_), Some(intent)) if intent.awaits_ready => {
                match log::ready_mark(&intent.generation()) {
                    Ok(true) => Health::Healthy,
                    Ok(false) => Health::Unready,
                    Err(e) => Health::Unknown(format!("cannot read its ready mark: {e}")),
                }
            }
            (Phase::Serving, Some(_), Some(_)) => Health::Healthy,
            (_, _, None) => Health::Unknown("its intent cannot be read".into()),
            (Phase::Ended, _, _) => Health::Unhealthy(Down::Stopping),
            _ => Health::Unhealthy(Down::Starting),
        },
    };
    Ok(Some(Observed {
        affiliation: entry
            .intent
            .map(|intent| (intent.scope.root, intent.name, intent.stack)),
        health,
    }))
}

/// Every registry entry whose intent tags it a member of stack `stack` at
/// state root `root`, by token. Roots compare by their components, as the
/// stack slot does.
pub(crate) fn affiliated(root: &Path, stack: &str) -> Result<Vec<RunToken>, DevError> {
    let dir = registry_dir()?;
    let entries = registry::entries(&dir).map_err(io("cannot read the serve registry"))?;
    // An entry some unlocked stop unlinked before the scan must not return
    // after the caller has acted on its absence.
    registry::sync_dir(&dir).map_err(io("cannot sync the serve registry"))?;
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let intent = entry.intent?;
            let tag = intent.stack.as_ref()?;
            (tag.stack == stack && intent.scope.root.components().eq(root.components()))
                .then_some(entry.token)
        })
        .collect())
}

/// Every stack slot some registry entry's intent is tagged with, as state
/// root and stack name, whether or not the generation is still outstanding:
/// what a stack selector may name even when no stack record survives. The
/// same view [`affiliated`] settles from.
pub(crate) fn tagged_slots() -> Result<Vec<(PathBuf, String)>, DevError> {
    let dir = registry_dir()?;
    let entries = registry::entries(&dir).map_err(io("cannot read the serve registry"))?;
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let intent = entry.intent?;
            let tag = intent.stack?;
            Some((intent.scope.root, tag.stack))
        })
        .collect())
}

/// The serve token this process carries and the stack its generation is a
/// member of: a server of a stack must not run a lifecycle command on it.
pub(crate) fn carried_stack() -> Result<Option<(PathBuf, StackTag)>, DevError> {
    let Some(carried) = crate::startup::var_os(SERVE_ENV) else {
        return Ok(None);
    };
    let Some(token) = carried.to_str().and_then(RunToken::parse) else {
        return Ok(None);
    };
    let dir = registry_dir()?;
    Ok(registry::read_entry(&dir, &token)
        .map_err(io("cannot read a serve entry"))?
        .and_then(|entry| entry.intent)
        .and_then(|intent| intent.stack.map(|tag| (intent.scope.root, tag))))
}

impl Intent {
    fn mark_launch(&mut self, now: Option<u64>) {
        self.launched = now;
    }
}

/// An outstanding generation that may hold a serve identity, as
/// [`holders`] finds it.
#[derive(Debug)]
pub(crate) enum Holder {
    /// Its intent cannot be read, so the identity it holds is unknown.
    Unreadable { describe: String },
    /// It holds the identity, as a member of stack `stack` or as a plain
    /// serve.
    Holds {
        token: RunToken,
        stack: Option<String>,
        describe: String,
    },
}

fn same_identity(intent: &Intent, root: &Path, name: &str) -> bool {
    intent.name == name && intent.scope.root.components().eq(root.components())
}

// Admission omits released, empty generations. Retire their records under
// the hold so the successful launch can sweep their logs.
fn retire_ended(
    console: &ConsoleSession,
    dir: &Path,
    root: &Path,
    name: &str,
) -> Result<Vec<Outstanding>, DevError> {
    let entries = registry::entries(dir).map_err(io("cannot read the serve registry"))?;
    let selected = entries.into_iter().filter(|entry| {
        entry
            .intent
            .as_ref()
            .is_some_and(|intent| same_identity(intent, root, name))
    });
    reconcile(console, dir, selected)
}

/// Every outstanding generation of identity (`root`, `name`), roots
/// compared by their components, and every outstanding generation whose
/// intent cannot be read. The registry is synced after the read, so an
/// absence some unlocked stop made is durable before a start acts on it.
pub(crate) fn holders(root: &Path, name: &str) -> Result<Vec<Holder>, DevError> {
    let dir = registry_dir()?;
    let found = collect_matching(&dir, |entry| {
        entry
            .intent
            .as_ref()
            .is_none_or(|intent| same_identity(intent, root, name))
    })?;
    registry::sync_dir(&dir).map_err(io("cannot sync the serve registry"))?;
    Ok(found
        .into_iter()
        .map(|one| {
            let describe = one.describe();
            match one.intent {
                None => Holder::Unreadable { describe },
                Some(intent) => Holder::Holds {
                    token: one.token,
                    stack: intent.stack.map(|tag| tag.stack),
                    describe,
                },
            }
        })
        .collect())
}

/// Remove the generation directories under `serve_dir` whose generation is
/// retired (no registry entry names its token), optionally only those of one
/// name; returns what it removed. A generation still outstanding is never
/// touched, whatever its standing.
fn sweep_retired_generations(console: &ConsoleSession, serve_dir: &Path, name: &str, keep: &Path) {
    for dir in retired_generations(serve_dir, Some(name), |message| console.detail(message)) {
        if dir == keep {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            console.warn(&format!(
                "could not remove the ended serve generation {}: {e}",
                crate::output::path(&dir)
            ));
        }
    }
}

/// For `brokkr clean`: reconcile the registry, so a generation whose server
/// ended is retired if nothing of it is left, then name every retired
/// generation's directory under `serve_dir` - what a server that ended left,
/// its log included. A dry run only looks: it kills and retires nothing, so
/// it names only generations retired already.
pub(crate) fn ended_generations(
    console: &ConsoleSession,
    serve_dir: &Path,
    dry_run: bool,
) -> Vec<PathBuf> {
    if let Some(dir) = registry::dir()
        && !dry_run
        && let Err(e) = outstanding(console, &dir)
    {
        console.warn(&format!(
            "could not reconcile the serve registry ({e}); only generations already retired \
             are removed"
        ));
    }
    retired_generations(serve_dir, None, |message| {
        if dry_run {
            console.dry_run_msg(message);
        } else {
            console.warn(message);
        }
    })
}

/// The generation directories under `serve_dir` whose generation is retired,
/// optionally only those of one name. A partial scan is reported once
/// through `report` and still returns only generations proved retired.
fn retired_generations(
    serve_dir: &Path,
    name: Option<&str>,
    report: impl Fn(&str),
) -> Vec<PathBuf> {
    // A retired record no longer establishes ownership of a root. Discover
    // old generation directories through the current project layout only.
    // A global policy would need a durable, rename-safe ownership index.
    let Some(registry) = registry::dir() else {
        return Vec::new();
    };
    // Only through a real `serve` under a real state root: listing through a
    // link would name another tree's directories as retired generations.
    let state_root = serve_dir.parent().unwrap_or(serve_dir);
    match crate::clean::layout::ProjectState::existing_store_dir_under(state_root, serve_dir) {
        Ok(true) => {}
        Ok(false) => return Vec::new(),
        Err(e) => {
            report(&format!("serve generation scan skipped: {e}"));
            return Vec::new();
        }
    }
    let mut scan = crate::maintenance::ScanErrors::default();
    let Some(listing) = scan.read_dir(serve_dir, serve_dir) else {
        scan.report("serve generation scan", report);
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in listing {
        let item = match item {
            Ok(item) => item,
            Err(e) => {
                scan.entry(serve_dir, e);
                continue;
            }
        };
        let file = item.file_name();
        let Some((stem, token)) = file.to_str().and_then(|n| n.rsplit_once('.')) else {
            continue;
        };
        let Some(token) = RunToken::parse(token) else {
            continue;
        };
        if name.is_some_and(|n| n != stem) {
            continue;
        }
        // An entry that cannot be read is not proved retired.
        match registry::read_entry(&registry, &token) {
            Ok(None) => out.push(item.path()),
            Ok(Some(_)) => {}
            Err(e) => scan.entry(&registry::lock_path(&registry, &token), e),
        }
    }
    scan.report("serve generation scan", report);
    out
}
