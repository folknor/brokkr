//! A script's `validate_built(params, keys)`: run for every planned arm once
//! every build is made, before anything is measured or stored, so the
//! program an arm measures can judge the arm's params itself.
//!
//! Its children run the arm's own build, the snapshot and recorded
//! environment its iterations run, never an external program. Each is a probe
//! child (`super::probe`): no handle, nothing stored, the working directory
//! the live project root. Every call, in every measurement mode, asks an
//! instrumented build for no report and no metrics server, so what the script
//! reads on stdout does not depend on the mode, which it is never told. A
//! script's own `env` sits over those two.

use std::path::PathBuf;
use std::sync::Arc;

use super::completion::program_name;
use super::host::{Since, stop_pending, stopping};
use crate::bench::lua::{self, Abort, CallOptions, CallOutcome, Word};
use crate::launch::probed::Program;
use crate::output::ConsoleSession;
use crate::process::spawn::ChildPolicy;
use brokkr_child_env::{HOTPATH_METRICS_SERVER_OFF_ENV, HOTPATH_OUTPUT_FORMAT_ENV};

/// hotpath's `none` format: no table on stdout and no report file.
const QUIET_BUILD: [(&str, &str); 2] = [
    (HOTPATH_METRICS_SERVER_OFF_ENV, "true"),
    (HOTPATH_OUTPUT_FORMAT_ENV, "none"),
];

/// The builtins' side for one arm's `validate_built()`.
pub(super) struct BuiltHost {
    pub(super) console: ConsoleSession,
    pub(super) config: Arc<lua::Value>,
    pub(super) program: Program,
    /// The live project root, every child's working directory.
    pub(super) cwd: PathBuf,
    pub(super) since: Since,
    /// Whether any child was launched, so may have written an input.
    pub(super) launched: bool,
}

impl lua::Host for BuiltHost {
    fn stop(&mut self) -> Result<(), Abort> {
        stopping()
    }

    fn stop_requested() -> bool {
        stop_pending()
    }

    fn config(&mut self) -> Result<Arc<lua::Value>, Abort> {
        stopping()?;
        Ok(Arc::clone(&self.config))
    }

    fn built_effects(&mut self) -> Option<&mut dyn lua::LaunchEffects> {
        Some(self)
    }
}

impl lua::LaunchEffects for BuiltHost {
    fn binary(&mut self, words: Vec<Word>, options: CallOptions) -> Result<CallOutcome, Abort> {
        stopping()?;
        let call = crate::bench::policy::declare_built(words, options)?;
        let console = &self.console;
        let program = &self.program;
        let name = program_name(&program.path);
        let args: Vec<&str> = call.argv.iter().map(String::as_str).collect();
        let env = program.env.with_additions(
            QUIET_BUILD
                .into_iter()
                .chain(call.env.iter().map(|(n, v)| (n.as_str(), v.as_str()))),
        );
        self.launched = true;
        super::probe::run(console, &name, &program.path, call.deadline, |isolation| {
            Ok(super::probe::Command::Build(ChildPolicy::full_env(
                &program.path,
                &args,
                Some(&self.cwd),
                &env,
                isolation,
            )))
        })
    }

    fn since(&mut self, sha: &str) -> Result<bool, Abort> {
        stopping()?;
        self.since.ask(&self.console, sha)
    }
}
