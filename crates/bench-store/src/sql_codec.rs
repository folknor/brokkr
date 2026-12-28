//! Typed projections onto the columns of the frozen bench schema. Keep
//! each projection beside its inverse so an admitted shape reads back.

use super::StoreError;
use super::document::{
    CaptureOutcome, CaptureStatus, ChildEnding, IterationOutcome, RunOutcome, StopWall,
};
use super::marks::Mark;

/// A stop's procedure, wall and boot interval.
pub(super) type StopFields<T> = (Option<T>, Option<i64>, Option<i64>);

macro_rules! tags {
    ($name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        enum $name { $($variant),+ }

        impl $name {
            fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }

            fn name(self) -> &'static str {
                match self { $(Self::$variant => $text,)+ }
            }
        }
    };
}

tags!(Outcome { Completed = "completed", Failed = "failed", Interrupted = "interrupted" });
tags!(Ending {
    Exited = "exited",
    Signalled = "signal",
    StopMarker = "stop_marker",
    Deadline = "deadline",
    Interrupted = "interrupted",
    WaitFailed = "wait_failed",
});
tags!(MarkKind {
    Retire = "retire",
    Unretire = "unretire",
    Invalidate = "invalidate",
    Revalidate = "revalidate",
    Rename = "rename",
});

impl RunOutcome {
    pub(super) fn columns(&self) -> (&'static str, Option<&str>) {
        match self {
            Self::Completed => (Outcome::Completed.name(), None),
            Self::Failed { reason } => (Outcome::Failed.name(), Some(reason)),
            Self::Interrupted => (Outcome::Interrupted.name(), None),
        }
    }

    pub(super) fn from_columns(kind: &str, reason: Option<String>) -> Option<Self> {
        match (Outcome::parse(kind)?, reason) {
            (Outcome::Completed, None) => Some(Self::Completed),
            (Outcome::Failed, Some(reason)) => Some(Self::Failed { reason }),
            (Outcome::Interrupted, None) => Some(Self::Interrupted),
            _ => None,
        }
    }
}

impl IterationOutcome {
    pub(super) fn columns(&self) -> (&'static str, Option<&str>, Option<&str>) {
        match self {
            Self::Completed { verdict } => (Outcome::Completed.name(), verdict.as_deref(), None),
            Self::Failed { reason } => (Outcome::Failed.name(), None, Some(reason)),
            Self::Interrupted => (Outcome::Interrupted.name(), None, None),
        }
    }

    pub(super) fn from_columns(
        kind: &str,
        verdict: Option<String>,
        reason: Option<String>,
    ) -> Option<Self> {
        match (Outcome::parse(kind)?, verdict, reason) {
            (Outcome::Completed, verdict, None) => Some(Self::Completed { verdict }),
            (Outcome::Failed, None, Some(reason)) => Some(Self::Failed { reason }),
            (Outcome::Interrupted, None, None) => Some(Self::Interrupted),
            _ => None,
        }
    }
}

impl ChildEnding {
    // A deadline's seconds span a u64, so they use decimal text.
    pub(super) fn columns(&self) -> (&'static str, Option<i64>, Option<String>) {
        match self {
            Self::Exited { code } => (Ending::Exited.name(), Some(i64::from(*code)), None),
            Self::Signalled { signal } => {
                (Ending::Signalled.name(), Some(i64::from(*signal)), None)
            }
            Self::StopMarker { marker, .. } => {
                (Ending::StopMarker.name(), None, Some(marker.clone()))
            }
            Self::Deadline { secs, nanos } => (
                Ending::Deadline.name(),
                Some(i64::from(*nanos)),
                Some(secs.to_string()),
            ),
            Self::Interrupted => (Ending::Interrupted.name(), None, None),
            Self::WaitFailed { reason } => (Ending::WaitFailed.name(), None, Some(reason.clone())),
        }
    }

    /// A stop's own columns, procedure, wall and boot interval: all NULL
    /// for every other ending, and for a stop stored before they existed.
    pub(super) fn stop_columns(&self) -> StopFields<&str> {
        self.stop().map_or((None, None, None), |stop| {
            (Some(&stop.procedure), Some(stop.wall_us), stop.boot_us)
        })
    }

    pub(super) fn from_columns(
        (kind, value, text): (String, Option<i64>, Option<String>),
        stop: StopFields<String>,
    ) -> Option<Self> {
        let kind = Ending::parse(&kind)?;
        let stop = match stop {
            (None, None, None) => None,
            (Some(procedure), Some(wall_us), boot_us) if matches!(kind, Ending::StopMarker) => {
                Some(StopWall {
                    procedure,
                    wall_us,
                    boot_us,
                })
            }
            _ => return None,
        };
        let ending = match (kind, value, text) {
            (Ending::Exited, Some(code), None) => Self::Exited {
                code: code.try_into().ok()?,
            },
            (Ending::Signalled, Some(signal), None) => Self::Signalled {
                signal: signal.try_into().ok()?,
            },
            (Ending::StopMarker, None, Some(marker)) => Self::StopMarker { marker, stop },
            (Ending::Deadline, Some(nanos), Some(secs)) => Self::Deadline {
                secs: secs.parse().ok()?,
                nanos: nanos.try_into().ok()?,
            },
            (Ending::Interrupted, None, None) => Self::Interrupted,
            (Ending::WaitFailed, None, Some(reason)) => Self::WaitFailed { reason },
            _ => return None,
        };
        ending.validate().ok()?;
        Some(ending)
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if matches!(self, Self::Deadline { nanos, .. } if *nanos >= 1_000_000_000) {
            return Err("deadline nanoseconds past a second".to_owned());
        }
        if self
            .stop()
            .is_some_and(|stop| stop.wall_us < 0 || stop.boot_us.is_some_and(|us| us < 0))
        {
            return Err("negative stop wall or boot interval".to_owned());
        }
        Ok(())
    }
}

impl CaptureOutcome {
    pub(super) fn columns(
        &self,
    ) -> Result<(&'static str, Option<&str>, Option<String>), StoreError> {
        let report = match self {
            Self::Captured { report } => Some(serde_json::to_string(report)?),
            _ => None,
        };
        Ok((self.status().name(), self.reason(), report))
    }

    pub(super) fn from_columns(
        kind: &str,
        reason: Option<String>,
        report: Option<String>,
    ) -> Result<Self, StoreError> {
        Ok(match (CaptureStatus::parse(kind), reason, report) {
            (Some(CaptureStatus::Captured), None, Some(report)) => Self::Captured {
                report: serde_json::from_str(&report)?,
            },
            (Some(CaptureStatus::Missing), None, None) => Self::Missing,
            (Some(CaptureStatus::Invalid), Some(reason), None) => Self::Invalid { reason },
            (Some(CaptureStatus::Unreadable), Some(reason), None) => Self::Unreadable { reason },
            (Some(CaptureStatus::OverBudget), None, None) => Self::OverBudget,
            _ => {
                return Err(StoreError::Failed(
                    "stored hotpath capture does not read back".into(),
                ));
            }
        })
    }
}

pub(super) type MarkFields<T> = (Option<T>, Option<T>, Option<T>, Option<T>);

impl Mark {
    pub(super) fn columns(&self) -> (&'static str, MarkFields<&str>) {
        let (kind, fields): (_, MarkFields<&str>) = match self {
            Self::Retire { name, reason } => {
                (MarkKind::Retire, (Some(name), None, None, Some(reason)))
            }
            Self::Unretire { name } => (MarkKind::Unretire, (Some(name), None, None, None)),
            Self::Invalidate { run, reason } => {
                (MarkKind::Invalidate, (None, None, Some(run), Some(reason)))
            }
            Self::Revalidate { run } => (MarkKind::Revalidate, (None, None, Some(run), None)),
            Self::Rename { from, to } => (MarkKind::Rename, (Some(from), Some(to), None, None)),
        };
        (kind.name(), fields)
    }

    pub(super) fn from_columns(kind: &str, fields: MarkFields<String>) -> Option<Self> {
        Some(match (MarkKind::parse(kind)?, fields) {
            (MarkKind::Retire, (Some(name), None, None, Some(reason))) => {
                Self::Retire { name, reason }
            }
            (MarkKind::Unretire, (Some(name), None, None, None)) => Self::Unretire { name },
            (MarkKind::Invalidate, (None, None, Some(run), Some(reason))) => {
                Self::Invalidate { run, reason }
            }
            (MarkKind::Revalidate, (None, None, Some(run), None)) => Self::Revalidate { run },
            (MarkKind::Rename, (Some(from), Some(to), None, None)) => Self::Rename { from, to },
            _ => return None,
        })
    }
}
