//! Pidfd-backed verified signalling and `ReaperExemptions`, the process-tree
//! boundary the stray reap and the orphan reap share.

use std::collections::{HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use super::{BootId, ProcIdentity, ProcStat, identity_matches, pidfd};

brokkr_policy::declare! {
    pub(crate) REAP_POLICIES in "src/process/reap.rs" {
        /// The two token-based reapers retry forks from an earlier census and always
        /// rescan before retiring a registration. They share a per-pass settle limit.
        pub(crate) const MARKER_REAP_PASSES: Count(usize) = 3;
        "Marker reap pass cap";
        pub(crate) const MARKER_SETTLE_BUDGET: Seconds = 1;
        "Marker reap settle budget";
        pub(crate) const REAP_SAMPLE_LIMIT: Count(usize) = 8;
        "Reap diagnostics sample cap";
        pub(super) const POLL: Milliseconds = 5;
        "Process reap settle poll";
    }
}

/// Wait for the selected generations to finish dying. Keeping all of their
/// pidfds open could exhaust the descriptor table and prevent later signals.
/// The start ticks are checked on every poll, and this never sends a signal.
pub(crate) fn settle_identified(processes: &[ProcIdentity], budget: Duration) {
    let started = Instant::now();
    while started.elapsed() < budget
        && processes.iter().any(|identity| {
            ProcStat::read(identity.pid()).is_ok_and(|stat| {
                stat.identity() == *identity && !matches!(stat.state(), 'Z' | 'X')
            })
        })
    {
        std::thread::sleep(POLL.min(budget.saturating_sub(started.elapsed())));
    }
}

/// Counts every failure while retaining a fixed number of diagnostic samples.
#[derive(Default, Debug)]
pub(crate) struct ReapFailures {
    count: usize,
    samples: Vec<String>,
}

impl ReapFailures {
    pub(crate) fn record(&mut self, describe: impl FnOnce() -> String) {
        self.count += 1;
        if self.samples.len() < REAP_SAMPLE_LIMIT {
            self.samples.push(describe());
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }
}

impl std::fmt::Display for ReapFailures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.samples.join(", "))?;
        let omitted = self.count - self.samples.len();
        if omitted > 0 {
            write!(f, ", {omitted} more")?;
        }
        Ok(())
    }
}

/// Why an identity could not be bound to a pidfd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidfdRefusal {
    /// Recorded tokens do not describe a process visible in this scope.
    Unverified,
    /// The OS error code from a failed `pidfd_open`.
    OpenFailed(libc::c_int),
    /// The PID changed generation while the pidfd was being opened.
    IdentityChanged,
}

impl std::fmt::Display for PidfdRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unverified => f.write_str("could not verify the process identity"),
            Self::OpenFailed(errno) => write!(
                f,
                "could not open a pidfd ({})",
                std::io::Error::from_raw_os_error(*errno)
            ),
            Self::IdentityChanged => f.write_str("process changed identity during verification"),
        }
    }
}

/// A process identity pinned to its kernel pidfd.
pub struct VerifiedProcess {
    identity: ProcIdentity,
    pidfd: OwnedFd,
}

impl VerifiedProcess {
    /// Verify a process around pidfd creation. When supplied, the boot token
    /// must name this kernel before the numeric identity is examined.
    pub fn open(
        identity: ProcIdentity,
        expected_boot: Option<&BootId>,
    ) -> Result<Self, PidfdRefusal> {
        if let Some(expected) = expected_boot
            && super::local_boot_id().as_ref() != Some(expected)
        {
            return Err(PidfdRefusal::Unverified);
        }
        if !identity_matches(identity) {
            return Err(PidfdRefusal::Unverified);
        }
        let pidfd = pidfd::open(identity.pid().get()).map_err(PidfdRefusal::OpenFailed)?;
        if !identity_matches(identity) {
            return Err(PidfdRefusal::IdentityChanged);
        }
        Ok(Self { identity, pidfd })
    }

    pub const fn identity(&self) -> ProcIdentity {
        self.identity
    }

    pub fn send_signal(&self, signal: libc::c_int) -> std::io::Result<bool> {
        pidfd::signal_process(&self.pidfd, signal)
    }

    /// Test whether the process behind this descriptor has exited.
    pub(crate) fn has_exited(&self) -> std::io::Result<bool> {
        loop {
            match pidfd::wait(&self.pidfd, Duration::ZERO) {
                pidfd::PidfdWait::Exited => return Ok(true),
                pidfd::PidfdWait::TimedOut => return Ok(false),
                pidfd::PidfdWait::Interrupted => {}
                pidfd::PidfdWait::Failed(error) => return Err(error),
            }
        }
    }

    pub(crate) fn signal_group(
        &self,
        signal: libc::c_int,
    ) -> Result<pidfd::GroupDelivery, libc::c_int> {
        pidfd::signal_group(&self.pidfd, signal)
    }

    pub fn into_pidfd(self) -> OwnedFd {
        self.pidfd
    }
}

/// Whether `child` is a child of the `parent` generation now. A census joins
/// rows by PID, and even a plausible age order can pair a child with an earlier
/// or later user of its parent's number, so the child is read again while a
/// pidfd binds that number. An error is a link nobody can confirm any more:
/// the parent exited, or a row could not be read, while the child lives on. A
/// child that is gone has no link.
pub(crate) fn is_child_of(parent: ProcIdentity, child: ProcIdentity) -> std::io::Result<bool> {
    let linked = || -> std::io::Result<bool> {
        let pinned = VerifiedProcess::open(parent, None)
            .map_err(|refusal| std::io::Error::other(refusal.to_string()))?;
        let now = ProcStat::read(child.pid())?;
        // An exiting parent hands its children on, so a link that no longer
        // reads is a mismatch only while the parent is still there.
        if pinned.has_exited()? {
            return Err(std::io::Error::other("parent exited during verification"));
        }
        Ok(now.identity() == child && now.parent() == Some(parent.pid()))
    };
    match linked() {
        Err(_) if generation(child) == Generation::Gone => Ok(false),
        result => result,
    }
}

/// The result of signalling a verified process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Signalled,
    /// Nothing to signal: the generation is proven gone.
    Exited,
    /// No signal was sent and the generation may still be running. Only the
    /// evidence [`generation`] accepts separates this from `Exited`, so every
    /// caller treats it as a failure.
    Unverified,
}

impl Delivery {
    /// The delivery to an identity that could not be bound to a pidfd.
    const fn unsent(generation: Generation) -> Self {
        match generation {
            Generation::Gone => Self::Exited,
            Generation::Present | Generation::Unknown => Self::Unverified,
        }
    }
}

/// Bind a process identity to a pidfd and deliver a signal through that fd.
/// A process that could not be verified is reported without sending a signal.
pub fn kill_verified(identity: ProcIdentity, signal: libc::c_int) -> std::io::Result<Delivery> {
    let process = match VerifiedProcess::open(identity, None) {
        Ok(process) => process,
        Err(PidfdRefusal::OpenFailed(libc::ESRCH)) => return Ok(Delivery::Exited),
        Err(PidfdRefusal::OpenFailed(errno)) => {
            return Err(std::io::Error::from_raw_os_error(errno));
        }
        Err(PidfdRefusal::Unverified | PidfdRefusal::IdentityChanged) => {
            return Ok(Delivery::unsent(generation(identity)));
        }
    };
    process.send_signal(signal).map(|sent| {
        if sent {
            Delivery::Signalled
        } else {
            Delivery::Exited
        }
    })
}

/// What can be proved about a recorded process generation from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Generation {
    /// `/proc` shows the recorded start ticks: the generation still exists
    /// (a zombie included - a zombie thread-group leader can still have
    /// running threads, so it is not proof of exit).
    Present,
    /// Positive evidence that the recorded generation no longer exists: the
    /// pid's stat shows different start ticks, or `pidfd_open` reports
    /// `ESRCH` (no such pid in this namespace at all).
    Gone,
    /// Nothing provable: `/proc` could not be read (hidepid, permissions)
    /// and the kernel still knows the pid. Callers must treat this as a
    /// possibly live process of theirs.
    Unknown,
}

/// Classify a recorded generation. A missing `/proc` entry alone is never
/// `Gone`: procfs visibility filtering (`hidepid`) hides live processes, so
/// absence is confirmed through `pidfd_open`, which does not go through
/// procfs. The caller supplies the boot and namespace scope that give the
/// numbers their meaning.
pub fn generation(identity: ProcIdentity) -> Generation {
    match ProcStat::read(identity.pid()) {
        Ok(stat) if stat.identity() == identity => Generation::Present,
        Ok(_) => Generation::Gone,
        Err(_) => match pidfd::open(identity.pid().get()) {
            Err(libc::ESRCH) => Generation::Gone,
            _ => Generation::Unknown,
        },
    }
}

/// Shared process-tree exclusions for reapers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaperExemptions {
    pids: HashSet<u32>,
}

impl ReaperExemptions {
    /// Build the self/ancestor/descendant set from `(pid, ppid)` pairs.
    pub fn from_parent_pairs(me: u32, parent_pairs: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let parents: HashMap<u32, u32> = parent_pairs.into_iter().collect();
        let mut pids = HashSet::from([me]);

        let mut cursor = me;
        while let Some(&parent) = parents.get(&cursor) {
            if parent == 0 || parent == cursor || !pids.insert(parent) {
                break;
            }
            cursor = parent;
        }

        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&pid, &parent) in &parents {
            if parent != 0 && parent != pid {
                children.entry(parent).or_default().push(pid);
            }
        }
        let mut pending = vec![me];
        while let Some(parent) = pending.pop() {
            if let Some(descendants) = children.get(&parent) {
                for &child in descendants {
                    if pids.insert(child) {
                        pending.push(child);
                    }
                }
            }
        }
        Self { pids }
    }

    pub fn contains(&self, pid: u32) -> bool {
        self.pids.contains(&pid)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::process::{Pid, StartTicks};

    /// This process is present; its pid under other start ticks is a gone
    /// generation; a pid no process has is gone by `ESRCH`.
    #[test]
    fn generation_needs_positive_evidence() {
        let me = ProcStat::read_self().unwrap().identity();
        assert_eq!(generation(me), Generation::Present);
        let other = ProcIdentity::new(me.pid(), StartTicks::new(me.start().get() + 1));
        assert_eq!(generation(other), Generation::Gone);
        let absent = ProcIdentity::new(Pid::new(2_147_483_646).unwrap(), me.start());
        assert_eq!(generation(absent), Generation::Gone);
    }

    /// Only a proven departure excuses a signal that was never sent. Signal 0
    /// keeps the real call harmless.
    #[test]
    fn an_unsent_signal_needs_positive_evidence_of_departure() {
        assert_eq!(Delivery::unsent(Generation::Present), Delivery::Unverified);
        assert_eq!(Delivery::unsent(Generation::Unknown), Delivery::Unverified);
        let me = ProcStat::read_self().unwrap().identity();
        let replaced = ProcIdentity::new(me.pid(), StartTicks::new(me.start().get() + 1));
        assert_eq!(kill_verified(replaced, 0).unwrap(), Delivery::Exited);
        assert_eq!(kill_verified(me, 0).unwrap(), Delivery::Signalled);
    }

    #[test]
    fn a_link_is_confirmed_against_the_parent_generation() {
        let me = ProcStat::read_self().unwrap();
        let parent = ProcStat::read(me.parent().unwrap()).unwrap().identity();
        assert!(parent.could_have_forked(me.identity()));
        assert!(!me.identity().could_have_forked(me.identity()));
        assert!(is_child_of(parent, me.identity()).unwrap());
        assert!(!is_child_of(me.identity(), parent).unwrap());
        // The parent's number under another generation confirms nothing.
        let reused = ProcIdentity::new(parent.pid(), StartTicks::new(parent.start().get() + 1));
        assert!(is_child_of(reused, me.identity()).is_err());
    }
}
