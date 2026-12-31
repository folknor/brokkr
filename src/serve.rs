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
use std::io::PipeReader;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::error::DevError;
use crate::launch::peers::{BuiltProgram, bind_peers};
use crate::launch::probed;
use crate::lockfile::schema::Scope;
use crate::output;
use crate::process::HostScope;
use brokkr_child_env::SERVE_ENV;
use brokkr_lock::RunToken;

pub(crate) mod carriers;
mod log;
pub(crate) use log::SERVE_LOG_POLICIES;
mod registry;
pub(crate) use registry::{
    REGISTRY_POLICIES, Scope as RecordedScope, StackTag, foreign_pid_namespace, scope_of_recorded,
};
mod supervisor;

pub(crate) use supervisor::{SUPERVISOR_ARG, run_invocation as run_supervisor};

use carriers::{Carrier, Scan};
#[cfg(test)]
use log::contains;
use registry::{Entry, Intent, Phase, State, Status};

/// The generation directory's slot for the served program.
const PROGRAM_SLOT: &str = "program";
/// The generation directory's slot for the `--with` executable.
const WITH_SLOT: &str = "with";
/// The generation directory's slot for copies of shared libraries: one
/// directory for the program and one per peer, each as `pin_libraries` lays
/// it out.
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

/// Refuse a measurement while any generation is outstanding. Called at every
/// place a measurement begins - a recorded measured session, a ratatoskr sync
/// bench, a script bench before preflight, a criterion sampling run - always
/// under the global hold, which no serve can start inside, so the answer
/// holds for the measurement's whole hold. A process that itself carries a
/// serve token belongs to a served program and never measures.
pub(crate) fn refuse_measurement(console: &ConsoleSession, what: &str) -> Result<(), DevError> {
    if crate::startup::var_os(SERVE_ENV).is_some() {
        return Err(DevError::Refused(format!(
            "{what} refuses inside a served program (this process carries {SERVE_ENV})"
        )));
    }
    crate::lockfile::require_hold(console, || {
        DevError::Internal(format!(
            "{what} checked for live serves without holding the brokkr lock"
        ))
    })?;
    let dir = registry_dir()?;
    let live = outstanding(console, &dir)?;
    if live.is_empty() {
        return Ok(());
    }
    let mut message = format!(
        "{what} refuses while {} {} outstanding - a serving process perturbs measurements:",
        output::count(live.len(), "serve"),
        if live.len() == 1 { "is" } else { "are" }
    );
    for one in &live {
        message.push_str("\n  ");
        message.push_str(&one.describe());
    }
    message.push_str("\nstop a serve with `brokkr serve --stop id:TOKEN` using the ID shown above");
    Err(DevError::Refused(message))
}

/// The outstanding generation, if any, that recorded `slot` as a worktree it
/// was built in, as a refusal line naming it and its stop. Worktree removal
/// asks this before deleting a slot, under the global hold, which is also
/// where generations are published, so no pin appears behind the answer;
/// retirement outside the hold only shrinks the set.
///
/// Inspection only: a removal path never SIGKILLs. A
/// free entry here whose census finds nothing pins nothing, an entry whose
/// standing is unknown keeps its pins. A registry that cannot be read is an
/// error, never "unpinned". A corrupt intent cannot identify its slots, so
/// it blocks worktree removal until the record can be checked.
pub(crate) fn pinning(_console: &ConsoleSession, slot: &Path) -> Result<Option<String>, DevError> {
    let Some(dir) = registry::dir() else {
        return Ok(None);
    };
    pinning_in(&dir, slot)
}

fn pinning_in(dir: &Path, slot: &Path) -> Result<Option<String>, DevError> {
    let canonical = std::fs::canonicalize(slot).ok();
    let names = |recorded: &PathBuf| {
        recorded == slot
            || canonical
                .as_ref()
                .is_some_and(|c| std::fs::canonicalize(recorded).is_ok_and(|r| &r == c))
    };
    let found = collect_matching(dir, |entry| {
        entry
            .intent
            .as_ref()
            .is_none_or(|intent| intent.worktrees.iter().any(names))
    })?;
    Ok(found.first().map(|one| {
        if one.intent.is_none() {
            format!(
                "{} may use this worktree; repair its registry entry first",
                one.describe()
            )
        } else {
            format!(
                "{} was built in this worktree and remains outstanding",
                one.describe()
            )
        }
    }))
}

/// Warn, once per process, when a fresh hold finds serves registered: the
/// command proceeds beside them, but a measurement would refuse. Reads the
/// registry only; reconciling is for the commands that act on it.
pub(crate) fn warn_if_live(console: &ConsoleSession) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if cfg!(test)
        || matches!(
            crate::cli::invocation(),
            Ok(crate::cli::CommandId::Serve | crate::cli::CommandId::Stack)
        )
    {
        return;
    }
    let live = registry_dir().and_then(|dir| inspect(&dir));
    if live.as_ref().is_ok_and(Vec::is_empty)
        || WARNED.swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    match live {
        Ok(live) => {
            let names = live
                .iter()
                .map(Outstanding::describe)
                .collect::<Vec<_>>()
                .join(", ");
            console.warn(&format!(
                "{} outstanding ({names}); measurements check these before starting",
                output::count(live.len(), "serve")
            ));
        }
        Err(e) => console.warn(&format!("cannot check for outstanding serves: {e}")),
    }
}

/// The outstanding generations in one line, for a bare `brokkr lock`.
pub(crate) fn lock_summary() -> Option<String> {
    let dir = registry::dir()?;
    match inspect(&dir) {
        Ok(live) if live.is_empty() => None,
        Ok(live) => {
            let names: Vec<_> = live.iter().map(Outstanding::name).collect();
            Some(format!(
                "{}: {}",
                output::count(live.len(), "serve"),
                names.join(", ")
            ))
        }
        Err(e) => Some(format!("serves: {e}")),
    }
}

/// The outstanding generations as `brokkr lock --full` reports them, one line
/// each.
pub(crate) fn lock_report(_console: &ConsoleSession) -> Vec<String> {
    let Some(dir) = registry::dir() else {
        return Vec::new();
    };
    match inspect(&dir) {
        Ok(live) => live
            .iter()
            .map(|serve| serve.describe_with_id(&serve.listed_id(&live)))
            .collect(),
        Err(e) => vec![format!("serves: {e}")],
    }
}

/// The outstanding generations `brokkr kill` reports as left running: those
/// whose intent `in_scope` accepts (configured, project, state root), one
/// line each naming the exact token for the stop command. Looks only, like
/// [`lock_report`]. A kill never
/// stops an established serve: it cancels commands, and a serve whose start
/// returned is no command in flight.
pub(crate) fn kill_report(
    _console: &ConsoleSession,
    in_scope: &dyn Fn(&Scope) -> bool,
) -> Vec<String> {
    let Some(dir) = registry::dir() else {
        return Vec::new();
    };
    match inspect(&dir) {
        Ok(live) => live
            .iter()
            .filter(|o| o.intent.as_ref().is_some_and(|i| in_scope(&i.scope)))
            .map(|o| {
                format!(
                    "{} left running; `brokkr serve --stop id:{}` stops it",
                    o.describe(),
                    o.token.as_str()
                )
            })
            .collect(),
        Err(e) => vec![format!("serves: {e}")],
    }
}

/// Bare `brokkr serve`: every outstanding generation, all projects, a
/// stack's members grouped under their stack (`crate::stack::cli`).
pub(crate) fn cmd_list(console: &ConsoleSession) -> Result<(), DevError> {
    crate::stack::cli::list(console, crate::stack::cli::Listing::Serves)
}

/// One outstanding generation as a listing renders it.
pub(crate) struct Listed {
    pub(crate) token: RunToken,
    /// The intent's state root, serve name and stack tag, when it decodes.
    pub(crate) affiliation: Option<(PathBuf, String, Option<StackTag>)>,
    /// The summary line, with an id that is a usable stop selector among
    /// every outstanding generation.
    pub(crate) head: String,
    /// What it runs, its age, root and log, when its intent decodes.
    pub(crate) details: Vec<String>,
}

/// Every outstanding generation, observed without signalling or retiring
/// anything.
pub(crate) fn listing() -> Result<Vec<Listed>, DevError> {
    let dir = registry_dir()?;
    let live = inspect(&dir)?;
    let now = unix_now();
    Ok(live
        .iter()
        .map(|one| {
            let mut details = Vec::new();
            if let Some(i) = &one.intent {
                let age = match now.zip(i.launched) {
                    Some((now, launched)) => format!(
                        "up {}",
                        output::format_duration(Duration::from_secs(now.saturating_sub(launched)))
                    ),
                    None => "age unavailable".to_owned(),
                };
                let what = match &i.exec {
                    Some(exe) => format!("command {}", crate::output::path(exe)),
                    None => format!("target {}", i.target),
                };
                details.push(format!(
                    "{what}, {age}, root {}",
                    crate::output::path(&i.scope.root)
                ));
                details.push(format!("log {}", crate::output::path(&i.log())));
            }
            Listed {
                token: one.token.clone(),
                affiliation: one
                    .intent
                    .as_ref()
                    .map(|i| (i.scope.root.clone(), i.name.clone(), i.stack.clone())),
                head: one.describe_with_id(&one.listed_id(&live)),
                details,
            }
        })
        .collect())
}

/// Whole seconds since the Unix epoch; `None` when the clock reads before it.
fn unix_now() -> Option<u64> {
    crate::wall_clock::since_unix_epoch(std::time::SystemTime::now())
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

/// `brokkr serve --stop [WHICH]`. Bare: the current project's one
/// outstanding generation. WHICH: a name in the current project, or a listed
/// id (any prefix of a token) in any project; a WHICH matching more than one
/// generation refuses. Takes no lock: the generation is resolved once, to a
/// token, and only that token is acted on. With `forget`, see [`forget`].
pub(crate) fn cmd_stop(
    console: &ConsoleSession,
    which: Option<&str>,
    root: Option<&Path>,
    forget: bool,
) -> Result<(), DevError> {
    let started = Instant::now();
    let dir = registry_dir()?;
    if forget {
        return self::forget(console, &dir, which);
    }
    if let Some(which) = which {
        // An exact token takes precedence over a name. The explicit form
        // never consults unrelated entries, even for an expired token.
        let explicit = which.strip_prefix("id:");
        if let Some(token) = RunToken::parse(explicit.unwrap_or(which))
            && let Some(one) = lookup_stop_id(&dir, &token)?
        {
            if explicit.is_none() {
                refuse_stack_member(&one)?;
            }
            return stop_selected(console, &dir, &one, started);
        }
        if explicit.is_some() {
            return Err(DevError::Refused(format!(
                "no live serve matches '{which}'"
            )));
        }
    }
    // A bare token can also be a name. Read the registry for names and
    // prefixes, but only run carrier scans on candidates.
    let chosen = collect_matching(&dir, |entry| {
        let in_project = entry.intent.as_ref().is_some_and(|i| {
            root == Some(i.scope.root.as_path()) && which.is_none_or(|w| i.name == w)
        });
        in_project || which.is_some_and(|w| w.len() >= 4 && entry.token.as_str().starts_with(w))
    })?;
    if let Some(one) = chosen.iter().find(|one| which == Some(one.token.as_str())) {
        refuse_stack_member(one)?;
        return stop_selected(console, &dir, one, started);
    }
    match chosen.as_slice() {
        [one] => {
            refuse_stack_member(one)?;
            stop_selected(console, &dir, one, started)
        }
        [] => {
            let what = which.map_or_else(
                || "no live serve in this project".to_owned(),
                |w| format!("no live serve matches '{w}'"),
            );
            // A name or prefix miss still lists live alternatives. An exact
            // id miss returned above and never needs that census.
            let live = inspect(&dir)?;
            Err(DevError::Refused(with_listing(what, &live)))
        }
        many => {
            let what = format!(
                "{} match; name one by its id",
                output::count(many.len(), "serve")
            );
            Err(DevError::Refused(with_listing(what, many)))
        }
    }
}

/// A stack member is stopped through its stack, which stops what restarts
/// with it. A selector resolved here is never handed to the stack: the stack
/// would resolve the member again under its lock and could stop a
/// replacement this stop never selected. Only `id:TOKEN` stops the one
/// generation directly. The hints name the slot by key, which works
/// wherever the command runs.
fn refuse_stack_member(one: &Outstanding) -> Result<(), DevError> {
    let Some(intent) = &one.intent else {
        return Ok(());
    };
    let Some(tag) = &intent.stack else {
        return Ok(());
    };
    let key = crate::stack::state::Slot {
        root: intent.scope.root.clone(),
        stack: tag.stack.clone(),
        project: None,
    }
    .key();
    Err(DevError::Refused(format!(
        "{} is a member of stack {}: `brokkr stack stop key:{key} {}` stops it and every member \
         restarting with it when the stack records it, `brokkr stack down key:{key}` takes the \
         stack down, and `brokkr serve --stop id:{}` stops this generation alone, which the \
         stack's next up starts again",
        one.name(),
        tag.stack,
        intent.name,
        one.token.as_str()
    )))
}

fn lookup_stop_id(dir: &Path, token: &RunToken) -> Result<Option<Outstanding>, DevError> {
    match registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))? {
        Some(entry) => match assess(entry, None) {
            Assessment::Outstanding(one) => Ok(Some(one)),
            Assessment::Quiescent(_) => Ok(None),
        },
        None => Ok(None),
    }
}

fn stop_selected(
    console: &ConsoleSession,
    dir: &Path,
    one: &Outstanding,
    started: Instant,
) -> Result<(), DevError> {
    stop_from(console, dir, &one.token, started)?;
    console.serve_msg(&format!("stopped {} [{}]", one.name(), one.short_id()));
    Ok(())
}

/// `brokkr serve --stop --forget id:TOKEN`: retire one exact generation on
/// the operator's word that its processes are gone, where nothing here can
/// check. Only the exact token is accepted, since the assertion is about a
/// record the operator looked at, and a name or prefix can come to select
/// another. The decision precedes any signal: an owned generation refuses
/// (its supervisor lives somewhere), and so does one not established to come
/// from another PID namespace, which a plain stop handles. Positive evidence
/// against the assertion vetoes it: this command carrying the token, or a
/// read-only scan here finding a process that does. An empty or unreadable
/// scan leaves the decision to the operator. Retirement releases the
/// generation's worktree pins and removes its files where it can reach them.
fn forget(console: &ConsoleSession, dir: &Path, which: Option<&str>) -> Result<(), DevError> {
    let Some(token) = which
        .and_then(|which| which.strip_prefix("id:"))
        .and_then(RunToken::parse)
    else {
        return Err(DevError::Usage(
            "--forget takes the serve's full id, as `--stop id:TOKEN --forget`".into(),
        ));
    };
    let entry = registry::read_entry(dir, &token)
        .map_err(io("cannot read a serve entry"))?
        .ok_or_else(|| DevError::Refused(format!("no serve entry id:{}", token.as_str())))?;
    let label = entry.intent.as_ref().map_or_else(
        || format!("serve id:{}", token.as_str()),
        |i| format!("{}/{}", i.project(), i.name),
    );
    let intent = match (entry.status, entry.intent) {
        (Status::Corrupt(why), _) => return Err(corrupt_stop(&token, &why)),
        (_, None) => return Err(corrupt_stop(&token, "intent is missing")),
        (Status::Owned(_), Some(_)) => {
            return Err(DevError::Refused(format!(
                "{label}: its supervisor still holds ownership, so it is running somewhere; \
                 --forget retires only a serve whose supervisor is gone"
            )));
        }
        (Status::Released, Some(intent)) => intent,
    };
    if !registry::foreign_pid_namespace(&intent.host) {
        return Err(DevError::Refused(format!(
            "{label}: --forget retires only a serve established to come from another PID \
             namespace of this boot, and this command cannot establish that for this one"
        )));
    }
    if std::env::var_os(SERVE_ENV).is_some_and(|own| own == token.as_str()) {
        return Err(DevError::Refused(format!(
            "{label}: this command carries the serve's own token, so its processes are not gone"
        )));
    }
    if let Some(left) = carriers::find_one(SERVE_ENV, token.as_str()) {
        return Err(DevError::Refused(format!(
            "{label}: a process visible here still carries its token ({}); it stays outstanding",
            carriers::describe_sample(std::slice::from_ref(&left))
        )));
    }
    let deadline = Deadline::new(Instant::now(), CLEANUP_WAIT);
    registry::retire(console, dir, &intent, Some(deadline))
        .map_err(io("cannot retire the serve"))?;
    registry::sync_dir(dir).map_err(|e| DevError::IoContext {
        action: format!(
            "{label}: its entry was removed, but making the removal durable failed while syncing"
        )
        .into(),
        path: Some(dir.to_owned()),
        source: std::sync::Arc::new(e),
    })?;
    console.serve_msg(&format!("forgot {label} [{}]", registry::short_id(&token)));
    Ok(())
}

fn with_listing(mut what: String, live: &[Outstanding]) -> String {
    if live.is_empty() {
        what.push_str("; no serves are live");
        return what;
    }
    what.push_str("; live serves:");
    for one in live {
        what.push_str("\n  ");
        what.push_str(&one.describe());
    }
    what
}

/// Stop one generation and retire it. Success means its supervisor is gone
/// and a carrier scan in its namespace found nothing left - the best-effort
/// limit the module doc states. Anything less is an error that leaves the
/// generation outstanding.
fn stop(console: &ConsoleSession, dir: &Path, token: &RunToken) -> Result<(), DevError> {
    stop_from(console, dir, token, Instant::now())
}

fn stop_from(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    started: Instant,
) -> Result<(), DevError> {
    let Some(entry) = registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))?
    else {
        return Ok(());
    };
    let status = entry.status;
    if let Status::Corrupt(why) = &status {
        return Err(corrupt_stop(token, why));
    }
    let intent = entry
        .intent
        .ok_or_else(|| corrupt_stop(token, "intent is missing"))?;
    let supervisor_budget = STATE_WAIT + intent.grace + STOP_MARGIN + KILL_WAIT;
    let deadline = Deadline::new(started, supervisor_budget + CLEANUP_WAIT);
    if matches!(status, Status::Owned(_)) {
        if registry::scope_of(&intent) != registry::Scope::Here {
            return Err(DevError::Refused(format!(
                "{}/{}: {UNKNOWN_SCOPE}; stop it from where it was started",
                intent.project(),
                intent.name
            )));
        }
        stop_supervisor(
            console,
            dir,
            token,
            &intent,
            Deadline::new(started, supervisor_budget),
        )?;
    }
    let label = format!("{}/{}", intent.project(), intent.name);
    let mut failures = crate::process::ReapFailures::default();
    let found = assess_released(intent, |token| {
        let (scanned, reported) =
            carriers::sweep_until(token, carriers::Exempt::Family, Some(deadline));
        failures = reported;
        scanned
    });
    let delivery = if failures.count() == 0 {
        String::new()
    } else {
        format!(
            "; {} ({failures})",
            output::count(failures.count(), "delivery failure")
        )
    };
    match found {
        Assessment::Quiescent(intent) => retire_stopped(console, dir, &intent, deadline),
        Assessment::Outstanding(one) => {
            let reason = match one.standing {
                Standing::Abandoned(left) => {
                    let own = left.iter().any(|c| c.exempt);
                    format!(
                        "its supervisor is gone but {} still carry its token ({}){}; it stays outstanding",
                        output::count(left.len(), "process"),
                        carriers::describe_sample(&left),
                        if own {
                            ", including this command's family"
                        } else {
                            ""
                        }
                    )
                }
                Standing::Unknown(why)
                    if one
                        .intent
                        .as_ref()
                        .is_some_and(|i| registry::foreign_pid_namespace(&i.host)) =>
                {
                    format!(
                        "{why}; it stays outstanding. If its processes are gone (the sandbox \
                         it started in has exited), `brokkr serve --stop id:{} --forget` \
                         retires it",
                        token.as_str()
                    )
                }
                Standing::Unknown(why) => format!("{why}; it stays outstanding"),
                _ => {
                    return Err(DevError::Internal(
                        "unexpected serve state after releasing ownership".into(),
                    ));
                }
            };
            Err(DevError::Refused(format!("{label}: {reason}{delivery}")))
        }
    }
}

fn corrupt_stop(token: &RunToken, why: &str) -> DevError {
    DevError::Refused(format!(
        "serve id:{} has a corrupt registry entry: {why}; inspect the record before retrying",
        token.as_str()
    ))
}

fn retire_stopped(
    console: &ConsoleSession,
    dir: &Path,
    intent: &Intent,
    deadline: Deadline,
) -> Result<(), DevError> {
    registry::retire(console, dir, intent, Some(deadline))
        .map_err(io("cannot retire the stopped serve"))
}

/// Ask the supervisor to stop, then make sure it has: SIGTERM through a
/// verified pidfd, its grace plus the margin for its own cleanup, then
/// SIGKILL (parent-death takes the server with it). Returns once ownership is
/// released; an error if ownership persists.
fn stop_supervisor(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    intent: &Intent,
    deadline: Deadline,
) -> Result<(), DevError> {
    let identity_deadline = Deadline::new(deadline.started, STATE_WAIT);
    let state = loop {
        let Some(now) =
            registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))?
        else {
            return Ok(());
        };
        match now.status {
            Status::Released => return Ok(()),
            Status::Owned(Some(state)) => break state,
            Status::Owned(None) => {}
            Status::Corrupt(why) => return Err(corrupt_stop(token, &why)),
        }
        if !identity_deadline.sleep(POLL) {
            return Err(DevError::Refused(format!(
                "{}/{} is still starting and has published no supervisor to signal; try again",
                intent.project(),
                intent.name
            )));
        }
    };
    let boot = intent.host.boot.as_ref();
    let held_error = |reason: &str| {
        DevError::Refused(format!(
            "the supervisor of {}/{} (PID {}) still holds its ownership lock; it stays outstanding{reason}",
            intent.project(),
            intent.name,
            state.supervisor.pid().get()
        ))
    };
    let confirm_release = |until, reason: &str| {
        wait_free(dir, token, until).map_err(|error| {
            if reason.is_empty() {
                error
            } else {
                DevError::Refused(format!("{error}{reason}"))
            }
        })
    };
    let supervisor = match crate::process::VerifiedProcess::open(state.supervisor, boot) {
        Ok(process) => process,
        Err(error) => {
            // A concurrent stop can release ownership while identity is being
            // read. Ownership release confirms cleanup can proceed.
            let budget = deadline.started.elapsed().saturating_add(KILL_WAIT);
            let release = Deadline::new(deadline.started, budget.min(deadline.budget));
            let reason = format!("; {error}");
            if confirm_release(release, &reason)? {
                return Ok(());
            }
            return Err(held_error(&reason));
        }
    };
    let term_error = supervisor
        .send_signal(libc::SIGTERM)
        .err()
        .map(|error| format!("; SIGTERM failed ({error})"));
    let grace = intent.grace + STOP_MARGIN;
    let term_budget = deadline.started.elapsed().saturating_add(grace);
    let term_deadline = Deadline::new(
        deadline.started,
        term_budget.min(deadline.budget - KILL_WAIT),
    );
    if confirm_release(term_deadline, term_error.as_deref().unwrap_or_default())? {
        return Ok(());
    }
    console.serve_msg(&format!(
        "the supervisor of {}/{} did not release its ownership lock within {}{}; sending SIGKILL",
        intent.project(),
        intent.name,
        output::format_duration(grace),
        term_error.as_deref().unwrap_or_default()
    ));
    let kill = supervisor.send_signal(libc::SIGKILL);
    let kill_budget = deadline.started.elapsed().saturating_add(KILL_WAIT);
    let kill_deadline = Deadline::new(deadline.started, kill_budget.min(deadline.budget));
    let mut reason = term_error.unwrap_or_default();
    match kill {
        Ok(true) => {}
        Ok(false) => reason.push_str("; SIGKILL found the supervisor already exited"),
        Err(error) => reason.push_str(&format!("; SIGKILL failed ({error})")),
    }
    if confirm_release(kill_deadline, &reason)? {
        return Ok(());
    }
    Err(held_error(&reason))
}

/// Wait for the entry's ownership lock to release within the current stop deadline.
fn wait_free(dir: &Path, token: &RunToken, deadline: Deadline) -> Result<bool, DevError> {
    loop {
        match registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))? {
            None => return Ok(true),
            Some(entry) => match entry.status {
                Status::Released => return Ok(true),
                Status::Owned(_) => {}
                Status::Corrupt(why) => return Err(corrupt_stop(token, &why)),
            },
        }
        if !deadline.sleep(POLL) {
            return Ok(false);
        }
    }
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

/// Stop generation `token` and confirm, durably, that no entry names it.
pub(crate) fn stop_generation(console: &ConsoleSession, token: &RunToken) -> Result<(), DevError> {
    let dir = registry_dir()?;
    stop(console, &dir, token)?;
    match observe(token)? {
        None => Ok(()),
        Some(_) => Err(DevError::Refused(format!(
            "serve id:{} is still registered after its stop",
            token.as_str()
        ))),
    }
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

fn local_scope() -> Result<HostScope, DevError> {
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

impl Intent {
    fn mark_launch(&mut self, now: Option<u64>) {
        self.launched = now;
    }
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
    let libraries = generation.join(LIBRARY_SLOT);
    let program_env = match &mut req.program {
        Launch::Built(built) => {
            place(&built.program.path, &generation.join(PROGRAM_SLOT))?;
            pin_libraries(&mut built.program.env, &libraries.join(PROGRAM_SLOT))?;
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
        pin_libraries(&mut peer.env, &libraries.join((index + 1).to_string()))?;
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

/// Copy the libraries the loader would find in the target directory into
/// `dest`, and have `env` name the copies. A later build may overwrite or
/// delete the originals before the program first loads them.
fn pin_libraries(env: &mut probed::FrozenEnv, dest: &Path) -> Result<(), DevError> {
    const SEARCH: &str = "LD_LIBRARY_PATH";
    let Some(search) = env.get(SEARCH) else {
        return Ok(());
    };
    // The server's working directory may be another.
    let dest = std::path::absolute(dest)?;
    let pinned = brokkr_build_store::pin_libraries(search, &dest)
        .map_err(|error| DevError::Refused(format!("cannot pin its libraries: {error}")))?;
    if let Some(pinned) = pinned {
        env.set(SEARCH, pinned);
    }
    Ok(())
}

fn prepare_supervisor(
    dir: &Path,
    token: &RunToken,
    generation: &Path,
    ready: Option<&str>,
) -> Result<(Command, Option<PipeReader>), DevError> {
    let exe = std::env::current_exe().map_err(io("cannot locate the brokkr executable"))?;
    let status = std::fs::OpenOptions::new()
        .append(true)
        .create_new(true)
        .open(generation.join(log::STATUS))
        .map_err(io("cannot create the serve supervisor log"))?;
    let mut cmd = crate::process::spawn::ChildPolicy::plain_command(&exe);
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Every reason a stack splices after "is" is a state, not a clause:
    /// "member runner is its supervisor is gone" was brokkr 272.
    #[test]
    fn health_reasons_read_after_is() {
        for down in [
            Down::Starting,
            Down::Stopping,
            Down::NotRunning,
            Down::Unsupervised,
        ] {
            let why = Health::Unhealthy(down).reason().unwrap();
            assert!(!why.contains(" is "), "{why}");
        }
        assert_eq!(Health::Unready.reason().as_deref(), Some(UNREADY));
        assert_eq!(
            Health::Unhealthy(Down::Unsupervised).reason().as_deref(),
            Some("without its supervisor")
        );
        assert!(Health::Healthy.reason().is_none());
    }

    #[test]
    fn listed_ids_keep_stop_selectors_distinct() {
        let generation = |token| Outstanding {
            token: RunToken::parse(token).unwrap(),
            intent: None,
            standing: Standing::Starting,
        };
        let live = [
            generation("12345678000000000000000000000000"),
            generation("12345678000000000000000000000001"),
            generation("87654321000000000000000000000000"),
        ];
        assert_eq!(
            live[0].listed_id(&live),
            "id:12345678000000000000000000000000"
        );
        assert_eq!(
            live[1].listed_id(&live),
            "id:12345678000000000000000000000001"
        );
        assert_eq!(live[2].listed_id(&live), "87654321");
    }

    #[test]
    fn names_are_target_shaped_words() {
        assert!(valid_name("nidhogg-serve"));
        assert!(valid_name("a_b1"));
        assert!(!valid_name(""));
        assert!(!valid_name("../x"));
        assert!(!valid_name("a.b"));
        assert!(!valid_name(&"x".repeat(65)));
    }

    #[test]
    fn ready_text_is_a_byte_substring() {
        assert!(contains(b"x\nListening on 0.0.0.0:3033\n", b"Listening on"));
        assert!(!contains(b"Listen", b"Listening"));
        assert!(!contains(b"Listening", b""));
    }

    /// A measurement under a hold refuses while a generation's flock is held
    /// and proceeds once it is retired; without a hold it is an internal
    /// error, never a silent pass.
    #[test]
    fn a_measurement_refuses_exactly_while_a_generation_is_outstanding() {
        let console = &crate::output::ConsoleSession::new();
        // Serialised with the script-bench tests, which measure under a hold
        // against the same scratch registry.
        let _serial = crate::test_scratch::process_global_lock();
        assert!(matches!(
            refuse_measurement(console, "a test"),
            Err(DevError::Internal(_))
        ));
        let roots = crate::project::detect_roots().unwrap();
        let _hold = crate::lockfile::test_hold(console, &roots.0, &roots.1);
        refuse_measurement(console, "a test").unwrap();
        let dir = registry::dir().unwrap();
        let intent = fixture(&dir);
        let held = registry::publish(console, &dir, &intent, None).unwrap();
        let refused = refuse_measurement(console, "a test")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("demo/srv"), "{refused}");
        drop(held);
        refuse_measurement(console, "a test").unwrap();
    }

    /// An intent recorded here, now, with this process's scope.
    fn fixture(dir: &Path) -> Intent {
        let host = local_scope().unwrap();
        Intent {
            token: RunToken::mint().unwrap(),
            scope: Scope::new(Some("demo"), dir),
            name: "srv".into(),
            target: "srv".into(),
            exec: None,
            args: Vec::new(),
            worktrees: Vec::new(),
            cwd: "/r".into(),
            grace: DEFAULT_GRACE,
            kill_mode: KillMode::Group,
            host: host.into(),
            launched: Some(1),
            awaits_ready: false,
            stack: None,
        }
    }

    #[test]
    fn publication_dates_the_generation_after_setup() {
        let mut intent = fixture(Path::new("/project"));
        intent.launched = None;
        intent.encode().unwrap();
        assert_eq!(intent.launched, None);
        intent.mark_launch(Some(1200));
        assert_eq!(intent.launched, Some(1200));
    }

    #[test]
    fn successive_replacements_sweep_only_the_selected_ended_generations() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("serve", "natural_exits");
        let dir = root.join("registry");
        let other = Intent {
            name: "other".into(),
            ..fixture(&root)
        };
        drop(registry::publish(console, &dir, &other, None).unwrap());
        for _ in 0..2 {
            let old = fixture(&root);
            std::fs::create_dir_all(old.generation()).unwrap();
            drop(registry::publish(console, &dir, &old, None).unwrap());
            let kept = retire_ended(console, &dir, &root, "srv").unwrap();
            assert!(
                registry::read_entry(&dir, &old.token).unwrap().is_none(),
                "ended generation still registered, outstanding at retirement: {kept:?}"
            );
            assert!(registry::read_entry(&dir, &other.token).unwrap().is_some());
        }
    }

    /// A held entry is starting; a free one from an earlier boot retires
    /// unscanned; a free one here with no carrier left retires; a free one
    /// whose scope has a gap stays outstanding, never judged gone.
    #[test]
    fn reconcile_retires_only_what_it_can_judge_gone() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("serve", "reconcile");
        let earlier = Intent {
            host: crate::lockfile::schema::ProcessScope {
                boot: crate::process::BootId::new("00000000-0000-0000-0000-000000000000"),
                ..local_scope().unwrap().into()
            },
            ..fixture(&dir)
        };
        let held = registry::publish(console, &dir, &earlier, None).unwrap();
        let live = outstanding(console, &dir).unwrap();
        assert_eq!(live.len(), 1);
        assert!(matches!(live[0].standing, Standing::Starting));
        drop(held);
        assert!(inspect(&dir).unwrap().is_empty());
        assert!(
            registry::read_entry(&dir, &earlier.token)
                .unwrap()
                .is_some()
        );
        assert!(
            outstanding(console, &dir).unwrap().is_empty(),
            "an earlier boot's entry retires"
        );
        assert!(
            registry::read_entry(&dir, &earlier.token)
                .unwrap()
                .is_none()
        );

        drop(registry::publish(console, &dir, &fixture(&dir), None).unwrap());
        assert!(
            outstanding(console, &dir).unwrap().is_empty(),
            "no carrier of a fresh token is visible, so it retires"
        );

        let gap = Intent {
            host: crate::lockfile::schema::ProcessScope {
                pid: None,
                ..local_scope().unwrap().into()
            },
            ..fixture(&dir)
        };
        drop(registry::publish(console, &dir, &gap, None).unwrap());
        let live = outstanding(console, &dir).unwrap();
        assert_eq!(live.len(), 1);
        assert!(matches!(live[0].standing, Standing::Unknown(_)));
        assert!(
            stop(console, &dir, &gap.token).is_err(),
            "nor does a stop retire it"
        );
    }

    #[test]
    fn committed_corruption_stays_outstanding_and_keeps_its_files() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("serve", "corrupt");
        let intent = fixture(&dir);
        std::fs::write(registry::lock_path(&dir, &intent.token), b"{\"token\":").unwrap();
        let generation = intent.generation();
        std::fs::create_dir_all(&generation).unwrap();
        let file = generation.join(LAUNCH_ENV_FILE);
        std::fs::write(&file, b"payload").unwrap();

        for found in [inspect(&dir).unwrap(), outstanding(console, &dir).unwrap()] {
            assert!(matches!(found[0].standing, Standing::Corrupt(_)));
            assert_eq!(found[0].listed_id(&found), found[0].selector());
        }
        assert!(stop(console, &dir, &intent.token).is_err());
        assert!(file.exists());
        assert!(registry::lock_path(&dir, &intent.token).exists());
    }

    /// A slot stays pinned while the generation that recorded it is
    /// outstanding, by any spelling of the same directory, and is released
    /// once the generation is judged gone, without retiring the entry.
    #[test]
    fn a_recorded_worktree_is_pinned_while_its_generation_is_outstanding() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("serve", "pinning");
        let slot = dir.join("slot");
        let other = dir.join("other");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let intent = Intent {
            worktrees: vec![slot.clone()],
            ..fixture(&dir)
        };
        let held = registry::publish(console, &dir, &intent, None).unwrap();
        let why = pinning_in(&dir, &slot).unwrap().unwrap();
        assert!(why.contains(intent.token.as_str()), "{why}");
        assert!(pinning_in(&dir, &other.join("../slot")).unwrap().is_some());
        assert!(pinning_in(&dir, &other).unwrap().is_none());
        drop(held);
        assert!(pinning_in(&dir, &slot).unwrap().is_none());
        assert!(
            registry::read_entry(&dir, &intent.token).unwrap().is_some(),
            "a pin check only looks"
        );
    }
}
