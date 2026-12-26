//! The processes of a served program, found by the token they carry, and
//! the same census over another marker key: a stack's once steps carry
//! `BROKKR_STACK_OP` under the same contract (`crate::stack::once`).
//!
//! The supervisor stamps `BROKKR_SERVE=<token>` on the server, and the serve
//! contract is that every process of a served program keeps it in its
//! environment, stays readable in `/proc` and stays in the launcher's PID
//! namespace. A scan of `/proc` then finds them wherever they reparented and
//! whatever process group they joined.
//!
//! A scan is not an absence proof: `/proc` enumeration is not atomic, so a
//! carrier that forks a child and exits while the scan passes it can leave
//! the child unobserved. What it gives is a best-effort cleanup that is
//! conservative about unexpected read failures: a scan with an incomplete
//! process table is [`Scan::Unknown`]. Permission-denied environment reads
//! are normal for other users' processes. The serve contract requires its
//! own processes' environments to remain readable.

use crate::output::ConsoleSession;
use std::io;
use std::path::Path;

use crate::process::{
    Delivery, MARKER_REAP_PASSES, MARKER_SETTLE_BUDGET, Pid, ProcIdentity, ProcStat, ProcTable,
    REAP_SAMPLE_LIMIT, ReapFailures, kill_verified, settle_identified,
};
use brokkr_child_env::SERVE_ENV;

use super::Deadline;

/// One process carrying a generation's token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Carrier {
    pub(crate) identity: ProcIdentity,
    pub(crate) comm: String,
    /// The scanning process, an ancestor or a descendant of it: counted as
    /// outstanding, never signalled.
    pub(crate) exempt: bool,
}

/// What a scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scan {
    Known(Vec<Carrier>),
    Unknown(String),
}

/// Which carriers a scan marks exempt from signalling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exempt {
    /// The scanning process, its ancestors and its descendants: a reader is
    /// never the one to kill the process tree it runs in, whatever token it
    /// carries.
    Family,
    /// None: the supervisor's own sweep, whose descendants are exactly the
    /// workload it owns (the supervisor itself never carries the token).
    Nothing,
}

/// Every visible process carrying `token`. Each environment read is bound to
/// the generation it was read from: the row is read again afterwards and
/// discarded when its starttime moved, so a recycled PID cannot lend one
/// process's token to another's identity. The sweep verifies that identity
/// again when it binds the signal to a pidfd.
pub(crate) fn scan(token: &str, exempt: Exempt) -> Scan {
    scan_marked(SERVE_ENV, token, exempt)
}

/// [`scan`] for the carriers of `key=token`, any marker key.
pub(crate) fn scan_marked(key: &str, token: &str, exempt: Exempt) -> Scan {
    scan_at(Path::new("/proc"), key, token, exempt)
}

/// The first visible process verified to carry `key=token`, as evidence
/// against an operator's word that none survive. Unlike a census it needs no
/// complete table: rows it cannot read are skipped, and `None` proves
/// nothing, it only means no evidence was found.
pub(crate) fn find_one(key: &str, token: &str) -> Option<Carrier> {
    find_one_at(Path::new("/proc"), key, token)
}

fn find_one_at(procfs: &Path, key: &str, token: &str) -> Option<Carrier> {
    let table = ProcTable::snapshot_at(procfs).ok()?;
    table.iter().find_map(|(pid, stat)| {
        let path = procfs.join(format!("{}/environ", pid.get()));
        let environ = crate::process::environ_value(&path, key, None).ok()?;
        if environ.value.as_deref() != Some(token.as_bytes()) {
            return None;
        }
        let again = ProcStat::read_at(procfs, *pid).ok()?;
        (again.start() == stat.start() && !matches!(again.state(), 'Z' | 'X')).then(|| Carrier {
            identity: stat.identity(),
            comm: stat.comm().to_owned(),
            exempt: false,
        })
    })
}

/// An empty census is the one answer that retires a generation, and a
/// process forked during the walk can be missed by it, so an empty result is
/// confirmed by a second census. A failure on that pass keeps the serve
/// outstanding. Processes outside this PID namespace's view stay invisible to
/// both; strict containment would need a delegated per-generation cgroup.
fn scan_at(procfs: &Path, key: &str, token: &str, exempt: Exempt) -> Scan {
    let first = scan_once(procfs, key, token, exempt);
    if matches!(&first, Scan::Known(carriers) if carriers.is_empty()) {
        return scan_once(procfs, key, token, exempt);
    }
    first
}

fn scan_once(procfs: &Path, key: &str, token: &str, exempt: Exempt) -> Scan {
    let table = match ProcTable::snapshot_at(procfs) {
        Ok(table) => table,
        Err(e) => return Scan::Unknown(format!("cannot read the process table: {e}")),
    };
    if let Some(reason) = table.incomplete() {
        return Scan::Unknown(reason.to_owned());
    }
    let mut out = Vec::new();
    for (pid, stat) in table.iter() {
        let path = procfs.join(format!("{}/environ", pid.get()));
        let environ = match crate::process::environ_value(&path, key, None) {
            Ok(environ) => environ,
            Err(error) if ProcStat::is_missing(&error) => continue,
            // Processes outside the serve contract, including other users'
            // processes, can legitimately deny access to their environment.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(error) => {
                return Scan::Unknown(format!(
                    "cannot read {}: {error}",
                    crate::output::path(&path)
                ));
            }
        };
        if environ.value.as_deref() != Some(token.as_bytes()) {
            continue;
        }
        let again = match ProcStat::read_at(procfs, *pid) {
            Ok(again) => again,
            Err(error) if ProcStat::is_missing(&error) => continue,
            Err(error) => {
                return Scan::Unknown(format!("cannot verify /proc/{}/stat: {error}", pid.get()));
            }
        };
        if again.start() != stat.start() || matches!(again.state(), 'Z' | 'X') {
            continue;
        }
        out.push(Carrier {
            identity: stat.identity(),
            comm: stat.comm().to_owned(),
            exempt: false,
        });
    }
    if exempt == Exempt::Family && !out.is_empty() {
        let exemptions = crate::process::ReaperExemptions::from_parent_pairs(
            std::process::id(),
            table
                .iter()
                .map(|(pid, stat)| (pid.get(), stat.parent().map_or(0, Pid::get))),
        );
        for carrier in &mut out {
            carrier.exempt = exemptions.contains(carrier.identity.pid().get());
        }
    }
    Scan::Known(out)
}

pub(crate) fn describe_sample(carriers: &[Carrier]) -> String {
    let mut names: Vec<_> = carriers
        .iter()
        .take(REAP_SAMPLE_LIMIT)
        .map(|c| {
            format!(
                "{} {}",
                crate::lockfile::observe::sanitize(&c.comm),
                c.identity.pid().get()
            )
        })
        .collect();
    let omitted = carriers.len().saturating_sub(REAP_SAMPLE_LIMIT);
    if omitted > 0 {
        names.push(format!("{omitted} more"));
    }
    names.join(", ")
}

/// SIGKILL every non-exempt carrier of `token`, each through a pidfd opened
/// between two verifications of its starttime, rescanning between passes so
/// a child forked meanwhile is caught next round; return the final scan.
pub(crate) fn sweep(console: &ConsoleSession, token: &str, exempt: Exempt) -> Scan {
    sweep_marked(console, SERVE_ENV, token, exempt)
}

/// [`sweep`] for the carriers of `key=token`, any marker key.
pub(crate) fn sweep_marked(
    console: &ConsoleSession,
    key: &str,
    token: &str,
    exempt: Exempt,
) -> Scan {
    let (scan, failures) = sweep_marked_until(key, token, exempt, None);
    if failures.count() > 0 {
        console.detail(&format!("{key} carrier cleanup: {failures}"));
    }
    scan
}

pub(super) fn sweep_until(
    token: &str,
    exempt: Exempt,
    limit: Option<Deadline>,
) -> (Scan, ReapFailures) {
    sweep_marked_until(SERVE_ENV, token, exempt, limit)
}

fn sweep_marked_until(
    key: &str,
    token: &str,
    exempt: Exempt,
    limit: Option<Deadline>,
) -> (Scan, ReapFailures) {
    let mut failures = ReapFailures::default();
    let mut last = scan_marked(key, token, exempt);
    for _ in 0..MARKER_REAP_PASSES {
        let Scan::Known(carriers) = &last else {
            break;
        };
        let targets: Vec<ProcIdentity> = carriers
            .iter()
            .filter(|c| !c.exempt)
            .map(|c| c.identity)
            .collect();
        if targets.is_empty() {
            break;
        }
        for &identity in &targets {
            match kill_verified(identity, libc::SIGKILL) {
                Ok(Delivery::Unverified) => {
                    failures.record(|| {
                        format!(
                            "verify carrier PID {}: identity unavailable",
                            identity.pid().get()
                        )
                    });
                }
                Err(error) => failures
                    .record(|| format!("SIGKILL carrier PID {}: {error}", identity.pid().get())),
                Ok(Delivery::Signalled | Delivery::Exited) => {}
            }
        }
        let room = limit.map_or(MARKER_SETTLE_BUDGET, |deadline| {
            MARKER_SETTLE_BUDGET.min(deadline.remaining())
        });
        settle_identified(&targets, room);
        last = scan_marked(key, token, exempt);
        if limit.is_some_and(|deadline| deadline.remaining().is_zero()) {
            break;
        }
    }
    (last, failures)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    #[test]
    fn an_unreadable_visible_process_does_not_retire_a_serve() {
        let procfs = crate::test_scratch::SCRATCH.dir("serve_carriers", "incomplete_scan");
        let process = procfs.join("101");
        std::fs::create_dir(&process).unwrap();
        let stat = process.join("stat");
        std::fs::write(&stat, b"malformed row").unwrap();
        assert!(matches!(
            scan_at(&procfs, SERVE_ENV, "abc", Exempt::Nothing),
            Scan::Unknown(why) if why.contains("/101/stat")
        ));

        // A process reaped during the stat read leaves no gap.
        std::fs::write(
            &stat,
            b"101 (srv) X 0 -1 -1 0 -1 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0",
        )
        .unwrap();
        assert_eq!(
            scan_at(&procfs, SERVE_ENV, "abc", Exempt::Nothing),
            Scan::Known(Vec::new())
        );

        // A valid row can have a non-UTF-8 command name.
        std::fs::write(
            &stat,
            b"101 (\xff) S 1 1 1 0 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0",
        )
        .unwrap();
        let environ = process.join("environ");
        std::fs::create_dir(&environ).unwrap();
        assert!(matches!(
            scan_at(&procfs, SERVE_ENV, "abc", Exempt::Nothing),
            Scan::Unknown(why) if why.contains("/101/environ")
        ));
        std::fs::remove_dir(&environ).unwrap();
        std::fs::write(&environ, b"BROKKR_SERVE=\xff\0BROKKR_SERVE=abc\0").unwrap();
        assert_eq!(
            scan_at(&procfs, SERVE_ENV, "abc", Exempt::Nothing),
            Scan::Known(Vec::new())
        );

        std::fs::write(
            &environ,
            b"BROKKR_SERVER=x\0BROKKR_SERVE=abc\0BROKKR_SERVE=def\0",
        )
        .unwrap();
        assert!(matches!(
            scan_at(&procfs, SERVE_ENV, "abc", Exempt::Nothing),
            Scan::Known(carriers) if carriers.len() == 1 && carriers[0].identity.pid().get() == 101
        ));
    }

    /// A verified carrier is evidence even where an unreadable row leaves
    /// the census unknown, so a forget veto still sees it.
    #[test]
    fn find_one_keeps_a_carrier_past_an_unreadable_row() {
        let procfs = crate::test_scratch::SCRATCH.dir("serve_carriers", "find_one");
        let broken = procfs.join("100");
        std::fs::create_dir(&broken).unwrap();
        std::fs::write(broken.join("stat"), b"malformed row").unwrap();
        let carrier = procfs.join("101");
        std::fs::create_dir(&carrier).unwrap();
        std::fs::write(
            carrier.join("stat"),
            b"101 (srv) S 1 1 1 0 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0",
        )
        .unwrap();
        std::fs::write(carrier.join("environ"), b"BROKKR_SERVE=other\0").unwrap();
        assert!(matches!(
            scan_at(&procfs, SERVE_ENV, "abc", Exempt::Nothing),
            Scan::Unknown(_)
        ));
        assert_eq!(find_one_at(&procfs, SERVE_ENV, "abc"), None);
        std::fs::write(carrier.join("environ"), b"BROKKR_SERVE=abc\0").unwrap();
        assert!(matches!(
            find_one_at(&procfs, SERVE_ENV, "abc"),
            Some(found) if found.identity.pid().get() == 101
        ));
    }

    /// A real carrier is found; a reader's sweep counts but spares it, being
    /// this process's child; the owner's sweep kills it and leaves another
    /// token's carrier alone.
    #[test]
    fn a_sweep_kills_the_carriers_of_its_token_only() {
        let console = &crate::output::ConsoleSession::new();
        let token = brokkr_lock::RunToken::mint().unwrap();
        let other = brokkr_lock::RunToken::mint().unwrap();
        let spawn = |t: &str| {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30")
                .env(SERVE_ENV, t)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            crate::process::spawn::ChildPolicy::test_process()
                .apply_runtime_policy(console, &mut cmd);
            crate::process::spawn::spawn(console, cmd, None).unwrap()
        };
        let mut mine = spawn(token.as_str());
        let mut theirs = spawn(other.as_str());
        let found = match scan(token.as_str(), Exempt::Family) {
            Scan::Known(found) => found,
            Scan::Unknown(why) => panic!("{why}"),
        };
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].identity.pid().get(), mine.id());
        // A child of this process is its descendant: exempt.
        assert!(found[0].exempt);
        // The exemption keeps it counted and unsignalled.
        assert_eq!(
            sweep(console, token.as_str(), Exempt::Family),
            scan(token.as_str(), Exempt::Family)
        );
        assert!(mine.try_wait().unwrap().is_none());
        // The owner's sweep spares nothing. Its child is a zombie until
        // reaped, which a scan does not count.
        assert_eq!(
            sweep(console, token.as_str(), Exempt::Nothing),
            Scan::Known(Vec::new())
        );
        assert!(mine.wait().unwrap().code().is_none(), "killed by a signal");
        assert!(theirs.try_wait().unwrap().is_none());
        theirs.kill().ok();
        theirs.wait().ok();
    }
}
