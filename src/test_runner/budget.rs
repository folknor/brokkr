//! Cancellable admission for parallel test slots and test-plan hash reads.

brokkr_policy::declare! {
    pub(crate) BUDGET_POLICIES in "src/test_runner/budget.rs" {
        const SLOT_POLL: Milliseconds = 100;
        "Test slot admission poll";
    }
}

use std::sync::{Condvar, Mutex, PoisonError};

use crate::error::DevError;

/// A counting semaphore for in-flight tests or artifact hash readers.
///
/// Claims are clamped to the whole budget by the caller, so a binary can
/// always eventually be admitted and the wait cannot deadlock on a claim
/// larger than the pool.
pub(crate) struct Budget {
    free: Mutex<u32>,
    released: Condvar,
}

impl Budget {
    pub(crate) fn new(total: u32) -> Self {
        Self {
            free: Mutex::new(total),
            released: Condvar::new(),
        }
    }

    pub(crate) fn acquire_until(
        &self,
        n: u32,
        stopped: impl Fn() -> bool,
    ) -> Result<BudgetPermit<'_>, DevError> {
        let mut free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if stopped() {
                return Err(DevError::Interrupted);
            }
            if *free >= n {
                *free -= n;
                return Ok(BudgetPermit {
                    budget: self,
                    slots: n,
                });
            }
            // A permit return wakes waiters. Poll as well because shutdown
            // and sibling abort can arrive with no permit about to return.
            (free, _) = self
                .released
                .wait_timeout(free, SLOT_POLL)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The holder owns the slots until drop, including when a worker unwinds.
/// Returning them on unwind lets the other workers drain the queue.
pub(crate) struct BudgetPermit<'a> {
    budget: &'a Budget,
    slots: u32,
}

impl Drop for BudgetPermit<'_> {
    fn drop(&mut self) {
        *self
            .budget
            .free
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += self.slots;
        self.budget.released.notify_all();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_budget_permit_returns_its_whole_slice_on_unwind() {
        let pool = Budget::new(8);
        let first = pool.acquire_until(5, || false).unwrap();
        let unwound = std::panic::catch_unwind(|| {
            let _second = pool.acquire_until(3, || false).unwrap();
            assert_eq!(*pool.free.lock().unwrap(), 0);
            std::panic::resume_unwind(Box::new("worker failed"));
        });
        assert!(unwound.is_err());
        assert_eq!(*pool.free.lock().unwrap(), 3);
        let second = pool.acquire_until(3, || false).unwrap();
        assert_eq!(*pool.free.lock().unwrap(), 0);
        drop((first, second));
        assert_eq!(*pool.free.lock().unwrap(), 8);
    }

    #[test]
    fn a_budget_wait_observes_stop_without_a_release() {
        let pool = Budget::new(8);
        let _permit = pool.acquire_until(5, || false).unwrap();
        let checked = std::cell::Cell::new(false);
        let result = pool.acquire_until(4, || checked.replace(true));
        assert!(matches!(result, Err(DevError::Interrupted)));
        assert_eq!(*pool.free.lock().unwrap(), 3);
    }
}
