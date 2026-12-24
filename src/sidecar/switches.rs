//! Whole-process context switch totals built from per-thread readings.
//!
//! `/proc/PID/status` counts the thread-group leader's switches only, and
//! procfs has no unprivileged counter for the whole group, so the sampler
//! reads every thread's `status` and keeps what each one last showed. The
//! published totals are the retired sum plus every known thread's last
//! reading. They never decrease: a thread that goes missing from a walk
//! keeps its last reading, and a reading below the last one starts a new
//! thread under that id.
//!
//! What the totals miss, which `docs/commands/measure.md` states: a thread
//! never read, the switches after a thread's last read, and a reused thread
//! id whose first reading is at least its predecessor's, which merges the
//! two.

use std::collections::HashMap;

/// One thread's voluntary and non-voluntary switch counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Switches {
    pub(crate) vol: i64,
    pub(crate) nonvol: i64,
}

impl Switches {
    /// Both counters from a `status` file, or `None` unless both parse: one
    /// field read as zero would look like a reset.
    pub(crate) fn parse_status(contents: &str) -> Option<Self> {
        let mut vol = None;
        let mut nonvol = None;
        for line in contents.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key {
                "voluntary_ctxt_switches" => vol = value.trim().parse().ok(),
                "nonvoluntary_ctxt_switches" => nonvol = value.trim().parse().ok(),
                _ => {}
            }
        }
        Some(Self {
            vol: vol?,
            nonvol: nonvol?,
        })
    }

    fn saturating_add(self, other: Self) -> Self {
        Self {
            vol: self.vol.saturating_add(other.vol),
            nonvol: self.nonvol.saturating_add(other.nonvol),
        }
    }

    fn saturating_sub(self, other: Self) -> Self {
        Self {
            vol: self.vol.saturating_sub(other.vol),
            nonvol: self.nonvol.saturating_sub(other.nonvol),
        }
    }
}

/// The running per-thread state of one measured child.
#[derive(Debug, Default)]
pub(crate) struct ThreadSwitches {
    last: HashMap<u32, Switches>,
    total: Switches,
}

impl ThreadSwitches {
    /// Fold in one complete walk's readings and return the totals.
    pub(crate) fn observe(
        &mut self,
        readings: impl IntoIterator<Item = (u32, Switches)>,
    ) -> Switches {
        for (tid, now) in readings {
            let gain = match self.last.insert(tid, now) {
                // Either counter dropping means another thread: both of its
                // counters are new, the old thread's stay in the total.
                Some(prev) if now.vol < prev.vol || now.nonvol < prev.nonvol => now,
                Some(prev) => now.saturating_sub(prev),
                None => now,
            };
            self.total = self.total.saturating_add(gain);
        }
        self.total
    }

    /// The totals with nothing new read.
    pub(crate) const fn total(&self) -> Switches {
        self.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn s(vol: i64, nonvol: i64) -> Switches {
        Switches { vol, nonvol }
    }

    #[test]
    fn sums_threads_and_keeps_exited_ones() {
        let mut t = ThreadSwitches::default();
        assert_eq!(t.observe([(1, s(2, 1)), (2, s(10, 3))]), s(12, 4));
        assert_eq!(t.observe([(1, s(3, 1)), (2, s(15, 4))]), s(18, 5));
        // Thread 2 exits: its switches stay counted.
        assert_eq!(t.observe([(1, s(4, 1))]), s(19, 5));
        assert_eq!(t.total(), s(19, 5));
    }

    #[test]
    fn a_drop_in_either_counter_is_a_new_thread() {
        let mut t = ThreadSwitches::default();
        t.observe([(7, s(5, 5))]);
        assert_eq!(t.observe([(7, s(9, 1))]), s(14, 6));
        assert_eq!(t.observe([(7, s(10, 1))]), s(15, 6));
    }

    #[test]
    fn status_needs_both_counters() {
        let both = "Name:\tx\nvoluntary_ctxt_switches:\t12\nnonvoluntary_ctxt_switches:\t3\n";
        assert_eq!(Switches::parse_status(both), Some(s(12, 3)));
        assert_eq!(
            Switches::parse_status("voluntary_ctxt_switches:\t12\n"),
            None
        );
    }
}
