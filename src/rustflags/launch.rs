//! Effective launch environment and the Cargo settings that govern direct launches.

use super::{BUILD_TARGET_ENV, Platform, build_target_value, eval_cfg_on, read_config_files_under};
use crate::output::ConsoleSession;
use brokkr_child_env::{RUNNER_ENV_PREFIX, RUNNER_ENV_SUFFIX, RUSTDOC_ENV};
use std::path::{Path, PathBuf};

/// The environment Cargo receives, with the caller's explicit pairs taking
/// precedence over brokkr's inherited process environment. A present empty
/// value remains present: Cargo's config environment loader reads it instead
/// of treating it as unset, though a setting's parser may reject that value.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EffectiveEnv<'a> {
    overrides: &'a [(&'a str, &'a str)],
    unset: &'a [&'a str],
    full: Option<&'a crate::process::spawn::FullEnv>,
}

impl<'a> EffectiveEnv<'a> {
    pub(crate) fn new(overrides: &'a [(&'a str, &'a str)]) -> Self {
        Self::unsetting(overrides, &[])
    }

    pub(crate) fn unsetting(overrides: &'a [(&'a str, &'a str)], unset: &'a [&'a str]) -> Self {
        Self {
            overrides,
            unset,
            full: None,
        }
    }

    pub(crate) fn full(env: &'a crate::process::spawn::FullEnv) -> Self {
        Self {
            overrides: &[],
            unset: &[],
            full: Some(env),
        }
    }

    pub(crate) fn full_env(self) -> Option<&'a crate::process::spawn::FullEnv> {
        self.full
    }

    /// The final value Cargo sees. Removals win over explicit pairs, and
    /// the last explicit pair wins over the invocation's environment.
    pub(crate) fn get_os(self, key: &str) -> Option<std::ffi::OsString> {
        if let Some(env) = self.full {
            return env.get(std::ffi::OsStr::new(key)).cloned();
        }
        if self.unset.contains(&key) {
            return None;
        }
        self.overrides
            .iter()
            .rev()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| std::ffi::OsString::from(*value))
            .or_else(|| crate::startup::var_os(key))
    }

    pub(crate) fn contains(self, key: &str) -> bool {
        self.get_os(key).is_some()
    }

    pub(crate) fn pairs(self) -> &'a [(&'a str, &'a str)] {
        self.overrides
    }

    fn source(self, key: &str) -> Option<Source> {
        self.get_os(key).map(|value| Source {
            origin: SourceOrigin::Environment(value),
            key: key.to_owned(),
        })
    }
}

/// Where a cargo setting came from, kept with the key for a precise refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub(crate) origin: SourceOrigin,
    pub(crate) key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceOrigin {
    Environment(std::ffi::OsString),
    Config(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigEnvEntry {
    pub(crate) key: String,
    pub(crate) value: std::ffi::OsString,
    /// `force = true`: overrides an inherited environment value; without it
    /// the entry only fills a hole.
    pub(crate) force: bool,
}

/// The cargo config facts shared by check's direct lanes, serial shim, and
/// build concurrency decision. Paths are ordered from highest to lowest
/// precedence, and each file is parsed once for this discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CargoLaunchConfig {
    /// The host triple the runner key was chosen for (`None` when the probe
    /// failed). The serial shim installs its runner under this same key, so
    /// the approval and the installation rest on one observation.
    pub(crate) host: Option<String>,
    /// The host's runner: what cargo runs host binaries (a proc-macro's test
    /// harness, or every test of a host sweep) through.
    pub(crate) runner: Option<Source>,
    /// A target sweep's runner, possibly applying: the triple's own table or
    /// env spelling, or a `cfg(...)` table not proven false for it.
    pub(crate) target_runner: Option<Source>,
    /// An ambient build target. Always `None` for a target sweep, whose
    /// explicit `--target` overrides it.
    pub(crate) build_target: Option<Source>,
    pub(crate) rustdoc: Option<Source>,
    pub(crate) build_dir: bool,
    pub(crate) env: Vec<ConfigEnvEntry>,
}

impl CargoLaunchConfig {
    pub(crate) fn discover(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
    ) -> Result<Self, crate::error::DevError> {
        Self::discover_for(console, root, env, None)
    }

    /// The launch facts for a sweep that may carry a `target`.
    pub(crate) fn discover_for(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        target: Option<&crate::target_platform::TargetFacts>,
    ) -> Result<Self, crate::error::DevError> {
        let files = read_config_files_under(root, env)?;
        Self::from_files(console, root, env, target, &files)
    }

    /// [`Self::discover_for`] over a chain the caller already read.
    pub(crate) fn from_files(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        target: Option<&crate::target_platform::TargetFacts>,
        files: &[(PathBuf, toml::Table)],
    ) -> Result<Self, crate::error::DevError> {
        let observed = crate::target_platform::CompilerHost::observe(console, root, env, files);
        let host = observed.triple().map(str::to_owned);
        let runner_var = host.as_deref().map(runner_env_var);
        let runner = runner_var
            .as_deref()
            .and_then(|key| env.source(key))
            .or_else(|| config_runner_source(files, observed.platform()));
        let target_runner = target.and_then(|t| {
            env.source(&runner_env_var(t.triple()))
                .or_else(|| config_runner_source(files, Platform::Target(t)))
        });
        let build_target = if target.is_some() {
            None
        } else {
            // Direct launches need to detect any input, even one Cargo may
            // ignore or reject. This source is for the refusal message.
            env.source(BUILD_TARGET_ENV).or_else(|| {
                files.iter().find_map(|(path, doc)| {
                    build_target_value(doc).map(|_| Source {
                        origin: SourceOrigin::Config(path.clone()),
                        key: "build.target".into(),
                    })
                })
            })
        };
        // The serial shim needs the source to avoid replacing a configured
        // tool. The diagnostic phase has a separate legacy capability probe.
        let rustdoc = env
            .source(RUSTDOC_ENV)
            .or_else(|| env.source("CARGO_BUILD_RUSTDOC"))
            .or_else(|| config_source(files, "build", "rustdoc"));
        let build_dir = env.contains("CARGO_BUILD_BUILD_DIR")
            || files.iter().any(|(_, doc)| {
                doc.get("build")
                    .and_then(toml::Value::as_table)
                    .is_some_and(|build| build.contains_key("build-dir"))
            });
        let config_env = merged_config_env(files)?;

        Ok(Self {
            host,
            runner,
            target_runner,
            build_target,
            rustdoc,
            build_dir,
            env: config_env,
        })
    }
}

/// Cargo's documented env spelling for `[target.<triple>].runner`.
pub(crate) fn runner_env_var(triple: &str) -> String {
    format!(
        "{RUNNER_ENV_PREFIX}{}{RUNNER_ENV_SUFFIX}",
        triple.to_uppercase().replace('-', "_")
    )
}

fn config_source(files: &[(PathBuf, toml::Table)], table: &str, key: &str) -> Option<Source> {
    files.iter().find_map(|(path, doc)| {
        doc.get(table)
            .and_then(toml::Value::as_table)
            .filter(|values| values.contains_key(key))
            .map(|_| Source {
                origin: SourceOrigin::Config(path.clone()),
                key: format!("{table}.{key}"),
            })
    })
}

fn config_runner_source(
    files: &[(PathBuf, toml::Table)],
    platform: Platform<'_>,
) -> Option<Source> {
    files.iter().find_map(|(path, doc)| {
        let targets = doc.get("target")?.as_table()?;
        targets.iter().find_map(|(selector, value)| {
            let table = value.as_table()?;
            if !table.contains_key("runner") {
                return None;
            }
            let applies = if let Some(expr) = selector
                .strip_prefix("cfg(")
                .and_then(|s| s.strip_suffix(')'))
            {
                // Unknown -> true: replacing a runner that might apply is the
                // destructive direction.
                eval_cfg_on(expr, platform) != Some(false)
            } else {
                platform.triple() == Some(selector.as_str())
            };
            applies.then(|| Source {
                origin: SourceOrigin::Config(path.clone()),
                key: format!("target.{selector}.runner"),
            })
        })
    })
}

/// Merge cargo's merge rules for one config node: tables merge key by key,
/// arrays append the higher layer after the lower, scalars replace, and a
/// table or array meeting another kind is an error, as cargo's merge refuses
/// it. These are the rules brokkr's `[env]` projection needs; cargo's own
/// refusal of TOML types it does not model (floats, datetimes) is not
/// reproduced, here or at the document reader: brokkr reads no such value,
/// and which files Cargo converts (its include support) and how strictly
/// (array elements) differ across supported Cargo versions, so the check
/// would refuse configs some of them accept.
fn merge_config_value(
    lower: &mut toml::Value,
    higher: toml::Value,
    key: &str,
    path: &Path,
) -> Result<(), crate::error::DevError> {
    match (lower, higher) {
        (toml::Value::Table(lower), toml::Value::Table(higher)) => {
            for (k, v) in higher {
                let child = format!("{key}.{k}");
                match lower.get_mut(&k) {
                    Some(existing) => merge_config_value(existing, v, &child, path)?,
                    None => {
                        lower.insert(k, v);
                    }
                }
            }
        }
        (toml::Value::Array(lower), toml::Value::Array(higher)) => lower.extend(higher),
        (lower @ (toml::Value::Table(_) | toml::Value::Array(_)), higher)
        | (lower, higher @ (toml::Value::Table(_) | toml::Value::Array(_))) => {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} sets `{key}` as a {}, which a lower config sets as a {}; cargo refuses to merge them",
                crate::output::path(path),
                higher.type_str(),
                lower.type_str()
            )));
        }
        (lower, higher) => *lower = higher,
    }
    Ok(())
}

/// The `[env]` table cargo applies: every document's `[env]` merged lowest
/// precedence first by cargo's merge rules, so a higher table that only sets
/// `force` keeps a lower `value`, then decoded. A `relative` value anchors at
/// the document that supplied `value` (cargo 1.98 and later; 1.97 anchored at
/// the entry's table).
pub(crate) fn merged_config_env(
    files: &[(PathBuf, toml::Table)],
) -> Result<Vec<ConfigEnvEntry>, crate::error::DevError> {
    let mut merged = toml::Table::new();
    let mut origin: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
    for (path, doc) in files.iter().rev() {
        let Some(value) = doc.get("env") else {
            continue;
        };
        let entries = value.as_table().ok_or_else(|| {
            crate::error::DevError::Config(format!(
                "Cargo config {} has a non-table `env`; brokkr cannot reconstruct its launch environment",
                crate::output::path(path)
            ))
        })?;
        for (key, value) in entries {
            let supplies_value = match value {
                toml::Value::Table(table) => table.contains_key("value"),
                _ => true,
            };
            match merged.get_mut(key) {
                Some(existing) => {
                    merge_config_value(existing, value.clone(), &format!("env.{key}"), path)?;
                }
                None => {
                    merged.insert(key.clone(), value.clone());
                }
            }
            if supplies_value {
                origin.insert(key.clone(), path.clone());
            }
        }
    }
    let mut out = Vec::new();
    for (key, value) in &merged {
        let Some(path) = origin.get(key) else {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config sets `[env]` `{key}` without a `value` anywhere in the chain"
            )));
        };
        out.push(config_env_entry(path, key, value)?);
    }
    Ok(out)
}

/// One merged `[env]` entry, its `value` supplied by `path`.
fn config_env_entry(
    path: &Path,
    key: &str,
    value: &toml::Value,
) -> Result<ConfigEnvEntry, crate::error::DevError> {
    // <dir>/.cargo/config.toml -> <dir>.
    let anchor = path.parent().and_then(Path::parent);
    {
        let (value, force, relative) = match value {
            toml::Value::String(value) => (value.clone(), false, false),
            toml::Value::Table(table) => {
                let value = table
                    .get("value")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| {
                        crate::error::DevError::Config(format!(
                            "Cargo config {} has an `[env]` table for `{key}` without a string `value`",
                            crate::output::path(path)
                        ))
                    })?;
                let force = match table.get("force") {
                    None => false,
                    Some(toml::Value::Boolean(value)) => *value,
                    Some(_) => {
                        return Err(crate::error::DevError::Config(format!(
                            "Cargo config {} has a non-boolean `[env]` force value for `{key}`",
                            crate::output::path(path)
                        )));
                    }
                };
                let relative = match table.get("relative") {
                    None => false,
                    Some(toml::Value::Boolean(value)) => *value,
                    Some(_) => {
                        return Err(crate::error::DevError::Config(format!(
                            "Cargo config {} has a non-boolean `[env]` relative value for `{key}`",
                            crate::output::path(path)
                        )));
                    }
                };
                (value.to_owned(), force, relative)
            }
            _ => {
                return Err(crate::error::DevError::Config(format!(
                    "Cargo config {} has an unsupported `[env]` value for `{key}`",
                    crate::output::path(path)
                )));
            }
        };
        let value = match (relative, anchor) {
            (true, Some(dir)) => dir.join(value).into_os_string(),
            _ => value.into(),
        };
        Ok(ConfigEnvEntry {
            key: key.to_owned(),
            value,
            force,
        })
    }
}
