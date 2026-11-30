//! `brokkr serve`: long-lived dev servers that do not hold the global lock.
//!
//! A start runs under the dispatch hold: it builds the program (and a `--with`
//! target) as snapshots, replaces a live generation of the same identity
//! (state root plus name), publishes a new generation in the per-user
//! registry (`registry`), spawns a detached brokkr supervisor that owns the
//! server (`supervisor`), and returns, releasing the hold. From then on the
//! generation is a bench-lock: every measurement refuses while one is
//! outstanding ([`refuse_measurement`]), every other locked command only
//! warns ([`warn_if_live`]), and listing and stopping take no lock at all.
//! The snapshots are linked into the generation directory
//! `.brokkr/serve/NAME.TOKEN/` under the state root.
//!
//! A reader reconciles each generation it considers: a free entry
//! is SIGKILLed down by carrier scan and retired once none is left, an entry
//! from a positively earlier boot retires unscanned, and another namespace's
//! entry, or one whose scope can't be read, is unknown and blocks
//! (`registry::scope_of`). [`lock_report`] and [`kill_report`] are the
//! `brokkr lock` and `brokkr kill` lines.
//!
//! # What is guaranteed
//!
//! While a generation's supervisor executes its protocol, the generation's
//! flock is held and every measurement refuses; the supervisor gives the
//! flock up only after attempting to reap its server, SIGKILL its process
//! group, and sweep its carriers. The flock exclusion is strict: measurement
//! checks and generation publication both run under the global hold.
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

use crate::child_env::SERVE_ENV;
use crate::error::DevError;
use crate::launch::probed::{self, Program};
use crate::lockfile::RunToken;
use crate::output;

mod carriers;
mod log;
pub(crate) use log::SERVE_LOG_POLICIES;
mod registry;
pub(crate) use registry::REGISTRY_POLICIES;
mod supervisor;

pub(crate) use supervisor::{SUPERVISOR_ARG, run_invocation as run_supervisor};

use carriers::{Carrier, Scan};
#[cfg(test)]
use log::contains;
use registry::{Entry, Intent, Phase, State};

/// The generation directory's slot for the served program.
const PROGRAM_SLOT: &str = "program";
/// The generation directory's slot for the `--with` executable.
const WITH_SLOT: &str = "with";
/// A private file with the complete environment for this generation.
const LAUNCH_ENV_FILE: &str = "launch.env";

crate::policy::declare! {
    SERVE_POLICIES in "src/serve.rs" {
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
pub(crate) enum Standing {
    /// Its flock is held but its supervisor has published nothing yet.
    Starting,
    /// Its supervisor executes the protocol.
    Supervised(State),
    /// Its supervisor is gone and these carriers are still visible.
    Abandoned(Vec<Carrier>),
    /// Nothing can be established about it from here.
    Unknown(String),
}

/// An outstanding generation: one whose responsibility is not retired.
#[derive(Debug)]
pub(crate) struct Outstanding {
    token: RunToken,
    intent: Option<Intent>,
    standing: Standing,
}

impl Outstanding {
    fn name(&self) -> String {
        match &self.intent {
            Some(i) => format!("{}/{}", i.project, i.name),
            None => format!("(unreadable entry {})", registry::short_id(&self.token)),
        }
    }

    fn short_id(&self) -> &str {
        registry::short_id(&self.token)
    }

    /// Listing IDs double as stop selectors. A bare short ID can match
    /// another token or a name, so use the explicit token if either matches.
    fn listed_id(&self, live: &[Self]) -> String {
        let short = self.short_id();
        if live.iter().any(|other| {
            other.token != self.token
                && (other.token.as_str().starts_with(short)
                    || other.intent.as_ref().is_some_and(|intent| intent.name == short))
        }) {
            format!("id:{}", self.token.as_str())
        } else {
            short.to_owned()
        }
    }

    fn describe(&self) -> String {
        self.describe_with_id(self.short_id())
    }

    fn describe_with_id(&self, id: &str) -> String {
        let standing = match &self.standing {
            Standing::Starting => "starting".to_owned(),
            Standing::Supervised(state) => match (state.phase, state.server) {
                (Phase::Serving, Some(server)) => format!("serving, PID {}", server.pid().get()),
                (Phase::Ended, _) => "stopping".to_owned(),
                _ => "starting".to_owned(),
            },
            Standing::Abandoned(left) => format!(
                "supervisor gone, {} left ({})",
                output::count(left.len(), "process"),
                carriers::describe_sample(left)
            ),
            Standing::Unknown(why) => format!("unknown: {why}"),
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

/// Every generation whose responsibility is not retired, reconciling the
/// abandoned ones on the way: a generation whose supervisor is gone has its
/// visible carriers SIGKILLed and is retired once a scan in its namespace
/// finds none. A generation from an earlier boot is retired outright.
fn outstanding(console: &ConsoleSession, dir: &Path) -> Result<Vec<Outstanding>, DevError> {
    collect(console, dir, Reconcile::Act)
}

/// A registry read can sweep abandoned carriers and retire quiescent entries.
/// Lock reporting and generation selection only inspect them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reconcile {
    Act,
    Look,
}

fn collect(
    console: &ConsoleSession,
    dir: &Path,
    mode: Reconcile,
) -> Result<Vec<Outstanding>, DevError> {
    collect_matching(console, dir, mode, |_| true)
}

fn collect_matching(
    console: &ConsoleSession,
    dir: &Path,
    mode: Reconcile,
    matches: impl Fn(&Entry) -> bool,
) -> Result<Vec<Outstanding>, DevError> {
    let mut out = Vec::new();
    for entry in registry::entries(dir).map_err(io("cannot read the serve registry"))? {
        if matches(&entry)
            && let Some(found) = reconcile(console, dir, entry, mode)?
        {
            out.push(found);
        }
    }
    Ok(out)
}

fn reconcile(
    console: &ConsoleSession,
    dir: &Path,
    entry: Entry,
    mode: Reconcile,
) -> Result<Option<Outstanding>, DevError> {
    let Entry {
        token,
        held,
        intent,
        state,
    } = entry;
    if held {
        let standing = state.map_or(Standing::Starting, Standing::Supervised);
        return Ok(Some(Outstanding {
            token,
            intent,
            standing,
        }));
    }
    // A free entry whose record is incomplete never had a supervisor: the
    // record is written in full before the supervisor is spawned.
    let Some(record) = intent.as_ref() else {
        if mode == Reconcile::Act {
            retire(console, dir, &token, None)?;
        }
        return Ok(None);
    };
    match registry::scope_of(record) {
        registry::Scope::Here => {}
        registry::Scope::EarlierBoot => {
            if mode == Reconcile::Act {
                retire(console, dir, &token, Some(record))?;
            }
            return Ok(None);
        }
        registry::Scope::Unknown => {
            return Ok(Some(Outstanding {
                token,
                intent,
                standing: Standing::Unknown(
                    "started in another PID namespace, or its scope cannot be read here; its \
                     processes cannot be checked from here"
                        .into(),
                ),
            }));
        }
    }
    let scanned = match mode {
        Reconcile::Act => carriers::sweep(console, token.as_str(), carriers::Exempt::Family),
        Reconcile::Look => carriers::scan(token.as_str(), carriers::Exempt::Family),
    };
    let standing = match scanned {
        Scan::Known(left) if left.is_empty() && mode == Reconcile::Look => return Ok(None),
        Scan::Known(left) if left.is_empty() => {
            if retire(console, dir, &token, Some(record))? {
                return Ok(None);
            }
            Standing::Starting
        }
        Scan::Known(left) => Standing::Abandoned(left),
        Scan::Unknown(why) => Standing::Unknown(why),
    };
    Ok(Some(Outstanding {
        token,
        intent,
        standing,
    }))
}

fn retire(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    intent: Option<&Intent>,
) -> Result<bool, DevError> {
    registry::retire(console, dir, token, intent).map_err(io("cannot retire a serve entry"))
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
    message.push_str("\nstop it with `brokkr serve --stop NAME`; bare `brokkr serve` lists them");
    Err(DevError::Refused(message))
}

/// The outstanding generation, if any, that recorded `slot` as a worktree it
/// was built in, as a refusal line naming it and its stop. Worktree removal
/// asks this before deleting a slot, under the global hold, which is also
/// where generations are published, so no pin appears behind the answer;
/// retirement outside the hold only shrinks the set.
///
/// Inspection only ([`Reconcile::Look`]): a removal path never SIGKILLs. A
/// free entry here whose census finds nothing pins nothing, an entry whose
/// standing is unknown keeps its pins. A registry that cannot be read is an
/// error, never "unpinned". A held entry whose record does not parse names no
/// slots; it is reported, not taken to pin every slot.
pub(crate) fn pinning(console: &ConsoleSession, slot: &Path) -> Result<Option<String>, DevError> {
    let Some(dir) = registry::dir() else {
        return Ok(None);
    };
    pinning_in(console, &dir, slot)
}

fn pinning_in(
    console: &ConsoleSession,
    dir: &Path,
    slot: &Path,
) -> Result<Option<String>, DevError> {
    let canonical = std::fs::canonicalize(slot).ok();
    let names = |recorded: &PathBuf| {
        recorded == slot
            || canonical
                .as_ref()
                .is_some_and(|c| std::fs::canonicalize(recorded).is_ok_and(|r| &r == c))
    };
    let unreadable = std::cell::Cell::new(0usize);
    let found = collect_matching(console, dir, Reconcile::Look, |entry| match &entry.intent {
        Some(intent) => intent.worktrees.iter().any(names),
        None => {
            if entry.held {
                unreadable.set(unreadable.get() + 1);
            }
            false
        }
    })?;
    if unreadable.get() > 0 {
        console.warn(&format!(
            "{} with an unreadable record can't name the worktrees it uses; `brokkr serve` lists it",
            output::count(unreadable.get(), "serve")
        ));
    }
    Ok(found.first().map(|one| {
        format!(
            "{} was built in it and is outstanding; stop it with `brokkr serve --stop id:{}`",
            one.describe(),
            one.token.as_str()
        )
    }))
}

/// Warn, once per process, when a fresh hold finds serves registered: the
/// command proceeds beside them, but a measurement would refuse. Reads the
/// registry only; reconciling is for the commands that act on it.
pub(crate) fn warn_if_live(console: &ConsoleSession) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if cfg!(test) || matches!(crate::cli::invocation(), Ok(crate::cli::CommandId::Serve)) {
        return;
    }
    let Some(dir) = registry::dir() else { return };
    let Ok(entries) = registry::entries(&dir) else {
        return;
    };
    if entries.is_empty() || WARNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let names: Vec<String> = entries
        .iter()
        .map(|e| match &e.intent {
            Some(i) => format!("{}/{}", i.project, i.name),
            None => registry::short_id(&e.token).to_owned(),
        })
        .collect();
    console.warn(&format!(
        "{} registered ({}): this command runs beside them, a measurement would refuse; \
         `brokkr serve` lists them",
        output::count(entries.len(), "serve"),
        names.join(", ")
    ));
}

/// The outstanding generations as `brokkr lock` reports them, one line each.
pub(crate) fn lock_report(console: &ConsoleSession) -> Vec<String> {
    let Some(dir) = registry::dir() else {
        return Vec::new();
    };
    match collect(console, &dir, Reconcile::Look) {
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
    console: &ConsoleSession,
    in_scope: &dyn Fn(bool, &str, &Path) -> bool,
) -> Vec<String> {
    let Some(dir) = registry::dir() else {
        return Vec::new();
    };
    match collect(console, &dir, Reconcile::Look) {
        Ok(live) => live
            .iter()
            .filter(|o| {
                o.intent
                    .as_ref()
                    .is_some_and(|i| in_scope(i.configured, &i.project, &i.root))
            })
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

/// Bare `brokkr serve`: every outstanding generation, all projects.
pub(crate) fn cmd_list(console: &ConsoleSession) -> Result<(), DevError> {
    let dir = registry_dir()?;
    let live = outstanding(console, &dir)?;
    if live.is_empty() {
        console.serve_msg("no live serves");
        return Ok(());
    }
    console.serve_msg(&format!("{}:", output::count(live.len(), "serve")));
    let now = unix_now();
    for one in &live {
        console.serve_msg(&format!(
            "  {}",
            one.describe_with_id(&one.listed_id(&live))
        ));
        if let Some(i) = &one.intent {
            let age = match now.zip(i.launched) {
                Some((now, launched)) => format!(
                    "up {}",
                    output::format_duration(Duration::from_secs(now.saturating_sub(launched)))
                ),
                None => "age unavailable".to_owned(),
            };
            console.serve_msg(&format!(
                "    target {}, {age}, root {}",
                i.target,
                crate::output::path(&i.root)
            ));
            console.serve_msg(&format!("    log {}", crate::output::path(&i.log)));
        }
    }
    Ok(())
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
/// token, and only that token is acted on.
pub(crate) fn cmd_stop(
    console: &ConsoleSession,
    which: Option<&str>,
    root: Option<&Path>,
) -> Result<(), DevError> {
    let started = Instant::now();
    let dir = registry_dir()?;
    if let Some(which) = which {
        // An exact token takes precedence over a name. The explicit form
        // never consults unrelated entries, even for an expired token.
        let explicit = which.strip_prefix("id:");
        if let Some(token) = RunToken::parse(explicit.unwrap_or(which))
            && let Some(one) = lookup_stop_id(console, &dir, &token)?
        {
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
    let chosen = collect_matching(console, &dir, Reconcile::Look, |entry| {
        let in_project = entry
            .intent
            .as_ref()
            .is_some_and(|i| root == Some(i.root.as_path()) && which.is_none_or(|w| i.name == w));
        in_project || which.is_some_and(|w| w.len() >= 4 && entry.token.as_str().starts_with(w))
    })?;
    if let Some(one) = chosen.iter().find(|one| which == Some(one.token.as_str())) {
        return stop_selected(console, &dir, one, started);
    }
    match chosen.as_slice() {
        [one] => stop_selected(console, &dir, one, started),
        [] => {
            let what = which.map_or_else(
                || "no live serve in this project".to_owned(),
                |w| format!("no live serve matches '{w}'"),
            );
            // A name or prefix miss still lists live alternatives. An exact
            // id miss returned above and never needs that census.
            let live = collect(console, &dir, Reconcile::Look)?;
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

fn lookup_stop_id(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
) -> Result<Option<Outstanding>, DevError> {
    match registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))? {
        Some(entry) => reconcile(console, dir, entry, Reconcile::Look),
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

fn with_listing(mut what: String, live: &[Outstanding]) -> String {
    if live.is_empty() {
        what.push_str("; no serves are live");
        return what;
    }
    what.push_str("; live serves:");
    for one in live {
        what.push_str("\n  ");
        what.push_str(&one.describe());
        what.push_str(" id:");
        what.push_str(one.token.as_str());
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
    let Some(intent) = entry.intent else {
        if entry.held {
            return Err(DevError::Refused(format!(
                "serve {} is still being published; try again",
                registry::short_id(token)
            )));
        }
        // A free entry that never had a supervisor (see `reconcile`).
        return retire_stopped(
            console,
            dir,
            token,
            None,
            Deadline::new(started, CLEANUP_WAIT),
        );
    };
    let supervisor_budget = STATE_WAIT + intent.grace + STOP_MARGIN + KILL_WAIT;
    let deadline = Deadline::new(started, supervisor_budget + CLEANUP_WAIT);
    match registry::scope_of(&intent) {
        registry::Scope::Here => {}
        registry::Scope::EarlierBoot => {
            return retire_stopped(console, dir, token, Some(&intent), deadline);
        }
        registry::Scope::Unknown => {
            return Err(DevError::Refused(format!(
                "{}/{} was started in another PID namespace, or its scope cannot be read \
                 here; stop it from where it was started",
                intent.project, intent.name
            )));
        }
    }
    if entry.held {
        stop_supervisor(
            console,
            dir,
            token,
            &intent,
            Deadline::new(started, supervisor_budget),
        )?;
    }
    let (scanned, failures) =
        carriers::sweep_until(token.as_str(), carriers::Exempt::Family, Some(deadline));
    let delivery = if failures.count() == 0 {
        String::new()
    } else {
        format!(
            "; {} ({failures})",
            output::count(failures.count(), "delivery failure")
        )
    };
    match scanned {
        Scan::Known(left) if left.is_empty() => {
            retire_stopped(console, dir, token, Some(&intent), deadline)
        }
        Scan::Known(left) => {
            let own = left.iter().any(|c| c.exempt);
            Err(DevError::Refused(format!(
                "{}/{}: its supervisor is gone but {} still carry its token ({}){}; it stays \
                 outstanding{delivery}",
                intent.project,
                intent.name,
                output::count(left.len(), "process"),
                carriers::describe_sample(&left),
                if own {
                    ", this command among them or its own ancestors - a served program cannot \
                     wait for its own end"
                } else {
                    ""
                }
            )))
        }
        Scan::Unknown(why) => Err(DevError::Refused(format!(
            "{}/{}: its supervisor is gone but what is left cannot be checked: {why}{delivery}",
            intent.project, intent.name
        ))),
    }
}

fn retire_stopped(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    intent: Option<&Intent>,
    deadline: Deadline,
) -> Result<(), DevError> {
    if registry::retire_before(console, dir, token, intent, Some(deadline))
        .map_err(io("cannot retire the stopped serve"))?
    {
        Ok(())
    } else {
        Err(DevError::Refused(format!(
            "serve {} still holds its flock; it stays outstanding",
            registry::short_id(token)
        )))
    }
}

/// Ask the supervisor to stop, then make sure it has: SIGTERM through a
/// verified pidfd, its grace plus the margin for its own cleanup, then
/// SIGKILL (parent-death takes the server with it). Returns once the flock is
/// free; an error if it never frees.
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
        if !now.held {
            return Ok(());
        }
        if let Some(state) = now.state {
            break state;
        }
        if !identity_deadline.sleep(POLL) {
            return Err(DevError::Refused(format!(
                "{}/{} is still starting and has published no supervisor to signal; try again",
                intent.project, intent.name
            )));
        }
    };
    let boot = crate::process::BootId::new(&intent.boot_id);
    let held_error = |reason: &str| {
        DevError::Refused(format!(
            "the supervisor of {}/{} (PID {}) still holds its flock; it stays outstanding{reason}",
            intent.project,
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
    let supervisor = match crate::process::VerifiedProcess::open(state.supervisor, boot.as_ref()) {
        Ok(process) => process,
        Err(error) => {
            // A concurrent stop can free the flock while identity is being
            // read. The flock, including release by an older supervisor,
            // remains the confirmation that cleanup can proceed.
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
        "the supervisor of {}/{} did not release its flock within {}{}; sending SIGKILL",
        intent.project,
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

/// Wait for the entry's flock to free within the current stop deadline.
fn wait_free(dir: &Path, token: &RunToken, deadline: Deadline) -> Result<bool, DevError> {
    loop {
        match registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))? {
            None => return Ok(true),
            Some(entry) if !entry.held => return Ok(true),
            Some(_) => {}
        }
        if !deadline.sleep(POLL) {
            return Ok(false);
        }
    }
}

/// What `brokkr serve TARGET` starts.
pub(crate) struct StartRequest<'a> {
    pub(crate) project: &'a str,
    /// Whether `project` is a `brokkr.toml` key ([`Intent::configured`]).
    pub(crate) configured: bool,
    /// The state root: with the name, the identity a start replaces.
    pub(crate) root: &'a Path,
    /// The program's working directory, as for `run`.
    pub(crate) cwd: &'a Path,
    /// `--name`; the target's name when absent.
    pub(crate) name: Option<&'a str>,
    /// Snapshots in the artifact store, with their validated cargo records.
    pub(crate) program: Program,
    pub(crate) with: Option<Program>,
    /// The `--commit` worktree slots the program and peer were built in
    /// ([`Intent::worktrees`]).
    pub(crate) worktrees: Vec<PathBuf>,
    pub(crate) args: &'a [String],
    pub(crate) grace: Duration,
    pub(crate) ready: Option<&'a str>,
    pub(crate) ready_timeout: Duration,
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
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Facts a start can check before choosing any worktree or launching Cargo.
pub(crate) struct StartHost {
    dir: PathBuf,
    scope: (String, String, String),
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

fn local_scope() -> Result<(String, String, String), DevError> {
    registry::local_scope().ok_or_else(|| {
        DevError::Refused(
            "this host's boot id or this process's PID or time namespace cannot be read, so a \
             serve started here could never be judged gone; refusing to start one"
                .into(),
        )
    })
}

/// Start a generation, replacing one of the same identity. Runs under the
/// dispatch hold, which it needs: a generation is published only under it.
pub(crate) fn start(console: &ConsoleSession, mut req: StartRequest<'_>) -> Result<(), DevError> {
    let StartHost {
        dir,
        scope: (boot_id, pid_ns, time_ns),
    } = preflight_start(req.name)?;
    crate::lockfile::require_hold(console, || {
        DevError::Internal("a serve started without holding the brokkr lock".into())
    })?;
    let target = req
        .program
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| DevError::Internal("the served snapshot has no file name".into()))?
        .to_owned();
    let name = req.name.unwrap_or(&target).to_owned();
    // The implicit name comes from Cargo's emitted executable filename.
    // Keep that identity for existing callers, including renamed artifacts.
    validate_name(&name)?;
    std::fs::create_dir_all(&dir).map_err(io("cannot create the serve registry"))?;
    let state = crate::clean::layout::ProjectState::new(req.root);

    let token = RunToken::mint()
        .ok_or_else(|| DevError::Internal("no entropy for a serve token".into()))?;
    let generation = state.serve_dir().join(format!("{name}.{}", token.as_str()));
    let mut pending = UnpublishedGeneration::new(console, &generation)?;
    let (program, with) = prepare_generation(console, &generation, &token, &mut req)?;
    // The supervisor creates the log itself, exclusively, before the server.
    let log = generation.join(log::LOG);
    let (mut command, ready) = prepare_supervisor(&dir, &token, &generation, req.ready)?;
    let intent = Intent {
        token: token.clone(),
        project: req.project.to_owned(),
        configured: req.configured,
        root: req.root.to_owned(),
        name: name.clone(),
        target,
        generation: generation.clone(),
        program,
        with,
        args: req.args.to_vec(),
        worktrees: std::mem::take(&mut req.worktrees),
        cwd: req.cwd.to_owned(),
        log: log.clone(),
        grace: req.grace,
        boot_id,
        pid_ns,
        time_ns,
        launched: unix_now(),
    };
    // Before the supervisor exists: a stop from here on is a request the
    // waits below poll, so it takes the started server down through `stop`
    // rather than killing this process and leaving the supervisor running.
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    // Prepare the new generation before stopping the live one. Publish it
    // after the stop so each registered name selects one generation. The new
    // server can need the old one's port, so spawn is also after the stop.
    stop_replaced(console, &dir, req.root, &name)?;
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }

    let started = Instant::now();
    let start_deadline = Deadline::new(started, START_BUDGET);
    let flock = registry::publish_before(&dir, &intent, Some(start_deadline))
        .map_err(io("cannot publish the serve"))?;
    pending.published = true;
    command.arg(flock.as_raw_fd().to_string());
    let spawned = crate::process::spawn::spawn_detached(console, command, flock.as_raw_fd());
    // From here the supervisor, if it was spawned, holds the flock alone.
    drop(flock);
    let result = spawned.and_then(|_| wait_started(&dir, &intent, start_deadline));
    match result.and_then(|server| {
        if let (Some(reader), Some(text)) = (ready, req.ready) {
            let budget = started
                .elapsed()
                .min(START_BUDGET)
                .saturating_add(req.ready_timeout);
            let deadline = Deadline::new(started, budget);
            wait_ready(&dir, &intent, reader, text, req.ready_timeout, deadline)?;
        }
        sweep_retired_generations(console, &state.serve_dir(), &name, &generation);
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        Ok(server)
    }) {
        Ok(server) => {
            console.serve_msg(&format!(
                "serving {}/{name} [{}], PID {server}; log {}",
                intent.project,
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

fn stop_replaced(
    console: &ConsoleSession,
    dir: &Path,
    root: &Path,
    name: &str,
) -> Result<(), DevError> {
    let replaced = collect_matching(console, dir, Reconcile::Look, |entry| {
        entry
            .intent
            .as_ref()
            .is_some_and(|i| i.root == root && i.name == name)
    })?;
    for old in replaced {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        console.serve_msg(&format!("replacing {}", old.describe()));
        stop(console, dir, &old.token)?;
    }
    Ok(())
}

/// Until the intent is published, the launcher owns setup and cleanup.
struct UnpublishedGeneration<'a> {
    console: ConsoleSession,
    path: &'a Path,
    published: bool,
}

impl<'a> UnpublishedGeneration<'a> {
    fn new(console: &ConsoleSession, path: &'a Path) -> Result<Self, DevError> {
        let parent = path.parent().ok_or_else(|| {
            DevError::Internal("the serve generation has no parent directory".into())
        })?;
        // `parent` is the state root's `serve`; neither may be a symlink.
        crate::clean::layout::store_dir_under(parent.parent().unwrap_or(parent), parent)?;
        std::fs::create_dir(path)?;
        Ok(Self {
            console: console.clone(),
            path,
            published: false,
        })
    }
}

impl Drop for UnpublishedGeneration<'_> {
    fn drop(&mut self) {
        let console = &self.console;
        if !self.published
            && let Err(error) = std::fs::remove_dir_all(self.path)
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
) -> Result<(PathBuf, Option<PathBuf>), DevError> {
    let program = place(&req.program.path, &generation.join(PROGRAM_SLOT))?;
    // Both outlive the hold the probes ran under.
    req.program.env.detach();
    let mut additions = vec![(SERVE_ENV.into(), token.as_str().into())];
    let peer = if let Some(mut peer) = req.with.take() {
        peer.path = place(&peer.path, &generation.join(WITH_SLOT))?;
        peer.env.detach();
        peer.env.set(SERVE_ENV, token.as_str());
        let dir = probed::peer_directory(&peer.path)?;
        additions.extend(probed::peer_additions(
            &probed::peer_launcher_path(&dir),
            &peer.path,
        ));
        Some((peer, dir))
    } else {
        None
    };
    // Detached composition adds no jobserver variables: the server outlives
    // the make job whose tokens they name, so neither the saved server
    // environment nor the peer base keeps them.
    let env = req.program.env.with_additions(additions);
    // Freezing the runtime would require a file manifest beyond the
    // environment probe. Rewriting Cargo's library paths changes loader
    // behavior, and leasing shared target directories blocks other builds.
    // Copying the library directories would also miss what a server reads
    // through a path its build embedded from `CARGO_MANIFEST_DIR`. What is
    // held instead is deletion: a `--commit` slot recorded in the intent is
    // not removed while the generation is outstanding (`pinning`).
    // `launch.env` stores the composed server environment as a map of unique
    // OS assignments. The supervisor uses it as the entire server environment
    // and the peer plan uses it as its base.
    if let Some((peer, dir)) = &peer {
        probed::place_peer(console, peer, dir, &env)?;
    }
    probed::save_env(&generation.join(LAUNCH_ENV_FILE), &env)?;
    Ok((program, peer.map(|(peer, _)| peer.path)))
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
fn wait_started(dir: &Path, intent: &Intent, deadline: Deadline) -> Result<u32, DevError> {
    loop {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        let entry =
            registry::read_entry(dir, &intent.token).map_err(io("cannot read the serve entry"))?;
        match entry {
            Some(Entry {
                held: true,
                state: Some(state),
                ..
            }) => match (state.phase, state.server) {
                (Phase::Serving, Some(server)) => return Ok(server.pid().get()),
                (Phase::Ended, _) => return Err(not_running(intent, "the server exited at once")),
                _ => {}
            },
            Some(Entry { held: true, .. }) => {}
            Some(Entry {
                state: Some(state), ..
            }) if state.server.is_some() => {
                return Err(not_running(intent, "the server exited at once"));
            }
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
) -> Result<(), DevError> {
    loop {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        let found = log::read_ready(&mut reader)
            .map_err(|e| not_running(intent, &format!("cannot read readiness: {e}")))?;
        let entry =
            registry::read_entry(dir, &intent.token).map_err(io("cannot read the serve entry"))?;
        let ended = match &entry {
            Some(e) => !e.held || e.state.as_ref().is_some_and(|s| s.phase == Phase::Ended),
            None => true,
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
        intent.project,
        intent.name,
        crate::output::path(&intent.log)
    ))
}

/// Read after cleanup, so the server's last output and the supervisor's
/// own startup error are present even when startup failed before spawn.
fn with_failure_tail(intent: &Intent, error: DevError) -> DevError {
    let DevError::Refused(mut message) = error else {
        return error;
    };
    let tail = log::failure_tail(&intent.generation);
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
        assert_eq!(live[0].listed_id(&live), "id:12345678000000000000000000000000");
        assert_eq!(live[1].listed_id(&live), "id:12345678000000000000000000000001");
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
        let held = registry::publish(&dir, &intent).unwrap();
        let refused = refuse_measurement(console, "a test")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("demo/srv"), "{refused}");
        drop(held);
        refuse_measurement(console, "a test").unwrap();
    }

    /// An intent recorded here, now, with this process's scope.
    fn fixture(dir: &Path) -> Intent {
        let (boot_id, pid_ns, time_ns) = registry::local_scope().unwrap();
        Intent {
            token: RunToken::mint().unwrap(),
            project: "demo".into(),
            configured: true,
            root: "/r".into(),
            name: "srv".into(),
            target: "srv".into(),
            generation: dir.join("gen"),
            program: dir.join("gen/program/srv"),
            with: None,
            args: Vec::new(),
            worktrees: Vec::new(),
            cwd: "/r".into(),
            log: dir.join("gen/log"),
            grace: DEFAULT_GRACE,
            boot_id,
            pid_ns,
            time_ns,
            launched: Some(1),
        }
    }

    /// A held entry is starting; a free one from an earlier boot retires
    /// unscanned; a free one here with no carrier left retires; a free one
    /// whose scope has a gap stays outstanding, never judged gone.
    #[test]
    fn reconcile_retires_only_what_it_can_judge_gone() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("serve", "reconcile");
        let earlier = Intent {
            boot_id: "00000000-0000-0000-0000-000000000000".into(),
            ..fixture(&dir)
        };
        let held = registry::publish(&dir, &earlier).unwrap();
        let live = outstanding(console, &dir).unwrap();
        assert_eq!(live.len(), 1);
        assert!(matches!(live[0].standing, Standing::Starting));
        drop(held);
        assert!(
            outstanding(console, &dir).unwrap().is_empty(),
            "an earlier boot's entry retires"
        );

        drop(registry::publish(&dir, &fixture(&dir)).unwrap());
        assert!(
            outstanding(console, &dir).unwrap().is_empty(),
            "no carrier of a fresh token is visible, so it retires"
        );

        let gap = Intent {
            pid_ns: String::new(),
            ..fixture(&dir)
        };
        drop(registry::publish(&dir, &gap).unwrap());
        let live = outstanding(console, &dir).unwrap();
        assert_eq!(live.len(), 1);
        assert!(matches!(live[0].standing, Standing::Unknown(_)));
        assert!(
            stop(console, &dir, &gap.token).is_err(),
            "nor does a stop retire it"
        );
    }

    /// A slot stays pinned while the generation that recorded it is
    /// outstanding, by any spelling of the same directory, and is released
    /// once the generation is judged gone, without retiring the entry.
    #[test]
    fn a_recorded_worktree_is_pinned_while_its_generation_is_outstanding() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("serve", "pinning");
        let slot = dir.join("slot");
        let other = dir.join("other");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let intent = Intent {
            worktrees: vec![slot.clone()],
            ..fixture(&dir)
        };
        let held = registry::publish(&dir, &intent).unwrap();
        let why = pinning_in(console, &dir, &slot).unwrap().unwrap();
        assert!(why.contains(intent.token.as_str()), "{why}");
        assert!(
            pinning_in(console, &dir, &other.join("../slot"))
                .unwrap()
                .is_some()
        );
        assert!(pinning_in(console, &dir, &other).unwrap().is_none());
        drop(held);
        assert!(pinning_in(console, &dir, &slot).unwrap().is_none());
        assert!(
            registry::read_entry(&dir, &intent.token).unwrap().is_some(),
            "a pin check only looks"
        );
    }
}
