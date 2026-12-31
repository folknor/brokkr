//! `brokkr crit` - the criterion runner.
//!
//! Not project-gated: any Rust repo with criterion bench targets, the same
//! posture as `run`, `deps` and `clippy`.
//!
//! ## Measurement and comparison are different verbs
//!
//! `cargo bench` with no baseline flags writes to a baseline literally named
//! `base` and compares against whatever `base` held before, so each run silently
//! destroys the previous reference. That is fine for a tight edit loop and
//! useless for studying three commits: the second measurement eats the first.
//!
//! So a measuring run always saves under a name derived from the commit, and
//! comparison is a separate invocation that samples nothing:
//! `--load-baseline B --baseline A` makes criterion load stored data as the new
//! side instead of measuring it. The expensive thing therefore happens once per
//! commit, and you can ask as many questions of the result as you like. It still
//! builds and launches the bench binary - "no sampling" is cheap, not instant.
//!
//! ## Where baselines live
//!
//! Each label has its own criterion home and stamp under `.brokkr/bench`
//! ([`store`]). A measuring run writes a staged copy and publishes it whole;
//! a comparison runs criterion in a scratch home holding copies of exactly
//! the two labels' results. The store lives outside the Cargo target
//! directory, so it survives both brokkr and cargo clean. See
//! `reference/crit.md` for the storage contract.
//!
//! ## The invocation brokkr constructs
//!
//! `-p` comes from the bench target's owning package (see [`discover`]), the
//! bench profile is a constant, and `CRITERION_HOME` is set. brokkr's cargo
//! front end builds the benchmark, and brokkr starts it as `cargo bench`
//! would. Everything after `--` is forwarded untouched, which is where
//! `--sample-size` / `--measurement-time` / `--noise-threshold` go: those are
//! precisely the knobs a near-noise-floor effect needs, and fixing them in
//! brokkr would defeat the reason for having them. The launch is prepared
//! once, `[cargo_env]` included, and the stamp is read from that same frozen
//! environment before anything is built.

use crate::output::ConsoleSession;
mod discover;
mod stamp;
mod store;

use std::path::{Path, PathBuf};

use crate::context::{acquire_cmd_lock, with_worktree};
use crate::error::DevError;
use crate::output;
use crate::process::spawn::CargoInputs;
use store::{Source, Store};

pub use discover::BenchTarget;

/// The internal baseline names a comparison's scratch home gives its two
/// sides, so a stored label criterion would misread (an old `change`, the
/// same label on both sides) never reaches it.
const SIDE_A: &str = "brokkr-a";
const SIDE_B: &str = "brokkr-b";

/// Forwarded criterion flags a comparison refuses: modes that run or list
/// benchmarks instead of loading stored data, and baseline flags brokkr sets.
/// Past these, the comparison returns criterion's exit status: a filter
/// matching nothing exits 0, and a benchmark criterion cannot analyse is
/// logged by criterion, as under plain criterion.
const COMPARE_OVERRIDES: [&str; 9] = [
    "-h",
    "--help",
    "--test",
    "--list",
    "--profile-time",
    "--save-baseline",
    "--baseline",
    "--baseline-lenient",
    "--load-baseline",
];

/// Parsed `brokkr crit` invocation.
pub struct CritArgs {
    /// Bench target name, or `PACKAGE/TARGET`; `None` is the bare index.
    pub target: Option<String>,
    /// Measure this commit in a persistent worktree instead of the live tree.
    pub commit: Option<String>,
    /// Compare two already-stored baselines, sampling nothing.
    pub compare: Option<(String, String)>,
    /// List the baselines brokkr has recorded.
    pub baselines: bool,
    /// Explicit baseline name, required when saving from a dirty tree.
    pub name: Option<String>,
    /// Downgrade an environment mismatch from a refusal to a warning.
    pub lenient: bool,
    /// Start the label afresh with this run's measurements alone.
    pub replace: bool,
    /// Verbatim passthrough to the criterion harness.
    pub args: Vec<String>,
}

impl CritArgs {
    fn pinned_commit(
        &self,
        console: &ConsoleSession,
        build_root: &Path,
    ) -> Result<Option<crate::git::Commit>, DevError> {
        self.commit
            .as_deref()
            .map(|rev| crate::git::resolve_commit(console, build_root, rev))
            .transpose()
    }
}

/// Entry point. Startup detection is optional because `crit` also works in a
/// tree with no `brokkr.toml`; when present, it supplies the already-loaded
/// config and source provenance used by tree-state policy.
pub(crate) fn run(
    console: &ConsoleSession,
    args: &CritArgs,
    detection: Option<&crate::project::Detection>,
    run_log: Option<&crate::run_log::RunLog<'_>>,
) -> Result<(), DevError> {
    // The two roots are distinct and both matter here. `project_root` holds
    // `brokkr.toml` and anchors everything brokkr owns, including `.brokkr/`;
    // `build_root` is the working directory where cargo and git run. They
    // differ when the config sits one level *above* cwd, which is the layout
    // for driving a checkout that isn't ours - and in that layout the whole
    // point is that brokkr's state stays in the parent and the foreign repo
    // stays clean. Anchoring the baseline store to the build root would write
    // into that repo and, worse, dirty the very tree whose cleanliness decides
    // whether a baseline may be saved.
    let fallback_roots = detection
        .is_none()
        .then(crate::project::unconfigured_roots)
        .transpose()?;
    let (project, project_root, build_root, tree, keep, included_config_files) =
        match (detection, fallback_roots.as_ref()) {
            (Some(d), _) => {
                let keep = d.config.worktree_keep(&crate::config::hostname()?);
                (
                    Some(d.project.clone()),
                    &d.project_root,
                    &d.build_root,
                    crate::tree_policy::TreePolicy::of(&d.config),
                    keep,
                    d.config_sources.included().to_vec(),
                )
            }
            (None, Some((project_root, build_root))) => (
                None,
                project_root,
                build_root,
                crate::tree_policy::TreePolicy::default(),
                crate::worktree_record::DEFAULT_KEEP,
                Vec::new(),
            ),
            (None, None) => {
                return Err(DevError::Internal(
                    "crit roots were not resolved for an unconfigured tree".into(),
                ));
            }
        };
    // The project root anchors `.brokkr/bench`. Baselines from different
    // worktrees share that store, even when the config sits above a foreign
    // checkout.
    let store = Store::new(project_root.crit_home());

    // Listing what we recorded needs neither cargo nor the lock.
    if args.baselines {
        list_baselines(console, &store);
        return Ok(());
    }

    let compare = args.compare.clone();

    // Resolve the baseline name HERE, before the lock and therefore before
    // brokkr has touched the tree. Taking the lock activates the tree policy,
    // which renames `rust-toolchain.toml` to a `.brokkr-disabled` sidecar and
    // may put a filtered cargo config in place. The measurement status read
    // recognizes those edits in the build directory it is asked about, so an
    // automatic live label is checked again, dirt and HEAD, just before the
    // run and once more before publication (`check_live_label`).
    //
    // The guard exists to catch changes that make a commit hash a lie about
    // what was measured. Check before activation also for untracked local
    // pins that Git cannot verify against HEAD once brokkr moves them.
    // A `--commit` ref resolves once for the checkout and any automatic
    // measurement label, even if the ref moves while waiting.
    let pinned_commit = args.pinned_commit(console, build_root.as_path())?;
    let baseline = match (&compare, args.target.as_deref()) {
        // Comparison samples nothing, and the bare index measures nothing;
        // neither needs a name, and neither should be blocked by a dirty tree.
        (Some(_), _) | (_, None) => None,
        (None, Some(_)) => Some(resolve_baseline_name(
            console,
            build_root.as_path(),
            &included_config_files,
            detection.and_then(crate::git::sluggrs_baseline_root),
            args,
            pinned_commit.as_ref(),
        )?),
    };
    // Revisions in `--compare` name commits of the invoking checkout, never
    // of the `--commit` worktree that only supplies the harness.
    let git_root = build_root.as_path().to_path_buf();
    let live_check = (args.name.is_none() && args.commit.is_none()).then(|| LiveCheck {
        included_config_files: &included_config_files,
        approved_baseline_root: detection.and_then(crate::git::sluggrs_baseline_root),
    });

    // Under `--commit`, `with_worktree` holds the lock and moves the
    // worktree's pin aside itself, so the lock taken *inside* re-enters that
    // hold; without it, the lock taken inside is the fresh hold that moves the
    // live root's pin. Hence lock-inside-closure, not outside.
    // `with_worktree` cuts its worktree from the build root, so the tree
    // checked out is the code tree rather than the config directory above it.
    // Worktree, toolchain and target-dir narration is run-log only.
    with_worktree(
        console,
        project.as_ref(),
        project_root,
        build_root,
        // The full ID: the checkout resolves it again, to itself.
        pinned_commit.as_ref().map(crate::git::Commit::as_str),
        false,
        &tree,
        keep,
        run_log,
        |wt| {
            // The lock context's state root is the *project* root, what
            // `brokkr lock` displays. The Cargo launch checks its prepared
            // target and build directories in the tree selected here.
            let _lock = acquire_cmd_lock(console, project.as_ref(), project_root, wt, run_log)?;
            let build_root = wt.as_path();

            let (targets, workspace_root) = discover::discover_some(console, build_root)?;
            let Some(wanted) = args.target.as_deref() else {
                console.run_msg(discover::index(&targets).trim_end());
                return Ok(());
            };
            let target = discover::resolve(&targets, wanted)?;

            let result = match (&compare, &baseline) {
                (Some((a, b)), _) => {
                    let sides = Sides {
                        a,
                        b,
                        git_root: &git_root,
                    };
                    compare_baselines(console, &store, build_root, target, &sides, args, &_lock)
                }
                (None, Some(name)) => {
                    let run = Measurement {
                        build_root,
                        workspace_root: &workspace_root,
                        target,
                        baseline: name,
                        live_check: live_check.as_ref(),
                    };
                    measure(console, &store, &run, args, &_lock)
                }
                // Unreachable: a named target with no `--compare` always
                // resolved a baseline above.
                (None, None) => Ok(()),
            };
            // Under this lock. Dispatch does it for every command, but by then
            // crit's hold is gone.
            crate::front::release(console);
            result
        },
    )
}

/// What a measuring run extends, decided before anything runs.
enum Extend {
    /// A new label, or `--replace`: the stage starts empty and takes the
    /// run's own stamp. `exchange` says a current-layout home is replaced.
    Fresh { exchange: bool },
    /// An existing label with a readable stamp: the stage is seeded with its
    /// results and keeps its stamp.
    Merge { source: Source, old: stamp::Stamp },
}

/// Decide how a run measures into `baseline`. A label found only in the
/// older layout, a label whose stamp is missing or unreadable, and (later,
/// once the run's own stamp is read) one recorded under other conditions
/// are refused unless `--replace` starts it afresh: merging into them would
/// leave a stamp that does not hold for every measurement it covers.
fn plan_extension(store: &Store, baseline: &str, replace: bool) -> Result<Extend, DevError> {
    let replace_hint = "pass --replace to start it afresh with this run's measurements, or \
                        measure under another --name";
    match store.lookup(baseline)? {
        None => Ok(Extend::Fresh { exchange: false }),
        Some(source) if replace => Ok(Extend::Fresh {
            exchange: matches!(source, Source::Current(_)),
        }),
        Some(Source::Legacy { .. }) => Err(DevError::Refused(format!(
            "baseline '{baseline}' was recorded in brokkr's older shared layout, which a new \
             run never extends; {replace_hint}"
        ))),
        Some(source) => match source.read_stamp() {
            Ok(Some(old)) => Ok(Extend::Merge { source, old }),
            Ok(None) => Err(DevError::Refused(format!(
                "baseline '{baseline}' has no stamp, so nothing says how its measurements \
                 were built; {replace_hint}"
            ))),
            Err(error) => Err(DevError::Refused(format!(
                "{error}; measuring into baseline '{baseline}' would vouch for measurements \
                 nobody can check. {replace_hint}"
            ))),
        },
    }
}

/// What the live tree's dirt is read with, for an automatic live label.
/// That label promises the commit, so it is checked again under the lock.
/// A `--name` label makes no such claim, and a `--commit` label names the
/// revision brokkr admitted into its own slot.
struct LiveCheck<'a> {
    included_config_files: &'a [PathBuf],
    approved_baseline_root: Option<&'a Path>,
}

/// One measuring run: where it builds and what it saves.
struct Measurement<'a> {
    build_root: &'a Path,
    /// The Cargo workspace root, whose `Cargo.lock` the stamp reads.
    workspace_root: &'a Path,
    target: &'a BenchTarget,
    baseline: &'a str,
    live_check: Option<&'a LiveCheck<'a>>,
}

impl Measurement<'_> {
    /// For an automatic live label, refuse unless the tree is still clean at
    /// the commit the label names, `when` saying which point of the run.
    /// The checks are endpoints: the hold coordinates brokkr runs, and an
    /// edit made and undone between two of them goes unseen.
    fn check_live_label(&self, console: &ConsoleSession, when: &str) -> Result<(), DevError> {
        let Some(check) = self.live_check else {
            return Ok(());
        };
        check_baseline_head(console, self.build_root, self.baseline)?;
        let dirty = is_dirty(
            console,
            self.build_root,
            check.included_config_files,
            check.approved_baseline_root,
        )?;
        check_baseline_head(console, self.build_root, self.baseline)?;
        if dirty {
            return Err(DevError::Preflight(vec![
                format!(
                    "the tree changed {when}, so commit {} would not identify what was \
                     measured; nothing published",
                    self.baseline
                ),
                "name this baseline with `--name <label>`, or commit first".into(),
            ]));
        }
        Ok(())
    }
}

/// Sample the current tree (or the `--commit` worktree) into a named baseline.
fn measure(
    console: &ConsoleSession,
    store: &Store,
    run: &Measurement<'_>,
    args: &CritArgs,
    lock: &crate::lockfile::LockGuard,
) -> Result<(), DevError> {
    // Under the hold `lock` is a guard of, before anything is sampled.
    crate::serve::refuse_measurement(console, "a criterion sampling run")?;

    let (target, baseline) = (run.target, run.baseline);
    let extend = plan_extension(store, baseline, args.replace)?;
    store.fresh_stage(console)?;
    let result = measure_staged(console, store, run, args, &extend, lock);
    if result.is_err() {
        store.discard_stage(console);
    }
    let saved = result?;
    console.bench_msg(&format!(
        "saved {saved} benchmark{} into baseline '{baseline}' - compare with \
         `brokkr crit {} --compare {baseline} <other>`",
        if saved == 1 { "" } else { "s" },
        target.selector()
    ));
    Ok(())
}

/// The run inside the fresh stage `measure` made, up to and including the
/// publishing rename.
fn measure_staged(
    console: &ConsoleSession,
    store: &Store,
    run: &Measurement<'_>,
    args: &CritArgs,
    extend: &Extend,
    lock: &crate::lockfile::LockGuard,
) -> Result<usize, DevError> {
    let (build_root, target, baseline) = (run.build_root, run.target, run.baseline);
    let stage = &store.stage();
    let criterion_dir = Store::criterion_of(stage);
    let mut criterion_args = vec!["--save-baseline".to_owned(), baseline.to_owned()];
    criterion_args.extend(args.args.iter().cloned());
    let launch = prepare_bench(console, &criterion_dir, build_root, target, &criterion_args)?;
    let mut new = stamp::Stamp::capture(
        console,
        build_root,
        crate::rustflags::EffectiveEnv::full(launch.inputs.env()),
    )?;

    // A merged label keeps the stamp it has: every field it records holds
    // for every result it already covers, and is required to hold for this
    // run's too, so the stamp stays true of the whole label at every step.
    // A field it lacks stays unjudged; `--replace` is how a label gains it.
    let exchange = match extend {
        Extend::Fresh { exchange } => *exchange,
        Extend::Merge { source, old } => {
            let unmet = old.unmet_by(&new);
            if !unmet.is_empty() {
                let mut lines = vec![format!(
                    "baseline '{baseline}' was measured under other conditions; adding to it \
                     would mix them:"
                )];
                for (field, recorded, now) in &unmet {
                    let now = now.as_deref().unwrap_or("(not read)");
                    lines.push(format!("  {field}: recorded {recorded} / now {now}"));
                }
                lines.push(
                    "pass --replace to start it afresh, or measure under another --name".into(),
                );
                return Err(DevError::Preflight(lines));
            }
            let results = store::project(&source.criterion_root(), baseline)?;
            let plan: Vec<_> = results.iter().map(|r| (r, baseline)).collect();
            store::place(&criterion_dir, &plan)?;
            true
        }
    };
    // As close to the spawn as the run allows: the lock wait, discovery and
    // launch preparation can all outlast the status read before the lock.
    run.check_live_label(console, "while waiting to measure")?;
    console.bench_msg(&format!(
        "measuring {} into baseline '{baseline}'",
        target.name
    ));
    run_bench(console, &launch, build_root, lock)?;
    run.check_live_label(console, "during the measurement")?;

    // Read after the build, since Cargo may amend the lockfile while it
    // resolves; at the workspace root Cargo reported, whatever seeded it.
    let lockfile = crate::worktree_lock::lockfile_digest(
        console,
        &run.workspace_root.join(crate::worktree_lock::ROOT_LOCKFILE),
    );
    let stamp = match extend {
        Extend::Fresh { .. } => {
            new.record_lockfile(lockfile);
            &new
        }
        Extend::Merge { old, .. } => {
            if let Some((recorded, now)) = old.lockfile_unmet_by(lockfile.as_deref()) {
                return Err(DevError::Preflight(vec![
                    format!(
                        "baseline '{baseline}' was measured with other Cargo.lock bytes after \
                         its runs; adding to it would mix them:"
                    ),
                    format!(
                        "  {}: recorded {recorded} / now {}",
                        stamp::CARGO_LOCK,
                        now.unwrap_or("(not read)")
                    ),
                    "nothing published. Pass --replace to start it afresh, or measure under \
                     another --name"
                        .into(),
                ]));
            }
            old
        }
    };

    // Criterion exits 0 when a filter matches no benchmark, so success alone
    // does not mean anything was saved.
    let saved = store::saved_results(stage, baseline)?;
    if saved == 0 {
        return Err(DevError::Refused(format!(
            "the benchmark saved nothing into baseline '{baseline}' from {}; nothing \
             published. Check that the arguments after `--` match a benchmark",
            target.name
        )));
    }
    // Written after the child and its checks, so nothing it did reaches the
    // stamp; the writer replaces whatever stands at the path.
    stamp::write_file(console, &Store::stamp_of(stage), stamp)?;
    store.publish(console, baseline, exchange)?;
    Ok(saved)
}

/// The two sides of `--compare` and the checkout their revisions name.
struct Sides<'a> {
    a: &'a str,
    b: &'a str,
    git_root: &'a Path,
}

/// Diff two stored baselines without sampling.
fn compare_baselines(
    console: &ConsoleSession,
    store: &Store,
    build_root: &Path,
    target: &BenchTarget,
    sides: &Sides<'_>,
    args: &CritArgs,
    lock: &crate::lockfile::LockGuard,
) -> Result<(), DevError> {
    // Criterion modes that run or list benchmarks instead of comparing, and
    // baseline flags that would override the ones brokkr sets, would make a
    // successful exit mean something other than a comparison.
    if let Some(flag) = args.args.iter().find(|a| {
        let flag = a.split_once('=').map_or(a.as_str(), |(f, _)| f);
        COMPARE_OVERRIDES.contains(&flag)
    }) {
        return Err(DevError::Refused(format!(
            "`{flag}` after `--` would stop --compare from comparing the stored baselines"
        )));
    }
    // Resolved under the lock, so no measuring run publishes in between.
    let (a, source_a) = resolve_stored_baseline(console, store, sides.git_root, sides.a)?;
    let (b, source_b) = resolve_stored_baseline(console, store, sides.git_root, sides.b)?;
    check_environments(console, (&a, &source_a), (&b, &source_b), args.lenient)?;

    let stage = store.fresh_stage(console)?;
    let result = (|| {
        let results_a = store::project(&source_a.criterion_root(), &a)?;
        let results_b = store::project(&source_b.criterion_root(), &b)?;
        // Criterion takes `BENCH/brokkr-a` existing to mean side A has a
        // result for `BENCH`. A benchmark whose own path has a component of
        // that name would create the directory for another benchmark and
        // let a comparison pass without its reference.
        if let Some(clash) = results_a.iter().chain(&results_b).find(|r| {
            r.bench()
                .components()
                .any(|c| c.as_os_str() == SIDE_A || c.as_os_str() == SIDE_B)
        }) {
            return Err(DevError::Refused(format!(
                "benchmark path {} uses a name brokkr reserves for comparing ({SIDE_A}, \
                 {SIDE_B}); these baselines cannot be compared through brokkr",
                output::path(clash.bench())
            )));
        }
        let mut plan: Vec<_> = results_a.iter().map(|r| (r, SIDE_A)).collect();
        plan.extend(results_b.iter().map(|r| (r, SIDE_B)));
        store::place(&Store::criterion_of(&stage), &plan)?;

        // `--load-baseline` supplies the *new* side from storage; `--baseline`
        // is the reference. So `--compare A B` reads "B against A", matching
        // the argument order of `brokkr results --compare`.
        let mut criterion_args = vec![
            "--load-baseline".to_owned(),
            SIDE_B.to_owned(),
            "--baseline".to_owned(),
            SIDE_A.to_owned(),
        ];
        criterion_args.extend(args.args.iter().cloned());
        let launch = prepare_bench(
            console,
            &Store::criterion_of(&stage),
            build_root,
            target,
            &criterion_args,
        )?;
        stamp::check_criterion_home(
            build_root,
            crate::rustflags::EffectiveEnv::full(launch.inputs.env()),
        )?;
        console.bench_msg(&format!(
            "comparing '{b}' ({SIDE_B}) against '{a}' ({SIDE_A}) (no sampling)"
        ));
        run_bench(console, &launch, build_root, lock)
    })();
    store.discard_stage(console);
    result
}

/// The recorded baseline `name` refers to, and where it is.
///
/// An exact label wins, in either layout. A revision, read in the invoking
/// checkout, looks up the full object id first, then historical labels that
/// uniquely abbreviate that object in this repo.
fn resolve_stored_baseline(
    console: &ConsoleSession,
    store: &Store,
    git_root: &Path,
    name: &str,
) -> Result<(String, Source), DevError> {
    // Only a spelling that can be a label is looked up as one; a revision
    // such as `feature/x` goes straight to Git.
    if stamp::validate_label(name).is_ok()
        && let Some(source) = store.lookup(name)?
    {
        return Ok((name.to_owned(), source));
    }
    let missing = || {
        DevError::Refused(format!(
            "no baseline '{name}' recorded; `brokkr crit --baselines` lists what exists"
        ))
    };
    let Ok(commit) = crate::git::resolve_commit(console, git_root, name) else {
        return Err(missing());
    };
    if let Some(source) = store.lookup(commit.as_str())? {
        return Ok((commit.as_str().to_owned(), source));
    }
    let short = commit.short();
    if crate::git::uniquely_abbreviates(console, git_root, short.as_str(), &commit)
        && let Some(source) = store.lookup(short.as_str())?
    {
        return Ok((short.as_str().to_owned(), source));
    }
    let legacy: Vec<String> = store
        .names()
        .into_iter()
        .filter(|n| {
            n.len() >= 4
                && n.bytes().all(|b| b.is_ascii_hexdigit())
                && n.as_str() != short.as_str()
                && commit.as_str().starts_with(n.as_str())
                && crate::git::uniquely_abbreviates(console, git_root, n, &commit)
        })
        .collect();
    match legacy.as_slice() {
        [one] => match store.lookup(one)? {
            Some(source) => Ok((one.clone(), source)),
            None => Err(missing()),
        },
        [] => Err(missing()),
        many => Err(DevError::Refused(format!(
            "'{name}' matches several recorded baselines ({}); name one exactly",
            many.join(", ")
        ))),
    }
}

/// Refuse a comparison across differing build environments.
///
/// Fails closed: both sources were found, so a stamp that cannot be read now
/// (permissions, I/O, malformed, missing) is a comparability question left
/// unanswered, not a pass. `--lenient` downgrades that to a warning exactly
/// as it does a mismatch.
fn check_environments(
    console: &ConsoleSession,
    (a, source_a): (&str, &Source),
    (b, source_b): (&str, &Source),
    lenient: bool,
) -> Result<(), DevError> {
    let read = |name: &str, source: &Source| -> Result<stamp::Stamp, DevError> {
        source.read_stamp()?.ok_or_else(|| {
            DevError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("baseline '{name}' has no stamp"),
            ))
        })
    };
    let (sa, sb) = match (read(a, source_a), read(b, source_b)) {
        (Ok(sa), Ok(sb)) => (sa, sb),
        (Err(e), _) | (_, Err(e)) => {
            if lenient {
                console.warn(&format!(
                    "{e}\ncomparing anyway (--lenient); build environments were not checked"
                ));
                return Ok(());
            }
            return Err(DevError::Preflight(vec![
                e.to_string(),
                "the build environments cannot be checked, so a delta is not \
                 attributable to the code. Fix the stamp, or pass --lenient to \
                 compare regardless"
                    .into(),
            ]));
        }
    };
    // Lockfile bytes legitimately differ between two commits, so they are a
    // note, not a refusal: the delta may come from dependency resolution.
    let (lockfile, diffs): (Vec<_>, Vec<_>) = sa
        .differences(&sb)
        .into_iter()
        .partition(|(field, _, _)| field == stamp::CARGO_LOCK);
    if !lockfile.is_empty() {
        console.warn(&format!(
            "'{a}' and '{b}' read different Cargo.lock bytes after their runs; dependency \
             resolution may account for part of the delta"
        ));
    }
    if diffs.is_empty() {
        return Ok(());
    }

    let mut lines = vec![format!(
        "'{a}' and '{b}' were measured under different conditions:"
    )];
    for (field, mine, theirs) in &diffs {
        lines.push(format!("  {field}: {a}={mine} / {b}={theirs}"));
    }
    if lenient {
        lines.push("comparing anyway (--lenient); the delta may be an artefact".into());
        console.warn(&lines.join("\n"));
        return Ok(());
    }
    lines.push(
        "a delta across these is not attributable to the code. Re-measure one \
         side, or pass --lenient to compare regardless"
            .into(),
    );
    Err(DevError::Preflight(lines))
}

/// Decide what to call the baseline this run produces.
///
/// A clean tree names itself: the full object id is stable, unique, and
/// reproducible from the git log. A dirty tree has no such name - and the
/// obvious fallback of `<hash>-dirty` is the worst option available, because
/// the edit-measure-edit-measure loop is the most common way to use this
/// command and every iteration would silently overwrite the last. So a dirty
/// tree must be named explicitly. `--name` is also how you label a baseline
/// you want to keep for reasons git can't express.
/// Both git questions are asked of the *build* root: that is the repo whose
/// commit names the baseline, and whose cleanliness decides whether a name can
/// be derived at all. The config directory above it may not even be a git repo.
fn resolve_baseline_name(
    console: &ConsoleSession,
    build_root: &Path,
    included_config_files: &[PathBuf],
    approved_baseline_root: Option<&Path>,
    args: &CritArgs,
    pinned_commit: Option<&crate::git::Commit>,
) -> Result<String, DevError> {
    if let Some(name) = &args.name {
        stamp::validate_label(name)?;
        stamp::validate_record_label(name, false)?;
        return Ok(name.clone());
    }
    if let Some(commit) = pinned_commit {
        return Ok(commit.as_str().to_owned());
    }
    let commit = crate::git::resolve_commit(console, build_root, "HEAD")?;
    let dirty = is_dirty(
        console,
        build_root,
        included_config_files,
        approved_baseline_root,
    )?;
    // Status can read additional HEAD blobs to account for policy edits.
    // Compare full IDs after all of those reads, before trusting the sample.
    check_baseline_head(console, build_root, commit.as_str())?;
    if dirty {
        return Err(DevError::Preflight(vec![
            format!(
                "the tree has uncommitted changes, so '{}' would not \
                 identify what was measured",
                commit.short()
            ),
            "re-running after another edit would silently overwrite it".into(),
            "name this baseline with `--name <label>`, or commit first".into(),
        ]));
    }
    Ok(commit.as_str().to_owned())
}

fn check_baseline_head(
    console: &ConsoleSession,
    build_root: &Path,
    expected: &str,
) -> Result<(), DevError> {
    let head = crate::git::resolve_commit(console, build_root, "HEAD")?;
    if head.as_str() != expected {
        return Err(DevError::Preflight(vec![format!(
            "HEAD changed from {expected} to {head} while preparing the baseline. Retry the run."
        )]));
    }
    Ok(())
}

/// True when a source or build-input change keeps a commit from naming the
/// measured binary. The shared tree snapshot also ignores prose, config
/// outputs, sluggrs approvals, and an unchanged toolchain pin moved aside
/// by brokkr.
fn is_dirty(
    console: &ConsoleSession,
    build_root: &Path,
    included_config_files: &[PathBuf],
    approved_baseline_root: Option<&Path>,
) -> Result<bool, DevError> {
    crate::git::TreeState::read_for_measurement(
        console,
        build_root,
        included_config_files,
        approved_baseline_root,
    )
    .map(|state| state.for_measurement(console))
    .ok_or_else(|| {
        DevError::Preflight(vec![format!(
            "could not determine git status for {}",
            crate::output::path(build_root)
        )])
    })
}

/// Print the recorded baselines and the environment each was taken under.
/// Unlocked and best effort: a run publishing meanwhile can be missed.
fn list_baselines(console: &ConsoleSession, store: &Store) {
    let names = store.names();
    if names.is_empty() {
        console.run_msg("no baselines recorded; `brokkr crit <target>` measures one");
        return;
    }

    let mut msg = format!("{} baselines:\n", names.len());
    for name in &names {
        let summary = match store.lookup(name).and_then(|s| match s {
            Some(source) => source.read_stamp(),
            None => Ok(None),
        }) {
            Ok(Some(s)) => s.render().lines().collect::<Vec<_>>().join(", "),
            Ok(None) => "(no stamp)".to_owned(),
            Err(e) => format!("(unreadable: {e})"),
        };
        msg.push_str(&format!("  {name}  {summary}\n"));
    }
    console.run_msg(msg.trim_end());
}

/// One benchmark run, prepared once: how it is built, what criterion is told,
/// and the frozen environment that the stamp, the build and the benchmark all
/// read, `[cargo_env]` evaluated with it.
struct BenchLaunch {
    build: Vec<String>,
    /// What brokkr itself changed in the environment.
    changes: Vec<(String, String)>,
    owner: crate::front::Owner,
    criterion_args: Vec<String>,
    inputs: CargoInputs,
    // Covers the `[cargo_env]` evaluation as well as the run.
    _interrupts: crate::shutdown::SigtermGuard,
}

fn prepare_bench(
    console: &ConsoleSession,
    criterion_home: &Path,
    build_root: &Path,
    target: &BenchTarget,
    criterion_args: &[String],
) -> Result<BenchLaunch, DevError> {
    let mut env = vec![(
        stamp::CRITERION_HOME.into(),
        criterion_home.display().to_string(), // display-contract: Criterion environment value
    )];
    env.extend(crate::build_purpose::environment::worktree_env(
        console, build_root,
    )?);
    let shape = crate::build_purpose::resolve(crate::build_purpose::Request {
        purpose: crate::build_purpose::Purpose::Crit,
        profile: crate::build_purpose::Profile::Bench,
        packages: vec!["-p".into(), target.package.clone()],
        features: crate::build_purpose::Features::default(),
        resolve: Vec::new(),
        targets: vec!["--bench".into(), target.name.clone()],
        env,
    });
    // What `cargo bench --no-run` builds.
    let mut build: Vec<String> = ["test", "--no-run", "--profile", "bench"]
        .map(str::to_owned)
        .to_vec();
    build.extend(shape.args);
    if let Some((_, dir)) = shape.env.iter().find(|(key, _)| key == "CARGO_TARGET_DIR") {
        console.detail(&format!("isolating worktree build target dir -> {dir}"));
    }
    let interrupts = crate::shutdown::SigtermGuard::install(console);
    let inputs = CargoInputs::prepare(console, &build, build_root, &shape.env)?;
    // `[cargo_env]` may name the variable too; criterion must get the home
    // brokkr staged and checked, or it writes or reads somewhere else.
    let frozen = crate::rustflags::EffectiveEnv::full(inputs.env()).get_os(stamp::CRITERION_HOME);
    if frozen.as_deref() != Some(criterion_home.as_os_str()) {
        return Err(DevError::Refused(format!(
            "[cargo_env] sets or removes {}; criterion would not use the baseline home \
             brokkr prepared. Remove that entry",
            stamp::CRITERION_HOME
        )));
    }
    Ok(BenchLaunch {
        build,
        changes: shape.env,
        // Each target keeps its latest build.
        owner: crate::front::Owner::command(&format!("crit {}", target.selector()), ""),
        criterion_args: criterion_args.to_vec(),
        inputs,
        _interrupts: interrupts,
    })
}

/// Build the benchmark and run it with stdio inherited.
///
/// The run goes through the protected passthrough runner, not a bare `Command`:
/// a bench is the longest-running child brokkr spawns, so it is the worst one to
/// leave unkillable. Without this its PID never reaches the lockfile, so
/// `brokkr lock` can't show it and `kill --hard` can't target it, and a SIGTERM
/// to brokkr orphans a benchmark that then runs on unattended.
fn run_bench(
    console: &ConsoleSession,
    launch: &BenchLaunch,
    build_root: &Path,
    lock: &crate::lockfile::LockGuard,
) -> Result<(), DevError> {
    let program = build_bench(console, launch, build_root, lock)?;
    let mut env = launch.inputs.env().clone();
    for (name, value) in &program.env {
        match value {
            Some(value) => env.insert(name.into(), value.into()),
            None => env.remove(std::ffi::OsStr::new(name)),
        };
    }
    let Some((executable, args)) = program.argv.split_first() else {
        return Err(DevError::Internal("a benchmark has no command".into()));
    };
    // `cargo bench` puts this flag first.
    let args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(["--bench"])
        .chain(launch.criterion_args.iter().map(String::as_str))
        .collect();
    let out = output::child::run_passthrough_full_env(
        console,
        Path::new(executable),
        &args,
        &program.cwd,
        &env,
        lock,
    )?;
    if out
        .failed_code(crate::output::child::Exits::SUCCESS)
        .is_some()
    {
        // Criterion owns these inherited streams. Its exit status is
        // sufficient for the verdict even when it printed nothing.
        return Err(DevError::ExitCode(crate::error::EXIT_FAILURE));
    }
    Ok(())
}

/// Build the benchmark, and say how to start it.
fn build_bench(
    console: &ConsoleSession,
    launch: &BenchLaunch,
    build_root: &Path,
    lock: &crate::lockfile::LockGuard,
) -> Result<brokkr_build_plan::Launch, DevError> {
    let command = format!("cargo {}", launch.build.join(" "));
    console.build_msg(&command);
    let args: Vec<&str> = launch.build.iter().map(String::as_str).collect();
    let changes: Vec<(&str, &str)> = launch
        .changes
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let built = crate::front::run(
        console,
        &crate::front::Call {
            prepared: Some(launch.inputs.env()),
            hold: Some(lock),
            ..crate::front::Call::new(&args, build_root, &changes, launch.owner.clone())
        },
    )?;
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    if !built.captured.success() {
        let stderr = String::from_utf8_lossy(&built.captured.stderr);
        return Err(DevError::ReportedDiagnostic(console.report_errors([
            format!("`{command}` failed"),
            stderr.trim_end().to_owned(),
        ])));
    }
    let mut programs = built.outcome.map_or_else(Vec::new, |o| o.programs);
    match (programs.pop(), programs.is_empty()) {
        (Some(program), true) => Ok(program),
        _ => Err(DevError::Internal(format!(
            "`{command}` did not build exactly one benchmark"
        ))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn args(name: Option<&str>) -> CritArgs {
        CritArgs {
            target: Some("sample".into()),
            commit: name.is_none().then(|| "sample-ref".into()),
            compare: None,
            baselines: false,
            name: name.map(str::to_owned),
            lenient: false,
            replace: false,
            args: Vec::new(),
        }
    }

    #[test]
    fn colliding_short_ids_get_distinct_automatic_baseline_names() {
        let console = &crate::output::ConsoleSession::new();
        let first: crate::git::Commit = format!("012345678{}", "a".repeat(31))
            .parse()
            .expect("first id");
        let second: crate::git::Commit = format!("012345678{}", "b".repeat(31))
            .parse()
            .expect("second id");
        assert_eq!(first.short(), second.short());

        for commit in [&first, &second] {
            let name = resolve_baseline_name(
                console,
                Path::new("."),
                &[],
                None,
                &args(None),
                Some(commit),
            )
            .expect("automatic baseline name");
            assert_eq!(name, commit.as_str());
        }
    }

    /// `--name` caps a new recording at 200 bytes, while a longer label already
    /// in the store still resolves for a comparison.
    #[test]
    fn the_label_cap_binds_new_recordings_only() {
        let console = &crate::output::ConsoleSession::new();
        let long = "a".repeat(201);
        let at_limit = "a".repeat(200);
        assert_eq!(
            resolve_baseline_name(
                console,
                Path::new("."),
                &[],
                None,
                &args(Some(&at_limit)),
                None
            )
            .unwrap(),
            at_limit
        );
        assert!(matches!(
            resolve_baseline_name(console, Path::new("."), &[], None, &args(Some(&long)), None),
            Err(DevError::Refused(_))
        ));

        let state = crate::test_scratch::SCRATCH.dir("crit_cmd", "long_label");
        let home = state.join("bench").join("labels").join(&long);
        std::fs::create_dir_all(&home).unwrap();
        stamp::write_file(
            console,
            &Store::stamp_of(&home),
            &stamp::Stamp::parse("rustc=1\n").unwrap(),
        )
        .unwrap();
        let store = Store::new(state.join("bench"));
        let (found, _) = resolve_stored_baseline(console, &store, Path::new("."), &long).unwrap();
        assert_eq!(found, long);
    }

    /// An operator label cannot take a full commit id or a directory
    /// criterion writes itself.
    #[test]
    fn an_operator_label_cannot_claim_an_automatic_name() {
        let console = &crate::output::ConsoleSession::new();
        for bad in ["a".repeat(40), "new".to_owned(), "change".to_owned()] {
            assert!(matches!(
                resolve_baseline_name(console, Path::new("."), &[], None, &args(Some(&bad)), None),
                Err(DevError::Refused(_))
            ));
        }
    }

    /// A label only the older layout holds, or one with no stamp, is refused
    /// unless replaced; a readable one merges.
    #[test]
    fn extension_refuses_what_a_stamp_cannot_cover() {
        let state = crate::test_scratch::SCRATCH.dir("crit_cmd", "extension");
        let home = state.join("bench");
        let store = Store::new(home.clone());
        assert!(matches!(
            plan_extension(&store, "x", false).unwrap(),
            Extend::Fresh { exchange: false }
        ));

        std::fs::create_dir_all(home.join("stamps")).unwrap();
        std::fs::write(home.join("stamps/old.txt"), "k=1\n").unwrap();
        assert!(matches!(
            plan_extension(&store, "old", false),
            Err(DevError::Refused(_))
        ));
        assert!(matches!(
            plan_extension(&store, "old", true).unwrap(),
            Extend::Fresh { exchange: false }
        ));

        std::fs::create_dir_all(home.join("labels/bare")).unwrap();
        assert!(matches!(
            plan_extension(&store, "bare", false),
            Err(DevError::Refused(_))
        ));
        assert!(matches!(
            plan_extension(&store, "bare", true).unwrap(),
            Extend::Fresh { exchange: true }
        ));

        std::fs::write(home.join("labels/bare/stamp.txt"), "k=1\n").unwrap();
        assert!(matches!(
            plan_extension(&store, "bare", false).unwrap(),
            Extend::Merge { .. }
        ));
        std::fs::write(home.join("labels/bare/stamp.txt"), "garbage\n").unwrap();
        assert!(matches!(
            plan_extension(&store, "bare", false),
            Err(DevError::Refused(_))
        ));
    }
}
