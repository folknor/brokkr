//! What `brokkr run` and `brokkr install` launch and publish: `[bin]`,
//! `[program.NAME]` and `[[install]]`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use super::check::Cadence;
use super::keys::is_host_key;
use crate::error::DevError;
use crate::output::ConsoleSession;

/// `[bin]` section: shared defaults for `brokkr run` and `brokkr install`.
///
/// Both commands discover the workspace's runnables (bin targets, and for
/// `run` also examples) from cargo metadata; this section exists to curate
/// what discovery leaves ambiguous, not to enable the commands.
///
/// - `default` - the target name bare `brokkr run` launches. Without it, a
///   sole runnable runs and several runnables list.
/// - `install` - package names `brokkr install` installs (`cargo install
///   --path <pkg dir>` each). Without it and `install_paths`, the
///   workspace's sole bin-carrying package installs; several is an error
///   naming this key.
/// - `install_paths` - globs over workspace members' package directories
///   (`crate::member_paths`); every bin-carrying member they select installs
///   after the `install` names, once each, ordered by directory.
/// - `install_except` - package names removed from that selection.
/// - `debug` - default to the dev profile for `run` and `--debug` for
///   `install`. Unset means release for both (matching `brokkr test`);
///   `--debug`/`--release`/`--profile` on the CLI override either way.
/// - `profile` - the cargo profile both commands default to, by name:
///   `dev`, `release` or a custom `[profile.<name>]`. Wins over `debug`
///   when both are set.
/// - `install_profile` - the profile `install` alone defaults to, so a
///   project can run dev and install release with no flag to remember.
/// - `install_enabled` - `false` refuses `brokkr install` outright.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BinConfig {
    /// Target name bare `brokkr run` launches.
    pub default: Option<String>,
    /// Package names `brokkr install` installs.
    pub install: Vec<String>,
    /// Package-directory globs whose bin-carrying members `brokkr install`
    /// installs, after `install`.
    pub install_paths: Vec<String>,
    /// Package names removed from the `install` and `install_paths`
    /// selection.
    pub install_except: Vec<String>,
    /// Default both commands to the dev profile. An `Option` so a `profile`
    /// beside it can tell a set `debug` from an absent one.
    pub debug: Option<bool>,
    /// Default both commands to this cargo profile.
    pub profile: Option<crate::build::RustProfile>,
    /// The cargo profile `install` alone defaults to, by name. Wins over
    /// `profile` and `debug` for `install`; `run`, `serve` and `build`
    /// never read it.
    pub install_profile: Option<crate::build::RustProfile>,
    /// When `brokkr check` compiles the `install` packages' bins under
    /// package-mode feature unification, the way `cargo install` resolves
    /// them. Unset means `gate`. Requires `install` or `install_paths`
    /// and conflicts with `[member_check]`, which supersedes it.
    pub install_feature_check: Option<Cadence>,
    /// `false` turns `brokkr install` off for the project: it refuses before
    /// building or running any step, and `--names` lists nothing. Unset
    /// means enabled. The selection keys stay valid beside it, so `check`'s
    /// install feature gate is unaffected.
    pub install_enabled: Option<bool>,
    /// Install the cargo front end from its own workspace before building brokkr.
    pub bootstrap_cargo_front: bool,
}

impl BinConfig {
    /// Whether `install_enabled = false` turns `brokkr install` off.
    pub fn install_disabled(&self) -> bool {
        self.install_enabled == Some(false)
    }

    /// Whether `install` or `install_paths` names packages, so the sole-bin
    /// fallback does not apply.
    pub fn selects_install(&self) -> bool {
        !self.install.is_empty() || !self.install_paths.is_empty()
    }

    /// Whether the install selection needs metadata to resolve: a path glob
    /// or an exclusion. Without either, `install` is the name list it always
    /// was, repeats included.
    pub fn install_needs_resolution(&self) -> bool {
        !self.install_paths.is_empty() || !self.install_except.is_empty()
    }

    /// The profile `run` and `install` default to: `profile`, else `debug`.
    pub fn configured_profile(
        &self,
        console: &ConsoleSession,
    ) -> Option<crate::build::RustProfile> {
        crate::build::configured_profile(console, "[bin]", self.profile.as_ref(), self.debug)
    }

    /// [`configured_profile`](Self::configured_profile) without its conflict
    /// warning, for a resolution that has no console to warn on.
    pub fn profile_choice(&self) -> Option<crate::build::RustProfile> {
        crate::build::profile_choice(self.profile.as_ref(), self.debug)
    }

    /// The profile `install` defaults to: `install_profile`, else the shared
    /// default. The shared keys are still read so their conflict is reported.
    pub fn configured_install_profile(
        &self,
        console: &ConsoleSession,
    ) -> Option<crate::build::RustProfile> {
        let shared = self.configured_profile(console);
        self.install_profile.clone().or(shared)
    }
}

/// A named run with fixed leading arguments.
#[derive(Debug, Clone)]
pub struct Program {
    pub args: Vec<String>,
    pub kind: ProgramKind,
}

impl Program {
    /// Select what an invocation with `extra` arguments runs: the fixed
    /// `args` then `extra`, and for a Cargo program the `command.SUB` table
    /// the first of those names, if any. Each of its fields overrides the
    /// program's own independently. The selection is made once on the
    /// arguments as written; `run`, `serve` and a stack plan all select here.
    pub fn select<'a>(&'a self, extra: &[String]) -> Selection<'a> {
        let args: Vec<String> = self.args.iter().chain(extra).cloned().collect();
        match &self.kind {
            ProgramKind::Command(argv) => Selection {
                args,
                kind: SelectedKind::Command { argv },
            },
            ProgramKind::Cargo {
                bin,
                build,
                commands,
            } => {
                let settings = args.first().and_then(|arg| commands.get(arg));
                let profile = settings
                    .and_then(|settings| settings.profile.as_ref())
                    .or(build.profile.as_ref());
                let peers = settings
                    .and_then(|settings| settings.with.as_deref())
                    .or(build.with.as_deref());
                Selection {
                    args,
                    kind: SelectedKind::Cargo {
                        bin,
                        profile,
                        peers,
                        features: settings
                            .and_then(|s| s.features.as_deref())
                            .or(build.features.as_deref())
                            .unwrap_or_default(),
                        rustflags: settings
                            .and_then(|s| s.rustflags.as_deref())
                            .or(build.rustflags.as_deref())
                            .unwrap_or_default(),
                    },
                }
            }
        }
    }
}

/// What [`Program::select`] chose.
#[derive(Debug)]
pub struct Selection<'a> {
    /// The fixed arguments followed by the invocation's.
    pub args: Vec<String>,
    pub kind: SelectedKind<'a>,
}

#[derive(Debug)]
pub enum SelectedKind<'a> {
    Cargo {
        /// A named runnable: a bin or an example of this name.
        bin: &'a str,
        /// The declared profile, before the `[bin]` default applies.
        profile: Option<&'a crate::build::RustProfile>,
        /// The declared `with` peers. `None` when nothing declares any,
        /// which leaves `run --with` free; `Some(&[])` when a `command.SUB`
        /// table clears the program's.
        peers: Option<&'a [String]>,
        features: &'a [String],
        rustflags: &'a [String],
    },
    Command {
        argv: &'a [String],
    },
}

#[derive(Debug, Clone)]
pub enum ProgramKind {
    Cargo {
        bin: String,
        build: ProgramBuild,
        commands: BTreeMap<String, ProgramBuild>,
    },
    Command(Vec<String>),
}

/// Build settings supplied by a program or one of its argument keys.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramBuild {
    pub profile: Option<crate::build::RustProfile>,
    pub with: Option<Vec<String>>,
    pub features: Option<Vec<String>>,
    pub rustflags: Option<Vec<String>>,
}

/// One `[[install]]` entry: a named post-install step. Exactly one action key
/// per entry, each holding its own payload table, so a later kind adds a key
/// without sharing field names with the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallStep {
    /// Unique among the composed entries; names the step in announcements
    /// and failures, and is the shadowing key across config layers.
    pub name: String,
    pub action: InstallAction,
}

/// What an [`InstallStep`] does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAction {
    /// `copy = { from, to }`: publish the file or directory `from` (relative
    /// to the project root) at `to` (absolute, or `~/`-relative), as an
    /// artifact brokkr owns exclusively.
    Copy { from: String, to: String },
    /// `run = { command }`: `sh -c command` from the build root.
    Run { command: String },
}

/// Parse the optional `[bin]` section. Absent -> `None`.
pub(super) fn parse_bin(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<BinConfig>, DevError> {
    let Some(value) = table.get("bin") else {
        return Ok(None);
    };
    let cfg: BinConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[bin]: {e}")))?;
    if cfg.default.as_deref().is_some_and(|d| d.trim().is_empty()) {
        return Err(DevError::Config(
            "[bin] default is blank - name a bin or example target.".into(),
        ));
    }
    for (key, names) in [
        ("install", &cfg.install),
        ("install_except", &cfg.install_except),
    ] {
        if names.iter().any(|pkg| pkg.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[bin] {key} has a blank entry - list package names."
            )));
        }
    }
    crate::member_paths::validate(&cfg.install_paths, "[bin] install_paths")?;
    // An exclusion only narrows an explicit selection; the sole-bin fallback
    // is not one.
    if !cfg.install_except.is_empty() && !cfg.selects_install() {
        return Err(DevError::Config(
            "[bin] install_except without [bin] install or install_paths - \
             there is no selection to remove packages from."
                .into(),
        ));
    }
    // The gate checks the install set, so a knob with no set is a config
    // that looks armed and can never fire - refused rather than ignored.
    if cfg.install_feature_check.is_some() && !cfg.selects_install() {
        return Err(DevError::Config(
            "[bin] install_feature_check without [bin] install or install_paths - \
             select packages by name or path glob."
                .into(),
        ));
    }
    Ok(Some(cfg))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProgramRaw {
    bin: Option<String>,
    profile: Option<crate::build::RustProfile>,
    with: Option<Vec<String>>,
    features: Option<Vec<String>>,
    rustflags: Option<Vec<String>>,
    command: Option<ProgramCommandRaw>,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProgramCommandRaw {
    Argv(Vec<String>),
    Subcommands(BTreeMap<String, ProgramBuild>),
}

pub(super) fn parse_programs(table: &toml::Table) -> Result<BTreeMap<String, Program>, DevError> {
    let Some(value) = table
        .get("program")
        .filter(|value| !is_host_key("program", value))
    else {
        return Ok(BTreeMap::new());
    };
    let entries = value.as_table().ok_or_else(|| {
        DevError::Config("[program] must be a table keyed by program name".into())
    })?;
    entries
        .iter()
        .map(|(name, entry)| {
            let at = format!("[program.{name}]");
            if !program_word(name) || name.starts_with('-') {
                return Err(DevError::Config(format!(
                    "[program] name {name:?} must be a nonempty word without a leading hyphen"
                )));
            }
            let raw: ProgramRaw = entry
                .clone()
                .try_into()
                .map_err(|e: toml::de::Error| DevError::Config(format!("{at}: {e}")))?;
            if raw.args.iter().any(|arg| arg.contains('\0')) {
                return Err(DevError::Config(format!(
                    "{at} args cannot contain NUL bytes"
                )));
            }
            let kind = parse_program_kind(
                &at,
                raw.bin,
                raw.command,
                ProgramBuild {
                    profile: raw.profile,
                    with: raw.with,
                    features: raw.features,
                    rustflags: raw.rustflags,
                },
            )?;
            Ok((
                name.clone(),
                Program {
                    args: raw.args,
                    kind,
                },
            ))
        })
        .collect()
}

fn parse_program_kind(
    at: &str,
    bin: Option<String>,
    command: Option<ProgramCommandRaw>,
    build: ProgramBuild,
) -> Result<ProgramKind, DevError> {
    match (bin, command) {
        (None, Some(ProgramCommandRaw::Argv(argv))) => {
            if build.profile.is_some()
                || build.with.is_some()
                || build.features.is_some()
                || build.rustflags.is_some()
            {
                return Err(DevError::Config(format!(
                    "{at} profile, with, features and rustflags require a bin"
                )));
            }
            if argv.first().is_none_or(|exe| exe.trim().is_empty())
                || argv.iter().any(|arg| arg.contains('\0'))
            {
                return Err(DevError::Config(format!(
                    "{at} command must be an argv list with a nonblank executable and no NUL bytes"
                )));
            }
            Ok(ProgramKind::Command(argv))
        }
        (Some(bin), command) => {
            let commands = match command {
                None => BTreeMap::new(),
                Some(ProgramCommandRaw::Subcommands(commands)) => commands,
                Some(ProgramCommandRaw::Argv(_)) => {
                    return Err(DevError::Config(format!(
                        "{at} set either bin or a command argv list"
                    )));
                }
            };
            if !program_word(&bin) || bin.starts_with('-') {
                return Err(DevError::Config(format!("{at} invalid bin name {bin:?}")));
            }
            validate_program_build(at, &build)?;
            for (sub, settings) in &commands {
                let at = format!("{at}.command.{sub}");
                if sub.is_empty() || sub.contains('\0') {
                    return Err(DevError::Config(format!(
                        "{at} invalid command name {sub:?}"
                    )));
                }
                validate_program_build(&at, settings)?;
            }
            Ok(ProgramKind::Cargo {
                bin,
                build,
                commands,
            })
        }
        (None, _) => Err(DevError::Config(format!(
            "{at} set bin or a command argv list"
        ))),
    }
}

fn program_word(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn validate_program_build(at: &str, build: &ProgramBuild) -> Result<(), DevError> {
    for (key, values) in [
        ("features", &build.features),
        ("rustflags", &build.rustflags),
    ] {
        if values
            .iter()
            .flatten()
            .any(|value| value.trim().is_empty() || value.contains(['\0', '\u{1f}']))
        {
            return Err(DevError::Config(format!(
                "{at} {key} entries cannot be blank or contain NUL or the unit separator"
            )));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for peer in build.with.iter().flatten() {
        if !program_word(peer) || peer.starts_with('-') || !seen.insert(peer) {
            return Err(DevError::Config(format!(
                "{at} invalid or repeated with target {peer:?}"
            )));
        }
    }
    Ok(())
}

/// The raw shape of one `[[install]]` entry, before the one-action rule.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInstallStep {
    name: String,
    copy: Option<RawInstallCopy>,
    run: Option<RawInstallRun>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInstallCopy {
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInstallRun {
    command: String,
}

/// Parse the optional `[[install]]` array. Absent -> empty, and so is an
/// `[install]` table: like `lint_sweep`, the key is claimed only when its value
/// is not a table ([`VALUE_KEYS`](super::keys::VALUE_KEYS)), so a hostname section of that name loads
/// as it always did.
///
/// Refused: a blank or repeated name; an entry with no action key or more
/// than one; a blank `command`; a `from` that is not a plain relative path
/// inside the project root; and a `to` that is not absolute or `~/`-relative.
/// Neither path may hold an empty, `.` or `..` component (a trailing slash
/// included): the destination is a path brokkr may replace wholesale and
/// must mean exactly one place, and the source must stay in the project.
pub(super) fn parse_install_steps(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<InstallStep>, DevError> {
    let Some(value) = table.get("install").filter(|value| !value.is_table()) else {
        return Ok(Vec::new());
    };
    let raw: Vec<RawInstallStep> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[install]]: {e}")))?;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut steps = Vec::with_capacity(raw.len());
    for entry in raw {
        let name = entry.name;
        if !crate::install_step::valid_step_name(&name) {
            return Err(DevError::Config("[[install]] has a blank name.".into()));
        }
        if !seen.insert(name.clone()) {
            return Err(DevError::Config(format!(
                "[[install]] has duplicate name '{name}' - each step must have a unique name."
            )));
        }
        let action = match (entry.copy, entry.run) {
            (Some(copy), None) => {
                let plain = |path: &str| {
                    path.split('/')
                        .all(|c| !c.is_empty() && c != "." && c != "..")
                };
                if copy.from.trim().is_empty() || !plain(&copy.from) {
                    return Err(DevError::Config(format!(
                        "[[install]] '{name}': copy.from {:?} must name a file or directory inside \
                         the project root, as a relative path with no empty, . or .. component.",
                        copy.from
                    )));
                }
                validate_install_destination(&name, &copy.to)?;
                InstallAction::Copy {
                    from: copy.from,
                    to: copy.to,
                }
            }
            (None, Some(run)) => {
                if run.command.trim().is_empty() {
                    return Err(DevError::Config(format!(
                        "[[install]] '{name}': run.command is blank."
                    )));
                }
                InstallAction::Run {
                    command: run.command,
                }
            }
            (None, None) => {
                return Err(DevError::Config(format!(
                    "[[install]] '{name}' has no action - give it copy = {{ from, to }} or \
                     run = {{ command }}."
                )));
            }
            (Some(_), Some(_)) => {
                return Err(DevError::Config(format!(
                    "[[install]] '{name}' has both copy and run - one action per step; \
                     split it into two steps."
                )));
            }
        };
        steps.push(InstallStep { name, action });
    }
    Ok(steps)
}

/// The lexical rules for an `[[install]]` `copy.to`. Resolution against the
/// filesystem happens at install time ([`crate::install_step`]).
fn validate_install_destination(name: &str, to: &str) -> Result<(), DevError> {
    let rest = if let Some(rest) = to.strip_prefix("~/") {
        rest
    } else if let Some(rest) = to.strip_prefix('/') {
        rest
    } else {
        return Err(DevError::Config(format!(
            "[[install]] '{name}': copy.to {to:?} must be an absolute path or start with ~/."
        )));
    };
    if rest
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(DevError::Config(format!(
            "[[install]] '{name}': copy.to {to:?} has an empty, . or .. component - spell \
             the destination as one plain path, with no trailing slash."
        )));
    }
    Ok(())
}
