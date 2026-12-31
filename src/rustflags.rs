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
//! earlier skip cfg-table `rustdocflags`; see [`placement`] for the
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

mod chain;
mod launch;
mod placement;
mod targets;

use crate::output::ConsoleSession;
pub(crate) use chain::*;
pub(crate) use launch::*;
pub(crate) use placement::{lint_allow_plumbing, place, plumbing};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
pub(crate) use targets::*;

use brokkr_cargo_flags::{self as cargo_flags, decode_encoded_flags, decode_plain_flags};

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
    /// target/config view as [`placement`].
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
            Ok(files) => match configured_targets(console, build_root, &files, env) {
                Ok(mut triples) => {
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
                Err(TargetError::Host(error)) => notes.push(format!(
                    "cannot resolve host-tuple for rustflags sources: {error}"
                )),
                Err(TargetError::Unmodelled) => notes.push(
                    "Cargo config's build.target could not be modelled for rustflags sources"
                        .into(),
                ),
            },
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
    let triples = configured_targets(console, root, &files, env).map_err(|error| match error {
        TargetError::Host(error) => error,
        TargetError::Unmodelled => unknown_program_flags(),
    })?;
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

fn target_rustflags_env_var(triple: &str) -> String {
    FlagKind::Rustc.target_env_var(triple)
}

#[cfg(test)]
mod tests;
