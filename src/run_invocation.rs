//! The brokkr invocation a run records: its exact argv, captured at the CLI
//! boundary before parsing. Writers redact credentials from it
//! (`history::redact_secret_argv`) before anything stores it.

/// Exact brokkr argv captured at the CLI boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RunInvocation {
    pub(crate) argv: Vec<String>,
}

impl RunInvocation {
    pub(crate) fn from_argv(argv: Vec<String>) -> Self {
        Self { argv }
    }
}
