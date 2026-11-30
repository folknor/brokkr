// The serial `cargo test` lane and what surrounds it: sweep shape
// descriptions, `build_packages` support builds and their fingerprint, the
// harness-shim fallback, and the `BuildVerifier` that holds the run's own
// artifact stream to the plan and settles the shim's build gate.
// `test_execution_tests.rs` has the check command's extracted tests.

crate::policy::declare! {
    BUILD_VERIFIER_POLICIES in "src/check_cmd/test_execution.rs" {
        const BUILD_VERIFIER_POLL: Milliseconds = 10;
            "Serial build verifier result poll interval";
    }
}

/// The feature-shape fragment of [`describe_sweep`], read back out of the
/// feature argv a request hands cargo (its projection, not the configured
/// list) so it can never drift from what cargo is actually handed.
fn describe_features(args: &[String]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--all-features" => parts.push("all-features".into()),
            "--no-default-features" => parts.push("no-default".into()),
            "--features" => {
                if let Some(list) = it.next() {
                    parts.push(format!("+{list}"));
                }
            }
            other => {
                if let Some(list) = other.strip_prefix("--features=") {
                    parts.push(format!("+{list}"));
                }
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// One-line human shape of a sweep: what distinguishes it from its siblings -
/// package scope, feature shape, rustflags - plus the test-phase-only bits
/// (libtest filters, thread policy) when `for_test`.
///
/// A green run never prints it: the shape is config plus invocation,
/// identical run to run. It goes to the run log and the status line, and a
/// failing sweep prints it beside its failing command. The full cargo command
/// is ~90% profile boilerplate repeated identically across every sweep (a
/// 14-entry `--skip` list dwarfs the `-p`/`--features` part that actually
/// varies), so the shape is the readable form of it. `rustflags` is always
/// surfaced here even though it is a single config field: it silently
/// redirects the sweep to an isolated target dir, and the log is where an
/// unexplained full recompile gets explained.
///
/// `selection` is what this run of the sweep selects (the phase's selection,
/// or one resolution of it), so the shape says what actually runs, not what
/// the config declares: an override names its packages, a one-package
/// selection names its package, a bare selection is cargo's default one - not
/// a claim about the workspace. `features` is the matching feature argv: one
/// request's projection, or for a lane-level line the tokens some run of the
/// lane carries ([`Attempt::described_features`]).
pub(crate) fn describe_sweep(
    sweep: &PlannedSweep,
    for_test: bool,
    selection: &Selection,
    features: &[String],
) -> String {
    let mut parts: Vec<String> = vec![match selection {
        Selection::Override { packages, .. } => {
            packages.iter().map(|pkg| format!("-p {pkg}")).collect::<Vec<_>>().join(" ")
        }
        Selection::Explicit(packages) => match packages.as_slice() {
            [one] => format!("-p {one}"),
            _ => output::count(packages.len(), "pkg"),
        },
        Selection::WorkspaceExcluding(excluded) => {
            format!("workspace -{}", output::count(excluded.len(), "pkg"))
        }
        Selection::Bare => "default selection".into(),
    }];

    // Suppress a feature fragment that just restates the label: the legacy
    // no-`[[check]]` path synthesizes a sweep literally named `all-features`,
    // and `clippy all-features: default selection, all-features` is noise.
    parts.extend(
        describe_features(features).filter(|feat| *feat != sweep.label),
    );

    if !sweep.rustflags.is_empty() {
        parts.push(format!(
            "rustflags {} (isolated target)",
            sweep.rustflags.join(" ")
        ));
    }

    // Surfaced for the same reason as `rustflags` below it: a pinned
    // resolution changes which features are on, so it compiles different code
    // - and package mode also sends the sweep to its own target dir. An
    // unexplained full rebuild is exactly what a collapsed log must not hide,
    // and the mode is the single most load-bearing fact about such a lane.
    // `auto` prints nothing: it is the status quo, and naming it on every
    // line of every ordinary run would be noise.
    if let Some(mode) = sweep.effective_unification().describe() {
        let isolated = if sweep.effective_unification().is_per_package() {
            " (isolated target)"
        } else {
            ""
        };
        parts.push(format!("unification {mode}{isolated}"));
    }

    // Surfaced for the same reason as `rustflags`: a non-default profile
    // sends the sweep to a different `target/` subdirectory and compiles it
    // from scratch there, and an unexplained full rebuild is exactly what a
    // collapsed log must not hide. Only when set - an unset profile is the
    // command's default and says nothing.
    if let Some(p) = sweep.profile() {
        parts.push(format!("profile {}", p.target_subdir()));
    }
    // Same reason: a target sweep compiles everything again under
    // `target/<triple>/`.
    if let Some(triple) = sweep.target() {
        parts.push(format!("target {triple}"));
    }

    if for_test {
        let filters = sweep.lane_filters();
        let execution = sweep.lane_exec();
        let skips = filters.skips().filter(|f| f.package.is_none()).count();
        if skips > 0 {
            parts.push(format!("{skips} skips"));
        }
        if filters.include_ignored {
            parts.push("include-ignored".into());
        }
        for target in &filters.targets {
            parts.push(target.describe());
        }
        for excluded in &filters.exclude {
            parts.push(format!("exclude {}", excluded.as_str()));
        }
        for filter in filters.only() {
            parts.push(format!("filter {}", filter.pattern));
        }
        parts.push(
            if matches!(execution, crate::profile::LaneExec::DocOnly { .. }) {
                // Serial by construction, and the lane's whole identity: an
                // unexplained `--doc` invocation is the one thing a collapsed
                // log must not hide.
                "doc-only"
            } else if matches!(execution, crate::profile::LaneExec::Parallel { .. })
                || matches!(
                    execution,
                    crate::profile::LaneExec::Serial { threads } if threads.is_cargo_mediated()
                )
                || matches!(
                    execution,
                    crate::profile::LaneExec::Nextest { threads } if threads != Some(1)
                )
            {
                "parallel"
            } else {
                "serial"
            }
            .into(),
        );

        if matches!(execution, crate::profile::LaneExec::Isolated) {
            parts.push("process-isolated".into());
        }

        let package_skips = filters.skips().filter(|f| f.package.is_some()).count();
        if package_skips > 0 {
            parts.push(format!("{package_skips} pkg-skips"));
        }
    }

    parts.join(", ")
}

/// The `cargo build` argv for one `build_packages` pre-build.
///
/// The pre-build is one of the sweep's compiling paths, so it carries the
/// sweep's pinned unification like every other: the binaries the tests spawn
/// must come from the same feature graph as the tests themselves, or a
/// package-mode lane runs its tests against a binary built under ambient
/// resolution.
fn pre_build_args(sweep: &PlannedSweep, req: &SupportRequest, config_args: &[String]) -> Vec<String> {
    // One JSON stream carries both the support executables and typed compiler
    // diagnostics. The message format does not enter cargo's fingerprint.
    let mut args: Vec<String> = vec!["build".into(), "--message-format=json".into()];
    args.extend(config_args.iter().cloned());
    // The profile must match BROKKR_TEST_BIN_DIR, and the support request
    // carries only features its package can resolve.
    args.extend(support_selection_args(sweep, req, sweep.cargo_profile()));
    args
}

/// One executable a `build_packages` pre-build produced: what a test reaches
/// through `BROKKR_TEST_BIN_DIR`, which no test build's artifact stream names
/// when the package sits outside the test selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupportArtifact {
    /// Full cargo package id from the artifact stream.
    pub(crate) package: String,
    pub(crate) target: String,
    pub(crate) executable: String,
}

fn collect_support_artifacts<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<SupportArtifact> {
    #[derive(serde::Deserialize)]
    struct Artifact {
        reason: String,
        package_id: String,
        #[serde(default)]
        target: Option<Target>,
        #[serde(default)]
        executable: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Target {
        name: String,
        #[serde(default)]
        kind: Vec<String>,
    }
    let mut out: Vec<SupportArtifact> = Vec::new();
    for line in lines {
        let Ok(a) = serde_json::from_str::<Artifact>(line) else { continue };
        if a.reason != "compiler-artifact" {
            continue;
        }
        let (Some(target), Some(executable)) = (a.target, a.executable) else { continue };
        // A dependency's build script is the build's machinery, not a
        // support executable anything at test time reads.
        if target.kind.iter().any(|k| k == "custom-build") {
            continue;
        }
        let art = SupportArtifact { package: a.package_id, target: target.name, executable };
        if !out.contains(&art) {
            out.push(art);
        }
    }
    out
}

/// Require an authoritative build stream before using any support artifacts.
pub(crate) fn checked_support_artifacts(stdout: &str, package: &str) -> Result<Vec<SupportArtifact>, DevError> {
    let Ok((stream, finished)) =
        ArtifactStream::completed(stdout, |_| Ok::<(), std::convert::Infallible>(()));
    if finished == Some(Ok(true)) && !stream.malformed {
        return Ok(collect_support_artifacts(stdout.lines()));
    }
    Err(DevError::Build(format!(
        "incomplete support artifact stream for package '{package}': \
         expected valid artifact records and a successful build-finished record"
    )))
}

/// The first Cargo build status on stdout is taken as cargo's. Output after
/// it can come from a test and must not replace it. On a stream test binaries
/// share, nothing tells cargo's terminator from a proc macro's earlier copy,
/// so this only classifies a failure for reporting and the journal; cargo's
/// exit and the typed test record still decide the run.
pub(crate) fn cargo_build_status<'a>(
    lines: impl IntoIterator<Item = &'a str>,
) -> Option<Result<bool, ()>> {
    lines.into_iter().find_map(|line| match CargoRecord::parse(line) {
        Some(CargoRecord::BuildFinished(status)) => Some(status),
        _ => None,
    })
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
    let has_test_summary =
        gate_accepted && streams.tests.lines().any(|line| line.starts_with("test result:"));
    if streams.status == Some(Err(())) {
        out.push("cargo reported a malformed build-finished record".to_owned());
    }
    let build_confirmed = gate_accepted && streams.build_confirmed();
    let has_compile_error = diagnostics.iter().any(crate::diagnostic::Diagnostic::is_error);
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
    errors.extend(serial_failure_report(&streams, &diagnostics, stderr, gate.is_ok()));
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
            errors.push(format!("a test execution exceeded its deadline in sweep '{unit}'"));
            return SerialSweepEnd::BudgetBlown(errors);
        }
        test_runner::LaneVerdict::Pass
        | test_runner::LaneVerdict::Fail
        | test_runner::LaneVerdict::Stopped => Ok(false),
    };
    let result = gate.and(result);
    SerialSweepEnd::Failed { errors, result }
}

/// A shared uplift path can hold only one support executable at launch.
fn verify_support_paths(artifacts: &[SupportArtifact]) -> Result<(), DevError> {
    let mut by_path = std::collections::HashMap::new();
    for artifact in artifacts {
        if let Some(first) = by_path.insert(&artifact.executable, artifact)
            && first != artifact
        {
            return Err(DevError::Build(format!(
                "support executables {} ({}) and {} ({}) share the path {}",
                first.target, first.package, artifact.target, artifact.package, artifact.executable
            )));
        }
    }
    Ok(())
}

/// The support executables' identities as fingerprint lines: package,
/// target, path and content hash, sorted. Hashed when called - after the
/// lane's own builds, which can re-uplift a support bin over the pre-build's,
/// so the file hashed is the one the lane's tests will read.
pub(crate) fn support_fingerprint(artifacts: &[SupportArtifact]) -> Result<Vec<String>, DevError> {
    support_fingerprint_with(artifacts, &mut |exe| {
        crate::test_runner::hash_file_at(crate::test_runner::HashSite::Support, Path::new(exe))
            .map_err(|e| DevError::io_at("cannot hash a support executable", Path::new(exe), e))
    })
}

/// [`support_fingerprint`] with each executable's digest from `digest`: the
/// lane's snapshot on the checked route, so the plan's support identities are
/// the observation the post-listing check accepted, not a later read.
pub(crate) fn support_fingerprint_with(
    artifacts: &[SupportArtifact],
    digest: &mut dyn FnMut(&str) -> Result<String, DevError>,
) -> Result<Vec<String>, DevError> {
    // Cargo reports link-search directories separately from executable paths.
    // Hashing their contents would include unrelated files and still miss
    // libraries resolved through inherited loader paths.
    verify_support_paths(artifacts)?;
    let mut out = Vec::with_capacity(artifacts.len());
    for a in artifacts {
        let hash = digest(&a.executable)?;
        out.push(format!("support {} {} {} {hash}", a.package, a.target, a.executable));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Build one binary package with the sweep's feature flags, returning the
/// executables it produced. Compiler messages and manifest lints use the same
/// structured diagnostic path as clippy and rustdoc.
#[allow(
    clippy::too_many_arguments,
    reason = "The build uses both the support request and its enclosing sweep."
)]
fn run_sweep_pre_build(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    req: &SupportRequest,
    env: &[(String, String)],
    config_args: &[String],
    owners: &crate::diagnostic::OwnerIndex,
    commands: bool,
) -> Result<Vec<SupportArtifact>, DevError> {
    let package = req.package();
    let args = pre_build_args(sweep, req, config_args);

    // A pre-build is part of its sweep's shape: logged, shown as the status,
    // printed only under `--commands`.
    let shape = format!("build {package} (sweep: {})", sweep.label);
    console.status(&shape);
    console.detail(&shape);
    let command = output::CommandLine {
        program: "cargo".as_ref(),
        args: &args,
        cwd: project_root,
    };
    cargo_line(
        console,
        commands,
        &format!("{command} # sweep build {:?}", sweep.label),
    );

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let captured = run_check_cargo(console, &arg_refs, project_root, &env_refs)?;

    let stdout = String::from_utf8_lossy(&captured.stdout);
    let stderr = String::from_utf8_lossy(&captured.stderr);
    if captured.success() {
        let diagnostics = owned_build_diagnostics(console, &stdout, &stderr, owners);
        if let Some(warnings) = render_build_diagnostics("cargo build", &diagnostics, true) {
            note_warning(console, &warnings, &sweep.label);
        }
        return checked_support_artifacts(&stdout, package);
    }

    // Printed even under `--commands`: the streamed line is neither adjacent
    // to this failure nor attributable among several runs.
    let report = pre_build_failure_report(
        console,
        package,
        &sweep.label,
        &command,
        &stdout,
        &stderr,
        owners,
    );
    let messages = std::iter::once(report.headline).chain(report.body);
    Err(DevError::ReportedDiagnostic(
        console.report_errors(messages),
    ))
}

/// What a support pre-build cargo exited nonzero on reports, in print order.
#[derive(Debug)]
struct PreBuildFailure {
    /// The package and sweep lead the report and identify the failed build.
    headline: String,
    /// One `output::error` message each, possibly multi-line: the failing
    /// command, the typed diagnostics when one is visible, the rest of stderr
    /// with its manifest lints taken out, then the non-record stdout.
    body: Vec<String>,
}

fn pre_build_failure_report(
    console: &ConsoleSession,
    package: &str,
    sweep_label: &str,
    command: &output::CommandLine<'_>,
    stdout: &str,
    stderr: &str,
    owners: &crate::diagnostic::OwnerIndex,
) -> PreBuildFailure {
    let headline = format!("build failed for package '{package}' in sweep '{sweep_label}'");
    let mut body = vec![format!("failing command: {command}")];
    let diagnostics = owned_build_diagnostics(console, stdout, stderr, owners);
    if let Some(rendered) = render_build_diagnostics("cargo build", &diagnostics, false) {
        body.push(rendered);
    }
    let remaining_stderr = stderr_without_manifest_lints(stderr);
    if !remaining_stderr.trim().is_empty() {
        body.push(remaining_stderr.trim().to_owned());
    }
    let tool_stdout = crate::cargo_json::non_record_lines(stdout);
    if !tool_stdout.trim().is_empty() {
        body.push(tool_stdout.trim_end().to_owned());
    }
    PreBuildFailure { headline, body }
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

/// The target-kind args a serial or doc-only lane's `cargo test` carries. A
/// doc-only sweep runs doctests and nothing else - `--doc` is cargo's
/// exclusive doctest pseudo-target, and forwarded or configured selectors were
/// refused up front, so nothing can widen it. Otherwise doctests are excluded
/// unless the project opted in (`[test] doctests = true`): rustdoc's separate
/// doctest pass is too costly for the edit loop, and a complete claim runs
/// them in its derived carriers instead. `--tests` selects lib + bins +
/// integration but not doctests. A sweep that already carries an explicit
/// target selector (a profile's `--test <name>`, a forwarded one) decides its
/// targets itself, and `--tests` would wrongly broaden it. The serial lane's
/// preparation builds with exactly these ([`build_serial`]).
pub(crate) fn serial_target_args(sweep: &PlannedSweep, doctests: bool, forwarded: &ForwardedArgs) -> Vec<String> {
    if sweep.lane_exec().is_doc_only() {
        vec!["--doc".into()]
    } else if !doctests && !serial_has_explicit_targets(sweep, forwarded) {
        vec!["--tests".into()]
    } else {
        Vec::new()
    }
}

pub(crate) fn serial_has_explicit_targets(sweep: &PlannedSweep, forwarded: &ForwardedArgs) -> bool {
    !sweep.lane_filters().targets.is_empty() || forwarded.has_target_selector()
}

pub(crate) fn lane_selects_only_doctests(sweep: &PlannedSweep, forwarded: &ForwardedArgs) -> bool {
    match lane_kind(sweep) {
        LaneKind::DocOnly => true,
        LaneKind::Serial => forwarded.selects_doctests(),
        LaneKind::Parallel | LaneKind::Isolated | LaneKind::Nextest => false,
    }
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

/// Whether a cargo request carries the sweep's target selectors or only its
/// build shape. The latter leaves lane filters to the per-binary inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CargoSelectionPurpose {
    TestLane,
    Shape,
}

/// The cargo selection for one already planned resolution. This is the one
/// builder for profile, unification, package and projected feature flags; only
/// a test-lane request additionally carries the sweep's cargo target filters.
///
/// Every cargo run that compiles a sweep (clippy, rustdoc, the pre-build, the
/// test run, the per-binary reproduction and the coverage enumeration) goes
/// through here, because a profile or unification mismatch between any two
/// of them is a silent rebuild at best and lint results for a build that
/// never ran at worst.
pub(crate) fn cargo_selection_args(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    profile: crate::config::SweepProfile,
    purpose: CargoSelectionPurpose,
) -> Vec<String> {
    crate::build_purpose::sweep_args(
        sweep, run.package_args(), run.feature_args(), profile,
        if purpose == CargoSelectionPurpose::TestLane {
            sweep.lane_filters().cargo_args()
        } else {
            Vec::new()
        },
    )
}

/// The profile, unification pin, and projected package request for one
/// `build_packages` support build. Both `check` and `brokkr test` use this
/// fragment so the support executable is built under the sweep's graph.
pub(crate) fn support_selection_args(
    sweep: &PlannedSweep,
    request: &SupportRequest,
    profile: crate::config::SweepProfile,
) -> Vec<String> {
    crate::build_purpose::sweep_args(
        sweep, request.package_args(), request.feature_args(), profile, Vec::new(),
    )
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
    /// arguments, so the sweep alone determines it ([`lane_runs_doctests`]).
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
        let Some(stream) = &mut self.stream else { return };
        if let Some(status) = stream.line(line) {
            self.last = Some(status);
        }
    }

    /// The drain found the pipe empty after a shim arrived. `partial` says
    /// bytes were left after the last line feed, which cargo never writes.
    fn drained(&mut self, partial: bool, cancelled: &dyn Fn() -> bool) {
        let Some(stream) = self.stream.take() else { return };
        self.finish(stream, partial, cancelled);
    }

    /// Cargo exited successfully, its stdout reached a clean EOF and no shim
    /// ever arrived: nothing ran, and the stream is complete. The caller
    /// checks those conditions; `cancelled` is the lane's stop.
    fn at_eof(&mut self, cancelled: &dyn Fn() -> bool) {
        let Some(stream) = self.stream.take() else { return };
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
            Some(Err(())) => GateState::Failed("cargo reported a malformed build-finished record".into()),
            Some(Ok(true)) if stream.malformed => {
                GateState::Failed("cargo reported malformed build artifacts".into())
            }
            Some(Ok(true)) => {
                let Some(check) = self.check.take() else { return };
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
            self.tap.record(JournalRecord::LaneSuperseded { lane: self.tap.lane(), reason: superseded_reason(drift) });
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
            return Some(GateState::Failed(format!("cannot start artifact comparison: {error}")));
        }

        Self::poll_verdict(|wait| receive.recv_timeout(wait), cancelled)
    }

    // The timed receive wakes on a verdict. Its interval bounds how long a
    // quiet worker can delay observing drain cancellation.
    fn poll_verdict(
        mut receive: impl FnMut(Duration) -> Result<crate::test_runner::GateState, std::sync::mpsc::RecvTimeoutError>,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<crate::test_runner::GateState> {
        use crate::test_runner::GateState;
        use std::sync::mpsc::RecvTimeoutError;

        while !cancelled() {
            match receive(BUILD_VERIFIER_POLL) {
                Ok(verdict) => return (!cancelled()).then_some(verdict),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Some(GateState::Failed("artifact comparison ended without a verdict".into()));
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
        match drift_check.compare_built(&[(resolution, stream.binaries)], &stream.index, &check.support) {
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
        let units = self.plan.as_ref().map(|p| p.units.clone()).unwrap_or_default();
        self.tap.sink(
            move |source| match source {
                crate::test_runner::StreamSource::Harness { executable } => match units.get(executable) {
                    Some(unit) => StreamOrigin::Binary {
                        resolution: resolution.clone(),
                        unit: unit.clone(),
                        one_test: None,
                    },
                    None => StreamOrigin::Unattributed { detail: format!("harness {executable}") },
                },
                crate::test_runner::StreamSource::Rustdoc => {
                    StreamOrigin::Doctest { resolution: resolution.clone() }
                }
                crate::test_runner::StreamSource::Cargo | crate::test_runner::StreamSource::Process => {
                    StreamOrigin::Unattributed { detail: "cargo's shared stream".into() }
                }
                // A serial lane runs no nextest engine; were one to report
                // here, nothing could attribute its stream to a binary.
                crate::test_runner::StreamSource::Engine => {
                    StreamOrigin::Unattributed { detail: "nextest engine stream".into() }
                }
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
                    origin: StreamOrigin::Unattributed { detail: format!("harness {exe}") },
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
#[allow(clippy::too_many_lines, clippy::too_many_arguments, clippy::cognitive_complexity)]
fn run_one_test_sweep(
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
    let gate_check = observe.plan.as_ref().and_then(|p| p.gate.clone()).filter(|_| use_shim);
    let gate = gate_check.as_ref().map(|_| std::sync::Arc::new(crate::test_runner::BuildGate::default()));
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
    let verifier = std::sync::Arc::new(std::sync::Mutex::new(gate_check.zip(gate.clone()).map(|(check, gate)| {
        BuildVerifier {
            check: Some(check),
            resolution: run.resolution.clone(),
            gate,
            tap: observe.tap.clone(),
            strict,
            stream: Some(ArtifactStream::default()),
            last: None,
        }
    })));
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
        (None, Selection::Override { packages, .. }) => format!("{} ({})", sweep.label, packages.join(", ")),
        (None, _) => sweep.label.clone(),
    };

    // Reprinted on any failure below, `--commands` or not: when a sweep fails,
    // the copy-pasteable cargo line is the most useful thing in the output, and
    // one streamed earlier is neither beside the failure nor attributable.
    let full_command = format!("failing command: {command} # sweep {unit:?}");

    let env_refs: Vec<(&str, &str)> = env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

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
            let mut slot = drain_verifier.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(v) = slot.as_mut() else { return };
            match event {
                test_runner::StdoutEvent::Line(line) => v.line(line),
                test_runner::StdoutEvent::Drained { partial } => {
                    v.drained(partial, &|| cancel.load(std::sync::atomic::Ordering::Acquire));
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
    let test_runner::LibtestRun { captured, hung, completed, outcome, stdout_clean_eof, .. } = libtest_run;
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
        observe.tap.note_build_failure(Resolution::from_option(run.resolution.as_deref()));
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
        && matches!(verdict, test_runner::LaneVerdict::Pass | test_runner::LaneVerdict::Incomplete)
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

    // Successful exit, but a profile/filter combo could still have
    // collected zero tests - cargo exits 0 with `0 passed; 0 failed`
    // and the user thinks `brokkr check` validated something. Fail
    // loudly when at least one suite ran but every test was filtered
    // out, since that's the silent-wrong-run shape. Suites = 0 (parse
    // failure) is also fatal: we can't tell what cargo did.
    let stdout_lines: Vec<&str> = stdout.lines().collect();
    let parsed = crate::test_runner::parse_test_output(&stdout_lines);
    if zero_test_run(&parsed) {
        let label = if multi {
            format!(" (sweep: {})", sweep.label)
        } else {
            String::new()
        };
        console.error(&format!(
            "cargo test: zero tests ran{label} ({}, {} filtered out) - \
             a profile/filter combo collected no work; treat as a wrong-run.",
            output::count(parsed.suites, "suite"),
            parsed.filtered_out,
        ));
        console.error(&full_command);
        return Ok(false);
    }

    // The legacy summaries also need to agree before we use their
    // filtered-out count.
    if let crate::test_runner::Completeness::Incomplete { reason } = &parsed.completeness {
        let label = if multi {
            format!(" (sweep: {})", sweep.label)
        } else {
            String::new()
        };
        console.error(&format!(
            "cargo test: the test stream did not finish reporting{label}: {reason}. Observed \
             {} passed, {} failed, {} ignored. The process exited successfully, so this is a \
             harness that stopped talking rather than a failing test - treat as a wrong-run.",
            parsed.passed, parsed.failed, parsed.ignored
        ));
        console.error(&full_command);
        return Ok(false);
    }

    // The symmetric close to "running tests" above: always account for how
    // many tests actually ran, 0 or thousands - into the phase's grouped test
    // line, and per unit into the run log. On a green run every counted test
    // passed (a failure returns early). The wrong-run shapes were already
    // caught by `zero_test_run`, so a 0 here is a *legitimate* empty run, and
    // the grouped line names it rather than letting it vanish into the total;
    // on an explicit `-p` spot-check it also earns a warning, since `--tests`
    // excludes doctests and an all-doctest crate greens on clippy alone.
    let (passed, _, ignored) = outcome.counts();
    let passed = usize::try_from(passed)
        .map_err(|_| DevError::Build("observed pass count exceeds usize".into()))?;
    let ignored = usize::try_from(ignored)
        .map_err(|_| DevError::Build("observed ignored count exceeds usize".into()))?;
    note_tests(console, passed, ignored, parsed.filtered_out);
    console.detail(&format!(
        "test {unit}: {passed} passed, {ignored} ignored, {} filtered out",
        parsed.filtered_out
    ));
    if passed == 0 {
        let why = if ignored > 0 {
            format!("{unit} (all {ignored} ignored)")
        } else {
            unit.clone()
        };
        note_empty_unit(console, why);
    }
    let spot_check = run.resolution.is_some() || matches!(run.selection, Selection::Override { .. });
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

/// True when a successful `cargo test` run actually validated nothing.
///
/// Two distinct shapes:
/// - `suites == 0`: parser found no `test result:` line at all (cargo
///   succeeded but emitted unexpected output, or all suites were
///   filtered out by `--test cli_x` matching nothing). Treat as fatal:
///   we can't tell what ran.
/// - `passed + failed + ignored == 0` while at least one suite ran and
///   `filtered_out > 0`: every test in the matched suites was excluded
///   by the libtest filter (`--skip` / positional name). The user
///   thinks they tested something; they didn't.
///
/// A suite that legitimately defines zero tests (`#[cfg(test)] mod`
/// with no `#[test]`s) prints `running 0 tests` + `0 filtered out` and
/// is *not* flagged - that's a real, if empty, run.
fn zero_test_run(p: &crate::test_runner::ParsedTestResults) -> bool {
    if p.suites == 0 {
        return true;
    }
    // A truncated stream is not a zero-test run - it is a run that stopped
    // reporting, and its zeros mean "never said" rather than "nothing matched".
    // Calling it a wrong-run would blame the filter for a crash; the caller's
    // exit-status and timeout paths own that case.
    if !p.is_complete() {
        return false;
    }
    p.accounted() == 0 && p.filtered_out > 0
}

