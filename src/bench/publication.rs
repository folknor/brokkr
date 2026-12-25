//! Retrying a request to the bench store, and the publication latch both
//! backends share (`reference/bench-store.md`, What a client owes the
//! contract).
//!
//! A matching acknowledgement settles a write. An uncertain attempt stays
//! uncertain across later refusals, since the earlier attempt may commit.

use crate::output::ConsoleSession;
brokkr_policy::declare! {
    pub(crate) PUBLICATION_POLICIES in "src/bench/publication.rs" {
        const LOCAL_WINDOW: Seconds = 3600;
        "Local bench publication admission window";
        const PUBLISH_WINDOW: Seconds = 120;
        "Remote bench publication deadline";
        const READ_WINDOW: Seconds = 20;
        "Remote bench read deadline";
        const PUBLISH_FIRST_DELAY: Milliseconds = 250;
        "Remote bench publication initial retry delay";
        const READ_FIRST_DELAY: Milliseconds = 250;
        "Remote bench read initial retry delay";
        const PUBLISH_MAX_DELAY: Seconds = 8;
        "Remote bench publication maximum retry delay";
        const READ_MAX_DELAY: Seconds = 4;
        "Remote bench read maximum retry delay";
        const STOP_POLL: Milliseconds = 50;
        "Bench publication stop poll";
        const LOCAL_ATTEMPTS: Count(u32) = 4;
        "Local bench publication attempt cap";
        const PUBLISH_ATTEMPTS: Count(u32) = 8;
        "Remote bench publication attempt cap";
        const READ_ATTEMPTS: Count(u32) = 6;
        "Remote bench read retry attempt cap";
    }
}

use std::time::{Duration, Instant};

use crate::error::DevError;

/// The retry window and attempt cap. Remote exchanges use only the time
/// remaining in the window; a synchronous local SQLite call runs to return.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy {
    /// Elapsed time available from the first attempt.
    pub(crate) window: Duration,
    /// Maximum attempts, the first included.
    pub(crate) attempts: u32,
    /// The pause before the second attempt, doubling up to `max_delay`.
    pub(crate) first_delay: Duration,
    pub(crate) max_delay: Duration,
}

impl Policy {
    /// The local store: a commit error is republished at once, a few times.
    pub(crate) const LOCAL: Self = Self {
        window: LOCAL_WINDOW,
        attempts: LOCAL_ATTEMPTS,
        first_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    };

    /// A results server, for a publication: a measured run is worth waiting
    /// for, and every retry is idempotent by its uuid.
    pub(crate) const PUBLISH: Self = Self {
        window: PUBLISH_WINDOW,
        attempts: PUBLISH_ATTEMPTS,
        first_delay: PUBLISH_FIRST_DELAY,
        max_delay: PUBLISH_MAX_DELAY,
    };

    /// A results server, for a read or the destination probe.
    pub(crate) const READ: Self = Self {
        window: READ_WINDOW,
        attempts: READ_ATTEMPTS,
        first_delay: READ_FIRST_DELAY,
        max_delay: READ_MAX_DELAY,
    };

    fn delay(self, made: u32) -> Duration {
        let doublings = made.saturating_sub(1).min(16);
        self.first_delay
            .saturating_mul(1 << doublings)
            .min(self.max_delay)
    }
}

/// Whether another attempt starts, counting every attempt made.
pub(crate) struct Admission {
    policy: Policy,
    started: Instant,
    made: u32,
}

impl Admission {
    pub(crate) fn new(policy: Policy) -> Self {
        Self {
            policy,
            started: Instant::now(),
            made: 0,
        }
    }

    /// Count an attempt about to be made.
    pub(crate) fn attempt(&mut self) {
        self.made += 1;
    }

    pub(crate) fn made(&self) -> u32 {
        self.made
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.policy.window.saturating_sub(self.started.elapsed())
    }

    /// After a retryable failure, wait only within the remaining budget.
    pub(crate) fn another(&self) -> Result<(), Halt> {
        if crate::shutdown::should_unwind() {
            return Err(Halt::Stopped);
        }
        let delay = self.policy.delay(self.made);
        if self.made >= self.policy.attempts || delay >= self.remaining() {
            return Err(Halt::Exhausted);
        }
        let until = Instant::now() + delay;
        while Instant::now() < until && !crate::shutdown::should_unwind() {
            std::thread::sleep(
                until
                    .saturating_duration_since(Instant::now())
                    .min(STOP_POLL),
            );
        }
        if crate::shutdown::should_unwind() {
            return Err(Halt::Stopped);
        }
        if self.remaining().is_zero() {
            return Err(Halt::Exhausted);
        }
        Ok(())
    }
}

/// Why no further attempt starts after a retryable failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Halt {
    /// A pending stop ended the retries.
    Stopped,
    /// No retry fits in the remaining budget.
    Exhausted,
}

/// Why a write's attempts ended without settling it, kept apart from the
/// last failure's message: a retryable failure can be followed by a stop or
/// by the end of the budget, and that failure did not end the retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    NotRetryable,
    Halted(Halt),
}

impl End {
    fn phrase(self) -> &'static str {
        match self {
            Self::NotRetryable => "this failure is non-retryable",
            Self::Halted(Halt::Stopped) => "a stop ended the retries",
            Self::Halted(Halt::Exhausted) => "the retry budget is exhausted",
        }
    }
}

/// Evidence about whether one failed attempt applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Application {
    ProvedUnapplied,
    Uncertain,
}

/// Failure proof and retryability are independent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub(crate) application: Application,
    pub(crate) retry: bool,
    pub(crate) message: String,
}

impl Failure {
    pub(crate) fn uncertain(retry: bool, message: String) -> Self {
        Self {
            application: Application::Uncertain,
            retry,
            message,
        }
    }
}

/// What a latched write is, as its messages name it.
pub(crate) struct Subject<'a> {
    /// `run UUID`, `mark UUID (retire NAME)`.
    pub(crate) named: &'a str,
    /// What to do once its outcome is unknown.
    pub(crate) uncertain_hint: &'a str,
}

impl Subject<'_> {
    /// A run's publication. The hint promises only what a lookup proves: a
    /// hit is a committed document under the uuid, not necessarily the one
    /// sent, and a miss settles nothing while an uncertain attempt may still
    /// commit. The full uuid is named because a short prefix can match
    /// other runs.
    pub(crate) fn run(uuid: &str) -> (String, String) {
        (
            format!("run {uuid}"),
            format!(
                "check for a committed run under this uuid with `brokkr results {uuid}`; \
                 if none is found, an uncertain attempt may still commit"
            ),
        )
    }
}

/// Publish run `uuid` to the store `place` names, one `attempt` at a time,
/// under `policy`, latching uncertainty.
pub(crate) fn publish(
    console: &ConsoleSession,
    uuid: &str,
    place: &str,
    policy: Policy,
    attempt: impl FnMut(Duration) -> Result<(), Failure>,
) -> Result<(), DevError> {
    let (named, uncertain_hint) = Subject::run(uuid);
    write(
        console,
        &Subject {
            named: &named,
            uncertain_hint: &uncertain_hint,
        },
        place,
        policy,
        attempt,
    )
}

/// Make one write request to the store `place` names, one `attempt` at a
/// time, under `policy`, latching uncertainty: the same request every time,
/// its request id included.
pub(crate) fn write<T>(
    console: &ConsoleSession,
    subject: &Subject<'_>,
    place: &str,
    policy: Policy,
    attempt: impl FnMut(Duration) -> Result<T, Failure>,
) -> Result<T, DevError> {
    write_from(console, subject, place, policy, Origin::Fresh, attempt)
}

/// Whether an earlier process may have sent this request already.
#[derive(Clone, Copy)]
pub(crate) enum Origin {
    /// Sent for the first time, so refusals alone prove it was never stored.
    Fresh,
    /// Sent again from the outbox, which can't say what became of the first
    /// send: refusals settle these attempts and nothing before them.
    Replay,
}

/// [`write()`], for a request that may be a replay.
pub(crate) fn write_from<T>(
    console: &ConsoleSession,
    subject: &Subject<'_>,
    place: &str,
    policy: Policy,
    origin: Origin,
    mut attempt: impl FnMut(Duration) -> Result<T, Failure>,
) -> Result<T, DevError> {
    let named = subject.named;
    let mut admission = Admission::new(policy);
    // Retain the latest uncertainty across later attempts that prove
    // non-application. Its attempt number distinguishes it from the last error.
    let mut uncertain: Option<(u32, String)> = None;
    let (last, end) = loop {
        admission.attempt();
        match attempt(admission.remaining()) {
            Ok(confirmed) => {
                if let Some((_, why)) = &uncertain {
                    console.bench_msg(&format!(
                        "{named} stored at {place} on attempt {}, after an attempt whose outcome was unknown ({why})",
                        admission.made()
                    ));
                }
                return Ok(confirmed);
            }
            Err(Failure {
                application,
                retry,
                message,
            }) => {
                let made = admission.made();
                match application {
                    Application::ProvedUnapplied => {}
                    Application::Uncertain => uncertain = Some((made, message.clone())),
                }
                if !retry {
                    break (message, End::NotRetryable);
                }
                if let Err(halt) = admission.another() {
                    break (message, End::Halted(halt));
                }
            }
        }
    };
    let made = admission.made();
    let attempts = crate::output::count(usize::try_from(made).unwrap_or(usize::MAX), "attempt");
    let reason = end.phrase();
    Err(DevError::Database(match uncertain {
        Some((unknown_on, why)) => {
            // The final failure is named too when another attempt made it,
            // so the refusal that ended the retries is not hidden behind
            // the uncertain one.
            let final_failure = if unknown_on == made {
                String::new()
            } else {
                format!("attempt {made} failed: {last}; ")
            };
            format!(
                "{named} may or may not have been stored at {place} (outcome unknown on attempt {unknown_on}, after {attempts}): {why}; {final_failure}{reason}; {}",
                subject.uncertain_hint
            )
        }
        None if matches!(origin, Origin::Replay) => format!(
            "{named} may or may not have been stored at {place} (outcome unknown before replay, {attempts}): {last}; {reason}; {}",
            subject.uncertain_hint
        ),
        None => format!("{named} was not stored at {place} ({attempts}): {last}; {reason}"),
    }))
}

/// A local store error as an attempt, by the kind it travels as on the
/// wire: the same latch serves both backends.
pub(crate) fn local_attempt<T>(
    result: Result<T, &brokkr_bench_store::StoreError>,
) -> Result<T, Failure> {
    result.map_err(|error| {
        let kind = brokkr_bench_store::wire::Kind::of(error);
        Failure {
            application: if kind.unapplied() {
                Application::ProvedUnapplied
            } else {
                Application::Uncertain
            },
            retry: kind.retry(),
            message: error.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const QUICK: Policy = Policy {
        window: Duration::from_secs(60),
        attempts: 3,
        first_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
    };

    fn failed(unapplied: bool, retry: bool, message: &str) -> Result<(), Failure> {
        Err(Failure {
            application: if unapplied {
                Application::ProvedUnapplied
            } else {
                Application::Uncertain
            },
            retry,
            message: message.into(),
        })
    }

    /// Run the latch over scripted attempts; the error text, and how many
    /// attempts it made.
    fn script(
        console: &crate::output::ConsoleSession,
        policy: Policy,
        attempts: Vec<Result<(), Failure>>,
    ) -> (Result<(), String>, usize) {
        let mut queue = std::collections::VecDeque::from(attempts);
        let mut made = 0;
        let result = publish(console, "u", "the store", policy, |_| {
            made += 1;
            queue.pop_front().unwrap()
        });
        (result.map_err(|e| e.to_string()), made)
    }

    #[test]
    fn a_refusal_before_any_uncertainty_is_not_stored_and_final() {
        let console = &crate::output::ConsoleSession::new();
        let (result, made) = script(console, QUICK, vec![failed(true, false, "refused: bad")]);
        let error = result.unwrap_err();
        assert!(
            error.contains("run u was not stored at the store") && error.contains("refused: bad"),
            "{error}"
        );
        assert_eq!(made, 1);
    }

    #[test]
    fn uncertainty_survives_later_refusals_and_names_the_uncertain_attempt() {
        let console = &crate::output::ConsoleSession::new();
        let (result, made) = script(
            console,
            QUICK,
            vec![
                failed(false, true, "commit_uncertain: disk"),
                failed(true, true, "busy"),
                failed(true, false, "conflict"),
            ],
        );
        let error = result.unwrap_err();
        assert!(error.contains("may or may not have been stored"), "{error}");
        assert!(
            error.contains(
                "outcome unknown on attempt 1, after 3 attempts): commit_uncertain: disk"
            ),
            "{error}"
        );
        assert!(
            error.contains("attempt 3 failed: conflict; this failure is non-retryable"),
            "{error}"
        );
        assert_eq!(made, 3);
    }

    #[test]
    fn an_uncertain_final_attempt_is_named_once_with_the_spent_budget() {
        let console = &crate::output::ConsoleSession::new();
        let (result, _) = script(
            console,
            QUICK,
            vec![
                failed(false, true, "reset"),
                failed(false, true, "reset"),
                failed(false, true, "reset"),
            ],
        );
        let error = result.unwrap_err();
        assert!(
            error
                .contains("on attempt 3, after 3 attempts): reset; the retry budget is exhausted;"),
            "{error}"
        );
        assert!(!error.contains("failed:"), "{error}");
    }

    #[test]
    fn only_a_success_settles_an_uncertain_publication() {
        let console = &crate::output::ConsoleSession::new();
        let (result, made) = script(
            console,
            QUICK,
            vec![
                failed(false, true, "connection reset"),
                failed(true, true, "busy"),
                Ok(()),
            ],
        );
        result.unwrap();
        assert_eq!(made, 3);
    }

    #[test]
    fn uncertainty_cannot_extend_the_window() {
        let console = &crate::output::ConsoleSession::new();
        let closed = Policy {
            window: Duration::ZERO,
            ..QUICK
        };
        let (result, made) = script(console, closed, vec![failed(false, true, "reset")]);
        assert!(result.unwrap_err().contains("may or may not"));
        assert_eq!(made, 1);
    }

    #[test]
    fn a_local_store_error_travels_as_its_wire_kind() {
        use brokkr_bench_store::StoreError;
        assert_eq!(local_attempt(Ok(())), Ok(()));
        assert_eq!(
            local_attempt::<()>(Err(&StoreError::CommitUncertain("x".into()))),
            failed(
                false,
                true,
                &StoreError::CommitUncertain("x".into()).to_string()
            )
        );
        assert!(matches!(
            local_attempt::<()>(Err(&StoreError::Failed("x".into()))),
            Err(Failure {
                application: Application::ProvedUnapplied,
                retry: true,
                ..
            })
        ));
        assert!(matches!(
            local_attempt::<()>(Err(&StoreError::Conflict { uuid: "u".into() })),
            Err(Failure {
                application: Application::ProvedUnapplied,
                retry: false,
                ..
            })
        ));
    }
}
