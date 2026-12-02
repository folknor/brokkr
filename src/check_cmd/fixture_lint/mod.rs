//! The fixture-lint phase: prove clippy's `disallowed_*` lints actually fire.
//!
//! Those lints fail open. A configured path that no longer resolves (an item
//! moved, a typo) seals nothing, and a nested `clippy.toml` silently shadows
//! the root one. Nothing in the product build can notice. The only proof is
//! to lint a fixture crate that calls the sealed items and require the
//! diagnostics to appear - so this phase lints an in-tree fixture, once per
//! configured environment variant, and holds the result to a manifest.
//!
//! WHAT A GREEN RUN CLAIMS, per variant: the fixture's selected target was
//! analysed to completion (a successful, freshly compiled clippy run - its
//! artifact present with `fresh: false`), every manifest file was compiled
//! unconditionally (the strict module walk), every expected diagnostic
//! appeared in its file naming its item, and nothing else in a fixture file
//! fired. Expected diagnostics are therefore WARNINGS: rustc emits no
//! artifact after an error, so a deny-level run cannot prove completion.
//! Whether a lint is denied in the product is the product clippy phase's
//! question, not this one.
//!
//! FRESHNESS. Cargo replays a fresh unit's cached diagnostics, so variant two
//! could silently report variant one's output if clippy did not fingerprint
//! the variable that differs. Every variant therefore cleans the fixture
//! package first (in the same environment and target dir) and requires the
//! artifact to be non-fresh - an execution contract, not a toolchain
//! assumption.
//!
//! `--no-deps`: only the fixture is clippy-analysed. Product crates it
//! depends on are path dependencies, which would otherwise be linted too -
//! under the variant's `CLIPPY_CONF_DIR`, or their own config discovery -
//! and could fail the run before the fixture is reached.

use crate::output::ConsoleSession;
mod lock;
mod manifest;
mod walk;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::cargo::metadata::{self, Query};
use crate::config::FixtureLint;
use crate::error::DevError;
use crate::output;

use super::{Phase, PhaseFailure, TargetClass, cargo_line, fmt_wall, phase_elapsed};

/// Run every selected `[[fixture_lint]]` entry; each failure is reported as
/// it is found and the phase fails once at the end.
pub(super) fn run_fixture_lint_phase(
    console: &ConsoleSession,
    project_root: &Path,
    fixtures: &[FixtureLint],
    commands: bool,
) -> Result<(), PhaseFailure> {
    let seed_journal = lock::SeedJournal::for_checkout(project_root).map_err(|error| {
        DevError::io_at(
            "cannot locate the fixture seed journal for",
            project_root,
            error,
        )
    })?;
    seed_journal.recover(console).map_err(DevError::from)?;
    if fixtures.is_empty() {
        console.detail(
            "fixture-lint: not applicable (no [[fixture_lint]] entry runs under this claim)",
        );
        return Ok(());
    }
    let mut ok = true;
    let mut summaries = Vec::new();
    for f in fixtures {
        match lint_fixture(console, project_root, f, &seed_journal, commands)? {
            Some(summary) => summaries.push(summary),
            None => ok = false,
        }
    }
    if !ok {
        return Err(PhaseFailure::Findings(Phase::FixtureLint));
    }
    console.run_msg(&format!(
        "fixture-lint: ok ({}) in {}",
        summaries.join("; "),
        fmt_wall(phase_elapsed())
    ));
    Ok(())
}

/// The fixture's one package and the production target the lint selects.
struct Fixture {
    dir: PathBuf,
    root_id: crate::cargo::metadata::PackageId,
    root_name: String,
    /// `--lib` or `--bin NAME`.
    selector: Vec<String>,
    /// The target's name and root source file.
    target: (String, PathBuf),
    class: TargetClass,
}

fn fail(console: &ConsoleSession, name: &str, msg: &str) {
    super::conventions::print_gate_error(console, Phase::FixtureLint, Some(name), msg, |_| {});
}

/// Label the working directory because the main and fixture resolves use
/// identical arguments. A cached workspace query can reuse an earlier probe.
fn metadata_line(
    console: &ConsoleSession,
    commands: bool,
    query: &Query,
    dir: &Path,
    name: &str,
    env: &[(&str, &str)],
) {
    cargo_line(
        console,
        commands,
        &format!("{} # fixture-lint {name:?}", query.command_line(dir, env)),
    );
}

/// Let cargo resolve a seeded lock once, unlocked, to add fixture entries
/// and prune unused packages. `Ok(false)` when a failure was reported.
fn resolve_seed(
    console: &ConsoleSession,
    f: &FixtureLint,
    dir: &Path,
    env: &[(&str, &str)],
    journal: &std::fs::File,
    commands: bool,
) -> Result<bool, DevError> {
    use crate::process::spawn::{self, ChildPolicy};

    let query = Query::resolving();
    metadata_line(console, commands, &query, dir, &f.name, env);
    let args = query.cargo_args();
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = ChildPolicy::plain_command("cargo");
    cmd.args(&arg_refs)
        .current_dir(dir)
        .envs(env.iter().copied());
    let profile = output::SpawnProfile::Cargo {
        phase: Some(Phase::FixtureLint),
    };
    let admission = crate::cargo_env::apply(console, &mut cmd, profile, &arg_refs, Some(dir), env)?;
    let env = spawn::freeze_env(cmd, admission);
    let isolation = crate::shutdown::ChildIsolation::Inherit;
    let mut cmd = ChildPolicy::full_env("cargo", &arg_refs, Some(dir), &env, isolation);
    let _inherited_journal = lock::inherit_journal_lock(&mut cmd.inner, journal)?;
    let prep = output::child::run_captured_full_env(
        console,
        cmd,
        None,
        isolation,
        output::child::ChildOptions::CARGO,
    )?;
    if prep.success() {
        return Ok(true);
    }
    fail(
        console,
        &f.name,
        &format!(
            "resolving the seeded lock failed:\n{}",
            String::from_utf8_lossy(&prep.stderr).trim_end()
        ),
    );
    Ok(false)
}

/// Lint one fixture under every variant. `Ok(Some(summary))` on a pass,
/// `Ok(None)` on reported findings, `Err` on an operational failure.
fn lint_fixture(
    console: &ConsoleSession,
    project_root: &Path,
    f: &FixtureLint,
    seed_journal: &lock::SeedJournal,
    commands: bool,
) -> Result<Option<String>, DevError> {
    console.status(&format!("fixture-lint {}", f.name));
    let preflight = match preflight(console, project_root, f) {
        Ok(preflight) => preflight,
        Err(findings) => {
            for finding in findings {
                fail(console, &f.name, &finding);
            }
            return Ok(None);
        }
    };
    let dir = &preflight.dir;
    let workspace_query = Query::workspace();
    metadata_line(
        console,
        commands,
        &workspace_query,
        project_root,
        &f.name,
        &[],
    );
    let workspace = metadata::load(console, project_root, workspace_query, &[], None)?;
    let target_dir = crate::isolated_target::path(
        Path::new(&workspace.target_directory),
        &crate::target_namespace::fixture_leaf(&f.name),
    );
    // Every variant builds here: the loader refuses a variant's own
    // `CARGO_TARGET_DIR`.
    crate::isolated_target::claim(console, &target_dir)?;
    let target_env = target_dir.to_string_lossy().into_owned();
    let env = crate::build_purpose::environment::isolated_dir_env(
        target_env.as_str(),
        crate::startup::var_os,
    )
    .collect::<Vec<_>>();

    let main_query = Query {
        locked: true,
        ..Query::resolving()
    };
    metadata_line(console, commands, &main_query, project_root, &f.name, &[]);
    let main_meta = metadata::load(
        console,
        project_root,
        main_query,
        &[],
        Some(Phase::FixtureLint),
    )?;
    let inputs = FixtureInputs {
        project_root,
        preflight: &preflight,
        target_dir: &target_dir,
        target_env: &target_env,
        env: &env,
        main_meta: &main_meta,
        commands,
    };
    if !f.seed_lock {
        return validate_fixture(console, f, &inputs, None);
    }
    let main_lock_path = Path::new(&main_meta.workspace_root).join("Cargo.lock");
    let main_lock = match lock::read_lock(&main_lock_path) {
        Ok(lock) => lock,
        Err(error) => {
            let path = output::path(&main_lock_path);
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                format!("seed_lock: no main lock at {path}")
            } else {
                format!("seed_lock: cannot read main lock at {path}: {error}")
            };
            fail(console, &f.name, &message);
            return Ok(None);
        }
    };
    let main_packages = match lock::sourced_packages(&main_lock) {
        Ok(packages) => packages,
        Err(error) => {
            fail(
                console,
                &f.name,
                &format!(
                    "seed_lock: main lock at {}: {error}",
                    output::path(&main_lock_path)
                ),
            );
            return Ok(None);
        }
    };
    // A detached fixture copy would change Cargo and Clippy config discovery
    // and break manifest-relative dependencies on sibling project crates.
    lock::with_seed(
        console,
        seed_journal,
        dir,
        main_lock.as_bytes(),
        &f.name,
        |journal| {
            if !resolve_seed(console, f, dir, &env, journal, commands)? {
                return Ok(None);
            }
            validate_fixture(console, f, &inputs, Some(&main_packages))
        },
    )
}

struct FixtureInputs<'a> {
    project_root: &'a Path,
    preflight: &'a FixturePreflight,
    target_dir: &'a Path,
    target_env: &'a str,
    env: &'a [(&'a str, &'a str)],
    main_meta: &'a crate::cargo::metadata::CargoMetadata,
    commands: bool,
}

/// Validate the resolve and inventory, then lint every variant with `--locked`.
fn validate_fixture(
    console: &ConsoleSession,
    f: &FixtureLint,
    inputs: &FixtureInputs<'_>,
    seed_packages: Option<&lock::SourcedPackages>,
) -> Result<Option<String>, DevError> {
    let FixtureInputs {
        project_root,
        preflight,
        target_dir,
        target_env,
        env,
        main_meta,
        commands,
    } = *inputs;
    let FixturePreflight { dir, manifest } = preflight;
    // A fixture entry can reseed or restore this lock at the same path.
    // Read the graph that belongs to this entry's current lockfile.
    // Configured variants can use wrappers that only implement clean and
    // clippy. Keep metadata on the base invocation and check the observed
    // target against that snapshot.
    let fixture_query = Query {
        locked: true,
        ..Query::resolving()
    };
    metadata_line(console, commands, &fixture_query, dir, &f.name, env);
    let fixture_meta =
        metadata::load_fresh(console, dir, &fixture_query, env, Some(Phase::FixtureLint))?;
    let fixture = match shape(dir, &fixture_meta) {
        Ok(fx) => fx,
        Err(msg) => {
            fail(console, &f.name, &msg);
            return Ok(None);
        }
    };

    let mut findings: Vec<String> = Vec::new();
    if let Some(main_packages) = seed_packages {
        let fixture_lock_path = dir.join("Cargo.lock");
        let fixture_lock = lock::read_lock(&fixture_lock_path).map_err(|error| {
            DevError::io_at("cannot read fixture lock", &fixture_lock_path, error)
        })?;
        match lock::containment_failures(main_packages, &fixture_lock) {
            Ok(drift) => findings.extend(drift),
            Err(e) => findings.push(e),
        }
    }
    findings.extend(lock::path_failures(
        main_meta,
        &fixture_meta,
        &fixture.root_id,
    ));

    findings.extend(module_findings(&fixture, manifest));
    if !findings.is_empty() {
        for finding in &findings {
            fail(console, &f.name, finding);
        }
        return Ok(None);
    }
    if !lint_variants(
        console,
        project_root,
        f,
        &fixture,
        manifest,
        target_env,
        commands,
    )? {
        return Ok(None);
    }
    let expectations: usize = manifest.files.values().map(Vec::len).sum();
    let (bytes, complete) = dir_size(target_dir);
    Ok(Some(format!(
        "{}: {}, {}, {}, target {}{}",
        f.name,
        output::count(f.variants.len(), "variant"),
        output::count(manifest.files.len(), "file"),
        output::count(expectations, "expectation"),
        if complete { "" } else { "at least " },
        output::format_bytes(bytes)
    )))
}

/// Run the variants with the fixture lock held to its pre-lint entry and bytes.
fn lint_variants(
    console: &ConsoleSession,
    project_root: &Path,
    f: &FixtureLint,
    fixture: &Fixture,
    manifest: &manifest::Manifest,
    target_env: &str,
    commands: bool,
) -> Result<bool, DevError> {
    let fixture_lock_path = fixture.dir.join("Cargo.lock");
    let lock_before = lock::LockSnapshot::capture(&fixture_lock_path).map_err(|e| {
        DevError::io_at(
            "cannot snapshot the pre-lint fixture lock",
            &fixture_lock_path,
            e,
        )
    })?;
    let mut ok = true;
    for variant in &f.variants {
        let label = format!("{}/{}", f.name, variant.name);
        let invocation =
            FixtureInvocation::new(project_root, fixture, variant, target_env, commands);
        let outcome = lint_variant(console, &label, f, fixture, manifest, &invocation);
        // Check even on an operational error. Stop on drift so the next
        // variant cannot run against a different graph or undo the change.
        let unchanged = lock_before.verify_unchanged(&fixture_lock_path);
        if let Err(e) = &unchanged {
            fail(console, &label, e);
        }
        ok &= outcome?;
        if unchanged.is_err() {
            return Ok(false);
        }
    }
    Ok(ok)
}

/// Static inputs needed before any Cargo call for this fixture.
struct FixturePreflight {
    dir: PathBuf,
    manifest: manifest::Manifest,
}

fn preflight(
    console: &ConsoleSession,
    project_root: &Path,
    f: &FixtureLint,
) -> Result<FixturePreflight, Vec<String>> {
    let (dir, manifest_path) = preflight_paths(console, project_root, f).map_err(|e| vec![e])?;
    let manifest = std::fs::read_to_string(&manifest_path)
        .map_err(|e| e.to_string())
        .and_then(|text| manifest::Manifest::parse(&text))
        .map_err(|e| vec![format!("manifest {}: {e}", output::path(&f.manifest))])?;
    let disk = on_disk(&dir).map_err(|e| vec![e])?;
    let mut findings = Vec::new();
    for file in disk
        .iter()
        .filter(|file| !manifest.files.contains_key(*file))
    {
        findings.push(format!("{file} is on disk but not in the manifest"));
    }
    for file in manifest.files.keys().filter(|file| !disk.contains(*file)) {
        findings.push(format!("{file} is in the manifest but not on disk"));
    }
    if !findings.is_empty() {
        return Err(findings);
    }
    Ok(FixturePreflight { dir, manifest })
}

fn preflight_paths(
    console: &ConsoleSession,
    project_root: &Path,
    f: &FixtureLint,
) -> Result<(PathBuf, PathBuf), String> {
    let root = project_root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", output::path(project_root)))?;
    // Use the checked directory for Cargo and seeding as well as preflight.
    let resolve = |key: &str, path: &Path| {
        let path = project_root.join(path);
        let canonical = path
            .canonicalize()
            .map_err(|e| format!("`{key}` {}: {e}", output::path(&path)))?;
        if !canonical.starts_with(&root) || (key == "path" && canonical == root) {
            return Err(format!(
                "`{key}` {} resolves to {}, outside the project tree (or the root itself)",
                output::path(&path),
                output::path(&canonical)
            ));
        }
        Ok(canonical)
    };
    let dir = resolve("path", &f.path)?;
    let manifest = resolve("manifest", &f.manifest)?;
    let manifest_path = dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("{}: {e}", output::path(&manifest_path)))?;
    let toml: toml::Table =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", output::path(&manifest_path)))?;
    // Cargo allows a nonempty workspace table, for example [workspace] with
    // resolver set. Check the member count in metadata, where Cargo resolves it.
    if !["workspace", "package"]
        .iter()
        .all(|key| toml.get(*key).is_some_and(toml::Value::is_table))
    {
        return Err(format!(
            "{} must be its own single-package workspace with [package] and [workspace] tables",
            output::path(&manifest_path)
        ));
    }
    if f.seed_lock {
        // The seeded lock is a build product; committed, it would dirty the
        // tree on every run.
        let lock = f.path.join("Cargo.lock");
        let ignored = crate::git::is_ignored(
            console,
            project_root,
            &lock,
            crate::git::ReadDeadline::Unbounded,
        )
        .map_err(|e| e.to_string())?;
        if !ignored {
            return Err(format!(
                "seed_lock rewrites {} on every run, so it must be gitignored - add it to .gitignore",
                output::path(&lock)
            ));
        }
    }
    Ok((dir, manifest))
}

/// The fixture's package and selected target from its own resolve.
fn shape(dir: &Path, meta: &crate::cargo::metadata::CargoMetadata) -> Result<Fixture, String> {
    let [root_id] = meta.workspace_members.as_slice() else {
        return Err(format!(
            "the fixture workspace has {} members; it must be exactly one package",
            meta.workspace_members.len()
        ));
    };
    let pkg = meta
        .packages
        .iter()
        .find(|p| &p.id == root_id)
        .ok_or("the fixture's root package is missing from its metadata")?;
    let lib = pkg
        .targets
        .iter()
        .find(|t| TargetClass::of(&t.kind) == Some(TargetClass::Lib));
    let bins: Vec<_> = pkg
        .targets
        .iter()
        .filter(|t| TargetClass::of(&t.kind) == Some(TargetClass::Bin))
        .collect();
    let (selector, target, class) = match (lib, bins.as_slice()) {
        (Some(t), _) => (vec!["--lib".to_owned()], t, TargetClass::Lib),
        (None, [t]) => (
            vec!["--bin".to_owned(), t.name.clone()],
            *t,
            TargetClass::Bin,
        ),
        (None, _) => {
            return Err(format!(
                "the fixture needs a lib target or exactly one bin; it has {} bins and no lib",
                bins.len()
            ));
        }
    };
    Ok(Fixture {
        dir: dir.to_path_buf(),
        root_id: root_id.clone(),
        root_name: pkg.name.clone(),
        selector,
        target: (target.name.clone(), PathBuf::from(&target.src_path)),
        class,
    })
}

/// Fixture-relative, forward-slash spelling of a path under the fixture dir.
fn relative(dir: &Path, path: &Path) -> Option<String> {
    let dir = dir.canonicalize().ok()?;
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    relative_name(&dir, &path)
}

fn relative_name(dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(dir).ok()?;
    Some(
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// Every `.rs` file under the canonical fixture dir, except its own `target/`.
fn on_disk(dir: &Path) -> Result<BTreeSet<String>, String> {
    use std::fs;
    use std::io::ErrorKind;

    let unreadable = |path: &Path, error: std::io::Error| {
        format!("cannot inventory {}: {error}", output::path(path))
    };
    let mut out = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if !visited.insert(d.clone()) {
            continue;
        }
        let entries = fs::read_dir(&d).map_err(|e| unreadable(&d, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| unreadable(&d, e))?;
            if d == dir && entry.file_name() == "target" {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| unreadable(&path, e))?;
            let (physical, is_dir) = if kind.is_symlink() {
                match path.canonicalize() {
                    Ok(to) if to.starts_with(dir) => {
                        let meta = fs::metadata(&to).map_err(|e| unreadable(&to, e))?;
                        (to, meta.is_dir())
                    }
                    Ok(_) => continue,
                    // Keep the name of a dangling .rs entry in the inventory.
                    Err(e)
                        if e.kind() == ErrorKind::NotFound
                            || e.raw_os_error() == Some(libc::ELOOP) =>
                    {
                        (path.clone(), false)
                    }
                    Err(e) => return Err(unreadable(&path, e)),
                }
            } else {
                (path.clone(), kind.is_dir())
            };
            if is_dir {
                stack.push(physical);
            } else if path.extension().is_some_and(|x| x == "rs")
                && let Some(name) = relative_name(dir, &physical)
            {
                out.insert(name);
            }
        }
    }
    Ok(out)
}

/// Every inventoried file must be reached unconditionally from the target root.
fn module_findings(fixture: &Fixture, manifest: &manifest::Manifest) -> Vec<String> {
    let walk = walk::walk(&fixture.target.1);
    let mut findings: Vec<_> = walk
        .refusals
        .iter()
        .map(|r| format!("module walk: {r}"))
        .collect();
    // A fixture may compile a clean shared #[path] module outside its
    // inventory. Requiring the entire reached set to equal the manifest
    // would reject that layout, including unlisted modules using non-.rs names.
    let reached: BTreeSet<String> = walk
        .reached
        .iter()
        .filter_map(|p| relative_name(&fixture.dir, p))
        .collect();
    // Also catch an in-scope module introduced after the disk preflight.
    for name in reached
        .iter()
        .filter(|name| !manifest.files.contains_key(*name))
    {
        let path = Path::new(name);
        if !path.starts_with("target") && path.extension().is_some_and(|ext| ext == "rs") {
            findings.push(format!("{name} is reached but not in the manifest"));
        }
    }
    for f in manifest.files.keys().filter(|f| !reached.contains(*f)) {
        findings.push(format!(
            "{f} is not reached from {} through unconditional `mod` declarations - it may never compile",
            fixture.target.0
        ));
    }
    findings
}

/// Both commands in a variant use the same cwd, additions and removals.
struct FixtureInvocation<'a> {
    cwd: &'a Path,
    target_env: &'a str,
    values: Vec<(&'a str, String)>,
    unset: Vec<&'a str>,
    commands: bool,
}

impl<'a> FixtureInvocation<'a> {
    fn new(
        project_root: &Path,
        fixture: &'a Fixture,
        variant: &'a crate::config::FixtureVariant,
        target_env: &'a str,
        commands: bool,
    ) -> Self {
        let root = project_root.to_string_lossy();
        Self {
            cwd: &fixture.dir,
            target_env,
            values: variant
                .env
                .iter()
                .map(|(name, value)| (name.as_str(), value.replace("{root}", &root)))
                .collect(),
            unset: variant.unset.iter().map(String::as_str).collect(),
            commands,
        }
    }

    fn run(
        &self,
        console: &ConsoleSession,
        args: &[String],
    ) -> Result<output::CapturedOutput, DevError> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut values: Vec<(&str, &str)> = Vec::with_capacity(self.values.len());
        for (name, value) in &self.values {
            values.push((name, value.as_str()));
        }
        let effective = crate::rustflags::EffectiveEnv::unsetting(&values, &self.unset);
        // A variant's explicit build dir or removal keeps its old meaning.
        let target_env: &str = self.target_env;
        let mut env: Vec<(&str, &str)> =
            crate::build_purpose::environment::isolated_dir_env(target_env, |key| {
                effective.get_os(key)
            })
            .collect();
        env.extend(values.iter().copied());
        let command = output::CommandLine::cargo(self.cwd, args)
            .with_environment(env.iter().map(|&(key, _)| key), &self.unset);
        cargo_line(console, self.commands, &command);
        // Keep the shared Cargo hook on clippy for dependency build scripts.
        // Its computed values can override additions, and removals apply last.
        output::run_cargo_unsetting(
            console,
            &refs,
            self.cwd,
            &env,
            &self.unset,
            Some(Phase::FixtureLint),
        )
    }
}

/// Lint one variant. `Ok(true)` on a pass; findings are reported here.
fn lint_variant(
    console: &ConsoleSession,
    label: &str,
    f: &FixtureLint,
    fixture: &Fixture,
    manifest: &manifest::Manifest,
    invocation: &FixtureInvocation<'_>,
) -> Result<bool, DevError> {
    console.status(&format!("fixture-lint {label}"));

    let clean = invocation.run(
        console,
        &["clean".into(), "-p".into(), fixture.root_name.clone()],
    )?;
    if !clean.success() {
        fail(
            console,
            label,
            &format!(
                "cargo clean -p {} failed, so freshness cannot be guaranteed:\n{}",
                fixture.root_name,
                String::from_utf8_lossy(&clean.stderr).trim_end()
            ),
        );
        return Ok(false);
    }

    let mut args: Vec<String> = vec!["clippy".into(), "--no-deps".into(), "--locked".into()];
    args.extend(fixture.selector.iter().cloned());
    args.push("--message-format=json".into());
    args.push("--".into());
    args.extend(f.lint_args.iter().cloned());
    let captured = invocation.run(console, &args)?;
    super::runtime_budget::cargo(
        &captured,
        Some(super::Phase::FixtureLint),
        Some(captured.elapsed),
        false,
    );
    let stdout = String::from_utf8_lossy(&captured.stdout);
    let diagnostics = crate::cargo_json::parse_cargo_diagnostics(console, &stdout);

    let mut failures: Vec<String> = Vec::new();
    for d in diagnostics.iter().filter(|d| d.is_error()) {
        failures.push(format!("error: {}", d.format_one()));
    }
    if !captured.success() {
        if failures.is_empty() {
            failures.push(format!(
                "cargo clippy failed:\n{}",
                String::from_utf8_lossy(&captured.stderr).trim_end()
            ));
        }
    } else if !fresh_artifact(&stdout, fixture) {
        failures.push(format!(
            "no freshly compiled artifact for {} in the clippy stream - the variant did not analyse the fixture",
            fixture.target.0
        ));
    }

    let observed = fixture_warnings(diagnostics, fixture, manifest, &mut failures);
    failures.extend(manifest::verdict(manifest, &observed));
    for failure in &failures {
        fail(console, label, failure);
    }
    Ok(failures.is_empty())
}

/// Warnings can credit the fixture only if Cargo identifies its package.
fn fixture_warnings(
    diagnostics: Vec<crate::diagnostic::Diagnostic>,
    fixture: &Fixture,
    manifest: &manifest::Manifest,
    failures: &mut Vec<String>,
) -> Vec<manifest::Observed> {
    let root_id = fixture.root_id.to_string();
    diagnostics
        .into_iter()
        .filter(|d| !d.is_error())
        .filter_map(|d| {
            match d.package_id.as_deref() {
                Some(id) if id == root_id.as_str() => {}
                Some(id) if !id.trim().is_empty() => return None,
                _ => {
                    failures.push(format!(
                        "unattributed: {} (missing package id)",
                        d.format_one()
                    ));
                    return None;
                }
            }
            let file = d.site.as_ref().and_then(|s| {
                let p = if s.file.is_relative() {
                    fixture.dir.join(&s.file)
                } else {
                    s.file.clone()
                };
                relative(&fixture.dir, &p).filter(|r| manifest.files.contains_key(r))
            });
            let at = d.site.as_ref().map_or_else(
                || "no span".to_owned(),
                |s| format!("{}:{}", output::path(&s.file), s.line.unwrap_or(0)),
            );
            Some(manifest::Observed {
                file,
                lint: d.code,
                message: d.message,
                at,
            })
        })
        .collect()
}

/// The selected target's artifact, compiled (not replayed) and not as a test.
fn fresh_artifact(stdout: &str, fixture: &Fixture) -> bool {
    #[derive(serde::Deserialize)]
    struct Artifact {
        reason: String,
        package_id: String,
        target: Target,
        fresh: bool,
        profile: Profile,
    }
    #[derive(serde::Deserialize)]
    struct Target {
        name: String,
        kind: Vec<String>,
        src_path: Option<PathBuf>,
    }
    #[derive(serde::Deserialize)]
    struct Profile {
        test: bool,
    }
    let root = fixture.root_id.to_string();
    let (target_name, target_source) = &fixture.target;
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Artifact>(l).ok())
        .any(|a| {
            a.reason == "compiler-artifact"
                && a.package_id == root
                && &a.target.name == target_name
                && TargetClass::of(&a.target.kind) == Some(fixture.class)
                && !a.fresh
                && !a.profile.test
                && a.target.src_path.is_none_or(|path| {
                    &path == target_source
                        || path.canonicalize().is_ok_and(|physical| {
                            target_source
                                .canonicalize()
                                .is_ok_and(|expected| physical == expected)
                        })
                })
        })
}

/// Bytes observed under a directory (a report figure), and whether every
/// listing and metadata read succeeded; when one failed the total is a
/// lower bound.
fn dir_size(dir: &Path) -> (u64, bool) {
    let mut total = 0;
    let mut complete = true;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            complete = false;
            continue;
        };
        for e in entries {
            let Ok(meta) = e.and_then(|e| e.metadata().map(|meta| (e.path(), meta))) else {
                complete = false;
                continue;
            };
            let (path, meta) = meta;
            if meta.is_dir() {
                stack.push(path);
            } else {
                total += meta.len();
            }
        }
    }
    (total, complete)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn fixture(class: TargetClass) -> Fixture {
        Fixture {
            dir: PathBuf::new(),
            root_id: "path+file:///f#seal@0.0.0".into(),
            root_name: "seal".into(),
            selector: Vec::new(),
            target: ("seal".into(), PathBuf::new()),
            class,
        }
    }

    // FRESHNESS IS AN EXECUTION CONTRACT: a replayed (fresh) artifact, or a
    // test-harness compile, does not prove this variant analysed anything.
    #[test]
    fn only_a_non_fresh_non_test_artifact_of_the_target_counts() {
        let line = |fresh: bool, test: bool, kind: &str| {
            format!(
                r#"{{"reason":"compiler-artifact","package_id":"path+file:///f#seal@0.0.0","target":{{"name":"seal","kind":["{kind}"]}},"fresh":{fresh},"profile":{{"test":{test}}}}}"#
            )
        };
        let lib = fixture(TargetClass::Lib);
        let bin = fixture(TargetClass::Bin);
        assert!(fresh_artifact(&line(false, false, "lib"), &lib));
        assert!(!fresh_artifact(&line(true, false, "lib"), &lib));
        assert!(!fresh_artifact(&line(false, true, "lib"), &lib));
        assert!(!fresh_artifact(&line(false, false, "custom-build"), &lib));
        assert!(!fresh_artifact(&line(false, false, "unknown"), &lib));
        // A lib artifact does not stand in for a selected bin.
        assert!(!fresh_artifact(&line(false, false, "lib"), &bin));
        assert!(fresh_artifact(&line(false, false, "bin"), &bin));
    }

    #[test]
    fn an_artifact_must_explicitly_report_freshness_and_test_mode() {
        let lib = fixture(TargetClass::Lib);
        let base = r#"{"reason":"compiler-artifact","package_id":"path+file:///f#seal@0.0.0","target":{"name":"seal","kind":["lib"]}"#;
        for tail in [
            r#","profile":{"test":false}}"#,
            r#","fresh":false}"#,
            r#","fresh":false,"profile":{}}"#,
        ] {
            assert!(!fresh_artifact(&format!("{base}{tail}"), &lib));
        }
    }

    #[test]
    fn warnings_without_package_evidence_fail_and_dependency_warnings_are_ignored() {
        let console = &crate::output::ConsoleSession::new();
        let diagnostics = crate::cargo_json::parse_cargo_diagnostics(
            console,
            concat!(
                r#"{"reason":"compiler-message","message":{"level":"warning","message":"missing owner"}}"#,
                "\n",
                r#"{"reason":"compiler-message","package_id":"dep","message":{"level":"warning","message":"known dependency"}}"#,
            ),
        );
        let fixture = fixture(TargetClass::Lib);
        let manifest = manifest::Manifest {
            files: Default::default(),
        };
        let mut failures = Vec::new();
        assert!(fixture_warnings(diagnostics, &fixture, &manifest, &mut failures).is_empty());
        assert_eq!(failures.len(), 1);
        assert!(failures[0].starts_with("unattributed:"));
        assert!(failures[0].contains("missing package id"));
    }
}
