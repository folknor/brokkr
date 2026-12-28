//! `brokkr deps` - dependency audit.
//!
//! Phase-based full audit: `run()` loads one resolving Cargo snapshot and
//! projects its graph to the host for phases that need that view. Focus mode
//! uses the same projection and falls back to the unfiltered graph when needed.
//! Two more modes stand in for raw cargo: the workspace metadata document and
//! the package file listing.
//! The renderer turns events into prefixed text or NDJSON, depending on `--json`.
//!
//! The phases are listed in `docs/commands/deps.md`.

use crate::output::ConsoleSession;
use std::path::Path;

use serde::Serialize;

use crate::cargo::metadata::{self, Projection, Query};
use crate::error::DevError;
use crate::rustflags::{self, EffectiveEnv, Platform};
use crate::target_platform::CargoProbe;

mod ccu;
pub(crate) use ccu::CCU_POLICIES;
mod duplicate_version;
mod focus;
mod git_dependency;
mod native_code;
mod package_list;
mod path_dependency;
mod phase;
mod publish_cycle;
mod render;
mod workspace_dep;

pub use crate::cargo::metadata::DependencyKind;
pub(crate) use crate::cargo::metadata::{CargoMetadata, CargoPackage, PackageId};
use focus::run_focus;
use phase::{Phase, PhaseOutcome, PhaseSummary};

// --- Event model (NDJSON-serializable) ---

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DepsEvent {
    DuplicateVersion(duplicate_version::DuplicateVersionEvent),
    GitDependency(git_dependency::GitDependencyEvent),
    PathDependency(path_dependency::PathDependencyEvent),
    PublishCycle(publish_cycle::PublishCycleEvent),
    UnusedWorkspaceDep(workspace_dep::UnusedWorkspaceDepEvent),
    NativeDependency(native_code::NativeDependencyEvent),
    Outdated(ccu::OutdatedEvent),
    /// Kept for existing NDJSON consumers. `Summary.phase_outcomes` also
    /// distinguishes a successful zero-result run from a skipped phase.
    OutdatedComplete,
    Stale(ccu::StaleEvent),
    ToolMissing(ccu::ToolSkipEvent),
    ToolFailed(ccu::ToolSkipEvent),
    CcuIncomplete(ccu::IncompleteEvent),
    Summary(SummaryEvent),
}

#[derive(Serialize)]
struct SummaryEvent {
    phases_run: Vec<Phase>,
    findings: usize,
    phase_outcomes: Vec<PhaseSummary>,
    projection: Projection,
}

// --- Entry point ---

/// One `brokkr deps` invocation.
pub(crate) enum DepsRequest<'a> {
    /// Every phase, or the chains to one package.
    Audit(DepsArgs),
    /// `cargo metadata --no-deps`, as Cargo writes it.
    Metadata,
    /// The files `cargo package` would ship.
    PackageList {
        /// The dispatch hold. Dispatch has not edited the tree under it.
        lock: &'a crate::lockfile::LockGuard,
        disable_toolchain: bool,
        /// A Cargo package spec; the default members without one.
        spec: Option<&'a str>,
        json: bool,
    },
}

pub(crate) struct DepsArgs {
    pub json: bool,
    pub no_fail: bool,
    /// When `Some`, switch into chain-trace mode for the named package
    /// (`"name"` or `"name@version"`). Other phases are suppressed.
    pub focus: Option<String>,
    /// `[deps].workspace_dep_ignore`: workspace deps the unused-workspace-dep
    /// phase must not flag (entries may end in `*` for a prefix match).
    pub workspace_dep_ignore: Vec<String>,
}

pub(crate) fn run(
    console: &ConsoleSession,
    project_root: &Path,
    request: &DepsRequest<'_>,
) -> Result<(), DevError> {
    // One guard for the whole request: its cargo calls and the ccu network
    // client all poll the flag, so a `brokkr kill` ends the command as
    // `Interrupted` instead of killing brokkr mid-child.
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    match request {
        // The CLI entry uses the compiler's host. Both report modes take their
        // projection input through the same audit entry point. An explicit
        // triple would be a new user-facing `deps --target` option, so the CLI
        // stays host-only until one is approved.
        DepsRequest::Audit(args) => run_for_target(console, project_root, args, None),
        DepsRequest::Metadata => print_metadata(console, project_root),
        DepsRequest::PackageList {
            lock,
            disable_toolchain,
            spec,
            json,
        } => package_list::run(
            console,
            lock,
            project_root,
            *disable_toolchain,
            *spec,
            *json,
        ),
    }
}

/// Print Cargo's own document. Consumers written against `cargo metadata`
/// read fields brokkr does not model, so it is not serialized again.
fn print_metadata(console: &ConsoleSession, project_root: &Path) -> Result<(), DevError> {
    let metadata = metadata::load(console, project_root, Query::workspace(), &[], None)?;
    let document = metadata
        .raw_json()
        .ok_or_else(|| DevError::Internal("live cargo metadata has no document".into()))?;
    crate::shutdown::check_stop()?;
    console.try_data_stdout(document.strip_suffix('\n').unwrap_or(document))?;
    Ok(())
}

/// An explicit triple selects the projection. An absent triple selects the
/// host of Cargo's configured compiler in the audited directory.
pub(crate) fn run_for_target(
    console: &ConsoleSession,
    project_root: &Path,
    args: &DepsArgs,
    target: Option<&str>,
) -> Result<(), DevError> {
    if let Some(spec) = args.focus.as_deref() {
        return run_focus(console, project_root, spec, target, args.json);
    }

    let metadata = load_metadata(console, project_root)?;
    let (projected, projection) = project_metadata(console, project_root, &metadata, target)?;
    // duplicate_version uses projected metadata so transitive crates
    // brought in only for inactive targets (e.g. wasmparser -> hashbrown
    // 0.15.5 on a linux host) don't show up as bogus duplicates.
    let mut outcomes = vec![PhaseOutcome::ran(
        Phase::DuplicateVersion,
        duplicate_version::run(&projected)
            .into_iter()
            .map(DepsEvent::DuplicateVersion)
            .collect(),
    )];
    outcomes.push(PhaseOutcome::ran(
        Phase::GitDependency,
        git_dependency::run(&metadata)
            .into_iter()
            .map(DepsEvent::GitDependency)
            .collect(),
    ));
    outcomes.push(PhaseOutcome::ran(
        Phase::PathDependency,
        path_dependency::run(&metadata)
            .into_iter()
            .map(DepsEvent::PathDependency)
            .collect(),
    ));
    // Unfiltered metadata: publication is a property of the declared
    // manifests, so a cycle closed by a target-specific dep still blocks
    // the release even when this host doesn't build that edge.
    outcomes.push(PhaseOutcome::ran(
        Phase::PublishCycle,
        publish_cycle::run(&metadata)?
            .into_iter()
            .map(DepsEvent::PublishCycle)
            .collect(),
    ));
    outcomes.push(PhaseOutcome::ran(
        Phase::WorkspaceDep,
        workspace_dep::run(&metadata, &args.workspace_dep_ignore)?
            .into_iter()
            .map(DepsEvent::UnusedWorkspaceDep)
            .collect(),
    ));
    // Native-code and duplicate-version diagnostics share the same view of
    // active edges. A single-target snapshot has no build-unit context for
    // host tools or target-specific feature unification.
    outcomes.push(PhaseOutcome::ran(
        Phase::NativeCode,
        native_code::run(&projected)
            .into_iter()
            .map(DepsEvent::NativeDependency)
            .collect(),
    ));
    outcomes.extend(ccu::run(console, project_root)?);
    outcomes.sort_by_key(|outcome| outcome.phase);

    let findings: usize = outcomes.iter().map(PhaseOutcome::findings).sum();
    let phases_run: Vec<Phase> = outcomes
        .iter()
        .filter(|outcome| outcome.did_run())
        .map(|outcome| outcome.phase)
        .collect();
    let phase_outcomes: Vec<PhaseSummary> = outcomes.iter().map(PhaseOutcome::summary).collect();
    let mut events: Vec<DepsEvent> = outcomes
        .into_iter()
        .flat_map(|outcome| outcome.events)
        .collect();

    events.push(DepsEvent::Summary(SummaryEvent {
        phases_run,
        findings,
        phase_outcomes,
        projection,
    }));

    if args.json {
        render::render_json(console, &events)?;
    } else {
        render::render_text(console, &events)?;
    }

    // Only a completed audit's findings are advisory under --no-fail.
    // A command that could not complete its report still has to fail CI.
    if findings > 0 && !args.no_fail {
        return Err(DevError::ExitCode(1));
    }
    Ok(())
}

fn project_metadata(
    console: &ConsoleSession,
    root: &Path,
    metadata: &CargoMetadata,
    target: Option<&str>,
) -> Result<(CargoMetadata, Projection), DevError> {
    let env = EffectiveEnv::new(&[]);
    let probes = (|| {
        let files = rustflags::read_config_files_under(root, env)?;
        // One chain for the triple and its facts, with the `[env]` of the
        // files just read, not a second discovery. Without a target the
        // facts are the implicit host's, asked without `--target`.
        let probe = CargoProbe::for_files(console, root, env, &files)?;
        let triple = match target {
            Some(triple) => triple.to_owned(),
            None => probe.host_triple(console)?,
        };
        let facts = probe.facts(console, &triple, target.is_some());
        Ok((triple, facts))
    })();
    let (triple, facts) = match probes {
        Ok((_, Err(DevError::Interrupted))) | Err(DevError::Interrupted) => {
            return Err(DevError::Interrupted);
        }
        Ok((triple, Ok(facts))) => (Some(triple), Some(facts)),
        Ok((triple, Err(error))) => {
            console.detail(&format!("dependency audit target cfg unavailable: {error}"));
            (Some(triple), None)
        }
        Err(error) => {
            console.detail(&format!(
                "dependency audit compiler probe unavailable: {error}"
            ));
            (target.map(str::to_owned), None)
        }
    };
    // A successful metadata query remains usable when the extra compiler
    // probe fails. Mark cfg selectors undecided instead of substituting the
    // architecture or cfg values brokkr itself was compiled with.
    let platform = facts
        .as_ref()
        .map_or(Platform::Unknown(triple.as_deref()), Platform::Target);
    Ok(metadata.filtered_for_platform(triple.as_deref(), platform))
}

/// Audit the lockfile with a resolving `--locked` query. Cargo can still
/// download source manifests that are missing from the local cache.
fn load_metadata(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<std::sync::Arc<CargoMetadata>, DevError> {
    metadata::load(
        console,
        project_root,
        Query {
            locked: true,
            ..Query::resolving()
        },
        &[],
        None,
    )
}

/// The shared renderer: `deps` and the `check` phase print an identical
/// cycle identically.
pub(crate) use publish_cycle::PublishCycleEvent;
pub(crate) use publish_cycle::render_lines as publish_cycle_lines;

/// The shared "this list may be partial" clause, printed by `deps` and `check`.
pub(crate) use publish_cycle::INVENTORY_CAVEAT as PUBLISH_CYCLE_CAVEAT;

/// Run the `publish_cycle` phase on its own, for `brokkr check`.
///
/// This loads `--no-deps` metadata for declared edges and reads ambiguous
/// wildcard declarations from disk. There is no resolve graph or lockfile
/// update. This is
/// deliberately the *same* `publish_cycle::run` the `deps` command drives:
/// a cycle that fails `brokkr deps` must fail `brokkr check` identically,
/// or `deps` and `check` could disagree about the same tree.
pub(crate) fn publication_cycles(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<Vec<PublishCycleEvent>, DevError> {
    let metadata = metadata::load(console, project_root, Query::workspace(), &[], None)?;
    publish_cycle::run(&metadata)
}

#[cfg(test)]
mod fixture_tests {
    use serde_json::Value;

    fn lines(text: &str) -> Vec<Value> {
        text.lines()
            .map(|line| serde_json::from_str(line).expect("fixture line is JSON"))
            .collect()
    }

    #[test]
    fn audit_fixture_is_ndjson_with_typed_events_and_a_summary() {
        let events = lines(include_str!("fixtures/audit.ndjson"));
        assert!(!events.is_empty());
        for event in &events {
            assert!(
                event["type"].is_string(),
                "every audit event is typed: {event}"
            );
        }
        let summary = events.last().expect("non-empty");
        assert_eq!(summary["type"], "summary");
        assert!(summary["phases_run"].is_array());
        assert!(summary["findings"].is_number());
        assert!(summary["phase_outcomes"].is_array());
    }

    #[test]
    fn focus_fixture_is_ndjson_with_trace_fields() {
        let traces = lines(include_str!("fixtures/focus.ndjson"));
        assert!(!traces.is_empty());
        for trace in &traces {
            for key in [
                "crate",
                "version",
                "source",
                "manifest_path",
                "chains",
                "chain_package_ids",
            ] {
                assert!(!trace[key].is_null(), "focus trace has {key}: {trace}");
            }
        }
    }
}
