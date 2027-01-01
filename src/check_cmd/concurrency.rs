//! What `brokkr check` runs concurrently, and the boundaries that keep it sound.
//!
//! Two kinds of concurrency, both bounded by one rule: no compilation overlaps
//! the execution of a test binary (a listing included). The per-test hard cap
//! and the listing deadline are wall-clock limits, so a compile running beside
//! them would turn a timing limit into a load-dependent verdict.
//!
//! - Background script checks (`stage = "background"`): started with the
//!   convention scans after any gremlin repairs, joined before the prepare
//!   phase lists anything (or at the end of the run when nothing is listed).
//!   Each entry opts in because brokkr cannot infer what a command reads
//!   and writes.
//! - Target-dir groups: the cargo invocations of clippy, rustdoc and the
//!   prepare phase's builds, grouped by the directory they write. Inside a group
//!   the work stays serial in configured order - cargo would serialise on the
//!   build-dir lock anyway, and the order decides which in-place uplift lands
//!   last. Different groups run on their own threads. The guarantees cover
//!   managed, awaited work: a detached descendant of a build script or listing
//!   is outside them.

use std::path::{Path, PathBuf};

use super::conventions::{print_script_notes, report_script_stage, run_script_entry};
use super::runtime_budget;
use super::{Phase, ScriptLedger};
use crate::config::{ScriptCheck, Stage};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;

/// Whether a run's build phases collapse every target-dir group into one
/// chain, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SerialBuilds {
    /// Groups by target dir run on their own threads.
    Parallel,
    /// `[test] serial_builds`: serial on request, so nothing to explain.
    Configured,
    /// A cargo build dir is configured, which holds intermediate artifacts
    /// that target dirs do not separate.
    BuildDir,
    /// The cargo config could not be fully read, so a build dir cannot be
    /// ruled out.
    ConfigUnreadable,
}

impl SerialBuilds {
    pub(super) const fn serial(self) -> bool {
        !matches!(self, Self::Parallel)
    }

    /// Why the run is serial when nobody asked it to be, for the log line
    /// `{phases}: one cargo chain ({reason})`.
    pub(super) const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Parallel | Self::Configured => None,
            Self::BuildDir => Some("a cargo build dir is configured"),
            Self::ConfigUnreadable => Some("Cargo config could not be fully inspected"),
        }
    }
}

/// Decide, for this run, whether the build phases collapse every target-dir
/// group into one chain: `[test] serial_builds`, or a configured build dir
/// (`CARGO_BUILD_BUILD_DIR` - inherited or in a sweep's own `env` - or
/// `build.build-dir` anywhere in the config chain). Resolved once per run for
/// the lanes of the phases it schedules - `check` asks once for clippy and
/// rustdoc over every lane and once for preparation over the tested lanes, so
/// a lint lane's env never reschedules a test build - and passed to every
/// [`run_grouped`] call of those phases. The caller narrates the reason.
pub(super) fn resolve_serial_builds(
    console: &ConsoleSession,
    project_root: &Path,
    configured: bool,
    sweeps: &[PlannedSweep],
) -> SerialBuilds {
    // Use the configured environment here. Shared lanes and explicit
    // overrides can still share intermediates, and a lane can fall back to
    // Cargo's choice if the automatic directory pin is unrepresentable.
    let sweep_probes: Vec<(bool, bool)> = sweeps
        .iter()
        .map(|sweep| {
            let env: Vec<(&str, &str)> = sweep
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            build_dir_configured(
                console,
                project_root,
                crate::rustflags::EffectiveEnv::new(&env),
            )
        })
        .collect();
    let default_probe = sweeps.is_empty().then(|| {
        build_dir_configured(
            console,
            project_root,
            crate::rustflags::EffectiveEnv::new(&[]),
        )
    });
    let sweep_build_dir = sweep_probes.iter().any(|(configured, _)| *configured);
    let config_unreadable = sweep_probes.iter().any(|(_, unreadable)| *unreadable)
        || default_probe.is_some_and(|(_, unreadable)| unreadable);
    let default_build_dir = default_probe.is_some_and(|(configured, _)| configured);
    if configured {
        SerialBuilds::Configured
    } else if !(sweep_build_dir || default_build_dir) {
        SerialBuilds::Parallel
    } else if config_unreadable {
        SerialBuilds::ConfigUnreadable
    } else {
        SerialBuilds::BuildDir
    }
}

fn build_dir_configured(
    console: &ConsoleSession,
    project_root: &Path,
    env: crate::rustflags::EffectiveEnv<'_>,
) -> (bool, bool) {
    match crate::rustflags::has_build_dir(console, project_root, env) {
        Ok(configured) => (configured, false),
        // This probe only chooses whether build groups may overlap. An
        // incomplete config view must choose the serial path; the Cargo
        // invocation that follows remains responsible for reporting its own
        // unreadable or invalid config file.
        Err(_) => (true, true),
    }
}

/// Resolve the lane's Cargo environment before assigning a concurrent chain.
/// An unavailable metadata answer leaves an empty key, making the phase one
/// chain while the original Cargo command retains its own diagnostics.
pub(super) fn target_dir_key_with_env(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    workspace_target: &Path,
) -> PathBuf {
    crate::build_purpose::environment::check_target_base(
        console,
        project_root,
        sweep,
        workspace_target,
    )
    .unwrap_or_default()
}

/// Resolve through symlinked ancestors even when Cargo has not created the
/// last few components yet. A dangling symlink, inaccessible parent or
/// unknown `..` step leaves the scheduler without a safe key.
fn canonical_build_key(dir: &Path) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() {
        return None;
    }
    let dir = std::path::absolute(dir).ok()?;
    let mut parent = dir.as_path();
    loop {
        match parent.canonicalize() {
            Ok(resolved) => return Some(resolved.join(dir.strip_prefix(parent).ok()?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Distinguish a missing component from a dangling symlink.
                match parent.symlink_metadata() {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        parent.file_name()?;
                        parent = parent.parent()?;
                    }
                    _ => return None,
                }
            }
            Err(_) => return None,
        }
    }
}

/// Run `work(i)` for every index in `items`: items sharing a key run one after
/// another in the order given, items with different keys on their own
/// threads. Every item runs whatever an earlier one returned - except after a
/// stop (`Interrupted`, or the shutdown flag), which ends its chain; the rest
/// of that chain is `None`. Results come back in the order of `items`.
/// The run's `serial` policy or an unknown directory identity makes every
/// item one chain.
pub(super) fn run_grouped<T: Send>(
    console: &ConsoleSession,
    items: &[(usize, PathBuf)],
    serial: bool,
    work: &(dyn Fn(usize) -> Result<T, DevError> + Sync),
) -> Vec<(usize, Option<Result<T, DevError>>)> {
    // Opaque writes outside Cargo's directories are covered by the explicit
    // serial_builds setting. The scheduler can only identify Cargo's paths.
    let keys: Option<Vec<_>> = if serial {
        None
    } else {
        items
            .iter()
            .map(|(_, dir)| canonical_build_key(dir))
            .collect()
    };
    let mut chains: Vec<(Option<&PathBuf>, Vec<usize>)> = Vec::new();
    for (pos, _) in items.iter().enumerate() {
        let key = keys.as_ref().map(|keys| &keys[pos]);
        match chains.iter_mut().find(|(k, _)| *k == key) {
            Some((_, chain)) => chain.push(pos),
            None => chains.push((key, vec![pos])),
        }
    }
    let mut slots: Vec<Option<Result<T, DevError>>> = items.iter().map(|_| None).collect();
    let run_chain = |chain: &[usize]| {
        attempted_jobs(chain, crate::shutdown::should_unwind, |pos| {
            work(items[pos].0)
        })
    };
    let mut save = |results: Vec<(usize, Result<T, DevError>)>| {
        for (pos, result) in results {
            slots[pos] = Some(result);
        }
    };
    if chains.len() <= 1 {
        for (_, chain) in &chains {
            save(run_chain(chain));
        }
    } else {
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut inline = Vec::new();
            let run_chain = &run_chain;
            // The documented start-together policy also lets opaque build
            // scripts in different chains coordinate. Queuing whole chains
            // behind a fixed worker cap can strand a script waiting for a
            // peer that has not started. On thread exhaustion the caller
            // still has a best-effort fallback.
            for (_, chain) in &chains {
                match std::thread::Builder::new().spawn_scoped(scope, move || run_chain(chain)) {
                    Ok(handle) => handles.push(handle),
                    Err(error) => {
                        console.warn(&format!(
                            "build worker for {} could not start: {error}. Running its chain inline",
                            output::path(&items[chain[0]].1)
                        ));
                        inline.push(chain);
                    }
                }
            }
            for chain in inline {
                save(run_chain(chain));
            }
            for handle in handles {
                match handle.join() {
                    Ok(results) => save(results),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
        });
    }
    items.iter().map(|(i, _)| *i).zip(slots).collect()
}

/// Only an invocation can fill a slot, including one that itself stops.
fn attempted_jobs<T>(
    chain: &[usize],
    stopped: impl Fn() -> bool,
    work: impl Fn(usize) -> Result<T, DevError>,
) -> Vec<(usize, Result<T, DevError>)> {
    let mut out = Vec::new();
    for &pos in chain {
        if stopped() {
            break;
        }
        let result = work(pos);
        let interrupted = matches!(result, Err(DevError::Interrupted));
        out.push((pos, result));
        if interrupted {
            break;
        }
    }
    out
}

pub(super) const BACKGROUND_JOIN: &str = "background join";

/// The background script checks of one run.
#[derive(Default)]
pub(super) struct BackgroundScripts {
    // Both joins and teardown are on the foreground thread. Workers own
    // their entries and have no access to this state.
    state: std::cell::RefCell<BackgroundState>,
}

type BackgroundWorker = std::thread::JoinHandle<Result<crate::script_check::Run, DevError>>;

#[derive(Default)]
enum BackgroundState {
    /// Nothing to join: no background entry, or the stage was skipped.
    #[default]
    Inert,
    Running(Vec<(ScriptCheck, std::io::Result<BackgroundWorker>)>),
    /// Joined and reported; the verdict a second join returns.
    Joined(Result<(), std::sync::Arc<DevError>>),
}

impl BackgroundScripts {
    /// Start every `stage = "background"` entry, each on its own thread, each
    /// with the script_check phase ceiling measured from its own start.
    pub(super) fn start(
        console: &ConsoleSession,
        project_root: &Path,
        checks: &[ScriptCheck],
        skipped: bool,
    ) -> Self {
        let entries: Vec<&ScriptCheck> = checks
            .iter()
            .filter(|c| c.stage == Stage::Background)
            .collect();
        if skipped || entries.is_empty() {
            return Self::default();
        }
        // Background entries may coordinate with one another. Queuing them
        // behind a concurrency cap can prevent a peer from ever starting.
        let running: Vec<_> = entries
            .into_iter()
            .map(|check| {
                let (owned, root) = (check.clone(), project_root.to_path_buf());
                let console = console.clone();
                let handle = std::thread::Builder::new().spawn(move || {
                    let _timer = runtime_budget::measure(
                        runtime_budget::Work::Script,
                        Phase::ScriptCheck,
                        &owned.name,
                    );
                    run_script_entry(&console, &owned, &root)
                });
                (check.clone(), handle)
            })
            .collect();
        let started = running.iter().filter(|(_, worker)| worker.is_ok()).count();
        let background = Self {
            state: std::cell::RefCell::new(BackgroundState::Running(running)),
        };
        console.detail(&format!(
            "script-check: {} started in the background",
            output::count(started, "check")
        ));
        background
    }

    /// Wait for every entry and report the stage once: its green line, or its
    /// failure block. Later calls return the same verdict without printing.
    /// The caller uses this result for both failure selection and attribution.
    /// Entries the kernel refused go to `ledger`, by the call that joins them.
    pub(super) fn join(
        &self,
        console: &ConsoleSession,
        ledger: &ScriptLedger,
    ) -> Result<(), DevError> {
        let verdict = match self.state.replace(BackgroundState::Inert) {
            BackgroundState::Inert => return Ok(()),
            BackgroundState::Joined(verdict) => verdict,
            BackgroundState::Running(running) => {
                let _timer = runtime_budget::measure(
                    runtime_budget::Work::Phase,
                    Phase::ScriptCheck,
                    BACKGROUND_JOIN,
                );
                join_background(console, running, ledger).map_err(std::sync::Arc::new)
            }
        };
        let result = verdict.as_ref().copied().map_err(DevError::from_shared);
        self.state.replace(BackgroundState::Joined(verdict));
        result
    }
}

fn join_background(
    console: &ConsoleSession,
    running: Vec<(ScriptCheck, std::io::Result<BackgroundWorker>)>,
    ledger: &ScriptLedger,
) -> Result<(), DevError> {
    let mut checks: Vec<ScriptCheck> = Vec::new();
    let mut outcomes: Vec<crate::script_check::Outcome> = Vec::new();
    // Entries that could not be run at all (a spawn failure, a panic),
    // each with its reason; an interrupt is the run's, not an entry's.
    let mut unrun: Vec<String> = Vec::new();
    let mut interrupted = false;
    for (check, handle) in running {
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) => {
                unrun.push(format!(
                    "{}: could not start its runner: {error}",
                    check.name
                ));
                continue;
            }
        };
        match handle.join() {
            Ok(Ok(run)) => {
                if let Some(outcome) = ledger.observe(console, &check, run) {
                    checks.push(check);
                    outcomes.push(outcome);
                }
            }
            Ok(Err(DevError::Interrupted)) => interrupted = true,
            Ok(Err(e)) => unrun.push(format!("{}: could not be run: {e}", check.name)),
            Err(_) => unrun.push(format!("{}: its runner panicked", check.name)),
        }
    }
    // Once, after the last of them: clearing as each one ends would only
    // interleave with the foreground's own queries.
    crate::cargo::metadata::forget();
    if interrupted {
        Err(DevError::Interrupted)
    } else {
        // Notes from every completed pass first, whatever the stage's
        // verdict turns out to be.
        for (check, outcome) in checks.iter().zip(&outcomes) {
            print_script_notes(console, check, outcome);
        }
        // Every entry that ran is reported, failures with their output,
        // whatever happened to the others.
        let ran = checks.len();
        let failures: Vec<(&ScriptCheck, crate::script_check::Outcome)> = checks
            .iter()
            .zip(outcomes)
            .filter(|(_, o)| !o.passed)
            .collect();
        let (_, mut diagnostics) = console.capture_errors(|| {
            if ran > 0 && (unrun.is_empty() || !failures.is_empty()) {
                // This capture retains the same report that the stage returns.
                drop(report_script_stage(
                    console,
                    ran,
                    &failures,
                    "background check",
                ));
            }
        });
        if !unrun.is_empty() {
            diagnostics.push(format!("script-check: {}", unrun.join("\n")));
        }
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(DevError::ReportedDiagnostic(
                console.report_errors(diagnostics),
            ))
        }
    }
}

/// The join for an exit that never reached one: an unwinding panic. Nothing is
/// reported - the run is already failing - but no entry outlives the run that
/// started it.
impl Drop for BackgroundScripts {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        if let BackgroundState::Running(running) = std::mem::replace(state, BackgroundState::Inert)
        {
            for handle in running.into_iter().filter_map(|(_, handle)| handle.ok()) {
                handle.join().ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn only_invoked_jobs_fill_slots_on_shutdown() {
        let entries = std::cell::RefCell::new(Vec::new());
        let work = |i| {
            entries.borrow_mut().push(i);
            Ok(())
        };
        let stopped = || !entries.borrow().is_empty();
        let attempts = attempted_jobs(&[0, 1], stopped, work);
        assert!(attempted_jobs(&[2], stopped, work).is_empty());
        assert_eq!(
            attempts.into_iter().map(|(i, _)| i).collect::<Vec<_>>(),
            *entries.borrow()
        );
        let interrupted =
            attempted_jobs(&[3, 4], || false, |_| Err::<(), _>(DevError::Interrupted));
        assert!(matches!(
            interrupted.as_slice(),
            [(3, Err(DevError::Interrupted))]
        ));
    }

    /// Items sharing a key run in the order given, an error does not stop
    /// its chain, a stop does (and only its own), and results come back in
    /// item order.
    #[test]
    fn grouped_chains_keep_order_and_only_a_stop_ends_one() {
        let console = &crate::output::ConsoleSession::new();
        let items: Vec<(usize, PathBuf)> = vec![
            (0, "a".into()),
            (1, "b".into()),
            (2, "a".into()),
            (3, "b".into()),
            (4, "a".into()),
            (5, "b".into()),
        ];
        let order = std::sync::Mutex::new(Vec::new());
        let out = run_grouped(console, &items, false, &|i| {
            order.lock().unwrap().push(i);
            match i {
                2 => Err(DevError::Build("two".into())),
                3 => Err(DevError::Interrupted),
                _ => Ok(i * 10),
            }
        });
        let got: Vec<(usize, Option<bool>)> = out
            .iter()
            .map(|(i, r)| (*i, r.as_ref().map(Result::is_ok)))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, Some(true)),
                (1, Some(true)),
                (2, Some(false)),
                (3, Some(false)),
                (4, Some(true)),
                (5, None)
            ]
        );
        let order = order.into_inner().unwrap();
        let a: Vec<usize> = order.iter().copied().filter(|i| i % 2 == 0).collect();
        assert_eq!(a, vec![0, 2, 4], "chain `a` ran in order, past its error");
    }

    /// A serial run is one chain: a stop anywhere ends every later item.
    #[test]
    fn a_build_dir_override_does_not_hide_an_unreadable_config() {
        let root = crate::test_scratch::SCRATCH.dir("concurrency", "build_dir");
        let pairs = [
            ("CARGO_HOME", root.to_str().unwrap()),
            ("CARGO_BUILD_BUILD_DIR", ""),
        ];
        let env = crate::rustflags::EffectiveEnv::new(&pairs);
        let probe = || build_dir_configured(&ConsoleSession::new(), &root, env);
        assert_eq!(probe(), (true, false));
        std::fs::write(root.join("config.toml"), "include = ['missing.toml']").unwrap();
        assert_eq!(probe(), (true, true));
        std::fs::write(root.join("missing.toml"), "env.BAD.force = true").unwrap();
        assert_eq!(probe(), (true, true));
    }

    #[test]
    fn serial_builds_make_one_chain() {
        let console = &crate::output::ConsoleSession::new();
        let items: Vec<(usize, PathBuf)> = vec![(0, "a".into()), (1, "b".into()), (2, "a".into())];
        let out = run_grouped(console, &items, true, &|i| {
            if i == 0 {
                Err(DevError::Interrupted)
            } else {
                Ok(i)
            }
        });
        let got: Vec<(usize, bool)> = out.iter().map(|(i, r)| (*i, r.is_some())).collect();
        assert_eq!(got, vec![(0, true), (1, false), (2, false)]);
    }

    #[test]
    fn background_start_failure_keeps_its_entry_and_error_on_every_join() {
        let console = &crate::output::ConsoleSession::new();
        let check = toml::from_str("name = 'gate'\ncommand = 'false'\nexpect = 'ok'").unwrap();
        let background = BackgroundScripts {
            state: std::cell::RefCell::new(BackgroundState::Running(vec![(
                check,
                Err(std::io::Error::other("injected start failure")),
            )])),
        };
        let ledger = ScriptLedger::default();
        let first = background.join(console, &ledger).unwrap_err();
        let second = background.join(console, &ledger).unwrap_err();
        assert!(
            matches!(first.original(), DevError::ReportedDiagnostic(report)
            if report.message().trim_end() == "script-check: gate: could not start its runner: injected start failure")
        );
        assert!(std::ptr::eq(first.original(), second.original()));
    }

    /// A refused entry fails nothing, and a second join doesn't record it again.
    #[test]
    fn a_refused_background_entry_is_recorded_once_and_fails_nothing() {
        let console = &crate::output::ConsoleSession::new();
        let check = toml::from_str("name = 'gate'\ncommand = 'true'\nexpect = 'ok'").unwrap();
        let worker = std::thread::spawn(|| {
            Ok(crate::script_check::Run::Refused(vec![
                "no namespaces".into(),
            ]))
        });
        let background = BackgroundScripts {
            state: std::cell::RefCell::new(BackgroundState::Running(vec![(check, Ok(worker))])),
        };
        let ledger = ScriptLedger::default();
        background.join(console, &ledger).unwrap();
        background.join(console, &ledger).unwrap();
        assert_eq!(ledger.take_gaps().not_run.len(), 1);
    }
}
