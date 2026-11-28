//! The `brokkr deps` phase list, and each phase's outcome and summary.

use serde::{Serialize, Serializer};

use super::DepsEvent;

macro_rules! phase_catalogue {
    ($($phase:ident => ($name:literal, $gating:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
        pub(super) enum Phase {
            $($phase),+
        }

        impl Phase {
            pub(super) const ALL: &[Self] = &[$(Self::$phase),+];

            pub(super) const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$phase => $name),+
                }
            }

            const fn is_gating(self) -> bool {
                match self {
                    $(Self::$phase => $gating),+
                }
            }
        }
    };
}

// Declaration order is report order. Only gating phases affect exit status.
phase_catalogue! {
    DuplicateVersion => ("duplicate_version", true),
    GitDependency => ("git_dependency", true),
    PathDependency => ("path_dependency", true),
    PublishCycle => ("publish_cycle", true),
    WorkspaceDep => ("workspace_dep", true),
    NativeCode => ("native_code", false),
    Outdated => ("outdated", false),
    Stale => ("stale", false),
}

impl Serialize for Phase {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

pub(super) struct PhaseOutcome {
    pub(super) phase: Phase,
    pub(super) events: Vec<DepsEvent>,
    state: PhaseState,
}

enum PhaseState {
    Ran,
    Skipped(String),
}

impl PhaseOutcome {
    pub(super) fn ran(phase: Phase, events: Vec<DepsEvent>) -> Self {
        Self {
            phase,
            events,
            state: PhaseState::Ran,
        }
    }

    pub(super) fn skipped(phase: Phase, reason: String, events: Vec<DepsEvent>) -> Self {
        Self {
            phase,
            events,
            state: PhaseState::Skipped(reason),
        }
    }

    pub(super) fn findings(&self) -> usize {
        match &self.state {
            PhaseState::Ran if self.phase.is_gating() => self.events.len(),
            _ => 0,
        }
    }

    pub(super) fn summary(&self) -> PhaseSummary {
        match &self.state {
            PhaseState::Ran => PhaseSummary {
                phase: self.phase,
                status: PhaseStatus::Ran,
                reason: None,
            },
            PhaseState::Skipped(reason) => PhaseSummary {
                phase: self.phase,
                status: PhaseStatus::Skipped,
                reason: Some(reason.clone()),
            },
        }
    }

    pub(super) fn did_run(&self) -> bool {
        matches!(&self.state, PhaseState::Ran)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PhaseStatus {
    Ran,
    Skipped,
}

#[derive(Serialize)]
pub(super) struct PhaseSummary {
    pub(super) phase: Phase,
    pub(super) status: PhaseStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<String>,
}
