//! The user-wide `brokkr.toml`: an XDG-resolved config carrying conventions
//! that belong to the developer rather than to any one project.
//!
//! It is deliberately a *thin* layer. Only `[[textlint]]` (with its
//! `[textlint_preset.*]` blocks) and `[[script_check]]` are accepted, because
//! those are the two sections that express a personal convention - "never write
//! this phrase", "this script must keep passing" - rather than a fact about a
//! particular tree. Everything else in `brokkr.toml` describes the project
//! (its datasets, its sweeps, its bin targets) and has no meaning outside one.
//! Rejecting the rest at parse time keeps that boundary from eroding.
//!
//! Four keys are the opposite case, and never belong to a project:
//! `results_server`, where this user's script-bench runs are stored, and
//! `build_budget` and `build_free_percent`, which limit what the builds of all
//! projects take on this machine, and `build_env` for inherited build settings.
//! Composition takes them out of the user table
//! before anything merges, so they never reach the composed config (nor a run's
//! stored copy of it), and refuses them in every project layer.
//!
//! Composition reads this table as the lowest-precedence layer before any
//! config section is parsed. Project loading and environment reporting both
//! use `compose`, so presets can resolve across the user and project layers.
//! Unit-test composition substitutes no user layer. The file reader is also
//! exercised directly with fixture paths and a warning sink.

use std::path::{Path, PathBuf};

use crate::error::DevError;

use super::{read_layer, toml_syntax_error};

/// Env override for the user-wide config path. A set-but-empty value disables
/// the user-wide layer entirely, which is the documented opt-out for a shell
/// or CI job that must see only the project's own rules.
#[cfg(not(test))]
const USER_CONFIG_ENV: &str = "BROKKR_USER_CONFIG";

/// Why composition proceeded without a user config layer.
#[derive(Debug, Clone)]
#[cfg_attr(test, allow(dead_code))] // Fixture composition skips ambient user config.
pub(crate) enum UserConfigAbsence {
    Disabled,
    NoConfigDirectory,
    MissingDefault(PathBuf),
    MissingOverride(PathBuf),
}

impl UserConfigAbsence {
    pub(crate) fn missing_path(&self) -> Option<&Path> {
        match self {
            Self::MissingDefault(path) | Self::MissingOverride(path) => Some(path),
            Self::Disabled | Self::NoConfigDirectory => None,
        }
    }
}

/// Resolve an already-read override. Kept separate so tests can cover the
/// explicit opt-out without mutating the process-wide environment.
///
/// Empty disables the layer, as documented, unlike the XDG variables, where
/// empty means unset. A relative override is opened against the invocation
/// cwd like any path in an environment variable; it is read once at startup
/// and brokkr never changes its cwd, so it has one meaning per invocation.
/// Refusing either would break a setup that loads today.
pub(super) fn user_config_path_from_override(
    override_path: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(v) = override_path {
        if v.is_empty() {
            return None;
        }
        return Some(PathBuf::from(v));
    }
    let dir = crate::user_dirs::xdg_config_home()?;
    Some(dir.join("brokkr").join("brokkr.toml"))
}

/// The only top-level keys a user-wide config may carry.
///
/// None of them reaches `brokkr install`, which therefore doesn't recheck this
/// file after its lock wait (`ConfigSources::project_unchanged`). A new key
/// that does reach it has to join that recheck.
pub(super) const USER_CONFIG_KEYS: [&str; 7] = [
    "textlint",
    "textlint_preset",
    "script_check",
    RESULTS_SERVER_KEY,
    BUILD_BUDGET_KEY,
    BUILD_FREE_PERCENT_KEY,
    BUILD_ENV_KEY,
];

/// The keys no project layer may set.
pub(super) const USER_ONLY_KEYS: [&str; 4] = [
    RESULTS_SERVER_KEY,
    BUILD_BUDGET_KEY,
    BUILD_FREE_PERCENT_KEY,
    BUILD_ENV_KEY,
];

const BUILD_ENV_KEY: &str = "build_env";

pub(super) fn take_build_env(
    table: &mut toml::Table,
    path: &Path,
) -> Result<std::collections::BTreeSet<String>, DevError> {
    table.remove(BUILD_ENV_KEY).map_or_else(
        || Ok(Default::default()),
        |value| {
            value.try_into().map_err(|e| {
                DevError::Config(format!(
                    "{}: build_env must be an array of variable names: {e}",
                    crate::output::path(path)
                ))
            })
        },
    )
}

const BUILD_BUDGET_KEY: &str = "build_budget";
const BUILD_FREE_PERCENT_KEY: &str = "build_free_percent";

/// What the builds of every project may take on this machine together
/// (`crate::build_store`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildLimits {
    /// No limit when absent.
    pub max_bytes: Option<u64>,
    /// The share of a filesystem to keep free, 0 to [`MOST_FREE_PERCENT`].
    pub free_percent: Option<u8>,
}

const MOST_FREE_PERCENT: u8 = 90;

/// Take the build limits out of the user table, validated.
pub(super) fn take_build_limits(
    table: &mut toml::Table,
    path: &Path,
) -> Result<BuildLimits, DevError> {
    let at = |key: &str, msg: String| {
        DevError::Config(format!("{}: {key}: {msg}", crate::output::path(path)))
    };
    let max_bytes = table
        .remove(BUILD_BUDGET_KEY)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| "must be a string such as \"300G\"".to_owned())
                .and_then(str::parse::<crate::config::hosts::ByteSize>)
                .map(crate::config::hosts::ByteSize::bytes)
                .map_err(|msg| at(BUILD_BUDGET_KEY, msg))
        })
        .transpose()?;
    let free_percent = table
        .remove(BUILD_FREE_PERCENT_KEY)
        .map(|value| {
            value
                .as_integer()
                .and_then(|percent| u8::try_from(percent).ok())
                .filter(|percent| *percent <= MOST_FREE_PERCENT)
                .ok_or_else(|| {
                    at(
                        BUILD_FREE_PERCENT_KEY,
                        format!("must be a whole number from 0 to {MOST_FREE_PERCENT}"),
                    )
                })
        })
        .transpose()?;
    Ok(BuildLimits {
        max_bytes,
        free_percent,
    })
}

/// The user-only key naming a results server.
pub(super) const RESULTS_SERVER_KEY: &str = "results_server";

/// A results server, as the user-wide `results_server` key names it,
/// validated once: an `http` or `https` URL with a host, no credentials, no
/// query or fragment, and an optional path prefix (for a proxy that routes by
/// path). Trailing slashes on the path are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultsServer {
    /// The URL as messages name it: scheme, authority and path prefix.
    pub shown: String,
    /// `shown` with the wire's route appended, where every request goes.
    pub endpoint: ureq::http::Uri,
}

impl ResultsServer {
    /// Validate a configured URL; the error says what is wrong with it.
    pub fn parse(value: &str) -> Result<Self, String> {
        let (shown, endpoint) = brokkr_results_client::from_base(value)?;
        Ok(Self { shown, endpoint })
    }
}

#[cfg(test)]
#[test]
fn results_server_url_errors_omit_credentials() {
    for (url, reason) in [
        ("https://user:secret@host", "carries credentials"),
        (
            "ftp://user:secret@host",
            "must be an http:// or https:// URL",
        ),
        ("https://user:secret@host name", "not a URL"),
    ] {
        let Err(error) = ResultsServer::parse(url) else {
            panic!("invalid results server URL accepted");
        };
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("user:secret"), "{error}");
    }
}

/// Take `results_server` out of the user table, validated, so it never
/// merges with a project's config.
pub(super) fn take_results_server(
    table: &mut toml::Table,
    path: &Path,
) -> Result<Option<ResultsServer>, DevError> {
    let Some(value) = table.remove(RESULTS_SERVER_KEY) else {
        return Ok(None);
    };
    let at = |msg: String| {
        DevError::Config(format!(
            "{}: {RESULTS_SERVER_KEY}: {msg}",
            crate::output::path(path)
        ))
    };
    let text = value
        .as_str()
        .ok_or_else(|| at("must be a URL string".into()))?;
    ResultsServer::parse(text).map(Some).map_err(at)
}

/// Refuse the user's own keys in a project layer (the project's `brokkr.toml`
/// or a file it includes), naming that file. A table of that name is not the
/// key: it stays the hostname section it always was.
pub(super) fn refuse_user_only_keys(layers: &[(PathBuf, toml::Table)]) -> Result<(), DevError> {
    for (path, table) in layers {
        for key in USER_ONLY_KEYS {
            if table.get(key).is_some_and(|v| !v.is_table()) {
                return Err(DevError::Config(format!(
                    "{}: '{key}' belongs to the user, not to a project: set it in the \
                     user-wide brokkr.toml, where it applies to every project",
                    crate::output::path(path)
                )));
            }
        }
    }
    Ok(())
}

/// Read the raw user-wide table for config composition. The allow-list is
/// checked here, at the layer boundary, before the table can merge with a
/// project config. Keeping it raw lets presets and named entries resolve with
/// the project layers that sit above it.
#[cfg(not(test))]
pub(super) fn load_user_table(warn: &mut dyn FnMut(&str)) -> Result<UserConfigRead, DevError> {
    // The version banner also reads this layer outside command startup.
    crate::user_dirs::checked_home()?;
    let override_path = crate::startup::var_os(USER_CONFIG_ENV);
    let explicit = override_path.is_some();
    let Some(path) = user_config_path_from_override(override_path) else {
        let absence = if explicit {
            UserConfigAbsence::Disabled
        } else {
            UserConfigAbsence::NoConfigDirectory
        };
        return Ok(UserConfigRead::Absent(absence));
    };
    crate::build_store::check_path(&path)?;
    match read_user_table(Some(path.clone()), explicit, warn)? {
        Some(layer) => Ok(UserConfigRead::Loaded(layer)),
        None if explicit => Ok(UserConfigRead::Absent(UserConfigAbsence::MissingOverride(
            path,
        ))),
        None => Ok(UserConfigRead::Absent(UserConfigAbsence::MissingDefault(
            path,
        ))),
    }
}

#[cfg(not(test))]
pub(super) enum UserConfigRead {
    Loaded((PathBuf, toml::Table)),
    Absent(UserConfigAbsence),
}

pub(super) fn read_user_table(
    path: Option<PathBuf>,
    explicit: bool,
    warn: &mut dyn FnMut(&str),
) -> Result<Option<(PathBuf, toml::Table)>, DevError> {
    let Some(path) = path else {
        return Ok(None);
    };
    // A by-name read with no size bound on purpose: the user picks this path
    // and may point it at a device such as /dev/null, which a regular-file
    // probe would turn into a silent absence. The open blocks like any
    // reader's: a FIFO with a writer loads today, so refusing one would break
    // a working config, and a FIFO with no writer waits for one. The read
    // stops at the first byte no TOML document holds, so an endless device
    // such as /dev/zero refuses instead of filling memory.
    let at = |e: std::io::Error| DevError::Config(format!("{}: {e}", crate::output::path(&path)));
    // Only the open can say that there is no file.
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A missing override has always meant an optional layer. Warn
            // here while the attempted path and its caller's intent are known.
            if explicit {
                warn(&format!(
                    "BROKKR_USER_CONFIG file {} was not found. \
                     Continuing without the user-wide config.",
                    crate::output::path(&path)
                ));
            }
            return Ok(None);
        }
        Err(e) => return Err(at(e)),
    };
    let (text, _) = read_layer(&file, &path, warn).map_err(at)?;
    parse_user_table(&text, &path).map(|table| Some((path, table)))
}

#[cfg(test)]
#[test]
fn user_config_warns_only_for_an_explicit_missing_file() {
    let path = crate::test_scratch::SCRATCH.path("user-config", "missing.toml");
    let mut warnings = Vec::new();
    let mut check = |path, explicit| {
        assert!(matches!(
            read_user_table(path, explicit, &mut |msg| warnings.push(msg.to_owned())),
            Ok(None)
        ));
    };
    check(
        user_config_path_from_override(Some(std::ffi::OsString::new())),
        true,
    );
    check(Some(path.clone()), false);
    check(Some(path.clone()), true);
    assert_eq!(
        warnings,
        [format!(
            "BROKKR_USER_CONFIG file {} was not found. \
             Continuing without the user-wide config.",
            crate::output::path(&path)
        )]
    );
}

pub(super) fn parse_user_table(text: &str, path: &Path) -> Result<toml::Table, DevError> {
    let at = |msg: String| DevError::Config(format!("{}: {msg}", crate::output::path(path)));

    // Both the source excerpt and the decoder's message can contain input.
    let root: toml::Value = toml::from_str(text).map_err(|e| at(toml_syntax_error(text, &e)))?;
    let table = root
        .as_table()
        .ok_or_else(|| at("root is not a table".into()))?;

    for key in table.keys() {
        if !USER_CONFIG_KEYS.contains(&key.as_str()) {
            return Err(at(format!(
                "'{key}' is not allowed in the user-wide config, which carries \
                 [[textlint]], [textlint_preset.*], [[script_check]], \
                 results_server, build_budget, build_free_percent and build_env only. \
                 Everything else describes one project and belongs in that \
                 project's brokkr.toml."
            )));
        }
    }
    Ok(table.clone())
}

#[cfg(test)]
#[test]
fn user_config_toml_errors_locate_the_error_without_printing_the_source() {
    let path = Path::new("user-layer.toml");
    let text = "# User configuration\nresults_server = \"https://user:secret@host\" trailing\n";
    let error = parse_user_table(text, path)
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(error.contains("user-layer.toml"), "{error}");
    assert!(error.contains("invalid TOML at line 2"), "{error}");
    assert!(!error.contains("secret"), "{error}");
}
