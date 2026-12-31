//! Configured Cargo target triples and evaluation of target selectors.

use super::{ConsoleSession, EffectiveEnv};
use crate::error::DevError;
use std::path::{Path, PathBuf};

pub(crate) const BUILD_TARGET_ENV: &str = "CARGO_BUILD_TARGET";

/// Raw `build.target` from one layer, including values Cargo may reject.
///
/// This and the other launch-side readers of `build` (the `build-dir` and
/// `build.rustdoc` lookups in `CargoLaunchConfig::discover_for`,
/// `string_destination`, `build_table_flags`) read a non-table `build`
/// as absent on purpose. Alone, Cargo refuses one only when it decodes
/// `[build]` (against another file's table, at merge), and some commands
/// brokkr reconstructs through these readers never decode it (`cargo
/// metadata --no-deps` under a set `CARGO_TARGET_DIR`, as the `--no-build`
/// lookup of an existing binary runs, succeeds on Cargo 1.85). Where Cargo
/// does refuse, an answer here may still shape the arguments brokkr builds,
/// but Cargo then fails the command itself. Only the compiler and wrapper selection refuses it
/// (`target_platform`'s `build_setting`), because brokkr runs those programs itself.
pub(crate) fn build_target_value(doc: &toml::Table) -> Option<&toml::Value> {
    doc.get("build")?.as_table()?.get("target")
}

/// The targets that place a host sweep's programs. `None` is a config shape
/// brokkr cannot interpret. The error is `cargo_host`'s own, so a caller can
/// say why the list is unknown.
pub(crate) fn target_triples_for_sink(
    cargo_host: &dyn Fn() -> Result<String, DevError>,
    files: &[(PathBuf, toml::Table)],
    cargo_env: EffectiveEnv<'_>,
) -> Result<Option<Vec<String>>, DevError> {
    match resolve_targets(|| cargo_host().map_err(TargetError::Host), files, cargo_env) {
        Ok(targets) => Ok(Some(targets)),
        Err(TargetError::Unmodelled) => Ok(None),
        Err(TargetError::Host(error)) => Err(error),
    }
}

#[derive(Debug)]
pub(super) enum TargetError {
    Unmodelled,
    Host(DevError),
}

pub(super) fn configured_targets(
    console: &ConsoleSession,
    root: &Path,
    files: &[(PathBuf, toml::Table)],
    env: EffectiveEnv<'_>,
) -> Result<Vec<String>, TargetError> {
    resolve_targets(
        || crate::target_platform::cargo_host(console, root, env).map_err(TargetError::Host),
        files,
        env,
    )
}

/// Approximate the target keys for the existing rustflags placement. Cargo
/// appends whitespace-split env entries to a configured array, treats a
/// scalar as one target, and uses the canonical stem for JSON targets. This
/// approximation takes the env list first, splits on commas, and uses a
/// lexical stem, so it is exact only over the entries it decodes. An entry
/// spelled `host-tuple` asks `cargo_host`, called only then, for the host
/// Cargo was itself built for, which is what Cargo expands it to and need
/// not be the rustc chain's host; an unanswered lookup makes the whole list
/// unknown, since dropping the entry would let the rest decide for it.
/// Changing these rules can move the injection between flag layers for
/// valid configs and change a bench's inputs. Launch admission uses the
/// shared input lookup and needs only presence. An empty list is the
/// implicit host build (no target configured); `Unmodelled` means the legacy
/// placement cannot interpret the config shape.
fn resolve_targets(
    cargo_host: impl Fn() -> Result<String, TargetError>,
    files: &[(PathBuf, toml::Table)],
    cargo_env: EffectiveEnv<'_>,
) -> Result<Vec<String>, TargetError> {
    let mut cached = None;
    let host = &mut || {
        if let Some(value) = &cached {
            return Ok(String::clone(value));
        }
        let value = cargo_host()?;
        cached = Some(value.clone());
        Ok(value)
    };
    if let Some(value) = cargo_env
        .get_os(BUILD_TARGET_ENV)
        .and_then(|value| value.into_string().ok())
        && let Some(targets) = parse_target_values(&value, host)?
    {
        return Ok(targets);
    }
    let mut merged: Option<Vec<String>> = None;
    let mut was_string: Option<bool> = None;
    for (_, doc) in files.iter().rev() {
        let Some(value) = build_target_value(doc) else {
            continue;
        };
        let is_string = matches!(value, toml::Value::String(_));
        if was_string.is_some_and(|was| was != is_string) {
            return Err(TargetError::Unmodelled);
        }
        was_string = Some(is_string);
        match value {
            toml::Value::String(value) => {
                merged = Some(parse_target_values(value, host)?.unwrap_or_default());
            }
            toml::Value::Array(values) => {
                let targets = values
                    .iter()
                    .map(|value| value.as_str())
                    .collect::<Option<Vec<_>>>()
                    .ok_or(TargetError::Unmodelled)?;
                let list = merged.get_or_insert_with(Vec::new);
                for value in targets {
                    list.extend(target_key_triple(value, host)?);
                }
            }
            _ => return Err(TargetError::Unmodelled),
        }
    }
    Ok(merged.unwrap_or_default())
}

fn parse_target_values(
    value: &str,
    host: &mut dyn FnMut() -> Result<String, TargetError>,
) -> Result<Option<Vec<String>>, TargetError> {
    let mut targets = Vec::new();
    for value in value.split(',') {
        targets.extend(target_key_triple(value, host)?);
    }
    Ok((!targets.is_empty()).then_some(targets))
}

fn target_key_triple(
    value: &str,
    host: &mut dyn FnMut() -> Result<String, TargetError>,
) -> Result<Option<String>, TargetError> {
    let target = value.trim();
    if target.is_empty() {
        return Ok(None);
    }
    if target == crate::target_platform::HOST_TUPLE {
        return host().map(Some);
    }
    let path = Path::new(target);
    Ok(Some(
        path.file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(target)
            .to_owned(),
    ))
}

/// The platform a cargo `[target.*]` selector is matched against.
///
/// The host is a [`CompilerHost`](crate::target_platform::CompilerHost)
/// observed through the chain Cargo runs, never brokkr's own build facts:
/// Cargo matches the compiler's answer, which a selected `RUSTC` or a
/// wrapper can make differ from the binary brokkr is.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Platform<'a> {
    /// A triple with the compiler's cfg facts for it: a `[[check]]` sweep's
    /// `target`, or the observed compiler host.
    Target(&'a crate::target_platform::TargetFacts),
    /// A triple brokkr has no facts for (an ambient `build.target` other than
    /// the host, or a host whose cfg probe failed), or `None` for a host whose
    /// `-vV` failed: every cfg atom is undecided, so only selectors that need
    /// none (`cfg(all())`) are judged, and with no triple no bare table
    /// matches.
    Unknown(Option<&'a str>),
}

impl<'a> Platform<'a> {
    /// The triple a bare `[target.<triple>]` selector must equal.
    pub(super) fn triple(self) -> Option<&'a str> {
        match self {
            Self::Target(target) => Some(target.triple()),
            Self::Unknown(triple) => triple,
        }
    }

    /// Whether `key = "value"` holds, or `None` when unmodelled.
    fn key_matches(self, key: &str, value: &str) -> Option<bool> {
        match self {
            Self::Target(target) => target.cfg().key_matches(key, value),
            Self::Unknown(_) => None,
        }
    }

    /// Whether bare `name` holds, or `None` when unmodelled.
    fn flag(self, name: &str) -> Option<bool> {
        match self {
            Self::Target(target) => target.cfg().flag(name),
            Self::Unknown(_) => None,
        }
    }
}

/// Evaluate a cargo `cfg(...)` selector body against `platform`. Any atom the
/// platform does not decide makes the whole expression undecided (`None`).
pub(crate) fn eval_cfg_on(expr: &str, platform: Platform<'_>) -> Option<bool> {
    let (value, rest) = parse_expr(expr.trim(), platform)?;
    rest.trim().is_empty().then_some(value)
}

/// Parse one predicate and return it with the unconsumed remainder.
fn parse_expr<'a>(s: &'a str, host: Platform<'_>) -> Option<(bool, &'a str)> {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    let (ident, rest) = s.split_at(end);
    if ident.is_empty() {
        return None;
    }
    let rest = rest.trim_start();

    if let Some(inner) = rest.strip_prefix('(') {
        let (args, after) = parse_args(inner, host)?;
        let value = match ident {
            // `all()` of nothing is vacuously true - that is `cfg(all())`, the
            // idiomatic "every target" selector this module also injects into.
            "all" => args.iter().all(|a| *a),
            "any" => args.iter().any(|a| *a),
            // Exactly one operand, as cargo's grammar requires.
            "not" => match args.as_slice() {
                [one] => !one,
                _ => return None,
            },
            _ => return None,
        };
        return Some((value, after));
    }

    if let Some(after_eq) = rest.strip_prefix('=') {
        let after_eq = after_eq.trim_start();
        let quoted = after_eq.strip_prefix('"')?;
        let close = quoted.find('"')?;
        let (value, after) = quoted.split_at(close);
        return Some((host.key_matches(ident, value)?, &after[1..]));
    }

    // The boolean literals of cargo's cfg grammar, never flag names.
    match ident {
        "true" => return Some((true, rest)),
        "false" => return Some((false, rest)),
        _ => {}
    }
    // Bare flag: `unix`, `windows`.
    Some((host.flag(ident)?, rest))
}

/// Parse a comma-separated argument list up to the closing paren, returning the
/// evaluated arguments and the remainder after the paren. An argument that
/// cannot be evaluated poisons the whole expression.
fn parse_args<'a>(mut s: &'a str, host: Platform<'_>) -> Option<(Vec<bool>, &'a str)> {
    let mut args = Vec::new();
    loop {
        s = s.trim_start();
        if let Some(after) = s.strip_prefix(')') {
            return Some((args, after));
        }
        let (value, rest) = parse_expr(s, host)?;
        args.push(value);
        s = rest.trim_start();
        // Operands are comma-separated; two side by side are malformed, as
        // cargo parses them, never read as a list.
        if let Some(next) = s.strip_prefix(',') {
            s = next;
        } else if !s.starts_with(')') {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_failure_preserves_the_probe_error_and_rejects_the_whole_list() {
        let env = EffectiveEnv::new(&[(BUILD_TARGET_ENV, "other,host-tuple")]);
        let result = resolve_targets(
            || Err(TargetError::Host(DevError::Build("probe failed".into()))),
            &[],
            env,
        );
        assert!(
            matches!(result, Err(TargetError::Host(DevError::Build(message))) if message == "probe failed")
        );
    }

    #[test]
    fn repeated_host_entries_share_one_probe() {
        let env = EffectiveEnv::new(&[(BUILD_TARGET_ENV, "host-tuple,host-tuple")]);
        let asked = std::cell::Cell::new(false);
        let result = resolve_targets(
            || {
                assert!(!asked.replace(true));
                Ok("host".into())
            },
            &[],
            env,
        );
        assert!(matches!(result, Ok(targets) if targets == ["host", "host"]));
    }
}
