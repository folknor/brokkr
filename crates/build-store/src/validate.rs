//! Check a front end's answer before recording even the first unit.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use brokkr_build_plan::{
    Members, Mode, Names, Operation, Outcome, Plan, Request, Select, TargetKind, Targets, Unit,
};
use rusqlite::Connection;

use crate::{Error, attempt::Row, checkouts::COPIES, closures::relative};

fn invalid(reason: &str) -> Error {
    Error::Refused(format!("invalid build plan: {reason}"))
}

fn directories(base: &Path, plan: &Plan, operation: &Operation) -> Result<(), Error> {
    for unit in &plan.units {
        let dir = relative(base, &unit.dir)?;
        let parts: Vec<_> = dir.split('/').collect();
        if !matches!(parts.as_slice(),
            [.., profile, "build", package, hash]
            if (4..=5).contains(&parts.len()) && *profile != "doc"
                && *package == unit.package && *hash == unit.hash && crate::collect::is_hash(hash))
        {
            return Err(invalid("unexpected unit directory"));
        }
    }
    let mut dirs: HashSet<_> = plan.units.iter().map(|unit| unit.dir.as_path()).collect();
    for unit in &plan.units {
        let diagnostic = unit.mode == Mode::Doc
            && matches!(
                operation,
                Operation::Doc {
                    diagnostics: true,
                    ..
                }
            );
        if diagnostic != unit.doc_variant.is_some() {
            return Err(invalid("wrong documentation storage"));
        }
        if let Some(variant) = &unit.doc_variant
            && (variant.parent() != unit.dir.parent()
                || !variant
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(crate::collect::is_hash)
                || !dirs.insert(variant.as_path()))
        {
            return Err(invalid("unexpected documentation variant"));
        }
    }
    if dirs
        .iter()
        .any(|dir| dir.parent().is_some_and(|p| dirs.contains(p)))
    {
        return Err(invalid("overlapping unit directories"));
    }
    Ok(())
}

pub(crate) fn plan(
    conn: &Connection,
    target: &Path,
    row: &Row,
    workspace: Option<&str>,
    request: &Request,
    plan: &Plan,
    outcome: Option<&Outcome>,
) -> Result<(), Error> {
    let token: Option<String> = conn.query_row(
        "SELECT token FROM checkouts WHERE checkout = ?1",
        [&row.checkout],
        |r| r.get(0),
    )?;
    let base = &request.target_dir;
    let expected = token.map_or_else(|| target.to_owned(), |t| target.join(COPIES).join(t));
    if base != &expected {
        return Err(invalid("wrong checkout directory"));
    }
    let inside = |path: &Path| {
        let name = relative(base, path)?;
        if Path::new(&name).starts_with(COPIES) {
            return Err(invalid("path in another checkout"));
        }
        Ok(())
    };
    let mut units = HashMap::new();
    for unit in &plan.units {
        if units.insert(unit.index, unit).is_some() {
            return Err(invalid("duplicate unit index"));
        }
        for dir in unit.directories() {
            inside(dir)?;
        }
        if unit.mode == Mode::Doc {
            // Include both directories derived from each documented crate.
            crate::closures::outside(base, unit)?;
        }
        if let Some(path) = &unit.incremental {
            inside(path)?;
        }
        for output in &unit.outputs {
            inside(&output.path)?;
            if let Some(path) = &output.uplifted {
                inside(path)?;
            }
        }
    }
    directories(base, plan, &request.operation)?;
    let roots: HashSet<_> = plan.roots.iter().copied().collect();
    let whole = request.select.is_empty() || plan.widened;
    if roots.len() != plan.roots.len()
        || roots.len() > plan.domain_roots
        || units.len() > plan.domain_units
        || (whole && (roots.len() != plan.domain_roots || units.len() != plan.domain_units))
        || (plan.widened && request.select.is_empty())
    {
        return Err(invalid("inconsistent domain or root counts"));
    }
    let members = workspace.map(|s| s.lines().collect::<HashSet<_>>());
    for index in &roots {
        let unit = units.get(index).ok_or_else(|| invalid("missing root"))?;
        if members
            .as_ref()
            .is_some_and(|names| !names.contains(unit.package.as_str()))
            || !allowed(request, unit)
            || (!whole && !request.select.iter().any(|s| matches(s, unit)))
        {
            return Err(invalid("unexpected root for package or operation"));
        }
    }
    let unmatched: Vec<_> = request
        .select
        .iter()
        .filter(|s| !roots.iter().any(|i| matches(s, units[i])))
        .cloned()
        .collect();
    if unmatched != plan.unmatched {
        return Err(invalid("inconsistent selection"));
    }
    let mut pending = plan.roots.clone();
    let mut seen = HashSet::new();
    while let Some(index) = pending.pop() {
        if seen.insert(index) {
            let unit = units
                .get(&index)
                .ok_or_else(|| invalid("missing dependency"))?;
            pending.extend(unit.deps.iter().map(|d| d.unit));
        }
    }
    if seen.len() != units.len() {
        return Err(invalid("unreachable unit"));
    }
    if let Some(outcome) = outcome {
        for index in outcome
            .compiled
            .iter()
            .map(|c| c.unit)
            .chain(outcome.doctests.iter().map(|p| p.unit))
            .chain(outcome.programs.iter().map(|p| p.unit))
        {
            if !units.contains_key(&index) {
                return Err(invalid("outcome refers to missing unit"));
            }
        }
        for program in &outcome.programs {
            inside(&program.subject)?;
        }
    }
    Ok(())
}

fn matches(select: &Select, unit: &Unit) -> bool {
    select.package == unit.package
        && select.target.as_ref().is_none_or(|t| {
            t.kind == unit.kind && t.name.as_ref().is_none_or(|n| n == &unit.target)
        })
}

fn allowed(request: &Request, unit: &Unit) -> bool {
    if unit.kind == TargetKind::BuildScript
        || unit.std
        || !selected(
            &request.targets,
            crate::closures::kind_name(unit.kind),
            &unit.target,
        )
        || matches!(&request.domain.members, Members::Only(names) if !names.contains(&unit.package))
    {
        return false;
    }
    match request.operation {
        Operation::Build => matches!(unit.mode, Mode::Build | Mode::Test),
        Operation::Test => {
            matches!(unit.mode, Mode::Test | Mode::Doctest)
                || (unit.mode == Mode::Build && unit.kind == TargetKind::Example)
        }
        Operation::Check | Operation::Clippy { .. } => {
            matches!(unit.mode, Mode::Check | Mode::CheckTest)
        }
        Operation::Doc { .. } => unit.mode == Mode::Doc,
        Operation::Doctest => unit.mode == Mode::Doctest,
    }
}

/// Plural test and bench flags can include other target kinds according
/// to manifest flags that aren't in the plan.
pub(crate) fn selected(targets: &Targets, kind: &str, name: &str) -> bool {
    let Targets::Only {
        lib,
        bins,
        examples,
        tests,
        benches,
    } = targets
    else {
        return true;
    };
    if matches!(tests, Names::All) || matches!(benches, Names::All) {
        return true;
    }
    let names = match kind {
        "lib" => return *lib,
        "bin" => bins,
        "example" => examples,
        "test" => tests,
        "bench" => benches,
        _ => return false,
    };
    match names {
        Names::All => true,
        Names::Only(patterns) => patterns.iter().any(|pattern| {
            glob::Pattern::new(pattern).map_or(pattern == name, |glob| glob.matches(name))
        }),
    }
}
