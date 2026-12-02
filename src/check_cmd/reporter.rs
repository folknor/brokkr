//! The output policy of the shared diagnostics pipeline: `Check { commands }`
//! for `brokkr check`, `Clippy` for `brokkr clippy`.

use crate::output::ConsoleSession;
/// The audience and output policy for the shared diagnostic pipeline.
#[derive(Debug, Clone, Copy)]
pub(super) enum Reporter {
    Check { commands: bool },
    Clippy,
}

impl Reporter {
    pub(super) fn config_note(self, console: &ConsoleSession, line: &str) {
        match self {
            Self::Check { .. } => console.detail(line),
            Self::Clippy => console.run_msg(line),
        }
    }

    pub(super) fn diagnostic_invocation(
        self,
        console: &ConsoleSession,
        shape: &str,
        command: &str,
    ) {
        match self {
            Self::Check { commands } => announce_sweep(console, shape, Some(command), commands),
            Self::Clippy => console.status(shape),
        }
    }

    pub(super) fn failed_invocation(
        self,
        console: &ConsoleSession,
        phase: Phase,
        label: &str,
        shape: &str,
        command: &str,
    ) {
        if matches!(self, Self::Clippy) {
            console.error(&format!("{}: {shape}", phase_sweep_tag(phase, label)));
            console.error(&format!("failing command: {command}"));
        }
    }

    pub(super) fn allow_notice(
        self,
        console: &ConsoleSession,
        blanket: &[crate::config::check::LintName],
        exact_summary: Option<&str>,
    ) {
        if !blanket.is_empty() {
            let names: Vec<&str> = blanket
                .iter()
                .map(crate::config::check::LintName::as_str)
                .collect();
            let line = format!("clippy: allowing {} ([lints] allow)", names.join(", "));
            match self {
                Self::Check { commands: true } => console.run_msg(&line),
                Self::Check { commands: false } | Self::Clippy => console.detail(&line),
            }
        }
        if let Some(summary) = exact_summary {
            let line = format!("clippy: allowing {summary} ([lints] allow_exact)");
            match self {
                Self::Check { commands: true } | Self::Clippy => console.run_msg(&line),
                Self::Check { commands: false } => console.detail(&line),
            }
        }
    }

    pub(super) fn green_line(self, console: &ConsoleSession, line: &str) {
        if matches!(self, Self::Check { .. }) {
            console.run_msg(line);
        }
    }

    pub(super) fn command_after_success(self, console: &ConsoleSession, command: &str) {
        if matches!(self, Self::Clippy) {
            console.run_msg(command);
        }
    }
}

use super::{Phase, announce_sweep};

/// `phase sweep-label`, or just `phase` when the sweep is labelled after it:
/// `brokkr clippy`'s ad-hoc sweep is labelled "clippy", and `clippy clippy:`
/// says the one fact twice.
pub(super) fn phase_sweep_tag(phase: Phase, label: &str) -> String {
    if label == phase.as_str() {
        phase.as_str().to_owned()
    } else {
        format!("{} {label}", phase.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{Phase, phase_sweep_tag};

    /// A sweep labelled after its phase names the phase once.
    #[test]
    fn a_sweep_labelled_after_its_phase_does_not_stutter() {
        assert_eq!(phase_sweep_tag(Phase::Clippy, "clippy"), "clippy");
        assert_eq!(phase_sweep_tag(Phase::Clippy, "default"), "clippy default");
    }
}
