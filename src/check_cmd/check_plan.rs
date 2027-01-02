//! The planning prefix of `brokkr check`, shared by the run and `check --audit`.
//!
//! One planner decides everything a check run settles before its first phase:
//! the profile and its claim, the tested sweeps and lint lanes, the doctest
//! carriers a complete claim derives, the skipped phases, the serial-build
//! answers and every phase's lane selection. `cmd_check` executes the plan;
//! `cmd_check_audit` renders it, including the doctest rules it can judge
//! against the planning snapshot.
//!
//! The plan has three parts with three lifetimes. The [`Invocation`] and the
//! phase schedule come from the config and the command line and stand for the
//! run. The lanes come from the workspace too, which the project's own scripts
//! may edit, so they bind when the phases that run them start: a run plans
//! everything again after the pre-clippy scripts ([`CheckPlan::replan`]), and
//! the [`TestPlan`] alone after the pre-test ones
//! ([`CheckPlan::replan_tests`]), when the diagnostics are history. A complete
//! claim then holds the test plan to the tree once more before anything is
//! listed ([`CheckPlan::hold`]).
//!
//! Planning builds nothing, but it is not pure: it may read `cargo metadata`
//! (parallel promotion, feature projection, a complete claim's doc facts), git
//! (the markdown-only shortcut) and the cargo config chain (serial builds). Its
//! announcements go through a [`Narrator`] in the order they are decided, so a
//! run that refuses mid-plan has said what was settled before the refusal, and
//! the audit collects the same lines instead.
//!
//! The audit's own findings live here too: `[[check]]` entries no lane
//! references, gate-only entries no complete profile admits, package
//! selectors naming no workspace package, and absent `[lints] allow_exact`
//! paths.
//!
//! The planner's narration helpers live here with it: the profile header,
//! invocation shaping, package rules, derived and quarantined carriers, lint
//! lanes, skipped phases and feature drops, all said through the
//! [`Narrator`]. So do the claim's refusals (`reject_*_complete`) and the
//! doc-only rule checks, whose verdict `cmd_check` raises after the
//! convention phases ([`TestPlan::doc_refusal`]).

brokkr_policy::declare! {
    pub(crate) CHECK_PLAN_POLICIES in "src/check_cmd/check_plan.rs" {
        const MAX_ARGS: Count(usize) = 8;
        "Diagnostic argument preview count";
        const MAX_ARG_CHARS: Chars(usize) = 80;
        "Diagnostic argument preview width";
    }
}

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::concurrency::{SerialBuilds, resolve_serial_builds};
use super::conventions;
use super::conventions::LazyTree;
use super::phase_type::Phase;
use super::selection::{
    AdmissionNote, CheckSelections, ExclusionCause, ForwardedArgs, GatedPhases, LaneEntry,
    LintedLanes, MemberSelection, PHASE_SKIPPED, PhaseSelection, SelectionPhase, TestedLane,
    derive_doctest_carriers, feature_drop_lines, join_notes, resolve_invocation_sweeps,
    tested_lanes,
};
use super::{
    Benches, DocFacts, FeatureOracle, LaneIdx, announce_target_hosts, decide_active_sweeps,
    effective_profile_name, lane_runs_doctests, sweep_doc_facts, sweep_of_packages,
    workspace_doc_metadata,
};
use crate::cargo::metadata::CargoMetadata;
use crate::config::{
    Cadence, Certifies, CheckEntry, Claim, DependencyRule, GremlinsConfig, HeaderConfig, LintSweep,
    LintsConfig, ManifestConfig, QuarantineEntry, ScriptCheck, Stage, TestConfig, TextlintRule,
};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::{self, LaneExec, PlannedSweep, Threads};
use crate::{rustflags, scope};

/// One line planning says, and the channel a run says it on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Announcement {
    /// A console line (`output::run_msg`).
    Console(String),
    /// A run-log line (`output::detail`).
    Log(String),
}

impl Announcement {
    fn print(&self, console: &ConsoleSession) {
        match self {
            Self::Console(line) => console.run_msg(line),
            Self::Log(line) => console.detail(line),
        }
    }

    /// The line without its channel: the audit shows run-log-only lines on
    /// the console too, since explaining the run is its whole job.
    fn text(&self) -> &str {
        match self {
            Self::Console(line) | Self::Log(line) => line,
        }
    }
}

/// Where planning's announcements go: straight to the console and run log
/// (a check run's first plan), or nowhere yet (the audit, and a plan made
/// again). Either way each line is kept, so two plans can be compared by what
/// they say.
pub(crate) struct Narrator {
    live: bool,
    said: std::cell::RefCell<Vec<Announcement>>,
}

impl Narrator {
    /// Print each line as it is decided, on its own channel.
    pub(crate) fn live() -> Self {
        Self {
            live: true,
            said: std::cell::RefCell::default(),
        }
    }

    /// Print nothing.
    pub(super) fn collecting() -> Self {
        Self {
            live: false,
            said: std::cell::RefCell::default(),
        }
    }

    fn say(&self, console: &ConsoleSession, line: Announcement) {
        if self.live {
            line.print(console);
        }
        self.said.borrow_mut().push(line);
    }

    /// A console line.
    fn run_msg(&self, console: &ConsoleSession, line: &str) {
        self.say(console, Announcement::Console(line.to_owned()));
    }

    /// A run-log line.
    fn detail(&self, console: &ConsoleSession, line: &str) {
        self.say(console, Announcement::Log(line.to_owned()));
    }

    fn said(&self) -> Vec<Announcement> {
        self.said.borrow().clone()
    }
}

/// Everything planning reads: the config sections that decide a run, and the
/// invocation's own shaping flags.
pub(crate) struct PlanInputs<'a> {
    pub(crate) project_root: &'a Path,
    pub(crate) check_entries: &'a [CheckEntry],
    pub(crate) lint_sweeps: &'a [LintSweep],
    pub(crate) quarantine: &'a [QuarantineEntry],
    pub(crate) test_cfg: Option<&'a TestConfig>,
    pub(crate) gated: GatedPhases<'a>,
    pub(crate) script_checks: &'a [ScriptCheck],
    pub(crate) rustdoc_configured: bool,
    pub(crate) features: &'a [String],
    pub(crate) no_default_features: bool,
    pub(crate) packages: &'a [String],
    /// `--group` or `--alone`: check `packages` as one sweep that resolves so,
    /// in place of the configured ones.
    pub(crate) resolve: Option<crate::config::Resolve>,
    pub(crate) profile_name: Option<&'a str>,
    pub(crate) gate: bool,
    pub(crate) force_rust: bool,
    pub(crate) extra_args: &'a [String],
    /// `brokkr test -p PKG` without a name: the test phase and what it needs,
    /// over the lanes a check would run, and no claim.
    pub(crate) tests_only: bool,
}

/// What the command line and the config settle about one run: read once, and
/// the same however often the lanes are planned.
pub(super) struct Invocation<'a> {
    /// The profile the run names, by `--gate` or `--profile`.
    profile_name: Option<String>,
    /// Ad-hoc CLI features or a CLI group, which replace sweep selection.
    adhoc: bool,
    /// The profile that drove sweep selection; `None` for an ad-hoc,
    /// profile-less or legacy run.
    pub(super) profile_label: Option<String>,
    pub(super) certifies: Option<Certifies>,
    pub(super) claim: Claim,
    /// The profile's `skip_phases`.
    pub(super) skip_phases: &'a [String],
    tests_only: bool,
}

/// The phases of a tests-only run. A claim's coverage audit is not one, since
/// the run makes no claim.
const TEST_PHASES: [Phase; 2] = [Phase::Prepare, Phase::Test];

impl<'a> Invocation<'a> {
    /// Resolve the profile and its claim, and refuse what a complete claim
    /// does not allow on the command line. Reads nothing but the config and
    /// the command line, so a run asks this before it rewrites any file.
    pub(super) fn resolve(i: &PlanInputs<'a>) -> Result<Self, DevError> {
        let profile_name =
            resolve_gate_profile(i.gate, i.test_cfg)?.or_else(|| i.profile_name.map(str::to_owned));
        // Ad-hoc CLI features bypass profiles entirely (priority 1 in
        // decide_active_sweeps), so an ad-hoc run reports no profile even
        // when [test].default_profile is set.
        let adhoc = !i.features.is_empty() || i.no_default_features || i.resolve.is_some();
        let profile_label = if adhoc {
            None
        } else {
            effective_profile_name(i.test_cfg, profile_name.as_deref())?
        };
        // The tests alone certify nothing, so a complete profile lends them its
        // lanes without its claim, and a phase it skips is not theirs.
        let (certifies, skip_phases) = if i.tests_only {
            (None, &[][..])
        } else {
            profile_claim(&profile_label, i.test_cfg)
        };
        let claim = Claim::new(certifies);
        reject_scoped_complete(claim, i.packages)?;
        reject_extra_args_complete(claim, i.extra_args)?;
        Ok(Self {
            profile_name,
            adhoc,
            profile_label,
            certifies,
            claim,
            skip_phases,
            tests_only: i.tests_only,
        })
    }

    pub(super) fn partial(&self) -> bool {
        self.certifies == Some(Certifies::Partial) || !self.skip_phases.is_empty()
    }

    /// Whether the command or the profile skips `phase`. The whole schedule
    /// also depends on the tree and comes with the plan.
    pub(super) fn skips(&self, phase: Phase) -> bool {
        (self.tests_only && !TEST_PHASES.contains(&phase))
            || self.skip_phases.iter().any(|name| name == phase.as_str())
    }
}

/// The lanes the test machinery runs and what they owe. Planned with the rest,
/// and again on its own once the diagnostics are done: what they checked is
/// settled by then, so nothing here plans or reports a lint lane.
pub(super) struct TestPlan {
    /// The tested sweeps: configured, then derived doctest carriers.
    pub(super) sweeps: Vec<PlannedSweep>,
    /// The test phase's selection, aligned with `sweeps`.
    pub(super) selection: PhaseSelection,
    /// Serial lanes run doctests inline.
    pub(super) doctests: bool,
    pub(super) serial_builds: SerialBuilds,
    /// The doc-only lane rules' refusal, raised by [`TestPlan::doc_refusal`].
    doc_only_refusal: Option<String>,
    /// The ambient workspace snapshot this was planned from, present exactly
    /// when workspace doctests are owed.
    workspace_doctests: Option<Arc<CargoMetadata>>,
    /// The line naming the derived carriers, or the ones a quarantine
    /// suppresses.
    carriers: Option<String>,
}

impl TestPlan {
    /// The doc refusals, raised after the convention phases and again for each
    /// later plan: a doc-only lane rule first, then, when workspace doctests
    /// are owed, the workspace-shaped carrier rule. Judged against the
    /// snapshot the lanes were planned from, so a plan never mixes its own
    /// lanes with another observation of the workspace defaults.
    pub(super) fn doc_refusal(&self) -> Result<(), DevError> {
        if let Some(message) = &self.doc_only_refusal {
            return Err(DevError::Config(message.clone()));
        }
        let Some(snapshot) = &self.workspace_doctests else {
            return Ok(());
        };
        verify_workspace_doc_carrier(
            &self.sweeps,
            self.doctests,
            snapshot.members_are_all_default(),
        )
    }

    fn lanes(&self) -> Vec<TestedLane> {
        tested_lanes(&self.sweeps, &self.selection)
    }

    /// What this plan says that the workspace, not the config, decides.
    fn disclosures(&self) -> Vec<Announcement> {
        let mut out: Vec<_> = self
            .carriers
            .iter()
            .cloned()
            .map(Announcement::Console)
            .collect();
        out.extend(serial_reason("prepare", self.serial_builds).map(Announcement::Log));
        out.extend(
            feature_drop_lines(&[(&self.sweeps, &self.selection)])
                .into_iter()
                .map(Announcement::Log),
        );
        out
    }

    /// Say this plan where it differs from `planned`, which the run announced.
    fn announce_over(&self, console: &ConsoleSession, planned: &Self) {
        let disclosures = self.disclosures();
        if disclosures == planned.disclosures() && self.lanes() == planned.lanes() {
            return;
        }
        console.run_msg(&format!(
            "the workspace changed since the test lanes were planned; planned again: {}",
            output::count(self.sweeps.len(), "sweep")
        ));
        for line in &disclosures {
            line.print(console);
        }
    }
}

/// What one check run will do. The fields `phase` runs from are `pub(super)`:
/// `plan_check` is the one constructor, `cmd_check` reads the plan whole, and
/// accessors would add a hop with no rule behind it.
pub(crate) struct CheckPlan<'a> {
    pub(super) run: Invocation<'a>,
    pub(super) schedule: PhaseSchedule,
    /// The `[[script_check]]` entries the claim owes.
    pub(super) owed_scripts: Vec<ScriptCheck>,
    /// The lanes clippy and rustdoc cover.
    pub(super) linted: LintedLanes,
    pub(super) diagnostic_serial_builds: bool,
    pub(super) selections: CheckSelections,
    pub(super) tests: TestPlan,
    /// Everything planning said, to tell whether a later plan says otherwise.
    narration: Vec<Announcement>,
}

impl<'a> CheckPlan<'a> {
    /// A change to the debug form can retire samples. Only the digest
    /// reaches disk, since commands and sweep environments can be private.
    pub(super) fn work_id(&self) -> String {
        let tests = &self.tests;
        let work = (
            self.run.certifies,
            &tests.sweeps,
            &tests.selection,
            tests.doctests,
            tests.serial_builds.serial(),
            self.linted.lint(),
            &self.selections,
            self.diagnostic_serial_builds,
            &self.owed_scripts,
        );
        crate::recording::identity(&format!("{work:?}"))
    }

    /// Plan the run again after something that may have edited the workspace,
    /// before any build phase, and run the new plan. It is always the new one,
    /// also when its lanes are the same: the doc refusal judges the snapshot a
    /// plan was made from. The markdown-only answer stands, since `tree` holds
    /// the inventory the run started with.
    pub(super) fn replan(
        &mut self,
        console: &ConsoleSession,
        i: &PlanInputs<'a>,
        tree: &LazyTree<'_>,
    ) -> Result<(), DevError> {
        let fresh = plan_check(console, i, tree, &Narrator::collecting())?;
        if fresh.narration != self.narration || fresh.tests.lanes() != self.tests.lanes() {
            console.run_msg("the workspace changed since this run was planned; planned again:");
            for line in &fresh.narration {
                line.print(console);
            }
        }
        *self = fresh;
        Ok(())
    }

    /// Plan the test lanes again once the diagnostics are done, and run those.
    /// No refusal for a difference: nothing has been built for the tests or
    /// listed yet, so a carrier the workspace has come to owe simply runs.
    pub(super) fn replan_tests(
        &mut self,
        console: &ConsoleSession,
        i: &PlanInputs<'a>,
    ) -> Result<(), DevError> {
        let fresh = self.current_tests(console, i)?;
        fresh.announce_over(console, &self.tests);
        self.tests = fresh;
        Ok(())
    }

    /// Hold a complete claim's test lanes to the workspace as it is when the
    /// warm-up builds are done and no script is running, read past the cache.
    /// This covers every writer no stage stands for: a background script, a
    /// build script, another process. The warm-up built the planned lanes, so
    /// a workspace that asks for others refuses. A fact that leaves the lanes
    /// alone, such as which of a carrier's packages owe doctests, is
    /// preparation's to read and refuses nothing.
    ///
    /// It observes the workspace once more at a point where that can still
    /// stop the run. It is no snapshot: the builds and listings after it, and
    /// the tests, can write the tree again.
    pub(super) fn hold(
        &self,
        console: &ConsoleSession,
        i: &PlanInputs<'a>,
    ) -> Result<(), DevError> {
        crate::cargo::metadata::forget();
        let now = self.current_tests(console, i)?;
        let refusal = now.doc_refusal();
        let Some(drift) = lane_drift(&self.tests.lanes(), &now.lanes()) else {
            refusal?;
            now.announce_over(console, &self.tests);
            return Ok(());
        };
        let also = refusal
            .err()
            .map_or_else(String::new, |error| format!("\n{error}"));
        Err(DevError::Refused(format!(
            "the workspace changed during this run, and the test lanes it now asks for are not \
             the ones this run built: {drift}. Rerun `brokkr check` on the current tree. A \
             [[script_check]] that edits manifests belongs at stage `pre-clippy` or `pre-test`, \
             which plan the lanes again.{also}"
        )))
    }

    fn current_tests(
        &self,
        console: &ConsoleSession,
        i: &PlanInputs<'a>,
    ) -> Result<TestPlan, DevError> {
        plan_tests(
            console,
            i,
            &self.run,
            &labels(self.linted.lint()),
            self.schedule.skips(Phase::Test),
            &FeatureOracle::at(i.project_root),
        )
    }
}

/// How the lanes of two test plans differ, or `None` when they are the same
/// lanes in the same order.
fn lane_drift(planned: &[TestedLane], now: &[TestedLane]) -> Option<String> {
    if planned == now {
        return None;
    }
    let named = |lanes: &[TestedLane], label: &str| lanes.iter().any(|l| l.label() == label);
    let list = |what: &str, labels: Vec<&str>| {
        (!labels.is_empty()).then(|| format!("{what} {}", labels.join(", ")))
    };
    let parts: Vec<String> = [
        list(
            "added",
            now.iter()
                .map(TestedLane::label)
                .filter(|label| !named(planned, label))
                .collect(),
        ),
        list(
            "gone",
            planned
                .iter()
                .map(TestedLane::label)
                .filter(|label| !named(now, label))
                .collect(),
        ),
        list(
            "changed",
            now.iter()
                .filter(|lane| named(planned, lane.label()) && !planned.contains(lane))
                .map(TestedLane::label)
                .collect(),
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    Some(if parts.is_empty() {
        "their order".to_owned()
    } else {
        parts.join("; ")
    })
}

fn labels(sweeps: &[PlannedSweep]) -> Vec<&str> {
    sweeps.iter().map(|sweep| sweep.label.as_str()).collect()
}

/// Why `phases` build in one cargo chain, when nobody asked for that.
fn serial_reason(phases: &str, builds: SerialBuilds) -> Option<String> {
    builds
        .reason()
        .map(|reason| format!("{phases}: one cargo chain ({reason})"))
}

#[derive(Clone, Copy)]
pub(super) enum PhaseSkip {
    TestsOnly,
    Profile,
    ProseOnly,
    TestSkipped,
    TestRefused,
    NoCompleteClaim,
}

impl PhaseSkip {
    fn description(self) -> &'static str {
        match self {
            Self::TestsOnly => "skipped (tests only)",
            Self::Profile => "skipped (profile skip_phases)",
            Self::ProseOnly => "skipped (markdown-only tree)",
            Self::TestSkipped => "not run (test skipped)",
            Self::TestRefused => "not run (test selection refuses)",
            Self::NoCompleteClaim => "not run (no complete claim)",
        }
    }
}

/// The phase skips and their causes, indexed by the existing phase identity.
/// Lane dispositions and refusals live on their selections. An inert phase
/// can still run its reporting hook (for example, unconfigured rustdoc).
pub(super) struct PhaseSchedule {
    skips: [Option<PhaseSkip>; Phase::ALL.len()],
    pub(super) prose_only: bool,
}

impl PhaseSchedule {
    fn new(profile: &[String], prose: &[Phase], claim: Claim) -> Self {
        let mut skips = [None; Phase::ALL.len()];
        for phase in Phase::ALL {
            skips[phase as usize] = if profile.iter().any(|name| name == phase.as_str()) {
                Some(PhaseSkip::Profile)
            } else if prose.contains(&phase) {
                Some(PhaseSkip::ProseOnly)
            } else {
                None
            };
        }
        let test_skipped = skips[Phase::Test as usize]
            .is_some()
            .then_some(PhaseSkip::TestSkipped);
        skips[Phase::Prepare as usize] = test_skipped;
        skips[Phase::Coverage as usize] = if claim.enumerates_universe() {
            test_skipped
        } else {
            Some(PhaseSkip::NoCompleteClaim)
        };
        Self {
            skips,
            prose_only: !prose.is_empty(),
        }
    }

    pub(super) fn skips(&self, phase: Phase) -> bool {
        self.skip_reason(phase).is_some()
    }

    pub(super) fn skip_reason(&self, phase: Phase) -> Option<PhaseSkip> {
        self.skips[phase as usize]
    }
}

/// The phases one run skips. The early pass asks this too, so the two can't
/// disagree about a phase.
pub(super) fn plan_schedule(
    console: &ConsoleSession,
    i: &PlanInputs<'_>,
    run: &Invocation<'_>,
    tree: &LazyTree<'_>,
    narrate: &Narrator,
) -> Result<PhaseSchedule, DevError> {
    // The prose-only shortcut keeps conventions in the markdown edit loop.
    // Anything that shapes or demands the build waives the shortcut. A profile
    // covers `--gate` and `certifies` too: both imply one is in effect.
    let shaped = run.adhoc || !i.packages.is_empty() || !i.extra_args.is_empty();
    let waived = i.force_rust || shaped || run.profile_label.is_some();
    let prose_skips = prose_only_skips(console, i.project_root, tree, waived, narrate)?;
    let mut schedule = PhaseSchedule::new(run.skip_phases, &prose_skips, run.claim);
    if run.tests_only {
        for phase in Phase::ALL {
            if !TEST_PHASES.contains(&phase) {
                schedule.skips[phase as usize] = Some(PhaseSkip::TestsOnly);
            }
        }
    }
    Ok(schedule)
}

/// Plan one check run. Announcements are made through `narrate` in the order
/// they are decided; an error returns after whatever was already said.
pub(super) fn plan_check<'a>(
    console: &ConsoleSession,
    i: &PlanInputs<'a>,
    tree: &LazyTree<'_>,
    narrate: &Narrator,
) -> Result<CheckPlan<'a>, DevError> {
    let _planning = crate::recording::span("check_plan");
    let run = Invocation::resolve(i)?;
    // Each script check's `when` against the claim, decided once: the
    // background start, every stage and the post-test skipped count see only
    // the entries this run owes.
    let owed_scripts = scripts_for_claim(console, i.script_checks, run.claim, narrate);
    // The `[[lint_sweep]]` lanes this run owes, planned like the tested ones
    // but never handed to the test machinery. An ad-hoc features run replaces
    // sweep selection wholesale, so it takes none.
    let lint_lanes = if run.adhoc || run.tests_only {
        Vec::new()
    } else {
        let invocation = (i.project_root, i.packages, i.extra_args);
        lint_lanes_for_claim(console, i.lint_sweeps, run.claim, invocation, narrate)?
    };

    let mut schedule = plan_schedule(console, i, &run, tree, narrate)?;

    // Which lanes each phase is eligible to attempt, with which packages:
    // decided here and read by every phase. A structural error (package mode
    // over a selection naming no packages) fails before anything runs, with no
    // trailer; a "nothing reached" refusal is stored and reported at its
    // phase's boundary. Each planned cargo request carries the sweep's
    // features projected onto its packages; the metadata snapshot that takes
    // is read at most once, and only when some projection could drop a token.
    let oracle = FeatureOracle::at(i.project_root);
    let skipped = schedule.skips(Phase::Test);
    let tests = plan_tests(console, i, &run, &labels(&lint_lanes), skipped, &oracle)?;
    if tests.selection.refusal().is_some() {
        schedule.skips[Phase::Prepare as usize] = Some(PhaseSkip::TestRefused);
    }
    if let Some(line) = &tests.carriers {
        narrate.run_msg(console, line);
    }
    let linted = LintedLanes::new(tests.sweeps.clone(), lint_lanes)?;
    let selections = CheckSelections::build(
        console,
        linted.all(),
        i.packages,
        &|phase| schedule.skips(phase),
        i.rustdoc_configured,
        i.gated,
        run.certifies,
        &oracle,
    )?;
    // Two answers: a lint lane's env can configure a build dir for the
    // diagnostic phases that run it, and must not reschedule preparation.
    let diagnostic_serial_builds =
        resolve_serial_builds(console, i.project_root, serial_configured(i), linted.all());

    announce_profile_header(console, &tests.sweeps, &run.profile_label, narrate);
    announce_lint_lanes(console, linted.lint(), narrate);
    announce_invocation_shaping(console, i.project_root, i.packages, i.extra_args, narrate);
    announce_adhoc_shaping(
        console,
        i.features,
        i.no_default_features,
        i.test_cfg,
        run.profile_name.as_deref(),
        narrate,
    )?;
    for (phases, builds) in [
        ("clippy and rustdoc", diagnostic_serial_builds),
        ("prepare", tests.serial_builds),
    ] {
        if let Some(line) = serial_reason(phases, builds) {
            narrate.detail(console, &line);
        }
    }
    // A partial profile may skip phases (validated against Phase::ALL at
    // load time). Announce the omission up front - a narrowed run must
    // never look like a full one in the log.
    announce_skipped_phases(console, run.skip_phases, narrate);
    let phases = [&selections.clippy, &selections.rustdoc, &tests.selection];
    announce_package_rules(console, linted.all(), phases, narrate);
    // The host note is advisory. Lane preflight observes Cargo inputs after
    // script stages that can write them. Support and harness evidence comes
    // from the lane's own build, so probing it here would add a compile.
    announce_target_hosts(
        console,
        i.project_root,
        &tests.sweeps,
        tests.selection.entries().iter(),
        |line| {
            narrate.run_msg(console, line);
        },
    );
    narrate_feature_drops(
        console,
        &[
            (linted.all(), &selections.clippy),
            (linted.all(), &selections.rustdoc),
            (&tests.sweeps, &tests.selection),
        ],
        narrate,
    );

    Ok(CheckPlan {
        run,
        schedule,
        owed_scripts,
        linted,
        diagnostic_serial_builds: diagnostic_serial_builds.serial(),
        selections,
        tests,
        narration: narrate.said(),
    })
}

fn serial_configured(i: &PlanInputs<'_>) -> bool {
    i.test_cfg.is_some_and(|c| c.serial_builds)
}

impl PlanInputs<'_> {
    /// A nonempty tail demands a build even on a prose-only tree.
    pub(crate) fn check_nextest_args(&self) -> Result<(), DevError> {
        let args = ForwardedArgs::parse(self.extra_args);
        if args.libtest().is_empty() {
            return Ok(());
        }
        let run = Invocation::resolve(self)?;
        if !run.skips(Phase::Test) {
            for sweep in declared_sweeps(self, &run)? {
                if matches!(sweep.lane_exec(), LaneExec::Nextest { .. })
                    && super::selection::definitely_selected(&sweep, self.packages)
                {
                    return Err(super::nextest_lane::raw_args_error(
                        &sweep.label,
                        args.libtest(),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn declared_sweeps(
    i: &PlanInputs<'_>,
    run: &Invocation<'_>,
) -> Result<Vec<profile::SweepDecl>, DevError> {
    match i.resolve {
        Some(resolve) => sweep_of_packages(
            i.check_entries,
            i.test_cfg,
            resolve,
            i.packages,
            i.features,
            i.no_default_features,
        ),
        None => decide_active_sweeps(
            i.check_entries,
            i.test_cfg,
            run.profile_name.as_deref(),
            i.features,
            i.no_default_features,
        ),
    }
}

/// Plan the tested lanes alone: the sweeps, the doctest carriers a complete
/// claim derives from them, and the test phase's selection. `lint_labels` are
/// the run's lint lanes', which no tested lane may take. `skipped` is the
/// schedule's answer for the test phase. Says nothing itself: the caller
/// decides what of it is news.
fn plan_tests(
    console: &ConsoleSession,
    i: &PlanInputs<'_>,
    run: &Invocation<'_>,
    lint_labels: &[&str],
    skipped: bool,
    oracle: &FeatureOracle<'_>,
) -> Result<TestPlan, DevError> {
    let declared = declared_sweeps(i, run)?;
    let mut sweeps = resolve_invocation_sweeps(
        console,
        declared,
        i.project_root,
        &ForwardedArgs::parse(i.extra_args),
    )?;
    profile::yield_numbers_to(&mut sweeps, i.check_entries, lint_labels);
    // The carriers are derived before anything is selected, so every phase,
    // the plan and the journal see them as lanes like any other.
    let OwedDoctests {
        carriers,
        announcement,
        workspace,
    } = if run.claim.enumerates_universe() {
        owed_doctests(console, i, &sweeps, lint_labels, oracle)?
    } else {
        OwedDoctests::default()
    };
    sweeps.extend(carriers);

    let selection = if skipped {
        PhaseSelection::disabled(SelectionPhase::Test, &sweeps, PHASE_SKIPPED)
    } else {
        PhaseSelection::for_check(console, SelectionPhase::Test, &sweeps, i.packages, oracle)?
    };
    // Whether a serial lane runs doctests inline: off unless `[test] doctests
    // = true` (their separate rustdoc pass is kept out of the edit loop for
    // cost), and off under a complete claim, whose doctests run once per
    // tested build, unfiltered, in its doc carriers - an inline pass would
    // run them again under the lane's `skip`/`only`, which no audit can hold
    // to anything.
    let doctests = i.test_cfg.is_some_and(|c| c.doctests) && !run.claim.enumerates_universe();
    let serial_builds =
        resolve_serial_builds(console, i.project_root, serial_configured(i), &sweeps);
    let doc_only_refusal =
        verify_doc_only_rules(&sweeps, &selection, i.extra_args, run.claim).err();
    Ok(TestPlan {
        sweeps,
        selection,
        doctests,
        serial_builds,
        doc_only_refusal,
        workspace_doctests: workspace,
        carriers: announcement,
    })
}

/// What a complete claim owes in doctests beyond its configured lanes.
#[derive(Default)]
struct OwedDoctests {
    /// One per tested build no `doc_only` entry carries; empty under a
    /// `doctests` quarantine.
    carriers: Vec<PlannedSweep>,
    announcement: Option<String>,
    /// The ambient snapshot, when some member has doctests the claim must run.
    workspace: Option<Arc<CargoMetadata>>,
}

/// A complete claim owes every tested build's doctests, unless a
/// `[[quarantine]] category = "doctests"` entry justifies their absence.
fn owed_doctests(
    console: &ConsoleSession,
    i: &PlanInputs<'_>,
    sweeps: &[PlannedSweep],
    lint_labels: &[&str],
    oracle: &FeatureOracle<'_>,
) -> Result<OwedDoctests, DevError> {
    let quarantined = i
        .quarantine
        .iter()
        .any(|q| q.category.as_deref() == Some("doctests"));
    let ambient = workspace_doc_metadata(console, i.project_root, &[])?;
    let ambient_facts = DocFacts::from_metadata(&ambient);
    // A member can be doctested under a lane's own env alone.
    let mut any_doctestable = ambient_facts.any_doctestable();
    let derived = derive_doctest_carriers(
        console,
        sweeps,
        lint_labels,
        |sweep, attempt| {
            let owes = |facts: &DocFacts| {
                attempt
                    .runs()
                    .iter()
                    .any(|run| facts.obliges(&run.selection))
            };
            if sweep.env.is_empty() {
                return Ok(owes(&ambient_facts));
            }
            let facts = sweep_doc_facts(console, i.project_root, sweep)?;
            any_doctestable |= facts.any_doctestable();
            Ok(owes(&facts))
        },
        oracle,
    )?;
    if quarantined {
        // Said, not run: the quarantine's reach is part of what the run is.
        return Ok(OwedDoctests {
            announcement: Some(quarantined_carriers_line(&derived)),
            ..OwedDoctests::default()
        });
    }
    Ok(OwedDoctests {
        announcement: derived_carriers_line(&derived),
        carriers: derived,
        workspace: any_doctestable.then_some(ambient),
    })
}

/// The config `check --audit` reads beyond what planning does: the selector
/// sections it audits and the ones its findings come from.
pub(crate) struct AuditInputs<'a> {
    pub(crate) gremlins_cfg: Option<&'a GremlinsConfig>,
    pub(crate) header_cfg: Option<&'a HeaderConfig>,
    pub(crate) textlint_rules: &'a [TextlintRule],
    pub(crate) manifest_cfg: Option<&'a ManifestConfig>,
    pub(crate) benches: Benches<'a>,
    pub(crate) dependency_rules: &'a [DependencyRule],
    pub(crate) lints: &'a LintsConfig,
    pub(crate) tree_policy: &'a crate::tree_policy::TreePolicy,
}

/// `check --audit`: explain the check this invocation would run, then report
/// configuration findings. No phase runs and nothing is built; planning may
/// read `cargo metadata`, git and the cargo config, as a run's planning does.
/// The findings are each computed on their own, so one that cannot be
/// computed is itself a finding and the rest still print. An ordinary check
/// stays silent about every one of them: a user-wide rule legitimately names
/// paths most trees lack, so saying so on every run is noise.
///
/// Findings are reported with exit status 0. An interrupt stops the audit.
pub(crate) fn cmd_check_audit(
    console: &ConsoleSession,
    plan_inputs: &PlanInputs<'_>,
    a: &AuditInputs<'_>,
) -> Result<(), DevError> {
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    let root = plan_inputs.project_root;
    let mut findings: Vec<String> = Vec::new();
    let policy_block = a
        .tree_policy
        .audit_probe_block(root)
        .map_err(|error| error.to_string());
    let policy_block = match &policy_block {
        Ok(reason) => *reason,
        Err(reason) => Some(reason.as_str()),
    };

    let narrate = Narrator::collecting();
    let tree = LazyTree::new(root);
    let planned = match policy_block {
        Some(reason) => Err(DevError::Refused(format!(
            "tree policy could not be applied by audit: {reason}"
        ))),
        None => plan_check(console, plan_inputs, &tree, &narrate),
    };
    let narration = narrate.said();
    let narration = narration.iter().map(Announcement::text);
    match planned {
        Ok(plan) => {
            console.run_msg(&format!("check plan: {}", plan_header(&plan, plan_inputs)));
            let lines = plan_lines(&plan, plan_inputs, a);
            for line in narration.chain(lines.iter().map(String::as_str)) {
                console.run_msg(&format!("  {line}"));
            }
            if let Err(error) = plan.tests.doc_refusal() {
                findings.push(format!("check refuses before the build phases: {error}"));
            }
        }
        Err(e) if is_stop(&e) => return Err(e),
        Err(e) => {
            console.run_msg("check plan (incomplete - planning refused):");
            for line in narration {
                console.run_msg(&format!("  {line}"));
            }
            findings.push(format!("check plan refused: {e}"));
        }
    }

    let paths = AuditPaths(&tree);
    let textlint = audit_path_selectors(console, &paths, a, &mut findings)?;
    for line in textlint_count_lines(&textlint) {
        console.run_msg(&line);
    }
    findings.extend(unreferenced_check_entries(
        plan_inputs.check_entries,
        plan_inputs.test_cfg,
    ));
    report_unreachable_gate_entries(plan_inputs, &mut findings);
    let packages = audit_branch(&mut findings, "package selectors", || {
        workspace_selector_findings(console, plan_inputs, a.dependency_rules, policy_block)
    })?;
    findings.extend(packages.into_iter().flatten());
    findings.extend(absent_allow_exact_paths(root, a.lints));
    findings.extend(crate::config::bench::profiling_feature_findings(
        a.benches.benches,
    ));
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }

    for finding in &findings {
        console.warn(finding);
    }
    console.run_msg(&format!(
        "audit: {}",
        output::count(findings.len(), "finding")
    ));
    Ok(())
}

/// Preserve a branch's result, without treating failed inspection as a dead
/// selector or suppressing findings from unrelated branches.
fn audit_branch<T>(
    findings: &mut Vec<String>,
    label: &str,
    inspect: impl FnOnce() -> Result<T, DevError>,
) -> Result<Option<T>, DevError> {
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    match inspect() {
        Ok(result) => Ok(Some(result)),
        Err(error) if is_stop(&error) => Err(error),
        Err(error) => {
            findings.push(format!("{label}: could not inspect: {error}"));
            Ok(None)
        }
    }
}

/// Share the Git inventory and each presence observation across selectors.
/// Each branch supplies its positive selector so an excluded file can still
/// keep the glob that picked it live.
struct AuditPaths<'a>(&'a LazyTree<'a>);

impl AuditPaths<'_> {
    fn present(
        &self,
        console: &ConsoleSession,
        interested: impl Fn(&Path) -> bool,
    ) -> Result<Vec<PathBuf>, DevError> {
        let tree = self.0.get(console)?;
        let mut present = Vec::new();
        for rel in tree.files().iter().filter(|path| interested(path)) {
            if crate::shutdown::should_unwind() {
                return Err(DevError::Interrupted);
            }
            if tree.presence(rel)? {
                present.push(rel.clone());
            }
        }
        Ok(present)
    }

    fn matching(
        &self,
        console: &ConsoleSession,
        matcher: &globset::GlobSet,
    ) -> Result<Vec<PathBuf>, DevError> {
        if matcher.is_empty() {
            return Ok(Vec::new());
        }
        self.present(console, |rel| crate::globs::matches(matcher, rel))
    }
}

fn audit_path_presence(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn audit_path_selectors(
    console: &ConsoleSession,
    paths: &AuditPaths<'_>,
    a: &AuditInputs<'_>,
    findings: &mut Vec<String>,
) -> Result<Vec<crate::textlint::Selection>, DevError> {
    if let Some(config) = a
        .gremlins_cfg
        .filter(|c| !c.disable && (!c.include.is_empty() || !c.exclude.is_empty()))
    {
        let branch = audit_branch(findings, "[gremlins] selectors", || {
            let present = if config.exclude.is_empty() {
                paths.matching(console, &config.include_set)?
            } else {
                paths.present(console, |rel| {
                    crate::gremlins::is_candidate(rel, Some(config))
                })?
            };
            Ok(conventions::gremlins_scope(&present, config))
        })?;
        findings.extend(branch.into_iter().flatten());
    }
    if let Some(config) = a.header_cfg {
        let branch = audit_branch(findings, "[header] selectors", || {
            let selection = crate::header::selection(config)?;
            let present = paths.present(console, |rel| selection.paths.matches(rel))?;
            Ok(conventions::header_scope(&present, &selection))
        })?;
        findings.extend(branch.into_iter().flatten());
    }

    let mut textlint = Vec::new();
    for rule in a.textlint_rules {
        let label = format!("[[textlint]] {:?}", rule.name);
        let selection = audit_branch(findings, &label, || {
            crate::textlint::audit_selection(rule, |matcher| paths.matching(console, matcher))
        })?;
        if let Some(selection) = selection {
            conventions::textlint_scope(&selection, findings);
            textlint.push(selection);
        }
    }

    if let Some(config) = a.manifest_cfg {
        let branch = audit_branch(findings, "[manifest] selectors", || {
            let selectors = crate::manifest::selectors(config)?;
            let present = paths.present(console, |rel| selectors.selection.paths.matches(rel))?;
            Ok(conventions::manifest_scope(&present, &selectors))
        })?;
        findings.extend(branch.into_iter().flatten());
    }
    Ok(textlint)
}

/// An error that stops the command rather than describing the config.
fn is_stop(e: &DevError) -> bool {
    matches!(e, DevError::Interrupted | DevError::ExitCode(_)) || crate::shutdown::should_unwind()
}

/// The profile the plan resolved and what it claims.
fn plan_header(plan: &CheckPlan<'_>, i: &PlanInputs<'_>) -> String {
    let claim = match plan.run.certifies {
        Some(Certifies::Complete) => "certifies complete",
        Some(Certifies::Partial) => "certifies partial",
        None => "certifies nothing",
    };
    match &plan.run.profile_label {
        Some(name) => format!("profile {name} ({claim})"),
        None if !i.features.is_empty() || i.no_default_features => {
            format!("ad-hoc features, no profile ({claim})")
        }
        None => format!("no profile ({claim})"),
    }
}

/// The plan's facts the narration does not state: every lane's configured
/// shape and every phase's disposition.
fn plan_lines(plan: &CheckPlan<'_>, i: &PlanInputs<'_>, a: &AuditInputs<'_>) -> Vec<String> {
    let mut lines = Vec::new();
    let tested = plan.tests.sweeps.len();
    for (k, sweep) in plan.linted.all().iter().enumerate() {
        let kind = if k < tested { "tested" } else { "lint only" };
        lines.push(format!(
            "lane {} ({kind}): {}",
            sweep.label,
            lane_shape(sweep)
        ));
    }
    for phase in Phase::ALL {
        lines.push(format!(
            "phase {}: {}",
            phase.as_str(),
            phase_disposition(phase, plan, i, a)
        ));
    }
    lines
}

/// One lane's configured shape. Configured, not effective: a `-p` narrowing
/// or a package-mode split can change the packages and features a given
/// resolution receives, and the narration names every such drop.
fn lane_shape(sweep: &PlannedSweep) -> String {
    let mut parts = Vec::new();
    parts.push(if !sweep.packages.is_empty() {
        format!("packages {}", sweep.packages.join(", "))
    } else if !sweep.test_exclude_packages.is_empty() {
        format!(
            "workspace less {} (test phase)",
            sweep.test_exclude_packages.join(", ")
        )
    } else {
        "default members".to_owned()
    });
    let features = sweep.features.configured_key();
    parts.push(if features.is_empty() {
        "default features".to_owned()
    } else {
        features.join(" ")
    });
    if let Some(target) = sweep.target() {
        parts.push(format!("target {target}"));
    }
    parts.push(format!("resolve {}", sweep.resolve.as_str()));
    if !sweep.build_packages.is_empty() {
        parts.push(format!("builds {}", sweep.build_packages.join(", ")));
    }
    format!("configured {}", parts.join("; "))
}

/// Render the phase's planned skip or selection. Convention hooks still
/// run to report inert phases, which this view describes from their inputs.
fn phase_disposition(
    phase: Phase,
    plan: &CheckPlan<'_>,
    i: &PlanInputs<'_>,
    a: &AuditInputs<'_>,
) -> String {
    if let Some(skip) = plan.schedule.skip_reason(phase) {
        return skip.description().to_owned();
    }
    let planned = |what: String| {
        if what.is_empty() {
            "planned".to_owned()
        } else {
            format!("planned ({what})")
        }
    };
    let selection = |s: &PhaseSelection| match s.refusal() {
        Some(r) => format!("refuses: {r}"),
        None => planned(output::count(
            s.entries()
                .iter()
                .filter(|entry| entry.attempt().is_some())
                .count(),
            "eligible lane",
        )),
    };
    match phase {
        Phase::Gremlins if a.gremlins_cfg.is_some_and(|c| c.disable) => {
            "disabled by config".to_owned()
        }
        Phase::Header if a.header_cfg.is_none() => "not configured".to_owned(),
        Phase::Textlint if a.textlint_rules.is_empty() => "not configured".to_owned(),
        Phase::Textlint => planned(output::count(a.textlint_rules.len(), "rule")),
        Phase::Manifest if a.manifest_cfg.is_none() => "not configured".to_owned(),
        Phase::Bench if !a.benches.active() => "not configured".to_owned(),
        Phase::Bench => {
            let mut what = output::count(a.benches.benches.len(), "bench");
            if a.benches.registry.is_some() {
                what.push_str(" and bench_scripts placement and registration");
            }
            if a.benches.tests.is_some() {
                what.push_str(", with the bench_tests contract tests");
            }
            planned(what)
        }
        Phase::ScriptCheck if i.script_checks.is_empty() => "not configured".to_owned(),
        Phase::ScriptCheck if plan.owed_scripts.is_empty() => {
            "none owed (every entry ruled out by its when)".to_owned()
        }
        Phase::ScriptCheck => {
            // Post-test checks judge a test phase; with none they are skipped.
            let post_test = plan
                .owed_scripts
                .iter()
                .filter(|c| c.stage == Stage::PostTest)
                .count();
            let skipped = if plan.schedule.skips(Phase::Test) && post_test > 0 {
                format!(", {post_test} post-test skipped with the test phase")
            } else {
                String::new()
            };
            planned(format!(
                "{} owed of {}{skipped}",
                output::count(plan.owed_scripts.len(), "check"),
                i.script_checks.len()
            ))
        }
        Phase::DependencyRules if a.dependency_rules.is_empty() => "not configured".to_owned(),
        Phase::DependencyRules => planned(output::count(a.dependency_rules.len(), "rule")),
        Phase::Clippy => selection(&plan.selections.clippy),
        Phase::Rustdoc if !plan.selections.rustdoc.is_enabled() => "not configured".to_owned(),
        Phase::Rustdoc => selection(&plan.selections.rustdoc),
        Phase::Test => selection(&plan.tests.selection),
        Phase::Prepare => "planned (with the test phase)".to_owned(),
        Phase::Coverage => "planned (complete claim)".to_owned(),
        Phase::MemberCheck => match &plan.selections.members {
            MemberSelection::NotApplicable(why) => format!("not run ({why})"),
            MemberSelection::Eligible { .. } => planned(String::new()),
        },
        Phase::FixtureLint if i.gated.fixture_lints.is_empty() => "not configured".to_owned(),
        Phase::FixtureLint if plan.selections.fixtures.is_empty() => {
            "none owed (every entry ruled out by its when)".to_owned()
        }
        Phase::FixtureLint => planned(output::count(plan.selections.fixtures.len(), "entry")),
        _ => planned(String::new()),
    }
}

/// One line per `[[textlint]]` rule with the present files its `paths` and
/// `exclude` select. A path count, not a scan count: `test_code`,
/// `only_if_file_matches` and binary content can still keep a selected file
/// from being matched, and judging those reads the files.
fn textlint_count_lines(selections: &[crate::textlint::Selection]) -> Vec<String> {
    if selections.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "textlint: {} (files selected by path)",
        output::count(selections.len(), "rule")
    )];
    for s in selections {
        lines.push(format!(
            "  {}: {}",
            s.rule,
            output::count(s.remaining, "file")
        ));
    }
    lines
}

/// `[[check]]` entries no `[test.profiles]` entry references, through `lanes`
/// or `extends`. Said only where profiles exist. Without a `default_profile`
/// a bare check and `brokkr test` still select every entry, and `brokkr
/// clippy --sweep` replays any entry, so this names an entry no profile
/// reaches, not one that runs nowhere.
fn unreferenced_check_entries(
    entries: &[CheckEntry],
    test_cfg: Option<&TestConfig>,
) -> Vec<String> {
    let Some(cfg) = test_cfg.filter(|c| !c.profiles.is_empty()) else {
        return Vec::new();
    };
    let mut referenced = std::collections::BTreeSet::new();
    for name in cfg.profiles.keys() {
        let mut visited = std::collections::BTreeSet::new();
        crate::config::referenced_check_entries(&cfg.profiles, name, &mut visited, &mut referenced);
    }
    let bare = if cfg.default_profile.is_some() {
        "a bare check runs the default profile, so only `brokkr clippy --sweep` reaches it"
    } else {
        "with no default_profile, a bare check, `brokkr test` and `brokkr clippy --sweep` still reach it"
    };
    entries
        .iter()
        .filter(|e| !referenced.contains(&e.name))
        .map(|e| {
            format!(
                "[[check]] {:?} is referenced by no [test.profiles] entry; {bare}",
                e.name
            )
        })
        .collect()
}

/// Cadence reachability over the configured profiles. The parser already
/// refuses a project-owned gate script in this case. User-wide scripts are
/// valid across projects, so disclose them only in this project's audit.
fn report_unreachable_gate_entries(i: &PlanInputs<'_>, findings: &mut Vec<String>) {
    use crate::config::Cadence;

    let complete = i.test_cfg.is_some_and(|test| {
        test.profiles
            .values()
            .any(|profile| Claim::new(profile.certifies).runs(Cadence::Gate))
    });
    if complete {
        return;
    }
    let mut report = |key: &str, name: Option<&str>, when: Cadence| {
        if when == Cadence::Gate {
            let entry = name.map_or_else(|| key.to_owned(), |name| format!("{key} {name:?}"));
            findings.push(format!(
                "{entry}: no complete profile admits this gate-only entry"
            ));
        }
    };
    for entry in i.gated.fixture_lints {
        report("[[fixture_lint]]", Some(&entry.name), entry.when);
    }
    if let Some(entry) = i.gated.member_check {
        let key = if entry.only.is_some() {
            "[bin] install_feature_check"
        } else {
            "[member_check]"
        };
        report(key, None, entry.when);
    }
    for entry in i.lint_sweeps {
        report("[[lint_sweep]]", Some(&entry.name), entry.when);
    }
    for entry in i.script_checks {
        report("[[script_check]]", Some(&entry.name), entry.when);
    }
}

/// Judge rule roots, quarantine package names and test exclusions against
/// one workspace snapshot. A rule's sweep scope needs no dependency graph.
fn workspace_selector_findings(
    console: &ConsoleSession,
    inputs: &PlanInputs<'_>,
    rules: &[DependencyRule],
    policy_block: Option<&str>,
) -> Result<Vec<String>, DevError> {
    let mut exclusions = inputs
        .check_entries
        .iter()
        .filter(|entry| !entry.test_exclude_packages.is_empty())
        .peekable();
    if rules.is_empty()
        && inputs.quarantine.iter().all(|q| q.package.is_none())
        && exclusions.peek().is_none()
    {
        return Ok(Vec::new());
    }
    if let Some(reason) = policy_block {
        return Err(DevError::Refused(reason.to_owned()));
    }
    let metadata = crate::cargo::metadata::load(
        console,
        inputs.project_root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        None,
    )?;
    let scopes =
        crate::dependency_rules::SweepScopes::new(inputs.check_entries, inputs.lint_sweeps);
    let mut out = crate::dependency_rules::selector_findings(&metadata, rules, &scopes);
    let members: std::collections::BTreeSet<&str> = metadata
        .packages
        .iter()
        .filter(|p| metadata.is_member(&p.id))
        .map(|p| p.name.as_str())
        .collect();
    for q in inputs.quarantine {
        if let Some(pkg) = q.package.as_deref().filter(|p| !members.contains(p)) {
            out.push(format!(
                "[[quarantine]] {} (issue {}): package {pkg:?} is not a workspace package, so the entry justifies nothing",
                q.pattern.as_deref().unwrap_or("?"),
                q.issue
            ));
        }
    }
    let workspace = crate::cargo::packages::WorkspaceMembers::of(&metadata);
    for entry in exclusions {
        for operand in workspace
            .matching_any(&entry.test_exclude_packages)
            .unmatched
        {
            out.push(format!(
                "[[check]] {:?}: test_exclude_packages entry {operand:?} matches no workspace member",
                entry.name
            ));
        }
    }
    Ok(out)
}

/// `[lints] allow_exact` entries whose path does not exist under the build
/// root (a dangling symlink counts as absent). A suppression is matched by
/// exact path, so one naming an absent file suppresses nothing today. It is
/// an absence, not a staleness verdict: a file a build generates may be
/// missing until the build runs, and whether a present file's suppression
/// still fires is known only from a run's diagnostics.
fn absent_allow_exact_paths(root: &Path, lints: &LintsConfig) -> Vec<String> {
    let mut out = Vec::new();
    for allow in &lints.allow_exact {
        let entry = format!("{}@{}", allow.lint.as_str(), allow.path);
        match audit_path_presence(&root.join(&allow.path)) {
            Ok(true) => {}
            Ok(false) => {
                out.push(format!("[lints] allow_exact {entry:?}: the path is absent"));
            }
            Err(e) => out.push(format!(
                "[lints] allow_exact {entry:?}: could not inspect the path: {e}"
            )),
        }
    }
    out
}

/// The lanes the derived carriers came from.
fn carrier_sources(derived: &[PlannedSweep]) -> String {
    derived
        .iter()
        .filter_map(|s| match &s.origin {
            profile::SweepOrigin::DoctestCarrier { source } => Some(source.as_str()),
            profile::SweepOrigin::Configured => None,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Name the doctest carriers a complete claim added, and the lane each came
/// from: a run that tests more than its config lists must say so.
fn derived_carriers_line(derived: &[PlannedSweep]) -> Option<String> {
    (!derived.is_empty()).then(|| {
        format!(
            "doctests: {} for the complete claim's tested builds no doc_only entry carries ({})",
            output::count(derived.len(), "derived carrier"),
            carrier_sources(derived)
        )
    })
}

/// Name the tested builds whose doctests a `doctests` quarantine keeps from
/// running, or that it suppresses none.
fn quarantined_carriers_line(derived: &[PlannedSweep]) -> String {
    if derived.is_empty() {
        return "doctests: the `doctests` quarantine suppresses no carrier in this profile - \
                every tested build with doctests has a doc_only entry"
            .to_owned();
    }
    format!(
        "doctests: quarantined - {} not run ({})",
        output::count(derived.len(), "derived carrier"),
        carrier_sources(derived)
    )
}

/// Log the profile and its sweep set. Run log only: the set is a function of
/// the config, identical run to run, and the verdict line carries the
/// profile and the count of sweeps that actually ran.
fn announce_profile_header(
    console: &ConsoleSession,
    active_sweeps: &[PlannedSweep],
    profile_label: &Option<String>,
    narrate: &Narrator,
) {
    let labels: Vec<&str> = active_sweeps.iter().map(|s| s.label.as_str()).collect();
    let n = output::count(active_sweeps.len(), "sweep");
    let joined = labels.join(", ");
    match profile_label {
        Some(name) => narrate.detail(console, &format!("profile {name}: {n} ({joined})")),
        None => narrate.detail(console, &format!("{n} ({joined})")),
    }
}

/// Name what this invocation changed about the configured gate, up front and
/// on stdout, so a failure that follows reads against the run that actually
/// happened: a `-p` scope, forwarded `-- ...` args (a `--lib` or a `--skip`
/// can narrow the run drastically), and rustflags inherited from the calling
/// environment, which the test builds compose into every sweep. Silent when
/// the invocation changed nothing - the configured shape is not news.
///
/// Ad-hoc `--features`, profile `skip_phases` and the markdown-only shortcut
/// announce themselves on their own lines.
fn announce_invocation_shaping(
    console: &ConsoleSession,
    project_root: &Path,
    packages: &[String],
    extra_args: &[String],
    narrate: &Narrator,
) {
    let mut parts: Vec<String> = Vec::new();
    if !packages.is_empty() {
        let scope: Vec<String> = packages.iter().map(|p| format!("-p {p}")).collect();
        parts.push(scope.join(" "));
    }
    if !extra_args.is_empty() {
        let shown: Vec<String> = extra_args
            .iter()
            .take(MAX_ARGS)
            .map(|arg| {
                let mut chars = arg.chars();
                let mut prefix: String = chars.by_ref().take(MAX_ARG_CHARS).collect();
                if chars.next().is_some() {
                    prefix.push_str("...");
                }
                format!("{prefix:?}")
            })
            .collect();
        let omitted = extra_args.len().saturating_sub(shown.len());
        let suffix = if omitted == 0 {
            String::new()
        } else {
            format!("; {} omitted", output::count(omitted, "arg"))
        };
        parts.push(format!("forwarded `-- {}`{suffix}", shown.join(" ")));
    }
    // The same resolver used by sink selection reports cargo's active source,
    // including a set-but-empty encoded value and any shadowed plain value.
    parts.extend(rustflags::RustflagsEnv::process().invocation_notes_for(console, project_root));
    if !parts.is_empty() {
        narrate.run_msg(console, &format!("invocation: {}", parts.join("; ")));
    }
}

/// Say once, up front, where the sweeps' package rules narrow a CLI `-p`
/// selection - instead of every phase printing its own `skipped` line for the
/// same sweep. Silent with no `-p`, or when every sweep admits every package.
///
/// Rendered from the run's selections, the ones every phase reads, so it
/// cannot disagree with them. Per phase it reports both what the rules
/// admitted (the dropped notes) and the lane's disposition: eligible,
/// excluded, deduped or not applicable. Eligible means planned, never "will
/// run" - an earlier failure or a stop can still end the run first. A phase
/// that does not run is left out. Sweeps group on the rendered text of every
/// phase.
fn announce_package_rules(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    phases: [&PhaseSelection; 3],
    narrate: &Narrator,
) {
    for line in package_rules_lines(sweeps, phases) {
        narrate.run_msg(console, &line);
    }
}

/// [`super::reporter::announce_feature_drops`] through a planner's narrator.
fn narrate_feature_drops(
    console: &ConsoleSession,
    phases: &[(&[PlannedSweep], &PhaseSelection)],
    narrate: &Narrator,
) {
    for line in feature_drop_lines(phases) {
        narrate.detail(console, &line);
    }
}

/// The lines of [`announce_package_rules`]; empty when it is silent. `phases`
/// are the clippy, rustdoc and test selections, over a prefix of `sweeps`.
fn package_rules_lines(sweeps: &[PlannedSweep], phases: [&PhaseSelection; 3]) -> Vec<String> {
    let narrowing = phases.iter().any(|p| !p.overrides().is_empty());
    if !narrowing {
        return Vec::new();
    }
    let label = |i: LaneIdx| sweeps.get(i.get()).map_or("?", |s| s.label.as_str());
    let render = |entry: &LaneEntry| -> String {
        let not = |notes: &[AdmissionNote]| format!("not admitted - {}", join_notes(notes));
        match entry {
            LaneEntry::Disabled(_) => String::new(),
            LaneEntry::Attempt(a) if a.notes().is_empty() => "eligible".to_owned(),
            LaneEntry::Attempt(a) => {
                let kept = a.selection().packages().unwrap_or_default();
                let flags: Vec<String> = kept.iter().map(|p| format!("-p {p}")).collect();
                format!("eligible with {} ({})", flags.join(" "), not(a.notes()))
            }
            LaneEntry::Excluded(e) => match e.cause() {
                ExclusionCause::Packages => format!("excluded ({})", not(e.package_notes())),
                ExclusionCause::Profile(conflict) => format!("excluded ({conflict})"),
            },
            LaneEntry::Deduped(d) if d.notes().is_empty() => {
                format!("deduped onto {}", label(d.onto()))
            }
            LaneEntry::Deduped(d) => {
                let kept = d.selection().packages().unwrap_or_default();
                let flags: Vec<String> = kept.iter().map(|p| format!("-p {p}")).collect();
                format!(
                    "deduped onto {} with {} ({})",
                    label(d.onto()),
                    flags.join(" "),
                    not(d.notes())
                )
            }
            LaneEntry::NotApplicable(n) => format!("not applicable ({})", n.reason()),
        }
    };
    let mut groups: Vec<(String, Vec<&str>)> = Vec::new();
    for (i, s) in sweeps.iter().enumerate() {
        let entries: Vec<(&str, &LaneEntry)> = phases
            .iter()
            .filter_map(|p| {
                if p.is_enabled() {
                    p.entry(LaneIdx::new(i)).map(|e| (p.phase().name(), e))
                } else {
                    None
                }
            })
            .collect();
        // Listed only where the rules actually narrowed something.
        if entries.iter().all(|(_, e)| e.notes().is_empty()) {
            continue;
        }
        let rendered: Vec<(&str, String)> = entries.iter().map(|&(n, e)| (n, render(e))).collect();
        let text = join_phase_clauses(rendered);
        match groups.iter_mut().find(|(k, _)| *k == text) {
            Some((_, labels)) => labels.push(&s.label),
            None => groups.push((text, vec![&s.label])),
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        "package rules narrow this selection (per phase; eligible means planned - an earlier failure can still stop the run first):"
            .to_owned(),
    ];
    for (text, labels) in &groups {
        lines.push(format!("  {}: {text}", labels.join(", ")));
    }
    lines
}

/// One sweep's per-phase renderings as one text: the bare rendering when every
/// phase says the same, else `phase: text` clauses joined by ` | `, adjacent
/// phases saying the same thing sharing one clause.
fn join_phase_clauses(rendered: Vec<(&str, String)>) -> String {
    if rendered.windows(2).all(|w| w[0].1 == w[1].1) {
        return rendered
            .into_iter()
            .next()
            .map(|(_, t)| t)
            .unwrap_or_default();
    }
    let mut clauses: Vec<(Vec<&str>, String)> = Vec::new();
    for (name, t) in rendered {
        if let Some((names, last)) = clauses.last_mut()
            && *last == t
        {
            names.push(name);
            continue;
        }
        clauses.push((vec![name], t));
    }
    clauses
        .iter()
        .map(|(n, t)| format!("{}: {t}", n.join(", ")))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Name what an ad-hoc CLI-features run inherited, and from where.
///
/// An ad-hoc run reports no profile in the header (it certifies nothing and
/// claims no `certifies`), which left the run's filters unstated: the only
/// way to tell "these tests failed" from "these tests were never meant to
/// run here" was to stash the diff and run again. One line closes that.
///
/// Silent on the non-ad-hoc path - the profile header already says it. Not
/// gated on `--commands`: that flag adds the cargo lines and takes nothing away,
/// and this line is the only statement of which test filters an ad-hoc run
/// inherited.
fn announce_adhoc_shaping(
    console: &ConsoleSession,
    features: &[String],
    no_default_features: bool,
    test_cfg: Option<&TestConfig>,
    profile_name: Option<&str>,
    narrate: &Narrator,
) -> Result<(), DevError> {
    if features.is_empty() && !no_default_features {
        return Ok(());
    }
    let shaping = match (test_cfg, effective_profile_name(test_cfg, profile_name)?) {
        (Some(cfg), Some(name)) => Some((name.clone(), profile::run_shaping(cfg, &name)?)),
        _ => None,
    };
    let detail = match &shaping {
        Some((name, s)) if !s.is_empty() => format!("run shaping from profile {name}"),
        Some((name, _)) => format!("profile {name} shapes nothing - no test filters applied"),
        None => "no profile - no test filters applied".to_owned(),
    };
    narrate.run_msg(
        console,
        &format!("ad-hoc features: sweep selection overridden, {detail}"),
    );
    Ok(())
}

/// A narrowed run must never look like a full one in the log: name the
/// skipped phases up front, not only in the trailer.
fn announce_skipped_phases(console: &ConsoleSession, skip_phases: &[String], narrate: &Narrator) {
    if !skip_phases.is_empty() {
        narrate.run_msg(
            console,
            &format!(
                "skipping phases: {} (certifies partial)",
                skip_phases.join(", ")
            ),
        );
    }
}

/// The `[[script_check]]` entries a run under `claim` owes: those whose
/// `when` the claim runs. The rest are named in the run log only - on the
/// console they would be noise on every edit-loop run. This line accounts
/// for cadence alone; an owed entry may still not run (`skip_phases`, an
/// earlier failure, a post-test entry with no test phase).
pub(super) fn scripts_for_claim(
    console: &ConsoleSession,
    checks: &[ScriptCheck],
    claim: Claim,
    narrate: &Narrator,
) -> Vec<ScriptCheck> {
    let (owed, excluded): (Vec<&ScriptCheck>, Vec<&ScriptCheck>) =
        checks.iter().partition(|c| claim.runs(c.when));
    let excluded: Vec<(&str, Cadence)> =
        excluded.iter().map(|c| (c.name.as_str(), c.when)).collect();
    log_ruled_out(console, "script-check", "check", &excluded, narrate);
    owed.into_iter().cloned().collect()
}

/// The `[[lint_sweep]]` lanes a run under `claim` owes, planned. Cadence is
/// decided first, so an entry the run does not owe is never planned - and so
/// can never refuse the invocation (a forwarded package selector against a
/// package-mode entry, say). The ruled-out ones go to the run log, as script
/// checks' do. Planned through the resolution point the tested sweeps use,
/// from the test-free `[[check]]` entry of each shape; no profile reaches them.
fn lint_lanes_for_claim(
    console: &ConsoleSession,
    entries: &[LintSweep],
    claim: Claim,
    // (project root, CLI `-p` scope, forwarded args)
    invocation: (&Path, &[String], &[String]),
    narrate: &Narrator,
) -> Result<Vec<PlannedSweep>, DevError> {
    let (owed, excluded): (Vec<&LintSweep>, Vec<&LintSweep>) =
        entries.iter().partition(|e| claim.runs(e.when));
    let excluded: Vec<(&str, Cadence)> =
        excluded.iter().map(|e| (e.name.as_str(), e.when)).collect();
    log_ruled_out(console, "lint-sweep", "sweep", &excluded, narrate);
    if owed.is_empty() {
        return Ok(Vec::new());
    }
    let decls = owed
        .iter()
        .map(|e| profile::sweep_from_check_entry(&e.as_check_entry()))
        .collect::<Result<_, _>>()?;
    resolve_invocation_sweeps(
        console,
        decls,
        invocation.0,
        &ForwardedArgs::parse(invocation.2),
    )
}

/// Name, in the run log only, the entries a run's claim rules out by their
/// `when`, one line per cadence: on the console they would be noise on every
/// edit-loop run. This accounts for cadence alone; an owed entry may still
/// not run (`skip_phases`, an earlier failure, a `-p` that excludes it).
fn log_ruled_out(
    console: &ConsoleSession,
    phase: &str,
    noun: &str,
    excluded: &[(&str, Cadence)],
    narrate: &Narrator,
) {
    for cadence in [Cadence::Gate, Cadence::Off] {
        let names: Vec<&str> = excluded
            .iter()
            .filter(|(_, when)| *when == cadence)
            .map(|(name, _)| *name)
            .collect();
        if names.is_empty() {
            continue;
        }
        let (noun, why) = match cadence {
            Cadence::Gate => (format!("gate-only {noun}"), "no complete claim"),
            _ => (noun.to_owned(), "when = \"off\""),
        };
        narrate.detail(
            console,
            &format!(
                "{phase}: {} not run, {why}: {}",
                output::count(names.len(), &noun),
                names.join(", ")
            ),
        );
    }
}

/// Name the run's lint lanes, in the run log: like the profile header, a
/// function of the config, identical run to run.
fn announce_lint_lanes(console: &ConsoleSession, lint: &[PlannedSweep], narrate: &Narrator) {
    if lint.is_empty() {
        return;
    }
    let labels: Vec<&str> = lint.iter().map(|s| s.label.as_str()).collect();
    narrate.detail(
        console,
        &format!(
            "{} ({}), clippy and rustdoc only",
            output::count(lint.len(), "lint sweep"),
            labels.join(", ")
        ),
    );
}

/// Decide the phases to skip because the working tree holds documentation
/// edits and nothing else. Empty means "run everything", which is the answer
/// whenever the shortcut cannot be justified.
///
/// `build_requested` is the caller's waiver: `--force-rust`, `--gate`, a profile, or
/// any flag that shapes the build. A shortcut that could quietly skip the
/// certifying run would be worse than no shortcut at all - `--gate` has to mean
/// the same thing on every tree it is ever run on.
fn prose_only_skips(
    console: &ConsoleSession,
    project_root: &Path,
    tree: &LazyTree<'_>,
    build_requested: bool,
    narrate: &Narrator,
) -> Result<Vec<Phase>, DevError> {
    if build_requested {
        return Ok(Vec::new());
    }
    match tree.get(console) {
        Ok(tree) if tree.dirt() == scope::Dirt::ProseOnly => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if is_stop(&error) => return Err(error),
        Err(error) => {
            console.detail(&format!(
                "cannot classify working tree for {}: {error}",
                output::path(project_root)
            ));
            return Ok(Vec::new());
        }
    }
    let skipped: Vec<Phase> = Phase::ALL
        .iter()
        .copied()
        .filter(|phase| phase.skippable() && !phase.runs_on_prose_only_tree())
        .collect();
    let kept = Phase::ALL
        .iter()
        .copied()
        .filter(|phase| phase.runs_on_prose_only_tree())
        .map(Phase::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    narrate.run_msg(
        console,
        &format!("markdown-only tree: running {kept} (--force-rust to check the build too)"),
    );
    Ok(skipped)
}

/// The doc-only rules for resolved sweeps and CLI args. Planning decides
/// them, and the run reports them at the build-phase boundary.
///
/// - A run containing a doc-only sweep refuses forwarded cargo target
///   selectors: `--doc` is exclusive in cargo, and stripping the selector for
///   one sweep while honouring it for the rest would silently change scope.
/// - A doc-only sweep never takes the process-isolated or `test_threads`
///   paths - the first enumerates test binaries it does not have, the second
///   is untested against doctest JSON events - so profile-level run shaping
///   reaching one is refused.
/// - Under `certifies = "complete"`, a doc-only sweep may inherit no filters
///   from its profile: doctests cannot be enumerated, so an inherited
///   `skip`/`only` could never be audited for liveness and a dead one would
///   silently reshape the doctest run under a complete claim. Compose the
///   doc twin as its own filterless lane.
fn verify_doc_only_rules(
    sweeps: &[PlannedSweep],
    test: &PhaseSelection,
    extra_args: &[String],
    claim: Claim,
) -> Result<(), String> {
    let is_doc_only = |s: &PlannedSweep| matches!(s.lane_exec(), LaneExec::DocOnly { .. });
    // The execution-compatibility rules judge only the doc-only lanes this
    // invocation will attempt: a lane the Test selection excludes (an
    // out-of-scope `-p`) or a disabled Test phase never runs `--doc`, so it
    // cannot conflict with a forwarded selector or a run shape.
    let mut attempted = sweeps
        .iter()
        .enumerate()
        .filter(|(i, s)| is_doc_only(s) && test.attempt(LaneIdx::new(*i)).is_some())
        .map(|(_, s)| s)
        .peekable();
    if let Some(first) = attempted.peek() {
        let (selectors, _) = ForwardedArgs::parse(extra_args).partition_targets();
        if !selectors.is_empty() {
            return Err(format!(
                "sweep '{}' is doc-only (`cargo test --doc`, an exclusive selector), and the \
                 forwarded args carry the target selector(s) {}. Drop them, or run a profile \
                 without the doc-only sweep.",
                first.label,
                selectors.join(" ")
            ));
        }
        for s in attempted {
            // Isolation cannot reach a doc-only lane at all (`LaneExec`
            // resolution refuses the combination); delegated threads can.
            if s.lane_exec()
                .threads()
                .is_some_and(Threads::is_cargo_mediated)
            {
                return Err(format!(
                    "sweep '{}' is doc-only but its profile sets `isolation = \"process\"` or \
                     `test_threads`; a doc-only sweep runs its doctests one library at a time. \
                     Put the doc twin in its own lane without run shaping.",
                    s.label
                ));
            }
        }
    }
    if !claim.enumerates_universe() {
        return Ok(());
    }
    for s in sweeps.iter().filter(|s| is_doc_only(s)) {
        let filters = s.lane_filters();
        if !filters.filters.is_empty()
            || !filters.targets.is_empty()
            || !filters.exclude.is_empty()
            || filters.include_ignored
        {
            return Err(format!(
                "sweep '{}' is doc-only and inherits `skip`/`only`/`tests` filters from its \
                 profile, under a \"complete\" claim. Doctests cannot be enumerated, so those \
                 filters could never be audited for liveness. Compose the doc twin as its own \
                 lane without filters.",
                s.label
            ));
        }
    }
    Ok(())
}

/// Under `certifies = "complete"` owing doctests (no `doctests`
/// quarantine, and some member has a doctested target), some sweep -
/// configured or derived - must be a WORKSPACE-SHAPED doctest carrier:
/// `packages` empty, and either `test_exclude_packages` non-empty (which
/// forces an explicit `--workspace`, the exclusion reported like every
/// other declared narrowing) or the bare selection confirmed to be the
/// whole workspace. The derived carriers cover every tested build, but a
/// member no lane selects is in none of them: without a workspace-shaped
/// carrier its doctests would stop running unseen - the audit cannot see
/// doctests, so this structural rule is the only guard.
fn verify_workspace_doc_carrier(
    sweeps: &[PlannedSweep],
    doctests: bool,
    whole: bool,
) -> Result<(), DevError> {
    // Derived carriers count: one cloned from a workspace-shaped lane is
    // as workspace-shaped as its source.
    let carrier = sweeps.iter().any(|s| {
        let carries = lane_runs_doctests(s, doctests);
        let workspace_shaped =
            s.packages.is_empty() && (!s.test_exclude_packages.is_empty() || whole);
        carries && workspace_shaped
    });
    if !carrier {
        return Err(DevError::Config(
            "this \"complete\" profile owes doctests but no referenced sweep carries \
             workspace doctests: every lane is package-scoped or narrower than the \
             workspace, so a member no lane selects would have its doctests stop running \
             unseen. Add a workspace-shaped `doc_only = true` [[check]] entry to the \
             profile (its `packages` empty; `test_exclude_packages` is allowed and \
             reported), or justify the absence with a `[[quarantine]] category = \
             \"doctests\"` entry."
                .into(),
        ));
    }
    Ok(())
}

/// The resolved profile's claim and skip-phase list. `(None, [])` for
/// ad-hoc, legacy, and profile-less runs.
fn profile_claim<'a>(
    profile_label: &Option<String>,
    test_cfg: Option<&'a TestConfig>,
) -> (Option<Certifies>, &'a [String]) {
    let def = profile_label
        .as_ref()
        .and_then(|name| test_cfg.and_then(|c| c.profiles.get(name.as_str())));
    (
        def.and_then(|d| d.certifies),
        def.and_then(|d| d.skip_phases.as_deref()).unwrap_or(&[]),
    )
}

/// Resolve `--gate` through `[test].gate_profile`, which load-time
/// validation guarantees names a `certifies = "complete"` profile.
fn resolve_gate_profile(
    gate: bool,
    test_cfg: Option<&TestConfig>,
) -> Result<Option<String>, DevError> {
    if !gate {
        return Ok(None);
    }
    match test_cfg.and_then(|c| c.gate_profile.clone()) {
        Some(name) => Ok(Some(name)),
        None => Err(DevError::Config(
            "`brokkr check --gate` requires `[test] gate_profile = \"<name>\"` \
             in brokkr.toml, naming a profile with `certifies = \"complete\"`."
                .into(),
        )),
    }
}

/// The certifies permission table governs CLI flags too: `-p` scopes the
/// build, and a scoped green says nothing about what it left out, so a
/// complete profile rejects it before anything compiles.
fn reject_scoped_complete(claim: Claim, packages: &[String]) -> Result<(), DevError> {
    if claim.refuses_scoping() && !packages.is_empty() {
        return Err(DevError::Config(
            "package scoping (`-p`) is rejected under `certifies = \"complete\"`: \
             a scoped build's green is not comparable to the full build's. Use a \
             partial profile (or a profile without `certifies`) for scoped runs."
                .into(),
        ));
    }
    Ok(())
}

/// Trailing `brokkr check -- ...` args can change the test invocation without
/// becoming part of the declared selection. Libtest filters are reflected in
/// the lane listing, but cargo-side selectors are not, so a complete claim
/// rejects all forwarded args before its plan can disagree with execution.
/// Reject trailing args under a complete claim, exactly like
/// `-p`: this closes the hole for both `--gate` and a `complete`
/// `default_profile`, and for the ordinary-lane profiles that
/// `run_isolated_sweep`'s per-sweep guard never covers.
fn reject_extra_args_complete(claim: Claim, extra_args: &[String]) -> Result<(), DevError> {
    if claim.refuses_trailing_args() && !extra_args.is_empty() {
        return Err(DevError::Config(
            "trailing `-- ...` test args are rejected under `certifies = \
             \"complete\"`: they narrow the test run (a libtest `--skip`, a \
             cargo `--lib`) but not the plan built from the sweeps' own \
             filters, so the plan would expect tests that never ran. Use a \
             partial profile for ad-hoc narrowing, or fold the selection into \
             a `[[check]]` entry."
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod check_plan_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::config::SitedAllow;

    fn entry(name: &str) -> CheckEntry {
        CheckEntry {
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn unreferenced_entries_follow_lanes_and_extends() {
        let cfg: TestConfig = toml::from_str(
            r#"
default_profile = "fast"

[profiles.base]
sweeps = ["a"]

[profiles.fast]
extends = "base"

[profiles.gate]
lanes = ["fast", "wide"]

[profiles.wide]
sweeps = ["b"]
"#,
        )
        .unwrap();
        let entries = [entry("a"), entry("b"), entry("orphan")];
        let found = unreferenced_check_entries(&entries, Some(&cfg));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("\"orphan\"") && found[0].contains("clippy --sweep"));
        // No profiles: a bare check runs every entry, nothing to say.
        assert!(unreferenced_check_entries(&entries, None).is_empty());
    }

    #[test]
    fn allow_exact_paths_are_judged_by_presence() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lints = LintsConfig {
            allow: Vec::new(),
            allow_exact: vec![
                SitedAllow::parse("clippy::too_many_lines@src/main.rs").unwrap(),
                SitedAllow::parse("clippy::too_many_lines@src/no_such_file.rs").unwrap(),
            ],
        };
        let found = absent_allow_exact_paths(root, &lints);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("no_such_file.rs") && found[0].contains("absent"));
    }

    #[test]
    fn audit_presence_only_probes_candidates_and_keeps_an_unknown_local() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "check_plan", "audit_presence");
        std::fs::write(root.join("present.rs"), b"").unwrap();
        std::os::unix::fs::symlink("loop.txt", root.join("loop.txt")).unwrap();
        std::fs::write(root.join("missing.rs"), b"").unwrap();
        crate::git::run(
            console,
            &root,
            "add",
            ["add", "--force", "--", "missing.rs"],
        )
        .unwrap();
        std::fs::remove_file(root.join("missing.rs")).unwrap();
        let tree = LazyTree::new(&root);
        let paths = AuditPaths(&tree);

        let mut findings = Vec::new();
        let rust_globs = crate::globs::build_set(&["*.rs".into()], "paths").unwrap();
        let rust = audit_branch(&mut findings, "Rust paths", || {
            paths.matching(console, &rust_globs)
        })
        .unwrap();
        assert_eq!(rust, Some(vec![PathBuf::from("present.rs")]));
        assert!(findings.is_empty());

        let text_globs = crate::globs::build_set(&["*.txt".into()], "paths").unwrap();
        let text = audit_branch(&mut findings, "text paths", || {
            paths.matching(console, &text_globs)
        })
        .unwrap();
        assert!(text.is_none());
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("text paths") && findings[0].contains("loop.txt"));
        let first = paths.matching(console, &text_globs).unwrap_err();
        let second = paths.matching(console, &text_globs).unwrap_err();
        assert!(std::ptr::eq(first.original(), second.original()));
        assert_eq!(
            std::error::Error::source(&first)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .and_then(std::io::Error::raw_os_error),
            Some(libc::ELOOP)
        );
    }

    #[test]
    fn audit_inventory_failure_leaves_independent_findings_available() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("check_plan", "audit_walk_failure");
        let absent_root = root.join("absent");
        let tree = LazyTree::new(&absent_root);
        let paths = AuditPaths(&tree);
        let mut findings = Vec::new();
        let empty = crate::globs::build_set(&[], "paths").unwrap();
        assert!(paths.matching(console, &empty).unwrap().is_empty());
        let rust_globs = crate::globs::build_set(&["*.rs".into()], "paths").unwrap();
        assert!(
            audit_branch(&mut findings, "path selectors", || {
                paths.matching(console, &rust_globs)
            })
            .unwrap()
            .is_none()
        );

        let lints = LintsConfig {
            allow: Vec::new(),
            allow_exact: vec![SitedAllow::parse("clippy::too_many_lines@missing.rs").unwrap()],
        };
        findings.extend(absent_allow_exact_paths(&root, &lints));
        assert_eq!(findings.len(), 2);
        assert!(findings[0].contains("cannot resolve"));
        assert!(findings[1].contains("missing.rs") && findings[1].contains("absent"));
    }
}

/// A run's plan against a workspace that changes under it.
#[cfg(test)]
mod replan_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A virtual workspace of library members, each `(name, doctested)`.
    struct Workspace(PathBuf);

    impl Workspace {
        fn new(name: &str, members: &[(&str, bool)]) -> Self {
            let ws = Self(crate::test_scratch::cargo_fixture(name));
            ws.defaults(members, members);
            for (member, doctested) in members {
                std::fs::create_dir_all(ws.0.join(member).join("src")).unwrap();
                std::fs::write(ws.0.join(member).join("src/lib.rs"), "").unwrap();
                ws.doctest(member, *doctested);
            }
            ws
        }

        fn defaults(&self, members: &[(&str, bool)], defaults: &[(&str, bool)]) {
            let names = |list: &[(&str, bool)]| {
                let quoted: Vec<String> = list.iter().map(|(m, _)| format!("{m:?}")).collect();
                quoted.join(", ")
            };
            let manifest = format!(
                "[workspace]\nresolver = \"2\"\nmembers = [{}]\ndefault-members = [{}]\n",
                names(members),
                names(defaults)
            );
            std::fs::write(self.0.join("Cargo.toml"), manifest).unwrap();
        }

        /// Edit a member's manifest: outside what the metadata cache notices.
        fn doctest(&self, member: &str, doctested: bool) {
            let manifest = format!(
                "[package]\nname = {member:?}\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [lib]\ndoctest = {doctested}\n"
            );
            std::fs::write(self.0.join(member).join("Cargo.toml"), manifest).unwrap();
        }
    }

    fn complete(entries: &[&str]) -> TestConfig {
        let sweeps: Vec<String> = entries.iter().map(|e| format!("{e:?}")).collect();
        toml::from_str(&format!(
            "gate_profile = \"gate\"\n[profiles.gate]\ncertifies = \"complete\"\nsweeps = [{}]\n",
            sweeps.join(", ")
        ))
        .unwrap()
    }

    fn entry(name: &str, packages: &[&str]) -> CheckEntry {
        CheckEntry {
            name: name.into(),
            packages: packages.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn inputs<'a>(
        ws: &'a Workspace,
        check_entries: &'a [CheckEntry],
        test_cfg: &'a TestConfig,
    ) -> PlanInputs<'a> {
        PlanInputs {
            project_root: &ws.0,
            check_entries,
            lint_sweeps: &[],
            quarantine: &[],
            test_cfg: Some(test_cfg),
            gated: GatedPhases::default(),
            script_checks: &[],
            rustdoc_configured: false,
            features: &[],
            no_default_features: false,
            packages: &[],
            resolve: None,
            profile_name: None,
            gate: true,
            force_rust: false,
            extra_args: &[],
            tests_only: false,
        }
    }

    /// Fixture lints belong to another workspace. A complete claim also
    /// lists tests outside the graph. Here every lane is a normal check,
    /// and named tests use its profile. Only the explicitly named extra
    /// doctests (for a forwarded --doc) should remain in the census.
    #[test]
    fn graph_and_store_agree_before_planning() {
        let console = ConsoleSession::new();
        let ws = Workspace::new("graph-census", &[("a", true), ("b", true)]);
        let compare = |text: &str, extra: &[(&str, Option<&str>, &[&str])]| {
            let text = format!("project='fixture'\n[test]\ndebug=true\n{text}");
            let cfg =
                crate::config::parse_table_for_tests(&toml::from_str(&text).unwrap()).unwrap();
            let i = PlanInputs {
                gate: false,
                lint_sweeps: &cfg.lint_sweeps,
                rustdoc_configured: cfg.rustdoc.is_some(),
                gated: GatedPhases {
                    member_check: cfg.member_check.as_ref(),
                    fixture_lints: &cfg.fixture_lints,
                },
                ..inputs(&ws, &cfg.check, cfg.test.as_ref().unwrap())
            };
            let requests = crate::check_cmd::graph_cmd::requests(&console, &i, &cfg).unwrap();
            crate::front::compare_graph(&console, &ws.0, &cfg, requests, extra).unwrap();
        };
        compare("", &[("[default]", None, &["a", "b"])]);
        compare(
            "[[check]]\nname='wide'\nresolve='workspace'\npackages=['a']\nbuild_packages=['b']",
            &[("wide", None, &["a"])],
        );
        compare(
            "[[check]]\nname='docs'\nresolve='workspace'\ndoc_only=true",
            &[],
        );
        compare(
            "[rustdoc]\n[member_check]\n[[check]]\nname='all'\nresolve='workspace'\nbuild_packages=['b']\nharness='nextest'",
            &[("all", None, &["a", "b"])],
        );
        compare(
            "[[check]]\nname='each'\nresolve='alone'\npackages=['a','b']\nlib_tests=true",
            &[("each", Some("a"), &["a"]), ("each", Some("b"), &["b"])],
        );
        compare(
            "[[check]]\nname='pair'\nresolve='group'\npackages=['a']\nbuild_packages=['b']\n[[lint_sweep]]\nname='lint'\nresolve='alone'\npackages=['b']",
            &[("pair", None, &["a"])],
        );
    }

    #[test]
    fn fanout_selects_one_profile_and_honours_phase_skips() {
        let console = ConsoleSession::new();
        let ws = Workspace::new("fanout-profile", &[("a", true), ("b", true)]);
        let mut cfg = crate::config::parse_table_for_tests(
            &toml::from_str(
                r#"
project = "fixture"
[test]
default_profile = "edit"
[test.profiles.edit]
sweeps = ["first"]
[test.profiles.other]
sweeps = ["second"]
certifies = "partial"
skip_phases = ["clippy"]
[[check]]
name = "first"
resolve = "workspace"
packages = ["a"]
[[check]]
name = "second"
resolve = "workspace"
packages = ["b"]
"#,
            )
            .unwrap(),
        )
        .unwrap();
        let builds = |cfg: &crate::config::DevConfig, profile_name| {
            let i = PlanInputs {
                profile_name,
                script_checks: &cfg.script_checks,
                gate: false,
                ..inputs(&ws, &cfg.check, cfg.test.as_ref().unwrap())
            };
            crate::check_cmd::graph_cmd::builds(&console, &i, cfg, false).unwrap()
        };
        let (edit, lanes) = builds(&cfg, None);
        assert!(lanes.id.is_some());
        assert_eq!(lanes.sweeps[0].entry_name, "first");
        assert!(edit.iter().all(|b| b.sweep == "first"));
        assert!(edit.iter().any(|b| b.operation == "clippy"));
        cfg.check[0].only.push("fast".into());
        let filtered = builds(&cfg, None).1.id;
        assert_ne!(filtered, lanes.id);
        cfg.script_checks.push(
            toml::from_str("name='lint'\ncommand='true'\nexpect='ok'").expect("valid script"),
        );
        let scripted = builds(&cfg, None).1.id;
        assert_ne!(scripted, filtered);
        cfg.script_checks[0].command = "echo ok".into();
        assert_ne!(builds(&cfg, None).1.id, scripted);
        cfg.script_checks[0].when = crate::config::Cadence::Off;
        assert_eq!(builds(&cfg, None).1.id, filtered);
        let (other, lanes) = builds(&cfg, Some("other"));
        assert!(lanes.id.is_none());
        assert_eq!(lanes.sweeps[0].entry_name, "second");
        assert!(
            other
                .iter()
                .all(|b| b.sweep == "second" && b.operation != "clippy")
        );
        assert!(other.iter().any(|b| b.operation == "test"));
    }

    #[test]
    fn a_check_protects_both_selected_sweeps_before_building() {
        let console = &ConsoleSession::new();
        let ws = Workspace::new("active", &[("a", true), ("b", true)]);
        let entries = [entry("first", &["a"]), entry("second", &["b"])];
        let cfg = complete(&["first", "second"]);
        let i = PlanInputs {
            tests_only: true,
            ..inputs(&ws, &entries, &cfg)
        };
        let tree = LazyTree::new(&ws.0);
        let plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        let active = crate::check_cmd::phase::active_builds(&plan);
        for name in ["first", "second"] {
            assert!(
                active.contains(&crate::front::Owner::entry(name).sweep),
                "{active:?}"
            );
        }
    }

    #[test]
    fn a_forwarded_profile_spares_the_one_off_in_every_phase() {
        let console = &ConsoleSession::new();
        let ws = Workspace::new("active-forwarded", &[("a", true)]);
        let entries = [entry("first", &["a"])];
        let cfg = TestConfig::default();
        let extra_args = ["--profile=dev".to_owned()];
        let i = PlanInputs {
            gate: false,
            rustdoc_configured: true,
            extra_args: &extra_args,
            ..inputs(&ws, &entries, &cfg)
        };
        let tree = LazyTree::new(&ws.0);
        let plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        let active = crate::check_cmd::phase::active_builds(&plan);
        for command in ["clippy", "rustdoc", "check"] {
            assert!(
                active.contains(&crate::front::Owner::command(command, "first").sweep),
                "{active:?}"
            );
        }
    }

    #[test]
    fn an_ad_hoc_check_spares_each_phases_actual_build() {
        let console = &ConsoleSession::new();
        let ws = Workspace::new("active-adhoc", &[("a", true)]);
        let cfg = TestConfig::default();
        let packages = ["a".to_owned()];
        let i = PlanInputs {
            gate: false,
            rustdoc_configured: true,
            resolve: Some(crate::config::Resolve::Alone),
            packages: &packages,
            ..inputs(&ws, &[], &cfg)
        };
        let tree = LazyTree::new(&ws.0);
        let plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        let active = crate::check_cmd::phase::active_builds(&plan);
        for command in ["clippy", "rustdoc", "check"] {
            assert!(
                active.contains(&crate::front::Owner::command(command, "alone").sweep),
                "{active:?}"
            );
        }
    }

    /// The lanes of the profile, for one package it would refuse to scope,
    /// and no other phase.
    #[test]
    fn a_tests_only_run_borrows_a_complete_profiles_lanes_and_not_its_claim() {
        let console = &ConsoleSession::new();
        let ws = Workspace::new("tests-only", &[("a", true), ("b", false)]);
        let (entries, cfg) = ([entry("default", &[])], complete(&["default"]));
        let packages = ["a".to_owned()];
        let scoped = PlanInputs {
            packages: &packages,
            ..inputs(&ws, &entries, &cfg)
        };
        assert!(Invocation::resolve(&scoped).is_err());

        let only = PlanInputs {
            tests_only: true,
            ..scoped
        };
        let tree = LazyTree::new(&ws.0);
        let plan = plan_check(console, &only, &tree, &Narrator::collecting()).unwrap();
        assert_eq!(tested(&plan), ["default"]);
        assert!(plan.run.certifies.is_none());
        for phase in Phase::ALL {
            let runs = matches!(phase, Phase::Prepare | Phase::Test);
            assert_eq!(!plan.schedule.skips(phase), runs, "{}", phase.as_str());
            assert_eq!(!plan.run.skips(phase), runs, "{}", phase.as_str());
        }
    }

    fn tested<'a>(plan: &'a CheckPlan<'_>) -> Vec<&'a str> {
        labels(&plan.tests.sweeps)
    }

    #[test]
    fn audit_checks_test_exclusions_even_without_rules_or_quarantine() {
        let ws = Workspace::new("audit-exclusions", &[("foo", false)]);
        let cfg = complete(&["default"]);
        let mut entries = [entry("default", &[])];
        entries[0].test_exclude_packages = ["foo@0.1", "fo*", "foo@1", "gone-*"]
            .map(String::from)
            .to_vec();
        let i = inputs(&ws, &entries, &cfg);
        let found = workspace_selector_findings(&ConsoleSession::new(), &i, &[], None).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("default") && found[0].contains("foo@1"));
        assert!(found[1].contains("gone-*"));
    }

    #[test]
    fn a_plan_made_again_adds_the_carrier_an_edit_made_owed() {
        let console = &ConsoleSession::new();
        let ws = Workspace::new("replan-carrier", &[("a", false)]);
        let (entries, cfg) = ([entry("default", &[])], complete(&["default"]));
        let i = inputs(&ws, &entries, &cfg);
        let tree = LazyTree::new(&ws.0);
        let mut plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        assert_eq!(tested(&plan), ["default"]);
        plan.hold(console, &i).unwrap();

        ws.doctest("a", true);
        crate::cargo::metadata::forget();
        plan.replan(console, &i, &tree).unwrap();
        assert_eq!(tested(&plan), ["default", "default (doctests)"]);
        plan.tests.doc_refusal().unwrap();

        // The same edit the other way, once the diagnostics have run: only
        // the test lanes move.
        ws.doctest("a", false);
        crate::cargo::metadata::forget();
        plan.replan_tests(console, &i).unwrap();
        assert_eq!(tested(&plan), ["default"]);
        assert_eq!(plan.linted.all().len(), 2);
    }

    /// Whatever cargo reads in `packages` and `test_exclude_packages` owes the
    /// doctests of the members it selects, judged on cargo's own metadata. Three
    /// spellings of one package are one build, and one carrier.
    #[test]
    fn a_lane_owes_doctests_by_the_members_its_operands_select() {
        let console = &ConsoleSession::new();
        let ws = Workspace::new("plan-operands", &[("docs", true), ("quiet", false)]);
        let id = format!("path+file://{}#0.1.0", ws.0.join("docs").display());
        let entries = [
            entry("default", &[]),
            entry("spec", &["docs@0.1.0"]),
            entry("glob", &["d*"]),
            entry("id", &[&id]),
            entry("quiet", &["quiet@0.1.0", "q*"]),
            CheckEntry {
                test_exclude_packages: vec!["d*".into()],
                ..entry("rest", &[])
            },
        ];
        let cfg = complete(&["default", "spec", "glob", "id", "quiet", "rest"]);
        let i = inputs(&ws, &entries, &cfg);
        let tree = LazyTree::new(&ws.0);
        let plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        assert_eq!(
            tested(&plan)[entries.len()..],
            ["default (doctests)", "spec (doctests)"]
        );
    }

    #[test]
    fn the_hold_refuses_a_build_that_came_to_owe_doctests() {
        let console = &ConsoleSession::new();
        // A workspace carrier exists from the start. What appears is the
        // carrier of a second, package-scoped build.
        let ws = Workspace::new("replan-hold", &[("a", true), ("b", false)]);
        let entries = [entry("default", &[]), entry("only-b", &["b"])];
        let cfg = complete(&["default", "only-b"]);
        let i = inputs(&ws, &entries, &cfg);
        let tree = LazyTree::new(&ws.0);
        let plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        assert_eq!(tested(&plan), ["default", "only-b", "default (doctests)"]);
        plan.hold(console, &i).unwrap();

        ws.doctest("b", true);
        let refused = plan.hold(console, &i).unwrap_err().to_string();
        assert!(refused.contains("added only-b (doctests)"), "{refused}");
        assert!(refused.contains("Rerun `brokkr check`"), "{refused}");
        assert!(!refused.contains("changed default"), "{refused}");
    }

    #[test]
    fn the_hold_leaves_a_fact_that_moves_no_lane_to_preparation() {
        let console = &ConsoleSession::new();
        // The bare carrier already runs `b`'s doctests if it has any.
        let ws = Workspace::new("replan-same-lanes", &[("a", true), ("b", false)]);
        let (entries, cfg) = ([entry("default", &[])], complete(&["default"]));
        let i = inputs(&ws, &entries, &cfg);
        let tree = LazyTree::new(&ws.0);
        let mut plan = plan_check(console, &i, &tree, &Narrator::collecting()).unwrap();
        ws.doctest("b", true);
        plan.hold(console, &i).unwrap();

        // Narrower defaults leave the lanes alone too, and yet the workspace
        // carrier no longer covers the workspace. A plan made again must
        // judge that from its own snapshot.
        ws.defaults(&[("a", true), ("b", true)], &[("a", true)]);
        crate::cargo::metadata::forget();
        let lanes = plan.tests.lanes();
        plan.replan(console, &i, &tree).unwrap();
        assert_eq!(plan.tests.lanes(), lanes);
        let refused = plan.tests.doc_refusal().unwrap_err().to_string();
        assert!(refused.contains("no referenced sweep carries"), "{refused}");
    }
}

#[cfg(test)]
mod package_rules_tests {
    #![allow(clippy::unwrap_used)]

    use super::{
        CheckSelections, FeatureOracle, PhaseSelection, SelectionPhase, package_rules_lines,
    };
    use crate::profile::{PlannedSweep, SweepDecl};

    fn sweep(label: &str, packages: &[&str], excluded: &[&str]) -> PlannedSweep {
        PlannedSweep::from(SweepDecl {
            label: label.into(),
            packages: packages.iter().map(|p| (*p).to_owned()).collect(),
            test_exclude_packages: excluded.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        })
    }

    /// The announcement for a run with CLI `-p` set `cli`, every phase but
    /// rustdoc enabled (no `[rustdoc]` table).
    fn lines(
        console: &crate::output::ConsoleSession,
        sweeps: &[PlannedSweep],
        cli: &[&str],
    ) -> Vec<String> {
        let cli: Vec<String> = cli.iter().map(|p| (*p).to_owned()).collect();
        let oracle = FeatureOracle::unavailable();
        let selections = CheckSelections::build(
            console,
            sweeps,
            &cli,
            &|_| false,
            false,
            crate::check_cmd::GatedPhases::default(),
            None,
            &oracle,
        )
        .unwrap();
        let test = PhaseSelection::for_check(console, SelectionPhase::Test, sweeps, &cli, &oracle)
            .unwrap();
        package_rules_lines(sweeps, [&selections.clippy, &selections.rustdoc, &test])
    }

    #[test]
    fn silent_without_a_cli_selection_or_any_narrowing() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![sweep("default", &[], &[]), sweep("vm", &["other"], &[])];
        assert!(lines(console, &sweeps, &[]).is_empty());
        assert!(lines(console, &sweeps[..1], &["a"]).is_empty());
    }

    #[test]
    fn sweeps_with_one_outcome_share_a_line() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![
            sweep("default", &[], &[]),
            sweep("vm", &["other"], &[]),
            sweep("runner", &["other"], &[]),
        ];
        assert_eq!(
            lines(console, &sweeps, &["a"])[1..],
            ["  vm, runner: excluded (not admitted - -p a is not in this sweep's packages list)"]
        );
    }

    #[test]
    fn phases_are_named_apart_when_they_differ() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![sweep("default", &[], &["a"])];
        assert_eq!(
            lines(console, &sweeps, &["a", "b"])[1..],
            [
                "  default: clippy: eligible | test: eligible with -p b (not admitted - -p a is in \
              this sweep's test_exclude_packages)"
            ]
        );
    }

    #[test]
    fn a_deduped_lane_names_the_lane_it_folds_onto() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![
            sweep("tier1/ffi", &["a", "b"], &[]),
            sweep("tier2/ffi", &["a", "b"], &[]),
        ];
        assert_eq!(
            lines(console, &sweeps, &["a", "x"])[1..],
            [
                "  tier1/ffi: eligible with -p a (not admitted - -p x is not in this sweep's packages list)",
                "  tier2/ffi: clippy: deduped onto tier1/ffi with -p a (not admitted - -p x is not in this \
                 sweep's packages list) | test: eligible with -p a (not admitted - -p x is not in this sweep's \
                 packages list)",
            ]
        );
    }
}

#[cfg(test)]
mod complete_rejection_tests {
    #![allow(clippy::unwrap_used)]

    use super::{Claim, reject_extra_args_complete, reject_scoped_complete};
    use crate::config::Certifies;

    #[test]
    fn complete_rejects_trailing_args() {
        // `--gate -- -- --skip expensive_` (or `-- --lib`) narrows the
        // real run but not the plan, so the skipped pairs would stay expected
        // with nothing running them. Rejected before anything compiles.
        let args = vec![
            "--".to_owned(),
            "--skip".to_owned(),
            "expensive_".to_owned(),
        ];
        let err = reject_extra_args_complete(Claim::new(Some(Certifies::Complete)), &args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("trailing"), "got: {err}");
        assert!(err.contains("complete"), "got: {err}");
    }

    #[test]
    fn complete_allows_no_trailing_args() {
        reject_extra_args_complete(Claim::new(Some(Certifies::Complete)), &[]).unwrap();
    }

    #[test]
    fn partial_and_legacy_allow_trailing_args() {
        let args = vec!["--lib".to_owned()];
        reject_extra_args_complete(Claim::new(Some(Certifies::Partial)), &args).unwrap();
        reject_extra_args_complete(Claim::new(None), &args).unwrap();
    }

    #[test]
    fn scoped_complete_still_rejected() {
        // Sanity: the sibling `-p` guard is unchanged.
        let pkgs = vec!["pkg".to_owned()];
        assert!(reject_scoped_complete(Claim::new(Some(Certifies::Complete)), &pkgs).is_err());
        reject_scoped_complete(Claim::new(Some(Certifies::Complete)), &[]).unwrap();
        reject_scoped_complete(Claim::new(Some(Certifies::Partial)), &pkgs).unwrap();
    }

    #[test]
    fn script_checks_owed_follow_their_cadence() {
        let console = &crate::output::ConsoleSession::new();
        use crate::config::{Cadence, Diagnostics, MatchMode, ScriptCheck, Stage, Stream};
        let entry = |name: &str, when: Cadence| ScriptCheck {
            name: name.into(),
            command: "true".into(),
            expect: "ok".into(),
            match_mode: MatchMode::LastLine,
            stream: Stream::Stdout,
            stage: Stage::PreClippy,
            diagnostics: Diagnostics::Opaque,
            when,
            note: None,
            writes: false,
            needs_lock: None,
        };
        let all = [
            entry("a", Cadence::Always),
            entry("g", Cadence::Gate),
            entry("o", Cadence::Off),
        ];
        let owed = |certifies| -> Vec<String> {
            super::scripts_for_claim(
                console,
                &all,
                Claim::new(certifies),
                &super::Narrator::live(),
            )
            .into_iter()
            .map(|c| c.name)
            .collect()
        };
        assert_eq!(owed(None), ["a"]);
        assert_eq!(owed(Some(Certifies::Partial)), ["a"]);
        assert_eq!(owed(Some(Certifies::Complete)), ["a", "g"]);
    }
}
