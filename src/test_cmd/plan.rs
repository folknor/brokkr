//! Sweep selection, cargo build shapes, and harness discovery.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};

use crate::cargo::packages::{PackageSelection, WorkspaceMembers, is_glob};
use crate::cargo_filter;
use crate::check_cmd::{self, LaneEntry};
use crate::config::{self, DevConfig, SweepProfile};
use crate::error::DevError;
use crate::output;
use crate::profile::PlannedSweep;
use crate::project::Project;
use crate::rustflags;
use crate::test_runner;
use crate::test_runner::ceilings::CARGO_OUTPUT_IDLE_TIMEOUT;

use super::focused;
use super::verdict::{Outcome, RunReport};

/// The whole run's shape, printed up front: the sweeps the run is eligible to
/// go through, so a PASS in the first one is visibly not the end of the
/// command. Rendered from the run's selection.
///
/// It is also the only place a scope-excluded or deduped sweep is named -
/// those print no SKIP line of their own - so it keeps the reasons apart: a
/// sweep whose `packages` list leaves the package out, one that excludes it by
/// `test_exclude_packages`, one requiring the profile the invocation's flag
/// did not ask for, and one that would run exactly what an earlier sweep runs.
/// `unselected` is [`project_targets`]'s answer per sweep.
pub(super) fn sweep_plan_line(
    sweeps: &[PlannedSweep],
    selection: &check_cmd::PhaseSelection,
    unselected: &[Option<Unselected>],
    pkg: &str,
) -> String {
    let mut eligible: Vec<&str> = Vec::new();
    let mut not_listed: Vec<&str> = Vec::new();
    let mut excluded: Vec<&str> = Vec::new();
    let mut untargeted: Vec<&str> = Vec::new();
    let mut libless: Vec<&str> = Vec::new();
    // By required profile; one invocation asks for one profile, so in
    // practice a single group.
    let mut requiring: Vec<(SweepProfile, Vec<&str>)> = Vec::new();
    let mut deduped: Vec<String> = Vec::new();
    for (i, (s, entry)) in sweeps.iter().zip(selection.entries().iter()).enumerate() {
        match entry {
            LaneEntry::Attempt(_) => eligible.push(&s.label),
            LaneEntry::Excluded(e) => match e.cause() {
                check_cmd::ExclusionCause::Profile(conflict) => {
                    match requiring.iter_mut().find(|(p, _)| *p == conflict.required) {
                        Some((_, labels)) => labels.push(&s.label),
                        None => requiring.push((conflict.required, vec![&s.label])),
                    }
                }
                check_cmd::ExclusionCause::Packages => match exclusion_rule(e.package_notes()) {
                    Some(check_cmd::AdmissionRule::TestExcluded) => excluded.push(&s.label),
                    Some(check_cmd::AdmissionRule::NoSelectedTarget) => {
                        match unselected.get(i).copied().flatten() {
                            Some(Unselected::DocLibrary) => libless.push(&s.label),
                            _ => untargeted.push(&s.label),
                        }
                    }
                    _ => not_listed.push(&s.label),
                },
            },
            LaneEntry::Deduped(d) => {
                let onto = sweeps.get(d.onto().get()).map_or("?", |o| o.label.as_str());
                deduped.push(format!("{} (as {onto})", s.label));
            }
            LaneEntry::Disabled(_) | LaneEntry::NotApplicable(_) => {}
        }
    }
    let mut line = format!(
        "{} for {pkg}: {}",
        output::count(eligible.len(), "sweep"),
        eligible.join(", ")
    );
    let mut out = Vec::new();
    if !not_listed.is_empty() {
        out.push(format!("not this package: {}", not_listed.join(", ")));
    }
    if !excluded.is_empty() {
        out.push(format!(
            "excluded by test_exclude_packages: {}",
            excluded.join(", ")
        ));
    }
    if !untargeted.is_empty() {
        out.push(format!(
            "none of their test targets here: {}",
            untargeted.join(", ")
        ));
    }
    if !libless.is_empty() {
        out.push(format!(
            "no library to doctest here: {}",
            libless.join(", ")
        ));
    }
    for (profile, labels) in &requiring {
        out.push(format!(
            "requires {}: {}",
            profile.name(),
            labels.join(", ")
        ));
    }
    if !deduped.is_empty() {
        out.push(format!("deduped: {}", deduped.join(", ")));
    }
    if !out.is_empty() {
        line.push_str(&format!(" ({})", out.join("; ")));
    }
    line
}

/// The rule that excluded `brokkr test`'s one package from a sweep. One
/// package, so one note.
pub(super) fn exclusion_rule(
    notes: &[check_cmd::AdmissionNote],
) -> Option<check_cmd::AdmissionRule> {
    notes.first().map(|n| n.rule)
}

/// The lone-sweep SKIP line's wording for an exclusion. `unselected` is the
/// sweep's [`project_targets`] answer.
pub(super) fn exclusion_describe(
    excluded: &check_cmd::Excluded,
    unselected: Option<Unselected>,
) -> String {
    if let check_cmd::ExclusionCause::Profile(conflict) = excluded.cause() {
        return conflict.to_string();
    }
    match exclusion_rule(excluded.package_notes()) {
        Some(check_cmd::AdmissionRule::TestExcluded) => {
            "package excluded from this sweep (test_exclude_packages)"
        }
        Some(check_cmd::AdmissionRule::NoSelectedTarget)
            if unselected == Some(Unselected::DocLibrary) =>
        {
            "package has no library that `cargo test --doc` can test"
        }
        Some(check_cmd::AdmissionRule::NoSelectedTarget) => {
            "package has none of the test targets this sweep selects (tests, lib_tests)"
        }
        _ => "package not in this sweep's packages list",
    }
    .to_owned()
}

/// What one sweep came to before any test ran.
pub(super) enum SweepOutcome<'s> {
    /// Built, discovered and ready to run.
    Ready(Box<ReadySweep<'s>>),
    /// Nothing to run: skipped, or its build failed.
    Done(RunReport),
}

/// One sweep, built and discovered: everything its runs share, owned, so
/// every sweep can be prepared before the first one runs.
pub(super) struct ReadySweep<'s> {
    pub(super) sweep: &'s PlannedSweep,
    /// The sweep's position among the command's planned sweeps: its identity
    /// in the `-N` summary, which a label shared by two sweeps cannot be.
    pub(super) ordinal: usize,
    /// The sweep's attempt in the run's selection: its package selection.
    pub(super) attempt: check_cmd::Attempt,
    pub(super) profile: SweepProfile,
    pub(super) env: Vec<(String, String)>,
    pub(super) config_args: Vec<String>,
    /// The harnesses holding a match, run directly; `None` for a doc-only
    /// sweep's single `cargo test --doc`.
    pub(super) focused: Option<FocusedPlan>,
    pub(super) support_fingerprint: Vec<String>,
    pub(super) runtime_fingerprint: Vec<String>,
}

/// Build one attempted sweep's support binaries and test harnesses and
/// discover the harnesses holding a match. Only an attempt reaches here: a
/// sweep the selection excludes or dedupes builds nothing.
pub(super) fn prepare_sweep<'s>(
    console: &ConsoleSession,
    sweep: &'s PlannedSweep,
    ordinal: usize,
    attempt: &check_cmd::Attempt,
    cx: &SweepContext<'_>,
) -> Result<SweepOutcome<'s>, DevError> {
    let (project_root, name) = (cx.project_root, cx.name);
    let (profile_override, timeout) = (cx.profile_override, cx.timeout);
    // Open a fresh `test` phase window for this build and discovery.
    check_cmd::enter_phase(check_cmd::Phase::Test);

    // Only an attempt reaches here, so the selection has already ruled out
    // a flag contradicting a required profile: precedence alone decides.
    let profile = resolve_profile(profile_override, cx.test_cfg, sweep.profile());
    let profile_dir = profile.target_subdir();

    let (env_owned, config_args) = sweep_env(
        console,
        sweep,
        &cx.project,
        project_root,
        cx.target_dir,
        profile_dir,
        cx.allow_flags,
    )?;
    let env_refs: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    // Pre-build any binary packages declared by this sweep. Skipped
    // when build_packages is empty (fallback path). Failure here
    // short-circuits the sweep with a BuildFailed outcome so the
    // aggregator marks it as failed.
    let mut support: Vec<check_cmd::SupportArtifact> = Vec::new();
    for req in attempt.support() {
        match run_pre_build(cx, sweep, req, &env_refs, &config_args, profile)? {
            Some(artifacts) => support.extend(artifacts),
            None => return Ok(SweepOutcome::Done(RunReport::bare(Outcome::BuildFailed))),
        }
    }

    // A doc-only sweep is one rustdoc run, unchanged: ordinary discovery
    // cannot see doctests. Every other sweep prebuilds, has each harness
    // list itself, and runs only the harnesses holding a match - see
    // `plan_focused`.
    let shape = BuildShape {
        sweep,
        config_args: &config_args,
        run: single_run(sweep, attempt)?,
        jobs: cx.jobs,
        profile,
    };
    // Hash after the last build, which may have re-uplifted support binaries,
    // and before starting a harness's listing code.
    // `run_sweeps` refused `--timeout` for a doc-only sweep before any build.
    let (focused, runtime_fingerprint, support_fingerprint) = if sweep.lane_exec.is_doc_only() {
        (None, Vec::new(), check_cmd::support_fingerprint(&support)?)
    } else {
        // Lines that belong to one sweep say which, when several run.
        let label = cx.multi.then_some(sweep.label.as_str());
        let Some((binaries, index)) =
            prebuild_targets(console, &shape, &env_refs, project_root, false, label)?
        else {
            return Ok(SweepOutcome::Done(RunReport::bare(Outcome::BuildFailed)));
        };
        let fingerprint = index.fingerprint()?;
        let support_fingerprint = check_cmd::support_fingerprint(&support)?;
        let plan = plan_focused(
            console,
            &shape,
            name,
            timeout.is_some(),
            &binaries,
            index,
            &env_refs,
            project_root,
            label,
        )?;
        (Some(plan), fingerprint, support_fingerprint)
    };
    Ok(SweepOutcome::Ready(Box::new(ReadySweep {
        sweep,
        ordinal,
        attempt: attempt.clone(),
        profile,
        env: env_owned,
        config_args,
        focused,
        support_fingerprint,
        runtime_fingerprint,
    })))
}

/// The run-wide inputs a sweep is prepared and run from.
pub(super) struct SweepContext<'a> {
    pub(super) console: &'a ConsoleSession,
    pub(super) project: Project,
    pub(super) project_root: &'a Path,
    pub(super) state_root: &'a Path,
    pub(super) test_cfg: Option<&'a crate::config::TestConfig>,
    pub(super) target_dir: &'a Path,
    pub(super) allow_flags: &'a [String],
    pub(super) name: &'a str,
    pub(super) jobs: Option<u32>,
    pub(super) multi: bool,
    /// `--debug`/`--release`, which outranks a sweep's own profile pin
    /// unless the pin is required (that sweep is then not in the run).
    pub(super) profile_override: Option<bool>,
    /// `--timeout`, each matched test's raised cap.
    pub(super) timeout: Option<u64>,
    /// `--timings`: every test that ran, collected for the closing list.
    pub(super) timings: Option<&'a std::cell::RefCell<Vec<check_cmd::TestTiming>>>,
}

/// A sweep whose search found no match, held until it is known whether another
/// sweep did.
pub(super) struct NoMatchNote {
    pub(super) label: String,
    pub(super) detail: String,
}

impl NoMatchNote {
    pub(super) fn of(r: &ReadySweep<'_>) -> Self {
        let what = match &r.focused {
            Some(f) => format!(
                "no test matched in any of {}",
                output::count(f.searched, "searched harness")
            ),
            None => "no doctest matched".to_owned(),
        };
        Self {
            label: r.sweep.label.clone(),
            detail: format!("{what} (likely feature-gated out of this sweep)"),
        }
    }
}

/// What the run's sweeps searched, for the closing error when nothing matched.
#[derive(Default)]
pub(super) struct Searched {
    pub(super) harnesses: usize,
    /// Sweeps that ran only `cargo test --doc`: their search is not countable.
    pub(super) doc_only: usize,
    pub(super) labels: Vec<String>,
}

impl Searched {
    pub(super) fn record(&mut self, sweep: &ReadySweep<'_>) {
        self.labels.push(sweep.sweep.label.clone());
        match &sweep.focused {
            Some(plan) => self.harnesses += plan.searched,
            None => self.doc_only += 1,
        }
    }

    /// ` (44 harnesses searched in default and strategy-features)`, or nothing
    /// when no sweep searched at all (a lone sweep scoped out of the package,
    /// which printed its own reason).
    pub(super) fn describe(&self) -> String {
        if self.labels.is_empty() {
            return String::new();
        }
        let mut what = Vec::new();
        if self.harnesses > 0 || self.doc_only == 0 {
            what.push(output::count(self.harnesses, "harness"));
        }
        if self.doc_only > 0 {
            what.push("doctests".to_owned());
        }
        let mut s = format!(" ({} searched", what.join(" and "));
        if let [rest @ .., last] = self.labels.as_slice() {
            if rest.is_empty() {
                s.push_str(&format!(" in {last}"));
            } else {
                s.push_str(&format!(" in {} and {last}", rest.join(", ")));
            }
        }
        s.push(')');
        s
    }
}

/// One sweep's focused run: the harnesses holding a match, ready to execute.
///
/// Each harness is its own process, which is load-bearing, not incidental.
/// One `cargo test -p PKG NAME` stops at the first harness with a failing test,
/// so a mutation check reading "these tests went red" would read an incomplete
/// list; and `--no-fail-fast` keeps every harness in ONE libtest stream, where
/// a harness that dies mid-test (an abort, a stack overflow - what a mutation
/// produces) leaves its suite open, the next harness's `suite/started` looks
/// forged, and the per-test clock bills the dead test to the next, healthy
/// harness. One process per harness gives each a fresh tracker, and every
/// failure belongs to the harness that printed it - the same test name in two
/// harnesses is two failures, not one.
pub(super) struct FocusedPlan {
    pub(super) runs: Vec<HarnessRun>,
    /// How many harnesses were listed, for the no-match note and the closing
    /// error when none matched.
    pub(super) searched: usize,
    /// Every harness the prebuild produced - searched, matched or not, and
    /// the `harness = false` ones excluded from the search - by path and
    /// content: the artifact set a rebuild before the run is held to.
    pub(super) artifacts: Vec<check_cmd::PlannedArtifact>,
}

/// One harness to execute directly, with the launch envelope cargo would
/// have given it.
pub(super) struct HarnessRun {
    pub(super) label: String,
    pub(super) program: String,
    pub(super) cwd: PathBuf,
    pub(super) env: Vec<(String, std::ffi::OsString)>,
    /// The matched test names: the executions this harness is expected to
    /// report, which the run's inventory records.
    pub(super) names: Vec<String>,
    pub(super) unit: check_cmd::BinaryUnit,
    /// Under `--timeout`, the one full test name this process runs with
    /// `--exact`.
    pub(super) exact: Option<String>,
}

/// Discover every eligible harness of the sweep and keep the ones holding a
/// match.
///
/// Discovery runs one harness at a time, in cargo's run order, as the cargo
/// invocations it replaces did: concurrent listing would run every harness's
/// static constructors at once, which no earlier run did. Every listing must
/// prove itself complete (see `focused::discover`) - a failed one stops the
/// run rather than reading as a harness with no match.
///
/// Also where the breadth rule is judged, over what discovery listed
/// (benchmarks included, since `cargo test` runs them): a `<NAME>` matching
/// every test of the package is refused. Under `--timeout` each matched
/// (harness, test) becomes its own `--exact` run.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn plan_focused(
    console: &ConsoleSession,
    shape: &BuildShape<'_>,
    name: &str,
    timeout: bool,
    binaries: &[check_cmd::TestBinary],
    index: check_cmd::BuildRuntimeIndex,
    env: &[(&str, &str)],
    project_root: &Path,
    label: Option<&str>,
) -> Result<FocusedPlan, DevError> {
    // Direct execution would bypass a configured runner or misread a cross
    // build; refuse before running anything. Reuse that validated snapshot for
    // the launch envelope instead of reading config again.
    let runtime = focused_runtime(console, shape.sweep, project_root, env, index)?;
    let mut artifacts = Vec::with_capacity(binaries.len());
    for b in binaries {
        let hash = test_runner::hash_file(Path::new(&b.executable))
            .map_err(|e| DevError::Build(format!("could not hash {}: {e}", b.executable)))?;
        artifacts.push(check_cmd::PlannedArtifact::new(
            None,
            check_cmd::BinaryUnit::of(b),
            b.executable.clone(),
            hash,
        ));
    }
    // `exclude_tests` leaves its targets out of the search; the prebuild's
    // artifacts (and so the re-verification) still hold every harness built.
    let searched_binaries: Vec<check_cmd::TestBinary> =
        check_cmd::drop_excluded(binaries.iter().collect(), shape.sweep.lane_filters())
            .into_iter()
            .cloned()
            .collect();
    let split = check_cmd::harness::eligibility(&searched_binaries)?;
    if !split.excluded.is_empty() {
        let labels: Vec<String> = split.excluded.iter().map(|b| b.label()).collect();
        console.test_msg(&format!(
            "{}not searched: {} - `harness = false` targets are excluded from a focused \
             run, which selects libtest test names",
            sweep_prefix(label),
            labels.join(", ")
        ));
    }
    let mut listed = Vec::new();
    for b in &split.eligible {
        let discovery = focused::discover(console, b, &runtime, env)
            // The detailed error names the harness and command; prefix the
            // sweep so it is one line, not a second generic console line.
            .map_err(|error| match error {
                DevError::Build(msg) => {
                    DevError::Build(format!("test {}: {msg}", shape.sweep.label))
                }
                other => other,
            })?;
        listed.push((*b, discovery));
    }

    // A sweep that selects its targets was configured to be a subset, so a
    // name matching all of it is what that configuration permits - the
    // refusal guards the package-wide search only.
    let every: Vec<String> = listed
        .iter()
        .flat_map(|(_, discovery)| discovery.names.iter().cloned())
        .collect();
    if shape.sweep.lane_filters().targets.is_empty() && matches_whole_suite(&every, name) {
        return Err(DevError::Config(format!(
            "`{name}` matches all {} tests in package `{}` (sweep '{}'): brokkr test is for one \
             test or a few, and streams every match's output live. Run the whole suite with \
             `brokkr check -p {}`, or narrow the name.",
            every.len(),
            shape.pkg(),
            shape.sweep.label,
            shape.pkg()
        )));
    }

    let searched = listed.len();
    // Under `--timeout`, every matched (harness, test) is its own process,
    // run `--exact` on its full name: the raised cap is then always one
    // test's, and a blown one is charged to exactly that test.
    let mut runs = Vec::new();
    let mut labels = Vec::new();
    for (b, discovery) in listed {
        let focused::Discovery { names, cwd, env } = discovery;
        let matches: Vec<String> = names
            .into_iter()
            .filter(|t| focused::matches(t, name))
            .collect();
        if matches.is_empty() {
            continue;
        }
        labels.push(b.label());
        let run = |names: Vec<String>, exact: Option<String>| HarnessRun {
            label: b.label(),
            program: b.executable.clone(),
            cwd: cwd.clone(),
            env: env.clone(),
            names,
            unit: check_cmd::BinaryUnit::of(b),
            exact,
        };
        if timeout {
            runs.extend(matches.into_iter().map(|t| run(vec![t.clone()], Some(t))));
        } else {
            runs.push(run(matches, None));
        }
    }
    if !labels.is_empty() {
        let one_each = if timeout && runs.len() > 1 {
            format!(
                "; {} under --timeout, one process each",
                output::count(runs.len(), "test")
            )
        } else {
            String::new()
        };
        console.test_msg(&format!(
            "{}{} of {} {} a match: {}{one_each}",
            sweep_prefix(label),
            labels.len(),
            output::count(searched, "harness"),
            if labels.len() == 1 { "holds" } else { "hold" },
            labels.join(", ")
        ));
    }
    Ok(FocusedPlan {
        runs,
        searched,
        artifacts,
    })
}

/// `<label>: ` when several sweeps run (a line that belongs to one of them says
/// which), nothing when there is only one.
pub(super) fn sweep_prefix(label: Option<&str>) -> String {
    label.map_or_else(String::new, |l| format!("{l}: "))
}

/// The libtest argv one directly executed harness runs with.
///
/// `--include-ignored --nocapture --test-threads=1` is what a focused run has
/// always meant. The JSON event stream is what the per-test budget is charged
/// from (records libtest states, not a `test NAME ... ` marker reconstructed
/// out of whatever the test printed); the reconstructor renders it back to
/// human text, so streamed output looks as it always did. `--exact` turns the
/// filter into an identity, which is what makes the process one test - the
/// only shape in which a per-test ceiling is a guarantee rather than a guess.
/// The caller must have resolved `filter` to a full name first; `--exact` on a
/// user's substring would match nothing.
pub(super) fn direct_libtest_args(filter: &str, exact: bool) -> Vec<String> {
    let mut args = Vec::new();
    append_selection(&mut args, filter, exact, false);
    args
}

fn append_selection(args: &mut Vec<String>, filter: &str, exact: bool, cargo: bool) {
    let needs_separator = test_runner::LibtestArgs::needs_separator(filter);
    if !needs_separator {
        args.push(filter.into());
    }
    if cargo {
        args.push("--".into());
    }
    args.extend(["--include-ignored", "--nocapture", "--test-threads=1"].map(str::to_owned));
    if exact {
        args.push("--exact".into());
    }
    if needs_separator {
        // Keep options ahead of libtest's separator, even for a literal "--".
        args.extend(["--".into(), filter.into()]);
    }
}

/// `--timeout` within a doc-only sweep: refused, because the single-test
/// precondition needs doctest enumeration brokkr does not wire up.
///
/// The claim this refusal used to make - that doctests cannot be enumerated
/// because `--list` is a libtest flag and rustdoc has no listing contract - is
/// false on a current nightly: rustdoc forwards its test arguments into
/// libtest, which supports both `--list` and `--exact`, so a doc-only sweep can
/// be enumerated once merging is disabled (rustdoc's own
/// `--merge-doctests=no`, which reaches rustdoc through rustdocflags rather
/// than through cargo's `--` split). Brokkr places rustdocflags for a sweep's
/// cfg ([`sweep_env`]) but passes no such flag and lists no doctests, so until
/// that enumeration is wired, refuse - but say which it is, so the next reader
/// does not inherit a wrong reason for a right refusal.
pub(super) fn doc_only_timeout_refusal(sweep: &PlannedSweep) -> DevError {
    DevError::Config(format!(
        "--timeout cannot apply within doc-only sweep '{}': brokkr does not enumerate doctests \
         yet, so the single-test precondition cannot be checked. Drop --timeout, or use --sweep \
         to run a non-doc sweep.",
        sweep.label
    ))
}

/// Build one cargo package with the sweep's feature flags before
/// running tests. Returns the executables it produced (the support binaries a
/// run's inventory hashes) on build success, `Ok(None)` on build failure
/// (already reported), `Err` on spawn failure.
pub(super) fn run_pre_build(
    cx: &SweepContext<'_>,
    sweep: &PlannedSweep,
    req: &check_cmd::SupportRequest,
    env: &[(&str, &str)],
    config_args: &[String],
    profile: SweepProfile,
) -> Result<Option<Vec<check_cmd::SupportArtifact>>, DevError> {
    let console = cx.console;
    let project_root = cx.project_root;
    let package = req.package();
    let args = pre_build_argv(sweep, req, config_args, profile, cx.jobs);
    let line = CapturedBuild::Support.command_line(&args, &sweep.label);
    console.detail(&line);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    // The command goes to the run log on success; a build that fails or errors
    // out names what it ran on the console, beside its diagnostics.
    let captured = cargo_with_deadline(console, &arg_refs, project_root, env, "sweep pre-build")
        .inspect_err(|_| {
            console.run_msg(&line);
        })?;

    if captured.success() {
        return check_cmd::checked_support_artifacts(
            &String::from_utf8_lossy(&captured.stdout),
            package,
        )
        .and_then(|artifacts| check_cmd::verify_runtime_dir(sweep, artifacts, env))
        .map(Some)
        .inspect_err(|_| console.run_msg(&line));
    }
    build_failed_report(
        CapturedBuild::Support,
        &args,
        package,
        &sweep.label,
        &captured.stdout,
        &captured.stderr,
    )
    .print(console);
    Ok(None)
}

/// Which of `brokkr test`'s two captured builds failed. One value owns both
/// branch-specific choices - the console command line's suffix and the tool
/// label the stderr report carries - so a branch cannot pair one kind's line
/// with the other's label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapturedBuild {
    /// The sweep's support `cargo build` pre-build.
    Support,
    /// The harness `cargo test --no-run` prebuild.
    Harness,
}

impl CapturedBuild {
    /// The command line a failing or erroring build names on the console.
    fn command_line(self, args: &[String], sweep_label: &str) -> String {
        let what = match self {
            Self::Support => "sweep build",
            Self::Harness => "sweep",
        };
        format!("cargo {} ({what}: {sweep_label})", args.join(" "))
    }

    /// Stderr read as text into one-line diagnostics under the command's
    /// label. Never empty: an unparsed failure says so.
    fn stderr_report(self, stderr: &str) -> String {
        match self {
            Self::Support => cargo_filter::filter_cargo_build_failure(stderr),
            Self::Harness => cargo_filter::filter_test_build_failure(stderr),
        }
    }
}

/// What a captured `brokkr test` build that cargo exited nonzero on reports.
/// [`Self::print`] emits the fields in declaration order.
#[derive(Debug, PartialEq, Eq)]
struct BuildFailedReport {
    /// The command that ran, as a run message.
    command: String,
    /// The stderr diagnostics, one error message.
    stderr_report: String,
    /// Non-record stdout, after stderr: what a build tool printed there can be
    /// the only explanation of the failure. Only its end is trimmed.
    tool_stdout: Option<String>,
    /// The `BUILD FAILED` line, last.
    verdict: String,
}

fn build_failed_report(
    kind: CapturedBuild,
    args: &[String],
    package: &str,
    sweep_label: &str,
    stdout: &[u8],
    stderr: &[u8],
) -> BuildFailedReport {
    let tool_stdout = crate::cargo_json::non_record_lines(&String::from_utf8_lossy(stdout));
    BuildFailedReport {
        command: kind.command_line(args, sweep_label),
        stderr_report: kind.stderr_report(&String::from_utf8_lossy(stderr)),
        tool_stdout: (!tool_stdout.trim().is_empty()).then(|| tool_stdout.trim_end().to_owned()),
        verdict: format!("BUILD FAILED {package} (sweep: {sweep_label})"),
    }
}

impl BuildFailedReport {
    fn print(&self, console: &ConsoleSession) {
        console.run_msg(&self.command);
        console.error(&self.stderr_report);
        if let Some(text) = &self.tool_stdout {
            console.error(text);
        }
        console.test_msg(&self.verdict);
    }
}

/// Capture Cargo during sweep preparation under the output inactivity limit.
/// A read on either stream restarts [`CARGO_OUTPUT_IDLE_TIMEOUT`]. This gives
/// a cold build room to report progress and bounds a silent lock wait without
/// relying on Cargo's wording or message format. The `test` phase watchdog
/// bounds wall time. Cargo runs in its own process group so the deadline or
/// an interrupt can reach rustc too.
pub(super) fn cargo_with_deadline(
    console: &ConsoleSession,
    args: &[&str],
    project_root: &Path,
    env: &[(&str, &str)],
    what: &str,
) -> Result<output::CapturedOutput, DevError> {
    // Guards nest; this one is the borrow the process-group isolation needs.
    let signal_guard = crate::shutdown::SigtermGuard::install(console);
    let run = output::run_captured_with_idle_deadline(
        console,
        "cargo",
        args,
        project_root,
        env,
        CARGO_OUTPUT_IDLE_TIMEOUT,
        crate::shutdown::ChildIsolation::ProcessGroup(&signal_guard),
        output::SpawnProfile::Cargo {
            phase: crate::check_cmd::current_phase(),
        },
    )?;
    check_cargo_capture(run, args, what)
}

fn check_cargo_capture(
    run: output::child::DeadlineCapture,
    args: &[&str],
    what: &str,
) -> Result<output::CapturedOutput, DevError> {
    if run.killed_on_deadline() {
        let stderr = String::from_utf8_lossy(&run.captured.stderr);
        return Err(DevError::Build(format!(
            "{what} (`cargo {}`) printed nothing for {}s and was killed - cargo parked on \
             a build-directory lock held by another cargo looks exactly like this\n{}",
            args.join(" "),
            CARGO_OUTPUT_IDLE_TIMEOUT.as_secs(),
            stderr.trim_end()
        )));
    }
    // An incomplete capture can omit artifacts on stdout or build diagnostics
    // on stderr. Reject it before either stream is interpreted.
    let issues: Vec<_> = [
        ("stdout", run.stdout_drain_issue),
        ("stderr", run.stderr_drain_issue),
    ]
    .into_iter()
    .filter_map(|(stream, issue)| issue.map(|issue| format!("{stream}: {}", issue.description())))
    .collect();
    if !issues.is_empty() {
        let command = args.join(" ");
        return Err(DevError::Build(format!(
            "{what} (`cargo {command}`) captured incomplete output ({}). Discarding the capture",
            issues.join(", ")
        )));
    }
    Ok(run.captured)
}

/// The `cargo build` argv for one sweep pre-build.
///
/// It carries the same two things every other cargo command derived from the
/// sweep carries, for the same reasons: the pinned feature unification (a
/// package-mode sweep's pre-build otherwise resolves ambiently while its
/// `cargo test` resolves per package - two feature graphs for one lane), and
/// the `[lints] allow` `--config` share, since a pre-build compiling the crate
/// under an unsuppressed lint the project denies fails before the test run is
/// ever reached. `config_args` goes before the selection, as in [`test_argv`].
pub(super) fn pre_build_argv(
    sweep: &PlannedSweep,
    req: &check_cmd::SupportRequest,
    config_args: &[String],
    profile: SweepProfile,
    jobs: Option<u32>,
) -> Vec<String> {
    // `json-render-diagnostics`: the artifact stream on stdout names the
    // support executables the run's inventory hashes, while compiler
    // diagnostics are still rendered as text on stderr for the failure path.
    // The message format does not enter cargo's fingerprint.
    let mut args: Vec<String> = vec![
        "build".into(),
        "--message-format=json-render-diagnostics".into(),
    ];
    args.extend(config_args.iter().cloned());
    args.extend(check_cmd::support_selection_args(sweep, req, profile));
    append_jobs(&mut args, jobs);
    args
}

/// The one request a `brokkr test` sweep runs as. The resolved package always
/// overrides the sweep's selection, so there is exactly one resolution under
/// every unification mode (package mode over one package is one run).
pub(super) fn single_run<'a>(
    sweep: &PlannedSweep,
    attempt: &'a check_cmd::Attempt,
) -> Result<&'a check_cmd::ResolutionRun, DevError> {
    match attempt.runs() {
        [one] => Ok(one),
        runs => Err(DevError::Build(format!(
            "sweep '{}' planned {} cargo resolutions for one package - a brokkr bug, please report the \
             `[[check]]` entry",
            sweep.label,
            runs.len()
        ))),
    }
}

/// Everything that shapes a sweep's build, shared by its prebuild and every
/// run that follows it, so the two cannot name different graphs.
pub(super) struct BuildShape<'a> {
    pub(super) sweep: &'a PlannedSweep,
    pub(super) config_args: &'a [String],
    /// The sweep's request in this run: always the resolved package, as an
    /// override of the sweep's own selection, with the sweep's features
    /// projected onto it.
    pub(super) run: &'a check_cmd::ResolutionRun,
    pub(super) jobs: Option<u32>,
    pub(super) profile: SweepProfile,
}

impl BuildShape<'_> {
    /// The one package this run tests, for messages.
    pub(super) fn pkg(&self) -> &str {
        self.run
            .selection
            .packages()
            .and_then(<[String]>::first)
            .map_or("", String::as_str)
    }
}

/// The cargo half every invocation of a sweep shares: subcommand, resolution
/// pin, lint allows, profile, features, `-j`, and the one package.
///
/// `config_args` goes before the selection: `--config` is a cargo option, and
/// everything past the `--` split belongs to libtest.
pub(super) fn cargo_head(shape: &BuildShape<'_>, leading: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = leading.iter().map(|s| (*s).to_owned()).collect();
    args.extend(shape.config_args.iter().cloned());
    args.extend(check_cmd::cargo_selection_args(
        shape.sweep,
        shape.run,
        shape.profile,
        check_cmd::CargoSelectionPurpose::Shape,
    ));
    append_jobs(&mut args, shape.jobs);
    args
}

fn append_jobs(args: &mut Vec<String>, jobs: Option<u32>) {
    if let Some(j) = jobs {
        args.push("-j".into());
        args.push(j.to_string());
    }
}

/// The prebuild that compiles a split sweep's test harnesses and lists them.
///
/// A sweep that selects targets (`tests`, `lib_tests`, projected onto the
/// run's package) builds exactly those - a sweep that exists to run one
/// harness under a release profile does not compile every other one to look
/// for a name. Otherwise `--tests`, because that is the selection a named
/// `cargo test -p PKG NAME` resolves to (a positional test name with no target
/// flag selects all test targets, not cargo's default set): the default set
/// also builds every example merely to check it compiles, so an unrelated
/// broken example would newly fail the build. `json-render-diagnostics` keeps
/// the artifact records on stdout for the listing while compiler errors stay
/// readable on stderr.
pub(super) fn prebuild_argv(shape: &BuildShape<'_>) -> Vec<String> {
    let mut args = cargo_head(
        shape,
        &[
            "test",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
    );
    let selectors = shape.sweep.lane_filters().cargo_args();
    if selectors.is_empty() {
        args.push("--tests".into());
    } else {
        args.extend(selectors);
    }
    args
}

/// Option-shaped names cross both Cargo's and libtest's separators.
pub(super) fn test_argv(shape: &BuildShape<'_>, name: &str) -> Vec<String> {
    let mut args = cargo_head(shape, &["test"]);
    args.push("--doc".into());
    append_selection(&mut args, name, false, true);
    args
}

/// Build a sweep's test harnesses once and list them in cargo's run order,
/// with the runtime index direct execution reconstructs cargo's launch
/// environment from. `Ok(None)` is a build failure, already reported.
///
/// Bounded like the sweep pre-build, by the idle ceiling: a cold build of any
/// length that keeps printing runs to completion, a cargo parked on a lock
/// does not.
pub(super) fn prebuild_targets(
    console: &ConsoleSession,
    shape: &BuildShape<'_>,
    env: &[(&str, &str)],
    project_root: &Path,
    quiet: bool,
    label: Option<&str>,
) -> Result<Option<(Vec<check_cmd::TestBinary>, check_cmd::BuildRuntimeIndex)>, DevError> {
    let args = prebuild_argv(shape);
    let line = CapturedBuild::Harness.command_line(&args, &shape.sweep.label);
    console.detail(&line);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let started = std::time::Instant::now();
    // The command is routine on success and goes to the run log; a build that
    // fails or errors out names what it ran on the console, beside its
    // diagnostics - the rule `brokkr check` follows.
    let captured = cargo_with_deadline(console, &arg_refs, project_root, env, "test build")
        .inspect_err(|_| {
            console.run_msg(&line);
        })?;
    if !captured.success() {
        build_failed_report(
            CapturedBuild::Harness,
            &args,
            shape.pkg(),
            &shape.sweep.label,
            &captured.stdout,
            &captured.stderr,
        )
        .print(console);
        return Ok(None);
    }
    // An unrecognised stream is not an empty one: treating it as "no harnesses"
    // would SKIP every sweep and report a bad test name for what is really a
    // cargo whose output brokkr could not read.
    let Some(built) = check_cmd::prebuilt_harnesses(&String::from_utf8_lossy(&captured.stdout))
    else {
        return Err(DevError::Build(format!(
            "cargo exited successfully but produced no recognisable artifact stream for: cargo {} \
             - brokkr cannot tell which test harnesses exist",
            args.join(" ")
        )));
    };
    if !quiet {
        console.test_msg(&format!(
            "{}{} built in {}",
            sweep_prefix(label),
            output::count(built.0.len(), "harness"),
            output::format_duration(started.elapsed()),
        ));
    }
    Ok(Some(built))
}

brokkr_policy::declare! {
    pub(crate) TEST_SELECTION_POLICIES in "src/test_cmd/plan.rs" {
        /// The smallest package the whole-suite refusal applies to. Below it, a name
        /// matching every test is as likely a deliberate "run this small crate's
        /// tests" as a degenerate filter, and the flood it would cause is small.
        pub(super) const WHOLE_SUITE_FLOOR: Count(usize) = 5;
        "Whole-suite filter floor";
    }
}

/// Whether `name`, as libtest's substring filter, selects every listed test of
/// a package at or above [`WHOLE_SUITE_FLOOR`] - the test for refusing it.
///
/// `brokkr test` streams each test's output live under `--nocapture`; it is
/// the tool for one test or a few. A substring every test name contains -
/// `::`, `_`, a single letter - turns it into a whole-suite run that buries the
/// verdicts under every test's prints, which is `brokkr check -p`'s job. The
/// parse-time blank check catches `""`; this catches every other spelling of
/// it, judged by what the filter matches rather than how it looks. `listed` is
/// what discovery found across the package's eligible harnesses, benchmarks
/// included.
pub(super) fn matches_whole_suite(listed: &[String], name: &str) -> bool {
    listed.len() >= WHOLE_SUITE_FLOOR && listed.iter().all(|t| focused::matches(t, name))
}

pub(super) fn focused_runtime(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    project_root: &Path,
    env: &[(&str, &str)],
    index: check_cmd::BuildRuntimeIndex,
) -> Result<check_cmd::DirectRuntime, DevError> {
    // One read of the chain for the target, the launch config and the host
    // loader path. It is
    // taken here, after the sweep's builds, rather than reusing the plan's
    // read from before them: the launch envelope and the runner refusal must
    // see an edit made while the sweep built, which is what lets a recheck
    // catch a drifted `[env]` entry or a runner added mid-build. The chain is
    // found by the sweep's own env, as `check`'s lanes find theirs; the
    // runtime keys `env` adds never move the cwd or CARGO_HOME.
    let sweep_only = check_cmd::merged_env(&sweep.env, &[]);
    let sweep_refs: Vec<(&str, &str)> = sweep_only
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let chain =
        rustflags::ConfigChain::read(project_root, rustflags::EffectiveEnv::new(&sweep_refs));
    let target = check_cmd::resolve_sweep_target(console, project_root, sweep, &chain)?;
    let launch_config = crate::rustflags::CargoLaunchConfig::from_files(
        console,
        project_root,
        crate::rustflags::EffectiveEnv::new(env),
        target
            .as_ref()
            .map(crate::target_platform::SweepTarget::facts),
        chain.files()?,
    )?;
    check_cmd::refuse_configured_runner_with_config(&launch_config)?;
    check_cmd::refuse_target_runner(sweep, &launch_config)?;
    check_cmd::DirectRuntime::load_with_config(
        console,
        project_root,
        env,
        index,
        launch_config,
        target,
        chain.files()?,
    )
}

/// A sweep's environment pairs and the cargo args that ride with them.
pub(super) type SweepEnv = (Vec<(String, String)>, Vec<String>);

/// One sweep's cargo environment, plus the `--config` args that must ride its
/// argv.
///
/// The two are returned together because one decision produces both: the
/// `[lints] allow` flags reach the compiler through the environment or through
/// cargo's command line depending on which rustflags layer this build actually
/// reads (see [`crate::rustflags`]), never both - and the sweep's cfg
/// rustflags reach rustdoc the same way, by the rustdocflags layer.
///
/// A sweep carrying `rustflags` - or package-mode `feature_unification`, on the
/// same fingerprint-thrash grounds - gets its own isolated target dir + matching
/// BROKKR_TEST_BIN_DIR + composed RUSTFLAGS, so running a sim sweep through
/// `brokkr test` builds under its cfg without thrashing the plain sweeps. Both
/// come from `check_runtime_env`, so this command and `check` place a lane's
/// artifacts in the same directory rather than each deriving its own. The
/// profile-declared env is merged on top of the project's always-set vars, and
/// wins on collision so a profile can shadow defaults when it really needs to
/// (`brokkr test` once dropped this, so a `default_profile` env didn't apply).
pub(super) fn sweep_env(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    project: &Project,
    project_root: &Path,
    target_dir: &Path,
    profile_dir: &str,
    allow_flags: &[String],
) -> Result<SweepEnv, DevError> {
    let sweep_only = check_cmd::merged_env(&sweep.env, &[]);
    let sweep_refs: Vec<(&str, &str)> = sweep_only
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // One read of the chain for the target and both placements, as `check`'s
    // `lane_env` takes one. A failed read stays data: each consumer applies
    // its own policy, so a host sweep is not refused for a chain it never
    // consults. The launch config is read after the builds instead
    // (`focused_runtime`).
    let chain =
        rustflags::ConfigChain::read(project_root, rustflags::EffectiveEnv::new(&sweep_refs));
    let target = check_cmd::resolve_sweep_target(console, project_root, sweep, &chain)?;
    let facts = target
        .as_ref()
        .map(crate::target_platform::SweepTarget::facts);
    let (env_allows, mut config_args) = rustflags::plumbing(
        console,
        project_root,
        !sweep.rustflags.is_empty(),
        facts,
        rustflags::EffectiveEnv::new(&sweep_refs),
        allow_flags,
        Some(&chain),
    )?;
    let project_env = crate::build_purpose::environment::check_runtime_env(
        console,
        project_root,
        sweep,
        Some(project),
        target_dir,
        profile_dir,
        env_allows,
        None,
        &chain,
        rustflags::EffectiveEnv::new(&sweep_refs),
    )?;
    let mut env = check_cmd::merged_env(&sweep.env, project_env.as_slice());
    // The sweep's cfg rustflags reach rustdoc, so a doc-only sweep's doctests
    // are collected and compiled under the cfg, as `check`'s lanes do.
    crate::build_purpose::environment::place_sweep_rustdocflags(
        console,
        project_root,
        sweep,
        || Ok(facts.map(std::borrow::Cow::Borrowed)),
        &[],
        &mut env,
        &mut config_args,
        Some(&chain),
    )?;
    Ok((env, config_args))
}

/// The `[lints] allow` flags for this command's builds.
///
/// `brokkr test` reads the section for the same reason `check`'s test phase
/// does: a lint that the project's `-Dwarnings` turns into a compile error
/// stops this command too, and a suppression that worked in one and not the
/// other is the asymmetry the section exists to close.
pub(super) fn lint_allow_flags(dev_config: &DevConfig) -> Vec<String> {
    dev_config
        .lints
        .as_ref()
        .map_or_else(Vec::new, config::lints::test_phase_allow_flags)
}

/// Resolve one sweep's cargo profile for `brokkr test` as its typed profile,
/// in precedence order:
///   1. An explicit `--debug`/`--release` on the CLI - the per-invocation
///      answer wins over everything below. A sweep whose pin is required
///      (`profile_required`) is not overridden: [`resolve_eligible`] leaves
///      it out of a run asking for the other profile, so it never gets here.
///   2. The sweep's own `[[check]] profile`, when it names one. A sweep that
///      declares its profile has a reason (a wall-clock contract that only
///      holds optimized, a lane pinned to dev for speed), and a project-wide
///      default must not silently overrule it - that is the whole point of
///      the key: `brokkr test <that test>` runs it the way it is meant to run
///      without the caller having to remember a flag.
///   3. `[test] debug`, the project-wide default, release when
///      there is no `[test]` section at all.
pub(super) fn resolve_profile(
    profile_override: Option<bool>,
    test_cfg: Option<&crate::config::TestConfig>,
    sweep_profile: Option<crate::config::SweepProfile>,
) -> SweepProfile {
    crate::build_purpose::profile_for_sweep(
        crate::build_purpose::SweepPurpose::Test,
        profile_inputs(profile_override, test_cfg, sweep_profile),
    )
}

/// A sweep's profile for this run, or the conflict between the invocation's
/// flag and the sweep's required profile that leaves it out of the run - the
/// selection's per-sweep answer, decided before anything is built.
pub(super) fn resolve_eligible(
    profile_override: Option<bool>,
    test_cfg: Option<&crate::config::TestConfig>,
    sweep: &PlannedSweep,
) -> Result<SweepProfile, crate::build_purpose::ProfileConflict> {
    crate::build_purpose::eligible_sweep_profile(
        crate::build_purpose::SweepPurpose::Test,
        profile_inputs(profile_override, test_cfg, sweep.profile()),
        sweep.profile_pin.required(),
    )
}

fn profile_inputs(
    profile_override: Option<bool>,
    test_cfg: Option<&crate::config::TestConfig>,
    sweep_profile: Option<crate::config::SweepProfile>,
) -> crate::build_purpose::SweepProfiles {
    crate::build_purpose::SweepProfiles {
        invocation: profile_override,
        sweep: sweep_profile,
        configured: test_cfg.map(|t| t.debug),
    }
}

/// Resolve the cargo package name in precedence order:
///   1. Explicit `-p` on the CLI (most specific)
///   2. `[test] default_package` in brokkr.toml (explicit config wins
///      over implicit per-project heuristic)
///   3. `Project::cli_package()` (built-in knowledge for pbfhogg/nidhogg)
///   4. Error with a message pointing the user at options 1/2
///
/// Whatever the source, the spec must name ONE package: cargo accepts globs in
/// `-p`, and a glob selecting several packages would put several packages'
/// harnesses back into one invocation - the shape `run_split` exists to
/// dissolve - and change the feature graph between the prebuild and each run.
///
/// Returns the package and where it came from: the run's selection carries
/// the source as the override's provenance.
pub(super) fn resolve_package(
    cli_package: Option<&str>,
    dev_config: &DevConfig,
    project: &Project,
) -> Result<(String, check_cmd::TestPackageSource), DevError> {
    let (spec, source) = resolve_package_spec(cli_package, dev_config, project)?;
    Ok((single_package(spec)?, source))
}

/// Refuse a package operand cargo would treat as a glob.
pub(super) fn single_package(pkg: String) -> Result<String, DevError> {
    if is_glob(&pkg) {
        return Err(DevError::Config(format!(
            "'brokkr test' runs one package, and `{pkg}` is a glob that cargo may expand to \
             several. Name the package."
        )));
    }
    Ok(pkg)
}

pub(super) fn resolve_package_spec(
    cli_package: Option<&str>,
    dev_config: &DevConfig,
    project: &Project,
) -> Result<(String, check_cmd::TestPackageSource), DevError> {
    use check_cmd::TestPackageSource;
    if let Some(p) = cli_package {
        return Ok((p.to_owned(), TestPackageSource::Cli));
    }
    if let Some(cfg) = &dev_config.test
        && let Some(p) = &cfg.default_package
    {
        return Ok((p.clone(), TestPackageSource::DefaultPackage));
    }
    if let Some(p) = project.cli_package() {
        return Ok((p.to_owned(), TestPackageSource::ProjectDefault));
    }
    Err(DevError::Config(format!(
        "'brokkr test' needs a cargo package for '-p'. This project ({project}) has no built-in default. \
         Pass `-p <pkg>` on the command line, or set `[test] default_package = \"...\"` in brokkr.toml."
    )))
}

/// Resolve the profile's sweeps and apply a `--sweep` selection. Deduping lane
/// duplicates is deliberately *not* done here: the run's selection does it
/// (`PhaseSelection::for_brokkr_test`), after `--sweep` and with the package
/// known, so a lane-qualified label (`serial/all`) can still reach a sweep a
/// collapse would have discarded, and the dedupe compares what the sweeps
/// would actually execute for that package.
pub(super) fn resolve_sweeps(
    console: &ConsoleSession,
    test_cfg: Option<&crate::config::TestConfig>,
    check_entries: &[crate::config::CheckEntry],
    sweep_filter: Option<&str>,
    project_root: &Path,
) -> Result<Vec<PlannedSweep>, DevError> {
    let sweeps = decide_sweeps(console, test_cfg, check_entries, project_root)?;
    select_sweep(sweeps, sweep_filter)
}

/// Decide which sweeps `brokkr test` runs.
///
/// Reuses `check_cmd::decide_active_sweeps` (no CLI features, no
/// `--profile` override - resolution falls through to
/// `[test] default_profile` -> `[[check]]` entries -> legacy
/// `--all-features`), then drops the libtest name filters that would
/// fight with the user's `<name>` argument. `env` is preserved, so a
/// profile's env reaches `brokkr test` exactly as it reaches `check`.
pub(super) fn decide_sweeps(
    console: &ConsoleSession,
    test_cfg: Option<&crate::config::TestConfig>,
    check_entries: &[crate::config::CheckEntry],
    project_root: &Path,
) -> Result<Vec<PlannedSweep>, DevError> {
    let sweeps = check_cmd::decide_active_sweeps(check_entries, test_cfg, None, &[], false)?;
    sweeps
        .into_iter()
        .map(|mut s| {
            // The user's `<name>` is the libtest filter, so the declared
            // `only` / `skip` name filters go: they would narrow it further or
            // cause silent zero-match failures, and with them not applying,
            // nothing can be audited as dead here either. Target selection
            // stays: `tests`, `lib_tests` and `exclude_tests` say which
            // harnesses the sweep is, not which names match, and a sweep that
            // exists to run one harness (a release-profile stack check) must
            // not build every harness of the package to look for a name.
            // `run_sweeps` projects the selection onto the run's package.
            s.filters = crate::profile::LaneFilters {
                targets: std::mem::take(&mut s.filters.targets),
                exclude: std::mem::take(&mut s.filters.exclude),
                ..Default::default()
            };
            // `brokkr test` has no parallel fan-out to promote for, so the
            // only question is what the entry pinned. Planning the sweep here
            // is what stops the key being silently ignored by this command
            // while `check` honours it - the two must agree on what a lane
            // means, or a green `brokkr test` would be evidence about a build
            // `check` never runs. The same goes for a `{host_arch}` target.
            check_cmd::plan_sweep(console, s, project_root, false)
        })
        .collect()
}

/// Why a sweep has nothing to search in the run's package. The run's selection
/// excludes such a sweep and stays the authority on what is excluded and by
/// which rule; this only refines its [`check_cmd::AdmissionRule::NoSelectedTarget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unselected {
    /// The package has none of the targets the sweep's selectors name.
    TestTargets,
    /// The sweep is doc-only and the package has no library rustdoc can test.
    /// Cargo fails `--doc` over such a package instead of running nothing.
    DocLibrary,
}

/// Project each sweep's target selection onto the one package the run tests.
///
/// A selector is first held to the sweep's own configured domain - its
/// `packages`, the workspace less its `test_exclude_packages`, or cargo's
/// default members - and one that names no target there is a config error,
/// as cargo makes it under `check`. Only then is the selection narrowed to the
/// run's package: a selector naming another package's target drops out, since
/// cargo refuses `-p PKG --test NAME` for a target PKG lacks. The second value
/// says which sweeps are left with nothing to search in this package, and why:
/// those lanes are excluded, never widened to every harness.
///
/// A doc-only sweep selects the package's library, so it is left with nothing
/// in a package that has none ([`crate::cargo::metadata::CargoPackage::doctestable_library`]).
/// That is asked last, of a sweep the selector rules above kept: a profile's
/// selectors reach a doc-only sweep too. A package that is no workspace member
/// is left for cargo to judge.
pub(super) fn project_targets(
    console: &ConsoleSession,
    sweeps: Vec<PlannedSweep>,
    pkg: &str,
    project_root: &Path,
) -> Result<(Vec<PlannedSweep>, Vec<Option<Unselected>>), DevError> {
    if sweeps.iter().all(|s| {
        s.lane_filters().targets.is_empty()
            && s.lane_filters().exclude.is_empty()
            && !s.lane_exec().is_doc_only()
    }) {
        let n = sweeps.len();
        return Ok((sweeps, vec![None; n]));
    }
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        None,
    )?;
    project_targets_with(sweeps, pkg, &metadata)
}

/// [`project_targets`] against a given metadata snapshot.
pub(super) fn project_targets_with(
    sweeps: Vec<PlannedSweep>,
    pkg: &str,
    metadata: &crate::cargo::metadata::CargoMetadata,
) -> Result<(Vec<PlannedSweep>, Vec<Option<Unselected>>), DevError> {
    let members = WorkspaceMembers::of(metadata);
    let run = PackageSelection::Packages(vec![pkg.to_owned()]);
    let packages = members.selected(&run).packages(metadata);
    let libless =
        !packages.is_empty() && packages.iter().all(|p| p.doctestable_library().is_none());
    let mut out = Vec::with_capacity(sweeps.len());
    let mut unselected = Vec::with_capacity(sweeps.len());
    for sweep in sweeps {
        let no_library =
            (libless && sweep.lane_exec().is_doc_only()).then_some(Unselected::DocLibrary);
        let filters = sweep.lane_filters();
        if filters.targets.is_empty() && filters.exclude.is_empty() {
            out.push(sweep);
            unselected.push(no_library);
            continue;
        }
        let domain = check_cmd::configured_domain(&sweep, metadata);
        // An exclusion is held to the same domain, as `check` holds it to the
        // lane's built targets: a renamed target must not quietly start
        // running here while `check` refuses the config. It is not projected
        // - excluding another package's target is simply nothing to do here.
        for excluded in &filters.exclude {
            let covers = |target: &crate::cargo::metadata::CargoTarget| {
                target.kind.iter().any(|kind| kind == "test")
                    && crate::profile::target_glob_matches(excluded.as_str(), &target.name)
            };
            if !domain.iter().any(|p| p.targets.iter().any(covers)) {
                return Err(DevError::Config(format!(
                    "sweep '{}' has `exclude_tests` entry {}, which matches no integration-test \
                     target in its own selection. Fix the name, or drop the entry.",
                    sweep.label,
                    excluded.as_str()
                )));
            }
        }
        if filters.targets.is_empty() {
            out.push(sweep);
            unselected.push(no_library);
            continue;
        }
        check_cmd::require_targets(&sweep, filters.targets.iter().map(Into::into), &domain)?;
        let kept: Vec<_> = filters
            .targets
            .iter()
            .filter(|selector| packages.iter().any(|p| selector.selects_in(p)))
            .cloned()
            .collect();
        unselected.push(if kept.is_empty() {
            Some(Unselected::TestTargets)
        } else {
            no_library
        });
        out.push(sweep.with_targets(kept));
    }
    Ok((out, unselected))
}

/// Narrow the resolved sweep set to a single `--sweep <label>`. Passing
/// `None` keeps every sweep. An unknown label is a hard error that lists
/// the labels actually available, so a typo can't silently run nothing.
pub(super) fn select_sweep(
    mut sweeps: Vec<PlannedSweep>,
    filter: Option<&str>,
) -> Result<Vec<PlannedSweep>, DevError> {
    let Some(label) = filter else {
        return Ok(sweeps);
    };
    let available: Vec<&str> = sweeps.iter().map(|s| s.label.as_str()).collect();
    if let Some(pos) = sweeps.iter().position(|s| s.label == label) {
        // Preserve the matched sweep only; index is valid by construction.
        return Ok(vec![sweeps.swap_remove(pos)]);
    }
    Err(DevError::Config(format!(
        "--sweep {label} matches no sweep in this run; available: {}",
        available.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use output::child::{DeadlineCapture, DrainIssue};

    #[test]
    fn option_shaped_filters_survive_rendering_as_one_literal() {
        for name in ["--offline", "--exact-case", "--", "-Z"] {
            for launch in [
                test_runner::Launch::Cargo,
                test_runner::Launch::Direct { program: "harness" },
            ] {
                let cargo = launch == test_runner::Launch::Cargo;
                let mut args = Vec::new();
                if cargo {
                    args.extend(["test".into(), "--doc".into()]);
                }
                append_selection(&mut args, name, !cargo, cargo);
                let refs: Vec<_> = args.iter().map(String::as_str).collect();
                let rendered = test_runner::LibtestArgs::from_argv(launch, &refs)
                    .expect("literal filter")
                    .render(launch);
                let harness = if cargo {
                    assert_eq!(&rendered[..3], ["test", "--doc", "--"]);
                    &rendered[3..]
                } else {
                    &rendered[..]
                };
                assert_eq!(&harness[harness.len() - 2..], ["--", name]);
                assert_eq!(harness.iter().any(|arg| arg == "--exact"), !cargo);
            }
        }
    }

    #[test]
    fn prebuild_rejects_incomplete_capture_with_the_affected_streams_and_causes() {
        for (stdout_drain_issue, stderr_drain_issue, expected) in [
            (
                Some(DrainIssue::ReadFailed),
                None,
                Some("stdout: pipe read or poll failed"),
            ),
            (
                None,
                Some(DrainIssue::ReaderPanicked),
                Some("stderr: pipe reader panicked"),
            ),
            (
                Some(DrainIssue::GraceExpired),
                Some(DrainIssue::ReadFailed),
                Some(
                    "stdout: pipe stayed open past the drain grace, stderr: pipe read or poll failed",
                ),
            ),
            (None, None, None),
        ] {
            let run = DeadlineCapture {
                captured: output::CapturedOutput {
                    ending: output::Ending::Exited(0),
                    stdout: b"artifacts".to_vec(),
                    stderr: Vec::new(),
                    elapsed: std::time::Duration::ZERO,
                },
                output_cut: stdout_drain_issue.is_some() || stderr_drain_issue.is_some(),
                stdout_drain_issue,
                stderr_drain_issue,
            };
            let checked = check_cargo_capture(run, &["test", "--no-run"], "test build");
            if let Some(details) = expected {
                let Err(DevError::Build(message)) = checked else {
                    panic!("expected a build error for {details}");
                };
                assert_eq!(
                    message,
                    format!(
                        "test build (`cargo test --no-run`) captured incomplete output ({details}). \
                         Discarding the capture"
                    )
                );
            } else {
                assert_eq!(checked.unwrap().stdout, b"artifacts");
            }
        }
    }

    const MISMATCH: &str = "error[E0308]: mismatched types\n --> src/foo.rs:20:5\n  |\n20|     \"hello\"\n  |     ^^^^^^^ expected `i32`, found `&str`\n  |\nerror: aborting due to 1 previous error\n";

    /// A record, a cut record (exact prefix, so malformed and left out), a
    /// broken lookalike without the exact prefix (tool output, kept) and two
    /// indented tool lines with trailing spaces.
    const MIXED_STDOUT: &str = concat!(
        "{\"reason\":\"compiler-artifact\",\"executable\":null}\n",
        "  wrapper: linking failed   \n",
        "{\"reason\":\"build-finished\n",
        "{\"reason\" : \"lookalike\n",
        "    see the log   \n",
        "\n",
    );

    fn args() -> Vec<String> {
        vec!["build".into(), "-p".into(), "app".into()]
    }

    #[test]
    fn a_failed_captured_build_reports_command_stderr_tool_stdout_then_verdict() {
        for (kind, command, label) in [
            (
                CapturedBuild::Support,
                "cargo build -p app (sweep build: unit)",
                "cargo build: 1 error, 0 warnings",
            ),
            (
                CapturedBuild::Harness,
                "cargo build -p app (sweep: unit)",
                "cargo test: 1 error, 0 warnings",
            ),
        ] {
            let report = build_failed_report(
                kind,
                &args(),
                "app",
                "unit",
                MIXED_STDOUT.as_bytes(),
                MISMATCH.as_bytes(),
            );
            assert_eq!(report.command, command);
            assert!(
                report.stderr_report.starts_with(label),
                "{kind:?}: {}",
                report.stderr_report
            );
            assert!(report.stderr_report.contains("src/foo.rs:20"));
            assert_eq!(
                report.tool_stdout.as_deref(),
                Some("  wrapper: linking failed   \n{\"reason\" : \"lookalike\n    see the log")
            );
            assert_eq!(report.verdict, "BUILD FAILED app (sweep: unit)");
        }
    }

    #[test]
    fn a_failed_build_with_blank_streams_still_reports_a_failure() {
        for (kind, literal) in [
            (
                CapturedBuild::Support,
                "cargo build: build failed without a parsed diagnostic",
            ),
            (
                CapturedBuild::Harness,
                "cargo test: build failed without a parsed diagnostic",
            ),
        ] {
            let report = build_failed_report(kind, &args(), "app", "unit", b"\n", b"");
            assert_eq!(report.stderr_report, literal);
            assert_eq!(report.tool_stdout, None);
            assert_eq!(report.verdict, "BUILD FAILED app (sweep: unit)");
        }
    }

    #[test]
    fn records_alone_replay_no_tool_stdout() {
        let report = build_failed_report(
            CapturedBuild::Harness,
            &args(),
            "app",
            "unit",
            b"{\"reason\":\"build-finished\",\"success\":false}\n",
            MISMATCH.as_bytes(),
        );
        assert_eq!(report.tool_stdout, None);
    }
}
