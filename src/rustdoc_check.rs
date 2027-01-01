//! rustdoc's lint-only mode for `check`'s rustdoc phase.
//!
//! The phase wants rustdoc's diagnostics, not its output, yet a plain
//! `cargo doc` renders the whole HTML site - pages, search index, static
//! files - and that rendering is most of the phase's wall time. Nightly rustdoc
//! has `-Z unstable-options --check`, which runs the same analysis and lints
//! and writes nothing. Measured on a probe file carrying one each of
//! `broken_intra_doc_links`, `private_intra_doc_links`, `invalid_html_tags`,
//! `bare_urls`, `invalid_codeblock_attributes` and `redundant_explicit_links`:
//! the two modes report the identical six warnings.
//!
//! The phase adds the unstable flags when the once-per-process probe lists
//! `--check` in the output of `-Z unstable-options --help`. A stable
//! toolchain rejects `-Z`, so the phase uses regular documentation.
//!
//! The flags reach rustdoc through cargo's rustdocflags, placed by the same
//! decision that places brokkr's rustflags (`rustflags::place` with
//! `FlagKind::Rustdoc`), beside the sweep's own `--cfg` flags: a set env
//! source is appended to, never replaced, so a project's own rustdoc flags
//! survive; otherwise the flags go in as `--config` at whichever of
//! `target."cfg(all())".rustdocflags` and `build.rustdocflags` is live,
//! merged after the project's entries. When the layer is a guess and a target
//! table does outrank it, the injection is inert and the phase renders as
//! before - slower, never wrong.
//!
//! The probe runs under the rustdoc phase's deadline.

use crate::output::ConsoleSession;
use std::path::Path;
use std::sync::OnceLock;

use crate::output::{self, CapturedOutput};
use brokkr_child_env::RUSTDOC_ENV;

const UNSTABLE_OPTIONS: &str = "-Zunstable-options";
const CHECK: &str = "--check";

/// The flags that turn rustdoc's rendering off.
pub(crate) const FLAGS: [&str; 2] = [UNSTABLE_OPTIONS, CHECK];

#[derive(Debug, PartialEq, Eq)]
enum Capability {
    Supported,
    AbsentFromHelp,
    Failed(String),
}

impl Capability {
    fn from_output(out: &CapturedOutput) -> Self {
        if !out.success() {
            return Self::Failed(match out.code() {
                Some(code) => format!("exit {code}"),
                None => format!("{:?}", out.ending),
            });
        }
        if help_lists_check(&String::from_utf8_lossy(&out.stdout)) {
            Self::Supported
        } else {
            Self::AbsentFromHelp
        }
    }
}

/// Whether the first probe listed `--check`. `env` supplies that probe's
/// explicit `RUSTDOC`, ahead of the process's own.
pub fn supported(console: &ConsoleSession, project_root: &Path, env: &[(String, String)]) -> bool {
    // Cargo also resolves CARGO_BUILD_RUSTDOC and build.rustdoc. Keep the
    // first answer from this lookup for compatibility: probing Cargo's tool
    // can enable --check where it was previously off, invoking flag placement
    // that refuses a string-valued build.rustdocflags. A change to tool
    // selection and caching would need an explicit opt-in.
    static CACHE: OnceLock<Capability> = OnceLock::new();
    let capability = CACHE.get_or_init(|| {
        let program = env
            .iter()
            .find(|(k, _)| k == RUSTDOC_ENV)
            .map(|(_, v)| v.clone())
            .or_else(|| crate::startup::var(RUSTDOC_ENV))
            .unwrap_or_else(|| "rustdoc".into());
        // Preserve the probe's two-argument spelling for rustdoc wrappers.
        let (option, value) = UNSTABLE_OPTIONS.split_at(2);
        let capability =
            match output::run_captured(console, &program, &[option, value, "--help"], project_root)
            {
                Ok(out) => Capability::from_output(&out),
                Err(error) => Capability::Failed(error.to_string()),
            };
        match &capability {
            Capability::Supported => {}
            Capability::AbsentFromHelp => {
                console.detail(
                    "rustdoc probe help did not list --check. Using regular documentation.",
                );
            }
            Capability::Failed(reason) => {
                console.detail(&format!(
                    "rustdoc probe failed ({reason}). Using regular documentation."
                ));
            }
        }
        capability
    });
    matches!(capability, Capability::Supported)
}

/// Whether rustdoc's help text lists the `--check` option itself - not
/// `--check-cfg` or `--check-theme`.
fn help_lists_check(help: &str) -> bool {
    help.lines()
        .filter_map(|line| line.trim_start().strip_prefix(CHECK))
        .any(|rest| rest.is_empty() || rest.starts_with(' '))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn help_matches_check_but_not_its_prefixed_siblings() {
        assert!(help_lists_check("        --check\n"));
        assert!(help_lists_check(
            "        --check         Run rustdoc checks\n"
        ));
        assert!(!help_lists_check(
            "        --check-cfg     pass a --check-cfg to rustc\n"
        ));
        assert!(!help_lists_check("        --check-theme FILES\n"));
    }

    #[test]
    fn only_successful_help_that_lists_check_selects_lint_only_mode() {
        for (code, help, capability) in [
            (0, "  --check  Run checks", Capability::Supported),
            (0, "  --check-theme FILES", Capability::AbsentFromHelp),
            (
                1,
                "  --check  Run checks",
                Capability::Failed("exit 1".into()),
            ),
        ] {
            let captured = CapturedOutput {
                ending: output::Ending::Exited(code),
                stdout: help.as_bytes().to_vec(),
                stderr: Vec::new(),
                elapsed: Duration::ZERO,
            };
            assert_eq!(Capability::from_output(&captured), capability);
        }
    }
}
