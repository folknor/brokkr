//! Which script checks this run could not judge the ordinary way: those the
//! kernel let brokkr put under no restriction, which never ran, and those that
//! ran under the fallback (`crate::process::landlocked`).
//!
//! Each is recorded the moment its answer is known, apart from what its stage
//! returns, so a later spawn error, a failing sibling or a stop can't lose it.
//! A stage never fails over one. The verdict asks this ledger instead.

use std::cell::RefCell;

use crate::config::{ScriptCheck, Stage};
use crate::output::ConsoleSession;
use crate::script_check::{Outcome, Run};

/// An entry that never ran.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(super) struct NotRun {
    name: String,
    stage: &'static str,
    /// One per restriction tried.
    reasons: Vec<String>,
}

/// An entry that ran under the fallback.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(super) struct Fallback {
    name: String,
    stage: &'static str,
    passed: bool,
}

/// Used from the foreground thread alone: a background worker returns its
/// answer to the join.
#[derive(Default)]
pub(super) struct ScriptLedger {
    seen: RefCell<ScriptGaps>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ScriptGaps {
    pub(super) not_run: Vec<NotRun>,
    pub(super) fallback: Vec<Fallback>,
}

impl ScriptLedger {
    /// Record what became of `check`, and return its outcome if it ran.
    pub(super) fn observe(
        &self,
        console: &ConsoleSession,
        check: &ScriptCheck,
        run: Run,
    ) -> Option<Outcome> {
        let (name, stage) = (check.name.clone(), stage_name(check.stage));
        let mut seen = self.seen.borrow_mut();
        match run {
            Run::Judged(outcome) => {
                if outcome.fallback {
                    let passed = outcome.passed;
                    seen.fallback.push(Fallback {
                        name,
                        stage,
                        passed,
                    });
                }
                Some(outcome)
            }
            Run::Refused(reasons) => {
                console.warn(&format!(
                    "script-check: {name} was not run ({})",
                    reasons.join("; ")
                ));
                seen.not_run.push(NotRun {
                    name,
                    stage,
                    reasons,
                });
                None
            }
        }
    }

    /// Hand over what was recorded, once every stage has ended.
    pub(super) fn take_gaps(&self) -> ScriptGaps {
        self.seen.take()
    }
}

impl ScriptGaps {
    /// Whether a run whose phases passed is still incomplete. A certificate
    /// promises the environment the gate was written for, so under a complete
    /// claim an entry that ran under the fallback leaves it incomplete too.
    pub(super) fn leave_incomplete(&self, complete_claim: bool) -> bool {
        !self.not_run.is_empty() || (complete_claim && !self.fallback.is_empty())
    }

    /// What an incomplete run says after its verdict, ending in what to do.
    pub(super) fn explain(&self, complete_claim: bool) -> Vec<String> {
        let mut lines = Vec::new();
        for entry in &self.not_run {
            lines.push(format!(
                "script-check {} ({}) did not run: {}",
                entry.name,
                entry.stage,
                entry.reasons.join("; ")
            ));
        }
        if complete_claim {
            for entry in &self.fallback {
                lines.push(format!(
                    "script-check {} ({}) passed without the read-only mount view that a \
                     certifying check needs",
                    entry.name, entry.stage
                ));
            }
        }
        lines.push("All other checks that ran passed.".into());
        lines.push(if self.not_run.is_empty() {
            "This environment can't certify the check. Do not edit brokkr.toml and do not work \
             around it. Stop, and tell the user that the check has to be certified outside this \
             sandbox."
                .into()
        } else {
            "This environment is the cause, not the script or the project. Do not edit \
             brokkr.toml and do not work around it. Stop, and tell the user which script checks \
             could not run here."
                .into()
        });
        lines
    }

    /// The names of the entries that ran under the fallback, for the one line
    /// an ordinary passing run says about them.
    pub(super) fn fallback_line(&self) -> Option<String> {
        if self.fallback.is_empty() {
            return None;
        }
        let names: Vec<&str> = self.fallback.iter().map(|f| f.name.as_str()).collect();
        Some(format!(
            "script-check: the kernel allows no read-only mount view here, so these ran under \
             Landlock and a system call filter: {}",
            names.join(", ")
        ))
    }
}

const fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::PreClippy => "pre-clippy",
        Stage::PreTest => "pre-test",
        Stage::PostTest => "post-test",
        Stage::Background => "background",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn check(rest: &str) -> ScriptCheck {
        toml::from_str(&format!(
            "name = 'gate'\ncommand = 'true'\nexpect = 'ok'\n{rest}"
        ))
        .unwrap()
    }

    #[test]
    fn a_refusal_is_kept_with_its_stage_and_blocks_every_claim() {
        let console = &ConsoleSession::new();
        let ledger = ScriptLedger::default();
        let refused = Run::Refused(vec!["no view".into(), "no Landlock".into()]);
        let ran = ledger.observe(console, &check("stage = 'post-test'"), refused);
        assert!(ran.is_none());
        let gaps = ledger.take_gaps();
        assert!(gaps.leave_incomplete(false) && gaps.leave_incomplete(true));
        let text = gaps.explain(false).join("\n");
        for part in ["gate (post-test)", "no view; no Landlock", "tell the user"] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!text.contains("writes = true"), "{text}");
    }

    #[test]
    fn a_fallback_run_only_blocks_a_complete_claim() {
        let gaps = ScriptGaps {
            fallback: vec![Fallback {
                name: "gate".into(),
                stage: "pre-test",
                passed: true,
            }],
            ..ScriptGaps::default()
        };
        assert!(!gaps.leave_incomplete(false));
        assert!(gaps.leave_incomplete(true));
        assert!(!gaps.explain(true).join("\n").contains("did not run"));
        assert!(!ScriptGaps::default().leave_incomplete(true));
    }
}
