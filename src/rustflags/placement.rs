//! Selection of a non-destructive flag destination and rendering of Cargo arguments.

use super::*;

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
    let triples = match configured_targets(console, build_root, files, cargo_env) {
        Ok(triples) => triples,
        Err(error) => {
            if let TargetError::Host(error) = error {
                console.warn(&format!(
                    "cannot resolve host-tuple for {} placement, falling back to build.{}: {error}",
                    kind.key(),
                    kind.key()
                ));
            }
            return SinkDecision {
                sink: Sink::BuildConfig,
                last_cfg: None,
                certain: false,
                string_destination: None,
            };
        }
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
    if allow_flags.is_empty() {
        // No destination is reported or written. Keep the guard warning
        // where placement would have queried the compiler itself.
        if target.is_none()
            && env_sink(sweep_sets_rustflags, &RustflagsEnv::from(cargo_env)).is_none()
        {
            let read;
            let files = match chain {
                Some(chain) => chain.files().ok(),
                None => {
                    read = read_config_files_under(build_root, cargo_env).ok();
                    read.as_deref()
                }
            };
            if let Some(files) = files {
                drop(crate::target_platform::check_probe_guards(
                    console, build_root, cargo_env, files,
                ));
            }
        }
        return Ok(LintAllowPlumbing {
            env_flags: &[],
            config_args: Vec::new(),
            config_key: None,
            certain: true,
        });
    }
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
            (&[][..], args, Some(key))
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

#[cfg(test)]
mod tests;
