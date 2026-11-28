//! `brokkr guard`: enroll or retire the rustc-wrapper fence.
//!
//! The fence itself is `brokkr-rustc-guard` (`src/bin/rustc_guard.rs`), a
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

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::build_info::companions::{GUARD, sibling_bin_dir};
use crate::error::DevError;
use crate::lockfile::{GUARD_HANDSHAKE_PREFIX, GUARD_INFO_ARG, GUARD_PROTOCOL};
use crate::output;

const WRAPPER_KEY: &str = "rustc-wrapper";
const GUARD_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

// The version and wire fields are shared with the standalone guard through
// `lock_protocol.rs`. Bump the version there when admission behavior changes
// in a way brokkr depends on.
/// `brokkr guard [--install|--remove]`: bare shows status.
pub fn cmd_guard(install: bool, remove: bool) -> Result<(), DevError> {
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
        return do_install(&config_path);
    }
    if remove {
        return do_remove(&config_path);
    }
    status(&config_path)
}

/// The shipped guard to enroll. An effective wrapper depends on Cargo's
/// working directory and environment, including overrides of user config.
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
    let cargo_home = crate::user_dirs::cargo_home(&cwd, |name| std::env::var_os(name))?;
    Ok(crate::rustflags::selected_config_file(&cargo_home)
        .unwrap_or_else(|| cargo_home.join("config.toml")))
}

/// Refuse to edit a cargo home config brokkr cannot safely write: a legacy
/// `config` that exists but cargo's probe passed over (it could not be
/// opened, so the wrapper written to `config.toml` would be shadowed once it
/// can), or a destination that exists and is not a regular file once
/// symlinks are followed. A symlink to a regular file is edited through.
fn writable_destination(path: &std::path::Path) -> Result<(), DevError> {
    if let Some(dir) = path.parent() {
        let legacy = dir.join("config");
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
    crate::atomic_write::replace(path, edited.as_bytes())?;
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

fn do_install(config_path: &std::path::Path) -> Result<(), DevError> {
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
            status(config_path)?;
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
    save_doc(config_path, &doc, original.as_deref())?;
    output::guard_msg(&format!(
        "build.{WRAPPER_KEY} = \"{wrapper}\" written to {}",
        crate::output::path(config_path)
    ));
    output::guard_msg("a wrapper change invalidates cargo's fingerprint once per target dir");
    report_effective_wrappers();
    Ok(())
}

fn do_remove(config_path: &std::path::Path) -> Result<(), DevError> {
    let (mut doc, original) = load_doc(config_path)?;
    let Some(existing) = configured_wrapper(&doc, config_path)? else {
        output::guard_msg(&format!(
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
    save_doc(config_path, &doc, original.as_deref())?;
    output::guard_msg(&format!(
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

/// Exec the enrolled guard's handshake, bounded so an old guard that
/// misparses the flag - or one blocked on a draining compile lease - becomes
/// a distinct warning rather than a hang.
fn probe_guard(wrapper: &str) -> GuardProbe {
    let capture = output::run_captured_with_env_and_deadline(
        wrapper,
        &[GUARD_INFO_ARG],
        std::path::Path::new("/"),
        &[],
        GUARD_PROBE_TIMEOUT,
        None,
        crate::shutdown::ChildIsolation::Inherit,
    );
    let capture = match capture {
        Ok(c) => c,
        Err(e) => return GuardProbe::Stale(format!("could not be executed: {e}")),
    };
    if capture.killed_on_deadline() {
        return GuardProbe::Stale(format!(
            "did not answer the handshake within {}s",
            GUARD_PROBE_TIMEOUT.as_secs()
        ));
    }
    interpret_handshake(&capture.captured)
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
    if proto == GUARD_PROTOCOL {
        GuardProbe::Current
    } else {
        GuardProbe::Mismatch(proto)
    }
}

/// The stale-guard warning for the enrolled wrapper, or `None` when the
/// enrolled guard is current or no brokkr guard is enrolled at all (an
/// unenrolled or foreign wrapper is `brokkr guard`'s business, not a
/// per-command warning).
fn stale_warning() -> Option<String> {
    let config_path = cargo_config_path().ok()?;
    let (doc, _) = load_doc(&config_path).ok()?;
    let wrapper = configured_wrapper(&doc, &config_path).ok()??;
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
    match probe_guard(wrapper) {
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
pub fn warn_if_guard_stale() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Some(warning) = stale_warning() {
            output::warn(&warning);
        }
    });
}

fn status(config_path: &std::path::Path) -> Result<(), DevError> {
    let (doc, _) = load_doc(config_path)?;
    let configured = configured_wrapper(&doc, config_path)?;
    let install_path = guard_bin_path().ok();
    report_effective_wrappers();
    match classify_wrapper(configured, install_path.as_deref()) {
        Wrapper::ThisInstall => {
            if let Some(wrapper) = configured {
                report_configured_guard(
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
                config_path,
                wrapper.as_ref(),
                "a brokkr guard from another install is configured",
                "run `brokkr guard --remove` to clear the other install's path, then `brokkr guard --install` here",
            );
        }
        Wrapper::Foreign(wrapper) => {
            output::guard_msg(&format!(
                "a different wrapper is enrolled: build.{WRAPPER_KEY} = \"{wrapper}\" in {}",
                crate::output::path(config_path)
            ));
        }
        Wrapper::None => {
            output::guard_msg(&format!(
                "guard not enrolled (no build.{WRAPPER_KEY} in {}) - `brokkr guard --install` enrolls it",
                crate::output::path(config_path)
            ));
        }
    }
    Ok(())
}

/// Describe a Cargo launch from this directory with the current environment.
/// An individual launch may add command-line config or change its environment.
fn report_effective_wrappers() {
    let env = crate::rustflags::EffectiveEnv::new(&[]);
    let files = std::env::current_dir()
        .map_err(DevError::from)
        .and_then(|cwd| crate::rustflags::read_config_files_under(&cwd, env));
    let files = match files {
        Ok(files) => files,
        Err(error) => {
            output::guard_msg(&format!("effective Cargo wrappers unavailable: {error}"));
            return;
        }
    };
    for (key, env_keys) in [
        (WRAPPER_KEY, ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"]),
        (
            "rustc-workspace-wrapper",
            [
                "RUSTC_WORKSPACE_WRAPPER",
                "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            ],
        ),
    ] {
        let setting = env_keys
            .into_iter()
            .find_map(|name| {
                env.get_os(name)
                    .and_then(|value| value.into_string().ok())
                    .map(|value| (Some(value), name.to_owned()))
            })
            .or_else(|| {
                files.iter().find_map(|(path, doc)| {
                    let value = doc.get("build")?.as_table()?.get(key)?;
                    let source = format!("build.{key} in {}", output::path(path));
                    Some((value.as_str().map(str::to_owned), source))
                })
            });
        match setting {
            Some((Some(value), source)) if value.is_empty() => {
                output::guard_msg(&format!("effective {key}: disabled by {source}"));
            }
            Some((Some(value), source)) => {
                output::guard_msg(&format!("effective {key}: {value:?} from {source}"));
            }
            Some((None, source)) => {
                output::guard_msg(&format!(
                    "effective {key} unavailable: {source} must be a string"
                ));
            }
            None => output::guard_msg(&format!("effective {key}: none selected")),
        }
    }
}

fn report_configured_guard(config_path: &Path, wrapper: &str, heading: &str, update: &str) {
    output::guard_msg(&format!(
        "{heading}: build.{WRAPPER_KEY} = \"{wrapper}\" in {}",
        crate::output::path(config_path)
    ));
    if !PathBuf::from(wrapper).exists() {
        output::warn(
            "cargo invocations that select the missing enrolled guard will fail until the owning install restores it or `brokkr guard --remove` unsets it",
        );
        return;
    }
    match probe_guard(wrapper) {
        GuardProbe::Current => {
            output::guard_msg(&format!("guard protocol {GUARD_PROTOCOL}: current"));
        }
        GuardProbe::Mismatch(proto) => output::warn(&format!(
            "guard speaks protocol {proto}, this brokkr expects {GUARD_PROTOCOL} - {update}"
        )),
        GuardProbe::Stale(why) => output::warn(&format!("guard {why} - {update}")),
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
        let dir = crate::test_scratch::scratch("guard", "remove_inline");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "build = { rustc-wrapper = '/old/bin/brokkr-rustc-guard', jobs = 2 } # keep\n",
        )
        .unwrap();

        do_remove(&path).unwrap();

        let (doc, text) = load_doc(&path).unwrap();
        assert_eq!(configured_wrapper(&doc, &path).unwrap(), None);
        assert_eq!(doc["build"]["jobs"].as_integer(), Some(2));
        assert!(text.unwrap().contains("# keep"));
    }

    #[test]
    fn save_refuses_modified_or_newly_created_config() {
        let dir = crate::test_scratch::scratch("guard", "concurrent_edit");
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
                save_doc(&path, &edited, snapshot.as_deref()),
                Err(DevError::Refused(_))
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), concurrent);
        }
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
