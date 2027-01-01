//! Launch reservations protect script-bench inputs, outputs and private working
//! files from conflicting launches and brokkr mutations. Leases own disposable
//! resources and reclaim them only after their last holder exits.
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
//!   A script-bench call's borrow and a write claim own no private paths
//!   and are left unsynced (`store`).
//! - **Mutations take a claim.** `guard` refuses a change whose operand overlaps
//!   a reservation. Legacy scratch cleanup also preserves trees holding a
//!   pbfhogg backup. Launch admission refuses conflicts when either side writes.
//!
//! A transaction flocks the store's serial lock to decide which leases
//! can be admitted or reclaimed. A mutation or cleanup holds its own lease
//! flock while acting, leaving room for unrelated transactions.
//!
//! A script-bench iteration is the one tied shape (`iteration`): an owner
//! lease brokkr alone holds, naming the run's inputs and the iteration's
//! private directory, and per child a borrow naming its owner, which the
//! child inherits instead. A held borrow pins its owner, so a free owner is
//! kept while any process can still use what it owns
//! (`reference/bench-resources.md`).
//!
//! The layer covers reserved launches, worktree removal, and `brokkr clean`
//! across projects, including its fixed-name, configured and Cargo removals.
//! An unestablished live reservation can keep any of those candidates.
//!
//! The guarantee is for cooperating brokkr processes of one user on one host
//! sharing one `HOME` on a local filesystem with kernel `flock` semantics, the
//! scope of the global lock and the compile lease; it rests on a child
//! and every process it starts keeping the borrow descriptor it inherited
//! while it can still use the iteration. Other users, other hosts and an
//! NFS `HOME` are outside it.

use crate::output::ConsoleSession;
mod guard;
mod iteration;
#[cfg(test)]
mod iteration_tests;
mod launch;
mod paths;
#[cfg(test)]
pub(crate) const LEASE_VERSIONS: (u32, u32) =
    (store::RECORD_VERSION, store::DIRECTORY_RECORD_VERSION);
mod store;
pub(crate) use store::STORE_POLICIES;

pub(crate) use guard::{
    Mutation, is_refusal, remove_dir, remove_dir_all, remove_file, remove_reserved_tree,
};
#[cfg(test)]
pub(crate) use iteration::open_input;
pub(crate) use iteration::{
    Call, Iteration, NameArea, Names, Preview, Spool, SpoolStream, one_component,
};
pub(crate) use launch::{LaunchSpec, ReadHold, hold_reads};
pub(crate) use store::{Access, retained_iteration};

use std::path::Path;
use std::sync::OnceLock;

/// Reclaim free leases with their private directories. Report reclamation
/// failures and return whether there was anything to report.
pub(crate) fn reclaim(console: &ConsoleSession) -> bool {
    let Some(store) = store() else {
        return false;
    };
    let scan = match store.transaction().and_then(|tx| tx.scan(console)) {
        Ok((tx, scan)) => {
            drop(tx);
            scan
        }
        Err(e) => {
            console.warn(&format!("launch leases were not reclaimed: {e}"));
            return true;
        }
    };
    let root = store.root();
    let mut lines: Vec<String> = scan
        .reservations
        .iter()
        .filter_map(|r| {
            r.retained
                .as_ref()
                .map(|why| format!("launch lease {} kept: {why}", r.id))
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
    for line in &lines {
        console.warn(line);
    }
    if scan.reclaimed > 0 {
        console.run_msg(&format!(
            "reclaimed {}",
            crate::output::count(scan.reclaimed, "launch lease")
        ));
    }
    scan.reclaimed > 0 || !lines.is_empty()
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

/// Resolve the reservation realm once, including an absent home. The first
/// successful open pins its directory for the rest of this invocation.
fn store() -> Option<&'static store::Store> {
    static STORE: OnceLock<Option<store::Store>> = OnceLock::new();
    STORE.get_or_init(invocation_store).as_ref()
}

fn invocation_store() -> Option<store::Store> {
    #[cfg(test)]
    {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "process-store");
        Some(store::Store::at(root.clone(), root))
    }
    #[cfg(not(test))]
    {
        store::Store::user()
    }
}
