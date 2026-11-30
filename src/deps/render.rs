//! Text and NDJSON renderers for `brokkr deps` events.

use super::DepsEvent;
use super::ccu::{IncompleteEvent, OutdatedEvent, StaleEvent, ToolSkipEvent};
use super::duplicate_version::DuplicateVersionEvent;
use super::git_dependency::GitDependencyEvent;
use super::native_code::NativeDependencyEvent;
use super::path_dependency::PathDependencyEvent;
use super::phase::{Phase, PhaseStatus};
use super::publish_cycle::{self, PublishCycleEvent};
use super::workspace_dep::UnusedWorkspaceDepEvent;
use crate::cargo::metadata::{GitRef, Projection};
use crate::error::DevError;
use crate::output;
use crate::output::ConsoleSession;

trait Render {
    fn render(&self, console: &ConsoleSession);
}

pub(super) fn render_json(console: &ConsoleSession, events: &[DepsEvent]) -> Result<(), DevError> {
    for event in events {
        let line = serde_json::to_string(event).map_err(|error| {
            DevError::Internal(format!("could not serialize `brokkr deps` event: {error}"))
        })?;
        console.try_data_stdout(&line)?;
    }
    Ok(())
}

fn outdated_phase_ran(events: &[DepsEvent]) -> bool {
    events
        .iter()
        .find_map(|event| match event {
            DepsEvent::Summary(summary) => summary
                .phase_outcomes
                .iter()
                .find(|outcome| outcome.phase == Phase::Outdated)
                .map(|outcome| matches!(&outcome.status, PhaseStatus::Ran)),
            _ => None,
        })
        .unwrap_or(false)
}

pub(super) fn render_text(console: &ConsoleSession, events: &[DepsEvent]) {
    if let Some(DepsEvent::Summary(summary)) = events.last() {
        render_projection(console, &summary.projection);
    }
    let mut dups = Vec::new();
    let mut gits = Vec::new();
    let mut paths = Vec::new();
    let mut cycles = Vec::new();
    let mut ws = Vec::new();
    let mut native = Vec::new();
    let mut outdated = Vec::new();
    let outdated_ran = outdated_phase_ran(events);
    let mut stale = Vec::new();
    let mut skipped = Vec::new();
    let mut incomplete = Vec::new();
    for e in events {
        match e {
            DepsEvent::DuplicateVersion(d) => dups.push(d),
            DepsEvent::GitDependency(g) => gits.push(g),
            DepsEvent::PathDependency(p) => paths.push(p),
            DepsEvent::PublishCycle(c) => cycles.push(c),
            DepsEvent::UnusedWorkspaceDep(w) => ws.push(w),
            DepsEvent::NativeDependency(n) => native.push(n),
            DepsEvent::Outdated(o) => outdated.push(o),
            DepsEvent::OutdatedComplete => {}
            DepsEvent::Stale(s) => stale.push(s),
            DepsEvent::ToolMissing(t) | DepsEvent::ToolFailed(t) => skipped.push(t),
            DepsEvent::CcuIncomplete(gap) => incomplete.push(gap),
            DepsEvent::Summary(_) => {}
        }
    }
    outdated.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.krate.cmp(&b.krate)));
    // Abandoned first, then stale; within each, oldest first.
    stale.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(b.age_days.cmp(&a.age_days))
    });

    let outdated_incomplete = incomplete.iter().any(|gap| gap.phase == Phase::Outdated);
    for phase in Phase::ALL {
        match phase {
            Phase::DuplicateVersion => render_dup_section(console, &dups),
            Phase::GitDependency => {
                render_section(console, &gits, "git dependency", "git dependencies", "");
            }
            Phase::PathDependency => render_section(
                console,
                &paths,
                "path dependency",
                "path dependencies",
                "outside workspace",
            ),
            Phase::PublishCycle => {
                render_section(
                    console,
                    &cycles,
                    "cargo publication cycle",
                    "cargo publication cycles",
                    "",
                );
                if !cycles.is_empty() {
                    console.deps_msg(&format!("  {}", publish_cycle::INVENTORY_CAVEAT));
                }
            }
            Phase::WorkspaceDep => render_section(
                console,
                &ws,
                "unused workspace dependency",
                "unused workspace dependencies",
                "not inherited by any member",
            ),
            Phase::NativeCode => render_section(
                console,
                &native,
                "dependency with native code",
                "dependencies with native code",
                "",
            ),
            Phase::Outdated => {
                render_outdated_section(console, &outdated, outdated_ran, outdated_incomplete);
            }
            Phase::Stale => render_section(
                console,
                &stale,
                "stale dependency",
                "stale dependencies",
                "",
            ),
        }
    }
    render_footer(console, events, &incomplete, &skipped);
}

pub(super) fn render_projection(console: &ConsoleSession, projection: &Projection) {
    if !projection.undecided_selectors.is_empty() {
        let target = projection.target.as_deref().unwrap_or("unknown host");
        let count = output::count(projection.undecided_selectors.len(), "undecided selector");
        console.deps_msg(&format!("target projection for {target} retained {count}"));
    }
}

fn render_footer(
    console: &ConsoleSession,
    events: &[DepsEvent],
    incomplete: &[&IncompleteEvent],
    skipped: &[&ToolSkipEvent],
) {
    for gap in incomplete {
        console.deps_msg(&format!(
            "{} incomplete (ccu): {}",
            gap.phase.as_str(),
            gap.reason
        ));
    }
    for tool_skip in skipped {
        let phases = tool_skip
            .phases
            .iter()
            .map(|phase| phase.as_str())
            .collect::<Vec<_>>()
            .join(" and ");
        console.deps_msg(&format!(
            "{} skipped ({}): {}",
            phases, tool_skip.tool, tool_skip.reason,
        ));
    }

    if let Some(DepsEvent::Summary(s)) = events.last() {
        if s.findings == 0 {
            console.deps_msg(&format!("ran {} phases, no findings", s.phases_run.len()));
        } else {
            console.deps_msg(&format!(
                "ran {} phases, {} finding{}",
                s.phases_run.len(),
                s.findings,
                if s.findings == 1 { "" } else { "s" },
            ));
        }
    }
}

fn render_dup_section(console: &ConsoleSession, items: &[&DuplicateVersionEvent]) {
    if items.is_empty() {
        return;
    }
    let noun = if items.len() == 1 { "crate" } else { "crates" };
    console.deps_msg(&format!("{} {noun} with multiple versions:", items.len()));
    for item in items {
        item.render(console);
    }
}

fn render_outdated_section(
    console: &ConsoleSession,
    items: &[&OutdatedEvent],
    ran: bool,
    incomplete: bool,
) {
    if !ran {
        return;
    }
    if items.is_empty() {
        if !incomplete {
            console.deps_msg("ccu reported no upgrades.");
        }
        return;
    }
    console.deps_msg(&format!(
        "{} reported by ccu:",
        output::count(items.len(), "upgrade")
    ));
    for item in items {
        item.render(console);
    }
}

fn render_section<T: Render>(
    console: &ConsoleSession,
    items: &[&T],
    singular: &str,
    plural: &str,
    suffix: &str,
) {
    if items.is_empty() {
        return;
    }
    let noun = if items.len() == 1 { singular } else { plural };
    let header = if suffix.is_empty() {
        format!("{} {noun}:", items.len())
    } else {
        format!("{} {noun} {suffix}:", items.len())
    };
    console.deps_msg(&header);
    for item in items {
        item.render(console);
    }
}

fn render_duplicate_text(console: &ConsoleSession, dup: &DuplicateVersionEvent) {
    console.deps_msg(&format!("  {}: {} versions", dup.krate, dup.pins.len()));
    for pin in &dup.pins {
        let picked_by: Vec<String> = pin
            .picked_by
            .iter()
            .map(super::duplicate_version::Picker::label)
            .collect();
        let picked = if picked_by.is_empty() {
            "(unknown)".to_string()
        } else {
            picked_by.join(", ")
        };
        let suffix = if pin.via_workspace.is_empty() {
            String::new()
        } else {
            format!("  [via {}]", pin.via_workspace.join(", "))
        };
        console.deps_msg(&format!("    {}  picked by {picked}{suffix}", pin.version));
    }
}

fn render_git_text(console: &ConsoleSession, git: &GitDependencyEvent) {
    let ref_part = match &git.requested_ref {
        GitRef::Branch(branch) => format!("branch={branch}"),
        GitRef::Tag(tag) => format!("tag={tag}"),
        GitRef::Rev(rev) => format!("rev={rev}"),
        GitRef::DefaultBranch => "default branch".to_string(),
    };
    let resolved = git
        .resolved_rev
        .as_deref()
        .map(|rev| format!(" # {rev}"))
        .unwrap_or_default();
    console.deps_msg(&format!(
        "  {} {}  {} @ {}{}",
        git.krate, git.version, git.url, ref_part, resolved
    ));
}

fn render_path_text(console: &ConsoleSession, path: &PathDependencyEvent) {
    console.deps_msg(&format!(
        "  {} {}  {}",
        path.krate,
        path.version,
        output::path(&path.manifest_path)
    ));
}

/// Prints the loop as a chain, then - when the cycle is closed by a
/// dev-dependency that names a version - the one-line fix, since that
/// edge is removable without restructuring anything. The lines themselves
/// come from `publish_cycle`, shared with the `brokkr check` phase so the
/// two commands describe an identical cycle identically.
fn render_cycle_text(console: &ConsoleSession, c: &PublishCycleEvent) {
    for line in publish_cycle::render_lines(c) {
        console.deps_msg(&format!("  {line}"));
    }
}

fn render_ws_text(console: &ConsoleSession, w: &UnusedWorkspaceDepEvent) {
    console.deps_msg(&format!("  {}", w.krate));
}

fn render_native_text(console: &ConsoleSession, n: &NativeDependencyEvent) {
    let mut parts = Vec::new();
    if !n.toolchains.is_empty() {
        parts.push(format!("compiles ({})", n.toolchains.join(", ")));
    }
    if let Some(lib) = &n.links {
        parts.push(format!("links {lib}"));
    }
    console.deps_msg(&format!(
        "  {} {}  {}",
        n.krate,
        n.version,
        parts.join(" + ")
    ));
}

fn render_outdated_text(console: &ConsoleSession, o: &OutdatedEvent) {
    console.deps_msg(&format!(
        "  {}: {} {} -> {}  ({}:{})",
        o.severity.as_str(),
        o.krate,
        o.installed,
        o.target,
        o.source_file,
        o.line_number,
    ));
}

fn render_stale_text(console: &ConsoleSession, s: &StaleEvent) {
    console.deps_msg(&format!(
        "  {}: {} (last release {} ago)",
        s.severity.as_str(),
        s.krate,
        human_age(s.age_days),
    ));
}

impl Render for DuplicateVersionEvent {
    fn render(&self, console: &ConsoleSession) {
        render_duplicate_text(console, self);
    }
}

impl Render for GitDependencyEvent {
    fn render(&self, console: &ConsoleSession) {
        render_git_text(console, self);
    }
}

impl Render for PathDependencyEvent {
    fn render(&self, console: &ConsoleSession) {
        render_path_text(console, self);
    }
}

impl Render for PublishCycleEvent {
    fn render(&self, console: &ConsoleSession) {
        render_cycle_text(console, self);
    }
}

impl Render for UnusedWorkspaceDepEvent {
    fn render(&self, console: &ConsoleSession) {
        render_ws_text(console, self);
    }
}

impl Render for NativeDependencyEvent {
    fn render(&self, console: &ConsoleSession) {
        render_native_text(console, self);
    }
}

impl Render for OutdatedEvent {
    fn render(&self, console: &ConsoleSession) {
        render_outdated_text(console, self);
    }
}

impl Render for StaleEvent {
    fn render(&self, console: &ConsoleSession) {
        render_stale_text(console, self);
    }
}

/// Coarse years-and-months age. Months are 30-day buckets of the remainder
/// under 365, so days 360-364 would divide out to 12 - clamped to 11, since
/// "12mo" (or "1y12mo") is a year the year column already owns.
fn human_age(days: u64) -> String {
    let years = days / 365;
    let months = ((days % 365) / 30).min(11);
    match (years, months) {
        (0, m) => format!("{}mo", m.max(1)),
        (y, 0) => format!("{y}y"),
        (y, m) => format!("{y}y{m}mo"),
    }
}

#[cfg(test)]
mod tests {
    use super::human_age;

    #[test]
    fn human_age_never_prints_twelve_months() {
        assert_eq!(human_age(0), "1mo");
        assert_eq!(human_age(45), "1mo");
        assert_eq!(human_age(364), "11mo");
        assert_eq!(human_age(365), "1y");
        assert_eq!(human_age(365 + 362), "1y11mo");
        assert_eq!(human_age(800), "2y2mo");
    }
}
