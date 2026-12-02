//! Shell rendering for diagnostic command lines. Callers supply the argv and
//! cwd from the launch or explicitly construct a reproduction command.

use std::ffi::OsStr;
use std::fmt;
use std::path::Path;

use crate::lockfile::shell_quote;

/// A command displayed to the operator. These lines also reach the run log,
/// so apply argv credential redaction here and keep environment values out.
pub(crate) struct CommandLine<'a> {
    pub(crate) program: &'a OsStr,
    pub(crate) args: &'a [String],
    pub(crate) cwd: &'a Path,
}

impl<'a> CommandLine<'a> {
    pub(crate) fn cargo(cwd: &'a Path, args: &'a [String]) -> Self {
        Self {
            program: OsStr::new("cargo"),
            args,
            cwd,
        }
    }

    /// Names are diagnostic context only. Even build scripts can supply
    /// credentials under arbitrary keys, so callers never pass their values.
    pub(crate) fn with_environment<'key>(
        &self,
        set: impl IntoIterator<Item = &'key str>,
        unset: &[&str],
    ) -> String {
        let mut line = self.to_string();
        let names = |keys: std::collections::BTreeSet<&str>| {
            keys.into_iter()
                .map(|key| shell_quote(OsStr::new(key)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let set: std::collections::BTreeSet<_> =
            set.into_iter().filter(|key| !unset.contains(key)).collect();
        let has_set = !set.is_empty();
        if has_set {
            line.push_str(&format!(
                " # supply environment overrides for {}",
                names(set)
            ));
        }
        if !unset.is_empty() {
            let separator = if has_set { ", " } else { " # " };
            line.push_str(&format!(
                "{separator}unset {}",
                names(unset.iter().copied().collect())
            ));
        }
        line
    }
}

impl fmt::Display for CommandLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "(cd -- {} && ", shell_quote(self.cwd.as_os_str()))?;
        f.write_str(&shell_quote(self.program))?;
        for arg in crate::history::redact_secret_argv(self.args) {
            write!(f, " {}", shell_quote(OsStr::new(&arg)))?;
        }
        f.write_str(")")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    #[test]
    fn command_line_preserves_argument_boundaries_and_redacts_credentials() {
        let line = CommandLine {
            program: OsStr::from_bytes(b"/harness\xff"),
            args: &[
                String::new(),
                "two words".into(),
                "a'b".into(),
                "--api-token".into(),
                "demo-credential".into(),
                "--format".into(),
                "json".into(),
            ],
            cwd: Path::new("/tree with spaces"),
        };
        assert_eq!(
            line.to_string(),
            r"(cd -- '/tree with spaces' && $'/harness\377' '' 'two words' 'a'\''b' --api-token '<redacted>' --format json)"
        );
    }

    #[test]
    fn command_line_names_effective_environment_overrides() {
        let args = ["test".into()];
        let line = CommandLine::cargo(Path::new("/tree"), &args);
        assert_eq!(
            line.with_environment(["Z", "A", "A", "REMOVED"], &["REMOVED"]),
            "(cd -- /tree && cargo test) # supply environment overrides for A, Z, unset REMOVED"
        );
    }
}
