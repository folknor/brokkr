//! Cargo directory pins and sweep environment composition: the env every
//! cargo run of a sweep sees, the isolated directory it gets, and
//! `place_sweep_rustdocflags`, which puts a sweep's cfg rustflags into
//! rustdocflags for the rustdoc phase and every test-lane invocation.

use crate::output::ConsoleSession;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::profile::PlannedSweep;
use crate::project::Project;

/// Put artifacts and intermediates in the same persistent isolation directory.
/// Cargo expands templates in its build-dir setting, with no literal spelling
/// for braces. It also requires UTF-8 for the template and Cargo home. Keep the
/// target pin and let Cargo choose its build dir when these limits apply.
pub(crate) fn isolated_dir_env<S: AsRef<OsStr> + ?Sized>(
    dir: &S,
    env: impl FnMut(&str) -> Option<OsString>,
) -> impl Iterator<Item = (&'static str, &S)> {
    let can_pin_build_dir = dir
        .as_ref()
        .to_str()
        .is_some_and(|dir| !dir.contains(['{', '}']))
        && crate::user_dirs::cargo_home(Path::new(""), env)
            .is_ok_and(|home| home.to_str().is_some());
    [
        Some(("CARGO_TARGET_DIR", dir)),
        can_pin_build_dir.then_some(("CARGO_BUILD_BUILD_DIR", dir)),
    ]
    .into_iter()
    .flatten()
}

/// The worktree's pins for callers that discover artifacts with Cargo's
/// JSON metadata, which also has to represent the worktree paths as text.
pub(crate) fn worktree_env(
    console: &ConsoleSession,
    build_root: &Path,
) -> Result<Vec<(String, String)>, DevError> {
    match crate::worktree::isolated_target_dir(console, build_root)? {
        Some(dir) => pins_for(&dir),
        None => Ok(Vec::new()),
    }
}

/// [`worktree_env`] for workspace metadata, which describes placement but
/// authorizes no build: a tree whose slot-ness cannot be told (no worktree
/// container without HOME) gets no pins, so its `target_directory` and
/// `build_directory` are what its own config gives. Every brokkr build path
/// needs a command hold, which needs HOME, and pins through the strict
/// [`worktree_env`] or [`crate::worktree::isolated_target_dir`], so this
/// answer never places one. Unlocked read-only commands (listing, deps,
/// `install --names`) keep working without HOME.
pub(crate) fn metadata_worktree_env(
    console: &ConsoleSession,
    build_root: &Path,
) -> Result<Vec<(String, String)>, DevError> {
    let slot = crate::worktree::isolated_target_dir_with(build_root, |origin| {
        Ok(crate::build::project_info(console, origin)?.target_dir)
    })?;
    match slot {
        crate::worktree::SlotTarget::Pinned(dir) => pins_for(&dir),
        crate::worktree::SlotTarget::Ordinary | crate::worktree::SlotTarget::Undetermined(_) => {
            Ok(Vec::new())
        }
    }
}

fn pins_for(dir: &Path) -> Result<Vec<(String, String)>, DevError> {
    let dir = crate::utf8_path::path_str(dir)?;
    Ok(isolated_dir_env(dir, crate::startup::var_os)
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect())
}

/// Project + profile-aware env vars set on every cargo test/build
/// subprocess. Owned `String`s (a `Vec<(&str, &str)>` invites
/// borrow-from-local traps) and absolute paths (a relative
/// `CARGO_TARGET_TMPDIR` breaks if the cargo subprocess runs with a
/// different cwd).
///
/// `target_dir` is cargo's resolved `target_directory` (from
/// `cargo metadata --no-deps`) - workspaces can place it outside the
/// project root, so the caller passes it in rather than us assuming
/// `<project_root>/target`. `profile_dir` is the profile name as it
/// appears under that target: `"debug"` for `brokkr check` (which
/// defaults to the dev profile unless the sweep pins release) and
/// `brokkr test --debug`,
/// `"release"` for the default `brokkr test` invocation.
pub(crate) fn build_test_env(
    project: Option<&Project>,
    target_dir: &Path,
    profile_dir: &str,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    if matches!(project, Some(Project::Nidhogg)) {
        let tmp = target_dir.join(crate::target_namespace::TMP);
        out.push((
            "CARGO_TARGET_TMPDIR".into(),
            tmp.to_string_lossy().into_owned(),
        ));
    }
    let bin_dir = target_dir.join(profile_dir);
    out.push((
        brokkr_child_env::TEST_BIN_DIR_ENV.into(),
        bin_dir.to_string_lossy().into_owned(),
    ));
    out
}

/// The isolated target dir the sweep's target location implies, or `None` for
/// cargo's shared dir. The location owns both the isolation decision and the
/// stable directory name, so callers cannot disagree about why or where a
/// sweep isolates.
///
/// `meta_target_dir` is cargo's resolved `target_directory` (from `cargo
/// metadata`), not `<project_root>/target`: a workspace `.cargo/config.toml`
/// `[build] target-dir` can place it on another drive entirely, and the
/// isolated dir must sit under the real one (in `crate::isolated_target`'s
/// container) so `brokkr clean` and the plain sweeps find it.
///
/// A package-mode sweep isolates too, even with no `rustflags`: it resolves a
/// different feature graph for the same source, so sharing the common dir would
/// have it rebuild against every ordinary sweep on every run, in both
/// directions. Its dir is shared across the sweep's per-package resolutions -
/// the resolution boundary is not the artifact boundary, and a lane exports one
/// `BROKKR_TEST_BIN_DIR`, so a directory per package would leave a multi-package
/// lane with no single directory holding the binaries its tests spawn.
pub(crate) fn isolated_target_dir(
    sweep: &PlannedSweep,
    meta_target_dir: &Path,
) -> Option<std::path::PathBuf> {
    let location = sweep.target_location();
    location
        .is_isolated()
        .then(|| location.target_dir(meta_target_dir))
}

/// Claim the sweep's isolated cache (`crate::isolated_target`) before a
/// Cargo run whose env pins it, unless the sweep's own env names another
/// target dir. The resolvers below stay pure, so planning and env-only
/// callers create nothing.
pub(crate) fn claim_sweep_target(
    console: &ConsoleSession,
    sweep: &PlannedSweep,
    meta_target_dir: &Path,
) -> Result<(), DevError> {
    if sweep.env.contains_key("CARGO_TARGET_DIR") {
        return Ok(());
    }
    match isolated_target_dir(sweep, meta_target_dir) {
        Some(dir) => crate::isolated_target::claim(console, &dir),
        None => Ok(()),
    }
}

/// The base to use for check's target placement, retaining the workspace
/// base for brokkr's explicitly isolated lanes. For a shared lane whose env
/// can change Cargo's directory or the Cargo executable, ask Cargo itself.
/// Metadata caches successful answers for each environment and launch root.
/// A brokkr worktree uses metadata's shared target policy. Hand-built Cargo
/// commands there still need the same worktree pin as metadata.
pub(crate) fn check_target_base(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    workspace_target: &Path,
) -> Result<PathBuf, DevError> {
    const TARGET_INPUTS: &[&str] = &[
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "HOME",
        "PATH",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
    ];
    if sweep.target_location().is_isolated()
        || !sweep
            .env
            .keys()
            .any(|name| TARGET_INPUTS.contains(&name.as_str()))
    {
        return Ok(workspace_target.to_owned());
    }
    let env: Vec<_> = sweep
        .env
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let metadata = crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        &env,
        None,
    )?;
    Ok(PathBuf::from(&metadata.target_directory))
}

/// Compose a sweep's `rustflags` with any inherited flags into the env pair to
/// export. Appends to an inherited `CARGO_ENCODED_RUSTFLAGS` (0x1f-separated)
/// when present - cargo ignores `RUSTFLAGS` once the encoded form is set - else
/// to `RUSTFLAGS` (space-joined, matching `make cargo-test-sim`). `None` for an
/// empty flag list.
/// `extra` carries the `[lints] allow` flags when - and only when - the
/// environment is the layer cargo will actually read (see [`crate::rustflags`]).
/// They go last, because rustc resolves conflicting lint levels last-wins and
/// the whole point is to beat the project's `-Dwarnings`. When the config layer
/// is the live one, `extra` is empty here and the flags ride cargo's
/// `--config` instead.
/// A live rustflags value that is not UTF-8 refuses composition; the launcher
/// cannot preserve it through the string environment API.
fn composed_rustflags_env(
    rustflags: &[String],
    extra: &[String],
) -> Result<Option<(String, String)>, crate::error::DevError> {
    if rustflags.is_empty() && extra.is_empty() {
        return Ok(None);
    }
    let additions: Vec<String> = rustflags.iter().chain(extra).cloned().collect();
    crate::rustflags::RustflagsEnv::process().compose(&additions)
}

/// What brokkr adds to the environment of a sweep's Cargo run that executes no
/// test: clippy, rustdoc and the unit graphs. An isolated sweep gets its
/// directory pins and rustflags, a shared one the pins of the worktree slot it
/// runs in, if any. The test phase gets the same through
/// [`check_runtime_env`], with `BROKKR_TEST_BIN_DIR`, so every phase builds
/// one shape in one directory.
///
/// Composition can return a config error when it cannot safely append to an
/// inherited rustflags source. No `[lints] allow` flags are here: clippy
/// passes `-A` on its own argv, and a second copy in RUSTFLAGS would only
/// change the build fingerprint away from the test phase's.
pub(crate) fn sweep_cargo_env(
    console: &ConsoleSession,
    root: &Path,
    sweep: &PlannedSweep,
) -> Result<Vec<(String, String)>, DevError> {
    sweep_cargo_env_at(console, root, sweep, || {
        Ok(crate::build::project_info(console, root)?.target_dir)
    })
}

/// [`sweep_cargo_env`] with Cargo's target root found by `target_root`, which
/// only an isolated sweep asks for.
fn sweep_cargo_env_at(
    console: &ConsoleSession,
    root: &Path,
    sweep: &PlannedSweep,
    target_root: impl FnOnce() -> Result<PathBuf, DevError>,
) -> Result<Vec<(String, String)>, DevError> {
    let mut out = if sweep.target_location().is_isolated() {
        resolve_sweep_env(false, sweep, None, &target_root()?, "debug", &[], None)?
    } else {
        Vec::new()
    };
    add_shared_pins(console, root, sweep, &mut out)?;
    Ok(out)
}

/// The full base env for one sweep's test/pre-build cargo runs: `build_test_env`
/// computed against the sweep's *effective* target dir (its isolated
/// `target/.brokkr-targets/.rustflags-<hash>` when it carries `rustflags`, else cargo's own
/// `meta_target_dir`), plus the directory and rustflags overlay. The
/// sweep's own `env` still overlays this via `merged_env`.
/// `allow_flags` is whatever share of the `[lints] allow` flags belongs in the
/// environment ([`crate::rustflags::plumbing`]); empty when they ride cargo's
/// `--config` instead. The caller decides, because the same sink answer also
/// selects the cargo args it must pass alongside these.
pub(crate) fn sweep_runtime_env(
    sweep: &PlannedSweep,
    project: Option<&Project>,
    meta_target_dir: &Path,
    profile_dir: &str,
    allow_flags: &[String],
) -> Result<Vec<(String, String)>, crate::error::DevError> {
    resolve_sweep_env(
        true,
        sweep,
        project,
        meta_target_dir,
        profile_dir,
        allow_flags,
        None,
    )
}

/// Compose check's test and support-build environment with the target root
/// Cargo actually uses. A serial `--target-dir` stays on argv for the test
/// and support builds and determines the runtime lookup directories here.
/// The support build keeps its own manifest and config scope, so forwarding
/// either of those on the test command can still give it a different root.
#[allow(
    clippy::too_many_arguments,
    reason = "These are the sweep inputs and the two possible target roots."
)]
pub(crate) fn check_runtime_env(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    project: Option<&Project>,
    workspace_target: &Path,
    profile_dir: &str,
    allow_flags: &[String],
    target_override: Option<&Path>,
    chain: &crate::rustflags::ConfigChain,
    env: crate::rustflags::EffectiveEnv<'_>,
) -> Result<Vec<(String, String)>, DevError> {
    let target_override = target_override.map(|dir| project_root.join(dir));
    let base = if target_override.is_some() {
        workspace_target.to_owned()
    } else {
        match check_target_base(console, project_root, sweep, workspace_target) {
            Ok(base) => base,
            Err(DevError::Interrupted) => return Err(DevError::Interrupted),
            // A probe is supplementary. Leave reporting to the build when a
            // wrapper or invalid configuration prevents Cargo from answering it.
            Err(_) => workspace_target.to_owned(),
        }
    };
    // A `--target-dir` override is where Cargo builds; the isolated leaf is
    // then unused and left unclaimed.
    if target_override.is_none() {
        claim_sweep_target(console, sweep, &base)?;
    }
    let profile = if sweep.target().is_none()
        && let Ok(files) = chain.files()
    {
        let host = || crate::target_platform::cargo_host(console, project_root, env).ok();
        let targets = crate::rustflags::target_triples_for_sink(&host, files, env);
        ambient_profile(sweep, profile_dir, targets.as_deref())?
    } else {
        profile_dir.to_owned()
    };
    let mut out = match &target_override {
        Some(dir) => resolve_sweep_env(
            true,
            sweep,
            project,
            &base,
            &profile,
            allow_flags,
            Some(dir),
        )?,
        None => sweep_runtime_env(sweep, project, &base, &profile, allow_flags)?,
    };
    add_shared_pins(console, project_root, sweep, &mut out)?;
    Ok(out)
}

/// The profile directory under the target root for a sweep that names no
/// target of its own: Cargo adds the ambient triple, even the host's. `None`
/// is a config shape brokkr cannot interpret and Cargo may, so it keeps the
/// plain directory and leaves the answer to `verify_runtime_dir`, which reads
/// where the support build really wrote.
fn ambient_profile(
    sweep: &PlannedSweep,
    profile: &str,
    targets: Option<&[String]>,
) -> Result<String, DevError> {
    match targets {
        Some([first, rest @ ..]) if rest.iter().all(|target| target == first) => {
            Ok(format!("{first}/{profile}"))
        }
        Some([_, ..]) if !sweep.build_packages.is_empty() => Err(DevError::Config(format!(
            "sweep '{}': build_packages needs one Cargo output target for BROKKR_TEST_BIN_DIR",
            sweep.label
        ))),
        _ => Ok(profile.to_owned()),
    }
}

/// Metadata pins shared worktree builds unless the sweep supplies its own
/// target. Isolated lanes already have both pins from [`resolve_sweep_env`].
fn add_shared_pins(
    console: &ConsoleSession,
    root: &Path,
    sweep: &PlannedSweep,
    env: &mut Vec<(String, String)>,
) -> Result<(), DevError> {
    if !sweep.target_location().is_isolated() && !sweep.env.contains_key("CARGO_TARGET_DIR") {
        env.extend(worktree_env(console, root)?);
    }
    Ok(())
}

fn resolve_sweep_env(
    runtime_env: bool,
    sweep: &PlannedSweep,
    project: Option<&Project>,
    meta_target_dir: &Path,
    profile_dir: &str,
    allow_flags: &[String],
    target_override: Option<&Path>,
) -> Result<Vec<(String, String)>, crate::error::DevError> {
    let isolated = isolated_target_dir(sweep, meta_target_dir);
    let effective = target_override
        .or(isolated.as_deref())
        .unwrap_or(meta_target_dir);
    // A target sweep's own artifacts land under `<target dir>/<triple>/`;
    // `BROKKR_TEST_BIN_DIR` names that directory. Host units cargo builds
    // alongside (build scripts, proc-macro test harnesses) stay outside it,
    // and a host harness that spawns a binary from it gets the target's.
    let profile_dir = match sweep.target() {
        Some(triple) => format!("{triple}/{profile_dir}"),
        None => profile_dir.to_owned(),
    };
    let mut out = if runtime_env {
        build_test_env(project, effective, &profile_dir)
    } else {
        Vec::new()
    };
    if let Some(dir) = isolated {
        // An explicit target override keeps Cargo's own build-dir choice.
        // An explicit sweep build dir still wins when merged with these pins.
        let pin_build_dir =
            target_override.is_none() && !sweep.env.contains_key("CARGO_TARGET_DIR");
        out.extend(
            isolated_dir_env(dir.as_os_str(), |key| {
                sweep
                    .env
                    .get(key)
                    .map(|value| OsString::from(value.as_str()))
                    .or_else(|| crate::startup::var_os(key))
            })
            .filter(|(key, _)| pin_build_dir || *key == "CARGO_TARGET_DIR")
            .map(|(key, value)| (key.to_owned(), value.to_string_lossy().into_owned())),
        );
    }
    out.extend(composed_rustflags_env(&sweep.rustflags, allow_flags)?);
    Ok(out)
}

/// Carry a sweep's `--cfg` / `--check-cfg` rustflags, plus `extra` (brokkr's
/// own rustdoc flags), into the rustdocflags of one cargo invocation.
///
/// Cargo hands `RUSTFLAGS` to rustc and never to rustdoc, so without this
/// `cargo doc` documents a cfg sweep with the cfg off and `cargo test`
/// collects and compiles its doctests with the cfg off, against a library
/// built with it on. Only the cfg entries cross: rustdoc resolves `cfg` as
/// the build does, and every other rustc flag stays rustc's.
///
/// `env` is the invocation's final environment (sweep env over brokkr's), and
/// `args` its cargo argv before the selection. `target` supplies the sweep
/// triple's cfg facts, `None` for a host sweep; it is called exactly once when
/// there is something to place and never otherwise, so a run with nothing to
/// carry queries no target facts. The flags are placed by
/// [`crate::rustflags::place`]: appended to the live env source - the pair
/// then replaces the key in `env`, so a sweep's own `RUSTDOCFLAGS` cannot undo
/// it - else as `--config` at the live config layer, pushed onto `args`.
/// Cargo applies rustdocflags by the same per-unit rule as rustflags, so a
/// unit the sweep's rustflags never reach (a proc-macro under `--target`)
/// gets neither. Returns the env pair set, for the caller's command line.
///
/// A layer chosen on a guess (an unjudgeable target table in the cargo
/// config) is warned about once per sweep when the sweep carries cfg flags:
/// should that table apply, the flags are inert and rustdoc runs without the
/// cfg. A known unsupported case, not a satisfied promise; a `RUSTDOCFLAGS`
/// in the sweep's `env` makes the placement exact, since it outranks every
/// config source, and so must carry whatever target or build rustdocflags
/// the project needs.
///
/// The case includes a table selected by the sweep's own cfg
/// (`[target.'cfg(sweep_mode)']` beside `rustflags = ["--cfg", "sweep_mode"]`):
/// Cargo matches it on cfg facts taken with the sweep's rustflags, brokkr on
/// the flagless baseline. Deciding it was weighed and refused, because each
/// shape is wrong somewhere, and a wrong target choice is destructive: the
/// injection at `target."cfg(all())"` makes the target source live and
/// drops the project's `build.rustdocflags`. Treating the sweep's `--cfg`
/// atoms as set, or probing rustc with the sweep's flags, both predict
/// Cargo's facts and miss what Cargo does to them: it filters `proc_macro`
/// from the report, runs the query through the wrapper chain, decodes a token
/// holding 0x1f as two, and a built-in cfg added under
/// `-Aexplicit_builtin_cfgs_in_flags` makes a selector brokkr decides false
/// live. Appending the cfgs to every undecidable table's own key promotes no
/// layer but splits an option from its operand where Cargo joins two tables'
/// arrays (`["--cfg"]` then `["x"]`). Replacing `RUSTDOC` with an appending
/// wrapper is invisible to Cargo's doc fingerprint, so a fresh doc unit skips
/// it, and the end of rustdoc's argv can be past a `--`.
#[allow(
    clippy::too_many_arguments,
    reason = "The Cargo invocation supplies both mutable output channels and its config resolution."
)]
pub(crate) fn place_sweep_rustdocflags<'t>(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
    target: impl FnOnce() -> Result<
        Option<std::borrow::Cow<'t, crate::target_platform::TargetFacts>>,
        crate::error::DevError,
    >,
    extra: &[&str],
    env: &mut Vec<(String, String)>,
    args: &mut Vec<String>,
    chain: Option<&crate::rustflags::ConfigChain>,
) -> Result<Option<(String, String)>, crate::error::DevError> {
    // The sweep's flags are appended to the process's rustflags source
    // (`composed_rustflags_env`), so that is the prefix rustc reads first. A
    // non-UTF-8 source refuses in that composition; here it reads as nothing.
    let inherited = if sweep.rustflags.is_empty() {
        Vec::new()
    } else {
        crate::rustflags::RustflagsEnv::process()
            .inherited_flags()
            .unwrap_or_default()
    };
    let reading = crate::rustflags::cfg_args(&inherited, &sweep.rustflags);
    if !reading.exact && crate::check_cmd::first_cfg_reading_notice(&sweep.label) {
        console.warn(&format!(
            "sweep '{}': its rustflags hold an @file, a token with the 0x1f separator, or a \
             `--cfg` / `--check-cfg` with no operand, so the cfg arguments brokkr selects to \
             forward to rustdoc may not be the set rustc reads. brokkr does not expand response \
             files; listing the cfgs directly in `rustflags` makes the selection exact.",
            sweep.label
        ));
    }
    let cfg = reading.args;
    let additions: Vec<String> = cfg
        .iter()
        .cloned()
        .chain(extra.iter().map(|s| (*s).to_owned()))
        .collect();
    if additions.is_empty() {
        return Ok(None);
    }
    let target = target()?;
    let placement = {
        let refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        crate::rustflags::place(
            console,
            crate::rustflags::FlagKind::Rustdoc,
            project_root,
            target.as_deref(),
            crate::rustflags::EffectiveEnv::new(&refs),
            &additions,
            chain,
        )?
    };
    if !placement.certain
        && !cfg.is_empty()
        && crate::check_cmd::first_rustdoc_guess_notice(&sweep.label)
    {
        console.warn(&format!(
            "sweep '{}': a `target.*.rustdocflags` table in the cargo config could not be \
             judged, so its rustflags cfg rides `--config build.rustdocflags` and may not reach \
             rustdoc. If that table applies, the rustdoc phase and doctests run without it. A \
             RUSTDOCFLAGS entry in the sweep's env makes the placement exact.",
            sweep.label
        ));
    }
    args.extend(placement.args);
    if let Some((key, value)) = &placement.env {
        env.retain(|(k, _)| k != key);
        env.push((key.clone(), value.clone()));
    }
    Ok(placement.env)
}

/// Combine the sweep's profile-defined env with the project's
/// always-set vars (e.g. nidhogg's `CARGO_TARGET_TMPDIR`). Sweep
/// values come first; project values append (so a sweep can shadow a
/// project default if it really needs to).
///
/// The one composition rule for every phase - test, pre-build, clippy,
/// rustdoc and the coverage enumeration - so no two of them can disagree
/// about which side of a collision cargo sees.
pub(crate) fn merged_env(
    sweep_env: &std::collections::BTreeMap<String, String>,
    project_env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = sweep_env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in project_env {
        if !out.iter().any(|(ek, _)| ek == k) {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

#[cfg(test)]
mod sweep_env_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::*;
    use crate::error::DevError;
    use crate::profile::PlannedSweep;
    use crate::project::Project;
    use std::path::Path;

    #[test]
    fn build_test_env_emits_absolute_paths() {
        // B8: CARGO_TARGET_TMPDIR used to be the literal string
        // "target/tmp", which only resolves correctly when the cargo
        // subprocess inherits cwd=project_root. Make sure the helper
        // emits an absolute path joined onto the cargo-resolved
        // target_dir.
        let target = Path::new("/home/u/proj/target");
        let env = build_test_env(Some(&Project::Nidhogg), target, "debug");
        let tmp = env
            .iter()
            .find(|(k, _)| k == "CARGO_TARGET_TMPDIR")
            .map(|(_, v)| v.as_str())
            .expect("CARGO_TARGET_TMPDIR set for nidhogg");
        assert_eq!(tmp, "/home/u/proj/target/tmp");
        let bin = env
            .iter()
            .find(|(k, _)| k == "BROKKR_TEST_BIN_DIR")
            .map(|(_, v)| v.as_str())
            .expect("BROKKR_TEST_BIN_DIR set");
        assert_eq!(bin, "/home/u/proj/target/debug");
    }

    #[test]
    fn build_test_env_no_tmpdir_for_non_nidhogg() {
        let env = build_test_env(Some(&Project::Pbfhogg), Path::new("/x/target"), "release");
        assert!(env.iter().all(|(k, _)| k != "CARGO_TARGET_TMPDIR"));
        assert_eq!(
            env.iter()
                .find(|(k, _)| k == "BROKKR_TEST_BIN_DIR")
                .map(|(_, v)| v.as_str()),
            Some("/x/target/release"),
        );
    }

    fn rustflags_sweep() -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            rustflags: vec!["--cfg".into(), "madsim".into()],
            ..crate::profile::SweepDecl::default()
        })
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn rustflags_value(env: &[(String, String)]) -> Option<&str> {
        get(env, "RUSTFLAGS").or_else(|| get(env, "CARGO_ENCODED_RUSTFLAGS"))
    }

    #[test]
    fn sweep_runtime_env_isolates_target_dir_for_rustflags() {
        let sweep = rustflags_sweep();
        let key = crate::config::check::rustflags_target_key(&sweep.rustflags).unwrap();
        let env = sweep_runtime_env(
            &sweep,
            Some(&Project::Pbfhogg),
            Path::new("/meta/target"),
            "debug",
            &[],
        )
        .unwrap();
        // S3-20: the isolated dir sits under cargo's resolved target dir, not
        // under an assumed `<project_root>/target`.
        let dir = format!("/meta/target/.brokkr-targets/.rustflags-{key}");
        assert_eq!(get(&env, "CARGO_TARGET_DIR"), Some(dir.as_str()));
        // BROKKR_TEST_BIN_DIR tracks the isolated dir, not the plain one.
        assert_eq!(
            get(&env, "BROKKR_TEST_BIN_DIR"),
            Some(format!("{dir}/debug").as_str())
        );
        // RUSTFLAGS carries the sweep's flags (composed with any inherited).
        let rf = rustflags_value(&env).expect("rustflags env set");
        assert!(rf.contains("--cfg") && rf.contains("madsim"), "got: {rf}");
    }

    #[test]
    fn sweep_runtime_env_isolated_dir_follows_offroot_target() {
        // S3-20 regression: a workspace `.cargo/config.toml` can put the target
        // dir on another drive. The isolated dir must land there, not on the
        // project root's drive (where `brokkr clean` never reclaims it).
        let sweep = rustflags_sweep();
        let key = crate::config::check::rustflags_target_key(&sweep.rustflags).unwrap();
        let env = sweep_runtime_env(
            &sweep,
            Some(&Project::Pbfhogg),
            Path::new("/media/folk/Banan/cargo"),
            "debug",
            &[],
        )
        .unwrap();
        assert_eq!(
            get(&env, "CARGO_TARGET_DIR"),
            Some(format!("/media/folk/Banan/cargo/.brokkr-targets/.rustflags-{key}").as_str())
        );
    }

    #[test]
    fn configured_host_selects_the_qualified_support_directory() {
        let sweep = PlannedSweep::from(crate::profile::SweepDecl {
            build_packages: vec!["tools".into()],
            ..Default::default()
        });
        let triple = "x86_64-unknown-linux-gnu";
        let doc = format!("[build]\ntarget = '{triple}'")
            .parse::<toml::Table>()
            .unwrap();
        let files = vec![("config.toml".into(), doc)];
        let vars = [("CARGO_BUILD_TARGET", triple)];
        for (config, vars) in [(&files[..], &[][..]), (&[][..], &vars[..])] {
            let targets = crate::rustflags::target_triples_for_sink(
                &|| Some(triple.into()),
                config,
                crate::rustflags::EffectiveEnv::new(vars),
            );
            let profile = ambient_profile(&sweep, "debug", targets.as_deref()).unwrap();
            assert_eq!(profile, format!("{triple}/debug"));
        }
        let two = [triple.to_owned(), "another".to_owned()];
        assert!(ambient_profile(&sweep, "debug", Some(&two)).is_err());
        assert_eq!(ambient_profile(&sweep, "debug", None).unwrap(), "debug");
    }

    #[test]
    fn shared_slot_build_and_runtime_reach_the_same_tool() {
        let root = crate::test_scratch::cargo_fixture("shared_slot");
        let slot = root.join("target");
        let ordinary = root.join("ordinary");
        let sweep = PlannedSweep::from(crate::profile::SweepDecl::default());
        let console = ConsoleSession::new();
        let vars = [("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu")];
        let effective = crate::rustflags::EffectiveEnv::new(&vars);
        let chain = crate::rustflags::ConfigChain::read(&root, effective);
        let env = check_runtime_env(
            &console,
            &root,
            &sweep,
            None,
            &slot,
            "debug",
            &[],
            None,
            &chain,
            effective,
        )
        .unwrap();
        let cargo_root = get(&env, "CARGO_TARGET_DIR").map_or(ordinary.as_path(), Path::new);
        let artifact = cargo_root.join("x86_64-unknown-linux-gnu/debug/tool");
        let lookup = Path::new(get(&env, "BROKKR_TEST_BIN_DIR").unwrap()).join("tool");
        std::fs::create_dir_all(lookup.parent().unwrap()).unwrap();
        std::fs::write(&lookup, "stale").unwrap();
        std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        std::fs::write(&artifact, "current").unwrap();
        assert_eq!(artifact, slot.join("x86_64-unknown-linux-gnu/debug/tool"));
        assert_eq!(std::fs::read_to_string(lookup).unwrap(), "current");
    }

    #[test]
    fn sweep_runtime_env_plain_sweep_uses_metadata_target() {
        let env = sweep_runtime_env(
            &crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default()),
            Some(&Project::Pbfhogg),
            Path::new("/meta/target"),
            "debug",
            &[],
        )
        .unwrap();
        assert_eq!(get(&env, "BROKKR_TEST_BIN_DIR"), Some("/meta/target/debug"));
        assert!(get(&env, "CARGO_TARGET_DIR").is_none());
        assert!(rustflags_value(&env).is_none());
    }

    #[test]
    fn sweep_cargo_env_omits_bin_dir() {
        let key = crate::config::check::rustflags_target_key(&rustflags_sweep().rustflags).unwrap();
        let console = ConsoleSession::new();
        let root = crate::test_scratch::cargo_fixture("sweep_cargo_env");
        let at = |sweep: &PlannedSweep| {
            sweep_cargo_env_at(&console, &root, sweep, || Ok("/meta/target".into())).unwrap()
        };
        let env = at(&rustflags_sweep());
        // Clippy shares the same isolated dir the test phase builds into.
        assert_eq!(
            get(&env, "CARGO_TARGET_DIR"),
            Some(format!("/meta/target/.brokkr-targets/.rustflags-{key}").as_str())
        );
        // Without them clippy and rustdoc would judge the code the cfg hides.
        assert!(rustflags_value(&env).is_some_and(|flags| flags.contains("madsim")));
        // Clippy has no test binary to spawn.
        assert!(get(&env, "BROKKR_TEST_BIN_DIR").is_none());
        // A plain sweep carries the slot's pins and nothing else.
        let plain = PlannedSweep::from(crate::profile::SweepDecl::default());
        let env = at(&plain);
        assert_eq!(
            get(&env, "CARGO_TARGET_DIR").map(Path::new),
            Some(root.join("target").as_path())
        );
        assert!(rustflags_value(&env).is_none());
        // A plain test lane with env-sink lint allows carries them unpinned.
        let allows = vec!["-Aclippy::assert_is_empty".to_owned()];
        let env =
            sweep_runtime_env(&plain, None, Path::new("/meta/target"), "debug", &allows).unwrap();
        assert!(get(&env, "CARGO_TARGET_DIR").is_none());
        assert!(
            rustflags_value(&env)
                .expect("allow flags reach the env")
                .contains("-Aclippy::assert_is_empty")
        );
    }

    #[test]
    fn a_sweeps_cfg_rustflags_reach_its_own_rustdocflags() {
        let console = &crate::output::ConsoleSession::new();
        // brokkr#172: the sweep's own RUSTDOCFLAGS is the live source, so the
        // cfg is appended to it and the composed pair replaces the key - the
        // rustdoc phase and every test-lane cargo run take this env as is.
        let sweep = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: "hooks".into(),
            rustflags: vec!["--cfg".into(), "hooks".into(), "-Dwarnings".into()],
            ..crate::profile::SweepDecl::default()
        });
        let mut env = vec![
            ("RUSTDOCFLAGS".to_owned(), "--cfg docsrs".to_owned()),
            ("OTHER".to_owned(), "1".to_owned()),
        ];
        let mut args = vec![
            "--config".to_owned(),
            "build.rustflags=[\"-Ax\"]".to_owned(),
        ];
        let placed = crate::build_purpose::environment::place_sweep_rustdocflags(
            console,
            Path::new("."),
            &sweep,
            || Ok(None),
            &["--check"],
            &mut env,
            &mut args,
            None,
        )
        .unwrap();
        let want = (
            "RUSTDOCFLAGS".to_owned(),
            "--cfg docsrs --cfg hooks --check".to_owned(),
        );
        assert_eq!(placed, Some(want.clone()));
        assert_eq!(env.iter().filter(|(k, _)| k == "RUSTDOCFLAGS").count(), 1);
        assert!(env.contains(&want));
        assert_eq!(args.len(), 2, "an env placement adds no --config: {args:?}");

        // A sweep with no cfg rustflags and no extras places nothing, and
        // queries no target facts: the target supplier is never called.
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl::default());
        let before = env.clone();
        assert_eq!(
            crate::build_purpose::environment::place_sweep_rustdocflags(
                console,
                Path::new("."),
                &plain,
                || Err(DevError::Internal(
                    "target facts asked for with nothing to place".into()
                )),
                &[],
                &mut env,
                &mut args,
                None,
            )
            .unwrap(),
            None
        );
        assert_eq!(env, before);
    }
}
