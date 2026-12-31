//! `brokkr lock` and `brokkr kill`: presentation and orchestration over
//! `lockfile`, `lock_service` and the lock queue.
//!
//! `brokkr lock` sums up the holder, the queue and the live serves, and
//! `--full` lists them. `brokkr kill` cancels its [`KillScope`]'s queued commands, then stops the holder
//! when it is in scope, and lists the scope's serves as left running.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::error::{DevError, LockError};
use crate::lock_service::termination::Permit;
use crate::lockfile;
use crate::lockfile::schema::{Identity, RecordedProcess, Scope};
use crate::output;
use crate::output::table::{Align, cut, table};
use crate::process::pidfd::{GroupDelivery, ProcessGroup};

/// How much of the lock's state to print, and in how many columns.
#[derive(Clone, Copy)]
struct View {
    full: bool,
    /// The terminal's width, `None` when stdout is not one.
    width: Option<usize>,
}

impl View {
    /// A line of the summary, cut so that no command fills the screen. The
    /// full view keeps it whole.
    fn line(self, text: &str) -> String {
        if self.full {
            return text.to_owned();
        }
        let room = self.width.map_or(BRIEF_LINE, |width| width.min(BRIEF_LINE));
        cut(text, Some(room))
    }
}

pub(crate) fn cmd_lock(console: &ConsoleSession, full: bool) -> Result<(), DevError> {
    let view = View {
        full,
        width: output::message_columns(),
    };
    let status = lockfile::status();
    let info = status.as_ref().ok().and_then(Option::as_ref);
    if status.is_ok() {
        holder_status(console, info, view);
    }
    queue_status(console, info.map(|info| &info.identity.scope), view);
    // The serves hold no lock but are the other thing a measurement waits
    // on: they make it refuse (`crate::serve`).
    if !full {
        if let Some(line) = crate::serve::lock_summary() {
            console.lock_msg(&line);
        }
        return status.map(drop);
    }
    let serves = crate::serve::lock_report(console);
    if !serves.is_empty() {
        console.lock_msg("");
    }
    for line in serves {
        console.lock_msg(&format!("serve: {line}"));
    }
    status.map(drop)
}

/// `brokkr lock --json`: the holder and the queue as one object on stdout.
/// A held lock whose holder's record cannot be read is `held` with a null
/// holder, never `free`, and a probe that fails prints no object at all.
pub(crate) fn cmd_lock_json(console: &ConsoleSession) -> Result<(), DevError> {
    let holder = read_holder()?;
    let queue = match lockfile::queue_dir()? {
        Some(directory) => lockfile::queue::list(&directory.fd_path()).map_err(|e| {
            DevError::Lock(LockError::from(format!("cannot read the lock queue: {e}")))
        })?,
        None => Vec::new(),
    };
    let held = holder.as_ref().and_then(crate::lock_service::request_held);
    let report = lock_json(holder.as_ref(), held, &queue, SystemTime::now());
    console.try_data_stdout(&report.to_string())?;
    Ok(())
}

fn lock_json(
    holder: Option<&lockfile::LockInfo>,
    held: Option<Duration>,
    queue: &[lockfile::queue::Entry],
    now: SystemTime,
) -> serde_json::Value {
    let identity = |identity: &Identity| {
        serde_json::json!({
            "project": identity.scope.project,
            "command": identity.command,
            "args": identity.args,
            "root": identity.scope.root.to_string_lossy(),
        })
    };
    let holder_json = holder.filter(|info| info.pid() != 0).map(|info| {
        let mut value = identity(&info.identity);
        value["draining"] = info.draining.into();
        value["held_s"] = held.map(|held| held.as_secs()).into();
        value
    });
    let queue: Vec<_> = queue
        .iter()
        .map(|entry| {
            let waiter = entry.record.as_ref().ok().map(|record| {
                let mut value = identity(&record.identity);
                value["waiting_s"] = wait_duration(record.joined_ms, now)
                    .map(|waited| waited.as_secs())
                    .into();
                value
            });
            serde_json::json!({
                "cancelled": entry.standing == lockfile::queue::Standing::Cancelling,
                "shares_run": entry.shares,
                "waiter": waiter,
            })
        })
        .collect();
    serde_json::json!({
        "state": if holder.is_some() { "held" } else { "free" },
        "holder": holder_json,
        "queue": queue,
    })
}

/// What a holder or a queued command was asked to do, as `brokkr lock` and
/// `brokkr kill` name it: the project key and the invocation, or the
/// invocation marked as having no `brokkr.toml`. The invocation is spelled as
/// a `brokkr` command line, so `piners: brokkr run ...` cannot read as a
/// `piners` binary's own command.
fn invocation_label(identity: &Identity) -> String {
    format!(
        "{}: brokkr {}",
        project_label(&identity.scope),
        invocation(identity)
    )
}

fn invocation(identity: &Identity) -> &str {
    if identity.args.is_empty() {
        &identity.command
    } else {
        &identity.args
    }
}

fn project_label(scope: &Scope) -> &str {
    scope.project.as_deref().unwrap_or("(no brokkr.toml)")
}

/// A waiter's PID, only where it means the same thing here as to the waiter.
fn waiter_pid(identity: &Identity) -> Option<u32> {
    identity
        .process
        .filter(|_| identity.host.shares_namespace())
        .map(|process| process.pid.get())
}

/// One queued command, as `brokkr kill` names it.
fn waiter_label(record: &lockfile::queue::WaiterRecord) -> String {
    let identity = &record.identity;
    let mut label = invocation_label(identity);
    let waited = wait_duration(record.joined_ms, SystemTime::now())
        .map_or_else(|| "n/a".into(), output::format_duration);
    let pid = waiter_pid(identity)
        .map(|pid| format!("PID {pid}, "))
        .unwrap_or_default();
    label.push_str(&format!(
        " ({pid}waiting {waited}, root {})",
        output::path(&identity.scope.root)
    ));
    label
}

/// `None` when the clock was set back past the start of the wait.
fn wait_duration(joined_ms: i64, now: SystemTime) -> Option<Duration> {
    let waited = crate::wall_clock::unix_millis(now) - i128::from(joined_ms);
    u64::try_from(waited).ok().map(Duration::from_millis)
}

fn unreadable_waiter(token: &brokkr_lock::RunToken, why: &str) -> String {
    format!(
        "waiter {} whose record cannot be read ({why})",
        token.as_str()
    )
}

/// The queue in two lines: its length and longest wait, then how many commands
/// each project has in it. An unreadable waiter counts in the length alone.
fn queue_summary(entries: &[lockfile::queue::Entry], now: SystemTime) -> Vec<String> {
    let cancelling =
        |entry: &lockfile::queue::Entry| entry.standing == lockfile::queue::Standing::Cancelling;
    let mut head = format!("queue: {}", entries.len());
    let cancelled = entries.iter().filter(|entry| cancelling(entry)).count();
    if cancelled > 0 {
        head.push_str(&format!(" ({cancelled} cancelled)"));
    }
    let longest = entries
        .iter()
        .filter(|entry| !cancelling(entry))
        .filter_map(|entry| entry.record.as_ref().ok())
        .filter_map(|record| wait_duration(record.joined_ms, now))
        .max();
    if let Some(longest) = longest {
        head.push_str(&format!(
            ", longest wait {}",
            output::format_duration(longest)
        ));
    }
    let mut projects: BTreeMap<&str, usize> = BTreeMap::new();
    for record in entries.iter().filter_map(|e| e.record.as_ref().ok()) {
        *projects
            .entry(project_label(&record.identity.scope))
            .or_default() += 1;
    }
    let mut projects: Vec<_> = projects.into_iter().collect();
    projects.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    let mut lines = vec![head];
    if !projects.is_empty() {
        let counts: Vec<_> = projects
            .iter()
            .map(|(project, count)| format!("{project} {count}"))
            .collect();
        lines.push(format!("  {}", counts.join(", ")));
    }
    lines
}

/// `brokkr lock`'s queue: a summary, or with `--full` a table in admission
/// order. Reads only: a dead waiter's leftover is not listed. The next waiter
/// sweeps it.
fn queue_status(console: &ConsoleSession, holder: Option<&Scope>, view: View) {
    let directory = match lockfile::queue_dir() {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(error) => {
            console.warn(&error.to_string());
            return;
        }
    };
    let dir = directory.fd_path();
    let entries = match lockfile::queue::list(&dir) {
        Ok(entries) => entries,
        Err(e) => {
            console.warn(&format!(
                "cannot read the lock queue {}: {e}",
                output::path(&dir)
            ));
            return;
        }
    };
    if entries.is_empty() {
        return;
    }
    if view.full {
        queue_table(console, holder, &entries, view.width);
    } else {
        for line in queue_summary(&entries, SystemTime::now()) {
            console.lock_msg(&line);
        }
    }
    for entry in &entries {
        if let Err(why) = &entry.record {
            let state = if entry.standing == lockfile::queue::Standing::Cancelling {
                "queued, cancelled"
            } else {
                "queued"
            };
            console.warn(&format!(
                "{state}: {}",
                unreadable_waiter(&entry.token, why)
            ));
        }
    }
}

/// The queue's readable records, a row each.
fn queue_table(
    console: &ConsoleSession,
    holder: Option<&Scope>,
    entries: &[lockfile::queue::Entry],
    width: Option<usize>,
) {
    console.lock_msg("");
    console.lock_msg(&format!("queue: {}", entries.len()));
    let waiters = || {
        entries
            .iter()
            .filter_map(|entry| entry.record.as_ref().ok())
    };
    let roots = roots_differ(
        holder
            .into_iter()
            .chain(waiters().map(|record| &record.identity.scope)),
    );
    let now = SystemTime::now();
    let mut rows = Vec::new();
    for entry in entries {
        let Ok(record) = &entry.record else {
            continue;
        };
        let cancelled = entry.standing == lockfile::queue::Standing::Cancelling;
        let identity = &record.identity;
        rows.push(vec![
            wait_duration(record.joined_ms, now)
                .map_or_else(|| "n/a".into(), output::format_duration),
            match (cancelled, entry.shares) {
                (true, _) => "cancelled",
                (false, true) => "shares the run",
                (false, false) => "",
            }
            .to_owned(),
            waiter_pid(identity)
                .map(|pid| pid.to_string())
                .unwrap_or_default(),
            project_label(&identity.scope).to_owned(),
            if roots {
                output::path(&identity.scope.root).to_string()
            } else {
                String::new()
            },
            format!("brokkr {}", invocation(identity)),
        ]);
    }
    let columns = [
        ("WAITING", Align::Right),
        ("STATE", Align::Left),
        ("PID", Align::Right),
        ("PROJECT", Align::Left),
        ("ROOT", Align::Left),
        ("COMMAND", Align::Left),
    ];
    for line in table(&columns, &rows, width.map(|w| w.saturating_sub(2))) {
        console.lock_msg(&format!("  {line}"));
    }
}

/// Whether project names alone leave it open where a command runs: one has no
/// project, or one project's commands run under different roots.
fn roots_differ<'a>(scopes: impl IntoIterator<Item = &'a Scope>) -> bool {
    let mut roots = BTreeMap::new();
    scopes.into_iter().any(|scope| match &scope.project {
        None => true,
        Some(project) => *roots.entry(project).or_insert(&scope.root) != &scope.root,
    })
}

fn holder_status(console: &ConsoleSession, info: Option<&lockfile::LockInfo>, view: View) {
    let Some(info) = info else {
        console.lock_msg("no active lock");
        return;
    };
    if info.pid() == 0 {
        console.lock_msg("the lock is held, but its holder's record cannot be read");
        return;
    }

    let invocation = view.line(&invocation_label(&info.identity));
    let print_root = || {
        if view.full {
            let root = output::path(&info.identity.scope.root);
            console.lock_msg(&format!("  root: {root}"));
        }
    };

    // First ask the holder itself, over its control socket. It answers about
    // its own process, so no PID crosses a namespace boundary - this works
    // from the host, from a sibling sandbox, from anywhere the socket is.
    let mut unanswered = "it records no control socket".to_owned();
    if info.acq_id.is_some() {
        match crate::lock_service::request_status(info) {
            crate::lock_service::Reply::Status(s) => {
                let s = fresher_status(info, s);
                print_holder_status(console, info, &s, view);
                return;
            }
            crate::lock_service::Reply::Busy => {
                console.lock_msg(&invocation);
                console.lock_msg("the holder was mid-update; run `brokkr lock` again for details");
                print_root();
                return;
            }
            crate::lock_service::Reply::InvalidStatus(reason) => {
                console.lock_msg(&format!(
                    "the holder's status reply could not be decoded ({reason}); showing lock-file details"
                ));
                unanswered = format!("its status reply could not be decoded ({reason})");
            }
            // Released between the flock probe and the request, or stale
            // metadata: say what the file says, then try the local view.
            crate::lock_service::Reply::Gone => {
                unanswered = "it said this acquisition is over".into();
            }
            crate::lock_service::Reply::Accepted { .. } => {
                unanswered = "it gave an unexpected answer".into();
            }
            crate::lock_service::Reply::NoAnswer(why)
            | crate::lock_service::Reply::Unconfirmed(why) => unanswered = why,
        }
    }
    if let Some(hint) = lockfile::same_agent_hint(info) {
        console.lock_msg(&hint);
    }

    // The holder did not answer (no socket, or it is stopped).
    // Every PID in the lock file was written in the HOLDER's PID namespace
    // (a sandboxed holder writes pid=2, which is kthreadd here), so each
    // one is shown only when the namespaces match and its identity tokens
    // verify against this namespace's /proc - an unverified PID's stats
    // belong to some other process and are suppressed wholesale.
    if !info.identity.host.shares_namespace() {
        console.lock_msg(&invocation);
        console.lock_msg(&format!(
            "the holder did not answer its control socket, and it runs in {} - its process cannot \
             be inspected from here",
            if info.identity.host.foreign_pid_namespace().is_some() {
                "another PID namespace than this command (one of them is sandboxed)"
            } else {
                "a PID or time namespace this process cannot verify"
            }
        ));
        print_root();
        return;
    }
    let holder_identity = info.process_identity();
    let holder_boot = info.identity.host.boot.as_ref();
    let verified_holder = holder_identity
        .zip(holder_boot)
        .filter(|&(identity, boot)| crate::process::verify_identity(identity, boot));
    let holder_verified = verified_holder.is_some();
    let uptime_suffix = verified_holder
        .and_then(|(identity, boot)| lockfile::verified_uptime_for(identity, boot))
        .map(|u| format!(" running {u}"))
        .unwrap_or_default();
    if holder_verified {
        console.lock_msg(&format!(
            "brokkr PID {}{}: {}",
            info.pid(),
            uptime_suffix,
            invocation,
        ));
        let stopped = verified_holder
            .and_then(|(identity, _)| crate::process::ProcStat::read(identity.pid()).ok())
            .filter(|stat| is_stopped_state(stat.state()))
            .map_or("", |_| " - it is stopped (SIGSTOP or a debugger)");
        console.lock_msg(&format!(
            "no status from the holder's control socket ({unanswered}){stopped}; what follows is \
             observed from here, without its activities or last marker"
        ));
    } else {
        console.lock_msg(&invocation);
        console.lock_msg(
            "process details unavailable - holder identity could not be verified from this namespace",
        );
    }
    print_root();

    if let Some((r, t)) = info.progress {
        console.lock_msg(&format!("  run {r}/{t}"));
    }

    if let Some((identity, _)) = verified_holder {
        print_observed_processes(console, info, identity, view);
    }
}

/// The holder's processes, observed from here with the same sampler and
/// renderer the holder uses: its descendants, plus everything carrying its
/// acquisition's launch token. Only for a verified holder, whose PID means the
/// same thing here. Activities and the sidecar marker live in the holder's
/// memory, so they are not available on this path.
fn print_observed_processes(
    console: &ConsoleSession,
    info: &lockfile::LockInfo,
    holder: crate::process::ProcIdentity,
    view: View,
) {
    let acq = info.acq_id.as_ref().map(brokkr_lock::AcqId::as_str);
    // The holder's start: nothing carrying its token is older, so an
    // uninspectable process from before it is not counted as possibly its.
    let sample = lockfile::collector::sample(&lockfile::collector::SampleSpec {
        acq,
        root: Some(holder.pid().get()),
        pids_meaningful: true,
        observed: None,
        began_ticks: Some(holder.start().get()),
    });
    // The sample took a quarter second: the hold it describes must still be
    // the one that holds the lock, or the rows are another's.
    let same_hold = matches!(lockfile::status(), Ok(Some(now)) if now.acq_id == info.acq_id && now.pid() == info.pid());
    if !same_hold {
        console.lock_msg("could not confirm the same hold after sampling its processes");
        return;
    }
    let ext = lockfile::report::Extension {
        activities: Some(Vec::new()),
        sample: Some(sample),
        ..Default::default()
    };
    if !view.full {
        let load = lockfile::report::brief_load(&ext);
        if !load.is_empty() {
            console.lock_msg(&format!("  {}", load.join(", ")));
        }
        return;
    }
    for line in lockfile::report::render(&ext, true, view.width) {
        console.lock_msg(&line);
    }
}

/// Ask once more when the first reply carries no process sample yet, or the
/// holder said a fresh one was being collected: the first request starts a
/// collection the holder serves from cache, so a second request a moment
/// later gets a current sample. Keeps the first reply when the second fails.
fn fresher_status(
    info: &lockfile::LockInfo,
    first: Box<crate::lock_service::HolderStatus>,
) -> Box<crate::lock_service::HolderStatus> {
    let Some(ext) = &first.ext else {
        return first;
    };
    let stale = ext.collecting
        || ext
            .sample
            .as_ref()
            .is_none_or(|s| s.age_ms > lockfile::report::STATUS_MAX_AGE_MS);
    if !stale {
        return first;
    }
    std::thread::sleep(lockfile::collector::SAMPLE_GAP + STATUS_SAMPLE_MARGIN);
    match crate::lock_service::request_status(info) {
        crate::lock_service::Reply::Status(second)
            if second.identity.args == first.identity.args =>
        {
            second
        }
        _ => first,
    }
}

/// Render the holder's own answer. Everything here is the holder speaking
/// about itself; process PIDs are printed only when they mean the same thing
/// here as they did to the holder.
fn print_holder_status(
    console: &ConsoleSession,
    info: &lockfile::LockInfo,
    s: &crate::lock_service::HolderStatus,
    view: View,
) {
    let invocation = view.line(&invocation_label(&s.identity));
    console.lock_msg(&invocation);
    let mut work = vec![format!("held {}", output::format_duration(s.held))];
    if s.snapshot.draining {
        work.push("draining earlier compilers".into());
    }
    if let Some((run, total)) = s.snapshot.progress {
        work.push(format!("run {run}/{total}"));
    }
    // An older holder has no extension: its coarse flags are all there is.
    if s.ext.is_none() && s.snapshot.has_child {
        work.push("a child process is running".into());
    }
    if s.snapshot.mocks > 0 {
        work.push(output::count(s.snapshot.mocks, "mock server"));
    }
    if view.full {
        console.lock_msg(&format!("  {}", work.join(", ")));
        console.lock_msg(&format!("  root: {}", output::path(&s.identity.scope.root)));
        if let Some(ext) = &s.ext {
            let same_ns = info.identity.host.shares_namespace();
            for line in lockfile::report::render(ext, same_ns, view.width) {
                console.lock_msg(&line);
            }
        }
        if info.identity.host.foreign_pid_namespace().is_some() {
            console.lock_msg(
                "the holder runs in another PID namespace than this command (one of them is \
                 sandboxed), so its PIDs are not shown; `brokkr kill` in its scope asks \
                 it to stop over its control socket, `brokkr kill --hard` cannot reach it from here",
            );
        }
    } else {
        let mut doing = Vec::new();
        if let Some(ext) = &s.ext {
            work.extend(lockfile::report::brief_load(ext));
            doing = lockfile::report::brief_activities(ext);
        }
        console.lock_msg(&format!("  {}", work.join(", ")));
        for line in doing {
            console.lock_msg(&view.line(&format!("  {line}")));
        }
    }
    if let Some(hint) = lockfile::same_agent_hint(info) {
        console.lock_msg(&hint);
    }
}

/// Whose brokkr commands a `brokkr kill` stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KillScope {
    /// The commands of one `brokkr.toml` project key, whatever checkout or
    /// worktree they run in.
    Project(String),
    /// The commands run with no `brokkr.toml` under one state root: such a
    /// command has no key, and its root is the only identity it records.
    Unconfigured(PathBuf),
    /// Every project's.
    All,
}

impl KillScope {
    /// The scope a kill runs in: `--all`, `--project NAME`, or the caller's
    /// own. A `brokkr.toml` that is present but did not load names no key, so
    /// the bare form refuses there rather than guess one.
    pub(crate) fn resolve(
        named: Option<&str>,
        all: bool,
        detection: Option<&crate::project::Detection>,
    ) -> Result<Self, DevError> {
        if all {
            return Ok(Self::All);
        }
        if let Some(name) = named {
            return Ok(Self::Project(name.to_owned()));
        }
        if let Some(d) = detection {
            return Ok(Self::Project(d.project.name().to_owned()));
        }
        // Startup's detection also comes back empty for a config that failed to
        // load, so this looks for the file itself.
        if let Some(dir) = crate::project::find_config_dir(crate::startup::cwd()?) {
            return Err(DevError::Refused(format!(
                "{}/brokkr.toml does not load, so a bare `brokkr kill` cannot know this project's \
                 key; name it with `brokkr kill --project NAME`, or stop every project's commands \
                 with `brokkr kill --all`",
                crate::output::path(&dir)
            )));
        }
        let (root, _) = crate::project::unconfigured_roots()?;
        Ok(Self::Unconfigured(root.as_path().to_owned()))
    }

    /// Whether a holder or waiter recording this identity is in the scope.
    fn covers(&self, scope: &Scope) -> bool {
        match self {
            Self::Project(key) => scope.project.as_ref() == Some(key),
            Self::Unconfigured(root) => scope.project.is_none() && scope.root == *root,
            Self::All => true,
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Project(key) => format!("project {key}"),
            Self::Unconfigured(root) => format!(
                "the commands with no brokkr.toml under {}",
                output::path(root)
            ),
            Self::All => "any project".into(),
        }
    }
}

/// The explicit form that reaches a command recorded with this identity.
fn reaching_form(scope: &Scope) -> String {
    if let Some(project) = &scope.project {
        format!("`brokkr kill --project {project}` or `brokkr kill --all`")
    } else {
        "`brokkr kill --all`, or a bare `brokkr kill` from its root".into()
    }
}

brokkr_policy::declare! {
    pub(crate) LOCK_CMD_POLICIES in "src/lock_cmd.rs" {
        const BRIEF_LINE: Chars(usize) = 100;
        "Lock summary line width";
        /// How long a kill waits, once, for its cancelled waiters to let go.
        const CANCEL_CONFIRM: Seconds = 2;
        "Waiter cancellation confirmation budget";
        /// How often, and how far apart, a kill re-reads a holder record it could not
        /// parse: a holder rewrites or releases it in a moment.
        const UNREADABLE_RETRIES: Count(usize) = 3;
        "Unreadable lock record retries";
        const UNREADABLE_RETRY_GAP: Milliseconds = 100;
        "Unreadable lock record retry interval";
        /// Attempts at the caller's ancestry before it counts as unreadable.
        const EXECUTOR_WALKS: Count(usize) = 3;
        "Hard kill caller ancestry attempts";
        /// How long [`stop_unconfirmed`] watches for the holder to let go.
        const RELEASE_WAIT: Seconds = 3;
        "Lock release confirmation budget";
        const TASK_STOP_WAIT: Seconds = 1;
        "Lock child stop confirmation budget";
        const STATUS_SAMPLE_MARGIN: Milliseconds = 250;
        "Lock status second-request wait margin";
        const RELEASE_POLL: Milliseconds = 100;
        "Lock release confirmation poll";
        const TASK_STOP_POLL: Milliseconds = 5;
        "Lock child stop confirmation poll";
    }
}

/// `brokkr kill`: cancel the scope's queued commands, then stop the lock
/// holder when it is in the scope, and report what was left alone.
///
/// Waiters go first, so none of the scope's takes the lock the holder is
/// about to release. A waiter that took the lock between the queue read and
/// its cancel is the holder by the time the holder is read, and is stopped as
/// one. The holder is read fresh after the cancels and stopped by the holder
/// policy whatever it is, a just-cancelled acquisition included: the cancel
/// and the release of the lock are separate outcomes. Serves are never
/// stopped (`crate::serve::kill_report`).
///
/// Anything in the scope that fails, and anything live that cannot be placed
/// in or out of it (an unreadable record), fails the command after every
/// other action was taken.
pub(crate) fn cmd_kill(
    console: &ConsoleSession,
    scope: &KillScope,
    hard: bool,
) -> Result<(), DevError> {
    let mut report = KillReport::default();
    if let Err(e) = cancel_queued(console, scope, &mut report) {
        report.record_failure(e, None);
    }
    if let Err(e) = stop_scoped_holder(console, scope, hard, &mut report) {
        report.record_failure(e, None);
    }
    let KillReport {
        acted,
        failures,
        elsewhere,
    } = report;

    if !elsewhere.is_empty() {
        console.lock_msg(&format!(
            "left {} outside the scope waiting:",
            output::count(elsewhere.len(), "queued command")
        ));
        for label in &elsewhere {
            console.lock_msg(&format!("  {label}"));
        }
    }
    for line in crate::serve::kill_report(console, &|target| scope.covers(target)) {
        console.lock_msg(&format!("serve: {line}"));
    }
    if !acted && failures.is_empty() {
        console.lock_msg(&format!(
            "nothing of {} to stop: no queued command and not the lock holder",
            scope.describe()
        ));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(DevError::Lock(LockError::from(failures.join("\n"))))
    }
}

/// What a kill did so far, for its closing lines and its exit.
#[derive(Default)]
struct KillReport {
    /// Something in the scope was found (stopped, cancelled or failed).
    acted: bool,
    failures: Vec<String>,
    /// Queued commands outside the scope, left waiting.
    elsewhere: Vec<String>,
}

impl KillReport {
    fn record_failure(&mut self, error: DevError, holder: Option<&lockfile::LockInfo>) {
        let mut message = match error {
            DevError::Lock(detail) => detail.to_string(),
            other => other.to_string(),
        };
        if let Some(info) = holder {
            // Keep the reason first and attach the target to the heading if
            // the error includes per-process details on subsequent lines.
            let line_end = message.find('\n').unwrap_or(message.len());
            let heading_end = message[..line_end].trim_end_matches(':').len();
            message.insert_str(
                heading_end,
                &format!(" [stop target: {}]", holder_stop_label(info)),
            );
        }
        self.failures.push(message);
    }
}

/// Cancel every in-scope queued command, then confirm them together under
/// one deadline.
fn cancel_queued(
    console: &ConsoleSession,
    scope: &KillScope,
    report: &mut KillReport,
) -> Result<(), DevError> {
    let Some(directory) = lockfile::queue_dir()? else {
        return Ok(());
    };
    let dir = directory.fd_path();
    let entries = lockfile::queue::list(&dir).map_err(|e| {
        DevError::Lock(LockError::from(format!(
            "cannot read the lock queue {}: {e}",
            crate::output::path(&dir)
        )))
    })?;
    let mut committed = Vec::new();
    for entry in &entries {
        let (label, in_scope) = match &entry.record {
            Ok(record) => (waiter_label(record), scope.covers(&record.identity.scope)),
            Err(why) => (
                unreadable_waiter(&entry.token, why),
                *scope == KillScope::All,
            ),
        };
        if !in_scope {
            match &entry.record {
                Ok(_) if entry.standing == lockfile::queue::Standing::Waiting => {
                    report.elsewhere.push(label);
                }
                Ok(_) => {}
                Err(_) => report.failures.push(format!(
                    "{label} could not be placed in or out of {}",
                    scope.describe()
                )),
            }
            continue;
        }
        report.acted = true;
        if entry.standing == lockfile::queue::Standing::Cancelling {
            console.lock_msg(&format!("already cancelled, still letting go: {label}"));
            continue;
        }
        match lockfile::queue::cancel(&dir, &entry.token) {
            Ok(lockfile::queue::Cancel::Committed(handle)) => committed.push((label, handle)),
            Ok(lockfile::queue::Cancel::AlreadyCancelled) => {
                console.lock_msg(&format!("already cancelled by another kill: {label}"));
            }
            Ok(lockfile::queue::Cancel::Left) => console.lock_msg(&format!(
                "left the queue before the cancel landed (it took the lock or exited): {label}"
            )),
            Err(e) => report
                .failures
                .push(format!("could not cancel {label}: {e}")),
        }
    }
    let handles: Vec<_> = committed.iter().map(|(_, h)| h).collect();
    let released = lockfile::queue::confirm(&handles, CANCEL_CONFIRM);
    // A committed cancel is the outcome; the confirmation only says whether
    // the waiter has let go yet.
    for ((label, _), done) in committed.iter().zip(released) {
        match done {
            Ok(true) => console.lock_msg(&format!("cancelled, will not run: {label}")),
            Ok(false) => console.lock_msg(&format!(
                "cancelled, will not run, but it has not let go yet (it may be stopped): {label}"
            )),
            Err(e) => console.warn(&format!(
                "cancelled, will not run; whether it has let go could not be checked ({e}): \
                 {label}"
            )),
        }
    }
    Ok(())
}

/// Stop the lock holder when it is in the scope; name it when it is not.
fn stop_scoped_holder(
    console: &ConsoleSession,
    scope: &KillScope,
    hard: bool,
    report: &mut KillReport,
) -> Result<(), DevError> {
    match read_holder()? {
        None => {}
        Some(info) if info.pid() == 0 => {
            report.acted = true;
            report.failures.push(format!(
                "the lock is held, but its holder's record cannot be read, so it {}",
                if *scope == KillScope::All {
                    "cannot be addressed; nothing was sent to it"
                } else {
                    "cannot be placed in or out of the scope; it was left alone"
                }
            ));
        }
        Some(info) if scope.covers(&info.identity.scope) => {
            report.acted = true;
            if let Err(e) = stop_holder(console, &info, hard) {
                report.record_failure(e, Some(&info));
            }
        }
        Some(info) => console.lock_msg(&format!(
            "left the lock holder alone: {} is not {}; {} stops it",
            invocation_label(&info.identity),
            scope.describe(),
            reaching_form(&info.identity.scope),
        )),
    }
    Ok(())
}

fn holder_stop_label(info: &lockfile::LockInfo) -> String {
    let invocation = invocation_label(&info.identity);
    let acq = if info.acq_id.is_none() {
        "n/a"
    } else {
        info.acq()
    };
    format!("{invocation} (acquisition {acq})")
}

/// The holder, re-read a few times while its record does not parse (it is
/// rewritten or released in a moment), so a transition is not mistaken for
/// an unreadable holder.
fn read_holder() -> Result<Option<lockfile::LockInfo>, DevError> {
    let mut info = lockfile::status()?;
    for _ in 0..UNREADABLE_RETRIES {
        if !info.as_ref().is_some_and(|i| i.pid() == 0) {
            break;
        }
        std::thread::sleep(UNREADABLE_RETRY_GAP);
        info = lockfile::status()?;
    }
    Ok(info)
}

/// Stop an in-scope holder: the cooperative stop, or with `hard` the
/// all-or-nothing SIGKILL.
///
/// Every recorded PID was written in the HOLDER's PID namespace, which may
/// not be ours (a sandboxed holder writes pid=2 - kthreadd here), and any
/// PID can be recycled. So each signal target is authenticated first: its
/// recorded starttime token must match `/proc/{pid}/stat` in this namespace
/// under the same boot id, and a pidfd is opened and re-verified before
/// signalling (`pidfd_send_signal` then cannot be redirected by recycling).
/// Verification is all-or-nothing BEFORE the first signal: killing one
/// verified target and then discovering another is unverifiable would leave
/// a partially destroyed workload. A recorded child or mock with positive
/// evidence that its generation is gone is skipped rather than refused (see
/// `provably_gone`); a merely unverifiable one still refuses. Delivery itself is not transactional - a
/// target can exit naturally after preflight.
fn stop_holder(
    console: &ConsoleSession,
    info: &lockfile::LockInfo,
    hard: bool,
) -> Result<(), DevError> {
    if !hard {
        return kill_graceful(console, info);
    }

    // Hard kill signals by number, so every recorded PID must mean the same
    // thing here as it did to the holder.
    if !info.identity.host.shares_namespace() {
        return Err(refuse_kill(
            "cannot verify the holder shares this PID and time namespace; `brokkr kill` \
             without --hard asks it to stop over its control socket, or stop the session that owns \
             it",
        ));
    }
    hard_kill(console, info)
}

/// The cooperative stop. The control socket first: the holder validates the
/// request against its live acquisition and stops itself, so this works
/// across PID namespaces and cannot reach a later holder.
fn kill_graceful(console: &ConsoleSession, info: &lockfile::LockInfo) -> Result<(), DevError> {
    use crate::lock_service::Reply;
    let label = holder_stop_label(info);
    let unanswered = if let Some(id) = &info.acq_id {
        match crate::lock_service::request_stop(id) {
            Reply::Accepted { signal_error: None } => {
                console.lock_msg(&format!("stop accepted, cleanup in progress: {label}"));
                return Ok(());
            }
            Reply::Accepted {
                signal_error: Some(e),
            } => {
                console.warn(&format!(
                    "stop committed, but the holder's SIGTERM to itself failed ({e}): {label}"
                ));
                return Ok(());
            }
            Reply::Gone => {
                console.lock_msg(&format!("the holder already released the lock: {label}"));
                return Ok(());
            }
            Reply::Unconfirmed(why) => return stop_unconfirmed(console, info, &label, &why),
            Reply::Busy | Reply::Status(_) => "the holder gave an unexpected answer".to_owned(),
            Reply::InvalidStatus(why) => why,
            Reply::NoAnswer(why) => why,
        }
    } else {
        "the holder records no control socket".to_owned()
    };
    // No answer (no socket, or a stopped holder): the direct path,
    // only where the recorded PID means the same thing here.
    if !info.identity.host.shares_namespace() {
        return Err(refuse_kill(&format!(
            "{unanswered}, and the holder runs in a PID or time namespace this process cannot \
             verify"
        )));
    }
    let delivery = {
        let Some(stop) = claim_stop(console, info)? else {
            return Ok(());
        };
        stop.holder.process.send_signal(libc::SIGTERM)
    };
    match delivery {
        Ok(true) => console.lock_msg(&format!(
            "SIGTERM sent to brokkr PID {}, cleanup in progress: {label}",
            info.pid(),
        )),
        Ok(false) => console.lock_msg(&format!(
            "brokkr PID {} exited before the signal arrived: {label}",
            info.pid(),
        )),
        Err(e) => {
            return Err(DevError::Lock(LockError::from(format!(
                "SIGTERM to brokkr PID {} failed: {e}",
                info.pid()
            ))));
        }
    }
    Ok(())
}

struct ClaimedStop {
    _permit: Permit,
    info: lockfile::LockInfo,
    holder: KillTarget,
}

/// Pin the acquisition before opening signal targets. Service retirement
/// takes the same exclusion before the holder can leave this acquisition.
/// The fresh record must still name the scope and generation selected by
/// the caller. Use its current set of tracked children for preflight.
fn claim_stop(
    console: &ConsoleSession,
    info: &lockfile::LockInfo,
) -> Result<Option<ClaimedStop>, DevError> {
    let id = info
        .acq_id
        .as_ref()
        .ok_or_else(|| refuse_kill("the holder records no acquisition ID"))?;
    let state = lockfile::layout()?.directory(false)?;
    let permit = Permit::claim(&state, id);
    let current = lockfile::status()?;
    if lockfile::confirms_release(current.as_ref(), Some(id)) {
        drop(permit);
        console.lock_msg(&format!(
            "the holder already released the lock: {}",
            holder_stop_label(info)
        ));
        return Ok(None);
    }
    let permit = permit
        .map_err(|error| {
            refuse_kill(&format!(
                "cannot claim acquisition {} for a direct stop ({error})",
                id.as_str()
            ))
        })?
        .ok_or_else(|| refuse_kill("the holder's termination file has no live owner"))?;
    let current = current
        .filter(|current| {
            current.acq_id.as_ref() == Some(id)
                && current.process_identity() == info.process_identity()
                && current.identity.scope == info.identity.scope
        })
        .ok_or_else(|| refuse_kill("the acquisition could not be confirmed after claiming it"))?;
    let holder = preflight_holder(&current).map_err(|why| refuse_kill(&why))?;
    // The permit blocks retirement, but the holder can still die. Confirm
    // its ownership after opening the pidfd so a PID reused during preflight
    // cannot replace it.
    let active = permit.owner_is_active().map_err(|error| {
        refuse_kill(&format!(
            "cannot recheck the holder's termination file ({error})"
        ))
    })?;
    if !active {
        return Err(refuse_kill("the holder exited during preflight"));
    }
    Ok(Some(ClaimedStop {
        _permit: permit,
        info: current,
        holder,
    }))
}

/// A `stop` reached the holder but no answer came back, so it may well have
/// been committed - a holder killed by its own `SIGTERM` before it could
/// answer looks exactly like this. No numeric `SIGTERM` follows: against a
/// holder already handling the first one, a second escalates to the default
/// action. Watch the lock instead and report what it shows.
fn stop_unconfirmed(
    console: &ConsoleSession,
    info: &lockfile::LockInfo,
    label: &str,
    why: &str,
) -> Result<(), DevError> {
    let previous = info.acq_id.as_ref();
    let deadline = std::time::Instant::now() + RELEASE_WAIT;
    loop {
        let released =
            lockfile::status().is_ok_and(|now| lockfile::confirms_release(now.as_ref(), previous));
        if released {
            console.lock_msg(&format!(
                "stop delivered, and the holder released the lock without confirming ({why}): {label}"
            ));
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(DevError::Lock(LockError::from(format!(
                "stop delivered but not confirmed ({why}). Could not confirm that the holder \
                 released the lock within {}. Check `brokkr lock`. No signal was sent from here",
                output::format_duration(RELEASE_WAIT)
            ))));
        }
        std::thread::sleep(RELEASE_POLL);
    }
}

/// SIGSTOP the holder, SIGKILL its recorded children, everything beneath it,
/// then the holder. Callers have checked `ProcessScope::shares_namespace`.
fn hard_kill(console: &ConsoleSession, info: &lockfile::LockInfo) -> Result<(), DevError> {
    let Some(stop) = claim_stop(console, info)? else {
        return Ok(());
    };
    // Preflight every advertised target: verify identity, open and retain a
    // pidfd (pinning the process generation for the whole operation, PG
    // leaders included), re-verify. Any failure refuses the whole hard kill
    // with no signal sent - except a recorded child or mock that is provably
    // gone (see `provably_gone`), which is skipped: a wedged holder keeps a
    // slot whose process has exited, and refusing on it would leave exactly
    // the holder `--hard` exists for unkillable.
    let mut report = HardKillReport::default();
    let (targets, leaderless) = preflight_recorded(&stop.info, &mut report.messages)?;
    let roots: HashSet<_> = std::iter::once(stop.holder.pid)
        .chain(targets.iter().map(|target| target.pid))
        .collect();
    // Only a target leading its own group gets a group signal. The holder is
    // signalled alone, so sharing its group does not endanger the caller.
    let groups: HashSet<_> = targets
        .iter()
        .filter(|target| target.group.is_some())
        .map(|target| target.pid)
        .collect();
    preflight_executor(
        &roots,
        &groups,
        std::process::id(),
        crate::process::ProcStat::read,
    )?;
    hard_kill_signal(&stop, &targets, leaderless, &mut report);
    // Output can block. Release the acquisition before printing anything.
    drop(stop);
    for detail in report.details {
        console.detail(&detail);
    }
    for message in report.messages {
        console.lock_msg(&message);
    }
    if report.failures.is_empty() {
        Ok(())
    } else {
        Err(DevError::Lock(LockError::from(format!(
            "the hard kill encountered errors:\n{}",
            report.failures.join("\n")
        ))))
    }
}

#[derive(Default)]
struct HardKillReport {
    messages: Vec<String>,
    details: Vec<String>,
    failures: Vec<String>,
}

/// A recorded process (role, pid, start) whose group may outlive it.
type Leaderless = (&'static str, u32, crate::process::StartTicks);

/// Preflights every recorded child and mock, returning the live targets and
/// the recorded processes whose group may still have members.
fn preflight_recorded(
    info: &lockfile::LockInfo,
    messages: &mut Vec<String>,
) -> Result<(Vec<KillTarget>, Vec<Leaderless>), DevError> {
    let recorded = info
        .children
        .iter()
        .map(|process| ("child", *process))
        .chain(info.mocks.iter().map(|process| ("mock", *process)));
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    // Recorded processes whose own generation is gone (or goes before its
    // signal lands): a group they led may still have live members, which
    // only `kill_leaderless_groups` reaches once they leave brokkr's tree.
    let mut leaderless = Vec::new();
    for (role, process) in recorded {
        let pid = process.pid.get();
        if provably_gone(info, process) {
            skipped.push((role, pid));
            if let Some(start) = process.start {
                leaderless.push((role, pid, start));
            }
            continue;
        }
        let (identity, boot) = process
            .identity()
            .zip(info.identity.host.boot.as_ref())
            .ok_or_else(|| {
                refuse_kill(&format!(
                    "{role} PID {pid}: identity could not be verified from this namespace"
                ))
            })?;
        targets
            .push(preflight_identity(role, pid, identity, boot).map_err(|why| refuse_kill(&why))?);
    }
    for (role, pid) in skipped {
        messages.push(format!(
            "{role} PID {pid}: recorded process is gone (exited or PID reused); skipped"
        ));
    }
    Ok((targets, leaderless))
}

/// The executor must survive until it kills the frozen holder. The one signal
/// it could not outlive is a target group's, so its own group must be
/// readable and outside `groups`. Every other signal goes to one verified
/// process, and the sweeps leave the executor out ([`hard_kill_census`],
/// [`kill_leaderless_groups`]).
///
/// A caller found beneath a target is refused as well, since the stop would
/// kill the shell or job it reports to. An ancestry that stays unreadable
/// does not refuse: `hidepid` hides other users' ancestors for good, and the
/// executor survives wherever it sits.
fn preflight_executor(
    roots: &HashSet<u32>,
    groups: &HashSet<u32>,
    caller: u32,
    read: impl Fn(crate::process::Pid) -> std::io::Result<crate::process::ProcStat>,
) -> Result<(), DevError> {
    let caller = crate::process::Pid::new(caller)
        .ok_or_else(|| refuse_caller("cannot verify the caller's process group"))?;
    let row = read(caller).map_err(|error| {
        refuse_caller(&format!(
            "cannot verify the caller's process group: {error}"
        ))
    })?;
    if row
        .group()
        .is_some_and(|group| groups.contains(&group.get()))
    {
        return Err(refuse_caller("caller shares a hard stop target group"));
    }
    // A parent that exits during a walk breaks that walk only: the next one
    // reads the caller's new parent.
    for _ in 0..EXECUTOR_WALKS {
        match beneath(roots, caller, &read) {
            Some(true) => return Err(refuse_caller("caller is in the hard stop tree")),
            Some(false) => return Ok(()),
            None => {}
        }
    }
    Ok(())
}

/// Whether `pid` or one of its ancestors is in `roots`. `None` when a row on
/// the way cannot be read, or PID reuse made the chain loop.
fn beneath(
    roots: &HashSet<u32>,
    pid: crate::process::Pid,
    read: impl Fn(crate::process::Pid) -> std::io::Result<crate::process::ProcStat>,
) -> Option<bool> {
    let mut next = Some(pid);
    let mut seen = HashSet::new();
    while let Some(pid) = next {
        if roots.contains(&pid.get()) {
            return Some(true);
        }
        if !seen.insert(pid.get()) {
            return None;
        }
        next = read(pid).ok()?.parent();
    }
    Some(false)
}

fn hard_kill_signal(
    stop: &ClaimedStop,
    targets: &[KillTarget],
    mut leaderless: Vec<Leaderless>,
    report: &mut HardKillReport,
) {
    let info = &stop.info;
    let holder = &stop.holder;
    report
        .messages
        .push(format!("hard stop target: {}", holder_stop_label(info)));
    // Freeze brokkr first, so it cannot start anything new (the next sweep,
    // a respawned mock) while its tree is being taken down.
    // Keep failures for the final report after every target has been tried.
    let failed = &mut report.failures;
    match holder.process.send_signal(libc::SIGSTOP) {
        Err(e) => {
            failed.push(format!("SIGSTOP brokkr PID {}: {e}", info.pid()));
        }
        Ok(true) if !await_stopped(holder) => {
            failed.push(format!(
                "SIGSTOP brokkr PID {}: could not confirm all tasks stopped within {}",
                info.pid(),
                output::format_duration(TASK_STOP_WAIT)
            ));
        }
        Ok(_) => {}
    }
    // Capture the whole tree before killing any recorded child. Those
    // signals can reparent a descendant that left its parent's group.
    let mut known = HashSet::new();
    let initial = hard_kill_census(holder, &mut known, failed, &mut report.messages);
    let recorded: HashSet<_> = targets
        .iter()
        .map(|target| target.process.identity())
        .collect();
    let mut retained = Vec::with_capacity(initial.len());
    let mut unrecorded_leaders = Vec::new();
    for row in initial {
        if row.leads_group && !recorded.contains(&row.identity) {
            unrecorded_leaders.push(("child", row.identity.pid().get(), row.identity.start()));
        }
        retained.push(row.identity);
    }

    // Kill children first, then brokkr - otherwise there's a brief window
    // where brokkr is dead but the tool it was measuring is still alive
    // (and anyone peeking at `brokkr lock` sees stale state pointing at a
    // live child with no owner).
    for target in targets {
        let group_sent = kill_recorded_target(
            target.role,
            target.pid,
            target
                .group
                .map(|_| target.process.signal_group(libc::SIGKILL)),
            || target.process.send_signal(libc::SIGKILL),
            &mut report.messages,
            failed,
        );
        // Undelivered, or delivered to the leader alone (its pgid lookup was
        // lost, or it leads no group): either way no group signal went out,
        // so the member sweep covers its group once it is gone. A process
        // that led no group leaves no members carrying its pid as pgid.
        if !group_sent {
            leaderless.push((target.role, target.pid, target.process.identity().start()));
        }
    }
    // Then everything else beneath brokkr. The recorded child is only the
    // process brokkr published: a test binary under cargo, a rustc under a
    // build, or a parallel lane's binaries are recorded nowhere, and a parent-
    // death signal reaches only a direct child. Keep both fresh sweeps for
    // later forks and include descendants that reparented after the first
    // census. A process that escaped before a census saw it needs separate
    // ownership evidence, such as the group sweep below.
    let first_census = hard_kill_census(holder, &mut known, failed, &mut report.messages);
    let still_beneath: HashSet<_> = first_census.iter().map(|row| row.identity).collect();
    retained.retain(|identity| !still_beneath.contains(identity));
    retained.extend(first_census.into_iter().map(|row| row.identity));
    let mut swept = hard_kill_descendants(retained, failed);
    let second_census = hard_kill_census(holder, &mut known, failed, &mut report.messages);
    swept += hard_kill_descendants(second_census.into_iter().map(|row| row.identity), failed);
    if swept > 0 {
        report.messages.push(format!(
            "SIGKILL sent to {} beneath brokkr",
            output::count(swept, "process")
        ));
    }
    leaderless.extend(unrecorded_leaders);
    // Give all known leaders both descendant passes to stop them before
    // looking for reparented members. Both member scans cover every group.
    kill_leaderless_groups(info, leaderless, report);
    report_kill_delivery(
        &format!("SIGKILL brokkr PID {}", info.pid()),
        &holder.process.send_signal(libc::SIGKILL),
        &mut report.messages,
        &mut report.failures,
    );
    // With -C even the caller's shell can be outside the path display anchor.
    report.messages.push(output::with_absolute_paths(|| {
        format!(
            "to clean up scratch, run `brokkr clean` from the holder's root ({})",
            output::path(&info.identity.scope.root)
        )
    }));
}

/// The holder's descendants, less this process: a caller whose ancestry could
/// not be read must still outlive the holder it froze. `known` gathers every
/// process placed in the tree, for the later censuses to rely on.
///
/// Only a gap that could hide part of the tree is a failure. Another user's
/// unreadable row is said once, whichever censuses met it.
fn hard_kill_census(
    holder: &KillTarget,
    known: &mut HashSet<crate::process::ProcIdentity>,
    failed: &mut Vec<String>,
    messages: &mut Vec<String>,
) -> Vec<crate::shutdown::Descendant> {
    match pinned_descendants(&holder.process, known) {
        Ok(census) => {
            if let Some(gap) = census.incomplete {
                failed.push(format!(
                    "incomplete descendant scan of brokkr PID {}: {gap}",
                    holder.pid
                ));
            }
            if let Some(gap) = census.foreign {
                let note = format!("the descendant scan passed over another user's process: {gap}");
                if !messages.contains(&note) {
                    messages.push(note);
                }
            }
            let mut targets = census.targets;
            targets.retain(|row| row.identity.pid().get() != std::process::id());
            known.extend(targets.iter().map(|row| row.identity));
            targets
        }
        Err(error) => {
            failed.push(format!(
                "scan descendants of brokkr PID {}: {error}",
                holder.pid
            ));
            Vec::new()
        }
    }
}

/// A census joins parent links by PID. Discard it if the pinned root exits
/// during the walk, when its number could start naming another parent.
fn pinned_descendants(
    root: &crate::process::VerifiedProcess,
    known: &HashSet<crate::process::ProcIdentity>,
) -> std::io::Result<crate::shutdown::Census> {
    if root.has_exited()? {
        return Ok(crate::shutdown::Census::default());
    }
    let census = crate::shutdown::descendants(root.identity(), known)?;
    if root.has_exited()? {
        return Ok(crate::shutdown::Census::default());
    }
    Ok(census)
}

fn hard_kill_descendants(
    targets: impl IntoIterator<Item = crate::process::ProcIdentity>,
    failed: &mut Vec<String>,
) -> usize {
    crate::shutdown::signal_descendants(targets, |identity, error| {
        failed.push(format!(
            "SIGKILL descendant PID {}: {error}",
            identity.pid().get()
        ));
    })
}

/// Wait until `/proc` shows every thread of the holder
/// stopped, so the descendant reads that follow see a tree brokkr no longer
/// adds to: the leader can show stopped before its other threads finish the
/// group stop. A different process identity means the holder exited.
/// An unreadable scan can be retried until the deadline.
fn await_stopped(holder: &KillTarget) -> bool {
    let identity = holder.process.identity();
    let deadline = std::time::Instant::now() + TASK_STOP_WAIT;
    loop {
        match crate::process::ProcStat::read(identity.pid()) {
            Ok(stat) if stat.identity() != identity => return true,
            Ok(_) if all_tasks_stopped(identity.pid().get()) => return true,
            _ => {}
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(TASK_STOP_POLL);
    }
}

/// Whether every task of `pid` reads as stopped (`T` or `t`). An empty scan, or a
/// task or directory entry that cannot be read, is not a confirmed stop.
fn all_tasks_stopped(pid: u32) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    let mut seen = false;
    let all = tasks.into_iter().all(|task| {
        seen = true;
        let Ok(task) = task else { return false };
        crate::process::ProcStat::read_path(task.path().join("stat"))
            .is_ok_and(|stat| is_stopped_state(stat.state()))
    });
    seen && all
}

fn is_stopped_state(state: char) -> bool {
    matches!(state, 'T' | 't')
}

/// The all-or-nothing refusal: name the unverifiable target and state that
/// nothing was signalled.
fn refuse_kill(why: &str) -> DevError {
    DevError::Lock(LockError::from(format!(
        "{why} - lock holder and child process identities must all verify from this PID/time namespace before killing; no signals were sent"
    )))
}

/// The refusal for where the kill itself runs, which no identity check fixes.
fn refuse_caller(why: &str) -> DevError {
    DevError::Lock(LockError::from(format!(
        "{why} - run `brokkr kill --hard` from a separate terminal outside the job, or use \
         `brokkr kill`; no signals were sent"
    )))
}

/// A signal target that passed preflight: identity verified, pidfd held
/// (pinning the process generation until we signal), PG-leadership known.
struct KillTarget {
    role: &'static str,
    pid: u32,
    process: crate::process::VerifiedProcess,
    /// `getpgid(pid) == pid` for a tracked child: spawns that called
    /// `process_group(0)` become their own PG leader and a group signal
    /// sweeps the whole group.
    /// An inherited group may include brokkr, so non-leaders get a
    /// single-process signal. The holder gets a single-process signal so
    /// its SIGTERM handler can shut the workload down cooperatively.
    group: Option<ProcessGroup>,
}

/// Preflight the brokkr holder. Same authentication as any target, but the
/// holder is always signalled through its pidfd alone, never as a process
/// group.
fn preflight_holder(info: &lockfile::LockInfo) -> Result<KillTarget, String> {
    let identity = info.process_identity().ok_or_else(|| {
        format!(
            "brokkr PID {}: identity could not be verified from this namespace",
            info.pid()
        )
    })?;
    let boot = info.identity.host.boot.as_ref().ok_or_else(|| {
        format!(
            "brokkr PID {}: identity could not be verified from this namespace",
            info.pid()
        )
    })?;
    let mut holder = preflight_identity("brokkr", info.pid(), identity, boot)?;
    holder.group = None;
    Ok(holder)
}

/// Whether a recorded child or mock is provably no longer the process brokkr
/// recorded, so `--hard` may skip it instead of refusing. Needs the holder's
/// namespace tokens (a matching holder pid and starttime is no namespace
/// proof, and callers refuse a record without the tokens), the
/// recorded boot to be this kernel's, a parseable starttime, and positive
/// evidence from `process::generation` - never a bare missing `/proc` entry,
/// which `hidepid` produces for live processes. Callers have verified the
/// holder and checked `ProcessScope::shares_namespace`.
fn provably_gone(info: &lockfile::LockInfo, process: RecordedProcess) -> bool {
    let Some(scope) = info.identity.host.complete() else {
        return false;
    };
    if crate::process::local_boot_id().as_ref() != Some(scope.boot()) {
        return false;
    }
    process.identity().is_some_and(|identity| {
        crate::process::generation(identity) == crate::process::Generation::Gone
    })
}

/// SIGKILL surviving members of candidate groups after descendant cleanup.
/// Reparented members may be outside the holder's tree, and a leader that
/// has exited cannot anchor a numeric group signal.
///
/// No group signal is sent. The pgid number stays allocated while any member
/// lives, but once every member has exited it can be reused by an unrelated
/// group, and nothing about the group itself tells the two apart. So each
/// member is judged and signalled alone: it must be in group `pgid`, have
/// started no earlier than the recorded leader, and carry this acquisition's
/// launch cohort in `BROKKR_EXEC` - a 128-bit random id every process spawned
/// under the hold inherits, which a stranger's group cannot hold by accident.
/// The member is then pinned to a pidfd under the recorded boot and its group
/// re-read before the signal, so PID reuse during the walk cannot redirect
/// it. Two sweeps can catch a member forked during the first walk.
fn kill_leaderless_groups(
    info: &lockfile::LockInfo,
    candidates: Vec<Leaderless>,
    report: &mut HardKillReport,
) {
    use crate::process::ProcTable;

    if info.acq_id.is_none() || candidates.is_empty() {
        return;
    }
    let Some(boot) = info.identity.host.boot.as_ref() else {
        return;
    };
    let mut groups = BTreeMap::new();
    for (role, pgid, start) in candidates {
        let group = groups.entry(pgid).or_insert((role, start, 0usize));
        // If a PGID occurs twice, a member eligible under either row must
        // still be considered. Neither row substitutes for the launch token.
        if start < group.1 {
            *group = (role, start, 0);
        }
    }
    let exclude = [info.pid(), std::process::id()];
    for pass in 1..=2 {
        let table = match ProcTable::snapshot() {
            Ok(table) => table,
            Err(error) => {
                report
                    .failures
                    .push(format!("scan leaderless groups (pass {pass}): {error}"));
                continue;
            }
        };
        if let Some(reason) = table.incomplete() {
            // An unreadable unrelated row is common with filtered procfs.
            // Positive member evidence remains usable for this pass.
            report
                .details
                .push(format!("scan leaderless groups (pass {pass}): {reason}"));
        }
        for (pid, row) in table.iter() {
            let Some(pgid) = row.group().map(crate::process::Pid::get) else {
                continue;
            };
            let Some((role, leader_start, killed)) = groups.get_mut(&pgid) else {
                continue;
            };
            if exclude.contains(&pid.get()) || row.start() < *leader_start {
                continue;
            }
            match kill_leaderless_member(row, pgid, *leader_start, info.acq(), boot) {
                Ok(true) => *killed += 1,
                Ok(false) => {}
                Err(error) => report.failures.push(format!(
                    "SIGKILL {role} PG {pgid} member PID {}: {error}",
                    pid.get()
                )),
            }
        }
    }
    for (pgid, (role, _, killed)) in groups {
        if killed > 0 {
            report.messages.push(format!(
                "SIGKILL sent to {} left in {role} PG {pgid}",
                output::count(killed, "process")
            ));
        }
    }
}

fn kill_leaderless_member(
    row: &crate::process::ProcStat,
    pgid: u32,
    leader_start: crate::process::StartTicks,
    acquisition: &str,
    boot: &crate::process::BootId,
) -> Result<bool, String> {
    use crate::process::{Generation, PidfdRefusal, ProcStat, VerifiedProcess};

    let pid = row.identity().pid();
    if !lockfile::collector::carries_acquisition(pid.get(), acquisition) {
        return Ok(false);
    }
    let member = match VerifiedProcess::open(row.identity(), Some(boot)) {
        Ok(member) => member,
        Err(PidfdRefusal::OpenFailed(libc::ESRCH)) => return Ok(false),
        Err(error) => {
            if crate::process::generation(row.identity()) == Generation::Gone {
                return Ok(false);
            }
            return Err(error.to_string());
        }
    };
    match ProcStat::read(pid) {
        Ok(now)
            if now.identity() == row.identity()
                && in_leaderless_group(&now, pgid, leader_start) =>
        {
            member
                .send_signal(libc::SIGKILL)
                .map_err(|error| error.to_string())
        }
        Err(error) if !ProcStat::is_missing(&error) => {
            Err(format!("recheck group membership: {error}"))
        }
        _ => Ok(false),
    }
}

/// Whether a process row could be a member of the group a recorded leader
/// (`pgid`, started at `leader_start`) created: in that group, and started no
/// earlier than the leader. Necessary, never sufficient - a reused pgid passes
/// too, which is what the acquisition's launch token rules out.
fn in_leaderless_group(
    row: &crate::process::ProcStat,
    pgid: u32,
    leader_start: crate::process::StartTicks,
) -> bool {
    row.group().map(crate::process::Pid::get) == Some(pgid) && row.start() >= leader_start
}

fn preflight_identity(
    role: &'static str,
    pid: u32,
    identity: crate::process::ProcIdentity,
    boot: &crate::process::BootId,
) -> Result<KillTarget, String> {
    let process =
        crate::process::VerifiedProcess::open(identity, Some(boot)).map_err(|r| match r {
            crate::process::PidfdRefusal::Unverified => {
                format!("{role} PID {pid}: identity could not be verified from this namespace")
            }
            crate::process::PidfdRefusal::OpenFailed(errno) => {
                let error = std::io::Error::from_raw_os_error(errno);
                format!("{role} PID {pid}: could not open a pidfd ({error})")
            }
            crate::process::PidfdRefusal::IdentityChanged => {
                format!("{role} PID {pid}: process changed identity during verification")
            }
        })?;
    let group = ProcessGroup::new(pid).filter(ProcessGroup::is_leader);
    Ok(KillTarget {
        role,
        pid,
        process,
        group,
    })
}

/// Kill a verified process or its group. When group delivery fails, the
/// separate member sweep supplies acquisition evidence for each target.
/// A numeric group send could reach a reused PGID after a generation check.
fn kill_recorded_target(
    role: &str,
    pid: u32,
    group: Option<Result<GroupDelivery, libc::c_int>>,
    send_pid: impl FnOnce() -> std::io::Result<bool>,
    messages: &mut Vec<String>,
    failed: &mut Vec<String>,
) -> bool {
    let group_label = format!("SIGKILL {role} PG {pid}");
    match group {
        Some(Ok(GroupDelivery::Sent)) => {
            report_kill_delivery(&group_label, &Ok(true), messages, failed);
            return true;
        }
        Some(Err(errno)) => report_kill_delivery(
            &group_label,
            &Err(std::io::Error::from_raw_os_error(errno)),
            messages,
            failed,
        ),
        Some(Ok(GroupDelivery::Gone | GroupDelivery::Unavailable)) | None => {}
    }
    report_kill_delivery(
        &format!("SIGKILL {role} PID {pid}"),
        &send_pid(),
        messages,
        failed,
    );
    false
}

fn report_kill_delivery(
    label: &str,
    result: &std::io::Result<bool>,
    messages: &mut Vec<String>,
    failed: &mut Vec<String>,
) {
    match result {
        Ok(true) => messages.push(format!("{label}: sent")),
        Ok(false) => messages.push(format!("{label}: not running")),
        Err(e) => failed.push(format!("{label}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, KillScope, Scope, wait_duration};
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    #[test]
    fn wait_duration_distinguishes_zero_from_a_clock_set_back() {
        let now = UNIX_EPOCH + Duration::from_secs(10);
        assert_eq!(wait_duration(9_000, now), Some(Duration::from_secs(1)));
        assert_eq!(wait_duration(10_000, now), Some(Duration::ZERO));
        assert_eq!(wait_duration(10_001, now), None);
        let before = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(wait_duration(1, before), None);
        assert_eq!(wait_duration(-2_000, before), Some(Duration::from_secs(1)));
    }

    /// A lock whose holder cannot be read must not read as free, and an
    /// unreadable waiter still counts.
    #[test]
    fn the_json_report_keeps_unreadable_records_apart_from_absent_ones() {
        use super::{lock_json, lockfile};
        let free = lock_json(None, None, &[], UNIX_EPOCH);
        assert_eq!(free["state"], "free");
        assert!(free["holder"].is_null());

        let unreadable = lockfile::LockInfo::default();
        let entry = lockfile::queue::Entry {
            token: brokkr_lock::RunToken::parse("0123456789abcdef0123456789abcdef")
                .unwrap_or_else(|| panic!("a well-formed token")),
            standing: lockfile::queue::Standing::Waiting,
            shares: false,
            record: Err("unreadable".into()),
        };
        let held = lock_json(Some(&unreadable), None, &[entry], UNIX_EPOCH);
        assert_eq!(held["state"], "held");
        assert!(held["holder"].is_null());
        assert_eq!(held["queue"][0]["cancelled"], false);
        assert!(held["queue"][0]["waiter"].is_null());
    }

    #[test]
    fn the_queue_summary_counts_commands_per_project() {
        use super::{lockfile, queue_summary};
        use lockfile::queue::Standing::{Cancelling, Waiting};
        let entry = |standing, project: Option<&str>, joined_ms| lockfile::queue::Entry {
            token: brokkr_lock::RunToken::parse("0123456789abcdef0123456789abcdef")
                .unwrap_or_else(|| panic!("a well-formed token")),
            standing,
            shares: false,
            record: Ok(lockfile::queue::WaiterRecord {
                identity: super::Identity {
                    scope: Scope::new(project, Path::new("/a")),
                    ..super::Identity::default()
                },
                joined_ms,
                share: None,
            }),
        };
        let now = UNIX_EPOCH + Duration::from_secs(100);
        let mut entries = vec![
            entry(Waiting, Some("bifrost"), 90_000),
            entry(Waiting, Some("straumr"), 40_000),
            entry(Waiting, Some("straumr"), 95_000),
            entry(Waiting, None, 95_000),
        ];
        assert_eq!(
            queue_summary(&entries, now),
            [
                "queue: 4, longest wait 1m00s",
                "  straumr 2, (no brokkr.toml) 1, bifrost 1"
            ]
        );

        // Neither a cancelled wait nor an unreadable record is timed.
        entries.truncate(1);
        entries.push(entry(Cancelling, Some("bifrost"), 0));
        entries.push(lockfile::queue::Entry {
            record: Err("unreadable".into()),
            ..entry(Waiting, None, 0)
        });
        assert_eq!(
            queue_summary(&entries, now),
            ["queue: 3 (1 cancelled), longest wait 10.0s", "  bifrost 2"]
        );
    }

    #[test]
    fn only_the_summary_cuts_a_long_line() {
        use super::View;
        let long = "x".repeat(300);
        for (full, width, length) in [
            (false, None, super::BRIEF_LINE),
            (false, Some(40), 40),
            (false, Some(500), super::BRIEF_LINE),
            (true, Some(40), 300),
        ] {
            assert_eq!(View { full, width }.line(&long).len(), length);
        }
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn a_waiter_with_unknown_namespaces_has_no_local_pid() {
        let identity = super::Identity {
            process: Some(super::RecordedProcess {
                pid: crate::process::Pid::new(42).expect("positive PID"),
                start: Some(crate::process::StartTicks::new(1)),
            }),
            ..super::Identity::default()
        };
        assert_eq!(super::waiter_pid(&identity), None);
    }

    #[test]
    fn roots_are_shown_only_when_projects_do_not_settle_them() {
        use super::roots_differ;
        let scope = |project, root| Scope::new(project, Path::new(root));
        let a = scope(Some("a"), "/a");
        assert!(!roots_differ([&a, &scope(Some("b"), "/b"), &a]));
        assert!(roots_differ([&a, &scope(Some("a"), "/other")]));
        assert!(roots_differ([&a, &scope(None, "/c")]));
    }

    #[test]
    fn signal_and_trace_stops_both_count_as_stopped() {
        assert!(super::is_stopped_state('T'));
        assert!(super::is_stopped_state('t'));
        assert!(!super::is_stopped_state('D'));
        assert!(!super::is_stopped_state('R'));
    }

    /// A project scope is the key alone, across roots; an unconfigured scope
    /// is its root alone; neither takes the other's commands, even where an
    /// unconfigured command and a configured one share a root or the key is
    /// the empty string.
    #[test]
    fn a_scope_takes_its_own_commands_only() {
        use std::os::unix::ffi::OsStrExt as _;
        let target = |project, root| Scope::new(project, Path::new(root));
        let project = KillScope::Project("nidhogg".into());
        assert!(project.covers(&target(Some("nidhogg"), "/a")));
        assert!(project.covers(&target(Some("nidhogg"), "/worktree")));
        assert!(!project.covers(&target(Some("pbfhogg"), "/a")));
        assert!(!project.covers(&target(None, "/a")));

        let unconfigured = KillScope::Unconfigured("/a".into());
        assert!(unconfigured.covers(&target(None, "/a")));
        assert!(!unconfigured.covers(&target(None, "/b")));
        assert!(!unconfigured.covers(&target(Some(""), "/a")));

        assert!(!KillScope::Project(String::new()).covers(&target(None, "/a")));
        assert!(KillScope::All.covers(&target(None, "/b")));
        let first = Path::new(std::ffi::OsStr::from_bytes(b"/root/\xff"));
        let second = Path::new(std::ffi::OsStr::from_bytes(b"/root/\xfe"));
        assert!(KillScope::Unconfigured(first.into()).covers(&Scope::new(None, first)));
        assert!(!KillScope::Unconfigured(first.into()).covers(&Scope::new(None, second)));
    }

    /// Holder 10 and group-leading child 20. PID 25 is a child of the holder
    /// and PID 40 has no readable row.
    #[test]
    fn hard_stop_refuses_a_caller_it_would_take_down() {
        let roots = super::HashSet::from([10, 20]);
        let groups = super::HashSet::from([20]);
        for (caller, group, parent, allowed) in [
            (20, 20, 1, false),
            (30, 20, 1, false),
            (30, 30, 25, false),
            (30, 30, 1, true),
            // The holder's group gets no signal.
            (30, 10, 1, true),
            // An ancestor hidden for good.
            (30, 30, 40, true),
            (30, 20, 40, false),
        ] {
            let result = super::preflight_executor(&roots, &groups, caller, |pid| {
                let ppid = match pid.get() {
                    30 => parent,
                    25 => 10,
                    40 => return Err(std::io::Error::from_raw_os_error(libc::ENOENT)),
                    _ => 0,
                };
                Ok(row(pid.get(), ppid, group, 1))
            });
            assert_eq!(result.is_ok(), allowed, "{caller} {group} {parent}");
        }
    }

    /// The first walk loses PID 40 to an exit. The second sees where the
    /// caller was reparented.
    #[test]
    fn a_parent_exiting_mid_walk_is_walked_again() {
        let roots = super::HashSet::from([10]);
        for (adopter, allowed) in [(1, true), (10, false)] {
            let gone = std::cell::Cell::new(false);
            let result = super::preflight_executor(&roots, &super::HashSet::new(), 30, |pid| {
                let ppid = match pid.get() {
                    30 if gone.get() => adopter,
                    30 => 40,
                    40 => {
                        gone.set(true);
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    _ => 0,
                };
                Ok(row(pid.get(), ppid, 30, 1))
            });
            assert_eq!(result.is_ok(), allowed);
        }
    }

    #[test]
    fn group_errors_survive_successful_leader_fallback() {
        for group in [Err(libc::EPERM), Ok(super::GroupDelivery::Unavailable)] {
            let mut report = super::HardKillReport::default();
            assert!(!super::kill_recorded_target(
                "child",
                20,
                Some(group),
                || Ok(true),
                &mut report.messages,
                &mut report.failures,
            ));
            assert_eq!(report.messages, ["SIGKILL child PID 20: sent"]);
            assert_eq!(report.failures.len(), usize::from(group.is_err()));
            if let Some(error) = report.failures.first() {
                assert!(error.starts_with("SIGKILL child PG 20: "));
            }
        }
    }

    /// A stat row for `pid` under `ppid`, in group `pgrp`, started at `start`
    /// ticks.
    #[allow(clippy::expect_used)]
    fn row(pid: u32, ppid: u32, pgrp: u32, start: u64) -> crate::process::ProcStat {
        crate::process::ProcStat::parse(&format!(
            "{pid} (cmd) S {ppid} {pgrp} {pgrp} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0"
        ))
        .expect("synthetic stat row parses")
    }

    /// A leaderless group's candidate is in the recorded pgid and started
    /// no earlier than the recorded leader; anything else is out.
    #[test]
    fn a_leaderless_member_is_in_the_group_and_not_older_than_its_leader() {
        use super::in_leaderless_group;
        let leader = crate::process::StartTicks::new(1000);
        assert!(in_leaderless_group(&row(50, 1, 40, 1000), 40, leader));
        assert!(in_leaderless_group(&row(50, 1, 40, 5000), 40, leader));
        assert!(!in_leaderless_group(&row(50, 1, 40, 999), 40, leader));
        assert!(!in_leaderless_group(&row(50, 1, 41, 5000), 40, leader));
        assert!(!in_leaderless_group(&row(50, 1, 0, 5000), 40, leader));
    }
}
