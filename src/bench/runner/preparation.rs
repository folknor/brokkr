//! Bind and validate all arms, reserve their inputs and run preflight before building.

use super::{
    Destination, Frozen, Prepared, PreparedBench, Revisions, Target, host, preflight, validate,
};
use crate::bench::{lua, params, view};
use crate::config::bench::{Bench, BenchScript};
use crate::error::DevError;
use crate::output;
use crate::output::ConsoleSession;
use crate::project::Detection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

pub(super) fn prepare_bench<'a>(
    console: &ConsoleSession,
    Target { bench, given }: Target<'a>,
    view: &view::View,
    libraries: &mut crate::bench::library::Libraries,
    bind_error: impl FnOnce(DevError) -> DevError,
) -> Result<PreparedBench<'a>, DevError> {
    let mut arms = params::bind(bench, &given, view).map_err(bind_error)?;
    let frozen = freeze_with_library(console, bench, libraries)
        .map_err(|error| Arc::try_unwrap(error).unwrap_or_else(|e| DevError::from_shared(&e)))?;
    require_validation(bench, &frozen.script)?;
    let labels = params::arm_labels(&arms);
    resolve_flags(bench, &mut arms, &labels)?;
    Ok(PreparedBench {
        bench,
        given,
        frozen,
        validated: vec![BTreeSet::new(); arms.len()],
        trims: vec![false; arms.len()],
        arms,
        labels,
    })
}

/// Finish each pure phase across the invocation before advancing.
pub(super) fn prepare_pure(
    console: &ConsoleSession,
    entries: &mut [PreparedBench<'_>],
    config: &Arc<lua::Value>,
) -> Result<(), DevError> {
    let guard = crate::shutdown::SigtermGuard::install(console);
    let ran = (|| {
        for hook in PURE_HOOKS {
            let mut refusals = Vec::new();
            for entry in &mut *entries {
                let script = &entry.frozen.script;
                if !pure_hooks(script).any(|declared| declared == hook) {
                    continue;
                }
                for (index, bound) in entry.arms.iter().enumerate() {
                    if crate::shutdown::should_unwind() {
                        return Err(DevError::Interrupted);
                    }
                    let ran = pure_hook(console, hook, script, bound, config);
                    entry.validated[index].extend(ran.modules);
                    if let lua::HookOutcome::Decided(trim) = ran.outcome {
                        entry.trims[index] = trim;
                    }
                    judge(
                        hook,
                        &shown(&entry.bench.name, &entry.labels[index]),
                        ran.outcome,
                        &mut refusals,
                    )?;
                }
            }
            settle((), refusals)?;
        }
        Ok(())
    })();
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    ran
}

const PURE_HOOKS: [lua::Hook; 2] = [lua::Hook::Validate, lua::Hook::Fstrim];

pub(super) fn pure_hooks(script: &lua::Script) -> impl Iterator<Item = lua::Hook> + '_ {
    PURE_HOOKS.into_iter().filter(move |hook| match hook {
        lua::Hook::Validate => script.has_validate(),
        lua::Hook::Fstrim => script.has_fstrim(),
        lua::Hook::Preflight | lua::Hook::ValidateBuilt => false,
    })
}

pub(super) fn pure_hook(
    console: &ConsoleSession,
    hook: lua::Hook,
    script: &lua::Script,
    bound: &params::Bound,
    config: &Arc<lua::Value>,
) -> lua::Hooked {
    preparation_hook(
        console,
        hook,
        script,
        bound,
        validate::ValidateHost {
            config: Arc::clone(config),
        },
    )
    .0
}

pub(super) fn preparation_hook<H: lua::Host>(
    console: &ConsoleSession,
    hook: lua::Hook,
    script: &lua::Script,
    bound: &params::Bound,
    host: H,
) -> (lua::Hooked, H) {
    lua::run_hook(console, hook, script, &bound.preflight_args(), host)
}

pub(super) fn require_validation(bench: &Bench, script: &lua::Script) -> Result<(), DevError> {
    match crate::bench::unvalidated(bench, script.has_validate()) {
        Some(why) => Err(DevError::Config(format!("[bench.{}] {why}", bench.name))),
        None => Ok(()),
    }
}

pub(super) fn resolve_flags(
    bench: &Bench,
    arms: &mut [params::Bound],
    labels: &[String],
) -> Result<(), DevError> {
    let mut refusals = Vec::new();
    for (bound, label) in arms.iter_mut().zip(labels) {
        match bound.rustflags(bench.rustflags.as_deref()) {
            Ok(flags) => bound.resolved_flags = flags,
            Err(why) => refusals.push(format!("{}: {why}", shown(&bench.name, label))),
        }
    }
    match refusals.len() {
        0 => Ok(()),
        1 => Err(DevError::Config(refusals.concat())),
        _ => Err(DevError::Preflight(refusals)),
    }
}

pub(super) fn prepare(
    console: &ConsoleSession,
    detection: &Detection,
    entries: &mut [PreparedBench<'_>],
    config: &Arc<lua::Value>,
    revisions: &Revisions,
    needed: &BTreeSet<(usize, usize)>,
    trims: &[bool],
) -> Result<(Destination, Prepared), DevError> {
    let destination = Destination::open(console, detection)?;
    let union = params::union_inputs(entries.iter().flat_map(|entry| &entry.arms));
    let inputs_held = if union.is_empty() {
        None
    } else {
        Some(Arc::new(crate::reservations::hold_reads(
            console,
            &union,
            detection.project_root.as_path(),
        )?))
    };
    let helper = trim_helper(console, trims)?;
    let keep = crate::context::worktree_keep(&detection.config)?;
    let tree = crate::tree_policy::TreePolicy::of(&detection.config);
    crate::serve::refuse_measurement(console, "a script bench")?;
    let guard = crate::shutdown::SigtermGuard::install(console);
    let ran = (|| {
        let mut modules = BTreeMap::new();
        // Each commit's ancestry answers are shared with its iterations.
        let sinces: Vec<_> = (0..revisions.commits.len())
            .map(|index| revisions.since(index))
            .collect();
        let mut refusals = Vec::new();
        for &(b, k) in needed {
            let entry = &entries[b];
            let name = revisions.name_at(&entry.bench.name, k);
            let mut found = preflight_arms(
                console,
                (&name, entry),
                config,
                detection,
                &sinces[k],
                inputs_held.as_ref(),
                &mut refusals,
            )?;
            for (found, validated) in found.iter_mut().zip(&entry.validated) {
                found.extend(validated.iter().cloned());
            }
            modules.insert((b, k), found);
        }
        settle((modules, sinces), refusals)
    })();
    if guard.leave() {
        return Err(DevError::Interrupted);
    }
    let (modules, sinces) = ran?;
    digest_inputs(
        console,
        entries,
        detection,
        params::Depth::Every(inputs_held.as_deref()),
    )?;
    let prepared = Prepared {
        inputs_held,
        helper,
        keep,
        tree,
        modules,
        sinces,
    };
    Ok((destination, prepared))
}

pub(super) fn digest_inputs(
    console: &ConsoleSession,
    entries: &mut [PreparedBench<'_>],
    detection: &Detection,
    depth: params::Depth<'_>,
) -> Result<(), DevError> {
    params::digest_arms(
        console,
        entries.iter_mut().flat_map(|entry| &mut entry.arms),
        depth,
        detection.project_root.as_path(),
        &detection.config_sources,
    )
}

/// The pinned trim helper when any arm's `fstrim()` answered true, probed
/// before anything is built. The scratch path and retained-iteration scan
/// belong to reset admission. Preflight or the build can prepare the path
/// or release a directory that it still contains now.
fn trim_helper(
    console: &ConsoleSession,
    trims: &[bool],
) -> Result<Option<crate::fstrim::Helper>, DevError> {
    if !trims.contains(&true) {
        return Ok(None);
    }
    crate::fstrim::require_ready(console)
        .map(Some)
        .map_err(|why| DevError::Refused(format!("fstrim() asks for a trimmed scratch: {why}")))
}

/// How one arm is named in a hook's refusal.
pub(super) fn shown(name: &str, label: &str) -> String {
    match label {
        "" => format!("bench {name}"),
        label => format!("bench {name} ({label})"),
    }
}

/// One arm's hook outcome: a refusal or a script error joins `refusals`, so
/// every arm is judged; an interrupt or brokkr's own failure ends the hooks
/// there, since every later arm would meet the same machinery.
pub(super) fn judge(
    hook: lua::Hook,
    shown: &str,
    outcome: lua::HookOutcome,
    refusals: &mut Vec<String>,
) -> Result<(), DevError> {
    let name = hook.name();
    match outcome {
        lua::HookOutcome::Passed | lua::HookOutcome::Decided(_) => Ok(()),
        lua::HookOutcome::Interrupted => Err(DevError::Interrupted),
        lua::HookOutcome::Refused(why) => {
            refusals.push(format!("{shown}: {name} refused: {why}"));
            Ok(())
        }
        lua::HookOutcome::Broken(why) => {
            refusals.push(format!("{shown}: {name} script error: {why}"));
            Ok(())
        }
        lua::HookOutcome::Failed(why) => Err(DevError::Preflight(vec![format!(
            "{shown}: {name} could not run: {why}"
        )])),
    }
}

/// Every arm's hook run: a stop the last one did not see wins over its
/// refusals, and any refusal refuses the invocation whole.
pub(super) fn settle<T>(value: T, refusals: Vec<String>) -> Result<T, DevError> {
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    if refusals.is_empty() {
        Ok(value)
    } else {
        Err(DevError::Preflight(refusals))
    }
}

/// Run the script's preflight, when it declares one, for every arm in a
/// fresh State, before anything is built: each arm's refusal is collected,
/// and any refuses the invocation whole, storing nothing. Passing means every
/// arm passed before the build began, not that what it checked still holds
/// when the arm runs. Returns each arm's library modules its preflight asked
/// for, which that arm's document records.
fn preflight_arms(
    console: &ConsoleSession,
    (name, entry): (&str, &PreparedBench<'_>),
    config: &Arc<lua::Value>,
    detection: &Detection,
    since: &host::Since,
    inputs_held: Option<&Arc<crate::reservations::ReadHold>>,
    refusals: &mut Vec<String>,
) -> Result<Vec<BTreeSet<String>>, DevError> {
    let PreparedBench {
        frozen,
        arms,
        labels,
        ..
    } = entry;
    if !frozen.script.has_preflight() {
        return Ok(vec![BTreeSet::new(); arms.len()]);
    }
    let mut modules = Vec::with_capacity(arms.len());
    for (index, bound) in arms.iter().enumerate() {
        if crate::shutdown::should_unwind() {
            return Err(DevError::Interrupted);
        }
        let host = preflight::PreflightHost {
            console: console.clone(),
            config: std::sync::Arc::clone(config),
            cwd: detection.project_root.as_path().to_path_buf(),
            since: since.clone(),
            inputs: bound.inputs(),
            inputs_held: inputs_held.cloned(),
        };
        let (ran, _) = preparation_hook(console, lua::Hook::Preflight, &frozen.script, bound, host);
        modules.push(ran.modules);
        let label = shown(name, &labels[index]);
        judge(lua::Hook::Preflight, &label, ran.outcome, refusals)?;
    }
    Ok(modules)
}

pub(super) fn read_script_file(
    name: &str,
    path: &Path,
    declared_in: &Path,
) -> Result<Vec<u8>, DevError> {
    crate::bench::read_script_file(path).map_err(|why| {
        DevError::Config(format!(
            "[bench.{name}] script_file {} (set in {}) cannot be read: {why}",
            output::path(path),
            output::path(declared_in)
        ))
    })
}

/// Compile the bench before asking for its library.
pub(super) fn freeze_with_library(
    console: &ConsoleSession,
    bench: &Bench,
    libraries: &mut crate::bench::library::Libraries,
) -> Result<Frozen, Arc<DevError>> {
    let (bytes, origin, chunk, lines) = match &bench.script {
        BenchScript::Inline {
            source,
            declared_in,
            lines,
        } => (
            source.as_bytes().to_vec(),
            declared_in.clone(),
            None,
            Some(crate::output::with_absolute_paths(|| {
                crate::bench::InlineLines::of(&bench.name, declared_in, lines)
            })),
        ),
        BenchScript::File { path, declared_in } => (
            read_script_file(&bench.name, path, declared_in)?,
            path.clone(),
            Some(crate::output::with_absolute_paths(|| {
                crate::output::path(path).to_string()
            })),
            None,
        ),
    };
    // An inline script is named by its config file, and numbered by that
    // file's lines, when they can be mapped; the map is frozen with it.
    let chunk = match (&chunk, &lines) {
        (Some(chunk), _) => chunk.clone(),
        (None, Some(lines)) => lines.chunk.clone(),
        (None, None) => format!("[bench.{}] script", bench.name),
    };
    let map = lines.as_ref().and_then(|l| l.lines.clone());
    let script = lua::load_script(&bytes, Some(&chunk), map).map_err(|e| {
        let problem = match &lines {
            Some(lines) => lines.problem(&e),
            None => e.to_string(),
        };
        DevError::Config(format!(
            "[bench.{}] {}: {problem}",
            bench.name,
            crate::output::path(&origin)
        ))
    })?;
    if let Some(why) = lines.as_ref().and_then(crate::bench::InlineLines::why_not) {
        console.warn(&format!(
            "[bench.{}] script errors count lines from the script string, since {why}",
            bench.name
        ));
    }
    let library = bench
        .library
        .as_deref()
        .map(|dir| crate::bench::library::snapshot(libraries, dir))
        .transpose()?;
    let script = match &library {
        Some(library) => script.with_library(std::sync::Arc::clone(library)),
        None => script,
    };
    Ok(Frozen {
        bytes,
        origin,
        script,
        library,
    })
}
