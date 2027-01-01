//! What happens between cargo and each compiler it starts.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use brokkr_build_plan::{
    Compiled, Plan,
    timing::{Call, Timings, now},
};
use cargo::compiler::{BuildRunner, CompileMode, DefaultExecutor, Executor, Unit};
use cargo::util::CargoResult;
use cargo::workspace::{PackageId, Target};
use cargo_util::{ExecStats, ProcessBuilder};

use crate::plan::INCREMENTAL;

/// Cargo's own executor, held to the plan.
pub struct Watch {
    /// Every planned directory, with its unit if it belongs to one alone.
    units: BTreeMap<PathBuf, Option<u64>>,
    completed: Mutex<(Vec<Compiled>, Option<Timings>)>,
}

impl Watch {
    pub fn new(plan: &Plan, timings: Option<Timings>) -> Self {
        Self {
            units: plan
                .units
                .iter()
                .map(|unit| (unit.dir.clone(), (!unit.shared_dir).then_some(unit.index)))
                .collect(),
            completed: Mutex::new((Vec::new(), timings)),
        }
    }

    /// The planned directory a compiler call writes below, and its unit. The
    /// output is in `out`, or in `artifact/KIND` for an artifact dependency.
    fn unit(&self, cmd: &ProcessBuilder) -> Option<(&Path, Option<u64>)> {
        let mut args = cmd.get_args();
        args.find(|arg| *arg == "--out-dir")?;
        Path::new(args.next()?)
            .ancestors()
            .find_map(|dir| self.units.get_key_value(dir))
            .map(|(dir, unit)| (dir.as_path(), *unit))
    }

    /// What has been compiled so far.
    pub fn finish(&self) -> (Vec<Compiled>, Option<Timings>) {
        std::mem::take(&mut *held(&self.completed))
    }
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Executor for Watch {
    /// Cargo prepares every compiler call before it runs its first job, build
    /// scripts and rustdoc included. This hook can't return an error, so a unit
    /// outside the plan unwinds out of cargo to [`run`]. Everything that
    /// depends on such a unit has another hash too, so one is seen here
    /// whichever part of the graph went wrong.
    fn init(&self, runner: &BuildRunner<'_, '_>, unit: &Unit) {
        let fingerprint = runner.files().fingerprint_dir(unit);
        let dir = fingerprint.parent().unwrap_or(&fingerprint);
        if !self.units.contains_key(dir) {
            // Without the panic hook: this is reported as an ordinary error.
            resume_unwind(Box::new(Unplanned(dir.to_owned())));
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
        let planned = self.unit(cmd);
        let mut cmd = cmd.clone();
        if let Some((dir, _)) = planned {
            own_incremental(&mut cmd, dir);
        }
        let start = now();
        let (stats, result) = DefaultExecutor.exec(
            &cmd,
            id,
            target,
            mode,
            on_stdout_line,
            on_stderr_line,
            capture_rusage,
        );
        let end = now();
        let unit = planned.and_then(|(_, unit)| unit);
        let success = result.is_ok();
        let (compiled, timings) = &mut *held(&self.completed);
        if let Some(unit) = unit {
            compiled.push(Compiled {
                unit,
                succeeded: success,
            });
        }
        // Keep the required outcome intact even if the optional report overflows.
        if let Some(t) = timings {
            if t.compilers.len() == 32_768 {
                *timings = None;
            } else {
                t.compilers.push(Call {
                    start,
                    end,
                    unit,
                    success,
                });
            }
        }
        (stats, result)
    }
}

/// A unit cargo was about to build without the plan having it.
struct Unplanned(PathBuf);

/// Run a build that [`Watch`] is watching.
pub fn run<T>(build: impl FnOnce() -> CargoResult<T>) -> CargoResult<T> {
    catch_unwind(AssertUnwindSafe(build)).unwrap_or_else(|payload| {
        match payload.downcast::<Unplanned>() {
            Ok(unplanned) => Err(anyhow::anyhow!(
                "cargo wants to build {}, which is not in the build plan. Nothing was built. \
                 This is a defect in brokkr-cargo",
                unplanned.0.display()
            )),
            Err(payload) => resume_unwind(payload),
        }
    })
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
    fn a_unit_is_found_from_either_output_directory() {
        let watch = Watch {
            units: BTreeMap::from([(PathBuf::from("/t/debug/build/p/1"), Some(4))]),
            completed: Mutex::default(),
        };
        let unit = |out: &str| {
            let mut cmd = ProcessBuilder::new("rustc");
            cmd.arg("--out-dir").arg(out);
            watch.unit(&cmd).map(|(_, unit)| unit)
        };
        assert_eq!(unit("/t/debug/build/p/1/out"), Some(Some(4)));
        assert_eq!(unit("/t/debug/build/p/1/artifact/bin"), Some(Some(4)));
        assert_eq!(unit("/t/debug/build/p/2/out"), None);
    }

    #[test]
    fn an_unplanned_unit_becomes_an_error() {
        let result: CargoResult<()> =
            run(|| resume_unwind(Box::new(Unplanned(PathBuf::from("/t/p/9")))));
        assert!(result.unwrap_err().to_string().contains("/t/p/9"));
    }

    #[test]
    fn only_the_incremental_argument_moves() {
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.args(&["--out-dir", "/t/debug/build/p/1/out", "-C", "debuginfo=2"]);
        cmd.args(&["-C", "incremental=/t/debug/incremental", "--cfg", "x"]);
        own_incremental(&mut cmd, Path::new("/t/debug/build/p/1"));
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
