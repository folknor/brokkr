//! Launch reservations protect script-bench outputs, scratch, spools and inputs
//! from conflicting launches and brokkr mutations. Disposable resources belong
//! to leases and are reclaimed only after their last holder exits.
//!
//! - **Liveness is a lease the child carries.** Before the spawn, brokkr
//!   creates a lock file in its per-user state and flocks it; the child
//!   inherits that open file description (`launch`), so the flock lives as
//!   long as any process holding it, whatever PID namespace it is in. A lease
//!   an independent open can lock exclusively has no holder left. The orphan
//!   reap stops survivors of a dead brokkr; it never authorizes a deletion.
//! - **Ownership is a durable record.** The record names every resource the
//!   launch declared - inputs read, outputs written, the private directory -
//!   and is synced before the private directory exists, so after any crash a
//!   private directory has a record naming it. brokkr records a new private
//!   directory's identity before moving it to the reserved path. Reclamation
//!   verifies that identity before deleting the directory. Legacy records
//!   may also name private resources by path alone.
//!   A script-bench call's borrow, which holds nothing private, is the one
//!   lease left unsynced (`store`).
//! - **Every mutation is gated.** Deletions, renames and replacements that can
//!   touch such paths go through `guard`, which refuses when a reservation's
//!   resource overlaps an operand; legacy scratch cleanup also preserves
//!   trees holding a pbfhogg backup. Admission refuses a launch whose resources overlap a
//!   reservation when either side writes.
//!
//! One critical section (`serialize`: a process-wide mutex and an exclusive
//! flock on the store's serial lock) makes each scan with the admission,
//! release or gated mutation it decides atomic, within a process and across
//! brokkr processes, holders of the global lock or not.
//!
//! A script-bench iteration is the one tied shape (`iteration`): an owner
//! lease brokkr alone holds, naming the run's inputs and the iteration's
//! private directory, and per child a borrow naming its owner, which the
//! child inherits instead. A held borrow pins its owner, so a free owner is
//! kept while any process can still use what it owns
//! (`reference/bench-resources.md`).
//!
//! The layer covers reserved child launches,
//! leftover scratch and verify output, worktrees, and the
//! iterations of a script bench of any project, and the recursive removals
//! of every configured directory such an iteration can sit under (any
//! project's measured scratch trees, the ingest outputs the retired nidhogg
//! commands left).
//! brokkr's own fixed-name state files stay outside it, so a lease store problem never stops them; a broken
//! store does keep those configured trees, which is the safe direction.
//!
//! The guarantee is for cooperating brokkr processes of one user on one host
//! sharing one `HOME` on a local filesystem with kernel `flock` semantics, the
//! scope of the global lock and the compile lease; it rests on a child
//! and every process it starts keeping the borrow descriptor it inherited
//! while it can still use the iteration. Other users, other hosts, bind-mount
//! aliases of one directory and an NFS `HOME` are outside it.

use crate::output::ConsoleSession;
mod guard;
mod iteration;
#[cfg(test)]
mod iteration_tests;
mod launch;
mod paths;
mod store;
pub(crate) use store::STORE_POLICIES;

pub(crate) use guard::{is_refusal, mutate, remove_dir_all, remove_file, remove_reserved_tree};
pub(crate) use iteration::{
    Call, ITERATION_DIR_PREFIX, Iteration, NameArea, Names, Preview, Spool, open_input,
};
pub(crate) use launch::{LaunchSpec, PRIVATE_DIR_PLACEHOLDER, ReadHold, hold_reads};
pub(crate) use store::Access;

use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Reclaim free leases with their private directories. Return one line for
/// each lease kept, saying why (`brokkr clean` prints them).
pub(crate) fn reclaim(console: &ConsoleSession) -> Vec<String> {
    let Some(store) = store() else {
        // A home from another realm would not identify leases we can reclaim.
        return Vec::new();
    };
    let _serial = match serialize() {
        Ok(serial) => serial,
        Err(e) => return vec![format!("launch leases were not reclaimed: {e}")],
    };
    let scan = store.scan(console);
    let root = store.root();
    let mut lines: Vec<String> = scan
        .reservations
        .iter()
        .map(|r| match &r.retained {
            None => format!(
                "launch lease {} is still held by a running process; kept",
                r.id
            ),
            Some(why) => format!(
                "launch lease {} kept: {why}; {}",
                r.id,
                lease_removal(root, &r.id)
            ),
        })
        .collect();
    lines.extend(scan.unknown.iter().map(|(id, reason)| match reason {
        store::Unknown::PossiblyHeld(why) => unknown_lease_message(root, id, why),
        store::Unknown::Free(why) => format!(
            "launch lease {id} is free but could not be reclaimed ({why}); {}",
            lease_removal(root, id)
        ),
    }));
    lines.extend(scan.residue.iter().map(|(id, ext, error)| {
        let path = root.join(format!("{id}.{ext}"));
        format!(
            "free lease residue at {} could not be removed ({error}); kept",
            crate::output::path(&path)
        )
    }));
    lines
}

fn lease_removal(root: &Path, id: &str) -> String {
    let prefix = root.join(format!("{id}."));
    let files = if prefix.to_str().is_some() {
        // Only the final wildcard should be expanded by the shell.
        let literal = crate::output::path(&prefix)
            .to_string()
            .replace('\'', "'\\''");
        let lead = if literal.starts_with('-') { "./" } else { "" };
        format!("file matching '{lead}{literal}'*")
    } else {
        // A lossy path cannot be pasted into a shell as the original bytes.
        format!("file starting with {id}. in {root:?}")
    };
    format!("once nothing uses its paths, remove every {files} by hand")
}

fn unknown_lease_message(root: &Path, id: &str, why: &str) -> String {
    let blocked = "launches, gated cleanup and script-bench iterations and their reclamation";
    // Store::classify uses "*" when reading the directory fails. No lease
    // has been identified for manual removal in that case.
    if id == "*" {
        return format!(
            "cannot inventory the launch lease store at {} ({why}). \
             Restore access to the store to unblock {blocked}",
            crate::output::path(root)
        );
    }
    format!(
        "launch lease {id} cannot be established ({why}); kept, and it blocks {blocked} \
         until resolved; {}",
        lease_removal(root, id)
    )
}

#[cfg(test)]
#[test]
fn store_inventory_failure_names_the_directory_without_removal_instructions() {
    let root = "/state with spaces/leases";
    let message = unknown_lease_message(Path::new(root), "*", "permission denied");
    assert!(message.contains(root));
    assert!(message.contains("permission denied"));
    assert!(message.contains("Restore access"));
    assert!(!message.contains('*'));
    assert!(!message.contains("remove"));
}

#[cfg(test)]
#[test]
fn per_lease_diagnostics_quote_the_literal_path_and_leave_one_glob() {
    let root = Path::new("/state with spaces/it's [$]/*/leases");
    let id = "0123456789abcdef0123456789abcdef";
    let removal = lease_removal(root, id);
    assert!(removal.contains(&format!(
        "'/state with spaces/it'\\''s [$]/*/leases/{id}.'*"
    )));
    let unknown = unknown_lease_message(root, id, "cannot open lock");
    assert!(unknown.ends_with(&removal));
    assert!(lease_removal(Path::new("-home/leases"), id).contains("'./-home/leases/"));
}

#[cfg(test)]
#[test]
fn a_non_utf8_store_path_is_described_without_a_lossy_glob() {
    use std::os::unix::ffi::OsStrExt as _;

    let root = Path::new(std::ffi::OsStr::from_bytes(b"/state/\xff/leases"));
    let id = "0123456789abcdef0123456789abcdef";
    let message = lease_removal(root, id);
    assert!(message.contains(&format!("file starting with {id}.")));
    assert!(message.ends_with(&format!("in {root:?} by hand")));
    assert!(!message.contains('*'));
}

static SERIAL: Mutex<()> = Mutex::new(());

/// The reservation critical section: the process-wide mutex, and an
/// exclusive flock on the store's serial lock, so a scan, an admission, a
/// release and the gated mutation that follows it are atomic across brokkr
/// processes too, including ones that do not hold the global brokkr lock (a
/// staged write in `brokkr guard --install`). Without a configured home,
/// the mutex alone preserves the local mutation gate. This invocation
/// cannot create leases, and a process with another home is outside the
/// reservation realm.
pub(super) struct Serial {
    // Declared first: the flock is released before the mutex.
    _flock: Option<std::fs::File>,
    _mutex: MutexGuard<'static, ()>,
}

/// Enter the critical section. Failing to take the store's serial lock fails
/// the operation, the safe direction: nothing is admitted or mutated without
/// the exclusion the decision rests on.
fn serialize() -> std::io::Result<Serial> {
    let mutex = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let flock = match store() {
        Some(store) => Some(store.serial_lock().map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("the launch lease store's serial lock: {e}"),
            )
        })?),
        None => None,
    };
    Ok(Serial {
        _flock: flock,
        _mutex: mutex,
    })
}

/// Resolve the reservation realm once, including an absent home. The first
/// successful open pins its directory for the rest of this invocation.
fn store() -> Option<&'static store::Store> {
    static STORE: OnceLock<Option<store::Store>> = OnceLock::new();
    STORE.get_or_init(invocation_store).as_ref()
}

fn invocation_store() -> Option<store::Store> {
    #[cfg(test)]
    {
        let root = crate::test_scratch::scratch("reservations", "process-store");
        Some(store::Store::at(root.clone(), root))
    }
    #[cfg(not(test))]
    {
        store::Store::user()
    }
}
