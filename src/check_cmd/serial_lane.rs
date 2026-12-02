//! The serial `cargo test` lane: one sweep run through cargo with the
//! harness-shim fallback, its stdout split into cargo's records and the tests'
//! output, and the `BuildVerifier` that holds the run's own artifact stream to
//! the plan and settles the shim's build gate before any test starts. The
//! verifier reads the LAST build terminator at a shim drain boundary or a
//! valid end of stream; `cargo_call::cargo_build_status` reads the first, for
//! failure reporting only.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::accounting::{BinaryUnit, JournalRecord, LaneTap, PlannedArtifact, StreamOrigin};
use super::artifacts::ArtifactStream;
use super::cargo_call::cargo_build_status;
use super::diagnostics::{
    owned_build_diagnostics, render_build_diagnostics, stderr_without_manifest_lints,
};
use super::phase_type::Phase;
use super::report::{announce_sweep, note_empty_unit, note_tests, note_warning};
use super::reporter::describe_sweep;
use super::runtime_budget;
use super::selection::{
    CargoSelectionPurpose, CargoTargetSelector, ForwardedArgs, Resolution, ResolutionRun,
    Selection, cargo_selection_args, serial_target_args,
};
use super::support::SupportArtifact;
use super::{DriftCheck, TestTiming};
#[cfg(test)]
use crate::build_purpose::environment::merged_env;
use crate::cargo_json::CargoRecord;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::PlannedSweep;
use crate::test_runner;

brokkr_policy::declare! {
    pub(crate) BUILD_VERIFIER_POLICIES in "src/check_cmd/serial_lane.rs" {
        const BUILD_VERIFIER_POLL: Milliseconds = 10;
            "Serial build verifier result poll interval";
    }
}

/// A serial `cargo test --message-format=json` stdout, cut at its first
/// `build-finished` record. Cargo writes one terminator per invocation after
/// compiling every target and before running any, so `build` is cargo's record
/// stream (terminator included) and `tests` is what the test binaries printed,
/// which can hold cargo-shaped lines of their own. With no terminator the
/// whole capture is build-side. The first terminator is taken as cargo's
/// because neither the last (a test can print one) nor any content or order
/// rule (a test can print artifact records too, and stderr is a separate
/// pipe) does better: the record carries no provenance, and rustc's stdout
/// reaches the same stream verbatim. A proc macro printing a lookalike moves
/// the cut, which misroutes the failure report; the sweep's verdict comes
/// from cargo's exit and the typed record, never from this split.
struct SerialStdout<'a> {
    build: &'a str,
    tests: &'a str,
    /// The terminator's `success`: `None` with no terminator, `Err` when it
    /// did not decode. The diagnostic reader sees a terminator as an ordinary
    /// record, so the failure report has to name an undecodable one.
    status: Option<Result<bool, ()>>,
}

impl<'a> SerialStdout<'a> {
    fn split(stdout: &'a str) -> Self {
        let mut offset = 0;
        for line in stdout.split_inclusive('\n') {
            offset += line.len();
            if let Some(CargoRecord::BuildFinished(status)) =
                CargoRecord::parse(line.trim_end_matches(['\n', '\r']))
            {
                return Self {
                    build: &stdout[..offset],
                    tests: &stdout[offset..],
                    status: Some(status),
                };
            }
        }
        Self {
            build: stdout,
            tests: "",
            status: None,
        }
    }

    /// Cargo confirmed its build phase succeeded. A missing or undecodable
    /// terminator leaves the build unconfirmed.
    fn build_confirmed(&self) -> bool {
        self.status == Some(Ok(true))
    }
}

/// The failure report of a serial `cargo test` run, one entry per
/// `output::error` call, after the failing command. The test renderer sees
/// only the test part, so a build tool's text never drives its summary or
/// raw `FAILED` fallback and recognised cargo records never reach it (given
/// the split found cargo's own terminator). The build part's non-record lines
/// print once, when the build is unconfirmed or a build error was found,
/// after the typed diagnostics. With no test summary and an unconfirmed
/// build, the report is the typed diagnostics, the rest of stderr, those
/// lines and any test part as raw text; a confirmed build keeps its test
/// part rendered even beside a build error, since that error is a decoder's.
///
/// `gate_accepted` is false when the build gate failed the sweep (an
/// unverifiable or unplanned build, a refused harness). Such a build is
/// reported as unconfirmed whatever its terminator says, and its output is
/// always replayed raw: a refused harness never ran, and no typed signal
/// (activity can come from a build tool's lookalike libtest events on
/// cargo's stdout) proves a summary in the tail is an admitted harness's, so
/// the test renderer would headline a run that may not have happened.
fn serial_failure_report(
    streams: &SerialStdout<'_>,
    diagnostics: &[crate::diagnostic::Diagnostic],
    stderr: &str,
    gate_accepted: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    // Only a test binary writes a real summary; a build tool's lookalike
    // ahead of the terminator does not count.
    let has_test_summary = gate_accepted
        && streams
            .tests
            .lines()
            .any(|line| line.starts_with("test result:"));
    if streams.status == Some(Err(())) {
        out.push("cargo reported a malformed build-finished record".to_owned());
    }
    let build_confirmed = gate_accepted && streams.build_confirmed();
    let has_compile_error = diagnostics
        .iter()
        .any(crate::diagnostic::Diagnostic::is_error);
    let build_stdout = (!build_confirmed || has_compile_error)
        .then(|| crate::cargo_json::non_record_lines(streams.build))
        .filter(|text| !text.trim().is_empty())
        .map(|text| text.trim_end().to_owned());
    if has_compile_error
        && let Some(rendered) = render_build_diagnostics("cargo test", diagnostics, false)
    {
        out.push(rendered);
    }
    if !has_test_summary && !build_confirmed {
        // No summary and no confirmed build: the build report leads, since
        // handing the renderer a usually empty test part would headline zero
        // failures for a build cargo said failed. A tail after an undecodable
        // terminator is still what a test printed, so it follows verbatim.
        let remaining_stderr = stderr_without_manifest_lints(stderr);
        if !remaining_stderr.trim().is_empty() {
            out.push(remaining_stderr.trim().to_owned());
        }
        out.extend(build_stdout);
        if !streams.tests.trim().is_empty() {
            out.push(streams.tests.trim_end().to_owned());
        }
    } else {
        out.extend(build_stdout);
        out.push(crate::test_runner::filter_cargo_test(streams.tests, stderr).text);
    }
    out
}

/// How a serial `cargo test` run that reached its verdict ends.
enum SerialSweepEnd {
    /// Cargo succeeded and the typed record passed; the build diagnostics
    /// still carry the warnings a green sweep reports.
    Green(Vec<crate::diagnostic::Diagnostic>),
    /// The sweep failed: `errors` are its `output::error` calls in order,
    /// and `result` is what the sweep returns after printing them.
    Failed {
        errors: Vec<String>,
        result: Result<bool, DevError>,
    },
    BudgetBlown(Vec<String>),
}

/// The end of a serial sweep, decided from what the run left: cargo's exit,
/// the typed record (the verdict derived from it here, so no caller can pair
/// a record with a verdict it would not yield) and the captured streams.
/// Either a non-zero exit, a typed verdict short of a pass or a build gate
/// error ([`gate_outcome`]'s, `Ok` when ungated) fails it. The failure is
/// the failing command, [`serial_failure_report`] over
/// [`owned_build_diagnostics`], every structural reason a red test does not
/// state, then the verdict's own line. A blown budget ends the run with its
/// own error; otherwise a gate error ends it, printed by the caller's caller
/// after this report, so a build that failed its verification still shows
/// what cargo printed.
#[allow(clippy::too_many_arguments)]
fn serial_sweep_end(
    console: &ConsoleSession,
    success: bool,
    outcome: &test_runner::ExecutionOutcome,
    stdout: &str,
    stderr: &str,
    owners: &crate::diagnostic::OwnerIndex,
    full_command: &str,
    unit: &str,
    gate: Result<(), DevError>,
) -> SerialSweepEnd {
    let verdict = test_runner::lane_verdict(outcome);
    let streams = SerialStdout::split(stdout);
    let diagnostics = owned_build_diagnostics(console, streams.build, stderr, owners);
    if success && verdict == test_runner::LaneVerdict::Pass && gate.is_ok() {
        return SerialSweepEnd::Green(diagnostics);
    }
    let mut errors = vec![full_command.to_owned()];
    errors.extend(serial_failure_report(
        &streams,
        &diagnostics,
        stderr,
        gate.is_ok(),
    ));
    // A red test speaks for itself; a broken record does not, and cargo's
    // summary above can read all green while it fails the sweep.
    for reason in outcome.structural_reasons() {
        errors.push(format!("test record: {reason}"));
    }
    let result = match verdict {
        test_runner::LaneVerdict::Incomplete => {
            errors.push(format!("test record: {}", outcome.incomplete_reason()));
            Ok(false)
        }
        test_runner::LaneVerdict::BudgetBlown => {
            errors.push(format!(
                "a test execution exceeded its deadline in sweep '{unit}'"
            ));
            return SerialSweepEnd::BudgetBlown(errors);
        }
        test_runner::LaneVerdict::Pass
        | test_runner::LaneVerdict::Fail
        | test_runner::LaneVerdict::Stopped => Ok(false),
    };
    let result = gate.and(result);
    SerialSweepEnd::Failed { errors, result }
}

/// Whether a serial lane's `cargo test` runs its harnesses through the shim.
/// Decided once per lane, before it runs: the lane's route (whether its own
/// build can be verified at the shim, see `run_test_lane`) and every one of
/// its runs read the same answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SerialShim {
    /// Install the shim as the runner for `host`, the triple the lane's
    /// launch config approved it for.
    Attach { host: String },
    /// Cargo-mediated test threads: the unisolated runner by design.
    CargoThreaded,
    /// The shim cannot be installed, for this reason.
    Unavailable(String),
}

/// Why a serial sweep cannot isolate its harnesses, or `None` when it can.
///
/// The isolation installs brokkr as cargo's host target runner and rustdoc (see
/// `test_runner::harness_shim`), which is only safe when cargo would execute host
/// binaries directly: an override would silently drop a configured runner or
/// rustdoc, and a non-host target never reaches a host runner at all. Anything
/// ambiguous takes the first-failure path rather than guessing. Lanes decide
/// through [`serial_shim_fallback_with_config`] on their prepared snapshot;
/// this rediscovering form serves the fixtures.
#[cfg(test)]
fn serial_shim_fallback(
    console: &ConsoleSession,
    root: &Path,
    forwarded: &ForwardedArgs,
    project_env: &[(String, String)],
    sweep_env: &std::collections::BTreeMap<String, String>,
    has_target: bool,
) -> Option<String> {
    // Cargo sees this merged environment. In particular, a sweep CARGO_HOME
    // changes the config chain the shim must inspect before replacing a runner.
    let cargo_env = merged_env(sweep_env, project_env);
    let cargo_env_refs: Vec<(&str, &str)> = cargo_env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let mut launch = match crate::rustflags::CargoLaunchConfig::discover(
        console,
        root,
        crate::rustflags::EffectiveEnv::new(&cargo_env_refs),
    ) {
        Ok(launch) => launch,
        Err(error) => {
            return Some(format!("Cargo config could not be validated: {error}"));
        }
    };
    // A target sweep's explicit `--target` overrides an ambient build target,
    // and the lane refused a runner for its triple before building.
    if has_target {
        launch.build_target = None;
    }
    serial_shim_fallback_with_config(forwarded, &launch)
}

/// The snapshot variant used when lane setup already validated the Cargo
/// config chain. This keeps runner and rustdoc refusal on the same config view
/// the lane uses to reconstruct its launch environment.
pub(crate) fn serial_shim_fallback_with_config(
    forwarded: &ForwardedArgs,
    launch: &crate::rustflags::CargoLaunchConfig,
) -> Option<String> {
    if forwarded.changes_config_or_target() {
        return Some("forwarded --config or --target".into());
    }
    if let Some(target) = &launch.build_target {
        return Some(match &target.origin {
            crate::rustflags::SourceOrigin::Environment(_) => "CARGO_BUILD_TARGET is set".into(),
            crate::rustflags::SourceOrigin::Config(path) => {
                format!("{} sets build.target", crate::output::path(path))
            }
        });
    }
    if let Some(rustdoc) = &launch.rustdoc {
        return Some(match &rustdoc.origin {
            crate::rustflags::SourceOrigin::Environment(_) => {
                "rustdoc executable is configured".into()
            }
            crate::rustflags::SourceOrigin::Config(path) => {
                format!("{} sets build.rustdoc", crate::output::path(path))
            }
        });
    }
    if let Some(reason) = crate::test_runner::shim_unavailable_on_host() {
        return Some(reason.into());
    }
    if launch.host.is_none() {
        return Some("host target could not be determined".into());
    }
    if let Some(runner) = &launch.runner {
        return Some(match &runner.origin {
            crate::rustflags::SourceOrigin::Environment(_) => {
                format!("{} is set", runner.key)
            }
            crate::rustflags::SourceOrigin::Config(path) => {
                format!("{} configures a target runner", crate::output::path(path))
            }
        });
    }
    None
}

/// One serial resolution's share of the plan: the executables its harnesses
/// may present, and the ones that must.
pub(crate) struct SerialPlan {
    pub(crate) resolution: Option<String>,
    /// Executable path -> unit: what a harness handshake resolves against.
    /// Only THIS lane and resolution's artifacts - a path planned for another
    /// lane does not satisfy it.
    pub(crate) units: HashMap<String, BinaryUnit>,
    /// Executable path -> planned content hash: the strict shim re-hashes a
    /// harness at its handshake, immediately before it runs.
    pub(crate) hashes: HashMap<String, String>,
    /// The planned binaries that hold expected executions: each must connect.
    pub(crate) expected: Vec<(String, BinaryUnit)>,
    /// Rustdoc admission for a complete claim. These claims refuse forwarded
    /// arguments, so the sweep alone determines it ([`super::lane_runs_doctests`]).
    pub(crate) rustdoc: bool,
    /// A derived carrier's per-library rustdoc admission
    /// ([`crate::test_runner::StrictPlan::rustdoc_admission`]).
    pub(crate) rustdoc_admission: Option<BTreeMap<PathBuf, crate::test_runner::LibraryDoctest>>,
    /// The run is certifying: the harness shim fails closed - a harness it
    /// cannot attribute to a planned binary, or whose content is not the
    /// planned one, is refused rather than run - and a planned harness that
    /// never connects is an attribution error. Otherwise the plan only
    /// attributes: the shim stays permissive, as it was before any lane had a
    /// plan, and an unknown harness is an unattributed stream, not a refusal.
    pub(crate) strict: bool,
    /// Set when the run's own build is held to the plan at its gate instead
    /// of by a rebuild before the lane (see `run_test_lane`).
    pub(crate) gate: Option<GateCheck>,
}

/// What one resolution's `cargo test` build is held to when it finishes,
/// before cargo runs anything it built: the same comparison a rebuild before
/// the lane makes ([`DriftCheck`]), over this resolution's share of the plan.
#[derive(Clone)]
pub(crate) struct GateCheck {
    pub(crate) artifacts: Vec<PlannedArtifact>,
    pub(crate) target_filters: Vec<CargoTargetSelector>,
    /// This resolution's runtime-index fingerprint; `None` where the plan
    /// holds none (a doc-only lane builds no shape in preparation).
    pub(crate) runtime_fingerprint: Option<Vec<String>>,
    pub(crate) support_fingerprint: Vec<String>,
    /// The support executables, hashed again when the build finishes.
    pub(crate) support: Vec<SupportArtifact>,
}

/// The reason a lane's plan stopped describing it, as the journal and the run
/// log say it.
fn superseded_reason(drift: &[String]) -> String {
    format!("artifacts changed since the plan - {}", drift.join("; "))
}

/// Decodes a serial run's cargo stdout until the build stream is known
/// complete, then holds the build that stream describes to the plan and
/// settles the gate the shim's connections wait on. On drift outside a
/// certifying claim the lane is recorded as superseded at once - whether or
/// not anything ever connects.
///
/// No `build-finished` line ends the stream: rustc's stdout (a proc macro, a
/// wrapper) shares it and can print a copy ahead of cargo's. The stream ends
/// at the drain's boundary after a shim arrived ([`Self::drained`]), or, when
/// nothing ever connected, at a clean EOF of a successful cargo
/// ([`Self::at_eof`]); either way cargo's terminator is the last one read, so
/// the last one decides. Everything after the end is ignored: tests may be
/// running, and nothing they print may amend the verdict.
struct BuildVerifier {
    check: Option<GateCheck>,
    resolution: Option<String>,
    gate: std::sync::Arc<crate::test_runner::BuildGate>,
    tap: LaneTap,
    strict: bool,
    stream: Option<ArtifactStream>,
    /// The last terminator decoded so far.
    last: Option<Result<bool, ()>>,
}

impl BuildVerifier {
    fn line(&mut self, line: &str) {
        let Some(stream) = &mut self.stream else {
            return;
        };
        if let Some(status) = stream.line(line) {
            self.last = Some(status);
        }
    }

    /// The drain found the pipe empty after a shim arrived. `partial` says
    /// bytes were left after the last line feed, which cargo never writes.
    fn drained(&mut self, partial: bool, cancelled: &dyn Fn() -> bool) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        self.finish(stream, partial, cancelled);
    }

    /// Cargo exited successfully, its stdout reached a clean EOF and no shim
    /// ever arrived: nothing ran, and the stream is complete. The caller
    /// checks those conditions; `cancelled` is the lane's stop.
    fn at_eof(&mut self, cancelled: &dyn Fn() -> bool) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        self.finish(stream, false, cancelled);
    }

    fn finish(&mut self, stream: ArtifactStream, partial: bool, cancelled: &dyn Fn() -> bool) {
        // A waiter that already claimed expiry owns the verdict and its
        // supersession record; once the comparison is ours, expiry cannot
        // happen, so nothing below needs to look at the gate again.
        if !self.gate.receive() {
            return;
        }
        use crate::test_runner::GateState;
        let verdict = match self.last {
            _ if partial => GateState::Failed("cargo's build stream ended inside a line".into()),
            None => GateState::Failed("cargo's build stream has no build-finished record".into()),
            Some(Ok(false)) => GateState::BuildFailed,
            Some(Err(())) => {
                GateState::Failed("cargo reported a malformed build-finished record".into())
            }
            Some(Ok(true)) if stream.malformed => {
                GateState::Failed("cargo reported malformed build artifacts".into())
            }
            Some(Ok(true)) => {
                let Some(check) = self.check.take() else {
                    return;
                };
                let Some(verdict) =
                    Self::compare_cancellable(check, self.resolution.take(), stream, cancelled)
                else {
                    return;
                };
                verdict
            }
        };
        // Recorded before the gate opens, so no harness of a superseded lane
        // runs ahead of the record that says so.
        if let GateState::Drift(drift) = &verdict
            && !self.strict
        {
            self.tap.record(JournalRecord::LaneSuperseded {
                lane: self.tap.lane(),
                reason: superseded_reason(drift),
            });
        }
        self.gate.settle(verdict);
    }

    fn compare_cancellable(
        check: GateCheck,
        resolution: Option<String>,
        stream: ArtifactStream,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<crate::test_runner::GateState> {
        use crate::test_runner::GateState;
        use std::sync::mpsc;

        if cancelled() {
            return None;
        }
        let (send, receive) = mpsc::sync_channel(1);
        // The worker owns only comparison inputs. If a read stalls past
        // drain cancellation, it cannot later settle the gate or journal drift.
        if let Err(error) = std::thread::Builder::new()
            .name("serial-build-verifier".into())
            .spawn(move || {
                let verdict = Self::compare(check, resolution, stream);
                drop(send.send(verdict));
            })
        {
            return Some(GateState::Failed(format!(
                "cannot start artifact comparison: {error}"
            )));
        }

        Self::poll_verdict(|wait| receive.recv_timeout(wait), cancelled)
    }

    // The timed receive wakes on a verdict. Its interval bounds how long a
    // quiet worker can delay observing drain cancellation.
    fn poll_verdict(
        mut receive: impl FnMut(
            Duration,
        ) -> Result<
            crate::test_runner::GateState,
            std::sync::mpsc::RecvTimeoutError,
        >,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<crate::test_runner::GateState> {
        use crate::test_runner::GateState;
        use std::sync::mpsc::RecvTimeoutError;

        while !cancelled() {
            match receive(BUILD_VERIFIER_POLL) {
                Ok(verdict) => return (!cancelled()).then_some(verdict),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Some(GateState::Failed(
                        "artifact comparison ended without a verdict".into(),
                    ));
                }
            }
        }
        None
    }

    fn compare(
        check: GateCheck,
        resolution: Option<String>,
        stream: ArtifactStream,
    ) -> crate::test_runner::GateState {
        let drift_check = DriftCheck {
            artifacts: check.artifacts,
            target_filters: &check.target_filters,
            target_exclusions: &[],
            runtime_fingerprint: check.runtime_fingerprint.as_ref(),
            support_fingerprint: &check.support_fingerprint,
        };
        match drift_check.compare_built(
            &[(resolution, stream.binaries)],
            &stream.index,
            &check.support,
        ) {
            Ok(drift) if drift.is_empty() => crate::test_runner::GateState::Clean,
            Ok(drift) => crate::test_runner::GateState::Drift(drift),
            Err(e) => crate::test_runner::GateState::Failed(e.to_string()),
        }
    }
}

#[cfg(test)]
#[test]
fn build_verifier_cancellation_discards_a_verdict_arriving_after_the_poll() {
    use crate::test_runner::GateState;
    use std::cell::Cell;
    use std::sync::mpsc::RecvTimeoutError;

    let polls = Cell::new(0);
    let verdict = BuildVerifier::poll_verdict(
        |wait| {
            assert_eq!(wait, BUILD_VERIFIER_POLL);
            polls.set(polls.get() + 1);
            if polls.get() == 1 {
                Err(RecvTimeoutError::Timeout)
            } else {
                Ok(GateState::Clean)
            }
        },
        &|| polls.get() == 2,
    );
    assert_eq!(polls.get(), 2);
    assert!(verdict.is_none());
}

/// What a gated serial run's build verdict means once cargo is done.
///
/// - The planned build, or a failed build with a failing cargo exit status:
///   the ordinary result path reports it.
/// - No build stream from a cargo that itself failed: cargo's failure, which
///   the ordinary path reports.
/// - A comparison that could not be made: the run's error in every mode, as
///   a rebuild-and-compare that cannot hash is.
/// - Under a certifying claim, anything else: the shim refused every
///   connection of this resolution before any of its tests ran, and the lane
///   fails.
/// - Otherwise the lane's inventory no longer describes it: a drift was
///   recorded when it was found, an expiry when a connection waited it out;
///   a cargo that succeeded with no build stream at all is recorded here.
///
/// It prints no failure itself: an error is the sweep's ending, which
/// [`serial_sweep_end`] reports after the failing command and what cargo
/// printed.
fn gate_outcome(
    console: &ConsoleSession,
    state: &crate::test_runner::GateState,
    strict: bool,
    cargo_succeeded: bool,
    unit: &str,
    tap: &LaneTap,
) -> Result<(), DevError> {
    use crate::test_runner::GateState as G;
    match state {
        G::Clean => Ok(()),
        G::BuildFailed if !cargo_succeeded => Ok(()),
        G::BuildFailed => Err(DevError::Build(format!(
            "test {unit}: cargo reported a failed build but exited successfully"
        ))),
        G::Pending | G::Received if !cargo_succeeded => Ok(()),
        G::Failed(detail) => Err(DevError::Build(format!(
            "test {unit}: the build could not be verified against the plan: {detail}"
        ))),
        other if strict => Err(DevError::Build(format!(
            "sweep '{unit}': {}. Its harnesses were refused before any of its tests ran: the run \
                 would execute binaries the plan never enumerated.",
            other.describe()
        ))),
        G::Drift(drift) => {
            console.detail(&format!(
                "test {unit}: {}; its inventory is unavailable",
                superseded_reason(drift)
            ));
            Ok(())
        }
        G::Expired => {
            console.detail(&format!(
                "test {unit}: {}; its inventory is unavailable",
                G::Expired.describe()
            ));
            Ok(())
        }
        other => {
            let reason = other.describe();
            tap.record(JournalRecord::LaneSuperseded {
                lane: tap.lane(),
                reason: reason.clone(),
            });
            console.detail(&format!(
                "test {unit}: {reason}; its inventory is unavailable"
            ));
            Ok(())
        }
    }
}

/// How a serial run reports what it saw.
pub(crate) struct SerialObserve<'a> {
    pub(crate) tap: &'a LaneTap,
    /// `Some` where the lane has an inventory: harness streams attribute to
    /// its binaries. Strict (the shim fails closed) only when
    /// [`SerialPlan::strict`].
    pub(crate) plan: Option<SerialPlan>,
}

impl SerialObserve<'_> {
    /// The sink for this run: harness streams attributed by the executable
    /// their handshake named, rustdoc's to the doctest block, and cargo's own
    /// stream to nothing - test records there could not be attributed.
    fn sink(&self) -> crate::test_runner::ObservationSink {
        let resolution = self.plan.as_ref().and_then(|p| p.resolution.clone());
        let units = self
            .plan
            .as_ref()
            .map(|p| p.units.clone())
            .unwrap_or_default();
        self.tap.sink(
            move |source| match source {
                crate::test_runner::StreamSource::Harness { executable } => {
                    match units.get(executable) {
                        Some(unit) => StreamOrigin::Binary {
                            resolution: resolution.clone(),
                            unit: unit.clone(),
                            one_test: None,
                        },
                        None => StreamOrigin::Unattributed {
                            detail: format!("harness {executable}"),
                        },
                    }
                }
                crate::test_runner::StreamSource::Rustdoc => StreamOrigin::Doctest {
                    resolution: resolution.clone(),
                },
                crate::test_runner::StreamSource::Cargo
                | crate::test_runner::StreamSource::Process => StreamOrigin::Unattributed {
                    detail: "cargo's shared stream".into(),
                },
                // A serial lane runs no nextest engine; were one to report
                // here, nothing could attribute its stream to a binary.
                crate::test_runner::StreamSource::Engine => StreamOrigin::Unattributed {
                    detail: "nextest engine stream".into(),
                },
            },
            true,
        )
    }

    /// After a cargo run that exited successfully: every planned harness with
    /// expected executions must have connected. Cargo saying it ran every
    /// binary while one never presented itself is an attribution failure, not
    /// a pass the plan can take on trust.
    fn missing_streams(&self) {
        let Some(plan) = self.plan.as_ref().filter(|p| p.strict) else {
            return;
        };
        let seen: BTreeSet<BinaryUnit> = self.tap.seen_units();
        for (exe, unit) in &plan.expected {
            if !seen.contains(unit) {
                self.tap.record(JournalRecord::Observed {
                    lane: self.tap.lane(),
                    stream: crate::test_runner::next_stream_id(),
                    origin: StreamOrigin::Unattributed {
                        detail: format!("harness {exe}"),
                    },
                    event: crate::test_runner::ObsEvent::AttributionRefused {
                        refusal: crate::test_runner::AttributionRefusal::MissingPlannedStream {
                            executable: exe.clone(),
                            unit: unit.id(),
                        },
                    },
                });
            }
        }
    }
}

/// Whether this is the first time the process says a sweep ran without
/// harness isolation. Stated on a green run too: weaker isolation is part of
/// what the run was, and a failure would otherwise be the only place it shows.
fn first_isolation_notice(label: &str) -> bool {
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Ok(mut said) = SAID.lock() else {
        return true;
    };
    if said.iter().any(|l| l == label) {
        return false;
    }
    said.push(label.to_owned());
    true
}

/// Run one planned cargo test request for a sweep. Returns
/// `Ok(true)` on pass, `Ok(false)` on a test failure already reported, and
/// `Err(...)` when setup, spawning, execution or a stop prevents a verdict.
/// `multi` controls whether
/// the `cargo ... (sweep: <label>)` log line carries the suffix - in
/// single-sweep mode (legacy `--all-features` path or one `[[check]]`
/// entry) the label noise is unhelpful.
#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::cognitive_complexity
)]
pub(super) fn run_one_test_sweep(
    console: &ConsoleSession,
    project_root: &Path,
    state_root: &Path,
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    extra_args: &[String],
    env: &[(String, String)],
    owners: &crate::diagnostic::OwnerIndex,
    config_args: &[String],
    doctests: bool,
    multi: bool,
    commands: bool,
    timings: Option<&mut Vec<TestTiming>>,
    observe: &SerialObserve<'_>,
    shim: &SerialShim,
) -> Result<bool, DevError> {
    let forwarded = ForwardedArgs::parse(extra_args);
    let (cargo_extra, libtest_extra) = (forwarded.cargo(), forwarded.libtest());
    // Cargo-mediated test threads take the unisolated runner; a watchdogged
    // serial lane isolates its harnesses unless it cannot.
    // (Under a complete profile neither escape exists: preparation refused
    // both, since neither can be attributed.)
    let parallel_threads = *shim == SerialShim::CargoThreaded;
    let shim_reason = match shim {
        SerialShim::Unavailable(reason) => Some(reason.clone()),
        SerialShim::Attach { .. } | SerialShim::CargoThreaded => None,
    };
    let shim_host = match shim {
        SerialShim::Attach { host } => Some(host.clone()),
        _ => None,
    };
    let use_shim = shim_host.is_some();
    let sink = observe.sink();
    // A run whose own build is held to the plan: the shim holds every
    // connection until the build stream says what was built and it has been
    // compared. Without the shim nothing could hold them, so the lane's route
    // never asks for a gate then.
    let gate_check = observe
        .plan
        .as_ref()
        .and_then(|p| p.gate.clone())
        .filter(|_| use_shim);
    let gate = gate_check
        .as_ref()
        .map(|_| std::sync::Arc::new(crate::test_runner::BuildGate::default()));
    let strict = observe.plan.as_ref().is_some_and(|p| p.strict);
    let obs = crate::test_runner::Observe {
        sink: Some(std::sync::Arc::clone(&sink)),
        shim: match (&observe.plan, use_shim) {
            (_, false) => crate::test_runner::ShimMode::Off,
            (Some(plan), true) if plan.strict => {
                crate::test_runner::ShimMode::Strict(crate::test_runner::StrictPlan {
                    known: plan.hashes.clone(),
                    rustdoc: plan.rustdoc,
                    rustdoc_admission: plan.rustdoc_admission.clone(),
                })
            }
            (_, true) => crate::test_runner::ShimMode::Permissive,
        },
        gate: gate.clone(),
        shim_host,
    };
    // Outside a certifying claim a connection that waited out the bound runs
    // anyway: the lane is superseded right then, before it does, so an
    // interrupt or a timeout ending the run early cannot leave its
    // observations read against a plan its build was never held to.
    if let Some(gate) = gate.as_ref().filter(|_| !strict) {
        let tap = observe.tap.clone();
        gate.on_expiry(move || {
            tap.record(JournalRecord::LaneSuperseded {
                lane: tap.lane(),
                reason: crate::test_runner::GateState::Expired.describe(),
            });
        });
    }
    // Shared with the stdout drain, and finished here when the stream ends
    // at EOF with nothing having connected.
    let verifier = std::sync::Arc::new(std::sync::Mutex::new(gate_check.zip(gate.clone()).map(
        |(check, gate)| BuildVerifier {
            check: Some(check),
            resolution: run.resolution.clone(),
            gate,
            tap: observe.tap.clone(),
            strict,
            stream: Some(ArtifactStream::default()),
            last: None,
        },
    )));
    let drain_verifier = std::sync::Arc::clone(&verifier);

    let mut args: Vec<String> = vec!["test".into(), "--message-format=json".into()];
    // Before the selection and the `--` split: `--config` is a cargo option,
    // and everything past `--` belongs to libtest.
    args.extend(config_args.iter().cloned());
    args.extend(cargo_selection_args(
        sweep,
        run,
        sweep.cargo_profile(),
        CargoSelectionPurpose::TestLane,
    ));
    // Without this, cargo stops after the FIRST test binary that fails, so a
    // red run reports the failures of one target and stays silent about every
    // later one. The exit code is honest either way, which is what made the
    // under-report invisible: an agent doing mutation verification reads the
    // list, sees one entry, and concludes the wrong test carried the coverage.
    // `brokkr check` is a whole-tree gate - it must enumerate every failure it
    // can reach in one run. Skipped when the caller already asked for it.
    //
    // But only with harness isolation. Without it every harness shares one
    // libtest stream, a harness that dies mid-test leaves its suite open, and
    // the next harness would be billed for the dead test - so a sweep that
    // cannot isolate stops at the first failing harness instead, and says so
    // below. Dropping a forwarded --no-fail-fast too, for the same reason.
    if shim_reason.is_none() && !cargo_extra.iter().any(|c| c == "--no-fail-fast") {
        args.push("--no-fail-fast".into());
    }
    for c in cargo_extra {
        if shim_reason.is_some() && c == "--no-fail-fast" {
            continue;
        }
        args.push(c.clone());
    }
    args.extend(serial_target_args(sweep, doctests, &forwarded));

    // Thread policy comes from the resolved lane; every policy uses the
    // same JSON tracker and hard per-test watchdog.
    let execution = sweep.lane_exec();
    let parallel = parallel_threads;
    let filters = sweep.lane_filters();
    let mut libtest_args = filters.libtest_args();
    libtest_args.extend(filters.name_filters());
    if parallel {
        // The default count leaves the flag off; an explicit count sets it.
        if let Some(threads) = execution.threads()
            && let Some(n) = threads.configured_count()
            && n > 1
        {
            libtest_args.push(format!("--test-threads={n}"));
        }
    } else if test_runner::effective_test_threads(&libtest_args)?.is_none() {
        libtest_args.push("--test-threads=1".into());
    }
    test_runner::LibtestArgs::validate_passthrough(libtest_extra)?;
    libtest_args.extend(libtest_extra.iter().cloned());
    // The runner owns JSON framing and renders it after the selection.

    let needs_separator = !libtest_args.is_empty();
    if needs_separator {
        args.push("--".into());
        for arg in &libtest_args {
            args.push(arg.clone());
        }
    }

    let launch = test_runner::Launch::Cargo;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let libtest = test_runner::LibtestArgs::from_argv(launch, &arg_refs)?;
    let command = output::CommandLine {
        program: "cargo".as_ref(),
        args: &libtest.render(launch),
        cwd: project_root,
    };
    let announced_command = if multi {
        format!("{command} # sweep {:?}", sweep.label)
    } else {
        command.to_string()
    };
    announce_sweep(
        console,
        &format!(
            "test {}: {}",
            sweep.label,
            describe_sweep(sweep, true, &run.selection, run.feature_args())
        ),
        Some(&announced_command),
        commands,
    );
    // Once per sweep: a package-mode sweep resolves once per package, and the
    // reason is a property of the sweep's launch shape, not of a resolution.
    if let Some(reason) = &shim_reason
        && first_isolation_notice(&sweep.label)
    {
        console.warn(&format!(
            "test {}: harness isolation unavailable ({reason}); this run stops at the first \
             failing test harness",
            sweep.label
        ));
    }
    // What the grouped test line and a zero-test note call this execution
    // unit: the sweep, qualified by its package when one sweep runs as
    // several resolutions, or by the CLI `-p` set that replaced its selection.
    let unit = match (&run.resolution, &run.selection) {
        (Some(pkg), _) => format!("{} ({pkg})", sweep.label),
        (None, Selection::Override { packages, .. }) => {
            format!("{} ({})", sweep.label, packages.join(", "))
        }
        (None, _) => sweep.label.clone(),
    };

    // Reprinted on any failure below, `--commands` or not: when a sweep fails,
    // the copy-pasteable cargo line is the most useful thing in the output, and
    // one streamed earlier is neither beside the failure nor attributable.
    let full_command = format!("failing command: {command} # sweep {unit:?}");

    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

    // One runner for both thread policies. Many tests share one cargo process
    // either way, so the per-test clock can only name a suspect and the wall
    // clock is what actually bounds the sweep. One cargo invocation, so there
    // are no siblings to cancel.
    let built_suffix = if parallel { " (parallel)" } else { "" };
    let libtest_run = test_runner::run_libtest_with_stdout_cancel(
        console,
        launch,
        test_runner::LibtestInvocation {
            args: libtest,
            cwd: project_root,
            state_root,
            env: test_runner::LibtestEnv::Cargo(&env_refs),
            context: test_runner::RunContext::process(console),
            abort: None,
        },
        test_runner::Ceilings::shared_harness(),
        &obs,
        move |event, cancel| {
            let mut slot = drain_verifier
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(v) = slot.as_mut() else { return };
            match event {
                test_runner::StdoutEvent::Line(line) => v.line(line),
                test_runner::StdoutEvent::Drained { partial } => {
                    v.drained(partial, &|| {
                        cancel.load(std::sync::atomic::Ordering::Acquire)
                    });
                }
            }
        },
        |_| {},
        {
            let unit = unit.clone();
            let console = console.clone();
            move |elapsed| built_line(&console, &unit, elapsed, built_suffix)
        },
    )?;
    // A typed pass is required even when cargo exits successfully.
    let verdict = test_runner::lane_verdict(&libtest_run.outcome);
    if verdict == test_runner::LaneVerdict::Stopped {
        return Err(DevError::Interrupted);
    }
    let test_runner::LibtestRun {
        captured,
        hung,
        completed,
        outcome,
        stdout_clean_eof,
        build_elapsed,
        ..
    } = libtest_run;
    runtime_budget::cargo(&captured, Some(Phase::Test), build_elapsed, true);
    // Nothing connected, so nothing ran and no drain boundary ended the build
    // stream: a successful cargo's clean EOF ends it instead. A failed cargo
    // leaves the gate pending, which its exit already decides.
    if let Some(gate) = &gate
        && captured.success()
        && stdout_clean_eof
        && !gate.arrived()
        && gate.state() == crate::test_runner::GateState::Pending
    {
        let stop = test_runner::RunContext::process(console).stop;
        let taken = verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut v) = taken {
            v.at_eof(&|| stop.is_requested());
        }
        if stop.is_requested() {
            return Err(DevError::Interrupted);
        }
    }

    if let Some(out) = timings {
        for (name, elapsed) in completed {
            out.push(TestTiming {
                sweep: sweep.label.clone(),
                name,
                elapsed,
            });
        }
    }

    let stdout = String::from_utf8_lossy(&captured.stdout);
    let stderr = String::from_utf8_lossy(&captured.stderr);

    if !captured.success() && cargo_build_status(stdout.lines()) == Some(Ok(false)) {
        // A lane can run several resolutions. Remember the build failure
        // now and let the lane owner write the single closing record.
        observe
            .tap
            .note_build_failure(Resolution::from_option(run.resolution.as_deref()));
    }

    // A blown time budget stops brokkr; it does not merely fail a sweep.
    //
    // Returning `Ok(false)` here let the phase carry on to the next package
    // resolution and the next sweep, which is right for a *failing test* - the
    // phase exists to report every failure it can reach - and wrong for a
    // timeout. A test that burned its budget means the run is already outside the
    // contract every later measurement assumes, and whatever wedged it (a
    // deadlock, a lock nobody will release, a runaway child) is still there for
    // the next sweep to inherit. `Err` propagates out of the sweep loop and ends
    // the run.
    if let Some(hung) = hung {
        let report = console.report_errors([
            format!(
                "a test execution exceeded its {}s deadline in sweep '{}' - stopping",
                hung.ceiling.as_secs(),
                sweep.label
            ),
            test_runner::format_hung_test(&hung, project_root),
            full_command,
        ]);
        return Err(DevError::ReportedDiagnostic(report));
    }

    // Judged here, before the missing-stream journal and the lane's close,
    // but held: a gate error still ends the sweep after its report.
    let gate_result = match &gate {
        Some(gate) => gate_outcome(
            console,
            &gate.state(),
            strict,
            captured.success(),
            &unit,
            observe.tap,
        ),
        None => Ok(()),
    };

    if captured.success()
        && gate_result.is_ok()
        && matches!(
            verdict,
            test_runner::LaneVerdict::Pass | test_runner::LaneVerdict::Incomplete
        )
    {
        observe.missing_streams();
    }
    let diagnostics = match serial_sweep_end(
        console,
        captured.success(),
        &outcome,
        &stdout,
        &stderr,
        owners,
        &full_command,
        &unit,
        gate_result,
    ) {
        SerialSweepEnd::Green(diagnostics) => diagnostics,
        SerialSweepEnd::BudgetBlown(errors) => {
            return Err(DevError::ReportedDiagnostic(console.report_errors(errors)));
        }
        SerialSweepEnd::Failed { errors, result } => {
            for error in &errors {
                console.error(error);
            }
            return result;
        }
    };

    // A green sweep prints no test output. To watch one test run, run it:
    // `brokkr test <NAME>` streams its stdout/stderr live. A gate is not a
    // log tail, and the build warnings below are the one thing here that a
    // passing run still needs to say.
    // Held until the phase ends and merged with the identical block every other
    // sweep produced: one cargo warning seen by four sweeps is one warning.
    if let Some(warnings) = render_build_diagnostics("cargo test", &diagnostics, true) {
        note_warning(console, &warnings, &sweep.label);
    }

    // A green lane can still select no tests. An empty suite is legitimate,
    // but a filter that excluded every available test is a wrong run.
    let (suites, filtered_out) = outcome.summary_counts();
    let suites = usize::try_from(suites)
        .map_err(|_| DevError::Build("observed suite count exceeds usize".into()))?;
    let filtered_out = usize::try_from(filtered_out)
        .map_err(|_| DevError::Build("filtered test count exceeds usize".into()))?;
    if outcome.terminal_count() == 0 && filtered_out > 0 {
        let label = if multi {
            format!(" (sweep: {})", sweep.label)
        } else {
            String::new()
        };
        console.error(&format!(
            "cargo test: zero tests ran{label} ({}, {filtered_out} filtered out) - \
             a profile/filter combo collected no work; treat as a wrong-run.",
            output::count(suites, "suite"),
        ));
        console.error(&full_command);
        return Ok(false);
    }

    // The symmetric close to "running tests" above: always account for how
    // many tests actually ran, 0 or thousands - into the phase's grouped test
    // line, and per unit into the run log. On a green run every counted test
    // passed. The grouped line includes empty runs. An explicit `-p`
    // spot-check also names them in a warning, since `--tests`
    // excludes doctests and an all-doctest crate greens on clippy alone.
    let (passed, _, ignored) = outcome.counts();
    let passed = usize::try_from(passed)
        .map_err(|_| DevError::Build("observed pass count exceeds usize".into()))?;
    let ignored = usize::try_from(ignored)
        .map_err(|_| DevError::Build("observed ignored count exceeds usize".into()))?;
    note_tests(console, passed, ignored, filtered_out);
    console.detail(&format!(
        "test {unit}: {passed} passed, {ignored} ignored, {filtered_out} filtered out"
    ));
    if passed == 0 {
        let why = if ignored > 0 {
            format!("{unit} (all {ignored} ignored)")
        } else {
            unit.clone()
        };
        note_empty_unit(console, why);
    }
    let spot_check =
        run.resolution.is_some() || matches!(run.selection, Selection::Override { .. });
    if passed == 0 && ignored == 0 && spot_check {
        let flags: Vec<String> = run
            .selection
            .packages()
            .unwrap_or_default()
            .iter()
            .map(|p| format!("-p {p}"))
            .collect();
        console.warn(&format!(
            "`{}` ran no tests - clippy passed, but nothing was validated \
             (doctests are excluded; the tests may be doctests or live in another crate)",
            flags.join(" "),
        ));
    }
    Ok(true)
}

/// The build-finished callback of a test run: the split between compile time
/// and test time, for the log and the status line.
fn built_line(console: &ConsoleSession, unit: &str, elapsed: std::time::Duration, lane: &str) {
    let msg = format!(
        "test {unit}: test binaries built in {}; running tests{lane}",
        output::format_duration(elapsed)
    );
    console.detail(&msg);
    console.status(&msg);
}

#[cfg(test)]
mod serial_shim_tests {
    use super::{ForwardedArgs, serial_shim_fallback};

    #[test]
    fn forwarded_target_and_config_force_first_failure_mode() {
        let console = &crate::output::ConsoleSession::new();
        // Discovery resolves the physical cwd, so the root must exist.
        let root = crate::test_scratch::SCRATCH.dir("serial_shim", "forwarded");
        for arg in [
            "--target",
            "--target=other",
            "--config",
            "--config=target.x.runner=tool",
        ] {
            let reason = serial_shim_fallback(
                console,
                &root,
                &ForwardedArgs::parse(&[arg.into()]),
                &[],
                &Default::default(),
                false,
            )
            .expect("forwarded override must disable shim");
            assert!(reason.contains("forwarded"));
        }
    }

    #[test]
    fn explicit_target_env_forces_first_failure_mode() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("serial_shim", "target_env");
        let reason = serial_shim_fallback(
            console,
            &root,
            &ForwardedArgs::parse(&[]),
            &[("CARGO_BUILD_TARGET".into(), "other".into())],
            &Default::default(),
            false,
        )
        .expect("target env must disable shim");
        assert!(reason.contains("CARGO_BUILD_TARGET"));
    }

    #[test]
    fn a_target_sweeps_own_triple_overrides_an_ambient_build_target() {
        let console = &crate::output::ConsoleSession::new();
        // The sweep's `--target` wins over CARGO_BUILD_TARGET, so the ambient
        // value is no reason to give up the shim.
        let reason = serial_shim_fallback(
            console,
            std::path::Path::new("/nonexistent"),
            &ForwardedArgs::parse(&[]),
            &[("CARGO_BUILD_TARGET".into(), "other".into())],
            &Default::default(),
            true,
        );
        assert!(!reason.is_some_and(|r| r.contains("CARGO_BUILD_TARGET")));
    }
}

/// The serial sweep's end as `run_one_test_sweep` reaches it: what cargo's
/// exit and the typed record decide, and the ordered error calls, with the
/// production diagnostic assembly behind the report.
#[cfg(test)]
mod serial_sweep_end_tests {
    use super::{SerialSweepEnd, serial_sweep_end};
    use crate::error::DevError;
    use crate::test_runner::{
        ExecutionOutcome, LaneVerdict, ObsEvent, StreamEnd, StreamSource, TestResult, lane_verdict,
    };

    const CMD: &str = "cargo test --workspace";
    const ERROR: &str = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[{"file_name":"core/src/a.rs","line_start":1,"column_start":1,"line_end":1,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-E0425"}}"#;
    const MEMBER_WARNING: &str = r#"{"reason":"compiler-message","package_id":"id-core","message":{"level":"warning","code":{"code":"unused_variables"},"message":"unused variable `member_w`","spans":[{"file_name":"core/src/b.rs","line_start":2,"column_start":1,"line_end":2,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-MEMBER"}}"#;
    const DEP_WARNING: &str = r#"{"reason":"compiler-message","package_id":"registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1","message":{"level":"warning","code":{"code":"unused_variables"},"message":"unused variable `dep_w`","spans":[{"file_name":"/registry/regex/src/c.rs","line_start":3,"column_start":1,"line_end":3,"column_end":2,"is_primary":true}],"children":[],"rendered":"RENDERED-DEP"}}"#;
    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;
    const FAILED_BUILD: &str = r#"{"reason":"build-finished","success":false}"#;
    const MANIFEST_LINT: &str = "\
warning: unused dependency `anyhow`
  --> core/Cargo.toml:25:1
   |
25 | anyhow = { workspace = true }
   | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `anyhow`
";

    fn owners() -> crate::diagnostic::OwnerIndex {
        crate::diagnostic::OwnerIndex::from_metadata_at(
            std::path::Path::new("/ws"),
            std::path::Path::new("/ws"),
            &[("id-core".to_owned(), "core".to_owned())].into(),
            &[(
                std::path::PathBuf::from("/ws/core/Cargo.toml"),
                "id-core".to_owned(),
            )]
            .into(),
        )
    }

    fn harness() -> StreamSource {
        StreamSource::Harness {
            executable: "core".into(),
        }
    }

    /// One harness that ran a single test to `result`, its stream at EOF.
    /// Cargo's own stream records a clean exit; `cargo_ended` also closes
    /// it, and without that the record is incomplete.
    fn outcome(result: TestResult, cargo_ended: bool) -> ExecutionOutcome {
        let mut outcome = ExecutionOutcome::default();
        let failed = u64::from(result != TestResult::Ok);
        for event in [
            ObsEvent::SuiteStarted { test_count: 1 },
            ObsEvent::Started { name: "t".into() },
            ObsEvent::Finished {
                name: "t".into(),
                result,
            },
            ObsEvent::SuiteFinished {
                passed: 1 - failed,
                failed,
                ignored: 0,
            },
            ObsEvent::StreamEnded {
                end: StreamEnd::Eof,
            },
        ] {
            outcome.observe_event(2, harness(), &event);
        }
        if cargo_ended {
            outcome.observe_event(
                1,
                StreamSource::Cargo,
                &ObsEvent::StreamEnded {
                    end: StreamEnd::Eof,
                },
            );
        }
        outcome.observe_event(
            1,
            StreamSource::Cargo,
            &ObsEvent::Exited {
                code: Some(0),
                signal: None,
            },
        );
        outcome
    }

    fn failed(end: SerialSweepEnd) -> (Vec<String>, Result<bool, DevError>) {
        match end {
            SerialSweepEnd::Failed { errors, result } => (errors, result),
            _ => panic!("expected an ordinary sweep failure"),
        }
    }

    #[test]
    fn a_failed_build_reports_owned_diagnostics_then_the_record() {
        let console = &crate::output::ConsoleSession::new();
        // Cargo never reached a test: an empty record, a failed terminator.
        let stdout = format!(
            "{ERROR}\n{ERROR}\n{MEMBER_WARNING}\n{DEP_WARNING}\ntool print\n{FAILED_BUILD}\n"
        );
        let stderr = format!("{MANIFEST_LINT}error: could not compile `core`\n");
        let empty = ExecutionOutcome::default();
        assert_eq!(lane_verdict(&empty), LaneVerdict::Incomplete);
        let (errors, result) = failed(serial_sweep_end(
            console,
            false,
            &empty,
            &stdout,
            &stderr,
            &owners(),
            CMD,
            "default",
            Ok(()),
        ));
        assert!(matches!(result, Ok(false)));
        assert_eq!(errors[0], CMD);
        let typed = &errors[1];
        // Duplicate records collapse; the member's warning stays and the
        // dependency's goes; the stderr-only manifest lint is typed in.
        assert_eq!(typed.matches("cannot find value").count(), 1, "{typed}");
        assert!(typed.contains("member_w"), "{typed}");
        assert!(!typed.contains("dep_w"), "{typed}");
        assert!(typed.contains("core/Cargo.toml:25:1"), "{typed}");
        // The rest of stderr, the listed lint taken out of it.
        assert!(errors[2].contains("could not compile"), "{errors:?}");
        assert!(!errors[2].contains("consider removing"), "{errors:?}");
        assert_eq!(errors[3], "tool print");
        assert_eq!(
            errors[4],
            "test record: no libtest suite or terminal test record was observed"
        );
        assert_eq!(errors.len(), 5, "{errors:?}");
    }

    #[test]
    fn a_serial_link_failure_keeps_each_targets_linker_output_and_its_hint() {
        let console = &crate::output::ConsoleSession::new();
        let link = |target: &str, note: &str| {
            format!(
                r#"{{"reason":"compiler-message","package_id":"path+file:///x/core#core@0.1.0","target":{{"name":"{target}","kind":["test"]}},"message":{{"level":"error","code":null,"message":"linking with `cc` failed: exit status: 1","spans":[],"children":[{{"level":"note","message":"{note}","spans":[]}}],"rendered":"rendered"}}}}"#
            )
        };
        let native = link(
            "core",
            "/usr/bin/ld: main.o: undefined reference to `sqlite3_open'",
        );
        let stale = link(
            "suite",
            "wild: error: Undefined symbol suite::x, referenced by /t/suite-1.a.rcgu.o",
        );
        let stdout = format!("{native}\n{stale}\n{FAILED_BUILD}\n");
        let empty = ExecutionOutcome::default();
        let (errors, _) = failed(serial_sweep_end(
            console,
            false,
            &empty,
            &stdout,
            "error: could not compile `core`\n",
            &owners(),
            CMD,
            "default",
            Ok(()),
        ));
        let typed = &errors[1];
        assert!(typed.contains("sqlite3_open"), "{typed}");
        assert!(typed.contains("suite::x"), "{typed}");
        assert_eq!(
            typed.matches("brokkr clean --cargo core").count(),
            1,
            "{typed}"
        );
    }

    #[test]
    fn a_failed_exit_fails_a_typed_pass() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::Ok, true);
        assert_eq!(lane_verdict(&record), LaneVerdict::Pass);
        let stdout =
            format!("{FINISHED}\nrunning 1 test\ntest t ... ok\ntest result: ok. 1 passed\n");
        let (errors, result) = failed(serial_sweep_end(
            console,
            false,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ));
        assert!(matches!(result, Ok(false)));
        assert_eq!(errors[0], CMD);
        assert!(errors.len() >= 2, "{errors:?}");
        assert!(
            !errors.iter().any(|e| e.starts_with("test record:")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_clean_exit_with_an_incomplete_record_fails_after_its_structural_reasons() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::Ok, false);
        assert_eq!(lane_verdict(&record), LaneVerdict::Incomplete);
        let stdout = format!("{FINISHED}\ntest result: ok. 1 passed\n");
        let (errors, result) = failed(serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ));
        assert!(matches!(result, Ok(false)));
        assert_eq!(
            errors.last().map(String::as_str),
            Some("test record: a test observation stream never recorded how it ended")
        );
    }

    #[test]
    fn a_blown_budget_ends_the_run_after_the_report() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::TimedOut, true);
        assert_eq!(lane_verdict(&record), LaneVerdict::BudgetBlown);
        let stdout =
            format!("{FINISHED}\ntest t ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n");
        let SerialSweepEnd::BudgetBlown(errors) = serial_sweep_end(
            console,
            false,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ) else {
            panic!("expected a deadline report");
        };
        let message = "a test execution exceeded its deadline in sweep 'u'";
        assert_eq!(errors[0], CMD);
        assert_eq!(errors.last().map(String::as_str), Some(message));
    }

    #[test]
    fn a_green_sweep_keeps_its_owned_warnings() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::Ok, true);
        let stdout =
            format!("{MEMBER_WARNING}\n{DEP_WARNING}\n{FINISHED}\ntest result: ok. 1 passed\n");
        let SerialSweepEnd::Green(diagnostics) = serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            MANIFEST_LINT,
            &owners(),
            CMD,
            "u",
            Ok(()),
        ) else {
            panic!("a passing sweep must be green");
        };
        // The member's compiler warning and manifest lint; the dependency's
        // warning is dropped with the owner filter.
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(
            !diagnostics.iter().any(|d| d.message.contains("dep_w")),
            "{diagnostics:?}"
        );
    }

    /// A site-less warning a dependency emits first and a member emits
    /// second with the same text: the key holds no owner, so the dependency
    /// copy must go before the dedupe or the member's never prints.
    #[test]
    fn a_dependency_copy_seen_first_does_not_hide_a_members_warning() {
        let console = &crate::output::ConsoleSession::new();
        let siteless = |package: &str| {
            format!(
                r#"{{"reason":"compiler-message","package_id":"{package}","message":{{"level":"warning","code":null,"message":"shared site-less warning","spans":[],"children":[],"rendered":"r"}}}}"#
            )
        };
        let dep = siteless("registry+https://github.com/rust-lang/crates.io-index#regex@1.13.1");
        let member = siteless("id-core");
        let record = outcome(TestResult::Ok, true);
        let stdout = format!("{dep}\n{member}\n{FINISHED}\ntest result: ok. 1 passed\n");
        let SerialSweepEnd::Green(diagnostics) = serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            Ok(()),
        ) else {
            panic!("a passing sweep must be green");
        };
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].package_id.as_deref(), Some("id-core"));
        let rendered = super::render_build_diagnostics("cargo test", &diagnostics, true)
            .expect("the member's warning prints");
        assert!(rendered.contains("shared site-less warning"), "{rendered}");
    }

    #[test]
    fn a_failed_gate_ends_the_run_after_the_report() {
        let console = &crate::output::ConsoleSession::new();
        // A typed pass and a clean exit, but the build could not be verified:
        // the command and what cargo printed lead, then the gate's error ends
        // the run.
        let record = outcome(TestResult::Ok, true);
        let stdout = format!("{ERROR}\ntool print\n{FINISHED}\ntest result: ok. 1 passed\n");
        let gate = Err(DevError::Build("unverified".into()));
        let (errors, result) = failed(serial_sweep_end(
            console,
            true,
            &record,
            &stdout,
            "",
            &owners(),
            CMD,
            "u",
            gate,
        ));
        assert!(matches!(result, Err(DevError::Build(ref m)) if m == "unverified"));
        assert_eq!(errors[0], CMD);
        assert!(
            errors.iter().any(|e| e.contains("cannot find value")),
            "{errors:?}"
        );
        assert!(errors.iter().any(|e| e == "tool print"), "{errors:?}");
        // The tail replays raw; the renderer's summary never appears.
        assert_eq!(
            errors.last().map(String::as_str),
            Some("test result: ok. 1 passed")
        );
        assert!(
            !errors.iter().any(|e| e.contains("cargo test: 1 passed")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_blown_budget_outranks_a_failed_gate() {
        let console = &crate::output::ConsoleSession::new();
        let record = outcome(TestResult::TimedOut, true);
        let gate = Err(DevError::Build("unverified".into()));
        assert!(matches!(
            serial_sweep_end(console, false, &record, "", "", &owners(), CMD, "u", gate),
            SerialSweepEnd::BudgetBlown(_)
        ));
    }
}

#[cfg(test)]
mod serial_stdout_tests {
    use super::{SerialStdout, serial_failure_report};

    const ARTIFACT: &str = r#"{"reason":"compiler-artifact","target":{"name":"FAILED_crate"}}"#;
    const BROKEN: &str = r#"{"reason":"compiler-message","message":{"rendered":"secret FAILED"#;
    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;
    const FAILED_BUILD: &str = r#"{"reason":"build-finished","success":false}"#;

    fn report(console: &crate::output::ConsoleSession, stdout: &str, stderr: &str) -> String {
        report_gated(console, stdout, stderr, true)
    }

    fn report_gated(
        console: &crate::output::ConsoleSession,
        stdout: &str,
        stderr: &str,
        gate_accepted: bool,
    ) -> String {
        let streams = SerialStdout::split(stdout);
        let owners = crate::diagnostic::OwnerIndex::from_metadata_at(
            std::path::Path::new("/ws"),
            std::path::Path::new("/ws"),
            &Default::default(),
            &Default::default(),
        );
        let diagnostics = super::owned_build_diagnostics(console, streams.build, stderr, &owners);
        serial_failure_report(&streams, &diagnostics, stderr, gate_accepted).join("\n")
    }

    #[test]
    fn a_refused_build_replays_its_output_without_a_test_headline() {
        let console = &crate::output::ConsoleSession::new();
        // A confirmed terminator and a summary-shaped tail, but the gate
        // refused the build: nothing proves a harness ran, so the tail and
        // stderr replay raw and the build tool's stdout is kept.
        let stdout = format!("tool print\n{FINISHED}\ntest result: ok. 1 passed\n");
        let stderr = "error: test failed, to rerun pass `--lib`\n";
        let text = report_gated(console, &stdout, stderr, false);
        assert!(text.contains("tool print"), "{text}");
        assert!(text.contains("error: test failed"), "{text}");
        assert!(text.contains("test result: ok. 1 passed"), "{text}");
        assert!(!text.contains("exited non-zero"), "{text}");
        assert!(!text.contains("cargo test:"), "{text}");
    }

    #[test]
    fn cargo_records_never_reach_the_test_renderer() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{ARTIFACT}\n{BROKEN}\ntool print\n{FINISHED}\nrunning 1 test\n");
        let streams = SerialStdout::split(&stdout);
        assert!(streams.build.ends_with(&format!("{FINISHED}\n")));
        assert_eq!(streams.tests, "running 1 test\n");
        assert!(streams.build_confirmed());
        let rendered = report(console, &stdout, "");
        assert!(!rendered.contains("secret"), "{rendered}");
        assert!(!rendered.contains("compiler-artifact"), "{rendered}");
        // The undecodable record is a build error, so the tool's line is
        // evidence and prints once.
        assert_eq!(rendered.matches("tool print").count(), 1, "{rendered}");
    }

    #[test]
    fn a_tests_own_cargo_shaped_line_stays_test_output() {
        let own = r#"{"reason":"fixture check FAILED"}"#;
        let stdout = format!("{FINISHED}\n{own}\n");
        let streams = SerialStdout::split(&stdout);
        assert_eq!(streams.tests, format!("{own}\n"));
    }

    #[test]
    fn no_terminator_keeps_everything_build_side() {
        let stdout = format!("{ARTIFACT}\n{BROKEN}\n");
        let streams = SerialStdout::split(&stdout);
        assert_eq!(streams.build, stdout);
        assert_eq!(streams.tests, "");
        assert_eq!(streams.status, None);
        assert!(!streams.build_confirmed());
    }

    #[test]
    fn an_undecodable_success_is_flagged() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = "{\"reason\":\"build-finished\",\"success\":\"true\"}\nrunning 1 test\n";
        let streams = SerialStdout::split(stdout);
        assert_eq!(streams.status, Some(Err(())));
        assert!(!streams.build_confirmed());
        assert_eq!(streams.tests, "running 1 test\n");
        assert!(report(console, stdout, "").contains("malformed build-finished"));
        let tail = format!("{stdout}fixture FAILED\n");
        assert!(report(console, &tail, "").contains("fixture FAILED"));
    }

    #[test]
    fn a_build_error_without_a_summary_keeps_the_tools_stdout() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{BROKEN}\nproc macro says why\n{FAILED_BUILD}\n");
        let rendered = report(console, &stdout, "error: could not compile `x`\n");
        assert!(rendered.contains("proc macro says why"), "{rendered}");
        assert!(rendered.contains("could not compile"), "{rendered}");
        assert!(!rendered.contains("secret"), "{rendered}");
    }

    #[test]
    fn a_stderr_only_build_failure_keeps_the_tools_stdout() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("wrapper note\n{FAILED_BUILD}\n");
        let rendered = report(
            console,
            &stdout,
            "error: failed to run custom build command\n",
        );
        assert_eq!(rendered.matches("wrapper note").count(), 1, "{rendered}");
        assert!(
            rendered.contains("failed to run custom build command"),
            "{rendered}"
        );
    }

    #[test]
    fn a_failed_build_never_headlines_zero_failures() {
        let console = &crate::output::ConsoleSession::new();
        let rendered = report(console, &format!("wrapper note\n{FAILED_BUILD}\n"), "");
        assert!(!rendered.contains("0 failures"), "{rendered}");
        assert!(rendered.contains("wrapper note"), "{rendered}");
    }

    #[test]
    fn a_confirmed_build_keeps_tool_text_out_of_a_test_failure() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("tool FAILED print\n{FINISHED}\nrunning 1 test\ntest t ... FAILED\n");
        let rendered = report(console, &stdout, "");
        assert!(!rendered.contains("tool FAILED print"), "{rendered}");
    }

    #[test]
    fn a_stderr_error_block_after_a_confirmed_build_keeps_the_test_part() {
        let console = &crate::output::ConsoleSession::new();
        let stdout = format!("{FINISHED}\nrunning 1 test\ntest src/lib.rs - a (line 1) ... ok\n");
        let stderr = "error[E0425]: cannot find value `x` in this scope\n --> src/lib.rs:3:13\n\nerror: doctest failed, to rerun pass `--doc`\n";
        let rendered = report(console, &stdout, stderr);
        assert!(rendered.contains("no test summary"), "{rendered}");
        assert!(
            rendered.contains("test src/lib.rs - a (line 1) ... ok"),
            "{rendered}"
        );
        assert!(rendered.contains("error[E0425]"), "{rendered}");
    }
}

#[cfg(test)]
mod serial_record_tests {
    #![allow(clippy::expect_used)]

    use crate::test_runner::{
        Ceilings, LaneVerdict, Launch, LibtestArgs, LibtestInvocation, Observe, RunContext,
        StopSignal, lane_verdict, parse_test_output, run_libtest,
    };

    #[test]
    fn green_summary_before_cancelled_drain_is_incomplete() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("serial_record", "cancelled_drain");
        std::fs::write(
            root.join("harness.sh"),
            r#"printf '%s\n' \
  '{"type":"suite","event":"started","test_count":1}' \
  '{"type":"test","event":"started","name":"example"}' \
  '{"type":"test","event":"ok","name":"example"}' \
  '{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}'
sleep 10 </dev/null 2>/dev/null &
exit 0
"#,
        )
        .expect("write harness fixture");
        let launch = Launch::Direct { program: "/bin/sh" };
        let run = run_libtest(
            console,
            launch,
            LibtestInvocation {
                args: LibtestArgs::from_argv(launch, &["harness.sh"]).expect("fixture argv"),
                cwd: &root,
                state_root: &root,
                env: crate::test_runner::LibtestEnv::Direct(&[]),
                context: RunContext::new(StopSignal::new(|| false), |_| {}),
                abort: None,
            },
            Ceilings::shared_harness(),
            &Observe::default(),
            |_| {},
            |_| {},
            |_| {},
        )
        .expect("run harness fixture");
        assert!(run.captured.success());
        assert!(run.hung.is_none());
        let stdout = String::from_utf8_lossy(&run.captured.stdout);
        let parsed = parse_test_output(&stdout.lines().collect::<Vec<_>>());
        assert!(parsed.is_complete());
        assert_eq!(parsed.passed, 1);
        assert_eq!(run.outcome.summary_counts(), (1, 0));
        assert_eq!(lane_verdict(&run.outcome), LaneVerdict::Incomplete);
        assert!(
            run.outcome
                .incomplete_reason()
                .contains("before it reached EOF")
        );
    }
}

#[cfg(test)]
mod serial_observe_tests {
    use super::super::*;
    use super::*;
    use crate::test_runner::{ObsEvent, Observation, StreamSource};

    fn plan(strict: bool) -> (SerialPlan, BinaryUnit) {
        let b = test_binary_for_tests("core", "test", "suite");
        let unit = BinaryUnit::of(&b);
        let plan = SerialPlan {
            resolution: None,
            units: HashMap::from([(b.executable.clone(), unit.clone())]),
            hashes: HashMap::new(),
            expected: Vec::new(),
            rustdoc: false,
            rustdoc_admission: None,
            strict,
            gate: None,
        };
        (plan, unit)
    }

    fn hear(observe: &SerialObserve<'_>, executable: &str) {
        (observe.sink())(Observation {
            stream: 1,
            source: StreamSource::Harness {
                executable: executable.into(),
            },
            event: ObsEvent::Started { name: "t".into() },
        });
    }

    /// A lane with an inventory attributes its harness streams to the planned
    /// binaries whether or not the run is certifying: the plan attributes, and
    /// only a strict plan also refuses. A harness the plan does not hold is an
    /// unattributed stream, not an attribution to the wrong binary.
    #[test]
    fn a_plan_attributes_harness_streams_without_being_strict() {
        let tap = LaneTap::new(41_001);
        let (p, unit) = plan(false);
        let observe = SerialObserve {
            tap: &tap,
            plan: Some(p),
        };
        hear(&observe, "/t/debug/deps/suite-1");
        assert!(
            tap.seen_units().contains(&unit),
            "the planned harness is attributed to its binary"
        );
        let other = LaneTap::new(41_002);
        let (p, _) = plan(false);
        let observe = SerialObserve {
            tap: &other,
            plan: Some(p),
        };
        hear(&observe, "/t/debug/deps/unknown-9");
        assert!(
            other.seen_units().is_empty(),
            "an unplanned harness is not attributed"
        );
    }
}

#[cfg(test)]
mod build_gate_tests {
    use super::super::*;
    use super::*;
    use crate::test_runner::{BuildGate, GateState};
    use std::sync::Arc;

    /// A planned test executable on disk, the plan's record of it, and the
    /// cargo artifact line that names it.
    fn planned(name: &str) -> (String, PlannedArtifact, String) {
        let dir = crate::test_scratch::SCRATCH.dir("build_gate", name);
        let path = dir.join("suite-1");
        std::fs::write(&path, b"the planned build").expect("write");
        let exe = path.to_string_lossy().into_owned();
        let b = test_binary_for_tests("core", "test", "suite");
        let planned = PlannedArtifact::new(
            None,
            BinaryUnit::of(&b),
            exe.clone(),
            crate::test_runner::hash_file(&path).expect("hash"),
        );
        let line = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": "path+file:///x/core#core@0.1.0",
            "manifest_path": "/x/core/Cargo.toml",
            "target": { "name": "suite", "kind": ["test"] },
            "profile": { "test": true },
            "executable": exe,
        })
        .to_string();
        (exe, planned, line)
    }

    fn verifier(artifact: PlannedArtifact, strict: bool) -> (BuildVerifier, Arc<BuildGate>) {
        let gate = Arc::new(BuildGate::default());
        let v = BuildVerifier {
            check: Some(GateCheck {
                artifacts: vec![artifact],
                target_filters: Vec::new(),
                runtime_fingerprint: Some(Vec::new()),
                support_fingerprint: Vec::new(),
                support: Vec::new(),
            }),
            resolution: None,
            gate: Arc::clone(&gate),
            tap: LaneTap::new(42_001),
            strict,
            stream: Some(ArtifactStream::default()),
            last: None,
        };
        (v, gate)
    }

    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;
    const NEVER: &dyn Fn() -> bool = &|| false;

    /// The run's own build stream is what the gate judges: the planned file
    /// is clean, the same path with other content is drift, and nothing is
    /// decided before the stream ends, a `build-finished` line included.
    #[test]
    fn the_gate_judges_the_runs_own_build() {
        let (_, artifact, line) = planned("clean");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(FINISHED);
        assert_eq!(
            gate.state(),
            GateState::Pending,
            "a terminator line decides nothing"
        );
        v.drained(false, NEVER);
        assert_eq!(gate.state(), GateState::Clean);

        let (exe, artifact, line) = planned("drift");
        std::fs::write(&exe, b"another shape's build").expect("rebuild");
        let (mut v, gate) = verifier(artifact, false);
        v.line(&line);
        v.line(FINISHED);
        v.at_eof(NEVER);
        assert!(
            matches!(gate.state(), GateState::Drift(d) if d.iter().any(|l| l.contains("different content")))
        );
    }

    /// A lookalike terminator a proc macro printed ahead of cargo's neither
    /// ends the stream nor hides the records after it: an executable the plan
    /// never held, built after the copy, is still drift.
    #[test]
    fn a_lookalike_terminator_does_not_end_the_build_stream() {
        let (_, artifact, line) = planned("lookalike");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(FINISHED);
        let (_, _, late) = planned("lookalike-late");
        v.line(&late);
        v.line(FINISHED);
        v.drained(false, NEVER);
        assert!(
            matches!(gate.state(), GateState::Drift(d) if d.iter().any(|l| l.contains("not in the plan")))
        );

        // The last terminator decides: an earlier failure copy does not.
        let (_, artifact, line) = planned("lookalike-failed");
        let (mut v, gate) = verifier(artifact, true);
        v.line(r#"{"reason":"build-finished","success":false}"#);
        v.line(&line);
        v.line(FINISHED);
        v.drained(false, NEVER);
        assert_eq!(gate.state(), GateState::Clean);
    }

    /// A stream that ends with no terminator, or inside a line, is not a
    /// build the gate can vouch for.
    #[test]
    fn an_unterminated_or_unframed_stream_fails_the_gate() {
        let (_, artifact, line) = planned("unterminated");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.drained(false, NEVER);
        assert!(matches!(gate.state(), GateState::Failed(d) if d.contains("no build-finished")));

        let (_, artifact, line) = planned("unframed");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(FINISHED);
        v.drained(true, NEVER);
        assert!(matches!(gate.state(), GateState::Failed(d) if d.contains("inside a line")));
    }

    #[test]
    fn malformed_artifacts_fail_the_gate_even_with_a_success_record() {
        let (_, artifact, line) = planned("malformed");
        let (mut verifier, gate) = verifier(artifact, false);
        verifier.line(r#"{"reason":"compiler-artifact"}"#);
        verifier.line(&line);
        verifier.line(FINISHED);
        verifier.drained(false, NEVER);
        assert!(matches!(gate.state(), GateState::Failed(detail) if detail.contains("malformed")));
    }

    /// A build the plan does not hold - a new executable, a runtime envelope
    /// that changed - is drift too: the comparison is the whole rebuild check.
    #[test]
    fn an_unplanned_executable_or_envelope_is_drift() {
        let (_, artifact, line) = planned("envelope");
        let (mut v, gate) = verifier(artifact, true);
        v.check.as_mut().expect("check").runtime_fingerprint = Some(vec![
            "build-script core out_dir=None linked=[] env=0000000000000000".into(),
        ]);
        v.line(&line);
        v.line(FINISHED);
        v.drained(false, NEVER);
        assert!(
            matches!(gate.state(), GateState::Drift(d) if d.iter().any(|l| l.contains("launch envelope")))
        );
    }

    /// A failed build compares nothing, and what is printed once the stream
    /// has ended never amends a verdict.
    #[test]
    fn a_failed_build_compares_nothing_and_later_output_is_ignored() {
        let (_, artifact, line) = planned("failed");
        let (mut v, gate) = verifier(artifact, true);
        v.line(&line);
        v.line(r#"{"reason":"build-finished","success":false}"#);
        v.drained(false, NEVER);
        assert_eq!(gate.state(), GateState::BuildFailed);
        v.line(FINISHED);
        v.drained(false, NEVER);
        v.at_eof(NEVER);
        assert_eq!(gate.state(), GateState::BuildFailed);
    }

    /// After the run: a certifying lane fails on anything but a clean or a
    /// failed build; one that is not is never refused - its inventory is
    /// superseded - except where the comparison itself could not be made.
    #[test]
    fn the_gate_outcome_follows_the_claim() {
        let console = &crate::output::ConsoleSession::new();
        let tap = LaneTap::new(42_002);
        let drift = GateState::Drift(vec!["x was rebuilt".into()]);
        assert!(gate_outcome(console, &GateState::Clean, true, true, "u", &tap).is_ok());
        assert!(gate_outcome(console, &GateState::BuildFailed, true, false, "u", &tap).is_ok());
        assert!(gate_outcome(console, &GateState::BuildFailed, false, true, "u", &tap).is_err());
        assert!(
            gate_outcome(console, &GateState::Pending, true, false, "u", &tap).is_ok(),
            "cargo's own failure"
        );
        assert!(gate_outcome(console, &drift, true, true, "u", &tap).is_err());
        assert!(gate_outcome(console, &GateState::Expired, true, true, "u", &tap).is_err());
        assert!(gate_outcome(console, &GateState::Pending, true, true, "u", &tap).is_err());
        assert!(gate_outcome(console, &drift, false, true, "u", &tap).is_ok());
        assert!(gate_outcome(console, &GateState::Expired, false, true, "u", &tap).is_ok());
        assert!(
            gate_outcome(
                console,
                &GateState::Failed("gone".into()),
                false,
                true,
                "u",
                &tap
            )
            .is_err()
        );
    }
}
