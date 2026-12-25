//! `brokkr guard`: enroll or retire the rustc-wrapper fence.
//!
//! The fence itself is `brokkr-rustc-guard` (`src/bin/rustc_guard/main.rs`), a
//! second bin target installed next to `brokkr` by `cargo install`. This
//! command manages `build.rustc-wrapper` in Cargo's user-wide config.
//! When Cargo selects that setting, it routes rustc through the guard.
//! The guard applies the compile admission protocol while the lock is held.
//!
//! The wrapper path written is the guard binary sitting next to the running
//! `brokkr` executable - resolved, not guessed, so an install from a dev
//! `target/` tree points there and says so. Changing the configured wrapper
//! invalidates cargo's compile fingerprint, so enrollment costs one full
//! rebuild per target dir, once; the guard stays configured for brokkr's own
//! builds too (the pass/refuse decision is runtime, in the guard), precisely
//! so the fingerprint never oscillates.
//!
//! Edits are comment-preserving (`toml_edit`) and refuse to fight: a
//! different wrapper already configured (sccache, say) is reported, never
//! overwritten - chaining wrappers is a decision for a human.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::build_info::companions::{GUARD, sibling_bin_dir};
use crate::error::DevError;
use crate::output;
use crate::target_platform::{RoutedWrapper, WrapperKind, WrapperSelection};
use brokkr_lock::protocol::{GUARD_HANDSHAKE_PREFIX, GUARD_INFO_ARG, GUARD_PROTOCOL};

const WRAPPER_KEY: &str = WrapperKind::General.key();
brokkr_policy::declare! {
    pub(crate) GUARD_POLICIES in "src/guard.rs" {
        const GUARD_PROBE_TIMEOUT: Seconds = 3;
        "Rustc guard probe deadline";
    }
}

// The version and wire fields are shared with the standalone guard through
// `brokkr_lock::protocol`. Bump the version there when admission behavior changes
// in a way brokkr depends on.
/// `brokkr guard [--install|--remove]`: bare shows status.
pub fn cmd_guard(console: &ConsoleSession, install: bool, remove: bool) -> Result<(), DevError> {
    if install && remove {
        return Err(DevError::Config(
            "--install and --remove are mutually exclusive".into(),
        ));
    }
    let config_path = cargo_config_path()?;
    if install || remove {
        writable_destination(&config_path)?;
    }
    if install {
        return do_install(console, &config_path);
    }
    if remove {
        return do_remove(console, &config_path);
    }
    status(console, &config_path)
}

/// The guard executable next to the running brokkr binary.
fn guard_bin_path() -> Result<PathBuf, DevError> {
    sibling_bin_dir().map(|dir| dir.join(GUARD))
}

/// `$CARGO_HOME/config.toml`, honouring the extensionless legacy `config`.
///
/// When BOTH files exist cargo reads the extensionless one (with a warning),
/// so brokkr must edit and inspect that one too - editing `config.toml`
/// while cargo obeys `config` would report a guard that is not actually
/// enrolled. The legacy file therefore wins whenever cargo's probe selects it
/// (`rustflags::selected_config_file`); `config.toml`
/// is the path only when it is the only candidate (including the
/// neither-exists case, where a fresh install should create the modern name).
fn cargo_config_path() -> Result<PathBuf, DevError> {
    // Enrollment uses this invocation's directory and environment. If the
    // cwd has no absolute spelling, same-process lookup can still use `.`.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cargo_home = crate::user_dirs::cargo_home(&cwd, crate::startup::var_os)?;
    Ok(crate::rustflags::selected_config_file(&cargo_home)
        .unwrap_or_else(|| cargo_home.join(crate::cargo_config_strip::transaction::MODERN)))
}

/// Refuse to edit a cargo home config brokkr cannot safely write: a legacy
/// `config` that exists but cargo's probe passed over (it could not be
/// opened, so the wrapper written to `config.toml` would be shadowed once it
/// can), or a destination that exists and is not a regular file once
/// symlinks are followed. A symlink to a regular file is edited through.
fn writable_destination(path: &std::path::Path) -> Result<(), DevError> {
    if let Some(dir) = path.parent() {
        let legacy = dir.join(crate::cargo_config_strip::transaction::LEGACY);
        if legacy != path {
            match std::fs::symlink_metadata(&legacy) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => {
                    return Err(DevError::Refused(format!(
                        "{} exists but cannot be read; cargo would read it instead of {} once it can - fix or remove it first",
                        crate::output::path(&legacy),
                        crate::output::path(path)
                    )));
                }
            }
        }
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(DevError::Refused(format!(
                    "{} is a dangling symlink; brokkr will not replace it",
                    crate::output::path(path)
                ))),
            }
        }
        Ok(_) => Err(DevError::Refused(format!(
            "{} is not a regular file; brokkr only edits a regular file",
            crate::output::path(path)
        ))),
        Err(e) => Err(DevError::Config(format!(
            "cannot inspect {}: {e}",
            crate::output::path(path)
        ))),
    }
}

fn read_config(path: &Path) -> Result<Option<String>, DevError> {
    match crate::fs_probe::read_text_input(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(DevError::Config(format!(
            "cannot read {}: {e}",
            crate::output::path(path)
        ))),
    }
}

fn load_doc(path: &Path) -> Result<(toml_edit::DocumentMut, Option<String>), DevError> {
    let original = read_config(path)?;
    let doc = original
        .as_deref()
        .unwrap_or_default()
        .parse()
        .map_err(|e| {
            DevError::Config(format!("cannot parse {}: {e}", crate::output::path(path)))
        })?;
    Ok((doc, original))
}

fn save_doc(
    console: &ConsoleSession,
    path: &Path,
    doc: &toml_edit::DocumentMut,
    original: Option<&str>,
) -> Result<(), DevError> {
    let edited = doc.to_string();
    writable_destination(path)?;
    // Compare the original bytes, including comments, and distinguish a missing
    // file from an empty one. An editor can still write before the rename.
    // This is the user's hand-edited Cargo config, and an advisory lock only
    // coordinates writers that honour it.
    if read_config(path)?.as_deref() != original {
        return Err(DevError::Refused(format!(
            "{} changed while editing the rustc wrapper - retry the guard command",
            crate::output::path(path)
        )));
    }
    crate::atomic_write::replace(console, path, edited.as_bytes())?;
    Ok(())
}

fn invalid_build(path: &Path) -> DevError {
    DevError::Config(format!(
        "{}: build must be a table",
        crate::output::path(path)
    ))
}

/// Read the wrapper without confusing malformed Cargo settings with absence.
fn configured_wrapper<'a>(
    doc: &'a toml_edit::DocumentMut,
    path: &Path,
) -> Result<Option<&'a str>, DevError> {
    let Some(build) = doc.get("build") else {
        return Ok(None);
    };
    let build = build.as_table_like().ok_or_else(|| invalid_build(path))?;
    let Some(wrapper) = build.get(WRAPPER_KEY) else {
        return Ok(None);
    };
    wrapper.as_str().map(Some).ok_or_else(|| {
        DevError::Config(format!(
            "{}: build.{WRAPPER_KEY} must be a string",
            crate::output::path(path)
        ))
    })
}

/// How the configured wrapper relates to this brokkr installation.
enum Wrapper {
    None,
    ThisInstall,
    OtherBrokkrGuard(PathBuf),
    Foreign(String),
}

/// Classify the wrapper by exact path for this install and exact executable
/// name for other brokkr installs. A suffix match also accepts unrelated
/// names such as `not-brokkr-rustc-guard` and is not ownership evidence.
fn classify_wrapper(wrapper: Option<&str>, install_path: Option<&Path>) -> Wrapper {
    let Some(wrapper) = wrapper else {
        return Wrapper::None;
    };
    let path = PathBuf::from(wrapper);
    if install_path.is_some_and(|installed| installed.as_os_str() == OsStr::new(wrapper)) {
        return Wrapper::ThisInstall;
    }
    if install_path.is_some() && path.file_name() == Some(OsStr::new(GUARD)) {
        Wrapper::OtherBrokkrGuard(path)
    } else {
        Wrapper::Foreign(wrapper.to_owned())
    }
}

fn do_install(console: &ConsoleSession, config_path: &std::path::Path) -> Result<(), DevError> {
    let guard = guard_bin_path()?;
    if !guard.exists() {
        return Err(DevError::Config(format!(
            "{} not found next to the running brokkr - run `brokkr install` in the brokkr repo first",
            crate::output::path(&guard)
        )));
    }
    let (mut doc, original) = load_doc(config_path)?;
    match classify_wrapper(configured_wrapper(&doc, config_path)?, Some(&guard)) {
        Wrapper::ThisInstall => {
            // `status` reports "guard installed: ..." - one line, not two.
            status(console, config_path)?;
            return Ok(());
        }
        Wrapper::OtherBrokkrGuard(other) => {
            return Err(DevError::Config(format!(
                "{} already sets build.{WRAPPER_KEY} to a brokkr guard from another install ({}) - remove it with `brokkr guard --remove` before installing this one",
                crate::output::path(config_path),
                crate::output::path(&other)
            )));
        }
        Wrapper::Foreign(existing) => {
            return Err(DevError::Config(format!(
                "{} already sets build.{WRAPPER_KEY} = \"{existing}\" - refusing to overwrite a wrapper brokkr did not write",
                crate::output::path(config_path)
            )));
        }
        Wrapper::None => {}
    }
    // Cargo's TOML setting accepts a Unicode string. A replacement character
    // here would enroll a different executable path.
    let wrapper = guard.to_str().ok_or_else(|| {
        DevError::Config(format!(
            "cannot enroll {}: Cargo's build.{WRAPPER_KEY} requires a UTF-8 path",
            crate::output::path(&guard)
        ))
    })?;
    if doc.get("build").is_none() {
        doc["build"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let build = doc["build"]
        .as_table_like_mut()
        .ok_or_else(|| invalid_build(config_path))?;
    build.insert(WRAPPER_KEY, toml_edit::value(wrapper));
    if let Some(dir) = config_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    save_doc(console, config_path, &doc, original.as_deref())?;
    console.guard_msg(&format!(
        "build.{WRAPPER_KEY} = \"{wrapper}\" written to {}",
        crate::output::path(config_path)
    ));
    console.guard_msg("a wrapper change invalidates cargo's fingerprint once per target dir");
    report_effective_wrappers(console);
    Ok(())
}

fn do_remove(console: &ConsoleSession, config_path: &std::path::Path) -> Result<(), DevError> {
    let (mut doc, original) = load_doc(config_path)?;
    let Some(existing) = configured_wrapper(&doc, config_path)? else {
        console.guard_msg(&format!(
            "no build.{WRAPPER_KEY} in {} - nothing to remove",
            crate::output::path(config_path)
        ));
        return Ok(());
    };
    let install_path = guard_bin_path()?;
    match classify_wrapper(Some(existing), Some(&install_path)) {
        Wrapper::ThisInstall => {}
        // Removing the Cargo setting does not modify the other install. An
        // exact `brokkr-rustc-guard` executable name is enough to recognize
        // this as a brokkr-owned setting, even when that install is gone.
        Wrapper::OtherBrokkrGuard(_) => {}
        Wrapper::Foreign(wrapper) => {
            return Err(DevError::Config(format!(
                "build.{WRAPPER_KEY} = \"{wrapper}\" is not a brokkr guard - refusing to remove a wrapper brokkr did not write"
            )));
        }
        Wrapper::None => {
            return Err(DevError::Config(format!(
                "{} no longer has a string build.{WRAPPER_KEY} value",
                crate::output::path(config_path)
            )));
        }
    }
    let build = doc
        .get_mut("build")
        .ok_or_else(|| invalid_build(config_path))?;
    let standalone = build.is_table();
    let build = build
        .as_table_like_mut()
        .ok_or_else(|| invalid_build(config_path))?;
    build.remove(WRAPPER_KEY);
    // Keep an empty inline table so a comment on its assignment survives.
    if standalone && build.is_empty() {
        doc.as_table_mut().remove("build");
    }
    save_doc(console, config_path, &doc, original.as_deref())?;
    console.guard_msg(&format!(
        "build.{WRAPPER_KEY} removed from {}",
        crate::output::path(config_path)
    ));
    Ok(())
}

/// How the enrolled guard answered the `--brokkr-guard-info` handshake.
enum GuardProbe {
    /// Reported the protocol version this brokkr expects.
    Current,
    /// Answered, but with a different protocol number.
    Mismatch(u32),
    /// Failed to complete the handshake. An old guard treats the flag as
    /// the executable to wrap and dies at exec. A wedged guard times out.
    Stale(String),
}

/// Exec a guard's handshake, bounded so an old guard that misparses the
/// flag - or one blocked on a draining compile lease - becomes a distinct
/// warning rather than a hang. The enrolment check runs it from the cwd with
/// brokkr's environment; a routed guard runs from the root and under the
/// environment its chain would.
fn probe_guard(
    console: &ConsoleSession,
    wrapper: &str,
    cwd: &Path,
    env: &crate::process::spawn::FullEnv,
) -> GuardProbe {
    use output::child::{CaptureCap, ProbeFailure, run_probe_full_env};

    match run_probe_full_env(
        console,
        wrapper,
        &[GUARD_INFO_ARG],
        cwd,
        env,
        GUARD_PROBE_TIMEOUT,
        CaptureCap::DEFAULT,
    ) {
        Ok(capture) => interpret_handshake(&capture),
        Err(ProbeFailure::TimedOut) => GuardProbe::Stale(format!(
            "did not answer the handshake within {}s",
            GUARD_PROBE_TIMEOUT.as_secs()
        )),
        Err(error) => GuardProbe::Stale(format!("could not complete the handshake: {error}")),
    }
}

fn interpret_handshake(capture: &output::CapturedOutput) -> GuardProbe {
    if !capture.success() {
        return GuardProbe::Stale(match capture.code() {
            Some(code) => format!("exited with status {code} during the handshake"),
            None => "did not exit successfully during the handshake".into(),
        });
    }
    let stdout = String::from_utf8_lossy(&capture.stdout);
    let Some(first) = stdout.lines().next() else {
        return GuardProbe::Stale("answered the handshake with no output".into());
    };
    let Some(proto) = first
        .strip_prefix(GUARD_HANDSHAKE_PREFIX)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u32>().ok())
    else {
        return GuardProbe::Stale(
            "does not speak the handshake (predates it, or is not the guard)".into(),
        );
    };
    // The reply identifies the guard's advertised version. Compile admission
    // happens in the wrapper when it checks the lease and capability.
    //
    // The capability list after the number is deliberately not read: the
    // number names the required behaviour, so a guard answering this
    // protocol has every capability it implies, and comparing the list
    // would only check two claims of the same program against each other.
    // What the guard actually does is what the decision probe script check
    // exercises.
    if proto == GUARD_PROTOCOL {
        GuardProbe::Current
    } else {
        GuardProbe::Mismatch(proto)
    }
}

/// Resolve the home value even when a project or environment selects another
/// wrapper. Bare names still use the invocation's Cargo PATH.
fn enrolled_probe(console: &ConsoleSession, config_path: &Path, wrapper: &str) -> GuardProbe {
    let cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(error) => return GuardProbe::Stale(format!("cannot determine cwd: {error}")),
    };
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    let config_env = crate::rustflags::read_config_files_under(&cwd, env)
        .and_then(|files| crate::rustflags::merged_config_env(&files))
        .map_err(|error| error.to_string());
    let route = enrolled_route(
        config_path,
        wrapper,
        &cwd,
        config_env.as_deref().map_err(String::as_str),
    );
    match route.executable {
        Ok(path) => match path.to_str() {
            Some(program) => probe_guard(
                console,
                program,
                &cwd,
                &crate::process::spawn::FullEnv::inherited(),
            ),
            None => GuardProbe::Stale("resolved to a non-UTF-8 path".into()),
        },
        Err(why) => GuardProbe::Stale(format!("cannot be run: {why}")),
    }
}

fn enrolled_route(
    config_path: &Path,
    wrapper: &str,
    cwd: &Path,
    config_env: Result<&[crate::rustflags::ConfigEnvEntry], &str>,
) -> RoutedWrapper {
    RoutedWrapper::route(
        WrapperKind::General,
        wrapper.into(),
        crate::target_platform::ToolSource::Config(config_path),
        cwd,
        crate::rustflags::EffectiveEnv::new(&[]),
        config_env,
    )
}

/// The stale-guard warning for the enrolled wrapper, or `None` when the
/// enrolled guard is current or no brokkr guard is enrolled at all (an
/// unenrolled or foreign wrapper is `brokkr guard`'s business, not a
/// per-command warning). A Cargo home config that cannot be read or decoded
/// is a warning of its own, not a silent pass.
fn stale_warning(console: &ConsoleSession) -> Option<String> {
    let enrolled = cargo_config_path().and_then(|config_path| {
        let (doc, _) = load_doc(&config_path)?;
        let wrapper = configured_wrapper(&doc, &config_path)?.map(str::to_owned);
        Ok(wrapper.map(|word| (word, config_path)))
    });
    let (wrapper, config_path) = match enrolled {
        Ok(Some(wrapper)) => wrapper,
        Ok(None) => return None,
        Err(error) => {
            return Some(format!(
                "cannot check the rustc guard enrolled in Cargo's home config: {error}"
            ));
        }
    };
    let wrapper = wrapper.as_str();
    let install_path = guard_bin_path().ok();
    let ownership = classify_wrapper(Some(wrapper), install_path.as_deref());
    let belongs_to_brokkr = matches!(
        &ownership,
        Wrapper::ThisInstall | Wrapper::OtherBrokkrGuard(_)
    );
    if !belongs_to_brokkr {
        return None;
    }
    let update = if matches!(&ownership, Wrapper::ThisInstall) {
        format!("run `brokkr install` in the brokkr repo to update {wrapper}")
    } else {
        "run `brokkr guard --remove` to clear the other install's path, then `brokkr guard --install` here"
            .to_owned()
    };
    match enrolled_probe(console, &config_path, wrapper) {
        GuardProbe::Current => None,
        GuardProbe::Mismatch(proto) => Some(format!(
            "the enrolled rustc guard speaks protocol {proto}, this brokkr expects {GUARD_PROTOCOL} - \
             {update}"
        )),
        GuardProbe::Stale(why) => Some(format!(
            "the enrolled rustc guard {wrapper} {why} - {update}"
        )),
    }
}

/// Warn (once per process) if the enrolled guard is stale. Called after every
/// fresh lock acquisition (`lockfile::acquire`): the guard and brokkr install together, but
/// nothing forces them to, and a half-upgraded pair fails in ways that read
/// as anything but staleness. Detection at the moment checked, not a
/// guarantee against replacement afterwards; never fails the run.
///
/// The enrolment is one check per process. The guards Cargo would route
/// through for `build_root` under the process environment are checked too
/// ([`check_routed`], reached through the chain [`CargoProbe`] builds), and
/// so is every chain brokkr's own compiler probes build later with a lane's
/// environment. The Cargo build preflight also checks the wrappers under
/// the prepared environment.
///
/// [`CargoProbe`]: crate::target_platform::CargoProbe
pub fn warn_if_guard_stale(console: &ConsoleSession, build_root: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Some(warning) = stale_warning(console) {
            console.warn(&warning);
        }
    });
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    let probe = crate::rustflags::read_config_files_under(build_root, env).and_then(|files| {
        crate::target_platform::CargoProbe::for_files(console, build_root, env, &files).map(drop)
    });
    if let Err(error) = probe {
        say_once(
            console,
            format!(
                "cannot check the rustc wrappers Cargo selects in {}: {error}",
                crate::output::path(build_root)
            ),
        );
    }
}

/// Warn with `message` unless this process has already said it, so one
/// stale guard reached by many probes is named once.
fn say_once(console: &ConsoleSession, message: String) {
    static SAID: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut said = SAID
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !said.contains(&message) {
        console.warn(&message);
        said.insert(message);
    }
}

/// Whether a routed wrapper is a brokkr guard: its spelling, resolved path or
/// that path's final target is named [`GUARD`], or it is this install's guard
/// file. A guard behind another name and another file is not recognised.
fn is_brokkr_guard(spelling: &OsStr, resolved: Option<&Path>) -> bool {
    let named = |path: &Path| path.file_name() == Some(OsStr::new(GUARD));
    if named(Path::new(spelling)) {
        return true;
    }
    let Some(resolved) = resolved else {
        return false;
    };
    let canonical = std::fs::canonicalize(resolved).ok();
    if named(resolved) || canonical.as_deref().is_some_and(named) {
        return true;
    }
    let install = guard_bin_path()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok());
    install.is_some() && install == canonical
}

/// Check one wrapper a compiler chain will run, when it is a brokkr guard:
/// handshake the executable its lookup found ([`RoutedWrapper`]) from
/// `root` under the chain's own child environment, and warn once per
/// distinct message on a mismatch, a
/// failed handshake or a guard that cannot be found. The route's source
/// names where the selection came from, and the advice is about that
/// selection: Cargo-home enrolment commands would not touch a guard a lane's
/// environment or a project config names. Point in time, and static: an
/// outer wrapper that changes the cwd, PATH or the inner word can run
/// something else.
///
/// [`RoutedWrapper`]: crate::target_platform::RoutedWrapper
pub(crate) fn check_routed(
    console: &ConsoleSession,
    route: &crate::target_platform::RoutedWrapper,
    root: &Path,
    env: &crate::process::spawn::FullEnv,
) {
    let program = route.word.as_os_str();
    let source = &route.source;
    let found = route.executable.as_ref().ok();
    if !is_brokkr_guard(program, found.map(PathBuf::as_path)) {
        return;
    }
    let spelling = program.to_string_lossy();
    let advice = format!("install a current brokkr guard there or change {source}");
    let resolved = match &route.executable {
        Ok(resolved) => resolved,
        Err(why) => {
            say_once(
                console,
                format!(
                    "the rustc guard {spelling} selected by {source} cannot be run: {why} - {advice}"
                ),
            );
            return;
        }
    };
    let Some(text) = resolved.to_str() else {
        say_once(
            console,
            format!(
                "cannot check the rustc guard {spelling} selected by {source}: its path is not plain text"
            ),
        );
        return;
    };
    match probe_guard(console, text, root, env) {
        GuardProbe::Current => {}
        GuardProbe::Mismatch(proto) => say_once(
            console,
            format!(
                "the rustc guard {spelling} selected by {source} speaks protocol {proto}, this brokkr expects {GUARD_PROTOCOL} - {advice}"
            ),
        ),
        GuardProbe::Stale(why) => say_once(
            console,
            format!("the rustc guard {spelling} selected by {source} {why} - {advice}"),
        ),
    }
}

fn status(console: &ConsoleSession, config_path: &std::path::Path) -> Result<(), DevError> {
    let (doc, _) = load_doc(config_path)?;
    let configured = configured_wrapper(&doc, config_path)?;
    let install_path = guard_bin_path().ok();
    report_effective_wrappers(console);
    match classify_wrapper(configured, install_path.as_deref()) {
        Wrapper::ThisInstall => {
            if let Some(wrapper) = configured {
                report_configured_guard(
                    console,
                    config_path,
                    wrapper,
                    "guard installed",
                    "run `brokkr install` in the brokkr repo to update it",
                );
            }
        }
        Wrapper::OtherBrokkrGuard(path) => {
            let wrapper = path.to_string_lossy();
            report_configured_guard(
                console,
                config_path,
                wrapper.as_ref(),
                "a brokkr guard from another install is configured",
                "run `brokkr guard --remove` to clear the other install's path, then `brokkr guard --install` here",
            );
        }
        Wrapper::Foreign(wrapper) => {
            console.guard_msg(&format!(
                "a different wrapper is enrolled: build.{WRAPPER_KEY} = \"{wrapper}\" in {}",
                crate::output::path(config_path)
            ));
        }
        Wrapper::None => {
            console.guard_msg(&format!(
                "guard not enrolled (no build.{WRAPPER_KEY} in {}) - `brokkr guard --install` enrolls it",
                crate::output::path(config_path)
            ));
        }
    }
    Ok(())
}

/// Describe a Cargo launch from this directory with the current environment.
/// An individual launch may add command-line config or change its environment.
fn report_effective_wrappers(console: &ConsoleSession) {
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    let cwd = std::env::current_dir().map_err(DevError::from);
    let files = cwd
        .as_ref()
        .map_err(|e| DevError::Config(e.to_string()))
        .and_then(|cwd| crate::rustflags::read_config_files_under(cwd, env));
    let (cwd, files) = match (cwd, files) {
        (Ok(cwd), Ok(files)) => (cwd, files),
        (_, Err(error)) | (Err(error), _) => {
            console.guard_msg(&format!("effective Cargo wrappers unavailable: {error}"));
            return;
        }
    };
    let config_env = crate::rustflags::merged_config_env(&files).map_err(|e| e.to_string());
    let config_env_ref = config_env.as_deref().map_err(String::as_str);
    let mut routes = Vec::new();
    let mut selected = true;
    for kind in WrapperKind::ALL {
        let key = kind.key();
        match kind.select(env, &files) {
            Ok(Some(WrapperSelection::Disabled(source))) => {
                let source = source.description(key);
                console.guard_msg(&format!("effective {key}: disabled by {source}"));
            }
            Ok(Some(WrapperSelection::Enabled { value, source })) => {
                let shown = format!("{value:?}");
                let route = RoutedWrapper::route(kind, value, source, &cwd, env, config_env_ref);
                let found = match &route.executable {
                    Ok(path) => format!("first candidate {}", output::path(path)),
                    Err(why) => format!("lookup failed: {why}"),
                };
                // The outer wrapper spawns the inner word itself, with
                // whatever cwd and PATH it chooses.
                let caveat = if matches!(kind, WrapperKind::Workspace) && !routes.is_empty() {
                    " (looked up here; the outer wrapper may run something else)"
                } else {
                    ""
                };
                console.guard_msg(&format!(
                    "effective {key}: {shown} from {}, {found}{caveat}",
                    route.source
                ));
                routes.push(route);
            }
            Ok(None) => console.guard_msg(&format!("effective {key}: none selected")),
            Err(error) => {
                selected = false;
                console.guard_msg(&format!("effective {key} unavailable: {error}"));
            }
        }
    }
    // Building the chain checks each brokkr guard it routes through
    // (`check_routed`), handshaking the executable reported above.
    let chain = match (&config_env, selected) {
        (Err(error), _) => Err(format!("cargo config [env] is unreadable: {error}")),
        (Ok(_), false) => return,
        (Ok(config_env), true) => crate::target_platform::CargoProbe::from_routes(
            console, &cwd, env, &files, config_env, &routes,
        )
        .map(drop)
        .map_err(|e| e.to_string()),
    };
    if let Err(error) = chain {
        console.guard_msg(&format!("effective compiler chain unavailable: {error}"));
    }
}

fn report_configured_guard(
    console: &ConsoleSession,
    config_path: &Path,
    wrapper: &str,
    heading: &str,
    update: &str,
) {
    console.guard_msg(&format!(
        "{heading}: build.{WRAPPER_KEY} = \"{wrapper}\" in {}",
        crate::output::path(config_path)
    ));
    match enrolled_probe(console, config_path, wrapper) {
        GuardProbe::Current => {
            console.guard_msg(&format!("guard protocol {GUARD_PROTOCOL}: current"));
        }
        GuardProbe::Mismatch(proto) => console.warn(&format!(
            "guard speaks protocol {proto}, this brokkr expects {GUARD_PROTOCOL} - {update}"
        )),
        GuardProbe::Stale(why) => console.warn(&format!("guard {why} - {update}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn malformed_build_and_wrapper_are_config_errors() {
        let path = Path::new("config.toml");
        for text in [
            "build = 1\n",
            "[[build]]\n",
            "build = { rustc-wrapper = false }\n",
            "[build]\nrustc-wrapper = ['sccache']\n",
        ] {
            let doc = text.parse().unwrap();
            assert!(matches!(
                configured_wrapper(&doc, path),
                Err(DevError::Config(_))
            ));
        }
    }

    #[test]
    fn remove_unsets_inline_wrapper_and_preserves_other_settings() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("guard", "remove_inline");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "build = { rustc-wrapper = '/old/bin/brokkr-rustc-guard', jobs = 2 } # keep\n",
        )
        .unwrap();

        do_remove(console, &path).unwrap();

        let (doc, text) = load_doc(&path).unwrap();
        assert_eq!(configured_wrapper(&doc, &path).unwrap(), None);
        assert_eq!(doc["build"]["jobs"].as_integer(), Some(2));
        assert!(text.unwrap().contains("# keep"));
    }

    #[test]
    fn save_refuses_modified_or_newly_created_config() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("guard", "concurrent_edit");
        let path = dir.join("config.toml");
        let edited = "[build]\nrustc-wrapper = '/bin/brokkr-rustc-guard'\n"
            .parse()
            .unwrap();

        for original in [None, Some("# original\n")] {
            if let Some(text) = original {
                std::fs::write(&path, text).unwrap();
            }
            let (_, snapshot) = load_doc(&path).unwrap();
            assert_eq!(snapshot.as_deref(), original);
            let concurrent = if original.is_none() {
                ""
            } else {
                "# concurrent comment\n"
            };
            std::fs::write(&path, concurrent).unwrap();

            assert!(matches!(
                save_doc(console, &path, &edited, snapshot.as_deref()),
                Err(DevError::Refused(_))
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), concurrent);
        }
    }

    #[test]
    fn a_routed_guard_is_recognised_by_its_name_or_its_target() {
        let dir = crate::test_scratch::SCRATCH.dir("guard", "routed_recognition");
        let guard = dir.join(GUARD);
        std::fs::write(&guard, "").unwrap();
        let alias = dir.join("rustc-fence");
        std::os::unix::fs::symlink(&guard, &alias).unwrap();
        let other = dir.join("sccache");
        std::fs::write(&other, "").unwrap();
        assert!(is_brokkr_guard(OsStr::new(GUARD), None));
        assert!(is_brokkr_guard(alias.as_os_str(), Some(&alias)));
        assert!(!is_brokkr_guard(other.as_os_str(), Some(&other)));
        assert!(!is_brokkr_guard(OsStr::new("not-brokkr-rustc-guard"), None));
    }

    #[test]
    fn enrollment_uses_path_or_the_home_config_anchor_outside_the_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_scratch::SCRATCH.dir("guard", "enrollment");
        let cwd = dir.join("project");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("brokkr-rustc-guard");
        std::fs::write(&tool, "").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let entries = [crate::rustflags::ConfigEnvEntry {
            key: "PATH".into(),
            value: bin.into_os_string(),
            force: true,
        }];
        let config = dir.join(".cargo/config.toml");
        for word in ["brokkr-rustc-guard", "bin/brokkr-rustc-guard"] {
            let route = enrolled_route(&config, word, &cwd, Ok(&entries));
            assert_eq!(route.executable, Ok(tool.clone()));
        }
    }

    #[test]
    fn a_routed_bare_name_is_looked_up_on_the_forced_config_env_path() {
        use crate::target_platform::ToolSource;
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_scratch::SCRATCH.dir("guard", "routed_lookup");
        let tool = dir.join("tool");
        std::fs::write(&tool, "").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let entries = [crate::rustflags::ConfigEnvEntry {
            key: "PATH".into(),
            value: dir.clone().into_os_string(),
            force: true,
        }];
        let env = crate::rustflags::EffectiveEnv::new(&[("PATH", "/nonexistent")]);
        let route = |config_env| {
            RoutedWrapper::route(
                WrapperKind::General,
                OsString::from("tool"),
                ToolSource::Environment("RUSTC_WRAPPER"),
                &dir,
                env,
                config_env,
            )
        };
        assert_eq!(route(Ok(&entries)).executable, Ok(tool));
        assert!(
            route(Err("bad"))
                .executable
                .unwrap_err()
                .contains("[env] is unreadable")
        );
        assert!(route(Ok(&[])).executable.is_err());
    }

    #[test]
    fn matching_handshake_requires_a_successful_exit() {
        let mut capture = output::CapturedOutput {
            ending: output::Ending::Exited(1),
            stdout: format!("{GUARD_HANDSHAKE_PREFIX}{GUARD_PROTOCOL}\n").into_bytes(),
            stderr: Vec::new(),
            elapsed: std::time::Duration::ZERO,
        };
        assert!(matches!(
            interpret_handshake(&capture),
            GuardProbe::Stale(_)
        ));

        capture.ending = output::Ending::Exited(0);
        assert!(matches!(interpret_handshake(&capture), GuardProbe::Current));
    }
}
