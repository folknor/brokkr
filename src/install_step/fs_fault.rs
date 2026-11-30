//! The test-only fault plan: a thread's next calls of one [`Op`] fail with
//! a chosen errno, without the call being made, so the failure is a hard
//! one before any effect. Each wrapper in [`super`] consults it just before
//! its system call and returns the error as it is, so the wrapper's own
//! reading of an errno (absent for `ENOENT`, unsupported for `ENOSYS`) is
//! skipped: sound for `EIO` and for `EINVAL` from a rename, which no wrapper
//! reinterprets, not for an errno one does. Registry files are written
//! through `atomic_write`, which has no failure injection hook. Removing a
//! record syncs the registry directory through `Dir::sync`, where faults
//! can fire.

use std::cell::RefCell;

use super::Op;

struct Plan {
    op: Op,
    /// Calls of `op` to let through before the first failure.
    skip: usize,
    /// Failures still to inject; `usize::MAX` for every call.
    fail: usize,
    errno: i32,
    fired: usize,
    renamed: usize,
}

thread_local! {
    static PLAN: RefCell<Option<Plan>> = const { RefCell::new(None) };
}

/// The plan, live until dropped, a panic included.
pub(in crate::install_step) struct Armed(());

impl Drop for Armed {
    fn drop(&mut self) {
        PLAN.with(|p| p.borrow_mut().take());
    }
}

impl Armed {
    /// How many failures were injected.
    pub(in crate::install_step) fn fired(&self) -> usize {
        PLAN.with(|p| p.borrow().as_ref().map_or(0, |p| p.fired))
    }

    /// How many renames the kernel performed.
    pub(in crate::install_step) fn renamed(&self) -> usize {
        PLAN.with(|p| p.borrow().as_ref().map_or(0, |p| p.renamed))
    }
}

pub(super) fn renamed() {
    PLAN.with(|p| {
        if let Some(plan) = p.borrow_mut().as_mut() {
            plan.renamed += 1;
        }
    });
}

/// Fail the call of `op` after the first `skip`, `fail` times, with
/// `errno`.
pub(in crate::install_step) fn arm(op: Op, skip: usize, fail: usize, errno: i32) -> Armed {
    PLAN.with(|p| {
        *p.borrow_mut() = Some(Plan {
            op,
            skip,
            fail,
            errno,
            fired: 0,
            renamed: 0,
        });
    });
    Armed(())
}

pub(super) fn hit(op: Op) -> Option<i32> {
    PLAN.with(|p| {
        let mut plan = p.borrow_mut();
        let plan = plan.as_mut()?;
        if plan.op == op && plan.fail > 0 {
            if plan.skip == 0 {
                if plan.fail != usize::MAX {
                    plan.fail -= 1;
                }
                plan.fired += 1;
                return Some(plan.errno);
            }
            plan.skip -= 1;
        }
        None
    })
}
