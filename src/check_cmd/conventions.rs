//! The convention phases' orchestration: the scans over one working-tree
//! snapshot, finding blocks, script-check failure rendering, and the
//! selector hygiene only `check --audit` reports. The scanners live in their
//! own crate modules. Cargo diagnostics live in `diagnostics.rs`.

use super::{Phase, ScriptLedger, cargo_line, fmt_wall, phase_inert, phase_ok, phase_time_left};
use crate::config::{
    DependencyRule, Diagnostics, GremlinsConfig, HeaderConfig, ManifestConfig, ScriptCheck, Stage,
    TextlintRule,
};
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::rustc_text::{self, Block, Level};
use crate::{dependency_rules, globs, gremlins, output, scope};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Planning, scanners and audit share one Git inventory. A run that waives
/// the shortcut and skips file scanners has no reason to load it.
pub(super) struct LazyTree<'a> {
    pub(super) collect: Option<&'a std::cell::RefCell<super::Scans>>,
    pub(super) reuse: Option<&'a super::Scans>,
    root: &'a Path,
    cell: std::cell::OnceCell<Result<scope::TreeSnapshot, std::sync::Arc<DevError>>>,
}

impl<'a> LazyTree<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            cell: std::cell::OnceCell::new(),
            collect: None,
            reuse: None,
        }
    }

    pub(super) fn collecting(root: &'a Path, scans: &'a std::cell::RefCell<super::Scans>) -> Self {
        Self {
            collect: Some(scans),
            ..Self::new(root)
        }
    }

    pub(super) fn get(&self, console: &ConsoleSession) -> Result<&scope::TreeSnapshot, DevError> {
        self.cell
            .get_or_init(|| {
                scope::TreeSnapshot::load(console, self.root).map_err(std::sync::Arc::new)
            })
            .as_ref()
            .map_err(DevError::from_shared)
    }
}

/// Rewrite every gremlin with a built-in replacement, before the run is
/// planned: planning, the metadata it reads and the markdown-only answer must
/// all see the repaired tree. Loads its own inventory, so the caller's first
/// snapshot is of the result. Returns how many files were rewritten, also when
/// a later file failed: those writes stand and the run has to disclose them.
pub(super) fn repair_gremlins(
    console: &ConsoleSession,
    root: &Path,
    config: Option<&GremlinsConfig>,
    clean: Option<&std::collections::HashSet<&str>>,
) -> (usize, Result<(), DevError>) {
    if config.is_some_and(|c| c.disable) {
        return (0, Ok(()));
    }
    let tree = match scope::TreeSnapshot::load(console, root) {
        Ok(tree) => tree,
        Err(error) => return (0, Err(error)),
    };
    let mut fixed = Vec::new();
    let result = gremlins::fix(&tree, config, &mut fixed, clean);
    if !fixed.is_empty() {
        let total: usize = fixed.iter().map(|f| f.count).sum();
        console.run_msg(&format!(
            "gremlins: rewrote {} across {}",
            output::count(total, "char"),
            output::count(fixed.len(), "file")
        ));
        for f in &fixed {
            console.run_msg(&format!("  {} ({})", output::path(&f.path), f.count));
        }
    }
    // A repair can touch any manifest in the scan, and a failed one can have
    // rewritten files it never reported.
    crate::cargo::metadata::forget();
    (fixed.len(), result)
}

fn scan_ok(console: &ConsoleSession, phase: Phase, files: usize, unit: &str) {
    phase_ok(console, phase.label(), Some(output::count(files, unit)));
}

/// The gremlins phase: report what [`repair_gremlins`] could not rewrite.
pub(super) fn run_gremlins(
    console: &ConsoleSession,
    lazy: &LazyTree<'_>,
    config: Option<&GremlinsConfig>,
) -> Result<(), DevError> {
    // `[gremlins] disable = true` skips the scan and the repair.
    if config.is_some_and(|c| c.disable) {
        phase_ok(
            console,
            Phase::Gremlins.label(),
            Some("disabled by config".into()),
        );
        return Ok(());
    }

    let tree = lazy.get(console)?;
    let passed = |files| scan_ok(console, Phase::Gremlins, files, "file");
    if let Some(pass) = lazy.start_scan(tree, Phase::Gremlins, None) {
        passed(pass.files);
        return Ok(());
    }
    let scan = gremlins::scan_report(tree, config)?;
    let found = scan.violations;

    if found.is_empty() {
        lazy.passed(tree, Phase::Gremlins, scan.files, None, &[]);
        passed(scan.files);
        return Ok(());
    }

    let total = found.len();
    let displayed = tree_order(found, tree, |g| g.path.as_ref());

    let report = print_gate_error(
        console,
        Phase::Gremlins,
        None,
        format_args!("{total} found"),
        |msg| {
            for g in &displayed {
                push_finding_line(msg, gremlins::format_one(g));
            }
            if scan.fixable > 0 {
                // The repair ran first, so these appeared after it.
                push_finding_line(
                    msg,
                    "hint: some have built-in replacements; rerun `brokkr check` to apply them",
                );
            }
            if scan.fixable < total {
                push_finding_line(msg, "hint: repair invalid UTF-8 and scan-only bans by hand");
            }
        },
    );
    Err(DevError::ReportedDiagnostic(report))
}

/// Order a phase's errors for display via [`scope::prioritize`]: the errors in
/// files with unstaged changes first, then the rest. Every error is displayed -
/// there is no cap. `get_path` maps an error to its file.
///
/// Cargo diagnostics describe the live tree used by the build. A script may
/// have changed it after the convention scans. Read status only when there
/// are diagnostics to order.
pub(super) fn scope_order<T>(
    console: &ConsoleSession,
    violations: Vec<T>,
    project_root: &Path,
    get_path: impl Fn(&T) -> &Path,
) -> Vec<T> {
    let unstaged = scope::unstaged_files(console, project_root);
    scope::prioritize(violations, get_path, unstaged.as_ref())
}

/// [`scope_order`] for a convention scan, reading the unstaged set the
/// snapshot already took rather than asking git again.
fn tree_order<T>(
    violations: Vec<T>,
    tree: &scope::TreeSnapshot,
    get_path: impl Fn(&T) -> &Path,
) -> Vec<T> {
    scope::prioritize(violations, get_path, tree.unstaged_files())
}

/// The `[header]` phase: required text anywhere in a selected file, with a current-year check.
/// Inert unless the project has a `[header]` section.
pub(super) fn run_header(
    console: &ConsoleSession,
    lazy: &LazyTree<'_>,
    header_cfg: Option<&HeaderConfig>,
) -> Result<(), DevError> {
    let Some(cfg) = header_cfg else {
        phase_inert(console, Phase::Header);
        return Ok(());
    };
    let expected = crate::header::expected_text(&cfg.pattern)?;

    let tree = lazy.get(console)?;
    let passed = |files| scan_ok(console, Phase::Header, files, "file");
    if let Some(pass) = lazy.start_scan(tree, Phase::Header, Some(&expected)) {
        passed(pass.files);
        return Ok(());
    }
    let scan = crate::header::scan_report(tree, cfg, &expected)?;
    let violations = scan.violations;

    if violations.is_empty() {
        lazy.passed(tree, Phase::Header, scan.files, Some(expected), &[]);
        passed(scan.files);
        return Ok(());
    }

    report_findings(
        console,
        Phase::Header,
        &tree_order(violations, tree, |v| v.file.as_path()),
        |v| crate::header::format_one(v, &expected),
    )
}

/// The `[[textlint]]` phase: declarative forbid-a-pattern line rules. Inert
/// unless the project defines `[[textlint]]` entries.
pub(super) fn run_textlint(
    console: &ConsoleSession,
    tree: &LazyTree<'_>,
    rules: &[TextlintRule],
) -> Result<(), DevError> {
    if rules.is_empty() {
        phase_inert(console, Phase::Textlint);
        return Ok(());
    }
    let snapshot = tree.get(console)?;
    if let Some(pass) = tree.start_scan(snapshot, Phase::Textlint, None) {
        return show_textlint(
            console,
            &TextlintReport {
                files: pass.files,
                rules: rules.len(),
                warnings: pass.warnings.clone(),
                findings: Vec::new(),
            },
            None,
        );
    }
    let judged = judge_textlint(console, snapshot, rules)?;
    if judged.incomplete.is_none() && judged.report.findings.is_empty() {
        tree.passed(
            snapshot,
            Phase::Textlint,
            judged.report.files,
            None,
            &judged.report.warnings,
        );
    }
    show_textlint(console, &judged.report, judged.incomplete)
}

/// Print a judgment and return its verdict.
pub(super) fn show_textlint(
    console: &ConsoleSession,
    report: &TextlintReport,
    incomplete: Option<DevError>,
) -> Result<(), DevError> {
    for warning in &report.warnings {
        console.warn(warning);
    }
    if report.findings.is_empty() {
        if let Some(error) = incomplete {
            return Err(error);
        }
        // Counts on the green line, matching `dependency rules`: "ok" alone
        // cannot distinguish a clean tree from a rule whose `paths` glob has
        // stopped matching anything (unless it sets `require_live_paths`).
        phase_ok(
            console,
            Phase::Textlint.label(),
            Some(format!(
                "{}, {}",
                output::count(report.rules, "rule"),
                output::count(report.files, "file")
            )),
        );
        return Ok(());
    }
    let reported = report_findings(console, Phase::Textlint, &report.findings, Clone::clone);
    // Print findings before returning any reason the scan could not finish.
    match incomplete {
        Some(error) => Err(error),
        None => reported,
    }
}

/// What a textlint scan says, ready to print in another process.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TextlintReport {
    pub(super) warnings: Vec<String>,
    /// Rendered and in display order.
    pub(super) findings: Vec<String>,
    pub(super) rules: usize,
    pub(super) files: usize,
}

pub(super) struct TextlintJudgment {
    pub(super) report: TextlintReport,
    /// Why the scan could not finish. The findings stand, but their absence
    /// then says nothing.
    pub(super) incomplete: Option<DevError>,
}

pub(super) fn judge_textlint(
    console: &ConsoleSession,
    tree: &scope::TreeSnapshot,
    rules: &[TextlintRule],
) -> Result<TextlintJudgment, DevError> {
    let scan = crate::textlint::scan(console, tree, rules)?;
    let mut warnings = scan.notes;
    let incomplete = match (scan.classifier_error, scan.incomplete) {
        (Some(classifier), Some(limit)) => {
            warnings.push(classifier.to_string());
            Some(limit)
        }
        (error, None) | (None, error) => error,
    };
    // Dead scope has no file to prioritize by, so it leads, in rule order.
    let findings = scan
        .dead_scope
        .iter()
        .map(crate::textlint::format_dead_scope)
        .chain(
            tree_order(scan.violations, tree, |v| v.file.as_path())
                .iter()
                .map(crate::textlint::format_one),
        )
        .collect();
    Ok(TextlintJudgment {
        report: TextlintReport {
            warnings,
            findings,
            rules: rules.len(),
            files: scan.files,
        },
        incomplete,
    })
}

/// The `[manifest]` phase: native structural `Cargo.toml` conventions. Inert
/// unless the project has a `[manifest]` section with at least one check on.
pub(super) fn run_manifest(
    console: &ConsoleSession,
    lazy: &LazyTree<'_>,
    manifest_cfg: Option<&ManifestConfig>,
) -> Result<(), DevError> {
    let Some(cfg) = manifest_cfg else {
        phase_inert(console, Phase::Manifest);
        return Ok(());
    };

    let tree = lazy.get(console)?;
    let passed = |files| scan_ok(console, Phase::Manifest, files, "manifest");
    if let Some(pass) = lazy.start_scan(tree, Phase::Manifest, None) {
        passed(pass.files);
        return Ok(());
    }
    let scan = crate::manifest::scan_report(tree, cfg)?;
    let violations = scan.violations;

    if violations.is_empty() {
        lazy.passed(tree, Phase::Manifest, scan.files, None, &[]);
        passed(scan.files);
        return Ok(());
    }

    report_findings(
        console,
        Phase::Manifest,
        &tree_order(violations, tree, |v| v.file.as_path()),
        crate::manifest::format_one,
    )
}

/// The `bench` phase: read and compile every `[bench.*]` script and resolve
/// its global names, running none of it, with `bench_scripts` set refuse
/// every `.lua` under it no bench names, and with `bench_tests` set run every
/// contract test that passes discovery and overlap checks. Inert without a
/// bench, registry or test suite. Every bench is checked, so one run names
/// every broken script.
pub(super) fn run_bench(console: &ConsoleSession, set: super::Benches<'_>) -> Result<(), DevError> {
    if !set.active() {
        phase_inert(console, Phase::Bench);
        return Ok(());
    }
    let benches = set.benches;
    let mut findings: Vec<crate::bench::ScriptFinding> = Vec::new();
    for bench in benches.values() {
        let checked = crate::bench::check_script(bench);
        if let Some(why) = checked.unchecked {
            console.warn(&why);
        }
        findings.extend(checked.findings);
    }
    // Every bench shares the one `bench_lib`: checked once. The registry
    // carries it too, so with no bench its modules, which the registry
    // excuses, are still checked.
    let libraries: std::collections::BTreeSet<&std::path::Path> = benches
        .values()
        .filter_map(|bench| bench.library.as_deref())
        .chain(
            set.registry
                .and_then(|registry| registry.library.as_deref()),
        )
        .collect();
    let mut registry_modules = None;
    for library in &libraries {
        let (modules, found) = crate::bench::check_library(library);
        findings.extend(found);
        if set
            .registry
            .and_then(|registry| registry.library.as_deref())
            == Some(*library)
        {
            registry_modules = modules;
        }
    }
    // Run through the discovery descriptors and reuse the visited paths
    // for the registry. Findings retain discovery, registry, suite order.
    let mut suite = match set.tests {
        Some(dir) => {
            let context = crate::bench::runner::contract::Context {
                benches: benches.clone(),
                composed: set.composed.cloned().unwrap_or_default(),
                project_root: set.project_root.to_path_buf(),
                library: set.library.map(std::path::Path::to_path_buf),
            };
            let mut suite = crate::bench::runner::contract::run_files(console, context, dir)?;
            findings.append(&mut suite.discovery);
            Some(suite)
        }
        None => None,
    };
    if let Some(registry) = set.registry {
        findings.extend(crate::bench::check_registry(
            registry,
            benches,
            suite.as_ref().map_or(&[], |suite| suite.paths.as_slice()),
            registry_modules.as_ref(),
        ));
    }
    if let Some(suite) = &mut suite {
        findings.append(&mut suite.execution);
    }
    if findings.is_empty() {
        let mut checked = output::count(benches.len(), "script");
        if !libraries.is_empty() {
            checked.push_str(" and bench_lib");
        }
        if set.registry.is_some() {
            checked.push_str(", every bench script under bench_scripts and none unregistered");
        }
        if let Some(suite) = &suite {
            checked.push_str(&format!(
                ", {} passed",
                output::count(suite.paths.len(), "contract-test file")
            ));
        }
        phase_ok(console, Phase::Bench.label(), Some(checked));
        return Ok(());
    }
    report_findings(console, Phase::Bench, &findings, ToString::to_string)
}

/// `[gremlins]` selector hygiene. Each `include` glob is judged against the
/// present file list, before exclusion and whether or not the built-in extension
/// list already covers its matches, like the other shared selectors. Each
/// `exclude` entry is judged against the candidate set (built-in extensions
/// plus `include`, before exclusion), so an exclusion covering only an included
/// file is live.
pub(super) fn gremlins_scope(files: &[PathBuf], config: &GremlinsConfig) -> Vec<String> {
    let mut out = globs::unmatched(
        config.include.iter().map(String::as_str),
        &config.include_set,
        files.iter().map(PathBuf::as_path),
        "[gremlins].include",
    );
    if config.exclude.is_empty() {
        return out;
    }
    let candidates: Vec<&Path> = files
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| gremlins::is_candidate(path, Some(config)))
        .collect();
    for entry in &config.exclude {
        if let Some(reason) = GremlinsConfig::exclusion_issue(entry) {
            out.push(format!(
                "[gremlins].exclude entry {entry:?} {reason} and cannot match a Git path. \
                 Use a project-relative directory such as vendor"
            ));
        } else if !candidates
            .iter()
            .any(|path| GremlinsConfig::matches_exclusion(entry, path))
        {
            out.push(format!(
                "[gremlins].exclude entry {entry:?} matches no scannable present path"
            ));
        }
    }
    if !candidates.is_empty() && candidates.iter().all(|path| config.is_excluded(path)) {
        out.push("[gremlins].exclude removes every scannable present path".to_owned());
    }
    out
}

pub(super) fn header_scope(files: &[PathBuf], selection: &globs::Selection<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let (had_candidates, included) = selection.audit(files, &mut out);
    if had_candidates && included.is_empty() {
        out.push("[header].exempt excuses every file [header].paths selects".to_owned());
    }
    out
}

/// A rule's dead scope, worded as the other selectors' findings are. A
/// finding the textlint phase also fails on, because the rule sets
/// `require_live_paths`, says so; whether that phase runs is the plan's to
/// say.
pub(super) fn textlint_scope(s: &crate::textlint::Selection, out: &mut Vec<String>) {
    const ENFORCED: &str = " (fails textlint when run: require_live_paths)";
    let enforced = if s.enforced { ENFORCED } else { "" };
    let paths_field = format!("[[textlint]] {:?} paths", s.rule);
    for glob in &s.dead_paths {
        out.push(format!(
            "{}{enforced}",
            globs::unmatched_finding(&paths_field, glob)
        ));
    }
    let exclude_field = format!("[[textlint]] {:?} exclude", s.rule);
    for glob in &s.dead_excludes {
        out.push(globs::unmatched_finding(&exclude_field, glob));
    }
    if s.excuses_everything() {
        out.push(format!(
            "[[textlint]] {:?}: exclude excuses every file paths selects{enforced}",
            s.rule
        ));
    }
}

pub(super) fn manifest_scope(
    files: &[PathBuf],
    selectors: &crate::manifest::Selectors<'_>,
) -> Vec<String> {
    let mut out = Vec::new();
    let (_, included) = selectors.selection.audit(files, &mut out);
    if included.is_empty() {
        out.push("[manifest] paths and exclude leave no manifest to scan".to_owned());
    }
    out.extend(selectors.shape_exclude.unmatched(included));
    out
}

/// Emit one gate failure through the console and run log in one write to the
/// renderer. Each producer keeps the evidence it understands, including typed
/// file locations where available and already bounded subprocess captures.
/// There is no second line cap here: finding lines form the failure report.
pub(super) fn print_gate_error(
    console: &ConsoleSession,
    phase: Phase,
    entry: Option<&str>,
    summary: impl Display,
    append: impl FnOnce(&mut String),
) -> output::ErrorReport {
    let label = phase.label();
    let mut msg = match entry {
        Some(entry) => format!("{label} {entry}: {summary}\n"),
        None => format!("{label}: {summary}\n"),
    };
    append(&mut msg);
    msg.truncate(msg.trim_end().len());
    console.report_error(msg)
}

fn push_finding_line(msg: &mut String, line: impl Display) {
    msg.push_str("  ");
    msg.push_str(&line.to_string());
    msg.push('\n');
}

/// The common counted failure for convention scans.
fn report_findings<T>(
    console: &ConsoleSession,
    phase: Phase,
    findings: &[T],
    render: impl Fn(&T) -> String,
) -> Result<(), DevError> {
    let count = output::count(findings.len(), "violation");
    let report = print_gate_error(console, phase, None, count, |msg| {
        for finding in findings {
            push_finding_line(msg, render(finding));
        }
    });
    Err(DevError::ReportedDiagnostic(report))
}

brokkr_policy::declare! {
    pub(crate) CONVENTIONS_POLICIES in "src/check_cmd/conventions.rs" {
        /// How much of the phase ceiling a script-check entry leaves unspent: room for
        /// the kill, the drain and the failure report before the phase watchdog would
        /// fire on top of it.
        const SCRIPT_CHECK_MARGIN: Seconds = 10;
        "Serial script ceiling margin";
        const MIN_SCRIPT_CHECK_BUDGET: Seconds = 1;
        "Serial script deadline floor";
    }
}

/// Launch one entry under the policy for its stage and invocation.
pub(super) fn run_script_entry(
    console: &ConsoleSession,
    check: &ScriptCheck,
    project_root: &Path,
) -> Result<crate::script_check::Run, DevError> {
    let _script = crate::recording::detail("script", || {
        serde_json::json!({
            "label": crate::recording::label(&check.name), "stage": format!("{:?}", check.stage),
            "may_write": check.may_write(), "runs_unlocked": check.runs_unlocked()
        })
    });
    let ceiling = Phase::ScriptCheck.ceiling();
    let budget = if check.stage == Stage::Background {
        // Background peers can depend on starting together. Each has a wall
        // clock from its own launch, independent of the foreground stage.
        ceiling
    } else {
        match phase_time_left() {
            // The active watchdog owns the end of the phase. With a second
            // or less, there is no reporting window for a child-local kill.
            Some(left) if left <= MIN_SCRIPT_CHECK_BUDGET => Duration::MAX,
            Some(left) => left
                .saturating_sub(SCRIPT_CHECK_MARGIN)
                .max(MIN_SCRIPT_CHECK_BUDGET),
            // The named check has no phase clock and starts afresh per entry.
            None => ceiling.saturating_sub(SCRIPT_CHECK_MARGIN),
        }
    };
    crate::script_check::run_one(console, check, project_root, budget)
}

/// The `[[script_check]]` phase for one [`Stage`]: run the configured commands
/// that named this stage and assert each one's output matches its sentinel.
/// Inert when no entry sits at this stage. Every check runs (failures are
/// collected, not fail-fast) so one `brokkr check` surfaces all broken gates at
/// once. The shell must exit normally and its selected output must match.
/// A spawn failure is a hard error. An entry the kernel would not let brokkr
/// restrict goes to `ledger` and doesn't fail the stage. See
/// [`crate::script_check`].
pub(super) fn run_script_checks(
    console: &ConsoleSession,
    project_root: &Path,
    checks: &[ScriptCheck],
    stage: Stage,
    ledger: &ScriptLedger,
) -> Result<(), DevError> {
    let checks: Vec<&ScriptCheck> = checks.iter().filter(|c| c.stage == stage).collect();
    if checks.is_empty() {
        phase_inert(console, Phase::ScriptCheck);
        return Ok(());
    }

    let mut ran = 0;
    let mut failures: Vec<(&ScriptCheck, crate::script_check::Outcome)> = Vec::new();
    for check in checks {
        let outcome = {
            let _timer = super::runtime_budget::measure(
                super::runtime_budget::Work::Script,
                Phase::ScriptCheck,
                &check.name,
            );
            run_script_entry(console, check, project_root)
        };
        // Whatever its result, the command may have written a manifest.
        crate::cargo::metadata::forget();
        let Some(outcome) = ledger.observe(console, check, outcome?) else {
            continue;
        };
        ran += 1;
        // Printed as each entry finishes, so a later entry's spawn error or
        // the phase watchdog cannot swallow a disclosure already earned.
        print_script_notes(console, check, &outcome);
        if !outcome.passed {
            failures.push((check, outcome));
        }
    }
    if ran == 0 {
        // Each said so itself, and `ok (0 checks)` would read as a pass.
        return Ok(());
    }
    report_script_stage(console, ran, &failures, "check")
}

/// Print a passing entry's `note` lines, one `script-check: NAME: LINE` each.
/// A no-op for an entry without notes. Notes are the script's own disclosure;
/// they never change the verdict, and their absence certifies nothing.
pub(super) fn print_script_notes(
    console: &ConsoleSession,
    check: &ScriptCheck,
    outcome: &crate::script_check::Outcome,
) {
    for line in script_notes(check, outcome) {
        console.run_msg(&line);
    }
}

fn script_notes<'a>(
    check: &'a ScriptCheck,
    outcome: &'a crate::script_check::Outcome,
) -> impl Iterator<Item = String> + 'a {
    outcome
        .notes
        .iter()
        .map(|line| format!("script-check: {}: {line}", check.name))
}

/// What a selection's script checks say, ready to print in another process.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScriptReport {
    /// How many entries ran to the end.
    pub(super) total: usize,
    pub(super) notes: Vec<String>,
    /// Each failed entry, rendered, in config order.
    pub(super) failures: Vec<String>,
    /// The line about entries that ran under the fallback, if any did.
    pub(super) fallback: Option<String>,
}

impl ScriptReport {
    pub(super) fn add(&mut self, check: &ScriptCheck, outcome: &crate::script_check::Outcome) {
        self.total += 1;
        self.notes.extend(script_notes(check, outcome));
        if !outcome.passed {
            self.failures.push(render_script_failure(check, outcome));
        }
    }
}

/// Print a report and return its verdict.
pub(super) fn show_scripts(
    console: &ConsoleSession,
    report: &ScriptReport,
) -> Result<(), DevError> {
    for note in &report.notes {
        console.run_msg(note);
    }
    if let Some(line) = &report.fallback {
        console.run_msg(line);
    }
    show_script_stage(console, report.total, &report.failures, "check")
}

/// Report one script-check stage from its failures: the stage's one green
/// line, or the failure block. `noun` names what was counted (`check`,
/// `background check`).
pub(super) fn report_script_stage(
    console: &ConsoleSession,
    total: usize,
    failures: &[(&ScriptCheck, crate::script_check::Outcome)],
    noun: &str,
) -> Result<(), DevError> {
    let failures: Vec<String> = failures
        .iter()
        .map(|(check, outcome)| render_script_failure(check, outcome))
        .collect();
    show_script_stage(console, total, &failures, noun)
}

fn show_script_stage(
    console: &ConsoleSession,
    total: usize,
    failures: &[String],
    noun: &str,
) -> Result<(), DevError> {
    // One line for the stage, not one per check: a passing gate's name carries
    // no information a reader can act on, and a project with twenty of them
    // buried the rest of the run under a wall of `ok`. The count is what makes
    // the line falsifiable - it says which corpus passed, so a stage that
    // silently stopped running its checks is visible as a shrinking number.
    // Failures are unaffected; each one still prints its captured output below.
    if failures.is_empty() {
        phase_ok(
            console,
            Phase::ScriptCheck.label(),
            Some(output::count(total, noun)),
        );
        return Ok(());
    }
    if failures.len() < total {
        console.run_msg(&format!(
            "script-check: {} of {total} ok",
            total - failures.len()
        ));
    }

    let report = print_gate_error(
        console,
        Phase::ScriptCheck,
        None,
        format_args!("{} failed", failures.len()),
        |msg| msg.extend(failures.iter().map(String::as_str)),
    );

    Err(DevError::ReportedDiagnostic(report))
}

fn render_script_failure(check: &ScriptCheck, outcome: &crate::script_check::Outcome) -> String {
    let mut msg = String::new();
    let reason = script_failure_reason(check, outcome);
    push_finding_line(&mut msg, format_args!("{}: {reason}", check.name));
    append_script_failure(&mut msg, check, outcome);
    if outcome.fallback {
        msg.push_str(
            "    (ran under Landlock and a system call filter, since the kernel allows no \
             read-only mount view here; a file it may not write fails with `Permission denied`)\n",
        );
    } else if !check.may_write() {
        // Always, since a script can word the error its own way.
        msg.push_str(
            "    (ran with a read-only file system; if it has to write, set \
             `writes = true` on the entry)\n",
        );
    }
    msg
}

fn script_failure_reason(check: &ScriptCheck, outcome: &crate::script_check::Outcome) -> String {
    // A numeric exit is eligible to pass under the script-check contract.
    // The sentinel and capture state supply the reason for a failed match.
    let stream = stream_label(check.stream);
    match (outcome.timed_out, outcome.signal) {
        (Some(deadline), _) => format!(
            "killed after {} (its script_check budget), output so far:",
            fmt_wall(deadline)
        ),
        (None, Some(signal)) => format!("shell killed by signal {signal}, output so far:"),
        (None, None) if outcome.selected_drain_failed(check.stream) => {
            "selected output capture incomplete, output so far:".to_owned()
        }
        (None, None) if outcome.selected_truncated(check.stream) => format!(
            "{stream} exceeded the capture limit, so the match cannot be proven; retained prefix:"
        ),
        (None, None) => format!("{stream} did not match {:?}", check.expect),
    }
}

/// Render one failing script-check's captured output.
///
/// The captured stream is the diagnostic here. Brokkr never saw the command's
/// internals, only what it printed. The rendering selects a useful view and
/// redacts recognized credentials and the current home path; matching still
/// uses the original bytes. Two paths:
///
/// - `diagnostics = "rustc"` with at least one error block: the error
///   blocks alone, with a trailer counting the warning blocks withheld.
///   Measured on the consuming config (a `cargo doc --workspace` gate): 27 denied
///   `broken-intra-doc-links` errors against several hundred
///   `private-intra-doc-links` warnings from every other crate - a 1:20
///   signal-to-noise ratio, with the signal uniformly at `error`. Printing the
///   failing level alone fit it in a third of a screen.
/// - Everything else: both streams with recognized credentials and the
///   current home path redacted for display.
///
/// A `rustc` entry with no error block falls through to the opaque view rather
/// than printing an empty section: a gate can fail because its sentinel never
/// appeared at all (the command died, or was stubbed), and that failure's
/// evidence is the output, not a diagnostic level that isn't there.
///
/// Nothing here is capped by line count. The only narrowing is by diagnostic
/// level, which is a claim about what the reader needs; a line budget was a
/// claim about how much they could stand, and it hid the one error that
/// mattered as readily as the noise around it.
fn append_script_failure(
    msg: &mut String,
    check: &ScriptCheck,
    outcome: &crate::script_check::Outcome,
) {
    let mut rendered_rustc = false;
    if check.diagnostics == Diagnostics::Rustc {
        let stdout = String::from_utf8_lossy(&outcome.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&outcome.stderr).into_owned();
        let streams = [
            ("stdout", rustc_text::rustc_blocks(&stdout)),
            ("stderr", rustc_text::rustc_blocks(&stderr)),
        ];
        rendered_rustc = append_rustc_errors(msg, &streams);
    }
    for (stream, bytes, truncated, issue) in [
        (
            "stdout",
            &outcome.stdout,
            outcome.stdout_truncated,
            outcome.stdout_drain_issue,
        ),
        (
            "stderr",
            &outcome.stderr,
            outcome.stderr_truncated,
            outcome.stderr_drain_issue,
        ),
    ] {
        if !rendered_rustc {
            append_captured_stream(msg, stream, bytes);
        }
        if truncated {
            msg.push_str(&format!("    ({stream} truncated at the capture limit)\n"));
        }
        if let Some(issue) = issue {
            msg.push_str(&format!("    ({stream}: {})\n", issue.description()));
        }
    }
}

/// Append every error block of a rustc-shaped failure, then one trailer
/// counting the warning blocks that were not printed.
///
/// The trailer exists because the omission is a choice brokkr made, not one the
/// command made: a reader who sees only errors must be told the warnings were
/// there, or a `warning:`-shaped cause reads as absent rather than withheld.
fn append_rustc_errors(msg: &mut String, streams: &[(&str, Vec<Block>)]) -> bool {
    let mut rendered = false;
    let mut warnings = 0usize;
    for (label, blocks) in streams {
        let errors: Vec<&Block> = blocks.iter().filter(|b| b.level == Level::Error).collect();
        warnings += blocks.iter().filter(|b| b.level == Level::Warning).count();
        if errors.is_empty() {
            continue;
        }
        rendered = true;
        msg.push_str(&format!("    --- {label} (errors) ---\n"));
        for block in errors {
            let text = crate::history::redact_secret_text(&block.text);
            for line in text.lines() {
                msg.push_str("    ");
                msg.push_str(line);
                msg.push('\n');
            }
        }
    }

    if rendered && warnings > 0 {
        msg.push_str(&format!(
            "    {} not shown\n",
            output::count(warnings, "warning")
        ));
    }
    rendered
}

/// The stream(s) a script-check matched against, for its failure line.
fn stream_label(stream: crate::config::Stream) -> &'static str {
    match stream {
        crate::config::Stream::Stdout => "stdout",
        crate::config::Stream::Stderr => "stderr",
        crate::config::Stream::Both => "stdout+stderr",
    }
}

/// Append a labelled, indented block of a script-check's captured stream to the
/// failure message. A no-op for an empty stream.
///
/// An opaque check's verdict is typically its LAST line (that is what
/// `last-line` matches), while a command's fatal error is typically near its
/// first. Keep every captured line and redact likely credentials and the
/// current home path only while rendering; matching already used the original
/// output.
fn append_captured_stream(msg: &mut String, label: &str, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(bytes);
    let text = crate::history::redact_secret_text(&text);
    msg.push_str(&format!("    --- {label} ---\n"));
    for line in text.lines() {
        msg.push_str("    ");
        msg.push_str(line);
        msg.push('\n');
    }
}

pub(super) fn run_dependency_rules(
    console: &ConsoleSession,
    project_root: &Path,
    rules: &[DependencyRule],
    sweeps: (&[crate::config::CheckEntry], &[crate::config::LintSweep]),
    test: Option<&crate::config::TestConfig>,
    commands: bool,
    // Where to leave the plan of every configured sweep. Without it, nothing
    // that has cargo resolve a graph is judged.
    plans: Option<&std::cell::OnceCell<Vec<super::sweep_plans::EntryPlans>>>,
) -> Result<(), DevError> {
    let resolve = plans.is_some();
    let planner = super::sweep_plans::Planner {
        project_root,
        checks: sweeps.0,
        lint_sweeps: sweeps.1,
        commands,
        phase: Phase::DependencyRules,
    };
    let claims = super::feature_claims::count(&planner);
    let resolves = if resolve { planner.count() } else { 0 };
    refuse_interchangeable_members(console, project_root, sweeps, test, rules)?;
    if rules.is_empty() && claims == 0 && resolves == 0 {
        phase_inert(console, Phase::DependencyRules);
        return Ok(());
    }
    let mut unmet = Vec::new();
    if let Some(cell) = plans {
        let oracle = crate::build_purpose::features::FeatureOracle::at(project_root);
        let (planned, refused) = planner.plan_all(console, &oracle)?;
        unmet = super::feature_claims::judge(console, &planner, &planned, &oracle)?;
        unmet.extend(refused);
        cell.set(planned).ok();
    }
    let scopes = dependency_rules::SweepScopes::new(sweeps.0, sweeps.1);

    // The displayed argv is the query's own construction, so it cannot drift
    // from the loader. The loader memoizes per invocation, so the line names
    // the query the phase reads, which another phase may already have run.
    cargo_line(
        console,
        commands,
        &format!(
            "{} # dependency rules",
            crate::cargo::metadata::Query::workspace().command_line(project_root, &[])
        ),
    );
    let mut report = dependency_rules::check(console, project_root, rules, &scopes, resolve)?;
    let resolved = super::dependency_graphs::judge(
        console,
        &super::dependency_graphs::Inputs {
            project_root,
            rules,
            checks: sweeps.0,
            lint_sweeps: sweeps.1,
            commands,
        },
        &report.resolved,
    )?;
    // Both halves can refuse; the first decides the error, and the other is
    // said rather than lost.
    match (&report.refusal, resolved.refusal) {
        (None, refusal) => report.refusal = refusal,
        (Some(_), Some(also)) => console.error(&also.to_string()),
        (Some(_), None) => {}
    }
    let findings: Vec<String> = report
        .violations
        .iter()
        .map(dependency_rules::format_violation)
        .chain(
            resolved
                .violations
                .iter()
                .map(dependency_rules::format_resolved_violation),
        )
        .chain(unmet)
        .collect();

    if findings.is_empty() && report.refusal.is_none() {
        let mut counts = format!(
            "{}, {}",
            output::count(report.rules, "rule"),
            output::count(report.checked_packages, "checked workspace package"),
        );
        if !report.resolved.is_empty() {
            counts.push_str(&format!(
                ", {} resolved",
                output::count(report.resolved.len(), "rule")
            ));
        }
        if resolves > 0 {
            counts.push_str(&format!(", {}", output::count(resolves, "planned sweep")));
        }
        if claims > 0 {
            counts.push_str(&format!(", {}", super::feature_claims::counted(claims)));
        }
        phase_ok(console, Phase::DependencyRules.label(), Some(counts));
        return Ok(());
    }

    // Violations from rules whose selectors resolved are shown even when
    // another rule refused; the refusal decides the error.
    let findings = if findings.is_empty() {
        Ok(())
    } else {
        report_findings(console, Phase::DependencyRules, &findings, String::clone)
    };
    match report.refusal {
        Some(error) => Err(error),
        None => findings,
    }
}

/// What config load can't see: two sweeps that name the same packages, one of
/// them by a spec or a glob.
fn refuse_interchangeable_members(
    console: &ConsoleSession,
    project_root: &Path,
    (checks, lints): (&[crate::config::CheckEntry], &[crate::config::LintSweep]),
    test: Option<&crate::config::TestConfig>,
    rules: &[DependencyRule],
) -> Result<(), DevError> {
    use crate::cargo::packages::{WorkspaceMembers, is_plain_name};

    let named = checks.iter().flat_map(|entry| {
        let lists = [
            &entry.packages,
            &entry.test_exclude_packages,
            &entry.build_packages,
        ];
        lists.into_iter().flatten()
    });
    let mut operands = named.chain(lints.iter().flat_map(|entry| &entry.packages));
    if operands.all(|operand| is_plain_name(operand)) {
        return Ok(());
    }
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        &[],
        Some(Phase::DependencyRules),
    )?;
    let members = WorkspaceMembers::of(&metadata);
    crate::config::check::refuse_interchangeable(checks, lints, test, rules, &|operands| {
        members.expand(operands)
    })
}

/// The `publish_cycle` phase: refuse a dependency cycle among publishable
/// workspace members.
///
/// Unlike its neighbours this phase needs no config to arm it. There is
/// nothing to declare - a publication cycle is derivable from the
/// manifests alone, is never intentional, and is invisible to every other
/// phase, since `cargo build`, clippy and the test lanes all resolve the
/// workspace at once and are perfectly happy with one. It surfaces at
/// release time instead, which is precisely why it belongs in the cheap
/// always-on tier rather than in a command someone has to remember to run.
///
/// Ignores the CLI `-p` scope deliberately: publication order is a
/// property of the whole workspace, and a cycle that a narrowed run hid
/// would be a cycle that lands on master. `cargo metadata --no-deps` is
/// the one subprocess, and it is cheap.
///
/// The analysis is `deps`' - literally the same `publish_cycle::run` - so
/// `brokkr check` and `brokkr deps` can never disagree about a tree.
pub(super) fn run_publish_cycle(
    console: &ConsoleSession,
    project_root: &Path,
    commands: bool,
) -> Result<(), DevError> {
    // See `run_dependency_rules`: the argv comes from the query itself.
    cargo_line(
        console,
        commands,
        &format!(
            "{} # publish cycle",
            crate::cargo::metadata::Query::workspace().command_line(project_root, &[])
        ),
    );
    let cycles = crate::deps::publication_cycles(console, project_root)?;

    if cycles.is_empty() {
        phase_ok(console, Phase::PublishCycle.label(), None);
        return Ok(());
    }

    let count = output::count(cycles.len(), "cargo publication cycle");
    let report = print_gate_error(console, Phase::PublishCycle, None, count, |msg| {
        for cycle in &cycles {
            for line in crate::deps::publish_cycle_lines(cycle) {
                push_finding_line(msg, line);
            }
        }
        // The analysis reports witnesses. Its caveat and the command for
        // investigating the full dependency picture belong with the witnesses.
        push_finding_line(msg, crate::deps::PUBLISH_CYCLE_CAVEAT);
        push_finding_line(
            msg,
            "`brokkr deps` reports these alongside the rest of the dependency picture",
        );
    });

    Err(DevError::ReportedDiagnostic(report))
}

#[cfg(test)]
mod script_failure_render_tests {
    use super::append_script_failure;
    use crate::config::{Diagnostics, MatchMode, ScriptCheck, Stage, Stream};
    use crate::script_check::Outcome;

    fn check(diagnostics: Diagnostics) -> ScriptCheck {
        ScriptCheck {
            name: "rustdoc-links".into(),
            command: "cargo doc --no-deps --workspace".into(),
            expect: "Generated".into(),
            match_mode: MatchMode::Contains,
            stream: Stream::Both,
            stage: Stage::PreTest,
            diagnostics,
            when: crate::config::Cadence::Always,
            note: None,
            writes: false,
            needs_lock: None,
        }
    }

    fn outcome(stdout: &str, stderr: &str) -> Outcome {
        Outcome {
            fallback: false,
            passed: false,
            notes: Vec::new(),
            timed_out: None,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            stdout_truncated: false,
            stderr_truncated: false,
            signal: None,
            stdout_drain_issue: None,
            stderr_drain_issue: None,
        }
    }

    #[test]
    fn a_truncated_stream_is_marked() {
        let mut msg = String::new();
        let mut truncated = outcome("partial\n", "");
        truncated.stdout_truncated = true;
        append_script_failure(&mut msg, &check(Diagnostics::Opaque), &truncated);
        assert!(msg.contains("partial"));
        assert!(msg.contains("stdout truncated at the capture limit"));
    }

    #[test]
    fn rustc_view_marks_incomplete_capture_on_both_streams() {
        let mut msg = String::new();
        let mut partial = outcome("", &noisy());
        partial.stdout_truncated = true;
        partial.stderr_truncated = true;
        partial.stderr_drain_issue = Some(crate::output::child::DrainIssue::ReadFailed);
        append_script_failure(&mut msg, &check(Diagnostics::Rustc), &partial);
        assert!(msg.contains("stdout truncated at the capture limit"));
        assert!(msg.contains("stderr truncated at the capture limit"));
        assert!(msg.contains("stderr: pipe read or poll failed"));
        assert!(msg.contains("unused imports"));
        assert!(!msg.contains("public documentation"));
    }

    /// The shape of the reported case: a few errors buried in warnings.
    fn noisy() -> String {
        let mut s = String::new();
        for i in 0..40 {
            s.push_str(&format!(
                "warning: public documentation for `T{i}` links to private item `P{i}`\n  --> crates/a/src/lib.rs:{i}:5\n   = note: this link resolves only for private docs\n"
            ));
        }
        s.push_str("error: unused imports: `Mutex` and `cell::RefCell`\n  --> crates/daemon/src/worker_handle/binary.rs:10:5\n");
        s.push_str(
            "error[E0432]: unresolved import `crate::nope`\n  --> crates/a/src/lib.rs:1:5\n",
        );
        s
    }

    #[test]
    fn rustc_shows_errors_and_counts_the_hidden_warnings() {
        let mut msg = String::new();
        append_script_failure(&mut msg, &check(Diagnostics::Rustc), &outcome("", &noisy()));
        // Both errors, with their continuation lines.
        assert!(msg.contains("error: unused imports"));
        assert!(msg.contains("binary.rs:10:5"));
        assert!(msg.contains("error[E0432]"));
        // No warning body survives - that is the whole point.
        assert!(!msg.contains("links to private item"));
        assert!(msg.contains("40 warnings not shown"));
        // Only the failing stream gets a section; the empty one is skipped.
        assert!(msg.contains("--- stderr (errors) ---"));
        assert!(!msg.contains("stdout"));
    }

    /// Every error block prints, however many there are, and across both
    /// streams: the narrowing is by level, never by count.
    #[test]
    fn every_error_block_prints_across_both_streams() {
        let mut msg = String::new();
        append_script_failure(
            &mut msg,
            &check(Diagnostics::Rustc),
            &outcome("error: from stdout\n", "error: from stderr\n"),
        );
        assert!(msg.contains("from stdout"));
        assert!(msg.contains("from stderr"));
        assert!(!msg.contains("not shown"));
    }

    #[test]
    fn script_headers_count_even_when_they_resemble_cargo_status() {
        for prefix in ["", "error: first failure\n"] {
            let mut msg = String::new();
            let body = format!("{prefix}error: could not compile helper\n  additional context\n");
            append_script_failure(
                &mut msg,
                &check(Diagnostics::Rustc),
                &outcome(
                    &body,
                    "warning: 2 warnings emitted\nwarning: build failed\n",
                ),
            );
            assert!(msg.contains("--- stdout (errors) ---"));
            assert!(msg.contains("error: could not compile helper\n      additional context"));
            assert!(msg.contains("2 warnings not shown"));
        }
    }

    #[test]
    fn rustc_without_an_error_block_falls_back_to_the_opaque_view() {
        // A sentinel that never appeared because the command died early: the
        // evidence is the output, not a level that isn't there.
        let mut msg = String::new();
        append_script_failure(
            &mut msg,
            &check(Diagnostics::Rustc),
            &outcome("", "warning: something\nthe tool was killed\n"),
        );
        assert!(msg.contains("--- stderr ---"));
        assert!(msg.contains("the tool was killed"));
        assert!(msg.contains("warning: something"));
    }

    /// An opaque check's captured stream prints whole - the fatal error near
    /// the first line and the verdict on the last are both the evidence.
    #[test]
    fn opaque_prints_the_whole_stream() {
        let body: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let mut msg = String::new();
        append_script_failure(&mut msg, &check(Diagnostics::Opaque), &outcome(&body, ""));
        assert!(msg.contains("line 0"));
        assert!(msg.contains("line 50"));
        assert!(msg.contains("line 99"));
        assert!(!msg.contains("hidden"));
    }

    #[test]
    fn opaque_keeps_a_short_stream_intact() {
        let mut msg = String::new();
        append_script_failure(
            &mut msg,
            &check(Diagnostics::Opaque),
            &outcome("a\nb\nc\n", ""),
        );
        assert!(!msg.contains("hidden"));
        for line in ["a", "b", "c"] {
            assert!(msg.contains(line));
        }
    }
}

#[cfg(test)]
mod gremlins_scope_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn config(include: &[&str], exclude: &[&str]) -> GremlinsConfig {
        let include: Vec<String> = include.iter().map(|s| (*s).to_owned()).collect();
        GremlinsConfig {
            include_set: globs::build_set(&include, "[gremlins].include").unwrap(),
            include,
            exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn findings(files: &[&str], cfg: &GremlinsConfig) -> Vec<String> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        gremlins_scope(&files, cfg)
    }

    #[test]
    fn the_scan_after_a_repair_reports_only_what_has_no_replacement() {
        let console = &ConsoleSession::new();
        let root = scope::test_git_tree(console, "gremlins", "repair_then_scan");
        let path = root.join("Cargo.toml");
        std::fs::write(&path, "# a \u{2014} b\n").unwrap();
        let (files, result) = repair_gremlins(console, &root, None, None);
        result.unwrap();
        assert_eq!(files, 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# a - b\n");
        run_gremlins(console, &LazyTree::new(&root), None).unwrap();

        std::fs::write(root.join("legacy.md"), b"caf\xe9\n").unwrap();
        let (files, result) = repair_gremlins(console, &root, None, None);
        result.unwrap();
        assert_eq!(files, 0);
        assert!(run_gremlins(console, &LazyTree::new(&root), None).is_err());
    }

    #[test]
    fn a_disabled_or_excluded_file_is_never_rewritten() {
        let console = &ConsoleSession::new();
        let root = scope::test_git_tree(console, "gremlins", "repair_opt_out");
        let path = root.join("page.md");
        std::fs::write(&path, "a \u{2014} b\n").unwrap();
        let disabled = GremlinsConfig {
            disable: true,
            ..Default::default()
        };
        // An exclusion names a single file as well as a directory.
        for cfg in [disabled, config(&[], &["page.md"])] {
            let (files, result) = repair_gremlins(console, &root, Some(&cfg), None);
            result.unwrap();
            assert_eq!(files, 0);
            run_gremlins(console, &LazyTree::new(&root), Some(&cfg)).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a \u{2014} b\n");
    }

    #[test]
    fn an_include_glob_matching_nothing_is_reported() {
        let out = findings(
            &["src/lib.rs", "LICENSE"],
            &config(&["LICENSE", "COPYING"], &[]),
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("[gremlins].include"));
        assert!(out[0].contains("COPYING"));
    }

    #[test]
    fn an_include_match_counts_before_exclusion_and_extensions() {
        // An excluded match and a match the extension list already scans both
        // keep the glob live.
        let out = findings(
            &["src/lib.rs", "vendor/LICENSE", "README.md"],
            &config(&["vendor/LICENSE", "*.md"], &["vendor"]),
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn an_exclude_covering_only_an_included_file_is_live() {
        let out = findings(
            &["src/lib.rs", "legal/LICENSE"],
            &config(&["legal/*"], &["legal"]),
        );
        assert!(out.is_empty(), "{out:?}");
        // Without the include the same exclusion matches nothing scannable.
        let out = findings(&["src/lib.rs", "legal/LICENSE"], &config(&[], &["legal"]));
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("matches no scannable present path"));
    }

    #[test]
    fn ineffective_components_have_one_specific_finding_each() {
        let cfg = config(&[], &["./vendor", "other/../vendor", "src/./nested"]);
        let out = findings(&["vendor/a.rs", "src/nested/b.rs"], &cfg);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[0].contains("starts with ./"));
        assert!(out[1].contains("contains .."));
        assert!(!cfg.is_excluded(Path::new("vendor/a.rs")));
        assert!(cfg.is_excluded(Path::new("src/nested/b.rs")));
    }

    #[test]
    fn directory_prefix_audit_counts_exact_paths_and_skips_prefix_siblings() {
        let cfg = config(&["LICENSE"], &["LICENSE/", "src/"]);
        let out = findings(&["LICENSE", "src-other/lib.rs"], &cfg);
        assert_eq!(
            out,
            ["[gremlins].exclude entry \"src/\" matches no scannable present path"]
        );
    }

    #[test]
    fn removes_every_needs_a_candidate_to_remove() {
        // No candidate at all: only the dead-entry finding, not a claim that
        // the exclusion removed everything.
        let out = findings(&["Cargo.lock"], &config(&[], &["vendor"]));
        assert_eq!(out.len(), 1, "{out:?}");
        let out = findings(&["vendor/a.rs"], &config(&[], &["vendor"]));
        assert_eq!(
            out,
            vec!["[gremlins].exclude removes every scannable present path".to_owned()]
        );
    }
}

#[cfg(test)]
mod manifest_scope_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn default_manifest_scope_and_shape_exclusions_use_the_runtime_selection() {
        let cfg = ManifestConfig {
            exclude: vec!["vendor/**".into()],
            shape_exclude: vec!["crates/**".into(), "vendor/**".into()],
            ..Default::default()
        };
        let files = [
            "Cargo.toml",
            "crates/lib/Cargo.toml",
            "vendor/Cargo.toml",
            "crates/lib/example.toml",
        ]
        .map(PathBuf::from);
        let selectors = crate::manifest::selectors(&cfg).unwrap();
        assert!(selectors.selection.selects(&files[0]));
        assert!(selectors.selection.selects(&files[1]));
        assert!(!selectors.selection.selects(&files[2]));
        assert!(!selectors.selection.selects(&files[3]));
        assert!(selectors.shape_exclude.matches(&files[1]));

        let findings = manifest_scope(&files, &selectors);
        assert_eq!(
            findings,
            [globs::unmatched_finding(
                "[manifest] shape_exclude",
                "vendor/**"
            )]
        );
    }
}

#[cfg(test)]
mod scope_order_tests {
    use super::*;
    use std::path::PathBuf;

    /// Every error is displayed, even where git cannot be asked and so
    /// nothing can be moved to the front.
    #[test]
    fn everything_is_displayed_without_git() {
        let console = &crate::output::ConsoleSession::new();
        let violations = vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")];
        // A test-owned directory: whatever git can or cannot say about it,
        // ordering never drops an error.
        let root = crate::test_scratch::SCRATCH.dir("check_cmd_conventions", "not_a_repo");
        let displayed = scope_order(console, violations, &root, PathBuf::as_path);
        assert_eq!(displayed.len(), 2);
    }
}
