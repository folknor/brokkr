//! What happens between cargo and each compiler it starts.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use brokkr_build_plan::{Compiled, Plan};
use cargo::compiler::{BuildRunner, CompileMode, DefaultExecutor, Executor, Unit};
use cargo::util::CargoResult;
use cargo::workspace::{PackageId, Target};
use cargo_util::{ExecStats, ProcessBuilder};

use crate::plan::INCREMENTAL;

/// Cargo's own executor, held to the plan.
pub struct Watch {
    /// Every planned directory, with its unit if it belongs to one alone.
    units: BTreeMap<PathBuf, Option<u64>>,
    unplanned: Mutex<Vec<PathBuf>>,
    compiled: Mutex<Vec<Compiled>>,
}

impl Watch {
    pub fn new(plan: &Plan) -> Self {
        Self {
            units: plan
                .units
                .iter()
                .map(|unit| (unit.dir.clone(), (!unit.shared_dir).then_some(unit.index)))
                .collect(),
            unplanned: Mutex::default(),
            compiled: Mutex::default(),
        }
    }

    /// What has been compiled so far.
    pub fn compiled(&self) -> Vec<Compiled> {
        held(&self.compiled).clone()
    }
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Executor for Watch {
    /// Cargo prepares every compiler call before it starts the first, so a
    /// unit outside the plan stops the whole build.
    fn init(&self, runner: &BuildRunner<'_, '_>, unit: &Unit) {
        let fingerprint = runner.files().fingerprint_dir(unit);
        let dir = fingerprint.parent().unwrap_or(&fingerprint);
        if !self.units.contains_key(dir) {
            held(&self.unplanned).push(dir.to_owned());
        }
    }

    fn exec(
        &self,
        cmd: &ProcessBuilder,
        id: PackageId,
        target: &Target,
        mode: CompileMode,
        on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        capture_rusage: bool,
    ) -> (ExecStats, CargoResult<()>) {
        if let Some(dir) = held(&self.unplanned).first() {
            let error = anyhow::anyhow!(
                "cargo wants to compile {}, which is not in the build plan. This is a defect in \
                 brokkr-cargo",
                dir.display()
            );
            return (ExecStats::default(), Err(error));
        }
        let dir = unit_dir(cmd);
        let mut cmd = cmd.clone();
        if let Some(dir) = &dir {
            own_incremental(&mut cmd, dir);
        }
        let (stats, result) = DefaultExecutor.exec(
            &cmd,
            id,
            target,
            mode,
            on_stdout_line,
            on_stderr_line,
            capture_rusage,
        );
        if let Some(&Some(unit)) = dir.and_then(|dir| self.units.get(&dir)) {
            held(&self.compiled).push(Compiled {
                unit,
                succeeded: result.is_ok(),
            });
        }
        (stats, result)
    }
}

/// The unit's directory, which holds the `out` that rustc writes to.
fn unit_dir(cmd: &ProcessBuilder) -> Option<PathBuf> {
    let mut args = cmd.get_args();
    args.find(|arg| *arg == "--out-dir")?;
    Path::new(args.next()?).parent().map(Path::to_owned)
}

/// Point `-C incremental=DIR` into the unit's directory. Cargo passes one
/// directory for all, and rustc names what it keeps there in a way cargo
/// doesn't know. Cargo has judged the unit stale by now and doesn't record
/// this argument, so its own command line finds the unit fresh.
fn own_incremental(cmd: &mut ProcessBuilder, dir: &Path) {
    let mut args: Vec<OsString> = cmd.get_args().cloned().collect();
    let Some(at) = args.windows(2).position(|pair| {
        pair[0] == "-C" && pair[1].as_encoded_bytes().starts_with(b"incremental=")
    }) else {
        return;
    };
    let mut own = OsString::from("incremental=");
    own.push(dir.join(INCREMENTAL));
    args[at + 1] = own;
    cmd.args_replace(&args);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_the_incremental_argument_moves() {
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.args(&["--out-dir", "/t/debug/build/p/1/out", "-C", "debuginfo=2"]);
        cmd.args(&["-C", "incremental=/t/debug/incremental", "--cfg", "x"]);
        let dir = unit_dir(&cmd).unwrap();
        own_incremental(&mut cmd, &dir);
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--out-dir",
                "/t/debug/build/p/1/out",
                "-C",
                "debuginfo=2",
                "-C",
                "incremental=/t/debug/build/p/1/incremental",
                "--cfg",
                "x"
            ]
        );
    }
}
