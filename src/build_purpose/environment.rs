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
        crate::child_env::TEST_BIN_DIR_ENV.into(),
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

/// The directory pins and rustflags of an isolated sweep.
/// Composition can return a config error when it
/// cannot safely append to an inherited rustflags source. Used by clippy (which needs no
/// `BROKKR_TEST_BIN_DIR`); the test phase gets the same knobs plus the bin dir
/// through [`sweep_runtime_env`].
/// `allow_flags` carries the environment's share of the `[lints] allow` flags,
/// on the same terms as [`sweep_runtime_env`] - empty when they ride cargo's
/// `--config`, and empty too for a caller that passes `-A` on its own argv
/// (clippy does). A caller that COMPILES and does neither gets a build without
/// the suppressions, which is a hard error wherever the project's `-Dwarnings`
/// turns one of those lints into one.
pub(crate) fn sweep_cargo_env(
    sweep: &PlannedSweep,
    meta_target_dir: &Path,
    allow_flags: &[String],
) -> Result<Vec<(String, String)>, crate::error::DevError> {
    resolve_sweep_env(
        false,
        sweep,
        None,
        meta_target_dir,
        "debug",
        allow_flags,
        None,
    )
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
    resolve_sweep_env(
        true,
        sweep,
        project,
        &base,
        profile_dir,
        allow_flags,
        target_override.as_deref(),
    )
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
