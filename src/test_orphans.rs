//! Test processes orphaned by a brokkr that died without running any handler.
//!
//! The test runners spawn their child into its own process group, register the
//! group for SIGINT/SIGTERM (`shutdown::GroupReaper`), and arm a parent-death
//! SIGKILL on it (`shutdown::die_with_parent`). A brokkr SIGKILLed by anything
//! other than `brokkr kill --hard` - the OOM killer - runs no handler, and the
//! death signal reaches only the direct child. On the serial lanes that child
//! is cargo, so the test binary cargo runs (and a doctest under rustdoc, and
//! anything a test spawned) outlives it, reparented away from anything brokkr
//! would ever walk. The stray reaper does not see it either: it selects
//! Cargo-family executables, and a test binary is named after its crate.
//!
//! # The mark and the liveness proof
//!
//! Every process a test runner starts carries [`TEST_RUN_ENV`]`=<token>`, where
//! the token is registered once per brokkr process (lazily, starting at its
//! first test spawn). The environment is inherited, so the mark reaches the
//! test binary under cargo, rustdoc's doctest binaries and whatever a test
//! spawns without brokkr having to predict their shape.
//!
//! Alongside the token, the process creates `~/.brokkr/test-runs/<token>.lock`
//! and holds an exclusive `flock` on it for the rest of its life. That flock is
//! the liveness proof: the kernel releases it when the process dies, however it
//! dies, and it answers the same way from every PID namespace that shares the
//! filesystem. A pid-plus-starttime identity would not: a sandboxed brokkr
//! records a pid that means something else on the host, and "that pid is not
//! this process" would read as "the owner is dead" and kill a live test run.
//! Every failure of the proof is on the safe side - an unreadable directory, a
//! missing file, a flock that cannot be taken all leave processes alone.
//!
//! # The reap
//!
//! Every fresh hold of the global lock runs [`reap_after_lock`], beside the
//! stray reap: each `.lock` file whose flock can be taken belongs to a dead
//! brokkr, and every process whose environment carries that token is SIGKILLed,
//! leaves first, each checked against the starttime
//! read with it. The file is removed only once a rescan finds no carrier left,
//! so a process forked between the scan and the signal is caught next time
//! rather than forgotten.
//! If the process scan fails, reports incomplete stat data or leaves a hole
//! in a relevant parent chain, the reap sends no further signals and keeps
//! claimed files for the next hold.
//!
//! An environment that cannot be read reads as unmarked, so a token whose only
//! carriers are unreadable reads as carrier-free and its file goes. That is a
//! deliberate miss, never a kill: a test process that made itself non-dumpable
//! (`PR_SET_DUMPABLE=0`, a setuid exec) escapes the reap. Keeping the file
//! while any unreadable process exists would keep every file forever instead,
//! since long-lived non-dumpable processes of the same user (`ssh-agent`) are
//! ordinary.
//!
//! A brokkr that exits normally leaves its file too (there is no exit hook to
//! remove it, and none is wanted): the next reap claims it, finds nothing in the
//! common case, and deletes it. A process a test leaked past a clean exit is an
//! orphaned test process as much as one left by a crash, and goes the same way.
//!
//! Exempt, whatever token they carry: this process, its ancestors and its
//! descendants. This is the same process-tree boundary used by the stray
//! reaper ([`crate::process::ReaperExemptions`]). The mark is inherited, so a
//! brokkr started from inside a test carries the outer run's token in its own
//! environment - and so does every non-test child it starts. If the outer
//! brokkr is the one that died, the reap must not kill the brokkr running it,
//! the orphaned test binary it is running under, or its own cargo.

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::output;
use crate::pending_lock::{self, LockAccess::ReadOnly, PENDING_EXT, open_lock, try_exclusive};
use crate::process::{
    Delivery, MARKER_REAP_PASSES, MARKER_SETTLE_BUDGET, ProcIdentity, REAP_SAMPLE_LIMIT,
    ReapFailures, kill_verified, settle_identified,
};
use brokkr_child_env::TEST_RUN_ENV;
use brokkr_lock::RunToken;

/// A registered, flocked liveness file.
const LIVE_EXT: &str = "lock";

/// This process's registration: the token its test children carry and the
/// open file whose flock proves it is alive. Never dropped - the flock must
/// last exactly as long as the process.
struct Registration {
    token: RunToken,
    _flock: std::fs::File,
}

struct RegistrationSlot {
    value: OnceLock<Registration>,
    initializing: Mutex<()>,
}

impl RegistrationSlot {
    const fn new() -> Self {
        Self {
            value: OnceLock::new(),
            initializing: Mutex::new(()),
        }
    }

    fn get_or_register(
        &self,
        register: impl FnOnce() -> std::io::Result<Registration>,
    ) -> std::io::Result<&Registration> {
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        let _initializing = self
            .initializing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        let value = register()?;
        Ok(self.value.get_or_init(|| value))
    }
}

static REGISTRATION: RegistrationSlot = RegistrationSlot::new();
static WARNED: AtomicBool = AtomicBool::new(false);

fn runs_dir() -> Option<PathBuf> {
    crate::user_dirs::test_runs_dir()
}

/// This process's token, registering it on first use. `None` when registration
/// fails. That child runs without this process's mark. Later spawns retry,
/// and the first failure is reported once per process.
///
/// Unit tests never register: that would write under the real `~/.brokkr`. The
/// registration itself is tested against a scratch directory through
/// [`register_in`].
pub fn marker(console: &ConsoleSession) -> Option<&'static str> {
    if cfg!(test) {
        return None;
    }
    match REGISTRATION.get_or_register(|| {
        let dir =
            runs_dir().ok_or_else(|| std::io::Error::other("$HOME is not set or is empty"))?;
        register_in(&dir)
    }) {
        Ok(reg) => Some(reg.token.as_str()),
        Err(e) => {
            if !WARNED.swap(true, Ordering::Relaxed) {
                console.warn(&format!(
                    "could not register this run for orphan cleanup ({e}); later spawns will retry"
                ));
            }
            None
        }
    }
}

/// The liveness marker to carry into a child, if this process registered.
pub(crate) fn child_env(console: &ConsoleSession) -> Option<(&'static str, &'static str)> {
    marker(console).map(|token| (TEST_RUN_ENV, token))
}

/// Stamp this process's token onto a test child. Called from the test runners'
/// spawn choke point, after the caller's env so a sweep env cannot displace it.
pub fn stamp(console: &ConsoleSession, cmd: &mut std::process::Command) {
    if let Some((name, token)) = child_env(console) {
        cmd.env(name, token);
    }
}

/// Create and flock a liveness file under `dir`. The file is created as
/// `.pending`, locked, then renamed to `.lock`, so no reaper ever sees a live
/// registration's `.lock` without its flock.
fn register_in(dir: &Path) -> std::io::Result<Registration> {
    std::fs::create_dir_all(dir)?;
    register_token(dir, RunToken::try_mint()?)
}

fn register_token(dir: &Path, token: RunToken) -> std::io::Result<Registration> {
    let pending = dir.join(format!("{}.{PENDING_EXT}", token.as_str()));
    let live = dir.join(format!("{}.{LIVE_EXT}", token.as_str()));
    // A collision must leave the earlier registration available to its reaper.
    let file = pending_lock::publish(
        &pending,
        &live,
        crate::cargo_config_strip::transaction::rename_noreplace,
    )?;
    Ok(Registration {
        token,
        _flock: file,
    })
}

/// A registration whose owner is dead: its flock is now held by the reaper,
/// which keeps it until the file is removed or left for the next reap.
struct DeadRun {
    token: RunToken,
    path: PathBuf,
    _flock: std::fs::File,
}

/// Claim every dead registration under `dir` and sweep eligible `.pending`
/// files on the way. No child ever carries a pending token.
fn claim_dead(dir: &Path, failures: &mut ReapFailures) -> Vec<DeadRun> {
    let mut dead = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                failures.record(|| format!("read {}: {error}", output::path(dir)));
            }
            return dead;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failures.record(|| format!("list {}: {error}", output::path(dir)));
                continue;
            }
        };
        let name = entry.file_name();
        let Some((stem, ext)) = name.to_str().and_then(|n| n.split_once('.')) else {
            continue;
        };
        let Some(token) = RunToken::parse(stem) else {
            continue;
        };
        let path = entry.path();
        match ext {
            LIVE_EXT => {
                match open_lock(&path, ReadOnly)
                    .and_then(|file| try_exclusive(&file).map(|claimed| claimed.then_some(file)))
                {
                    Ok(Some(file)) => dead.push(DeadRun {
                        token,
                        path,
                        _flock: file,
                    }),
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        failures.record(|| format!("claim {}: {error}", output::path(&path)));
                    }
                    _ => {}
                }
            }
            PENDING_EXT => pending_lock::sweep_pending(&path, ReadOnly, SystemTime::now),
            _ => {}
        }
    }
    dead
}

/// One process as the reap sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcRow {
    ppid: u32,
    comm: String,
    start: crate::process::StartTicks,
    /// The [`TEST_RUN_ENV`] value from the per-process environment block in
    /// procfs. A missing entry or an unreadable block reads as unmarked.
    token: Option<String>,
}

/// A process selected for SIGKILL.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Orphan {
    pid: u32,
    comm: String,
    identity: ProcIdentity,
    depth: usize,
}

/// The [`TEST_RUN_ENV`] value in a procfs environment block, first occurrence
/// winning as it does for `getenv`. Unreadable or non-UTF-8 reads as unmarked.
fn marker_at(environ: &Path) -> Option<String> {
    crate::process::environ_value(environ, TEST_RUN_ENV, None)
        .ok()?
        .value
        .and_then(|v| String::from_utf8(v).ok())
}

fn read_table() -> std::io::Result<HashMap<u32, ProcRow>> {
    if !crate::process::procfs_is_own_namespace() {
        return Err(std::io::Error::other(
            "/proc does not expose this process's PID namespace",
        ));
    }
    read_table_at(Path::new("/proc"))
}

fn read_table_at(procfs: &Path) -> std::io::Result<HashMap<u32, ProcRow>> {
    let mut table = HashMap::new();
    let snapshot = crate::process::ProcTable::snapshot_at(procfs)?;
    // A missing stat row can break a chain protecting our own ancestry or
    // descendants, and can hide a carrier when deciding whether to unlink.
    if let Some(error) = snapshot.incomplete() {
        return Err(std::io::Error::other(error));
    }
    for (pid, stat) in snapshot.iter() {
        let pid_num = pid.get();
        let token = marker_at(&procfs.join(format!("{pid_num}/environ")));
        // A token read by numeric PID belongs to the stat generation only if
        // the generation still matches. Delivery independently pins a pidfd.
        if token.is_some()
            && crate::process::ProcStat::read_at(procfs, *pid)?.identity() != stat.identity()
        {
            return Err(std::io::Error::other(format!(
                "PID {pid_num} changed identity while reading its orphan marker"
            )));
        }
        table.insert(
            pid_num,
            ProcRow {
                ppid: stat.parent().map_or(0, crate::process::Pid::get),
                comm: stat.comm().to_owned(),
                start: stat.start(),
                token,
            },
        );
    }
    Ok(table)
}

/// Every process carrying a dead token, excluding `me`, its ancestors and its
/// descendants. Pure over the table so the selection is
/// unit-testable.
fn select(table: &HashMap<u32, ProcRow>, dead: &HashSet<RunToken>, me: u32) -> Vec<Orphan> {
    let mut selected: Vec<_> = table
        .iter()
        .filter_map(|(&pid, row)| {
            row.token
                .as_deref()
                .and_then(RunToken::parse)
                .filter(|t| dead.contains(t))?;
            let process_pid = crate::process::Pid::new(pid)?;
            Some(Orphan {
                pid,
                comm: row.comm.clone(),
                identity: ProcIdentity::new(process_pid, row.start),
                depth: 0,
            })
        })
        .collect();
    if !selected.is_empty() && me != u32::MAX {
        let exemptions = crate::process::ReaperExemptions::from_parent_pairs(
            me,
            table.iter().map(|(&pid, row)| (pid, row.ppid)),
        );
        selected.retain(|orphan| !exemptions.contains(orphan.pid));
    }
    selected
}

/// A process exit can remove an intermediate parent even from a snapshot
/// with no read errors. Treat a broken chain as unknown rather than proof
/// that a carrier is outside our ancestry or descendants.
fn require_ancestry(
    table: &HashMap<u32, ProcRow>,
    roots: impl IntoIterator<Item = u32>,
) -> std::io::Result<HashMap<u32, Option<usize>>> {
    let mut depths = HashMap::from([(0, Some(0))]);
    let mut trail = Vec::new();
    for mut pid in roots {
        let mut depth = loop {
            if let Some(&Some(depth)) = depths.get(&pid) {
                break depth;
            }
            let Some(row) = table
                .get(&pid)
                .filter(|_| depths.insert(pid, None).is_none())
            else {
                return Err(std::io::Error::other(format!(
                    "incomplete parent chain at PID {pid}"
                )));
            };
            trail.push(pid);
            pid = row.ppid;
        };
        while let Some(pid) = trail.pop() {
            depth += 1;
            depths.insert(pid, Some(depth));
        }
    }
    Ok(depths)
}

fn order_targets(
    table: &HashMap<u32, ProcRow>,
    targets: &mut [Orphan],
    me: u32,
) -> std::io::Result<()> {
    let roots = targets
        .iter()
        .map(|orphan| orphan.pid)
        .chain((me != u32::MAX).then_some(me));
    let depths = require_ancestry(table, roots)?;
    // Start ticks can tie. The verified parent chains put even a descendant
    // reached through an unmarked parent ahead of its root.
    for orphan in &mut *targets {
        orphan.depth = depths.get(&orphan.pid).copied().flatten().unwrap_or(0);
    }
    targets.sort_unstable_by_key(|orphan| {
        (
            std::cmp::Reverse(orphan.depth),
            std::cmp::Reverse(orphan.identity.start()),
            orphan.pid,
        )
    });
    Ok(())
}

/// What one reap did.
#[derive(Debug, Default)]
struct ReapReport {
    /// Total signalled and a bounded sample of command names.
    kill_count: usize,
    killed: Vec<String>,
    /// Carriers still visible after the last pass; their files stay.
    survivors: usize,
    /// A failed scan leaves all claimed registrations for the next hold.
    scan_error: Option<std::io::Error>,
    failures: ReapFailures,
}

fn signal_targets(
    targets: &[Orphan],
    signalled: &mut HashSet<ProcIdentity>,
    report: &mut ReapReport,
) -> Vec<ProcIdentity> {
    let mut this_pass = Vec::new();
    for orphan in targets {
        match kill_verified(orphan.identity, libc::SIGKILL) {
            Ok(Delivery::Signalled) => {
                this_pass.push(orphan.identity);
                if signalled.insert(orphan.identity) {
                    report.kill_count += 1;
                    if report.killed.len() < REAP_SAMPLE_LIMIT {
                        report.killed.push(orphan.comm.clone());
                    }
                }
            }
            Ok(Delivery::Unverified) => {
                report
                    .failures
                    .record(|| format!("verify orphan PID {}: identity unavailable", orphan.pid));
            }
            Err(error) => report
                .failures
                .record(|| format!("SIGKILL orphan PID {}: {error}", orphan.pid)),
            Ok(Delivery::Exited) => {}
        }
    }
    this_pass
}

/// Claim the dead registrations under `dir`, kill their carriers, and remove
/// each file whose token no longer has a carrier. `me` is the process whose
/// ancestors and descendants are exempt (see the module header); `u32::MAX`
/// exempts nothing.
fn reap_in(
    dir: &Path,
    me: u32,
    mut scan: impl FnMut() -> std::io::Result<HashMap<u32, ProcRow>>,
) -> ReapReport {
    let mut report = ReapReport::default();
    let dead = claim_dead(dir, &mut report.failures);
    if dead.is_empty() {
        return report;
    }
    let tokens: HashSet<RunToken> = dead.iter().map(|d| d.token.clone()).collect();

    let mut signalled = HashSet::new();
    let mut pass = 0;
    let (table, remaining) = loop {
        let table = match scan() {
            Ok(table) => table,
            Err(error) => {
                report.scan_error = Some(error);
                return report;
            }
        };
        let mut remaining = select(&table, &tokens, me);
        if let Err(error) = order_targets(&table, &mut remaining, me) {
            report.scan_error = Some(error);
            return report;
        }
        if remaining.is_empty() || pass == MARKER_REAP_PASSES {
            break (table, remaining);
        }
        let this_pass = signal_targets(&remaining, &mut signalled, &mut report);
        settle_identified(&this_pass, MARKER_SETTLE_BUDGET);
        pass += 1;
    };
    // Any visible carrier keeps its token's file, including an exempt ancestor
    // or descendant. It may leave this process tree after the current command;
    // a later reap still needs the registration to find it. Only the reapable
    // ones are reported as survivors: this process (which can carry an outer
    // run's token itself) and its own tree are spared by design, not failures,
    // and counting them printed a "still visible" line at every nested hold.
    report.survivors = remaining.len();
    let alive: HashSet<RunToken> = table
        .values()
        .filter_map(|row| row.token.as_deref().and_then(RunToken::parse))
        .filter(|token| tokens.contains(token))
        .collect();
    for run in &dead {
        // The flock answers across namespaces, while this census only sees
        // locally visible carriers. The token-only registration predates any
        // observation scope. Holding every unverifiable empty registration
        // would grow the scan on each hold, so retirement remains local.
        if !alive.contains(&run.token)
            && let Err(error) = std::fs::remove_file(&run.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            report
                .failures
                .record(|| format!("remove {}: {error}", output::path(&run.path)));
        }
    }
    report
}

/// The reap's one-line report, with counts and a sample of signalled names.
fn reap_line(report: &ReapReport) -> String {
    let mut comms: Vec<(&str, usize)> = Vec::new();
    for c in &report.killed {
        match comms.iter_mut().find(|(name, _)| name == c) {
            Some((_, n)) => *n += 1,
            None => comms.push((c, 1)),
        }
    }
    let mut comms: Vec<String> = comms
        .iter()
        .map(|(c, n)| {
            if *n > 1 {
                format!("{} x{n}", crate::lockfile::observe::sanitize(c))
            } else {
                crate::lockfile::observe::sanitize(c)
            }
        })
        .collect();
    let omitted = report.kill_count - report.killed.len();
    if omitted > 0 {
        comms.push(format!("{omitted} more"));
    }
    let mut line = format!(
        "SIGKILL sent to {} ({}) that outlived the brokkr run that started them",
        output::count(report.kill_count, "orphaned test process"),
        comms.join(", "),
    );
    if report.survivors > 0 {
        line.push_str(&format!(
            "; {} still visible, retried at the next hold",
            output::count(report.survivors, "process")
        ));
    }
    line
}

/// The orphan reap every fresh hold runs (`lockfile::acquire`'s fresh-hold
/// path, beside the stray reap). Nothing found prints nothing; like the stray
/// reap it is hygiene on the way to the real work, never a gate on it.
///
/// Inert in unit tests, like [`marker`]: a test must never signal a host
/// process or delete a file under the real `~/.brokkr`. The reap itself is
/// tested against a scratch directory through [`reap_in`].
pub fn reap_after_lock(console: &ConsoleSession) {
    if cfg!(test) {
        return;
    }
    let Some(dir) = runs_dir() else { return };
    let report = reap_in(&dir, std::process::id(), read_table);
    if report.failures.count() > 0 {
        console.detail(&format!("orphan cleanup: {}", report.failures));
    }
    if let Some(error) = &report.scan_error {
        console.warn(&format!(
            "could not complete the process scan for orphan cleanup ({error}); \
             registrations kept for the next hold"
        ));
    }
    if report.killed.is_empty() && report.survivors == 0 {
        return;
    }
    console.strays_msg(&reap_line(&report));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::time::Duration;

    fn row(ppid: u32, comm: &str, starttime: u64, token: Option<&str>) -> ProcRow {
        ProcRow {
            ppid,
            comm: comm.to_owned(),
            start: crate::process::StartTicks::new(starttime),
            token: token.map(str::to_owned),
        }
    }

    const DEAD: &str = "0123456789abcdef0123456789abcdef";
    const LIVE: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn registration_retries_after_failure_and_then_keeps_the_live_token() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "registration_retry");
        let slot = RegistrationSlot::new();
        let unavailable = || Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        assert!(matches!(
            slot.get_or_register(unavailable),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
        let token = RunToken::parse(LIVE).unwrap();
        let registered = slot
            .get_or_register(|| register_token(&dir, token))
            .unwrap();
        let reused = slot.get_or_register(unavailable).unwrap();
        assert!(std::ptr::eq(registered, reused));
        assert_eq!(reused.token.as_str(), LIVE);
    }

    #[test]
    fn publishing_a_colliding_token_keeps_the_existing_registration() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "registration_collision");
        let live = dir.join(format!("{LIVE}.{LIVE_EXT}"));
        std::fs::write(&live, b"existing liveness file").unwrap();
        let token = RunToken::parse(LIVE).unwrap();
        assert!(matches!(
            register_token(&dir, token),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(&live).unwrap(), b"existing liveness file");
        let pending = dir.join(format!("{LIVE}.{PENDING_EXT}"));
        assert!(!pending.exists());

        std::fs::write(&pending, b"existing pending file").unwrap();
        let token = RunToken::parse(LIVE).unwrap();
        assert!(matches!(
            register_token(&dir, token),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(&pending).unwrap(), b"existing pending file");
    }

    fn dead_set() -> HashSet<RunToken> {
        HashSet::from([RunToken::parse(DEAD).unwrap()])
    }

    #[test]
    fn the_marker_is_read_from_a_raw_environ_block() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "environ_marker");
        let path = dir.join("environ");
        let read = |block: &[u8]| {
            std::fs::write(&path, block).unwrap();
            marker_at(&path)
        };
        let env = b"PATH=/bin\0BROKKR_TEST_RUN=abc\0BROKKR_TEST_RUN=later\0HOME=/h\0";
        assert_eq!(read(env).as_deref(), Some("abc"));
        assert_eq!(read(b"PATH=/bin\0NOT_BROKKR_TEST_RUN=x\0"), None);
        // A prefix of the name is not the name.
        assert_eq!(read(b"BROKKR_TEST_RUNNER=x\0"), None);
        assert_eq!(read(b""), None);
        assert_eq!(marker_at(&dir.join("missing")), None);
    }

    #[test]
    fn only_minted_shapes_are_tokens() {
        assert!(RunToken::parse(DEAD).is_some());
        assert!(RunToken::parse("0123456789ABCDEF0123456789ABCDEF").is_none());
        assert!(RunToken::parse("0123").is_none());
        assert!(RunToken::parse("../../../../etc/passwd0123456789a").is_none());
    }

    /// The shape an OOM-killed brokkr leaves behind: brokkr and cargo are gone,
    /// the test binary and whatever it spawned were reparented to init. Both carry the
    /// dead token and die, newest first; a live run's tree is untouched.
    #[test]
    fn carriers_of_a_dead_token_are_selected_leaves_first() {
        let table = HashMap::from([
            (1, row(0, "systemd", 1, None)),
            (50, row(1, "my_crate-3f2a", 500, Some(DEAD))),
            (51, row(50, "sh", 510, Some(DEAD))),
            (60, row(1, "brokkr", 600, None)),
            (61, row(60, "cargo", 610, Some(LIVE))),
            (62, row(61, "other_test-9a", 620, Some(LIVE))),
        ]);
        let mut targets = select(&table, &dead_set(), u32::MAX);
        order_targets(&table, &mut targets, u32::MAX).unwrap();
        let picked: Vec<u32> = targets.iter().map(|orphan| orphan.pid).collect();
        assert_eq!(picked, vec![51, 50]);
    }

    /// The mark is inherited, so a brokkr started from inside a test carries
    /// the outer run's token, and so do its own non-test children. When the
    /// outer run is the dead one, the reaping brokkr must spare itself, the
    /// orphaned test binary it runs under, and its own cargo.
    #[test]
    fn the_reaper_spares_its_ancestors_and_descendants() {
        let me = 70;
        let table = HashMap::from([
            (1, row(0, "systemd", 1, None)),
            (50, row(1, "my_crate-3f2a", 500, Some(DEAD))), // our orphaned parent
            (me, row(50, "brokkr", 700, Some(DEAD))),       // us
            (71, row(me, "cargo", 710, Some(DEAD))),        // our own build
            (80, row(1, "sibling_test", 800, Some(DEAD))),  // a real orphan
        ]);
        let picked: Vec<u32> = select(&table, &dead_set(), me)
            .iter()
            .map(|o| o.pid)
            .collect();
        assert_eq!(picked, vec![80]);
    }

    #[test]
    fn a_live_registration_is_not_claimed_and_a_dead_one_is() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "claim");
        let live = register_in(&dir).unwrap();
        let gone = register_in(&dir).unwrap();
        let gone_token = gone.token.clone();
        drop(gone);

        // Retried for the fork window described in the end-to-end test below.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let dead = loop {
            let dead = claim_dead(&dir, &mut ReapFailures::default());
            if !dead.is_empty() || std::time::Instant::now() >= deadline {
                break dead;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let tokens: Vec<&str> = dead.iter().map(|d| d.token.as_str()).collect();
        assert_eq!(
            tokens,
            vec![gone_token.as_str()],
            "only the dropped registration is dead"
        );
        assert!(
            dir.join(format!("{}.{LIVE_EXT}", live.token.as_str()))
                .exists()
        );
        assert!(
            !dir.join(format!("{}.{PENDING_EXT}", live.token.as_str()))
                .exists(),
            "a completed registration leaves no pending file"
        );
    }

    #[test]
    fn failed_scan_keeps_registration_until_a_successful_empty_scan() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "failed_scan");
        let path = dir.join(format!("{DEAD}.{LIVE_EXT}"));
        std::fs::write(&path, "").unwrap();

        let report = reap_in(&dir, u32::MAX, || {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(report.scan_error.is_some());
        assert!(path.exists());

        let report = reap_in(&dir, u32::MAX, || Ok(HashMap::new()));
        assert!(report.scan_error.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn a_partial_stat_snapshot_keeps_all_claimed_registrations() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "partial_scan");
        let procfs = dir.join("proc");
        let known = procfs.join("101");
        let broken = procfs.join("102");
        std::fs::create_dir_all(&known).unwrap();
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(
            known.join("stat"),
            "101 (worker) S 1 1 1 0 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0",
        )
        .unwrap();
        std::fs::write(broken.join("stat"), "malformed").unwrap();
        let paths = [DEAD, LIVE].map(|token| dir.join(format!("{token}.{LIVE_EXT}")));
        for path in &paths {
            std::fs::write(path, "").unwrap();
        }

        let report = reap_in(&dir, u32::MAX, || read_table_at(&procfs));
        assert!(
            report
                .scan_error
                .is_some_and(|error| error.to_string().contains("/proc/102/stat"))
        );
        assert!(report.killed.is_empty());
        assert!(paths.iter().all(|path| path.exists()));
    }

    #[test]
    fn an_exited_intermediate_parent_leaves_the_exemptions_unproven() {
        let facts = HashMap::from([
            (1, row(0, "init", 1, None)),
            (30, row(1, "reaper", 3, None)),
            (50, row(40, "marked", 5, Some(DEAD))),
        ]);
        assert!(require_ancestry(&facts, [30]).is_ok());
        let error = require_ancestry(&facts, [30, 50]).unwrap_err();
        assert_eq!(error.to_string(), "incomplete parent chain at PID 40");
        assert!(require_ancestry(&facts, [40, 50]).is_err());
        let mut complete = facts;
        complete.insert(40, row(30, "parent", 4, None));
        assert!(require_ancestry(&complete, [30, 50]).is_ok());
        assert!(select(&complete, &dead_set(), 30).is_empty());
    }

    #[test]
    fn retirement_requires_complete_ancestry_even_on_the_last_scan() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "last_scan");
        let paths = [DEAD, LIVE].map(|token| dir.join(format!("{token}.{LIVE_EXT}")));
        for path in &paths {
            std::fs::write(path, "").unwrap();
        }
        // Above the kernel PID limit so no real process can be signalled.
        let mut scans = 0;
        let report = reap_in(&dir, u32::MAX, || {
            scans += 1;
            let parent = if scans > MARKER_REAP_PASSES { 40 } else { 0 };
            Ok(HashMap::from([(
                2_147_483_646,
                row(parent, "carrier", 1, Some(DEAD)),
            )]))
        });
        assert!(report.scan_error.is_some());
        assert!(paths.iter().all(|path| path.exists()));

        let report = reap_in(&dir, 30, || {
            Ok(HashMap::from([(30, row(40, "me", 1, None))]))
        });
        assert!(report.scan_error.is_some());
        assert!(paths.iter().all(|path| path.exists()));
    }

    #[test]
    fn failed_rescan_keeps_registration_after_a_carrier_disappears() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "failed_rescan");
        let path = dir.join(format!("{DEAD}.{LIVE_EXT}"));
        std::fs::write(&path, "").unwrap();

        // This PID is above the kernel's allocation limit, as if the carrier
        // exited between the scan and the identity check.
        let mut first = Some(HashMap::from([(
            2_147_483_646,
            row(0, "carrier", 1, Some(DEAD)),
        )]));
        let report = reap_in(&dir, u32::MAX, || {
            first
                .take()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(report.scan_error.is_some());
        assert!(report.killed.is_empty());
        assert!(path.exists());
    }

    #[test]
    fn a_fresh_pending_file_survives_and_foreign_names_are_ignored() {
        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "pending");
        let pending = dir.join(format!("{DEAD}.{PENDING_EXT}"));
        std::fs::write(&pending, "").unwrap();
        let foreign = dir.join("notes.lock");
        std::fs::write(&foreign, "").unwrap();
        assert!(claim_dead(&dir, &mut ReapFailures::default()).is_empty());
        assert!(
            pending.exists(),
            "a pending file inside its grace period is a registration in flight"
        );
        assert!(foreign.exists());
    }

    /// End to end on a process this test owns: a registration dies, a process
    /// carrying its token is SIGKILLed by the reap, and the file is removed
    /// once nothing carries the token. The token is random, so nothing else on
    /// the host can match it.
    #[test]
    fn a_carrier_of_a_dead_registration_is_killed_and_the_file_removed() {
        use std::process::{Command, Stdio};

        let dir = crate::test_scratch::SCRATCH.dir("test_orphans", "reap");
        let reg = register_in(&dir).unwrap();
        let token = reg.token.clone();
        let mut child = Command::new("sleep")
            .arg("30")
            .env(TEST_RUN_ENV, token.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        // Between fork and exec the child still shows the parent's
        // environment; wait until the marked one is visible.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while marker_at(Path::new(&format!("/proc/{pid}/environ"))).as_deref()
            != Some(token.as_str())
        {
            assert!(std::time::Instant::now() < deadline, "child never exec'd");
            std::thread::sleep(Duration::from_millis(5));
        }

        // The sleep is this test process's child, which the production reap
        // exempts; `u32::MAX` exempts nothing, standing in for a reaper that
        // is not the dead run's relative.
        //
        // Alive: nothing is claimed and the child is untouched.
        assert!(reap_in(&dir, u32::MAX, read_table).killed.is_empty());
        assert!(child.try_wait().unwrap().is_none());

        drop(reg);
        // A sibling test forking at the moment of the drop briefly holds a
        // copy of the registration fd (until its exec closes it), and with it
        // the flock - the safe direction, a dead run read as live. Retry past
        // that window rather than flake on it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = reap_in(&dir, u32::MAX, read_table);
            if !report.killed.is_empty() || std::time::Instant::now() >= deadline {
                break report;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let status = child.wait().unwrap();
        assert_eq!(
            report.killed,
            vec!["sleep".to_owned()],
            "signalled once, counted once"
        );
        assert!(!status.success(), "the carrier must have been killed");
        // `child` is a zombie until `wait` above, and a zombie's environ reads
        // empty, so the reap saw no survivor and removed the file.
        assert_eq!(report.survivors, 0);
        assert!(!dir.join(format!("{}.{LIVE_EXT}", token.as_str())).exists());
    }

    #[test]
    fn the_reap_line_counts_comms_and_names_survivors() {
        let report = ReapReport {
            kill_count: 3,
            killed: vec!["my_crate-3f2a".into(), "sh".into(), "sh".into()],
            survivors: 1,
            ..ReapReport::default()
        };
        assert_eq!(
            reap_line(&report),
            "SIGKILL sent to 3 orphaned test processes (my_crate-3f2a, sh x2) that outlived the \
             brokkr run that started them; 1 process still visible, retried at the next hold"
        );
    }
}
