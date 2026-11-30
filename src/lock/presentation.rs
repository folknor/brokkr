//! What lock status shows about a holder beyond its record: verified uptime
//! and the advisory same-agent hint.

use super::LockInfo;
use crate::process::{BootId, ProcIdentity};

/// One advisory line when the holder recorded the same codex thread id as
/// this process carries: almost always an earlier exec session of this very
/// agent, which an agent otherwise has no way to recognise from inside its
/// own sandbox. Advisory, because the id is an environment variable.
pub fn same_agent_hint(info: &LockInfo) -> Option<String> {
    let mine = crate::startup::var("CODEX_THREAD_ID")?;
    if mine.is_empty() || mine != info.identity.codex_thread {
        return None;
    }
    Some(format!(
        "the holder reports the same codex thread as this shell ({mine}): it is very likely one of \
         your own earlier commands, still running in another exec session. Wait for it, stop that \
         session, or run `brokkr kill` in its project (which cancels that project's queued \
         commands too)"
    ))
}

/// Get how long a verified process has been running, as a human-readable
/// string. `None` when identity verification fails - an unverified PID's
/// uptime is some other process's uptime (in the kthreadd case, the whole
/// machine's).
pub fn verified_uptime_for(identity: ProcIdentity, boot: &BootId) -> Option<String> {
    if !crate::process::verify_identity(identity, boot) {
        return None;
    }
    let rate = crate::process::clock_ticks_per_second()?;
    let start = crate::process::ticks_duration(identity.start().get(), rate);
    let elapsed = crate::process::uptime()?.checked_sub(start)?;
    crate::process::verify_identity(identity, boot).then(|| {
        crate::output::format_duration(std::time::Duration::from_secs(elapsed.as_secs()))
    })
}
