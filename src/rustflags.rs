//! Where a project's extra rustc flags actually come from, and how to add to
//! them without discarding them.
//!
//! Cargo does not merge rustflags across kinds of source. It picks exactly one,
//! first match wins:
//!
//! 1. `CARGO_ENCODED_RUSTFLAGS`
//! 2. `RUSTFLAGS`
//! 3. every *matching* `target.<triple>.rustflags` / `target.<cfg>.rustflags`,
//!    joined together
//! 4. `build.rustflags`
//!
//! That rule is why exporting `RUSTFLAGS` to add one `-A` is destructive: it
//! promotes brokkr's flags to source 2 and the project's `-Dwarnings`, its
//! `-fuse-ld=lld`, its `relocation-model=pic` all vanish at once. Within a
//! single source cargo *does* merge across config files, joining arrays with
//! higher-precedence entries placed later - and `--config` on the command line
//! is the highest-precedence config source there is. Its flags come last
//! within the selected key. Cargo still joins matching cfg keys in key order,
//! which matters for lint levels because rustc resolves conflicts last-wins.
//!
//! The catch, and the reason this module exists rather than a one-line
//! `--config` in the caller: injecting at the *wrong* layer is silently
//! destructive in one direction. Adding `target."cfg(all())".rustflags` to a
//! project whose flags live in `build.rustflags` creates a source-3 match,
//! which *demotes* source 4 and drops the project's flags entirely - the same
//! failure as the `RUSTFLAGS` export, just better hidden. Adding
//! `build.rustflags` when a target table matches is merely inert. So the sink
//! is chosen by inspecting the config chain, and an unrecognised `cfg(...)`
//! resolves to the inert direction, never the destructive one.
//!
//! The chain is the whole chain: every `.cargo/config{.toml}` from the build
//! root upwards, plus the cargo home's, with their includes
//! ([`read_config_files_under`] has the walk). A user-level
//! `[target.<host-triple>] rustflags` is common (linker choice, `target-cpu`),
//! and it decides the winning layer for every project on that machine.
//!
//! Rustdoc's flags follow the identical rule with the key spelled
//! `rustdocflags` (`CARGO_ENCODED_RUSTDOCFLAGS`, `RUSTDOCFLAGS`, the target
//! tables, `build.rustdocflags`) on Cargo 1.96 and later. Cargo 1.95 and
//! earlier skip cfg-table `rustdocflags`; see [`PlacementPlan`] for the
//! placement policy. Every decision here takes a [`FlagKind`].
//! Brokkr adds to rustdocflags twice: the rustdoc phase's lint-only `--check`
//! (`rustdoc_check.rs`), and the `--cfg` / `--check-cfg` entries of a sweep's
//! `rustflags` ([`cfg_args`]), which cargo never hands to rustdoc on its own.
//!
//! The target layer is chosen only when it is live for every configured
//! triple; an ambient cross triple decides only platform-free selectors.
//! Each directory's file is the one cargo's own probe picks
//! ([`selected_config_file`], shared with every other reader of the chain),
//! and the two file names come from `cargo_config_strip::transaction`.
//! Discovery mirrors Cargo's own leniency: an unstatable modern file or
//! optional include reads as absent, and no size, count or depth bound
//! applies, because Cargo's loader does the same and any stricter rule would
//! refuse a config Cargo loads. The module also owns the launch-side reads of
//! the same chain: [`ConfigChain`] (one read shared by a lane's decisions),
//! [`EffectiveEnv`] (a launch's env over brokkr's own),
//! [`CargoLaunchConfig`] (one parse for runners, `build.target`, rustdoc,
//! `build-dir` and `[env]`) and [`effective_host_rustflags`] (the flags a
//! host build gets and the source that won, for launch preflight).

use crate::output::ConsoleSession;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use brokkr_child_env::{RUNNER_ENV_PREFIX, RUNNER_ENV_SUFFIX, RUSTDOC_ENV};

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

/// Which of cargo's two extra-flag families a decision is about. Cargo reads
/// both by the same four-source rule; only the names differ.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum FlagKind {
    /// `rustflags`, handed to rustc.
    #[default]
    Rustc,
    /// `rustdocflags`, handed to rustdoc: `cargo doc` and the doctests of
    /// `cargo test`.
    Rustdoc,
}

impl FlagKind {
    /// The config key, in `build.<key>` and `target.<selector>.<key>`.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Rustc => "rustflags",
            Self::Rustdoc => "rustdocflags",
        }
    }

    fn plain_env(self) -> &'static str {
        match self {
            Self::Rustc => cargo_flags::RUSTFLAGS,
            Self::Rustdoc => "RUSTDOCFLAGS",
        }
    }

    fn encoded_env(self) -> &'static str {
        match self {
            Self::Rustc => cargo_flags::ENCODED_RUSTFLAGS,
            Self::Rustdoc => "CARGO_ENCODED_RUSTDOCFLAGS",
        }
    }

    /// `CARGO_TARGET_<TRIPLE>_<KIND>`, the environment spelling of
    /// `target.<triple>.<key>`.
    fn target_env_var(self, triple: &str) -> String {
        format!(
            "CARGO_TARGET_{}_{}",
            triple.to_uppercase().replace('-', "_"),
            self.plain_env()
        )
    }
}

/// Cargo's two environment sources of one flag kind and their precedence.
/// Keep the raw values so presence, including a set-but-empty or non-Unicode
/// value, cannot be confused with absence by a caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RustflagsEnv {
    kind: FlagKind,
    encoded: Option<std::ffi::OsString>,
    plain: Option<std::ffi::OsString>,
}

impl RustflagsEnv {
    /// Resolve the rustflags values one cargo process will inherit. Explicit
    /// overrides take precedence over brokkr's environment, just as they do
    /// for the other cargo launch settings.
    pub(crate) fn from(env: EffectiveEnv<'_>) -> Self {
        Self::for_kind(FlagKind::Rustc, env)
    }

    /// [`Self::from`] for either flag kind.
    pub(crate) fn for_kind(kind: FlagKind, env: EffectiveEnv<'_>) -> Self {
        Self {
            kind,
            encoded: env.get_os(kind.encoded_env()),
            plain: env.get_os(kind.plain_env()),
        }
    }

    pub(crate) fn process() -> Self {
        Self::from(EffectiveEnv::new(&[]))
    }

    /// The source Cargo reads, applying its documented encoded-env priority.
    fn active(&self) -> Option<(&'static str, &std::ffi::OsString)> {
        self.encoded
            .as_ref()
            .map(|value| (self.kind.encoded_env(), value))
            .or_else(|| {
                self.plain
                    .as_ref()
                    .map(|value| (self.kind.plain_env(), value))
            })
    }

    /// The active source's flags as Cargo decodes them: what [`Self::compose`]
    /// puts ahead of its additions. Empty when no source is set; `None` for a
    /// non-UTF-8 value, which compose refuses.
    pub(crate) fn inherited_flags(&self) -> Option<Vec<String>> {
        let Some((key, value)) = self.active() else {
            return Some(Vec::new());
        };
        let value = value.to_str()?;
        Some(if key == self.kind.encoded_env() {
            decode_encoded_flags(value)
        } else {
            decode_plain_flags(value)
        })
    }

    /// Append UTF-8 brokkr flags to the one source cargo reads. A non-Unicode
    /// inherited value cannot be safely copied through the string-based env
    /// interface used by cargo launchers, so refuse instead of falling back
    /// to the lower-priority source or silently replacing project flags.
    ///
    /// The plain form is split on spaces by cargo, so an addition that would
    /// not survive that split - one holding a space, an empty one, one with
    /// surrounding whitespace (`--check-cfg=cfg(mode, values("a"))`) - moves
    /// the value to the encoded form instead: the plain value decoded as cargo
    /// decodes it, then the additions, each argument kept whole. The plain
    /// variable is left set; cargo ignores it once the encoded one is.
    pub(crate) fn compose(
        &self,
        additions: &[String],
    ) -> Result<Option<(String, String)>, crate::error::DevError> {
        if additions.is_empty() {
            return Ok(None);
        }
        let empty = std::ffi::OsString::new();
        let (key, existing) = self.active().unwrap_or((self.kind.plain_env(), &empty));
        let existing = existing.to_str().ok_or_else(|| {
            crate::error::DevError::Config(format!(
                "{key} is set to a non-UTF-8 value; brokkr cannot append {} without changing it",
                self.kind.key()
            ))
        })?;
        let encoded = self.kind.encoded_env();
        if key == encoded {
            let mut parts = decode_encoded_flags(existing);
            parts.extend(additions.iter().cloned());
            return Ok(Some((key.to_owned(), cargo_flags::encode_flags(&parts))));
        }
        if !additions.iter().all(|a| survives_plain_split(a)) {
            let mut parts = decode_plain_flags(existing);
            parts.extend(additions.iter().cloned());
            return Ok(Some((
                encoded.to_owned(),
                cargo_flags::encode_flags(&parts),
            )));
        }
        let mut value = existing.to_owned();
        for flag in additions {
            if !value.trim().is_empty() {
                value.push(' ');
            }
            value.push_str(flag);
        }
        Ok(Some((key.to_owned(), value)))
    }

    /// Describe the precedence decision used by `cargo`, including a lower
    /// priority `RUSTFLAGS` value that is present but shadowed.
    pub(crate) fn invocation_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if let Some((key, value)) = self.active() {
            let description = match value.to_str() {
                Some(v) if v.trim().is_empty() => "set but empty in the environment",
                Some(_) => "inherited from the environment",
                None => "inherited as a non-UTF-8 value",
            };
            notes.push(format!("{key} {description}"));
        }
        if self.encoded.is_some() && self.plain.is_some() {
            notes.push("RUSTFLAGS is shadowed by CARGO_ENCODED_RUSTFLAGS".into());
        }
        notes
    }

    /// Include Cargo's config-shaped rustflags environment sources in the
    /// invocation notice, identifying target variables through the same
    /// target/config view as [`decide`].
    ///
    /// Its own read of the chain, under the process env, on purpose: the
    /// note describes the process environment the whole `check` run starts
    /// from, while each lane reads its chain under its own sweep env when its
    /// plan is decided. There is no one planned invocation for the two to
    /// share, and a failed inspection is a note here, not a refusal.
    pub(crate) fn invocation_notes_for(
        &self,
        console: &ConsoleSession,
        build_root: &Path,
    ) -> Vec<String> {
        let mut notes = self.invocation_notes();
        let env = EffectiveEnv::new(&[]);
        match read_config_files_under(build_root, env) {
            Ok(files) => {
                let cargo_host =
                    || crate::target_platform::cargo_host(console, build_root, env).ok();
                match target_triples_for_sink(&cargo_host, &files, env) {
                    Some(mut triples) => {
                        if triples.is_empty() {
                            triples.extend(crate::target_platform::CompilerHost::observe_triple(
                                console, build_root, env, &files,
                            ));
                        }
                        for triple in triples {
                            let key = target_rustflags_env_var(&triple);
                            if crate::startup::var_os(&key).is_some() {
                                notes.push(format!("{key} is set for target {triple}"));
                            }
                        }
                    }
                    None => notes.push(
                        "Cargo config's build.target could not be modelled for rustflags sources"
                            .into(),
                    ),
                }
            }
            Err(_) => {
                notes
                    .push("Cargo config could not be fully inspected for rustflags sources".into());
            }
        }
        if crate::startup::var_os("CARGO_BUILD_RUSTFLAGS").is_some() {
            notes.push("CARGO_BUILD_RUSTFLAGS is set for build.rustflags".into());
        }
        notes
    }
}

use brokkr_cargo_flags::{self as cargo_flags, decode_encoded_flags, decode_plain_flags};

/// Whether one argument comes back unchanged from cargo's decoding of a plain
/// `RUSTFLAGS` / `RUSTDOCFLAGS` value: split on spaces, each piece trimmed,
/// empty pieces dropped.
fn survives_plain_split(arg: &str) -> bool {
    !arg.is_empty() && !arg.contains(' ') && arg.trim() == arg
}

/// The cfg arguments brokkr selects to forward from a sweep's rustflags
/// ([`cfg_args`]), and whether that selection is the one rustc reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CfgArgs {
    pub(crate) args: Vec<String>,
    /// False when rustc can read the list differently from the walk: an
    /// element opening with `@` (rustc expands every one, in any position,
    /// before it parses options), a sweep element holding the 0x1f separator
    /// (the encoded form Cargo decodes would split it), or a `--cfg` or
    /// `--check-cfg` with no operand in the list (whatever Cargo or brokkr
    /// appends after it, the lint allows first, becomes its operand). The
    /// selection is then still forwarded, and the caller warns.
    pub(crate) exact: bool,
}

/// The `--cfg` and `--check-cfg` arguments of a sweep's rustflags, in order and
/// verbatim, both spellings (`--cfg x`, `--cfg=x`). These are what rustdoc must
/// see to resolve `cfg` as the sweep's rustc build does; every other rustc flag
/// stays rustc's. The list is walked by rustc's own option grammar
/// ([`brokkr_rustc_args::items`]), so the operand of another option (`-C x`,
/// `-gL x`, `-L --`) is never read as an option of its own, and nothing after
/// a `--` rustc reads as the end of options is a cfg.
///
/// `inherited` is the decoded environment source the sweep's flags are
/// appended to ([`RustflagsEnv::inherited_flags`]), walked ahead of them as
/// rustc reads the joined value: an inherited value option ending it takes
/// the sweep's first token, and an item is selected only when it lies wholly
/// in the sweep's part, so an inherited `--cfg` whose operand the sweep
/// supplies is not forwarded. A trailing `--cfg` with no operand is carried as
/// it is, never quietly repaired, and makes the reading inexact.
///
/// An `@file` is not expanded: a relative one names a different file in each
/// rustc unit's working directory, which Cargo varies, so no single expansion
/// is the one rustc reads. Refusing the token instead would turn a sweep that
/// runs today into an error, so the reading is marked inexact and the caller
/// warns. Exact or not, this is only a selection of arguments: where Cargo
/// joins them into rustdoc's argv decides whether rustdoc reads them as
/// options.
pub(crate) fn cfg_args(inherited: &[String], rustflags: &[String]) -> CfgArgs {
    let joined: Vec<&str> = inherited
        .iter()
        .chain(rustflags)
        .map(String::as_str)
        .collect();
    let offset = inherited.len();
    let mut exact = !joined.iter().any(|arg| arg.starts_with('@'))
        && !rustflags.iter().any(|arg| arg.contains('\u{1f}'));
    let mut args = Vec::new();
    for item in brokkr_rustc_args::items(&joined) {
        if !matches!(item.long, Some("cfg" | "check-cfg")) {
            continue;
        }
        if item.end - item.start == 1 && !joined[item.start].contains('=') {
            exact = false;
        }
        if item.start >= offset {
            args.extend(joined[item.start..item.end].iter().map(|s| (*s).to_owned()));
        }
    }
    CfgArgs { args, exact }
}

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

/// Read the exact config documents used for launch reconstruction. Config
/// locations that are absent are ordinary; once Cargo would select a file, a
/// read or TOML error means this snapshot cannot safely omit any settings.
///
/// The walk mirrors cargo's merged loader (1.97 and later), so the snapshot
/// holds what cargo merges, repeats included:
///
/// - the walk starts at the physical path of `build_root` ([`physical_cwd`]),
///   the directory cargo's `current_dir()` reports, which also anchors a
///   relative cargo home;
/// - every ancestor `.cargo` contributes its selected file; the cargo home is
///   skipped only when its directory, canonical or as spelled, is one of the
///   ancestor `.cargo` directories (cargo compares directories, not files);
/// - each root file has its own include set, so a file reached from two roots
///   is read twice, as cargo reads it twice and appends its arrays twice;
/// - an include is the lexically normalized join of the reached path's parent
///   and the include string, never a canonical path: two symlinked spellings of
///   one file are two documents whose relative includes resolve against
///   different directories, exactly as cargo resolves them;
/// - within one root a path reached a second time refuses, cycle or diamond,
///   because cargo's include set is never cleared and cargo fails it too.
///
/// Cargo 1.94 to 1.96 opened the joined include path without normalizing it,
/// so `link/../child.toml` through a symlinked `link` names a different file
/// on those versions; brokkr follows the current loader. The tests pin this
/// loader's behaviour, not a matrix of Cargo versions: the gate runs the one
/// installed Cargo, so older behaviour is stated here rather than tested.
pub(crate) fn read_config_files_under(
    build_root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
    let cwd = physical_cwd(build_root)?;
    let home = cargo_home(&cwd, env)?;
    read_config_files_from(&cwd, &home)
}

/// One read of a Cargo invocation's config chain, for a caller that builds
/// several decisions about one planned invocation (`check`'s `lane_env`): the
/// target, the lint-allow and rustdoc placements and the launch config then
/// come from one observation, so an edit between them cannot give a plan
/// whose parts disagree. Cargo reads the files again when it runs; this
/// bounds brokkr's own disagreement, not Cargo's. A failed read is kept, so
/// each consumer applies its own policy to it: placement falls back to the
/// inert layer, target resolution and launch reconstruction refuse.
#[derive(Debug, Clone)]
pub(crate) struct ConfigChain(Result<Vec<(PathBuf, toml::Table)>, String>);

/// No read at all: a placeholder that refuses every consumer.
impl Default for ConfigChain {
    fn default() -> Self {
        Self(Err("no Cargo config chain was read for this lane".into()))
    }
}

impl ConfigChain {
    pub(crate) fn read(build_root: &Path, env: EffectiveEnv<'_>) -> Self {
        Self(
            read_config_files_under(build_root, env).map_err(|error| match error {
                crate::error::DevError::Config(message) => message,
                other => other.to_string(),
            }),
        )
    }

    pub(crate) fn files(&self) -> Result<&[(PathBuf, toml::Table)], crate::error::DevError> {
        self.0
            .as_deref()
            .map_err(|message| crate::error::DevError::Config(message.clone()))
    }
}

/// The working directory a cargo child launched in `dir` sees: cargo reads
/// `current_dir()`, which is the kernel's physical path, so a symlinked build
/// root walks the ancestors of its target, not of its spelling. A directory
/// that cannot be resolved is one cargo cannot be launched in.
pub(crate) fn physical_cwd(dir: &Path) -> Result<PathBuf, crate::error::DevError> {
    dir.canonicalize().map_err(|error| {
        crate::error::DevError::Config(format!(
            "could not resolve the cargo working directory {}: {error}",
            crate::output::path(dir)
        ))
    })
}

/// Resolve cargo home using the environment of a planned cargo child.
pub(crate) fn cargo_home(
    cwd: &Path,
    env: EffectiveEnv<'_>,
) -> Result<PathBuf, crate::error::DevError> {
    crate::user_dirs::cargo_home(cwd, |name| env.get_os(name))
}

/// [`read_config_files_under`] with the ancestor walk starting at
/// `search_root` and an already resolved cargo `home`, for a cargo that
/// reloads config from another directory while keeping its context's home
/// (`cargo install --path`).
pub(crate) fn read_config_files_from(
    search_root: &Path,
    home: &Path,
) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
    read_config_documents_from(search_root, home).map(parsed)
}

/// The paths and exact text Cargo config discovery read, in precedence order.
pub(crate) fn read_config_texts_from(
    search_root: &Path,
    home: &Path,
) -> Result<Vec<(PathBuf, String)>, crate::error::DevError> {
    Ok(read_config_documents_from(search_root, home)?
        .into_iter()
        .map(|document| (document.path, document.text))
        .collect())
}

fn read_config_documents_from(
    search_root: &Path,
    home: &Path,
) -> Result<Vec<ConfigDocument>, crate::error::DevError> {
    let roots = ConfigRoots::of(search_root, home);
    let mut files = Vec::new();
    for dir in roots.chain_dirs() {
        if let Some(path) = selected_config_file(dir) {
            push_config_document(&path, &mut files, &mut HashSet::new())?;
        }
    }
    Ok(files)
}

/// The `.cargo` directories cargo searches from `search_root`, nearest
/// first, and where its home stands among them.
struct ConfigRoots {
    ancestors: Vec<PathBuf>,
    home: HomeRoot<PathBuf>,
}

/// Cargo's home: one of the ancestor directories (index into them), which
/// cargo then reads once, as an ancestor, or a location of its own.
enum HomeRoot<T> {
    Ancestor(usize),
    Own(T),
}

impl ConfigRoots {
    fn of(search_root: &Path, home: &Path) -> Self {
        let mut ancestors = Vec::new();
        let mut by_dir: HashMap<PathBuf, usize> = HashMap::new();
        for dir in search_root.ancestors() {
            let config_root = dir.join(".cargo");
            by_dir
                .entry(
                    config_root
                        .canonicalize()
                        .unwrap_or_else(|_| config_root.clone()),
                )
                .or_insert(ancestors.len());
            ancestors.push(config_root);
        }
        // Cargo compares directories, not files: canonical, or as spelled.
        let canonical_home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
        let home = match by_dir.get(&canonical_home).or_else(|| by_dir.get(home)) {
            Some(&index) => HomeRoot::Ancestor(index),
            None => HomeRoot::Own(home.to_owned()),
        };
        Self { ancestors, home }
    }

    /// The directories whose selected files make up the chain, in precedence
    /// order: every ancestor, then the home unless it is one of them.
    fn chain_dirs(&self) -> impl Iterator<Item = &Path> {
        let home = match &self.home {
            HomeRoot::Own(home) => Some(home.as_path()),
            HomeRoot::Ancestor(_) => None,
        };
        self.ancestors.iter().map(PathBuf::as_path).chain(home)
    }
}

/// Every Cargo config location of one invocation, each read once, for a
/// caller that both runs the chain and records each location: the crit
/// stamp, whose compiler probe and config digests must come from one
/// observation, or a config edit between them (by a generator, or by the
/// probe's own wrapper) would stamp a compiler beside a digest it never
/// ran under and refuse a later extension that matches.
///
/// Unlike [`read_config_files_under`], one location's failure does not stop
/// the others being read: the chain fails as a whole, as it always did,
/// while each location keeps its own reading for its record.
pub(crate) struct ConfigObservation(Result<ObservedRoots, String>);

struct ObservedRoots {
    cwd: PathBuf,
    ancestors: Vec<ConfigLocation>,
    home: Result<HomeRoot<ConfigLocation>, String>,
}

/// One `.cargo`-shaped directory as observed: the file cargo selects there,
/// if any, and that file's include tree as read.
pub(crate) struct ConfigLocation {
    dir: PathBuf,
    file: Option<PathBuf>,
    pub(crate) absent: bool,
    tree: Result<Vec<ConfigDocument>, String>,
}

fn error_message(error: crate::error::DevError) -> String {
    match error {
        crate::error::DevError::Config(message) => message,
        other => other.to_string(),
    }
}

impl ConfigLocation {
    pub(crate) fn read(dir: PathBuf) -> Self {
        // A skipped dangling link or an inspection error cannot certify absence.
        let absent = crate::cargo_config_strip::transaction::BASES
            .iter()
            .all(|name| {
                matches!(
                    std::fs::symlink_metadata(dir.join(name)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
            });
        let file = selected_config_file(&dir);
        let absent = absent && file.is_none();
        let mut tree = Vec::new();
        let read = match &file {
            Some(path) => push_config_document(path, &mut tree, &mut HashSet::new()),
            None => Ok(()),
        };
        Self {
            dir,
            file,
            absent,
            tree: read.map(|()| tree).map_err(error_message),
        }
    }

    /// The directory, as cargo spells it for the chain.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The selected file, or `None` when cargo selects none here.
    pub(crate) fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// The selected file and everything it includes, highest precedence
    /// first, with the text read for each; the error when the tree could not
    /// be read whole.
    pub(crate) fn texts(&self) -> Result<Vec<(&Path, &str)>, &str> {
        match &self.tree {
            Ok(tree) => Ok(tree
                .iter()
                .map(|d| (d.path.as_path(), d.text.as_str()))
                .collect()),
            Err(message) => Err(message),
        }
    }
}

impl ConfigObservation {
    pub(crate) fn read(build_root: &Path, env: EffectiveEnv<'_>) -> Self {
        Self((|| {
            let cwd = physical_cwd(build_root).map_err(error_message)?;
            let roots = cargo_home(&cwd, env).map(|home| ConfigRoots::of(&cwd, &home));
            // A home that cannot be resolved fails the chain, but the
            // ancestors are still read, for their own records.
            let ancestor_dirs = match &roots {
                Ok(roots) => roots.ancestors.clone(),
                Err(_) => cwd.ancestors().map(|dir| dir.join(".cargo")).collect(),
            };
            let ancestors = ancestor_dirs
                .into_iter()
                .map(ConfigLocation::read)
                .collect();
            let home = roots.map_err(error_message).map(|roots| match roots.home {
                HomeRoot::Ancestor(index) => HomeRoot::Ancestor(index),
                HomeRoot::Own(home) => HomeRoot::Own(ConfigLocation::read(home)),
            });
            Ok(ObservedRoots {
                cwd,
                ancestors,
                home,
            })
        })())
    }

    /// The chain [`read_config_files_under`] reads, from this observation:
    /// its first failure in precedence order, as that read reports it.
    pub(crate) fn files(&self) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
        let fail = |message: &str| crate::error::DevError::Config(message.to_owned());
        let roots = self.0.as_ref().map_err(|m| fail(m))?;
        let home = roots.home.as_ref().map_err(|m| fail(m))?;
        let own_home = match home {
            HomeRoot::Own(location) => Some(location),
            HomeRoot::Ancestor(_) => None,
        };
        let mut files = Vec::new();
        for location in roots.ancestors.iter().chain(own_home) {
            let tree = location.tree.as_ref().map_err(|m| fail(m))?;
            files.extend(tree.iter().map(|d| (d.path.clone(), d.doc.clone())));
        }
        Ok(files)
    }

    /// Cargo's physical working directory, or `None` when it could not be
    /// resolved and nothing was read.
    pub(crate) fn cwd(&self) -> Option<&Path> {
        self.0.as_ref().ok().map(|roots| roots.cwd.as_path())
    }

    /// The ancestor `.cargo` locations, nearest first.
    pub(crate) fn ancestors(&self) -> &[ConfigLocation] {
        self.0
            .as_ref()
            .map_or(&[], |roots| roots.ancestors.as_slice())
    }

    /// Cargo's home location, `None` when it could not be resolved. A home
    /// that is one of the ancestors is that ancestor's one reading.
    pub(crate) fn home(&self) -> Option<&ConfigLocation> {
        let roots = self.0.as_ref().ok()?;
        match roots.home.as_ref().ok()? {
            HomeRoot::Ancestor(index) => roots.ancestors.get(*index),
            HomeRoot::Own(location) => Some(location),
        }
    }
}

/// One Cargo config file as read: its path as reached, the bytes read, and
/// their parse. The bytes are kept so a caller that digests the tree hashes
/// what was parsed, not a later reopen of the same path.
struct ConfigDocument {
    path: PathBuf,
    text: String,
    doc: toml::Table,
}

fn parsed(documents: Vec<ConfigDocument>) -> Vec<(PathBuf, toml::Table)> {
    documents.into_iter().map(|d| (d.path, d.doc)).collect()
}

/// Read a cargo config file passed explicitly through `--config`, including
/// every config file it includes, into `out`. `seen` is the include set:
/// cargo shares one across all file-valued `--config` arguments and their
/// descendants, so the caller passes the same set for each.
pub(crate) fn read_config_file_into(
    path: &Path,
    out: &mut Vec<(PathBuf, toml::Table)>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    let mut documents = Vec::new();
    let result = push_config_document(path, &mut documents, seen);
    out.extend(parsed(documents));
    result
}

/// The files an inline `--config` assignment includes (`include=[...]`),
/// anchored at cargo's `cwd` and walked with a fresh include set, as cargo
/// walks each inline argument. `label` names the argument in errors.
pub(crate) fn read_inline_includes(
    label: &Path,
    doc: &toml::Table,
    cwd: &Path,
) -> Result<Vec<(PathBuf, toml::Table)>, crate::error::DevError> {
    let mut out = Vec::new();
    push_includes(label, doc, cwd, &mut out, &mut HashSet::new())?;
    Ok(parsed(out))
}

/// The config file cargo reads in one `.cargo`-shaped directory, by cargo's
/// own probe (`get_file_path`): the extensionless legacy `config` when it can
/// be opened, else `config.toml` when it exists. The probe is cargo's, not a
/// regular-file test: a directory at either spelling is selected and then
/// fails to read, as cargo fails. An unopenable legacy file is passed over.
/// The legacy probe is nonblocking. Callers that write the file check the
/// selected entry's own type before reading it.
pub(crate) fn selected_config_file(dir: &Path) -> Option<PathBuf> {
    crate::cargo_config_strip::selected_config_file(dir)
}

/// Load `path` (as reached, never canonicalized) and its includes into `out`,
/// highest precedence first. `seen` is the root's include set: every path
/// loaded under this root, never cleared, as in cargo.
///
/// No byte, document-count or depth bound applies: Cargo's loader has none,
/// so any finite limit would refuse a config Cargo loads. The walk keeps its
/// own work stack, so a long include chain is bounded by memory, not by the
/// thread's stack. A FIFO is refused at open (Cargo would wait on one); a
/// device is read until the first byte no TOML document holds, so
/// `/dev/null` reads as empty and `/dev/zero` refuses at once.
fn push_config_document(
    path: &Path,
    out: &mut Vec<ConfigDocument>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    drain_config_documents(vec![path.to_owned()], out, seen)
}

/// Load every path in `pending`, last first, each followed by the files it
/// includes before the next: the precedence-ordered, depth-first walk of
/// cargo's loader, without recursion.
fn drain_config_documents(
    mut pending: Vec<PathBuf>,
    out: &mut Vec<ConfigDocument>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config include cycle reaches {} (cargo refuses a file included twice under one config root)",
                crate::output::path(&path)
            )));
        }

        let text = crate::fs_probe::read_text_input(&path)
            .map_err(|error| config_read_error(&path, &error))?;
        let doc = text.parse::<toml::Table>().map_err(|error| {
            crate::error::DevError::Config(format!(
                "could not parse Cargo config {}: {error}",
                crate::output::path(&path)
            ))
        })?;

        let anchor = path.parent().unwrap_or_else(|| Path::new("."));
        let mut targets = include_targets(&path, &doc, anchor)?;
        out.push(ConfigDocument { path, text, doc });
        // Popped last-first, so the first target is walked first.
        targets.reverse();
        pending.extend(targets);
    }
    Ok(())
}

/// Load the files `doc` (reached as `path`) includes, resolved against
/// `anchor`, into `out`, later includes first.
fn push_includes(
    path: &Path,
    doc: &toml::Table,
    anchor: &Path,
    out: &mut Vec<ConfigDocument>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), crate::error::DevError> {
    let mut targets = include_targets(path, doc, anchor)?;
    targets.reverse();
    drain_config_documents(targets, out, seen)
}

/// The files `doc` (reached as `path`) includes, resolved against `anchor`,
/// in the order cargo walks them: later includes first. An optional include
/// whose target does not exist is left out.
fn include_targets(
    path: &Path,
    doc: &toml::Table,
    anchor: &Path,
) -> Result<Vec<PathBuf>, crate::error::DevError> {
    let mut targets = Vec::new();
    let includes = match doc.get("include") {
        None => &[][..],
        Some(toml::Value::Array(includes)) => includes.as_slice(),
        Some(_) => {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} has a non-array `include`; brokkr cannot resolve its launch settings",
                crate::output::path(path)
            )));
        }
    };
    // Later includes override earlier ones, so visit them first while keeping
    // this high-precedence file at the front of the resulting snapshot.
    for include in includes.iter().rev() {
        let (include_path, optional) = match include {
            toml::Value::String(include_path) => (include_path.as_str(), false),
            toml::Value::Table(table) => {
                let include_path =
                    table
                        .get("path")
                        .and_then(toml::Value::as_str)
                        .ok_or_else(|| {
                            crate::error::DevError::Config(format!(
                                "Cargo config {} has an include table without a string `path`",
                                crate::output::path(path)
                            ))
                        })?;
                let optional = match table.get("optional") {
                    None => false,
                    Some(toml::Value::Boolean(value)) => *value,
                    Some(_) => {
                        return Err(crate::error::DevError::Config(format!(
                            "Cargo config {} has a non-boolean include `optional` value",
                            crate::output::path(path)
                        )));
                    }
                };
                (include_path, optional)
            }
            _ => {
                return Err(crate::error::DevError::Config(format!(
                    "Cargo config {} has an invalid include entry",
                    crate::output::path(path)
                )));
            }
        };
        // Cargo's checks, on the include string as written.
        if Path::new(include_path).extension() != Some(std::ffi::OsStr::new("toml")) {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} includes `{include_path}`, which does not end in `.toml`",
                crate::output::path(path)
            )));
        }
        if include_path.contains(['*', '?', '[', ']', '{', '}']) {
            return Err(crate::error::DevError::Config(format!(
                "Cargo config {} includes `{include_path}`, a glob or template path cargo refuses",
                crate::output::path(path)
            )));
        }
        let target = lexical_normalize(&anchor.join(include_path));
        // Cargo skips an optional include whose target does not exist,
        // following symlinks; any other read failure refuses.
        if optional && !target.exists() {
            continue;
        }
        targets.push(target);
    }
    Ok(targets)
}

/// Cargo's `paths::normalize_path`: `.` dropped and `..` popping its textual
/// parent, without touching the filesystem.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn config_read_error(path: &Path, error: &std::io::Error) -> crate::error::DevError {
    crate::error::DevError::Config(format!(
        "could not read Cargo config {}: {error}",
        crate::output::path(path)
    ))
}

/// Paths for a Cargo invocation rooted at `build_root`, in high-to-low
/// precedence order. Discovery is fallible so a caller cannot quietly omit an
/// unreadable or malformed selected config (or required include).
pub(crate) fn config_paths_under(
    build_root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<Vec<PathBuf>, crate::error::DevError> {
    read_config_files_under(build_root, env)
        .map(|files| files.into_iter().map(|(path, _)| path).collect())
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

/// The one place brokkr can add flags for this invocation without displacing
/// the project's own. Determined by [`decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sink {
    /// Source 1 is live: append to `CARGO_ENCODED_RUSTFLAGS` (0x1f-separated).
    EncodedEnv,
    /// Source 2 is live: append to `RUSTFLAGS` (space-separated).
    Env,
    /// Source 3 is live: `--config target."cfg(all())".rustflags=[..]`, which
    /// joins the matching target entries in Cargo's key order. A matching
    /// `CARGO_TARGET_<triple>_RUSTFLAGS` is the environment form of this source.
    TargetConfig,
    /// Source 4 (or nothing at all): `--config build.rustflags=[..]`. This
    /// includes `CARGO_BUILD_RUSTFLAGS`, the environment form of this key.
    BuildConfig,
}

impl Sink {
    /// Whether this sink is carried by the environment rather than by cargo's
    /// command line. The two are plumbed differently at the call site.
    pub fn is_env(self) -> bool {
        matches!(self, Self::EncodedEnv | Self::Env)
    }

    fn config_key(self, kind: FlagKind) -> String {
        match (self, kind) {
            (Self::TargetConfig, FlagKind::Rustc) => cargo_flags::TARGET_CONFIG.to_owned(),
            (Self::BuildConfig, FlagKind::Rustc) => cargo_flags::BUILD_CONFIG.to_owned(),
            (Self::TargetConfig, _) => format!("target.\"cfg(all())\".{}", kind.key()),
            (Self::BuildConfig, _) => format!("build.{}", kind.key()),
            (Self::EncodedEnv | Self::Env, _) => unreachable!("environment sink has no config key"),
        }
    }
}

/// Where brokkr's flags of one kind go, and whether that answer is proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SinkDecision {
    pub(crate) sink: Sink,
    /// A shared final cfg key writable as an array, for lint allows.
    last_cfg: Option<String>,
    /// A config file that sets the sink's `--config` key as a string. Cargo
    /// refuses to merge brokkr's array into it, so placing flags there is
    /// refused ([`SinkDecision::refuse_string_destination`]). Only set for
    /// a config sink over a chain that was read.
    pub(crate) string_destination: Option<PathBuf>,
    /// Whether every platform is known to use this layer. A known nonempty
    /// target contribution proves the layer live even if another selector's
    /// flags or position cannot be determined. An uncertain layer uses
    /// [`Sink::BuildConfig`], which preserves the project's own flags.
    pub(crate) certain: bool,
}

impl SinkDecision {
    /// Refuse placing nonempty `flags` of `kind` at a config key a file sets
    /// as a string: cargo fails to merge `--config key=[...]` over it, so the
    /// invocation could not have run. Writing a string instead would take
    /// `--config` precedence over env contributions to the key and reorder
    /// the project's own flags.
    pub(crate) fn refuse_string_destination(
        &self,
        kind: FlagKind,
        flags: &[String],
    ) -> Result<(), crate::error::DevError> {
        let Some(path) = self
            .string_destination
            .as_ref()
            .filter(|_| !flags.is_empty())
        else {
            return Ok(());
        };
        let key = self.sink.config_key(kind);
        Err(crate::error::DevError::Refused(format!(
            "{} sets `{key}` as a string; brokkr adds its flags there as `--config {key}=[...]`, \
             which cargo refuses to merge with a string - write it as an array",
            crate::output::path(path)
        )))
    }
}

/// Decide the sink for flags of `kind` on a cargo invocation rooted at
/// `build_root`.
///
/// `sweep_sets_env` is brokkr's own doing: a `[[check]]` entry carrying
/// `rustflags` is exported as an env var by `sweep_runtime_env`, which makes
/// source 1/2 live for that sweep regardless of what the config chain says.
/// Brokkr never exports rustdocflags on its own, so rustdoc callers pass
/// `false`.
///
/// Sources 1 and 2 are read under `cargo_env`, the environment cargo will
/// actually see. For rustflags that is the process environment in practice:
/// `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS` are reserved keys that config
/// loading refuses in both a `[[check]]` entry's `env` and a profile's `env`,
/// unconditionally (`reject_reserved_sweep_env`). The rustdoc keys are not
/// reserved, so a sweep's `env` can make them live, and reading `cargo_env`
/// is what sees it.
///
/// Presence, not content, decides both env sources, because that is cargo's
/// rule: it reads `RUSTFLAGS` whenever the variable is set, and a set-but-empty
/// value is source 2 with no flags - it still shadows every config-file
/// rustflags table. Treating an empty `RUSTFLAGS` as unset would pick a
/// `--config` sink cargo never reads, and every allow injected there would be
/// silently inert.
///
/// Source 3 is judged per platform the invocation builds for. `target` is a
/// `[[check]]` sweep's `target`: cargo then builds for that triple whatever
/// `build.target` says, judged with rustc's facts for it. Without one, the
/// triples are `build.target` / `CARGO_BUILD_TARGET`, else the host; a
/// `cfg(...)` selector is judged with the host's values only for the host
/// triple, and for any other triple only where it needs no platform fact
/// (`cfg(all())`). Cargo picks the source per platform but brokkr's
/// `--config` is one key for the whole invocation, so `TargetConfig` is chosen
/// only when the target source is live for every triple; live for none is
/// `BuildConfig`; anything else is an uncertain `BuildConfig`, inert for the
/// triples whose target source is live rather than destructive for the rest.
/// `cargo_env` also selects the config chain (`CARGO_HOME`) and carries the
/// target-table env spellings.
fn decide(
    console: &ConsoleSession,
    env: &RustflagsEnv,
    build_root: &Path,
    sweep_sets_env: bool,
    target: Option<&crate::target_platform::TargetFacts>,
    cargo_env: EffectiveEnv<'_>,
    chain: Option<&ConfigChain>,
) -> SinkDecision {
    if let Some(sink) = env_sink(sweep_sets_env, env) {
        return SinkDecision {
            sink,
            last_cfg: None,
            certain: true,
            string_destination: None,
        };
    }
    let read;
    let chain = match chain {
        Some(chain) => chain,
        None => {
            read = ConfigChain::read(build_root, cargo_env);
            &read
        }
    };
    let files = match chain.files() {
        Ok(files) => files,
        // BuildConfig is the non-destructive fallback: an unseen target table
        // may leave brokkr's flags inert, while a speculative TargetConfig
        // could demote the project's build flags. Cargo itself rejects a
        // selected unreadable or malformed config before compiling.
        Err(_) => {
            return SinkDecision {
                sink: Sink::BuildConfig,
                last_cfg: None,
                certain: false,
                string_destination: None,
            };
        }
    };
    let decided = decide_config_layer(console, env.kind, build_root, target, cargo_env, files);
    SinkDecision {
        string_destination: string_destination(env.kind, decided.sink, files),
        ..decided
    }
}

/// The file holding a string at the `--config` key `sink` writes, which
/// brokkr's array value cannot merge with: cargo refuses a string meeting an
/// array even from `--config`, so emitting it fails the invocation.
fn string_destination(
    kind: FlagKind,
    sink: Sink,
    files: &[(PathBuf, toml::Table)],
) -> Option<PathBuf> {
    files.iter().find_map(|(path, doc)| {
        let table = match sink {
            Sink::TargetConfig => doc
                .get("target")?
                .as_table()?
                .get("cfg(all())")?
                .as_table()?,
            Sink::BuildConfig => doc.get("build")?.as_table()?,
            Sink::EncodedEnv | Sink::Env => return None,
        };
        matches!(table.get(kind.key()), Some(toml::Value::String(_))).then(|| path.clone())
    })
}

/// [`decide`]'s config-layer half, over an already read chain.
fn decide_config_layer(
    console: &ConsoleSession,
    kind: FlagKind,
    build_root: &Path,
    target: Option<&crate::target_platform::TargetFacts>,
    cargo_env: EffectiveEnv<'_>,
    files: &[(PathBuf, toml::Table)],
) -> SinkDecision {
    // A sweep target's facts decide alone; only a host build asks the
    // compiler host.
    if let Some(t) = target {
        return decide_config_platforms(kind, files, &[Platform::Target(t)], cargo_env);
    }
    let cargo_host = || crate::target_platform::cargo_host(console, build_root, cargo_env).ok();
    let Some(triples) = target_triples_for_sink(&cargo_host, files, cargo_env) else {
        return SinkDecision {
            sink: Sink::BuildConfig,
            last_cfg: None,
            certain: false,
            string_destination: None,
        };
    };
    if triples.is_empty() {
        let observed =
            crate::target_platform::CompilerHost::observe(console, build_root, cargo_env, files);
        return decide_config_platforms(kind, files, &[observed.platform()], cargo_env);
    }
    let facts: Vec<_> = triples
        .iter()
        .map(|triple| {
            crate::target_platform::TargetFacts::query(
                console, build_root, triple, cargo_env, files,
            )
            .ok()
        })
        .collect();
    let platforms = configured_target_platforms(&triples, &facts);
    decide_config_platforms(kind, files, &platforms, cargo_env)
}

/// The platforms a build with configured targets is judged on: each
/// triple with the chain's explicit-target facts, or nothing decided when
/// its query failed. Never the implicit host's facts, even for a triple
/// equal to the host's: Cargo asks a requested target with `--target`, and
/// a wrapper may answer that differently. A build with no configured target
/// is the observed host alone, which with a failed version query decides
/// nothing; an empty list would read as a certain `all()` target layer.
fn configured_target_platforms<'a>(
    triples: &'a [String],
    facts: &'a [Option<crate::target_platform::TargetFacts>],
) -> Vec<Platform<'a>> {
    triples
        .iter()
        .zip(facts)
        .map(|(triple, facts)| match facts {
            Some(facts) => Platform::Target(facts),
            None => Platform::Unknown(Some(triple)),
        })
        .collect()
}

fn decide_config_platforms(
    kind: FlagKind,
    files: &[(PathBuf, toml::Table)],
    platforms: &[Platform<'_>],
    cargo_env: EffectiveEnv<'_>,
) -> SinkDecision {
    let answers: Vec<_> = platforms
        .iter()
        .map(|platform| resolve_target_flags(kind, files, *platform, cargo_env))
        .collect();
    if answers.iter().all(|answer| answer.live() == Some(true)) {
        let last_cfg = answers
            .first()
            .and_then(|answer| answer.last_cfg)
            .filter(|last| {
                *last > "cfg(all())"
                    && answers
                        .iter()
                        .all(|answer| !answer.uncertain && answer.last_cfg == Some(*last))
                    && !files.iter().any(|(_, doc)| {
                        matches!(
                            target_flag_value(doc, last, kind),
                            Some(toml::Value::String(_))
                        )
                    })
            });
        SinkDecision {
            sink: Sink::TargetConfig,
            last_cfg: last_cfg.map(str::to_owned),
            certain: true,
            string_destination: None,
        }
    } else {
        SinkDecision {
            sink: Sink::BuildConfig,
            last_cfg: None,
            certain: answers.iter().all(|answer| answer.live() == Some(false)),
            string_destination: None,
        }
    }
}

/// Known flags in Cargo order. A known nonempty contribution proves the
/// layer live even when an unknown contribution prevents recording full argv.
/// This answers placement only. A separate selector can have incompatible
/// config types whose merge Cargo will reject.
#[derive(Default)]
struct TargetFlags<'a> {
    flags: Vec<String>,
    uncertain: bool,
    last_cfg: Option<&'a str>,
}

impl TargetFlags<'_> {
    fn live(&self) -> Option<bool> {
        if self.flags.is_empty() {
            (!self.uncertain).then_some(false)
        } else {
            Some(true)
        }
    }
}

fn target_flag_value<'a>(
    doc: &'a toml::Table,
    selector: &str,
    kind: FlagKind,
) -> Option<&'a toml::Value> {
    doc.get("target")?
        .as_table()?
        .get(selector)?
        .as_table()?
        .get(kind.key())
}

fn resolve_target_flags<'a>(
    kind: FlagKind,
    files: &'a [(PathBuf, toml::Table)],
    platform: Platform<'_>,
    env: EffectiveEnv<'_>,
) -> TargetFlags<'a> {
    let mut resolved = TargetFlags::default();
    let selectors: BTreeSet<&str> = files
        .iter()
        .filter_map(|(_, doc)| doc.get("target")?.as_table())
        .flat_map(|targets| targets.keys().map(String::as_str))
        .collect();
    let merged = |selector| {
        merged_config_flags(files, |doc| target_flag_value(doc, selector, kind).cloned())
    };
    if let Some(triple) = platform.triple() {
        match merged(triple) {
            Some(flags) => resolved.flags.extend(flags.into_iter().flatten()),
            None => resolved.uncertain = true,
        }
        if let Some(value) = env.get_os(&kind.target_env_var(triple)) {
            match value.to_str() {
                Some(value) => resolved
                    .flags
                    .extend(value.split_whitespace().map(str::to_owned)),
                None => resolved.uncertain = true,
            }
        }
    }
    for selector in selectors {
        let matches = match selector
            .strip_prefix("cfg(")
            .and_then(|s| s.strip_suffix(')'))
        {
            Some(expr) => eval_cfg_on(expr, platform),
            None if platform.triple().is_none() || selector.starts_with("cfg(") => None,
            None => continue,
        };
        if matches == Some(false) {
            continue;
        }
        match (matches, merged(selector)) {
            (_, Some(None)) => {}
            (_, Some(Some(flags))) if flags.is_empty() => {}
            (Some(true), Some(Some(flags))) => {
                resolved.flags.extend(flags);
                resolved.last_cfg = Some(selector);
            }
            _ => resolved.uncertain = true,
        }
    }
    resolved
}

/// Resolve the environment-backed sink independently from process and config
/// discovery so precedence and empty-value behavior can be tested directly.
fn env_sink(sweep_sets_env: bool, env: &RustflagsEnv) -> Option<Sink> {
    match env.active().map(|(key, _)| key) {
        Some(key) if key == env.kind.encoded_env() => Some(Sink::EncodedEnv),
        Some(_) => Some(Sink::Env),
        None if sweep_sets_env => Some(Sink::Env),
        None => None,
    }
}

enum PlacementPolicy {
    General,
    LintAllows { sweep_sets_rustflags: bool },
}

enum FlagDestination {
    Env(RustflagsEnv),
    Config(String),
}

/// The selected destination and the ordered additions that will reach it.
/// Consumers can render the same config key for Cargo or for the run log.
struct PlacementPlan<'a> {
    destination: FlagDestination,
    additions: &'a [String],
    certain: bool,
}

impl<'a> PlacementPlan<'a> {
    #[allow(
        clippy::too_many_arguments,
        reason = "The placement uses the caller config and effective Cargo inputs."
    )]
    fn resolve(
        console: &ConsoleSession,
        kind: FlagKind,
        build_root: &Path,
        target: Option<&crate::target_platform::TargetFacts>,
        cargo_env: EffectiveEnv<'_>,
        additions: &'a [String],
        policy: PlacementPolicy,
        chain: Option<&ConfigChain>,
    ) -> Result<Self, crate::error::DevError> {
        let env = RustflagsEnv::for_kind(kind, cargo_env);
        let sweep_sets_env = matches!(
            policy,
            PlacementPolicy::LintAllows {
                sweep_sets_rustflags: true
            }
        );
        let decision = decide(
            console,
            &env,
            build_root,
            sweep_sets_env,
            target,
            cargo_env,
            chain,
        );
        let destination = if decision.sink.is_env() {
            FlagDestination::Env(env)
        } else if let (PlacementPolicy::LintAllows { .. }, Some(selector)) =
            (policy, &decision.last_cfg)
        {
            FlagDestination::Config(format!("target.{}.{}", toml_string(selector), kind.key()))
        } else {
            // A final cfg key can differ between targets, be a string, or
            // depend on unknown facts. The existing fallback preserves the
            // per-target flags, but a later cfg key can override an allow.
            // One env value would replace every target's list, and replacing
            // a string key would change how its project flags merge.
            //
            // Benches keep the config keys the result-store validator accepts.
            // Rustdoc uses the same target fallback on Cargo 1.96 and later.
            // Earlier Cargo ignores the cfg key, even if an exact-target
            // rustdocflags key established that the target layer is live.
            // A version-aware change needs the Cargo used by this invocation
            // and a placement that preserves its exact-target flags.
            decision.refuse_string_destination(kind, additions)?;
            FlagDestination::Config(decision.sink.config_key(kind))
        };
        Ok(Self {
            destination,
            additions,
            certain: decision.certain,
        })
    }
}

/// Where one cargo invocation's added flags of a kind ended up: an env pair
/// to set (the live env source's value with the additions appended) or
/// `--config` arguments, and whether the layer is proven ([`SinkDecision`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    pub(crate) env: Option<(String, String)>,
    pub(crate) args: Vec<String>,
    pub(crate) certain: bool,
}

/// Place `additions` of `kind` for one cargo invocation without displacing
/// the flags that invocation already gets: appended to the live env source,
/// else `--config` at the live config layer. The env value is composed from
/// `cargo_env`, the same environment the decision read, so selection and
/// construction cannot disagree about which source is live. `chain` is the
/// caller's read of the config chain, or `None` to read it here.
pub(crate) fn place(
    console: &ConsoleSession,
    kind: FlagKind,
    build_root: &Path,
    target: Option<&crate::target_platform::TargetFacts>,
    cargo_env: EffectiveEnv<'_>,
    additions: &[String],
    chain: Option<&ConfigChain>,
) -> Result<Placement, crate::error::DevError> {
    let plan = PlacementPlan::resolve(
        console,
        kind,
        build_root,
        target,
        cargo_env,
        additions,
        PlacementPolicy::General,
        chain,
    )?;
    let (env, args) = match plan.destination {
        FlagDestination::Env(env) => (env.compose(plan.additions)?, Vec::new()),
        FlagDestination::Config(key) => (None, config_args_at(&key, plan.additions)),
    };
    Ok(Placement {
        env,
        args,
        certain: plan.certain,
    })
}

/// The rustflags cargo applies to a host build, and the source that supplied
/// them - cargo's precedence, first match wins:
/// `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, every matching `target.<triple>` /
/// `target.<cfg>` table joined (with `CARGO_TARGET_<triple>_RUSTFLAGS`), then
/// `build.rustflags` (with `CARGO_BUILD_RUSTFLAGS`). A target source that comes
/// to no flags falls through to `build.rustflags`; a set env source, empty or
/// not, wins outright. Each key merges across the config chain as
/// cargo merges config values (an array appends, a string replaces), and the
/// target source takes the triple key first, then the matching cfg keys.
///
/// `None` flags with source `undecided` when the answer cannot be read with
/// confidence: an unreadable config chain, a flagged `cfg(...)` table this
/// evaluator does not model, or a non-Unicode env value. A recorded guess
/// would be worse than the admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveRustflags {
    pub(crate) source: &'static str,
    pub(crate) flags: Option<Vec<String>>,
}

const UNDECIDED_RUSTFLAGS: EffectiveRustflags = EffectiveRustflags {
    source: "undecided",
    flags: None,
};

/// Pin the whole winning list for a named program. A --config addition
/// can precede a later matching cfg key. Encoding the resolved prefix and
/// additions together keeps the program's tokens last, including spaces.
pub(crate) fn program_env(
    console: &ConsoleSession,
    root: &Path,
    additions: &[String],
) -> Result<Option<(String, String)>, crate::error::DevError> {
    use crate::target_platform::{CompilerHost, TargetFacts};

    if additions.is_empty() {
        return Ok(None);
    }
    let env = EffectiveEnv::new(&[]);
    let inherited = RustflagsEnv::from(env);
    if inherited.active().is_some() {
        return inherited.compose(additions);
    }
    let files = read_config_files_under(root, env)?;
    let cargo_host = || crate::target_platform::cargo_host(console, root, env).ok();
    let triples =
        target_triples_for_sink(&cargo_host, &files, env).ok_or_else(unknown_program_flags)?;
    let host;
    let target;
    let platform = match triples.as_slice() {
        [] => {
            host = CompilerHost::observe(console, root, env, &files);
            host.platform()
        }
        [triple] => {
            target = TargetFacts::query(console, root, triple, env, &files).ok();
            target
                .as_ref()
                .map_or(Platform::Unknown(Some(triple)), Platform::Target)
        }
        _ => return Err(unknown_program_flags()),
    };
    encode_program_flags(&files, platform, env, additions).map(Some)
}

fn unknown_program_flags() -> crate::error::DevError {
    crate::error::DevError::Refused(
        "cannot resolve Cargo's rustflags for a single target to append program rustflags".into(),
    )
}

fn encode_program_flags(
    files: &[(PathBuf, toml::Table)],
    platform: Platform<'_>,
    env: EffectiveEnv<'_>,
    additions: &[String],
) -> Result<(String, String), crate::error::DevError> {
    let triple = platform.triple().ok_or_else(unknown_program_flags)?;
    let mut flags = effective_config_rustflags(files, triple, platform, env)
        .flags
        .ok_or_else(unknown_program_flags)?;
    if flags.iter().any(|flag| flag.contains('\u{1f}')) {
        return Err(unknown_program_flags());
    }
    flags.extend_from_slice(additions);
    Ok((
        cargo_flags::ENCODED_RUSTFLAGS.into(),
        cargo_flags::encode_flags(&flags),
    ))
}

/// Resolve flags from the same config and compiler host as runner preflight.
/// The caller has already ruled out a configured build target.
pub(crate) fn effective_host_rustflags(
    files: &[(PathBuf, toml::Table)],
    triple: &str,
    env: EffectiveEnv<'_>,
) -> EffectiveRustflags {
    // Launch preflight refuses any `cfg()` rustflags table before asking, so
    // only the bare triple decides and no cfg facts are needed.
    effective_env_rustflags(env).unwrap_or_else(|| {
        effective_config_rustflags(files, triple, Platform::Unknown(Some(triple)), env)
    })
}

fn effective_env_rustflags(env: EffectiveEnv<'_>) -> Option<EffectiveRustflags> {
    let rustflags_env = RustflagsEnv::from(env);
    let (key, value) = rustflags_env.active()?;
    let Some(value) = value.to_str() else {
        return Some(UNDECIDED_RUSTFLAGS);
    };
    let (source, flags) = if key == cargo_flags::ENCODED_RUSTFLAGS {
        ("env:CARGO_ENCODED_RUSTFLAGS", decode_encoded_flags(value))
    } else {
        ("env:RUSTFLAGS", decode_plain_flags(value))
    };
    Some(EffectiveRustflags {
        source,
        flags: Some(flags),
    })
}

fn effective_config_rustflags(
    files: &[(PathBuf, toml::Table)],
    triple: &str,
    platform: Platform<'_>,
    env: EffectiveEnv<'_>,
) -> EffectiveRustflags {
    match target_table_flags(files, triple, platform, env) {
        None => return UNDECIDED_RUSTFLAGS,
        Some(Some(flags)) => {
            return EffectiveRustflags {
                source: "target",
                flags: Some(flags),
            };
        }
        Some(None) => {}
    }
    match build_table_flags(files, env) {
        None => UNDECIDED_RUSTFLAGS,
        Some(Some(flags)) => EffectiveRustflags {
            source: "build",
            flags: Some(flags),
        },
        Some(None) => EffectiveRustflags {
            source: "none",
            flags: Some(Vec::new()),
        },
    }
}

/// Source 3, as cargo builds it: the `target.<triple>` key (config merged,
/// then its `CARGO_TARGET_<triple>_RUSTFLAGS` spelling), then every matching
/// `target.cfg(...)` key in key order, each merged across the chain on its
/// own. `None` is undecided; `Some(None)` is no flags at all - an empty
/// result falls through to `build.rustflags`, as cargo's does.
fn target_table_flags(
    files: &[(PathBuf, toml::Table)],
    triple: &str,
    platform: Platform<'_>,
    env: EffectiveEnv<'_>,
) -> Option<Option<Vec<String>>> {
    debug_assert_eq!(platform.triple(), Some(triple));
    let resolved = resolve_target_flags(FlagKind::Rustc, files, platform, env);
    if resolved.uncertain {
        return None;
    }
    Some((!resolved.flags.is_empty()).then_some(resolved.flags))
}

/// Source 4: `build.rustflags` merged across the chain, then
/// `CARGO_BUILD_RUSTFLAGS`. `None` is undecided; `Some(None)` is no flags.
fn build_table_flags(
    files: &[(PathBuf, toml::Table)],
    env: EffectiveEnv<'_>,
) -> Option<Option<Vec<String>>> {
    let mut flags: Vec<String> = merged_config_flags(files, |doc: &toml::Table| {
        doc.get("build")?.as_table()?.get("rustflags").cloned()
    })?
    .unwrap_or_default();
    if let Some(value) = env.get_os("CARGO_BUILD_RUSTFLAGS") {
        flags.extend(value.to_str()?.split_whitespace().map(str::to_owned));
    }
    Some((!flags.is_empty()).then_some(flags))
}

/// One rustflags key merged across the config chain as cargo merges config
/// values: lowest precedence first, an array appending to what lies below, a
/// string replacing it. `None` is undecided: a value of another shape, or a
/// string and an array for one key, which cargo refuses to merge.
/// `Some(None)` is a key no file sets.
fn merged_config_flags(
    files: &[(PathBuf, toml::Table)],
    get: impl Fn(&toml::Table) -> Option<toml::Value>,
) -> Option<Option<Vec<String>>> {
    let mut merged: Option<Vec<String>> = None;
    let mut was_string: Option<bool> = None;
    for (_, doc) in files.iter().rev() {
        let Some(value) = get(doc) else {
            continue;
        };
        let is_string = matches!(value, toml::Value::String(_));
        if was_string.is_some_and(|was| was != is_string) {
            return None;
        }
        was_string = Some(is_string);
        match value {
            toml::Value::String(s) => {
                merged = Some(s.split_whitespace().map(str::to_owned).collect());
            }
            toml::Value::Array(items) => {
                let items: Vec<String> = items
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect::<Option<_>>()?;
                merged.get_or_insert_with(Vec::new).extend(items);
            }
            _ => return None,
        }
    }
    Some(merged)
}

/// Split `allow_flags` into the share that rides the environment and the share
/// that rides cargo's command line - exactly one of which is ever non-empty.
///
/// The two always travel together (the same sink decision selects both), and
/// both `check`'s test phase and `brokkr test` need the pair, so the split
/// lives here rather than being re-derived at each call site.
pub(crate) fn plumbing<'a>(
    console: &ConsoleSession,
    build_root: &Path,
    sweep_sets_rustflags: bool,
    target: Option<&crate::target_platform::TargetFacts>,
    cargo_env: EffectiveEnv<'_>,
    allow_flags: &'a [String],
    chain: Option<&ConfigChain>,
) -> Result<(&'a [String], Vec<String>), crate::error::DevError> {
    let placement = lint_allow_plumbing(
        console,
        build_root,
        sweep_sets_rustflags,
        target,
        cargo_env,
        allow_flags,
        chain,
    )?;
    Ok((placement.env_flags, placement.config_args))
}

/// The actual lint placement, including the Cargo config key the run can
/// report. For environment placement, report the key after composing the
/// full flags: composition can promote the value to the encoded variable.
pub(crate) struct LintAllowPlumbing<'a> {
    pub(crate) env_flags: &'a [String],
    pub(crate) config_args: Vec<String>,
    pub(crate) config_key: Option<String>,
    pub(crate) certain: bool,
}

pub(crate) fn lint_allow_plumbing<'a>(
    console: &ConsoleSession,
    build_root: &Path,
    sweep_sets_rustflags: bool,
    target: Option<&crate::target_platform::TargetFacts>,
    cargo_env: EffectiveEnv<'_>,
    allow_flags: &'a [String],
    chain: Option<&ConfigChain>,
) -> Result<LintAllowPlumbing<'a>, crate::error::DevError> {
    let plan = PlacementPlan::resolve(
        console,
        FlagKind::Rustc,
        build_root,
        target,
        cargo_env,
        allow_flags,
        PlacementPolicy::LintAllows {
            sweep_sets_rustflags,
        },
        chain,
    )?;
    let (env_flags, config_args, config_key) = match plan.destination {
        FlagDestination::Env(_) => (plan.additions, Vec::new(), None),
        FlagDestination::Config(key) => {
            let args = config_args_at(&key, plan.additions);
            (&[][..], args, (!plan.additions.is_empty()).then_some(key))
        }
    };
    Ok(LintAllowPlumbing {
        env_flags,
        config_args,
        config_key,
        certain: plan.certain,
    })
}

/// The `--config` arguments for `flags`, or empty for an env sink (where the
/// caller appends to the env value instead).
#[cfg(test)]
fn config_args(sink: Sink, flags: &[String]) -> Vec<String> {
    config_args_for(FlagKind::Rustc, sink, flags)
}

/// [`config_args`] for either flag kind.
#[cfg(test)]
fn config_args_for(kind: FlagKind, sink: Sink, flags: &[String]) -> Vec<String> {
    if sink.is_env() {
        return Vec::new();
    }
    config_args_at(&sink.config_key(kind), flags)
}

fn config_args_at(key: &str, flags: &[String]) -> Vec<String> {
    if flags.is_empty() {
        return Vec::new();
    }
    let list = flags
        .iter()
        .map(|f| toml_string(f))
        .collect::<Vec<_>>()
        .join(",");
    vec!["--config".into(), format!("{key}=[{list}]")]
}

/// Serialize a TOML string value through `toml_edit`'s basic-string writer.
fn toml_string(s: &str) -> String {
    toml_edit::Value::from(s).to_string()
}

fn target_rustflags_env_var(triple: &str) -> String {
    FlagKind::Rustc.target_env_var(triple)
}

/// Approximate the target keys for the existing rustflags placement. Cargo
/// appends whitespace-split env entries to a configured array, treats a
/// scalar as one target, and uses the canonical stem for JSON targets. This
/// approximation takes the env list first, splits on commas, and uses a
/// lexical stem, so it is exact only over the entries it decodes. An entry
/// spelled `host-tuple` asks `cargo_host`, called only then, for the host
/// Cargo was itself built for, which is what Cargo expands it to and need
/// not be the rustc chain's host; an unanswered lookup makes the whole list
/// `None`, since dropping the entry would let the rest decide for it.
/// Changing these rules can move the injection between flag layers for
/// valid configs and change a bench's inputs. Launch admission uses the
/// shared input lookup and needs only presence. An empty list is the
/// implicit host build (no target configured); `None` means the legacy
/// placement cannot interpret the config shape.
pub(crate) fn target_triples_for_sink(
    cargo_host: &dyn Fn() -> Option<String>,
    files: &[(PathBuf, toml::Table)],
    cargo_env: EffectiveEnv<'_>,
) -> Option<Vec<String>> {
    let host = std::cell::OnceCell::new();
    let host = || host.get_or_init(cargo_host).clone();
    let host = &host as &dyn Fn() -> Option<String>;
    if let Some(value) = cargo_env
        .get_os(BUILD_TARGET_ENV)
        .and_then(|value| value.into_string().ok())
    {
        match parse_target_values(&value, host) {
            Err(Unresolved) => return None,
            Ok(Some(targets)) => return Some(targets),
            Ok(None) => {}
        }
    }
    let mut merged: Option<Vec<String>> = None;
    let mut was_string: Option<bool> = None;
    for (_, doc) in files.iter().rev() {
        let Some(value) = build_target_value(doc) else {
            continue;
        };
        let is_string = matches!(value, toml::Value::String(_));
        if was_string.is_some_and(|was| was != is_string) {
            return None;
        }
        was_string = Some(is_string);
        match value {
            toml::Value::String(value) => {
                merged = Some(parse_target_values(value, host).ok()?.unwrap_or_default());
            }
            toml::Value::Array(values) => {
                let targets = values
                    .iter()
                    .map(|value| value.as_str())
                    .collect::<Option<Vec<_>>>()?;
                let list = merged.get_or_insert_with(Vec::new);
                for value in targets {
                    list.extend(target_key_triple(value, host).ok()?);
                }
            }
            _ => return None,
        }
    }
    Some(merged.unwrap_or_default())
}

/// A `host-tuple` entry whose Cargo host could not be read.
struct Unresolved;

fn parse_target_values(
    value: &str,
    host: &dyn Fn() -> Option<String>,
) -> Result<Option<Vec<String>>, Unresolved> {
    let mut targets = Vec::new();
    for value in value.split(',') {
        targets.extend(target_key_triple(value, host)?);
    }
    Ok((!targets.is_empty()).then_some(targets))
}

fn target_key_triple(
    value: &str,
    host: &dyn Fn() -> Option<String>,
) -> Result<Option<String>, Unresolved> {
    let target = value.trim();
    if target.is_empty() {
        return Ok(None);
    }
    if target == crate::target_platform::HOST_TUPLE {
        return host().map(Some).ok_or(Unresolved);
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
    fn triple(self) -> Option<&'a str> {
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
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn encoded_rustflags_wins_by_presence_and_keeps_an_empty_value() {
        let overrides = [
            ("CARGO_ENCODED_RUSTFLAGS", ""),
            ("RUSTFLAGS", "-D warnings"),
        ];
        let env = RustflagsEnv::from(EffectiveEnv::new(&overrides));
        assert_eq!(
            env.compose(&["-A unused".into()]).unwrap(),
            Some(("CARGO_ENCODED_RUSTFLAGS".into(), "-A unused".into()))
        );
        assert!(
            env.invocation_notes()
                .iter()
                .any(|line| line.contains("CARGO_ENCODED_RUSTFLAGS set but empty"))
        );
    }

    #[test]
    fn sink_selection_uses_injected_rustflags_presence() {
        let encoded_empty = RustflagsEnv {
            kind: FlagKind::Rustc,
            encoded: Some("".into()),
            plain: Some("-D warnings".into()),
        };
        assert_eq!(env_sink(false, &encoded_empty), Some(Sink::EncodedEnv));

        let plain_empty = RustflagsEnv {
            kind: FlagKind::Rustc,
            encoded: None,
            plain: Some("".into()),
        };
        assert_eq!(env_sink(false, &plain_empty), Some(Sink::Env));
        assert_eq!(env_sink(true, &RustflagsEnv::default()), Some(Sink::Env));
        assert_eq!(env_sink(false, &RustflagsEnv::default()), None);
    }

    #[test]
    fn the_target_source_is_decided_on_merged_flags() {
        let doc = |text: &str| (PathBuf::from("c"), text.parse::<toml::Table>().unwrap());
        let facts = linux_host();
        let host = Platform::Target(&facts);
        let none: [(&str, &str); 0] = [];
        let live = |files: &[(PathBuf, toml::Table)]| {
            resolve_target_flags(FlagKind::Rustc, files, host, EffectiveEnv::new(&none)).live()
                == Some(true)
        };

        // A string value counts, not only a non-empty array.
        assert!(live(&[doc(
            "[target.'cfg(all())']\nrustflags = \"-Dwarnings\"\n"
        )]));
        // A string and array conflict gives no proof the target source is live.
        assert!(!live(&[
            doc("[target.'cfg(all())']\nrustflags = \"\"\n"),
            doc("[target.'cfg(all())']\nrustflags = [\"-Dwarnings\"]\n"),
        ]));
        // A table brokkr cannot evaluate does not cancel one it can prove.
        assert!(live(&[doc(
            "[target.'cfg(all())']\nrustflags = [\"-Dwarnings\"]\n\
             [target.'cfg(target_has_atomic = \"128\")']\nrustflags = [\"-Cx\"]\n"
        )]));
        assert!(!live(&[doc("[build]\nrustflags = [\"-Cx\"]\n")]));
        // A merge conflict and an undecided table prove no live contribution.
        assert!(!live(&[
            doc("[build]\nrustflags = [\"-Ctarget-cpu=native\"]\n\
                 [target.'cfg(all())']\nrustflags = \"\"\n\
                 [target.'cfg(all(windows, target_has_atomic = \"128\"))']\nrustflags = [\"-Cx\"]\n"),
            doc("[target.'cfg(all())']\nrustflags = [\"-Dwarnings\"]\n"),
        ]));
        // The triple key counts like a matching cfg.
        assert!(live(&[doc(
            "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Cx\"]\n"
        )]));
    }

    #[test]
    fn lint_allows_can_use_the_final_matching_array_key() {
        let triple = "x86_64-unknown-linux-gnu";
        let env = EffectiveEnv::new(&[]);
        let files = [(
            PathBuf::from("c"),
            doc("[target.'cfg(all())']\nrustflags = [\"-Cfirst\"]\n\
             [target.'cfg(not(any()))']\nrustflags = [\"-Dwarnings\"]\n"),
        )];
        let platform = Platform::Unknown(Some(triple));
        let resolved = resolve_target_flags(FlagKind::Rustc, &files, platform, env);
        assert_eq!(resolved.flags, ["-Cfirst", "-Dwarnings"]);
        let decision = decide_config_platforms(FlagKind::Rustc, &files, &[platform], env);
        assert_eq!(decision.sink, Sink::TargetConfig);
        assert_eq!(decision.last_cfg.as_deref(), Some("cfg(not(any()))"));
    }

    #[test]
    fn unknown_cfg_does_not_hide_a_proven_live_layer() {
        let triple = "x86_64-unknown-linux-gnu";
        let env = EffectiveEnv::new(&[]);
        let files = [(
            PathBuf::from("c"),
            doc("[target.'cfg(all())']\nrustflags = [\"-Cfirst\"]\n\
             [target.'cfg(unix)']\nrustflags = [\"-Dwarnings\"]\n"),
        )];
        let platform = Platform::Unknown(Some(triple));
        let decision = decide_config_platforms(FlagKind::Rustc, &files, &[platform], env);
        assert_eq!(decision.sink, Sink::TargetConfig);
        assert!(decision.certain);
        assert_eq!(decision.last_cfg, None);
        assert_eq!(target_table_flags(&files, triple, platform, env), None);
    }

    #[test]
    fn config_snapshot_includes_cargo_documents_in_precedence_order() {
        let root = crate::test_scratch::SCRATCH
            .dir("rustflags", "cargo_config_includes")
            .canonicalize()
            .unwrap();
        let cargo_dir = root.join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config.toml"),
            "include = [\"first.toml\", \"second.toml\"]\n",
        )
        .unwrap();
        std::fs::write(cargo_dir.join("first.toml"), "[build]\nrustflags = []\n").unwrap();
        std::fs::write(cargo_dir.join("second.toml"), "[build]\nrustflags = []\n").unwrap();

        let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
        let files = read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).unwrap();
        let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(paths.first(), Some(&cargo_dir.join("config.toml")));
        assert_eq!(paths.get(1), Some(&cargo_dir.join("second.toml")));
        assert_eq!(paths.get(2), Some(&cargo_dir.join("first.toml")));
    }

    /// Cargo's probe: the legacy file when it opens, else `config.toml` when
    /// it exists, a directory at either spelling included.
    #[test]
    fn config_selection_follows_cargos_probe() {
        let both = crate::test_scratch::SCRATCH.dir("rustflags", "select_both");
        std::fs::write(both.join("config"), "").unwrap();
        std::fs::write(both.join("config.toml"), "").unwrap();
        assert_eq!(selected_config_file(&both), Some(both.join("config")));

        let modern = crate::test_scratch::SCRATCH.dir("rustflags", "select_modern");
        std::fs::write(modern.join("config.toml"), "").unwrap();
        assert_eq!(
            selected_config_file(&modern),
            Some(modern.join("config.toml"))
        );

        let neither = crate::test_scratch::SCRATCH.dir("rustflags", "select_neither");
        assert_eq!(selected_config_file(&neither), None);

        // A directory is selected and then fails to read, as cargo fails.
        let root = crate::test_scratch::SCRATCH.dir("rustflags", "select_directory");
        std::fs::create_dir_all(root.join(".cargo/config.toml")).unwrap();
        assert_eq!(
            selected_config_file(&root.join(".cargo")),
            Some(root.join(".cargo/config.toml"))
        );
        let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
        assert!(read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).is_err());
    }

    /// `[env]` merges per key across the chain: a higher table that only
    /// sets `force` keeps the lower `value`, which anchors `relative` at the
    /// file that supplied it; a string meeting a table refuses.
    #[test]
    fn config_env_merges_per_key_as_cargo_merges() {
        let root = crate::test_scratch::SCRATCH.dir("rustflags", "env_merge");
        let inner = root.join("inner");
        std::fs::create_dir_all(inner.join(".cargo")).unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[env]\nFOO = { value = \"data\", relative = true }\nBAR = \"low\"\n",
        )
        .unwrap();
        std::fs::write(
            inner.join(".cargo/config.toml"),
            "[env]\nFOO = { force = true }\nBAR = \"high\"\n",
        )
        .unwrap();
        let files =
            read_config_files_under(&inner, EffectiveEnv::new(&[("CARGO_HOME", "h")])).unwrap();
        let env = merged_config_env(&files).unwrap();
        let foo = env.iter().find(|e| e.key == "FOO").unwrap();
        assert!(foo.force);
        let physical = root.canonicalize().unwrap();
        assert_eq!(foo.value, physical.join("data").into_os_string());
        let bar = env.iter().find(|e| e.key == "BAR").unwrap();
        assert_eq!(bar.value, std::ffi::OsStr::new("high"));
        assert_eq!(env.len(), 2);

        std::fs::write(inner.join(".cargo/config.toml"), "[env]\nFOO = \"plain\"\n").unwrap();
        let files =
            read_config_files_under(&inner, EffectiveEnv::new(&[("CARGO_HOME", "h")])).unwrap();
        assert!(merged_config_env(&files).is_err());
    }

    /// A string at the key brokkr's `--config` array would merge into is
    /// refused when flags would be placed there, and a string/array mix for
    /// one rustflags key is undecided.
    #[test]
    fn a_string_destination_refuses_config_placement() {
        let files = vec![(
            PathBuf::from("/p/.cargo/config.toml"),
            doc("[build]\nrustflags = \"-Dwarnings\"\n"),
        )];
        let found = string_destination(FlagKind::Rustc, Sink::BuildConfig, &files);
        assert_eq!(found, Some(PathBuf::from("/p/.cargo/config.toml")));
        assert_eq!(
            string_destination(FlagKind::Rustc, Sink::TargetConfig, &files),
            None
        );
        let decision = SinkDecision {
            sink: Sink::BuildConfig,
            last_cfg: None,
            certain: true,
            string_destination: found,
        };
        assert!(
            decision
                .refuse_string_destination(FlagKind::Rustc, &[])
                .is_ok()
        );
        assert!(
            decision
                .refuse_string_destination(FlagKind::Rustc, &["-Aunused".into()])
                .is_err()
        );

        let mixed = vec![
            (
                PathBuf::from("/p/a/.cargo/config.toml"),
                doc("[build]\nrustflags = [\"-Dx\"]\n"),
            ),
            (
                PathBuf::from("/p/.cargo/config.toml"),
                doc("[build]\nrustflags = \"-Dy\"\n"),
            ),
        ];
        assert_eq!(
            merged_config_flags(&mixed, |d: &toml::Table| {
                d.get("build")?.as_table()?.get("rustflags").cloned()
            }),
            None
        );
    }

    /// `build.target` merges across the chain; a string/array mix is
    /// unmodelled rather than the host.
    #[test]
    fn build_target_merges_across_the_chain() {
        let root: &dyn Fn() -> Option<String> = &|| Some("x86_64-unknown-linux-gnu".to_owned());
        let none = EffectiveEnv::new(&[]);
        let arrays = vec![
            (
                PathBuf::from("/a"),
                doc("[build]\ntarget = [\"x86_64-unknown-none\"]\n"),
            ),
            (
                PathBuf::from("/b"),
                doc("[build]\ntarget = [\"wasm32-unknown-unknown\"]\n"),
            ),
        ];
        assert_eq!(
            target_triples_for_sink(root, &arrays, none),
            Some(vec![
                "wasm32-unknown-unknown".into(),
                "x86_64-unknown-none".into()
            ])
        );
        let mixed = vec![
            (
                PathBuf::from("/a"),
                doc("[build]\ntarget = \"x86_64-unknown-none\"\n"),
            ),
            (
                PathBuf::from("/b"),
                doc("[build]\ntarget = [\"wasm32-unknown-unknown\"]\n"),
            ),
        ];
        assert_eq!(target_triples_for_sink(root, &mixed, none), None);
    }

    /// `host-tuple` is Cargo's own host, asked only when an entry names it;
    /// an unanswered lookup leaves the whole list unmodelled.
    #[test]
    fn host_tuple_takes_cargos_host_or_leaves_the_list_unmodelled() {
        let none = EffectiveEnv::new(&[]);
        let files = vec![(
            PathBuf::from("/a"),
            doc("[build]\ntarget = [\"host-tuple\", \"wasm32-unknown-unknown\"]\n"),
        )];
        let asked = std::cell::Cell::new(0);
        let cargo = || {
            asked.set(asked.get() + 1);
            Some("aarch64-unknown-linux-musl".to_owned())
        };
        assert_eq!(
            target_triples_for_sink(&cargo, &files, none),
            Some(vec![
                "aarch64-unknown-linux-musl".into(),
                "wasm32-unknown-unknown".into()
            ])
        );
        assert_eq!(asked.get(), 1);
        assert_eq!(target_triples_for_sink(&|| None, &files, none), None);
        let plain = vec![(
            PathBuf::from("/a"),
            doc("[build]\ntarget = \"wasm32-unknown-unknown\"\n"),
        )];
        let never = || -> Option<String> { panic!("no host-tuple entry, no lookup") };
        assert_eq!(
            target_triples_for_sink(&never, &plain, none),
            Some(vec!["wasm32-unknown-unknown".into()])
        );
        // No target configured is the implicit host build.
        assert_eq!(target_triples_for_sink(&never, &[], none), Some(vec![]));
    }

    /// Two symlinked spellings of one file are two documents, each resolving
    /// its relative include against the directory it was reached through.
    #[cfg(unix)]
    #[test]
    fn symlinked_includes_resolve_children_against_the_reached_path() {
        let root = crate::test_scratch::SCRATCH
            .dir("rustflags", "symlinked_includes")
            .canonicalize()
            .unwrap();
        let cargo_dir = root.join(".cargo");
        let shared = root.join("shared");
        for dir in [
            &cargo_dir,
            &cargo_dir.join("a"),
            &cargo_dir.join("b"),
            &shared,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            cargo_dir.join("config.toml"),
            "include = [\"a/common.toml\", \"b/common.toml\"]\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("common.toml"),
            "include = [{ path = \"child.toml\", optional = true }]\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(shared.join("common.toml"), cargo_dir.join("a/common.toml"))
            .unwrap();
        std::os::unix::fs::symlink(shared.join("common.toml"), cargo_dir.join("b/common.toml"))
            .unwrap();
        std::fs::write(cargo_dir.join("b/child.toml"), "[build]\ntarget = \"x\"\n").unwrap();

        let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
        let files = read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).unwrap();
        // Ancestors above the scratch root may hold real configs; only the
        // scratch root's own chain is under test.
        let paths: Vec<PathBuf> = files
            .iter()
            .map(|(path, _)| path.clone())
            .filter(|path| path.starts_with(&root))
            .collect();
        assert_eq!(
            paths,
            vec![
                cargo_dir.join("config.toml"),
                cargo_dir.join("b/common.toml"),
                cargo_dir.join("b/child.toml"),
                cargo_dir.join("a/common.toml"),
            ]
        );
    }

    /// Cargo's include set is per root and never cleared: one file included
    /// twice under a root refuses, while a file reached from two roots is
    /// read once per root.
    #[test]
    fn include_repeats_refuse_within_a_root_and_repeat_across_roots() {
        let root = crate::test_scratch::SCRATCH
            .dir("rustflags", "include_repeats")
            .canonicalize()
            .unwrap();
        let inner = root.join("inner");
        std::fs::create_dir_all(inner.join(".cargo")).unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(root.join(".cargo/shared.toml"), "[build]\nrustflags = []\n").unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            "include = [\"shared.toml\"]\n",
        )
        .unwrap();
        std::fs::write(
            inner.join(".cargo/config.toml"),
            "include = [\"../../.cargo/shared.toml\"]\n",
        )
        .unwrap();
        let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
        let files = read_config_files_under(&inner, EffectiveEnv::new(&cargo_home)).unwrap();
        let shared = files
            .iter()
            .filter(|(path, _)| *path == root.join(".cargo/shared.toml"))
            .count();
        assert_eq!(shared, 2, "{files:?}");

        std::fs::write(
            root.join(".cargo/config.toml"),
            "include = [\"shared.toml\", \"./shared.toml\"]\n",
        )
        .unwrap();
        assert!(read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_encoded_rustflags_refuses_instead_of_falling_through() {
        use std::os::unix::ffi::OsStringExt;

        let env = RustflagsEnv {
            kind: FlagKind::Rustc,
            encoded: Some(std::ffi::OsString::from_vec(vec![0xff])),
            plain: Some("-D warnings".into()),
        };
        assert!(matches!(
            env.compose(&["-A unused".into()]),
            Err(crate::error::DevError::Config(message))
                if message.contains("CARGO_ENCODED_RUSTFLAGS")
        ));
    }

    #[test]
    fn program_rustflags_follow_every_matching_target_key() {
        let config = r#"
[build]
rustflags = ["-Cignored"]
[target.x86_64-unknown-linux-gnu]
rustflags = ["-Ctarget-cpu=native"]
[target.'cfg(unix)']
rustflags = ["-Clink-arg=a b", "-Ctarget-cpu=x86-64"]
"#;
        let files = [(PathBuf::from("config.toml"), config.parse().unwrap())];
        let env = crate::process::spawn::FullEnv::new();
        let env = EffectiveEnv::full(&env);
        let additions = ["-Ctarget-cpu=x86-64-v3".into(), "-Clink-arg=c d".into()];
        let host = linux_host();
        let (key, value) =
            encode_program_flags(&files, Platform::Target(&host), env, &additions).unwrap();
        assert_eq!(key, "CARGO_ENCODED_RUSTFLAGS");
        assert_eq!(
            decode_encoded_flags(&value),
            [
                "-Ctarget-cpu=native",
                "-Clink-arg=a b",
                "-Ctarget-cpu=x86-64",
                "-Ctarget-cpu=x86-64-v3",
                "-Clink-arg=c d"
            ]
        );
        let unknown = Platform::Unknown(Some(host.triple()));
        assert!(encode_program_flags(&files, unknown, env, &additions).is_err());
    }

    #[test]
    fn effective_rustflags_follow_cargos_precedence() {
        // The environment wins outright, whatever the config says.
        let files = vec![(
            PathBuf::from("/c/.cargo/config.toml"),
            toml::from_str("[build]\nrustflags = [\"-Cbuild\"]\n").unwrap(),
        )];
        let env = [("RUSTFLAGS", "-Cfrom-env  -Cmore")];
        let got =
            effective_host_rustflags(&files, "x86_64-unknown-linux-gnu", EffectiveEnv::new(&env));
        assert_eq!(got.source, "env:RUSTFLAGS");
        assert_eq!(got.flags.unwrap(), ["-Cfrom-env", "-Cmore"]);
    }

    /// The config sources over an explicit chain (highest precedence first),
    /// independent of whatever the host's own config files hold.
    #[test]
    fn config_rustflags_sources_join_and_demote() {
        let chain = |docs: &[&str]| -> Vec<(PathBuf, toml::Table)> {
            docs.iter()
                .enumerate()
                .map(|(i, d)| (PathBuf::from(format!("/c{i}")), d.parse().unwrap()))
                .collect()
        };
        let none: [(&str, &str); 0] = [];
        let env = EffectiveEnv::new(&none);
        let facts = linux_host();
        let host = Platform::Target(&facts);
        let triple = "x86_64-unknown-linux-gnu";
        // Arrays from two files join, lowest precedence first...
        let files = chain(&[
            "[build]\nrustflags = [\"-Chigh\"]\n",
            "[build]\nrustflags = [\"-Clow\"]\n",
        ]);
        assert_eq!(
            build_table_flags(&files, env),
            Some(Some(vec!["-Clow".into(), "-Chigh".into()]))
        );
        assert_eq!(target_table_flags(&files, triple, host, env), Some(None));
        // ...while a string replaces a string below it...
        let files = chain(&[
            "[build]\nrustflags = \"-Ctarget-cpu=x86-64\"\n",
            "[build]\nrustflags = \"-Ctarget-cpu=native\"\n",
        ]);
        assert_eq!(
            build_table_flags(&files, env),
            Some(Some(vec!["-Ctarget-cpu=x86-64".into()]))
        );
        // ...and a string over an array is a merge cargo refuses: undecided.
        let files = chain(&[
            "[build]\nrustflags = \"-Ctarget-cpu=x86-64\"\n",
            "[build]\nrustflags = [\"-Ctarget-cpu=native\"]\n",
        ]);
        assert_eq!(build_table_flags(&files, env), None);
        // The triple key comes first, merged across files, then the matching
        // cfg keys; a bare triple must equal the platform's.
        let files = chain(&[
            "[target.'cfg(all())']\nrustflags = [\"-Ccfg\"]\n\
             [target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctriple-high\"]\n",
            "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctriple-low\"]\n\
             [target.aarch64-unknown-linux-gnu]\nrustflags = [\"-Cother\"]\n",
        ]);
        assert_eq!(
            target_table_flags(&files, triple, host, env),
            Some(Some(vec![
                "-Ctriple-low".into(),
                "-Ctriple-high".into(),
                "-Ccfg".into()
            ]))
        );
        // An empty target result falls through to `build.rustflags`.
        let files = chain(&[
            "[target.x86_64-unknown-linux-gnu]\nrustflags = []\n[build]\nrustflags = [\"-Cbuild\"]\n",
        ]);
        assert_eq!(target_table_flags(&files, triple, host, env), Some(None));
        assert_eq!(
            build_table_flags(&files, env),
            Some(Some(vec!["-Cbuild".into()]))
        );
        // A flagged table this evaluator cannot judge is an admission, not a guess.
        let files =
            chain(&["[target.'cfg(target_has_atomic = \"128\")']\nrustflags = [\"-Cx\"]\n"]);
        assert_eq!(
            target_table_flags(&files, "x86_64-unknown-linux-gnu", host, env),
            None
        );
    }

    #[test]
    fn cfg_all_of_nothing_is_true() {
        // `cfg(all())` is the idiomatic every-target selector; it must resolve
        // confidently, since it is also the key brokkr injects into.
        assert_eq!(eval_cfg("all()"), Some(true));
    }

    #[test]
    fn cfg_any_of_nothing_is_false() {
        assert_eq!(eval_cfg("any()"), Some(false));
    }

    /// The baseline facts an x86_64 Linux compiler host reports.
    fn linux_host() -> crate::target_platform::TargetFacts {
        crate::target_platform::TargetFacts::baseline(
            "x86_64-unknown-linux-gnu",
            "debug_assertions\npanic=\"unwind\"\ntarget_abi=\"\"\ntarget_arch=\"x86_64\"\n\
             target_endian=\"little\"\ntarget_env=\"gnu\"\ntarget_family=\"unix\"\n\
             target_feature=\"sse2\"\ntarget_os=\"linux\"\ntarget_pointer_width=\"64\"\n\
             target_vendor=\"unknown\"\nunix\n",
        )
    }

    /// Evaluate a selector against [`linux_host`].
    fn eval_cfg(expr: &str) -> Option<bool> {
        eval_cfg_on(expr, Platform::Target(&linux_host()))
    }

    #[test]
    fn cfg_matches_host_os() {
        assert_eq!(eval_cfg("target_os = \"linux\""), Some(true));
        assert_eq!(
            eval_cfg("target_os = \"definitely-not-an-os\""),
            Some(false)
        );
    }

    #[test]
    fn the_host_answers_what_its_compiler_reports() {
        // Keys brokkr's own build facts never answered are the compiler's.
        assert_eq!(eval_cfg("target_abi = \"\""), Some(true));
        assert_eq!(eval_cfg("target_env = \"gnu\""), Some(true));
        assert_eq!(eval_cfg("unix"), Some(true));
        assert_eq!(eval_cfg("windows"), Some(false));
        // Rustflags can move a feature, so the flagless baseline leaves it.
        assert_eq!(eval_cfg("target_feature = \"sse2\""), None);
        // A host whose `-vV` failed decides nothing and names no table.
        let unknown = Platform::Unknown(None);
        assert_eq!(eval_cfg_on("unix", unknown), None);
        assert_eq!(eval_cfg_on("all()", unknown), Some(true));
        assert_eq!(unknown.triple(), None);
    }

    #[test]
    fn a_host_with_no_triple_never_reads_as_a_certain_target_layer() {
        let files = [(
            PathBuf::from("c"),
            doc("[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Cx\"]\n"),
        )];
        let env = EffectiveEnv::new(&[]);
        // A failed `-vV` and no `build.target`: no triples to judge.
        let observed = crate::target_platform::CompilerHost::default();
        let triples = target_triples_for_sink(&|| None, &files, env).unwrap();
        assert!(triples.is_empty());
        let decision =
            decide_config_platforms(FlagKind::Rustc, &files, &[observed.platform()], env);
        assert_eq!(decision.sink, Sink::BuildConfig);
        assert!(!decision.certain);
    }

    #[test]
    fn cfg_nested_combinators() {
        assert_eq!(
            eval_cfg("all(not(target_os = \"nope\"), any(target_os = \"linux\"))"),
            Some(true)
        );
    }

    #[test]
    fn unmodelled_cfg_is_unknown_not_false() {
        // The distinction matters: "unknown" must reach the caller so it can
        // pick the inert sink. Collapsing it to `false` would be indistinguishable
        // from a confident no-match.
        assert_eq!(eval_cfg("target_has_atomic = \"128\""), None);
        assert_eq!(eval_cfg("all(unix, target_has_atomic = \"128\")"), None);
    }

    #[test]
    fn malformed_cfg_is_unknown() {
        assert_eq!(eval_cfg("all(unix"), None);
        assert_eq!(eval_cfg("unix)"), None);
        assert_eq!(eval_cfg(""), None);
    }

    fn doc(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    /// Whether this one document makes source 3 provably live for a host
    /// whose triple is `triple` (`None`: the host triple could not be read).
    fn has_matching_target_rustflags(doc: &toml::Table, triple: Option<&str>) -> bool {
        let none: [(&str, &str); 0] = [];
        resolve_target_flags(
            FlagKind::Rustc,
            &[(PathBuf::from("c"), doc.clone())],
            Platform::Unknown(triple),
            EffectiveEnv::new(&none),
        )
        .live()
            == Some(true)
    }

    #[test]
    fn a_triple_with_no_facts_judges_only_platform_free_selectors() {
        // An ambient cross `build.target`: the host's values must not decide a
        // cfg table for it, but `cfg(all())` holds on every platform.
        let none: [(&str, &str); 0] = [];
        let env = EffectiveEnv::new(&none);
        let live = |text: &str| {
            resolve_target_flags(
                FlagKind::Rustdoc,
                &[(PathBuf::from("c"), doc(text))],
                Platform::Unknown(Some("aarch64-pc-windows-msvc")),
                env,
            )
            .live()
        };
        assert_eq!(
            live("[target.'cfg(unix)']\nrustdocflags = [\"-x\"]\n"),
            None
        );
        assert_eq!(
            live("[target.'cfg(all())']\nrustdocflags = [\"-x\"]\n"),
            Some(true)
        );
        assert_eq!(
            live("[target.aarch64-pc-windows-msvc]\nrustdocflags = [\"-x\"]\n"),
            Some(true)
        );
        // The rustc key is not the rustdoc one.
        assert_eq!(
            live("[target.'cfg(all())']\nrustflags = [\"-x\"]\n"),
            Some(false)
        );
    }

    #[test]
    fn an_empty_target_env_variable_proves_nothing() {
        // Cargo falls through to `build.<key>` when the joined target source is
        // empty, so injecting at the target layer would demote build flags.
        let triple = "x86_64-unknown-linux-gnu";
        let var = FlagKind::Rustdoc.target_env_var(triple);
        assert_eq!(var, "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTDOCFLAGS");
        let live = |value: &str| {
            let pairs = [(var.as_str(), value)];
            resolve_target_flags(
                FlagKind::Rustdoc,
                &[],
                Platform::Unknown(Some(triple)),
                EffectiveEnv::new(&pairs),
            )
            .live()
        };
        assert_eq!(live("  "), Some(false));
        assert_eq!(live("--cfg x"), Some(true));
    }

    #[test]
    fn rustdoc_env_sources_are_appended_to_by_presence() {
        // The placement the rustdoc phase's `--check` used to make on its own:
        // an env source that is set is appended to, empty or not, and the
        // encoded form outranks the plain one across override and process.
        let compose = |pairs: &[(&str, &str)], additions: &[&str]| {
            let additions: Vec<String> = additions.iter().map(|s| (*s).to_owned()).collect();
            RustflagsEnv::for_kind(FlagKind::Rustdoc, EffectiveEnv::new(pairs))
                .compose(&additions)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            compose(
                &[("RUSTDOCFLAGS", "--cfg docsrs")],
                &["-Zunstable-options", "--check"]
            ),
            (
                "RUSTDOCFLAGS".into(),
                "--cfg docsrs -Zunstable-options --check".into()
            )
        );
        assert_eq!(
            compose(&[("RUSTDOCFLAGS", "")], &["--cfg", "hooks"]),
            ("RUSTDOCFLAGS".into(), "--cfg hooks".into())
        );
        assert_eq!(
            compose(
                &[
                    ("RUSTDOCFLAGS", "-Dwarnings"),
                    ("CARGO_ENCODED_RUSTDOCFLAGS", "--cfg\u{1f}x")
                ],
                &["--check"]
            ),
            (
                "CARGO_ENCODED_RUSTDOCFLAGS".into(),
                "--cfg\u{1f}x\u{1f}--check".into()
            )
        );
        let env = RustflagsEnv::for_kind(
            FlagKind::Rustdoc,
            EffectiveEnv::new(&[("RUSTDOCFLAGS", "x")]),
        );
        assert_eq!(env_sink(false, &env), Some(Sink::Env));
    }

    #[test]
    fn encoded_flags_keep_empty_fields_when_the_value_is_nonempty() {
        let pairs = [("CARGO_ENCODED_RUSTFLAGS", "-Dwarnings\u{1f}\u{1f}-Aval")];
        let effective = effective_env_rustflags(EffectiveEnv::new(&pairs)).unwrap();
        assert_eq!(effective.source, "env:CARGO_ENCODED_RUSTFLAGS");
        assert_eq!(effective.flags.unwrap(), ["-Dwarnings", "", "-Aval"]);
    }

    #[test]
    fn an_argument_the_plain_split_would_break_moves_to_the_encoded_form() {
        let pairs = [("RUSTDOCFLAGS", " --cfg  docsrs ")];
        let got = RustflagsEnv::for_kind(FlagKind::Rustdoc, EffectiveEnv::new(&pairs))
            .compose(&["--check-cfg=cfg(mode, values(\"a\"))".into()])
            .unwrap();
        assert_eq!(
            got,
            Some((
                "CARGO_ENCODED_RUSTDOCFLAGS".into(),
                "--cfg\u{1f}docsrs\u{1f}--check-cfg=cfg(mode, values(\"a\"))".into()
            ))
        );
        assert!(survives_plain_split("--cfg=x"));
        assert!(!survives_plain_split(""));
        assert!(!survives_plain_split("a b"));
        assert!(!survives_plain_split("\tx"));
    }

    #[test]
    fn cfg_args_take_cfg_options_and_nothing_else() {
        let flags: Vec<String> = [
            "--cfg",
            "pbfhogg_test_hooks",
            "-C",
            "--cfg",
            "--check-cfg=cfg(x)",
            "-Dwarnings",
            "--cfg=madsim",
            "--check-cfg",
            "cfg(y)",
            "--cfg",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        // `-C --cfg` is `-C`'s operand, not a cfg; the trailing bare `--cfg`
        // is carried for rustdoc to reject, not dropped.
        let read = cfg_args(&[], &flags);
        assert_eq!(
            read.args,
            [
                "--cfg",
                "pbfhogg_test_hooks",
                "--check-cfg=cfg(x)",
                "--cfg=madsim",
                "--check-cfg",
                "cfg(y)",
                "--cfg",
            ]
        );
        assert!(!read.exact, "a trailing bare --cfg takes whatever follows");
        let sweep = |args: &[&str]| cfg_args(&[], &owned(args));
        assert!(sweep(&["-Ctarget-cpu=native"]).args.is_empty());
        // rustc reads `--cfg=phantom` as `-L`'s path after a `-g` cluster, and
        // reads `--` as `-L`'s path, so the cfg after it is still an option.
        assert!(sweep(&["-gL", "--cfg=phantom"]).args.is_empty());
        let visible = sweep(&["-L", "--", "--cfg=visible"]);
        assert_eq!(visible.args, ["--cfg=visible"]);
        assert!(visible.exact);
        assert!(sweep(&["--", "--cfg=after_end"]).args.is_empty());
        assert!(
            sweep(&["--remap-path-scope", "--cfg=operand"])
                .args
                .is_empty()
        );
        assert!(!sweep(&["--check-cfg"]).exact);
    }

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn cfg_args_walk_the_inherited_flags_ahead_of_the_sweep() {
        // An inherited value option takes the sweep's first token.
        let read = cfg_args(&owned(&["-L"]), &owned(&["--cfg=swallowed", "--cfg=kept"]));
        assert_eq!(read.args, ["--cfg=kept"]);
        assert!(read.exact);
        // An inherited cfg the sweep completes is not the sweep's to forward,
        // and inherited cfgs never cross.
        let read = cfg_args(
            &owned(&["--cfg=theirs", "--cfg"]),
            &owned(&["mode", "--cfg=kept"]),
        );
        assert_eq!(read.args, ["--cfg=kept"]);
    }

    #[test]
    fn response_files_and_split_tokens_make_the_reading_inexact() {
        // rustc expands `@args` first; a `-L` ending it would take the cfg.
        let read = cfg_args(&[], &owned(&["@args", "--cfg=phantom"]));
        assert_eq!(read.args, ["--cfg=phantom"]);
        assert!(!read.exact);
        // A response file may hold the only cfg: inexact with nothing selected.
        let read = cfg_args(&[], &owned(&["@/dev/null"]));
        assert!(read.args.is_empty() && !read.exact);
        assert!(!cfg_args(&owned(&["@inherited"]), &owned(&["--cfg=x"])).exact);
        assert!(!cfg_args(&[], &owned(&["-Lsomewhere\u{1f}-L", "--cfg=x"])).exact);
    }

    #[test]
    fn inherited_flags_decode_the_source_compose_appends_to() {
        let encoded = [
            ("CARGO_ENCODED_RUSTFLAGS", "-L\u{1f}a b"),
            ("RUSTFLAGS", "-x"),
        ];
        let env = RustflagsEnv::from(EffectiveEnv::new(&encoded));
        assert_eq!(env.inherited_flags().unwrap(), ["-L", "a b"]);
        let plain = [("RUSTFLAGS", " -L  a ")];
        let env = RustflagsEnv::from(EffectiveEnv::unsetting(
            &plain,
            &["CARGO_ENCODED_RUSTFLAGS"],
        ));
        assert_eq!(env.inherited_flags().unwrap(), ["-L", "a"]);
    }

    #[test]
    fn rustdoc_config_args_name_the_rustdoc_key() {
        let flags = vec!["--cfg".to_string(), "x".to_string()];
        assert_eq!(
            config_args_for(FlagKind::Rustdoc, Sink::BuildConfig, &flags),
            ["--config", "build.rustdocflags=[\"--cfg\",\"x\"]"]
        );
        assert_eq!(
            config_args_for(FlagKind::Rustdoc, Sink::TargetConfig, &flags),
            [
                "--config",
                "target.\"cfg(all())\".rustdocflags=[\"--cfg\",\"x\"]"
            ]
        );
    }

    #[test]
    fn bare_triple_matches_only_the_host() {
        let d = doc("[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctarget-cpu=native\"]\n");
        assert!(has_matching_target_rustflags(
            &d,
            Some("x86_64-unknown-linux-gnu")
        ));
        assert!(!has_matching_target_rustflags(
            &d,
            Some("aarch64-apple-darwin")
        ));
    }

    #[test]
    fn unknown_host_triple_does_not_match_a_bare_triple() {
        // Safe direction: without a host triple we cannot confirm the match, so
        // we must not claim the target layer wins.
        let d = doc("[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-x\"]\n");
        assert!(!has_matching_target_rustflags(&d, None));
    }

    #[test]
    fn target_table_without_rustflags_does_not_count() {
        // A `linker`-only table contributes no flags, so it does not make
        // source 3 win; `build.rustflags` still applies.
        let d = doc("[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n");
        assert!(!has_matching_target_rustflags(
            &d,
            Some("x86_64-unknown-linux-gnu")
        ));
    }

    #[test]
    fn empty_rustflags_array_does_not_count() {
        let d = doc("[target.\"cfg(all())\"]\nrustflags = []\n");
        assert!(!has_matching_target_rustflags(&d, Some("x")));
    }

    #[test]
    fn cfg_selector_is_evaluated() {
        let d = doc("[target.\"cfg(all())\"]\nrustflags = [\"-Dwarnings\"]\n");
        assert!(has_matching_target_rustflags(&d, Some("x")));

        let d = doc("[target.\"cfg(target_os = \\\"plan9\\\")\"]\nrustflags = [\"-x\"]\n");
        assert!(!has_matching_target_rustflags(&d, Some("x")));
    }

    #[test]
    fn no_target_section_at_all() {
        let d = doc("[build]\nrustflags = [\"-Dwarnings\"]\n");
        assert!(!has_matching_target_rustflags(&d, Some("x")));
    }

    #[test]
    fn config_args_quote_and_join() {
        let flags = vec!["-A".to_string(), "deprecated".to_string()];
        assert_eq!(
            config_args(Sink::TargetConfig, &flags),
            vec![
                "--config".to_string(),
                "target.\"cfg(all())\".rustflags=[\"-A\",\"deprecated\"]".to_string()
            ]
        );
        assert_eq!(
            config_args(Sink::BuildConfig, &flags),
            vec![
                "--config".to_string(),
                "build.rustflags=[\"-A\",\"deprecated\"]".to_string()
            ]
        );
    }

    #[test]
    fn config_args_empty_for_env_sinks_and_empty_flags() {
        let flags = vec!["-A".to_string()];
        assert!(config_args(Sink::Env, &flags).is_empty());
        assert!(config_args(Sink::EncodedEnv, &flags).is_empty());
        assert!(config_args(Sink::TargetConfig, &[]).is_empty());
    }

    #[test]
    fn quoting_escapes_a_string_terminator() {
        // Not a privilege boundary (it is the user's own brokkr.toml), but a
        // lint name with a quote in it must not be able to end the TOML string
        // and have the remainder parsed as config.
        // The quoting style is the writer's choice; what matters is that the
        // expression parses back to exactly the original string.
        for original in ["a\"b", "a\\b"] {
            let expr = format!("v = {}", super::toml_string(original));
            let parsed = expr.parse::<toml::Table>().unwrap();
            assert_eq!(parsed["v"].as_str(), Some(original), "{expr}");
        }
    }
}
