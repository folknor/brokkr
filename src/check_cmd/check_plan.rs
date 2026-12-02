// The planning prefix of `brokkr check`, shared by the run and `check --audit`.
//
// One planner decides everything a check run settles before its first phase:
// the profile and its claim, the tested sweeps and lint lanes, the doctest
// carriers a complete claim derives, the skipped phases, the serial-build
// answers and every phase's lane selection. `cmd_check` executes the plan;
// `cmd_check_audit` renders it, including the doctest rules it can judge
// against the planning snapshot.
//
// Planning builds nothing, but it is not pure: it may read `cargo metadata`
// (parallel promotion, feature projection, a complete claim's doc facts), git
// (the markdown-only shortcut) and the cargo config chain (serial builds). Its
// announcements go through a [`Narrator`] at the point they are decided, so a
// run that refuses mid-plan has printed exactly what it printed before the
// planner existed, and the audit collects the same lines instead.
//
// The audit's own findings live here too: `[[check]]` entries no lane
// references, gate-only entries no complete profile admits, package
// selectors naming no workspace package, and absent `[lints] allow_exact`
// paths.

/// Where planning's announcements go: straight to the console and run log
/// (a check run), or into a list the audit prints as part of its plan.
pub(crate) struct Narrator {
    collected: Option<std::cell::RefCell<Vec<String>>>,
}

impl Narrator {
    /// Print each line as it is decided, on its own channel.
    pub(crate) fn live() -> Self {
        Self { collected: None }
    }

    /// Keep every line, whatever its channel: the audit shows run-log-only
    /// lines on the console too, since explaining the run is its whole job.
    fn collecting() -> Self {
        Self {
            collected: Some(std::cell::RefCell::new(Vec::new())),
        }
    }

    /// A console line (`output::run_msg` on a live run).
    pub(crate) fn run_msg(&self, console: &ConsoleSession, line: &str) {
        match &self.collected {
            Some(lines) => lines.borrow_mut().push(line.to_owned()),
            None => console.run_msg(line),
        }
    }

    /// A run-log line (`output::detail` on a live run).
    pub(crate) fn detail(&self, console: &ConsoleSession, line: &str) {
        match &self.collected {
            Some(lines) => lines.borrow_mut().push(line.to_owned()),
            None => console.detail(line),
        }
    }

    fn into_lines(self) -> Vec<String> {
        self.collected
            .map(std::cell::RefCell::into_inner)
            .unwrap_or_default()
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
    pub(crate) profile_name: Option<&'a str>,
    pub(crate) gate: bool,
    pub(crate) force_rust: bool,
    pub(crate) extra_args: &'a [String],
}

/// What one check run will do, decided before any phase starts.
pub(crate) struct CheckPlan<'a> {
    /// The profile that drove sweep selection; `None` for an ad-hoc,
    /// profile-less or legacy run.
    profile_label: Option<String>,
    certifies: Option<Certifies>,
    claim: Claim,
    /// The profile's `skip_phases`.
    skip_phases: &'a [String],
    schedule: PhaseSchedule,
    /// The `[[script_check]]` entries the claim owes.
    owed_scripts: Vec<ScriptCheck>,
    sweeps: RunSweeps,
    doc_only_rules: Result<(), DevError>,
    /// The ambient planning snapshot the audit uses for Cargo's bare
    /// selection when workspace doctests are owed. The run checks the live tree.
    workspace_doctests: Option<std::sync::Arc<crate::cargo::metadata::CargoMetadata>>,
    /// Serial lanes run doctests inline.
    doctests: bool,
    serial_builds: bool,
    diagnostic_serial_builds: bool,
    selections: CheckSelections,
}

#[derive(Clone, Copy)]
enum PhaseSkip {
    Profile,
    ProseOnly,
    TestSkipped,
    TestRefused,
    NoCompleteClaim,
}

impl PhaseSkip {
    fn description(self) -> &'static str {
        match self {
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
struct PhaseSchedule {
    skips: [Option<PhaseSkip>; Phase::ALL.len()],
    prose_only: bool,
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

    fn skips(&self, phase: Phase) -> bool {
        self.skip_reason(phase).is_some()
    }

    fn skip_reason(&self, phase: Phase) -> Option<PhaseSkip> {
        self.skips[phase as usize]
    }
}

/// Plan one check run. Announcements are made through `narrate` in the order
/// they are decided; an error returns after whatever was already said.
#[allow(clippy::too_many_lines)]
fn plan_check<'a>(
    console: &ConsoleSession,
    i: &PlanInputs<'a>,
    tree: &LazyTree<'_>,
    narrate: &Narrator,
) -> Result<CheckPlan<'a>, DevError> {
    let gate_name = resolve_gate_profile(i.gate, i.test_cfg)?;
    let profile_name = gate_name.as_deref().or(i.profile_name);
    let invocation = (i.project_root, i.packages, i.extra_args);
    let mut active_sweeps = active_sweeps_resolved(
        console,
        i.check_entries,
        i.test_cfg,
        profile_name,
        (i.features, i.no_default_features),
        invocation,
    )?;
    // The profile that drove sweep selection, if any. Ad-hoc CLI features
    // bypass profiles entirely (priority 1 in decide_active_sweeps), so an
    // ad-hoc run reports no profile even when [test].default_profile is set.
    let adhoc = !i.features.is_empty() || i.no_default_features;
    let profile_label = if adhoc {
        None
    } else {
        effective_profile_name(i.test_cfg, profile_name)?
    };
    let (certifies, skip_phases) = profile_claim(&profile_label, i.test_cfg);
    let claim = Claim::new(certifies);
    reject_scoped_complete(claim, i.packages)?;
    reject_extra_args_complete(claim, i.extra_args)?;
    // Each script check's `when` against the claim, decided once: the
    // background start, every stage and the post-test skipped count see only
    // the entries this run owes.
    let owed_scripts = scripts_for_claim(console, i.script_checks, claim, narrate);
    // The `[[lint_sweep]]` lanes this run owes, planned like the tested ones
    // but never handed to the test machinery. An ad-hoc features run replaces
    // sweep selection wholesale, so it takes none.
    let lint_lanes = if adhoc {
        Vec::new()
    } else {
        lint_lanes_for_claim(console, i.lint_sweeps, claim, invocation, narrate)?
    };

    // Each planned cargo request carries the sweep's features projected onto
    // its packages; the metadata snapshot that takes is read at most once,
    // and only when some projection could drop a token.
    let oracle = FeatureOracle::at(i.project_root);
    // A complete claim owes every tested build's doctests, unless a
    // `[[quarantine]] category = "doctests"` entry justifies their absence:
    // the carriers its configured lanes leave missing are derived here,
    // before anything is selected, so every phase, the plan and the journal
    // see them as lanes like any other.
    let doctests_quarantined = i
        .quarantine
        .iter()
        .any(|q| q.category.as_deref() == Some("doctests"));
    let ambient_doc_metadata = claim
        .enumerates_universe()
        .then(|| workspace_doc_metadata(console, i.project_root, &[]))
        .transpose()?;
    let mut doc_facts = ambient_doc_metadata.as_deref().map(DocFacts::from_metadata);
    if let Some(ambient_facts) = &doc_facts {
        let mut lane_workspace_facts = None;
        let reserved: Vec<&str> = lint_lanes.iter().map(|l| l.label.as_str()).collect();
        let derived = derive_doctest_carriers(
            console,
            &active_sweeps,
            &reserved,
            |sweep, attempt| {
                let owes = |facts: &DocFacts| {
                    attempt
                        .runs()
                        .iter()
                        .any(|run| facts.obliges(&run.selection))
                };
                if sweep.env.is_empty() {
                    return Ok(owes(ambient_facts));
                }
                let facts = sweep_doc_facts(console, i.project_root, sweep)?;
                let required = owes(&facts);
                if !ambient_facts.any_doctestable()
                    && lane_workspace_facts.is_none()
                    && facts.any_doctestable()
                {
                    lane_workspace_facts = Some(facts);
                }
                Ok(required)
            },
            &oracle,
        )?;
        if lane_workspace_facts.is_some() {
            doc_facts = lane_workspace_facts;
        }
        if doctests_quarantined {
            // Said, not run: the quarantine's reach is part of what the run is.
            announce_quarantined_carriers(console, &derived, narrate);
        } else {
            announce_derived_carriers(console, &derived, narrate);
            active_sweeps.extend(derived);
        }
    }
    let workspace_doctests = ambient_doc_metadata.filter(|_| {
        !doctests_quarantined && doc_facts.as_ref().is_some_and(DocFacts::any_doctestable)
    });
    let sweeps = RunSweeps::new(active_sweeps, lint_lanes)?;

    announce_profile_header(console, sweeps.tested(), &profile_label, narrate);
    announce_lint_lanes(console, sweeps.lint(), narrate);
    announce_invocation_shaping(console, i.project_root, i.packages, i.extra_args, narrate);
    announce_adhoc_shaping(
        console,
        i.features,
        i.no_default_features,
        i.test_cfg,
        profile_name,
        narrate,
    )?;

    // Whether a serial lane runs doctests inline: off unless `[test] doctests
    // = true` (their separate rustdoc pass is kept out of the edit loop for
    // cost), and off under a complete claim, whose doctests run once per
    // tested build, unfiltered, in its doc carriers - an inline pass would
    // run them again under the lane's `skip`/`only`, which no audit can hold
    // to anything.
    let doctests = i.test_cfg.is_some_and(|c| c.doctests) && !claim.enumerates_universe();
    // Two answers: a lint lane's env can configure a build dir for the
    // diagnostic phases that run it, and must not reschedule preparation.
    let serial_configured = i.test_cfg.is_some_and(|c| c.serial_builds);
    let diagnostic_serial_builds =
        resolve_serial_builds(console, i.project_root, serial_configured, sweeps.linted());
    if let Some(reason) = diagnostic_serial_builds.reason() {
        narrate.detail(
            console,
            &format!("clippy and rustdoc: one cargo chain ({reason})"),
        );
    }
    let diagnostic_serial_builds = diagnostic_serial_builds.serial();
    let serial_builds =
        resolve_serial_builds(console, i.project_root, serial_configured, sweeps.tested());
    if let Some(reason) = serial_builds.reason() {
        narrate.detail(console, &format!("prepare: one cargo chain ({reason})"));
    }
    let serial_builds = serial_builds.serial();

    // A partial profile may skip phases (validated against Phase::ALL at
    // load time). Announce the omission up front - a narrowed run must
    // never look like a full one in the log.
    announce_skipped_phases(console, skip_phases, narrate);

    // The prose-only shortcut keeps conventions in the markdown edit loop.
    // Anything that shapes or demands the build waives the shortcut. A profile
    // covers `--gate` and `certifies` too: both imply one is in effect.
    let shaped = adhoc || !i.packages.is_empty() || !i.extra_args.is_empty();
    let waived = i.force_rust || shaped || profile_label.is_some();
    let prose_skips = prose_only_skips(console, i.project_root, tree, waived, narrate)?;
    let mut schedule = PhaseSchedule::new(skip_phases, &prose_skips, claim);

    // Which lanes each phase is eligible to attempt, with which packages:
    // decided once, here, and read by every phase. A structural error (package
    // mode over a selection naming no packages) fails before anything runs,
    // with no trailer; a "nothing reached" refusal is stored and reported at
    // its phase's boundary.
    let selections = CheckSelections::build(
        console,
        &sweeps,
        i.packages,
        &|phase| schedule.skips(phase),
        i.rustdoc_configured,
        i.gated,
        certifies,
        &oracle,
    )?;
    if selections.test.refusal().is_some() {
        schedule.skips[Phase::Prepare as usize] = Some(PhaseSkip::TestRefused);
    }
    // Keep the refusal for the existing boundary after the convention phases.
    let doc_only_rules =
        verify_doc_only_rules(sweeps.tested(), &selections.test, i.extra_args, claim);
    announce_package_rules(console, sweeps.linted(), &selections, narrate);
    // The host note is advisory. Lane preflight observes Cargo inputs after
    // script stages that can write them. Support and harness evidence comes
    // from the lane's own build, so probing it here would add a compile.
    announce_target_hosts(
        console,
        i.project_root,
        sweeps.tested(),
        selections.test.entries().iter(),
        |line| {
            narrate.run_msg(console, line);
        },
    );
    narrate_feature_drops(
        console,
        &[
            (sweeps.linted(), &selections.clippy),
            (sweeps.linted(), &selections.rustdoc),
            (sweeps.tested(), &selections.test),
        ],
        narrate,
    );

    Ok(CheckPlan {
        profile_label,
        certifies,
        claim,
        skip_phases,
        schedule,
        owed_scripts,
        sweeps,
        doc_only_rules,
        workspace_doctests,
        doctests,
        serial_builds,
        diagnostic_serial_builds,
        selections,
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
    let narration = narrate.into_lines();
    match planned {
        Ok(plan) => {
            console.run_msg(&format!("check plan: {}", plan_header(&plan, plan_inputs)));
            for line in narration.iter().chain(&plan_lines(&plan, plan_inputs, a)) {
                console.run_msg(&format!("  {line}"));
            }
            let doctests = match (&plan.doc_only_rules, &plan.workspace_doctests) {
                (Err(error), _) => Some(error.to_string()),
                (Ok(()), Some(metadata)) => verify_workspace_doc_carrier(
                    plan.sweeps.tested(),
                    plan.doctests,
                    metadata.members_are_all_default(),
                )
                .err()
                .map(|error| error.to_string()),
                (Ok(()), None) => None,
            };
            if let Some(error) = doctests {
                findings.push(format!("check refuses before the build phases: {error}"));
            }
        }
        Err(e) if is_stop(&e) => return Err(e),
        Err(e) => {
            console.run_msg("check plan (incomplete - planning refused):");
            for line in &narration {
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
        workspace_selector_findings(
            console,
            root,
            a.dependency_rules,
            plan_inputs.quarantine,
            policy_block,
        )
    })?;
    findings.extend(packages.into_iter().flatten());
    findings.extend(absent_allow_exact_paths(root, a.lints));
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
    let claim = match plan.certifies {
        Some(Certifies::Complete) => "certifies complete",
        Some(Certifies::Partial) => "certifies partial",
        None => "certifies nothing",
    };
    match &plan.profile_label {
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
    let tested = plan.sweeps.tested().len();
    for (k, sweep) in plan.sweeps.linted().iter().enumerate() {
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
    if let Some(mode) = sweep.effective_unification().describe() {
        parts.push(mode.to_owned());
    }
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
        Phase::Test => selection(&plan.selections.test),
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

/// Package selectors that name no workspace package: every
/// `[[dependency_rule]]` `from` and `except` the dependency-rules phase would
/// refuse, and every `[[quarantine]] package` - which, naming no member,
/// can justify no pair. Reads one `cargo metadata --no-deps`, only when some
/// selector needs it.
fn workspace_selector_findings(
    console: &ConsoleSession,
    root: &Path,
    rules: &[DependencyRule],
    quarantine: &[QuarantineEntry],
    policy_block: Option<&str>,
) -> Result<Vec<String>, DevError> {
    if rules.is_empty() && quarantine.iter().all(|q| q.package.is_none()) {
        return Ok(Vec::new());
    }
    if let Some(reason) = policy_block {
        return Err(DevError::Refused(reason.to_owned()));
    }
    let metadata = crate::cargo::metadata::load(
        console,
        root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        None,
    )?;
    let mut out = crate::dependency_rules::selector_findings(&metadata, rules);
    let members: std::collections::BTreeSet<&str> = metadata
        .packages
        .iter()
        .filter(|p| metadata.is_member(&p.id))
        .map(|p| p.name.as_str())
        .collect();
    for q in quarantine {
        if let Some(pkg) = q.package.as_deref().filter(|p| !members.contains(p)) {
            out.push(format!(
                "[[quarantine]] {} (issue {}): package {pkg:?} is not a workspace package, so the entry justifies nothing",
                q.pattern.as_deref().unwrap_or("?"),
                q.issue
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

#[cfg(test)]
mod check_plan_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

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
        let root = crate::test_scratch::scratch("check_plan", "audit_walk_failure");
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
