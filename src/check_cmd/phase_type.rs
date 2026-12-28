//! `Phase`, the check phases, and the facts each one has: its name and label,
//! whether a profile may skip it, whether it runs on a prose-only tree, its
//! time ceiling, its cargo verb and which lints it judges. `PhaseFailure`
//! tags an error with the phase it failed in.

/// A check phase. Cargo environment failures may be tagged with one, but the
/// phase identity and its policy belong to the check command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Gremlins,
    Header,
    Textlint,
    Manifest,
    Bench,
    ScriptCheck,
    DependencyRules,
    PublishCycle,
    Clippy,
    Rustdoc,
    Prepare,
    Test,
    Coverage,
    MemberCheck,
    FixtureLint,
}

impl Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gremlins => "gremlins",
            Self::Header => "header",
            Self::Textlint => "textlint",
            Self::Manifest => "manifest",
            Self::Bench => "bench",
            Self::ScriptCheck => "script_check",
            Self::DependencyRules => "dependency_rules",
            Self::PublishCycle => "publish_cycle",
            Self::Clippy => "clippy",
            Self::Rustdoc => "rustdoc",
            Self::Prepare => "prepare",
            Self::Test => "test",
            Self::Coverage => "coverage",
            Self::MemberCheck => "member_check",
            Self::FixtureLint => "fixture_lint",
        }
    }
}

/// Whether a phase may run before `brokkr check` holds the lock.
///
/// # The early phases must stay cheap
///
/// A check can wait half an hour for the lock, so the phases that only read
/// run once before it queues (`preflight.rs`). They run beside whatever holds
/// the lock, a benchmark included, and in every waiting check at once. So an
/// early phase builds nothing, writes nothing and takes seconds at most for
/// the whole set. Its only children are Git reads, `cargo metadata --no-deps`
/// and read-only script checks. A phase that needs more is `Locked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Early {
    /// Reads project files and nothing else.
    Scan,
    /// Runs the `pre-clippy` entries that may not write, up to the first that
    /// may.
    ReadOnlyScripts,
    /// Judges manifests, which a script check that writes may still change:
    /// early only when the run owes no such entry.
    Manifests,
    /// Never early, for this reason.
    Locked(&'static str),
}

impl Phase {
    /// Exhaustive on purpose: a new phase does not compile until someone has
    /// decided whether it is cheap enough.
    pub(super) const fn early(self) -> Early {
        match self {
            Self::Gremlins | Self::Header | Self::Textlint | Self::Manifest => Early::Scan,
            Self::ScriptCheck => Early::ReadOnlyScripts,
            Self::DependencyRules | Self::PublishCycle => Early::Manifests,
            Self::Bench => Early::Locked("contract tests run project code"),
            Self::Clippy | Self::Rustdoc | Self::MemberCheck | Self::FixtureLint => {
                Early::Locked("compiles")
            }
            Self::Prepare | Self::Coverage => Early::Locked("builds and lists the tests"),
            Self::Test => Early::Locked("runs the tests"),
        }
    }
}

/// A check phase's outcome before the command boundary decides how to render
/// it. Findings have already printed their report; operational errors have
/// not, while a stop has its own exit path.
#[derive(Debug)]
pub(super) enum PhaseFailure {
    Findings(Phase),
    Printed(crate::error::DevError),
    Error(crate::error::DevError),
    Stopped(crate::error::DevError),
}

impl PhaseFailure {
    pub(super) fn into_dev_error(self) -> crate::error::DevError {
        match self {
            // Findings phases render individual results as work completes,
            // including output streamed by test runners. The check verdict
            // adds the phase summary and keeps the phase on CheckFailure.
            Self::Findings(_) => crate::error::DevError::ExitCode(crate::error::EXIT_FAILURE),
            Self::Printed(error) => error,
            Self::Error(error) | Self::Stopped(error) => error,
        }
    }
}

impl From<crate::error::DevError> for PhaseFailure {
    fn from(error: crate::error::DevError) -> Self {
        match error.original() {
            crate::error::DevError::Interrupted | crate::error::DevError::ExitCode(_) => {
                Self::Stopped(error)
            }
            _ if error.has_pending_diagnostic() => Self::Error(error),
            _ => Self::Printed(error),
        }
    }
}

impl Phase {
    pub(crate) const ALL: [Self; 15] = [
        Self::Gremlins,
        Self::Header,
        Self::Textlint,
        Self::Manifest,
        Self::Bench,
        Self::ScriptCheck,
        Self::DependencyRules,
        Self::PublishCycle,
        Self::Clippy,
        Self::Rustdoc,
        Self::Prepare,
        Self::Test,
        Self::Coverage,
        Self::MemberCheck,
        Self::FixtureLint,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ScriptCheck => "script-check",
            Self::DependencyRules => "dependency rules",
            Self::PublishCycle => "publish cycle",
            Self::MemberCheck => "member-check",
            Self::FixtureLint => "fixture-lint",
            _ => self.as_str(),
        }
    }

    pub(crate) const fn skippable(self) -> bool {
        !matches!(self, Self::Prepare | Self::Coverage)
    }

    /// The phases the markdown-only shortcut still runs: those that read
    /// prose, and `bench`, whose scripts may live outside the checkout (a
    /// `script_file` beside an included config file) where the tree's dirt
    /// cannot vouch for them.
    pub(crate) const fn runs_on_prose_only_tree(self) -> bool {
        matches!(
            self,
            Self::Gremlins | Self::Textlint | Self::Bench | Self::ScriptCheck
        )
    }

    pub(crate) const fn ceiling(self) -> std::time::Duration {
        crate::test_runner::ceilings::phase_ceiling(self)
    }

    pub(crate) const fn cargo_verb(self) -> Option<&'static str> {
        match self {
            Self::Clippy => Some("clippy"),
            Self::Rustdoc => Some("doc"),
            _ => None,
        }
    }

    pub(crate) fn judges_lint(self, lint: &crate::config::lints::LintName) -> bool {
        match self {
            Self::Rustdoc => lint.tool() == crate::config::lints::LintTool::Rustdoc,
            Self::Clippy => lint.tool() != crate::config::lints::LintTool::Rustdoc,
            _ => false,
        }
    }
}

impl serde::Serialize for Phase {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl std::str::FromStr for Phase {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|phase| phase.as_str() == name)
            .ok_or("unknown check phase")
    }
}
