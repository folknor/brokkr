//! A `[[check]]` sweep's `target` triple, resolved against the toolchain cargo
//! will build it with.
//!
//! A target sweep passes `--target <triple>` to every cargo run, and brokkr
//! then executes the binaries itself. Doing that honestly needs facts about
//! the triple that only the toolchain has: which `cfg` it sets (for cargo's
//! `[target.'cfg(...)']` runner and rustflags tables), where its runtime
//! libraries live (for the loader path), and that cargo runs its doctests at
//! all. [`TargetFacts`] checks the cfg report. A tested lane's [`SweepTarget`]
//! also checks the toolchain and resolves the libdir.
//! Every host-triple and cfg question goes through [`CargoProbe`], which
//! applies wrappers and cargo config `[env]` and sends only the version
//! query and the stdin `--print=cfg` shape (with `--target` for a requested
//! target) Cargo itself sends: the compiler host cargo's host tables are
//! matched against ([`CompilerHost`]: runner keys, rustflags placement,
//! launch runner selection), crit's compiler stamp, `{host_arch}`, a sweep
//! target's cfg, the host-difference note and deps' projection. Only the
//! libdir probes call the selected rustc directly ([`SweepTarget::resolve`]
//! has why), and the doctest version gate asks `cargo --version`.
//!
//! Cargo discovers target facts with one combined query that includes
//! filenames and sysroot, and it is not a drop-in for these probes: it
//! carries the build's rustflags and compile kind, and a `--sysroot` in
//! rustflags would defeat a flagless check. A probe failure stays
//! [`DevError`] text: callers choose different policies for missing facts
//! (drop them, refuse the lane, narrate), but none branches on the kind of
//! failure, so a probe error type would enforce nothing; interruption keeps
//! its own variant.
//!
//! The cfg facts are deliberately partial. Only names the triple alone fixes
//! are decided ([`DECIDED_KEYS`], `unix`, `windows`); anything flags can move
//! (`target_feature`, `panic`, `debug_assertions`, a custom `--cfg`) is left
//! undecided, which callers treat in the loud direction: an undecided runner
//! table refuses, an undecided rustflags table falls back with a notice. A
//! sweep's own `--cfg` stays undecided too, though Cargo matches selectors
//! with it set: reading it as set would predict facts Cargo filters and
//! decodes on its own terms, and a wrong prediction there is destructive
//! (`place_sweep_rustdocflags` in `build_purpose::environment` has the
//! reasoning).

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::output;
use crate::rustflags::{ConfigEnvEntry, EffectiveEnv};

brokkr_policy::declare! {
    pub(crate) TARGET_PLATFORM_POLICIES in "src/target_platform.rs" {
        /// The first cargo that runs doctests for a `--target` other than the host
        /// unconditionally (`doctest-xcompile`, stabilized in 1.89). Older ones skip
        /// them silently, which a doctest obligation must not pass for.
        const MIN_CARGO_MINOR: Count(u64) = 89;
        "Minimum Cargo minor version for cross-target doctests";
    }
}

/// `cfg` keys whose values the target triple alone decides.
const DECIDED_KEYS: [&str; 8] = [
    "target_arch",
    "target_os",
    "target_family",
    "target_env",
    "target_vendor",
    "target_abi",
    "target_pointer_width",
    "target_endian",
];

/// Bare `cfg` names the target triple alone decides.
const DECIDED_FLAGS: [&str; 2] = ["unix", "windows"];

/// What `rustc --print cfg --target <triple>` reported, restricted to what
/// it decides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TargetCfg {
    values: BTreeMap<String, BTreeSet<String>>,
    flags: BTreeSet<String>,
    /// The report came with the build's own rustflags, so it decides every
    /// key and flag, `target_feature` included, not only what the triple
    /// alone decides ([`TargetFacts::host`]).
    complete: bool,
}

impl TargetCfg {
    /// Parse `rustc --print cfg` output: `name` or `key="value"` per line.
    pub(crate) fn parse(text: &str) -> Self {
        let mut out = Self::default();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match line.split_once('=') {
                Some((key, value)) => {
                    let value = value.trim().trim_matches('"');
                    out.values
                        .entry(key.trim().to_owned())
                        .or_default()
                        .insert(value.to_owned());
                }
                None => {
                    out.flags.insert(line.to_owned());
                }
            }
        }
        out
    }

    fn parse_report(text: &str) -> Result<Self, DevError> {
        // A report line is a bare name or `name="value"`, as rustc prints
        // them. Anything else (a wrapper's banner, a warning on stdout) is
        // not a cfg, and reading it as a flag name would invent one. Names
        // are Rust identifiers, so a Unicode `--cfg` is a valid line.
        let ident = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if let Some(line) = text.lines().map(str::trim).find(|line| {
            !line.is_empty()
                && !match line.split_once('=') {
                    Some((key, value)) => {
                        ident(key)
                            && value.len() >= 2
                            && value.starts_with('"')
                            && value.ends_with('"')
                    }
                    None => ident(line),
                }
        }) {
            return Err(DevError::Build(format!(
                "`rustc --print cfg` reported a line that is not a cfg: {line:?}"
            )));
        }
        let cfg = Self::parse(text);
        // Every target reports an architecture. Optional cfgs can be absent
        // from a valid report, so their absence still means no match.
        if !cfg
            .values
            .get("target_arch")
            .is_some_and(|values| values.iter().any(|arch| !arch.is_empty()))
        {
            return Err(DevError::Build(
                "`rustc --print cfg` did not report a target architecture".into(),
            ));
        }
        Ok(cfg)
    }

    /// Whether `key = "value"` holds, or `None` when the triple does not
    /// decide `key`.
    pub(crate) fn key_matches(&self, key: &str, value: &str) -> Option<bool> {
        (self.complete || DECIDED_KEYS.contains(&key))
            .then(|| self.values.get(key).is_some_and(|v| v.contains(value)))
    }

    /// Whether bare `name` holds, or `None` when the triple does not decide it.
    pub(crate) fn flag(&self, name: &str) -> Option<bool> {
        (self.complete || DECIDED_FLAGS.contains(&name)).then(|| self.flags.contains(name))
    }
}

/// The placeholder a configured `target` may open with: the architecture
/// component of the compiler host triple (`rustc -vV`'s `host:` line), so one
/// entry names the host's own member of a target family
/// (`"{host_arch}-unknown-linux-musl"`).
pub(crate) const HOST_ARCH: &str = "{host_arch}";

/// Cargo's target placeholder for the host Cargo itself was built for.
pub(crate) const HOST_TUPLE: &str = "host-tuple";

/// The host Cargo expands [`HOST_TUPLE`] to: `cargo -vV`'s host, from the
/// `cargo` brokkr launches in `root` under `env`. Cargo `[env]` is not
/// applied: it reaches the processes Cargo spawns, never Cargo itself.
pub(crate) fn cargo_host(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<String, DevError> {
    let refs: Vec<(&str, &OsStr)> = env
        .pairs()
        .iter()
        .map(|&(k, v)| (k, OsStr::new(v)))
        .collect();
    crate::cargo::rustc::cargo_host(console, root, &refs, env.full_env())
}

/// A sweep's `target` as configured: a literal triple, or one opening with
/// [`HOST_ARCH`]. Config load validates the spelling only, since what a
/// template names depends on the host; planning turns it into the concrete
/// triple ([`TargetSpec::resolve`]), and nothing past planning sees a
/// template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSpec(String);

impl TargetSpec {
    /// Parse a configured `target`: a bare triple (ASCII alphanumerics, `-`,
    /// `_`, `.`; not a `.json` spec), optionally with its architecture
    /// component replaced by [`HOST_ARCH`].
    pub(crate) fn parse(spelling: &str) -> Option<Self> {
        let bare = |s: &str| {
            !s.is_empty()
                && !s.ends_with(".json")
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        let valid = match spelling.strip_prefix(HOST_ARCH) {
            Some(rest) => rest.strip_prefix('-').is_some_and(bare),
            None => bare(spelling),
        };
        valid.then(|| Self(spelling.to_owned()))
    }

    /// A spelling config load already validated with [`TargetSpec::parse`],
    /// kept verbatim: re-judging it here could only turn a load-time refusal
    /// into a silent host build.
    pub(crate) fn validated(spelling: &str) -> Self {
        Self(spelling.to_owned())
    }

    /// The spelling as configured.
    pub(crate) fn configured(&self) -> &str {
        &self.0
    }

    /// The concrete triple: a literal is itself; a template takes the
    /// architecture of the host triple of the compiler chain cargo would run
    /// in `root` under `env`, wrappers and Cargo `[env]` included (so a
    /// sweep's `RUSTC` or wrapper decides it, as it decides the build). The
    /// spelling `host-tuple` is Cargo's own placeholder, which Cargo expands
    /// to the host it was built for, so it resolves to `cargo -vV`'s host.
    pub(crate) fn resolve(
        &self,
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Result<String, DevError> {
        if self.0 == HOST_TUPLE {
            return cargo_host(console, root, env);
        }
        let Some(rest) = self.0.strip_prefix(HOST_ARCH) else {
            return Ok(self.0.clone());
        };
        let host = CargoProbe::for_files(console, root, env, files)?.host_triple(console)?;
        let arch = host.split('-').next().unwrap_or_default();
        Ok(format!("{arch}{rest}"))
    }

    /// Whether resolving this spelling asks the host.
    pub(crate) fn is_template(&self) -> bool {
        self.0.starts_with(HOST_ARCH) || self.0 == HOST_TUPLE
    }
}

/// The explicit child environment after applying an already merged Cargo
/// `[env]` layer. An empty or non-UTF-8 inherited value counts as present.
/// For a complete base the caller applies these pairs to that base. Otherwise
/// the child inherits brokkr's environment. The last pair for a key wins.
pub(crate) fn cargo_config_env(
    env: EffectiveEnv<'_>,
    config_env: &[ConfigEnvEntry],
) -> Vec<(String, OsString)> {
    let mut pairs: Vec<_> = env
        .pairs()
        .iter()
        .map(|&(key, value)| (key.to_owned(), OsString::from(value)))
        .collect();
    pairs.extend(
        config_env_overrides(env, config_env).map(|entry| (entry.key.clone(), entry.value.clone())),
    );
    pairs
}

fn config_env_overrides<'a>(
    env: EffectiveEnv<'a>,
    config_env: &'a [ConfigEnvEntry],
) -> impl Iterator<Item = &'a ConfigEnvEntry> {
    config_env
        .iter()
        .filter(move |entry| entry.force || !env.contains(&entry.key))
}

fn routed_wrappers(
    root: &Path,
    env: EffectiveEnv<'_>,
    files: &[(PathBuf, toml::Table)],
    config_env: &[ConfigEnvEntry],
) -> Result<Vec<RoutedWrapper>, DevError> {
    let mut routes = Vec::new();
    for kind in WrapperKind::ALL {
        if let Some(WrapperSelection::Enabled { value, source }) = kind.select(env, files)? {
            routes.push(RoutedWrapper::route(
                kind,
                value,
                source,
                root,
                env,
                Ok(config_env),
            ));
        }
    }
    Ok(routes)
}

fn check_routed_wrappers(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
    config_env: &[ConfigEnvEntry],
    routes: &[RoutedWrapper],
) {
    if routes.is_empty() {
        return;
    }
    let mut full = env
        .full_env()
        .cloned()
        .unwrap_or_else(crate::process::spawn::FullEnv::inherited);
    full.extend(
        cargo_config_env(env, config_env)
            .into_iter()
            .map(|(k, v)| (k.into(), v)),
    );
    for route in routes {
        crate::guard::check_routed(console, route, root, &full);
    }
}

/// Check the guards Cargo would route through, without building the compiler
/// chain: [`CargoProbe`] asks rustup for its cargo, and this must not.
/// Cargo remains responsible for diagnosing unreadable configuration.
pub(crate) fn check_cargo_guards(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<(), DevError> {
    let files = crate::rustflags::read_config_files_under(root, env)?;
    let config_env = crate::rustflags::merged_config_env(&files)?;
    let routes = routed_wrappers(root, env, &files, &config_env)?;
    check_routed_wrappers(console, root, env, &config_env, &routes);
    Ok(())
}

/// Validate Cargo's environment and keep the advisory guard check when
/// skipping a compiler observation. As in `CompilerHost::observe`, a chain
/// selection failure only prevents the probe.
pub(crate) fn check_probe_guards(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
    files: &[(PathBuf, toml::Table)],
) -> Result<(), DevError> {
    let config_env = crate::rustflags::merged_config_env(files)?;
    if let Ok(routes) = routed_wrappers(root, env, files, &config_env)
        && compiler(root, env, files).is_ok()
    {
        check_routed_wrappers(console, root, env, &config_env, &routes);
    }
    Ok(())
}

/// The compiler chain for launch probes: the selected rustc behind the
/// configured rustc wrapper (outer) and workspace wrapper (inner), with cargo
/// config `[env]` applied (a forced entry overrides, a plain one fills a
/// hole), in the build root. A wrapper may supply the compiler or add flags,
/// so a direct `rustc` can answer differently from the one cargo runs.
pub(crate) struct CargoProbe {
    root: PathBuf,
    chain: Vec<OsString>,
    env: Vec<(String, OsString)>,
    full_env: Option<crate::process::spawn::FullEnv>,
    /// [`cargo_program`] under the probe's environment, for the `-vV` query.
    cargo: OsString,
}

impl CargoProbe {
    pub(crate) fn new(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
        config_env: &[ConfigEnvEntry],
    ) -> Result<Self, DevError> {
        let routes = routed_wrappers(root, env, files, config_env)?;
        Self::from_routes(console, root, env, files, config_env, &routes)
    }

    /// [`CargoProbe::new`] over wrappers the caller already routed from the
    /// same `files` and `config_env`, so a reported lookup is the one checked.
    pub(crate) fn from_routes(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
        config_env: &[ConfigEnvEntry],
        routes: &[RoutedWrapper],
    ) -> Result<Self, DevError> {
        let mut chain: Vec<OsString> = routes.iter().map(|r| r.word.clone()).collect();
        chain.push(compiler(root, env, files)?);
        let pairs = cargo_config_env(env, config_env);
        let full_env = env.full_env().cloned().map(|mut full| {
            full.extend(pairs.iter().map(|(k, v)| (k.as_str().into(), v.clone())));
            full
        });
        check_routed_wrappers(console, root, env, config_env, routes);
        Ok(Self {
            root: root.to_path_buf(),
            chain,
            env: pairs,
            full_env,
            cargo: cargo_program(console, root, env),
        })
    }

    /// The chain's stdout for a cfg query `args`, or an error naming the
    /// command. Every caller sends a subset of Cargo's target-info query, so
    /// the child loses `RUSTC_LOG` after `[env]`, as Cargo's does: a wrapper
    /// that reads it sees what it sees under Cargo.
    fn run(&self, console: &ConsoleSession, args: &[&str]) -> Result<String, DevError> {
        let Some((program, prefix)) = self.chain.split_first() else {
            return Err(DevError::Internal("empty compiler chain".into()));
        };
        let mut all: Vec<&OsStr> = prefix.iter().map(OsString::as_os_str).collect();
        all.extend(args.iter().map(OsStr::new));
        let refs: Vec<_> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .collect();
        let captured = crate::cargo::rustc::capture_unsetting(
            console,
            &self.root,
            program,
            &all,
            &refs,
            self.full_env.as_ref(),
            &["RUSTC_LOG"],
        )?;
        check_probe_status(program, &all, &captured)?;
        Ok(String::from_utf8_lossy(&captured.stdout).into_owned())
    }

    /// Baseline cfg facts for the implicit host: Cargo's stdin shape with no
    /// `--target` and no rustflags.
    fn host_cfg(&self, console: &ConsoleSession) -> Result<TargetCfg, DevError> {
        TargetCfg::parse_report(&self.run(console, &["-", "--crate-name", "___", "--print=cfg"])?)
    }

    /// Baseline cfg facts for an explicit `--target`, as Cargo asks for a
    /// requested target: the same stdin shape with `--target`. A triple
    /// equal to the host's is still asked as a target, since a wrapper may
    /// answer differently once it sees `--target`.
    fn target_cfg(&self, console: &ConsoleSession, triple: &str) -> Result<TargetCfg, DevError> {
        TargetCfg::parse_report(&self.run(
            console,
            &[
                "-",
                "--crate-name",
                "___",
                "--print=cfg",
                "--target",
                triple,
            ],
        )?)
    }

    /// Baseline facts for `triple`: the implicit host's when `explicit` is
    /// false (no `--target`, as Cargo builds without one), else the
    /// requested target's.
    pub(crate) fn facts(
        &self,
        console: &ConsoleSession,
        triple: &str,
        explicit: bool,
    ) -> Result<TargetFacts, DevError> {
        let cfg = if explicit {
            self.target_cfg(console, triple)?
        } else {
            self.host_cfg(console)?
        };
        Ok(TargetFacts {
            triple: triple.to_owned(),
            cfg,
        })
    }

    /// [`CargoProbe::new`] with the `[env]` of `files` themselves.
    pub(crate) fn for_files(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Result<Self, DevError> {
        let config_env = crate::rustflags::merged_config_env(files)?;
        Self::new(console, root, env, files, &config_env)
    }

    /// The host triple the chain reports. Cargo's own `-vV` query sets
    /// `CARGO` after cargo config `[env]`, and only that query does: its
    /// target-info query leaves a forced `[env] CARGO` in place. So the
    /// override is added here, not in [`CargoProbe::new`].
    pub(crate) fn host_triple(&self, console: &ConsoleSession) -> Result<String, DevError> {
        Ok(self.version(console)?.host)
    }

    /// The chain's whole `-vV` report, under the environment described at
    /// [`CargoProbe::host_triple`].
    pub(crate) fn version(
        &self,
        console: &ConsoleSession,
    ) -> Result<crate::cargo::rustc::RustcInfo, DevError> {
        let cargo = &self.cargo;
        let mut pairs: Vec<(&str, &OsStr)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_os_str()))
            .filter(|(k, _)| *k != "CARGO")
            .collect();
        pairs.push(("CARGO", cargo.as_os_str()));
        if self.full_env.is_none()
            && let Some(refs) = pairs
                .iter()
                .map(|&(k, v)| v.to_str().map(|v| (k, v)))
                .collect::<Option<Vec<_>>>()
        {
            return Ok((*crate::cargo::rustc::load_chain(
                console,
                &self.root,
                &self.chain,
                &refs,
            )?)
            .clone());
        }
        let full_env = self.full_env.clone().map(|mut full| {
            full.extend([("CARGO".into(), cargo.clone())]);
            full
        });
        crate::cargo::rustc::query_chain(&self.chain, |program, args| {
            crate::cargo::rustc::capture(
                console,
                &self.root,
                program,
                args,
                &pairs,
                full_env.as_ref(),
            )
        })
    }
}

/// The compiler host Cargo builds for, observed once for one decision
/// through the chain Cargo runs ([`CargoProbe`]): the triple from its `-vV`
/// and the baseline cfg facts from its `--print cfg`. The two are kept apart,
/// so a working `-vV` still names the bare `[target.<triple>]` table when the
/// cfg probe fails.
///
/// The facts are baseline: the probe carries no rustflags, so only what the
/// triple decides is answered. A rustflags `--cfg` that adds a built-in value
/// (permitted under `-Aexplicit_builtin_cfgs_in_flags`) is not seen, and
/// Cargo's own cfg loop over cfg-selected rustflags is not reproduced.
#[derive(Debug, Clone, Default)]
pub(crate) struct CompilerHost {
    triple: Option<String>,
    facts: Option<TargetFacts>,
}

impl CompilerHost {
    /// Observe the host for a Cargo launch in `root`. Any failure, the chain
    /// selection included, leaves the part it blocks unknown.
    pub(crate) fn observe(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Self {
        let Some((probe, triple)) = Self::probe_triple(console, root, env, files) else {
            return Self::default();
        };
        // Cargo's own query shape, so a wrapper sees arguments Cargo sends.
        let facts = probe.host_cfg(console).ok().map(|cfg| TargetFacts {
            triple: triple.clone(),
            cfg,
        });
        Self {
            triple: Some(triple),
            facts,
        }
    }

    /// The triple alone, for a caller that matches no cfg selector.
    pub(crate) fn observe_triple(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Option<String> {
        Self::probe_triple(console, root, env, files).map(|(_, triple)| triple)
    }

    fn probe_triple(
        console: &ConsoleSession,
        root: &Path,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Option<(CargoProbe, String)> {
        let probe = CargoProbe::for_files(console, root, env, files).ok()?;
        let triple = probe.host_triple(console).ok()?;
        Some((probe, triple))
    }

    pub(crate) fn triple(&self) -> Option<&str> {
        self.triple.as_deref()
    }

    /// The platform host selectors are matched against.
    pub(crate) fn platform(&self) -> crate::rustflags::Platform<'_> {
        match &self.facts {
            Some(facts) => crate::rustflags::Platform::Target(facts),
            None => crate::rustflags::Platform::Unknown(self.triple.as_deref()),
        }
    }
}

/// The cfg keys on which a target's binaries and the compiler host's are
/// compared for [`differing_host`].
const EXECUTION_KEYS: [&str; 4] = [
    "target_os",
    "target_arch",
    "target_pointer_width",
    "target_endian",
];

/// The compiler host triple, when `triple`'s cfg facts differ from the
/// compiler host's on any of [`EXECUTION_KEYS`]; `None` when they agree or a
/// query failed.
///
/// A statement of difference, never a verdict on executability. Agreement
/// does not prove a binary of the triple runs here, and difference does not
/// prove it cannot: the compiler may itself run under emulation, and the
/// kernel's binfmt_misc handlers can accept or reject individual files of one
/// triple. Only executing the lane's own binaries decides, so brokkr refuses
/// nothing on this answer and does not probe before building.
pub(crate) fn differing_host(
    console: &ConsoleSession,
    root: &Path,
    triple: &str,
    env: EffectiveEnv<'_>,
    files: &[(PathBuf, toml::Table)],
) -> Option<String> {
    // One chain, as Cargo sees it: the implicit host and the requested
    // target asked the way Cargo asks for each kind.
    let probe = CargoProbe::for_files(console, root, env, files).ok()?;
    let host = probe.host_cfg(console).ok()?;
    let target = probe.target_cfg(console, triple).ok()?;
    let differs = EXECUTION_KEYS
        .iter()
        .any(|key| host.values.get(*key) != target.values.get(*key));
    if !differs {
        return None;
    }
    probe.host_triple(console).ok()
}

/// A triple with the cfg facts the compiler cargo would use reports for it:
/// what matching cargo's `[target.*]` tables needs, and nothing more.
///
/// Reading them checks that the probe reports an architecture. `rustc
/// --print cfg --target` answers for a built-in triple whether or not its
/// standard library is installed. rustc reports a missing library where a
/// crate needs one.
/// The rustdoc phase holds these alone: it runs no doctest and links no
/// binary, so the test lanes' preflight ([`SweepTarget::resolve`]) has nothing
/// to protect there, which is how a `[[lint_sweep]]` keeps having none.
#[derive(Debug, Clone)]
pub(crate) struct TargetFacts {
    triple: String,
    cfg: TargetCfg,
}

impl TargetFacts {
    /// The baseline cfg of `--target <triple>` from the compiler chain cargo
    /// would run in `root` under `env`: wrappers and Cargo `[env]` applied,
    /// in Cargo's stdin query shape ([`CargoProbe::target_cfg`]), since Cargo
    /// matches a target's `[target.'cfg()']` tables against that chain's
    /// answer. A wrapper that switches compilers only on the full
    /// target-info battery (`--print=file-names` and the rest) answers this
    /// subset from another compiler; the host probe takes the same risk.
    pub(crate) fn query(
        console: &ConsoleSession,
        root: &Path,
        triple: &str,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Result<Self, DevError> {
        let cfg = CargoProbe::for_files(console, root, env, files)?.target_cfg(console, triple)?;
        Ok(Self {
            triple: triple.to_owned(),
            cfg,
        })
    }

    pub(crate) fn triple(&self) -> &str {
        &self.triple
    }

    pub(crate) fn cfg(&self) -> &TargetCfg {
        &self.cfg
    }

    /// The host `triple` with the cfg set cargo matches a host build's
    /// `[target.'cfg()']` tables against, probed as cargo probes it (see
    /// [`CargoProbe`]): `- --crate-name ___ --print=cfg` with the build's
    /// effective `rustflags`, since flags such as `-C target-cpu` change
    /// `target_feature`. Cargo then drops `proc_macro`.
    pub(crate) fn host(
        console: &ConsoleSession,
        probe: &CargoProbe,
        triple: &str,
        rustflags: &[String],
    ) -> Result<Self, DevError> {
        let mut args = vec!["-", "--crate-name", "___", "--print=cfg"];
        args.extend(rustflags.iter().map(String::as_str));
        let mut cfg = TargetCfg::parse_report(&probe.run(console, &args)?)?;
        cfg.flags.remove("proc_macro");
        cfg.complete = true;
        Ok(Self {
            triple: triple.to_owned(),
            cfg,
        })
    }

    /// Baseline facts (what the triple decides) from a triple and `rustc
    /// --print cfg` text, for tests.
    #[cfg(test)]
    pub(crate) fn baseline(triple: &str, cfg: &str) -> Self {
        Self {
            triple: triple.to_owned(),
            cfg: TargetCfg::parse(cfg),
        }
    }

    /// Complete host facts from a triple and `rustc --print cfg` text, for
    /// tests.
    #[cfg(test)]
    pub(crate) fn from_parts(triple: &str, cfg: &str) -> Self {
        let mut cfg = TargetCfg::parse(cfg);
        cfg.complete = true;
        Self {
            triple: triple.to_owned(),
            cfg,
        }
    }
}

/// A tested target lane's triple, through the preflight its lanes need: the
/// toolchain holds the triple's standard library, its cargo runs a cross
/// target's doctests, and where the triple's runtime libraries live. Only
/// [`SweepTarget::resolve`] makes one, so holding one means the lane passed.
#[derive(Debug, Clone)]
pub(crate) struct SweepTarget {
    facts: TargetFacts,
    /// `rustc --print target-libdir --target <triple>`: the runtime libraries
    /// a binary built for the triple loads from.
    libdir: PathBuf,
}

impl SweepTarget {
    /// Resolve `triple` against the toolchain cargo would use for a build in
    /// `root` under `env`, refusing a toolchain that cannot build or test it.
    pub(crate) fn resolve(
        console: &ConsoleSession,
        root: &Path,
        triple: &str,
        env: EffectiveEnv<'_>,
        files: &[(PathBuf, toml::Table)],
    ) -> Result<Self, DevError> {
        require_cargo_version(console, root, env)?;
        let rustc = compiler(root, env, files)?;
        // The directory rustc itself names for the triple's libraries, not
        // one derived from the sysroot: a toolchain can lay them out under
        // `lib64` or a relative libdir. rustc names it whether or not the
        // standard library is installed, so its absence is the signal; any
        // other failure to inspect it is reported as itself.
        //
        // Asked of the selected rustc directly, unlike the cfg facts below,
        // which come through the chain. Cargo never sends a standalone
        // `--print target-libdir` (it derives library paths from the
        // `--print=sysroot` of its combined query), so routing this through
        // wrappers would refuse a wrapper that builds fine today, and the
        // derived path misses those layouts. So a wrapper that switches
        // toolchains can make this directory, and this install check, describe
        // another toolchain than the one Cargo builds with.
        let libdir = probe_path(
            console,
            root,
            env,
            &rustc,
            &["--print", "target-libdir", "--target", triple],
        )?;
        let libdir = if libdir.is_relative() {
            root.join(libdir)
        } else {
            libdir
        };
        match std::fs::metadata(&libdir) {
            Ok(meta) if meta.is_dir() => {}
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(DevError::Config(format!(
                    "cannot inspect the `{triple}` library directory {}: {error}",
                    output::path(&libdir)
                )));
            }
            _ => {
                return Err(DevError::Config(format!(
                    "target `{triple}` is not installed for this toolchain: {} does not exist \
                     (`rustup target add {triple}`)",
                    output::path(&libdir)
                )));
            }
        }
        let facts = TargetFacts::query(console, root, triple, env, files)?;
        Ok(Self { facts, libdir })
    }

    pub(crate) fn triple(&self) -> &str {
        self.facts.triple()
    }

    pub(crate) fn facts(&self) -> &TargetFacts {
        &self.facts
    }

    pub(crate) fn libdir(&self) -> &Path {
        &self.libdir
    }
}

/// The host libdir from the selected compiler's direct `--print` query.
/// A proc-macro's test harness links `libstd` dynamically and needs this
/// directory on its loader path. Direct for the reason at
/// [`SweepTarget::resolve`], with the same limit: a toolchain-switching
/// wrapper can make it name another toolchain's directory.
///
/// This reads the chain fresh, for a caller at its own build boundary:
/// nextest's build platforms are probed after a lane's support builds, which
/// can run scripts that edit Cargo config, and stay paired with the graph
/// and harnesses of that shape build. Handing such a caller an earlier read
/// would pair its harnesses with a compiler selected before they were built.
pub(crate) fn host_libdir(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<PathBuf, DevError> {
    let files = crate::rustflags::read_config_files_under(root, env)?;
    host_libdir_for(console, root, env, &files)
}

/// [`host_libdir`] over a chain the caller already read, so a launch that
/// takes its `[env]` and runner from that read gets the loader path of the
/// compiler the same read selects.
pub(crate) fn host_libdir_for(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
    files: &[(PathBuf, toml::Table)],
) -> Result<PathBuf, DevError> {
    let rustc = compiler(root, env, files)?;
    probe_path(console, root, env, &rustc, &["--print", "target-libdir"])
}

/// Cargo's general and workspace wrapper settings, in invocation order.
#[derive(Clone, Copy)]
pub(crate) enum WrapperKind {
    General,
    Workspace,
}

impl WrapperKind {
    pub(crate) const ALL: [Self; 2] = [Self::General, Self::Workspace];

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::General => "rustc-wrapper",
            Self::Workspace => "rustc-workspace-wrapper",
        }
    }

    /// Resolve one wrapper from the launch environment and the config files
    /// in decreasing precedence. Cargo decodes `build` before consulting
    /// the direct wrapper override, so a malformed setting errors (see
    /// [`build_setting`]) instead of falling through to the environment.
    pub(crate) fn select<'a>(
        self,
        env: EffectiveEnv<'_>,
        files: &'a [(PathBuf, toml::Table)],
    ) -> Result<Option<WrapperSelection<'a>>, DevError> {
        let (direct, config_env) = match self {
            Self::General => ("RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"),
            Self::Workspace => (
                "RUSTC_WORKSPACE_WRAPPER",
                "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            ),
        };
        let configured = build_setting(files, env, self.key(), config_env)?;
        let setting = tool_env(env, direct)
            .map(|value| (value, ToolSource::Environment(direct)))
            .or(configured);
        Ok(setting.map(|(value, source)| {
            if value.is_empty() {
                WrapperSelection::Disabled(source)
            } else {
                WrapperSelection::Enabled { value, source }
            }
        }))
    }
}

/// The explicit settings. `None` from [`WrapperKind::select`] means absent.
pub(crate) enum WrapperSelection<'a> {
    Disabled(ToolSource<'a>),
    Enabled {
        value: OsString,
        source: ToolSource<'a>,
    },
}

/// An enabled wrapper as the chain spawns it: the selected value anchored by
/// its source ([`ToolSource::program`]), where that came from, and the
/// first candidate executable for it (a regular executable file; the
/// kernel's own search can pass one whose interpreter is missing). The
/// lookup is made once here,
/// so `brokkr guard` status prints and the guard check classifies the same
/// file. Static: an outer wrapper that changes the cwd, PATH or the inner
/// word can run something else.
pub(crate) struct RoutedWrapper {
    pub(crate) word: OsString,
    pub(crate) source: String,
    pub(crate) executable: Result<PathBuf, String>,
}

impl RoutedWrapper {
    /// Route `value` from `source` for a Cargo launch in `root` under `env`
    /// and the decoded cargo config `[env]` (`Err` when it failed to decode,
    /// which leaves a bare name's PATH unknown). PATH is the last `[env]`
    /// entry Cargo applies, else the launch environment's own.
    pub(crate) fn route(
        kind: WrapperKind,
        value: OsString,
        source: ToolSource<'_>,
        root: &Path,
        env: EffectiveEnv<'_>,
        config_env: Result<&[ConfigEnvEntry], &str>,
    ) -> Self {
        let word = source.program(root, value);
        let executable = match word.to_str() {
            None => Err(format!(
                "{} is not UTF-8, so it cannot be looked up",
                word.to_string_lossy()
            )),
            Some(name) if name.contains('/') => {
                crate::process::spawn::lookup_executable(name, root, None)
            }
            Some(name) => match config_env {
                Err(why) => Err(format!(
                    "{name} cannot be looked up: cargo config [env] is unreadable: {why}"
                )),
                Ok(config_env) => {
                    let path = config_env_overrides(env, config_env)
                        .filter(|entry| entry.key == "PATH")
                        .last()
                        .map(|entry| entry.value.clone())
                        .or_else(|| env.get_os("PATH"));
                    crate::process::spawn::lookup_executable(name, root, path.as_deref())
                }
            },
        };
        Self {
            word,
            source: source.description(kind.key()),
            executable,
        }
    }
}

/// The definition a compiler or wrapper setting came from, which also
/// anchors a relative path: an environment variable anchors at the cwd, a
/// config file at its `.cargo` directory's parent.
#[derive(Clone, Copy)]
pub(crate) enum ToolSource<'a> {
    Environment(&'static str),
    Config(&'a Path),
    /// A non-UTF-8 config-env variable: Cargo takes the text from the file
    /// and the definition, so the cwd anchor, from the variable.
    ConfigText {
        env: &'static str,
        file: &'a Path,
    },
}

impl ToolSource<'_> {
    pub(crate) fn description(self, key: &str) -> String {
        match self {
            Self::Environment(name) => name.to_owned(),
            Self::Config(path) => format!("build.{key} in {}", output::path(path)),
            Self::ConfigText { env, file } => format!(
                "build.{key} in {}, anchored by the non-UTF-8 {env}",
                output::path(file)
            ),
        }
    }

    pub(crate) fn program(self, root: &Path, value: OsString) -> OsString {
        match self {
            // Cargo's direct tool environment overrides also treat a
            // backslash as a path delimiter on Unix.
            Self::Environment(name)
                if (name == "RUSTC" || name.starts_with("RUSTC_"))
                    && value.as_bytes().contains(&b'\\') =>
            {
                root.join(value).into_os_string()
            }
            Self::Environment(_) | Self::ConfigText { .. } => absolute_if_path(root, value),
            Self::Config(path) => {
                let anchor = path.parent().and_then(Path::parent).unwrap_or(root);
                absolute_if_path(anchor, value)
            }
        }
    }
}

/// The cargo executable brokkr runs in `project_root` under `env`, for the
/// `CARGO` a child of that cargo sees.
///
/// brokkr spawns the literal `cargo` from PATH - the sweep's PATH when its
/// `env` sets one. Cargo exports its own resolved executable, so that cargo is
/// what this names: the PATH hit itself, unless the hit is the rustup proxy
/// (the same file as the `rustup` beside it), in which case it is resolved the
/// way the proxy resolves it - from the project root, under `env`, so a
/// toolchain file or a `RUSTUP_TOOLCHAIN` the build saw is the one named. An
/// inherited `CARGO` is not trusted: it names whatever cargo launched brokkr,
/// which is not the one brokkr runs. Without a Cargo launch record the PATH
/// hit (or bare `cargo`) is the fallback.
///
/// An estimate, not an observation: a PATH script can exec another cargo, a
/// proxy symlink without a sibling `rustup` escapes the inode check, and a
/// caller whose cargo launch applies more environment than `env` (such as
/// `[cargo_env]`) can name a different file. Wrappers may also select a
/// different executable internally.
pub(crate) fn cargo_program(
    console: &ConsoleSession,
    project_root: &Path,
    env: EffectiveEnv<'_>,
) -> OsString {
    let path_var = env.get_os("PATH");
    // A candidate probe: the first executable `cargo`, a relative entry
    // taken against where cargo is launched (`project_root`), and the result
    // made absolute - a harness runs from its package directory, where a
    // relative `CARGO` would name another file or none.
    let Ok(hit) =
        crate::process::spawn::lookup_executable("cargo", project_root, path_var.as_deref())
    else {
        return "cargo".into();
    };
    // The rustup proven to be the proxy is the one asked - not whichever
    // `rustup` PATH happens to reach first.
    let rustup = hit.with_file_name("rustup");
    if is_rustup_proxy(&hit)
        && let Ok(resolved) = probe_path(
            console,
            project_root,
            env,
            rustup.as_os_str(),
            &["which", "cargo"],
        )
    {
        return resolved.into_os_string();
    }
    hit.into_os_string()
}

/// The toolchain rustup selects in `project_root`, as `RUSTUP_TOOLCHAIN`
/// takes it: a name, or the path of a toolchain given by path. `None` when the
/// `cargo` on PATH is not known to be the rustup proxy: a cargo without rustup
/// heeds no selection, and a script that runs rustup's can't be told from one.
///
/// Asked for by identity, not taken from where `rustup which cargo` points: a
/// toolchain without a cargo borrows another's.
pub(crate) fn active_rustup_toolchain(
    console: &ConsoleSession,
    project_root: &Path,
    env: &[(&str, &str)],
    deadline: std::time::Duration,
) -> Result<Option<String>, DevError> {
    let path_var = EffectiveEnv::new(env).get_os("PATH");
    let Some(rustup) =
        crate::process::spawn::lookup_executable("cargo", project_root, path_var.as_deref())
            .ok()
            .and_then(|hit| rustup_behind(&hit))
    else {
        return Ok(None);
    };
    let captured = output::child::run_captured_in_group(
        console,
        &rustup,
        &["show", "active-toolchain"],
        project_root,
        env,
        deadline,
    )?;
    captured.check_success("rustup show active-toolchain")?;
    let text = String::from_utf8_lossy(&captured.stdout);
    toolchain_name(&text)
        .map(|name| Some(name.to_owned()))
        .ok_or_else(|| {
            DevError::Build(format!(
                "`rustup show active-toolchain` named no toolchain: {:?}",
                text.trim()
            ))
        })
}

/// The first line of `rustup show active-toolchain`, less the reason in
/// parentheses. A name has no space, so the first one ends it. A toolchain
/// given by path can hold anything, and only a toolchain file gives one.
fn toolchain_name(report: &str) -> Option<&str> {
    let line = report.lines().next()?.trim();
    let reason = if line.starts_with('/') {
        " (overridden by '"
    } else {
        " ("
    };
    let name = line.split_once(reason).map_or(line, |(name, _)| name);
    (!name.is_empty()).then_some(name)
}

/// The rustup that `cargo` is a proxy of. A link to the proxy from another
/// directory has no `rustup` beside it, but the file it reaches does.
fn rustup_behind(cargo: &Path) -> Option<PathBuf> {
    [Some(cargo.to_owned()), cargo.canonicalize().ok()]
        .into_iter()
        .flatten()
        .find(|cargo| is_rustup_proxy(cargo))
        .map(|cargo| cargo.with_file_name("rustup"))
}

/// Whether `cargo` is rustup's proxy: the same file (device and inode, through
/// any symlink) as the `rustup` in its directory. rustup installs its proxies
/// as hard links to itself.
pub(crate) fn is_rustup_proxy(cargo: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(rustup) = cargo.parent().map(|d| d.join("rustup")) else {
        return false;
    };
    match (std::fs::metadata(cargo), std::fs::metadata(rustup)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// The compiler in Cargo's precedence order. A present empty `RUSTC` or
/// `CARGO_BUILD_RUSTC` wins as an empty program, as in Cargo, so a probe
/// fails to spawn it where Cargo would, rather than describing another
/// compiler. Cargo decodes `build` before consulting either override, so a
/// malformed `build.rustc` errors here even under one, rather than the
/// probe describing a compiler no Cargo invocation runs.
fn compiler(
    root: &Path,
    env: EffectiveEnv<'_>,
    files: &[(PathBuf, toml::Table)],
) -> Result<OsString, DevError> {
    let configured = build_setting(files, env, "rustc", "CARGO_BUILD_RUSTC")?;
    // Cargo decodes the wrapper fields in the same `[build]` pass, before it
    // runs the compiler, so their failure refuses a direct probe too.
    for kind in WrapperKind::ALL {
        kind.select(env, files)?;
    }
    let setting = tool_env(env, "RUSTC")
        .map(|value| (value, ToolSource::Environment("RUSTC")))
        .or(configured);
    Ok(setting.map_or_else(
        || "rustc".into(),
        |(value, source)| source.program(root, value),
    ))
}

/// The `build.KEY` string Cargo's typed reader decodes: the config files
/// in decreasing precedence, then the config-env layer `env_key`
/// (`CARGO_BUILD_KEY`), with the definition that anchors it. The one
/// decoder of `build` for the compiler and both wrappers; the direct
/// overrides (`RUSTC`, `RUSTC_WRAPPER`, ...) are the caller's.
///
/// - A `build` that is not a table errors in any file: against another
///   file's table the merge fails, and alone it fails `[build]` decoding.
/// - A holder of KEY that is an array, a table, a float or a datetime errors
///   wherever it sits: Cargo refuses the last two when it reads TOML and
///   refuses merging the first two with a scalar, and an all-array or
///   all-table merge still fails to decode as a string.
/// - A string, integer or boolean may be shadowed by a nearer holder, as
///   Cargo lets scalars switch type, and the nearest must be a string. The
///   file check comes first, so the environment cannot rescue it.
/// - A present `env_key` wins, empty included. Cargo finds the field by the
///   variable's presence but reads its text only as UTF-8: a non-UTF-8 value
///   takes the file string as its text while keeping the environment as the
///   definition, so the cwd anchors it, and errors as a missing key with no
///   file string.
///
/// Deliberately not modelled: Cargo's decoding of every other `build` key
/// and its refusal of floats and datetimes anywhere in a file. brokkr reads
/// neither, so neither changes a selection, and the conversion grammar and
/// the files Cargo includes differ across supported Cargo versions, so a
/// parity check would refuse configs some of them accept. Also left out: a
/// field Cargo discovers through a longer variable sharing the prefix
/// (`CARGO_BUILD_RUSTC_EXTRA` alone makes `build.rustc` a missing key).
fn build_setting<'a>(
    files: &'a [(PathBuf, toml::Table)],
    env: EffectiveEnv<'_>,
    key: &str,
    env_key: &'static str,
) -> Result<Option<(OsString, ToolSource<'a>)>, DevError> {
    let file = build_file_setting(files, key)?;
    let Some(value) = env.get_os(env_key) else {
        return Ok(file.map(|(value, path)| (value.into(), ToolSource::Config(path))));
    };
    if value.to_str().is_some() {
        return Ok(Some((value, ToolSource::Environment(env_key))));
    }
    let (text, path) = file.ok_or_else(|| {
        DevError::Config(format!(
            "{env_key} is not UTF-8 and no config file sets build.{key}, so Cargo reports a missing key"
        ))
    })?;
    Ok(Some((
        text.into(),
        ToolSource::ConfigText {
            env: env_key,
            file: path,
        },
    )))
}

/// The file layer of [`build_setting`]: the winning string and its file.
fn build_file_setting<'a>(
    files: &'a [(PathBuf, toml::Table)],
    key: &str,
) -> Result<Option<(&'a str, &'a Path)>, DevError> {
    let mut winner: Option<(&'a toml::Value, &'a Path)> = None;
    for (path, doc) in files {
        let Some(build) = doc.get("build") else {
            continue;
        };
        let build = build.as_table().ok_or_else(|| {
            DevError::Config(format!("build in {} must be a table", output::path(path)))
        })?;
        let Some(value) = build.get(key) else {
            continue;
        };
        let shadowable = matches!(
            value,
            toml::Value::String(_) | toml::Value::Integer(_) | toml::Value::Boolean(_)
        );
        if !shadowable || winner.is_none() {
            if !value.is_str() {
                return Err(DevError::Config(format!(
                    "build.{key} in {} must be a string",
                    output::path(path)
                )));
            }
            winner.get_or_insert((value, path.as_path()));
        }
    }
    Ok(winner.and_then(|(value, path)| Some((value.as_str()?, path))))
}

/// Cargo's tool selector ignores an environment value it cannot read as
/// text. Mirror that fallback so the probe describes the tool Cargo runs.
/// A path resolved from a config file can acquire native bytes from its
/// anchor after that text boundary.
fn tool_env(env: EffectiveEnv<'_>, key: &str) -> Option<OsString> {
    env.get_os(key).filter(|value| value.to_str().is_some())
}

/// Anchor a path at its origin and leave a bare program name for PATH lookup.
fn absolute_if_path(root: &Path, value: OsString) -> OsString {
    if value.as_bytes().contains(&b'/') {
        root.join(value).into_os_string()
    } else {
        value
    }
}

fn probe(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
    program: &OsStr,
    args: &[&str],
) -> Result<String, DevError> {
    Ok(String::from_utf8_lossy(&probe_bytes(console, root, env, program, args)?).into_owned())
}

/// Read a Unix path report, preserving the spelling supplied by the tool.
pub(crate) fn probe_path(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
    program: &OsStr,
    args: &[&str],
) -> Result<PathBuf, DevError> {
    let stdout = probe_bytes(console, root, env, program, args)?;
    // Unix tools terminate the report with LF. Retain whitespace in paths
    // with a nonblank spelling, including when the path contains native bytes.
    let path = stdout.strip_suffix(b"\n").unwrap_or(&stdout);
    if std::str::from_utf8(path).is_ok_and(|text| text.trim().is_empty()) {
        return Err(DevError::Build(format!(
            "`{} {}` did not report a path",
            program.to_string_lossy(),
            args.join(" ")
        )));
    }
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn probe_bytes(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
    program: &OsStr,
    args: &[&str],
) -> Result<Vec<u8>, DevError> {
    let args: Vec<_> = args.iter().map(OsStr::new).collect();
    let pairs: Vec<_> = env
        .pairs()
        .iter()
        .map(|&(k, v)| (k, OsStr::new(v)))
        .collect();
    let captured =
        crate::cargo::rustc::capture(console, root, program, &args, &pairs, env.full_env())?;
    check_probe_status(program, &args, &captured)?;
    Ok(captured.stdout)
}

fn check_probe_status(
    program: &OsStr,
    args: &[&OsStr],
    captured: &output::CapturedOutput,
) -> Result<(), DevError> {
    if !captured.success() {
        let stderr = String::from_utf8_lossy(&captured.stderr);
        // A silent failure still says how it ended.
        let why = match (stderr.trim(), captured.code()) {
            ("", Some(code)) => format!("exited with status {code} and no output"),
            ("", None) => "ended without an exit status (killed by a signal) and no output".into(),
            (text, _) => text.to_owned(),
        };
        return Err(DevError::Build(format!(
            "`{} {}` failed: {why}",
            program.to_string_lossy(),
            args.join(OsStr::new(" ")).to_string_lossy(),
        )));
    }
    Ok(())
}

/// Refuse a cargo older than [`MIN_CARGO_MINOR`]: it would build a target
/// sweep's doctests and then not run them.
fn require_cargo_version(
    console: &ConsoleSession,
    root: &Path,
    env: EffectiveEnv<'_>,
) -> Result<(), DevError> {
    let text = probe(console, root, env, OsStr::new("cargo"), &["--version"])?;
    match cargo_version(&text) {
        Some((major, minor)) if major > 1 || minor >= MIN_CARGO_MINOR => Ok(()),
        Some(_) => Err(DevError::Config(format!(
            "{} does not run doctests for a `--target` other than the host; a `[[check]] target` \
             sweep needs cargo 1.{MIN_CARGO_MINOR} or newer",
            text.trim()
        ))),
        None => Err(DevError::Config(format!(
            "cannot read the cargo version from `{}`",
            text.trim()
        ))),
    }
}

/// The major and minor version of `cargo <major>.<minor>.<patch> ...`. A
/// major past 1 is newer than every 1.x floor.
fn cargo_version(text: &str) -> Option<(u64, u64)> {
    let version = text.split_whitespace().nth(1)?;
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    (major >= 1).then_some((major, minor))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn active_toolchain_probe_times_out_even_with_partial_output() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Duration;

        let root = crate::test_scratch::SCRATCH.dir("target_platform", "slow_rustup");
        let rustup = root.join("rustup");
        std::fs::write(&rustup, "#!/bin/sh\necho stable\nexec /bin/sleep 10\n").unwrap();
        std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::hard_link(&rustup, root.join("cargo")).unwrap();
        let error = active_rustup_toolchain(
            &ConsoleSession::new(),
            &root,
            &[("PATH", root.to_str().unwrap())],
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(error.to_string().contains("deadline"), "{error}");
    }

    #[test]
    fn an_active_toolchain_is_read_without_its_reason() {
        for (report, name) in [
            ("stable-x (default)\n", Some("stable-x")),
            (
                "stable-x\nactive because: it's the default\n",
                Some("stable-x"),
            ),
            (
                "nightly-x (directory override for '/w (old)')\n",
                Some("nightly-x"),
            ),
            (
                "/opt/Rust (local)/dev (overridden by '/w/rust-toolchain.toml')\n",
                Some("/opt/Rust (local)/dev"),
            ),
            ("\n", None),
            ("", None),
        ] {
            assert_eq!(toolchain_name(report), name, "{report:?}");
        }
    }

    #[test]
    fn a_link_to_the_proxy_leads_to_its_rustup() {
        let dir = crate::test_scratch::SCRATCH.dir("target_platform", "rustup_behind");
        let (home, links) = (dir.join("home"), dir.join("links"));
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&links).unwrap();
        std::fs::write(home.join("rustup"), "").unwrap();
        std::fs::hard_link(home.join("rustup"), home.join("cargo")).unwrap();
        std::os::unix::fs::symlink(home.join("cargo"), links.join("cargo")).unwrap();
        for cargo in [home.join("cargo"), links.join("cargo")] {
            let rustup = rustup_behind(&cargo).unwrap();
            assert_eq!(
                rustup.canonicalize().unwrap(),
                home.join("rustup").canonicalize().unwrap()
            );
        }
        std::fs::write(links.join("native"), "").unwrap();
        assert_eq!(rustup_behind(&links.join("native")), None);
    }

    #[test]
    fn cfg_decides_only_what_the_triple_fixes() {
        let cfg = TargetCfg::parse(
            "debug_assertions\npanic=\"unwind\"\ntarget_arch=\"x86_64\"\ntarget_env=\"musl\"\ntarget_family=\"unix\"\ntarget_feature=\"sse2\"\ntarget_os=\"linux\"\nunix\n",
        );
        assert_eq!(cfg.key_matches("target_env", "musl"), Some(true));
        assert_eq!(cfg.key_matches("target_env", "gnu"), Some(false));
        assert_eq!(cfg.key_matches("target_family", "unix"), Some(true));
        // A decided key rustc did not print matches nothing.
        assert_eq!(cfg.key_matches("target_abi", "eabi"), Some(false));
        // Flags can move these, so they stay undecided.
        assert_eq!(cfg.key_matches("target_feature", "sse2"), None);
        assert_eq!(cfg.key_matches("panic", "unwind"), None);
        assert_eq!(cfg.flag("unix"), Some(true));
        assert_eq!(cfg.flag("windows"), Some(false));
        assert_eq!(cfg.flag("debug_assertions"), None);
        assert_eq!(cfg.flag("madsim"), None);
    }

    #[test]
    fn target_spec_is_a_bare_triple_or_one_opening_with_host_arch() {
        for ok in [
            "x86_64-unknown-linux-musl",
            "riscv64gc-unknown-linux-gnu",
            "{host_arch}-unknown-linux-musl",
        ] {
            assert_eq!(TargetSpec::parse(ok).unwrap().configured(), ok);
        }
        assert!(
            !TargetSpec::parse("x86_64-unknown-linux-musl")
                .unwrap()
                .is_template()
        );
        assert!(
            TargetSpec::parse("{host_arch}-unknown-linux-musl")
                .unwrap()
                .is_template()
        );
        for bad in [
            "",
            "x86_64 linux",
            "my-target.json",
            "{host_arch}",
            "{host_arch}-",
            "{host_arch}unknown-linux-musl",
            "x86_64-{host_arch}",
            "{arch}-unknown-linux-musl",
            "{host_arch}-{host_arch}",
        ] {
            assert!(TargetSpec::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_literal_target_resolves_to_itself_without_asking_the_host() {
        let console = &crate::output::ConsoleSession::new();
        // No compiler exists at this root; a literal never runs one.
        let spec = TargetSpec::parse("x86_64-unknown-linux-musl").unwrap();
        let env = EffectiveEnv::new(&[("RUSTC", "/nonexistent/rustc")]);
        assert_eq!(
            spec.resolve(console, Path::new("/nonexistent"), env, &[])
                .unwrap(),
            "x86_64-unknown-linux-musl"
        );
    }

    // The difference is judged on the four execution keys only, and a
    // compiler that cannot answer leaves it unsaid rather than failing.
    #[cfg(unix)]
    #[test]
    fn differing_host_compares_the_execution_keys_only() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt;
        let root = crate::test_scratch::SCRATCH.dir("target_platform", "differing_host");
        let rustc = root.join("fake-rustc");
        std::fs::write(
            &rustc,
            "#!/bin/sh\n\
             case \"$*\" in\n\
             -v*) printf 'release: 1.99.0\\nhost: x86_64-unknown-linux-gnu\\n' ;;\n\
             '--print cfg') printf 'target_arch=\"x86_64\"\\ntarget_os=\"linux\"\\ntarget_env=\"gnu\"\\ntarget_pointer_width=\"64\"\\ntarget_endian=\"little\"\\n' ;;\n\
             *aarch64*) printf 'target_arch=\"aarch64\"\\ntarget_os=\"linux\"\\ntarget_env=\"musl\"\\ntarget_pointer_width=\"64\"\\ntarget_endian=\"little\"\\n' ;;\n\
             *) printf 'target_arch=\"x86_64\"\\ntarget_os=\"linux\"\\ntarget_env=\"musl\"\\ntarget_pointer_width=\"64\"\\ntarget_endian=\"little\"\\n' ;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rustc = rustc.display().to_string();
        let env = [("RUSTC", rustc.as_str())];
        let env = EffectiveEnv::new(&env);
        // Only target_env differs: no line.
        assert_eq!(
            differing_host(console, &root, "x86_64-unknown-linux-musl", env, &[]),
            None
        );
        assert_eq!(
            differing_host(console, &root, "aarch64-unknown-linux-musl", env, &[]).as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        let missing = root.join("missing-rustc").display().to_string();
        let missing = [("RUSTC", missing.as_str())];
        assert_eq!(
            differing_host(
                console,
                &root,
                "aarch64-unknown-linux-musl",
                EffectiveEnv::new(&missing),
                &[]
            ),
            None
        );
    }

    // A triple whose standard library is not installed still has its cfg
    // facts read; only a tested lane's preflight refuses it, by the libdir
    // rustc names (here under `lib64`) being absent.
    #[cfg(unix)]
    #[test]
    fn target_facts_refuse_nothing_the_preflight_refuses() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt;
        let root = crate::test_scratch::SCRATCH.dir("target_platform", "facts_without_std");
        let sysroot = root.join("sysroot");
        std::fs::create_dir_all(&sysroot).unwrap();
        let rustc = root.join("fake-rustc");
        std::fs::write(
            &rustc,
            format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                 '--print target-libdir --target '*) printf '%s\\n' '{}/lib64/rustlib/x/lib' ;;\n\
                 *) printf 'target_arch=\"riscv64\"\\ntarget_os=\"linux\"\\nunix\\n' ;;\n\
                 esac\n",
                sysroot.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rustc = rustc.display().to_string();
        let env = [("RUSTC", rustc.as_str())];
        let env = EffectiveEnv::new(&env);
        let triple = "riscv64gc-unknown-linux-gnu";
        let facts = TargetFacts::query(console, &root, triple, env, &[]).unwrap();
        assert_eq!(facts.triple(), triple);
        assert_eq!(
            facts.cfg().key_matches("target_arch", "riscv64"),
            Some(true)
        );
        assert_eq!(facts.cfg().flag("unix"), Some(true));
        let refused = SweepTarget::resolve(console, &root, triple, env, &[]).unwrap_err();
        assert!(
            refused.to_string().contains("is not installed"),
            "{refused}"
        );
    }

    /// A wrapper that answers for another compiler moves every answer Cargo
    /// would take from it: the `{host_arch}` template, a target's cfg and
    /// the host-difference note, while the direct libdir query still asks the
    /// selected rustc.
    #[test]
    fn a_wrapper_that_changes_the_answer_changes_every_cfg_and_host_answer() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt;
        let root = crate::test_scratch::SCRATCH.dir("target_platform", "wrapper_answers");
        let script = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let rustc = script(
            "fake-rustc",
            "case \"$*\" in\n\
             *V*) printf 'release: 1.99.0\\nhost: x86_64-unknown-linux-gnu\\n' ;;\n\
             *) printf 'target_arch=\"x86_64\"\\ntarget_os=\"linux\"\\ntarget_pointer_width=\"64\"\\ntarget_endian=\"little\"\\nunix\\n' ;;\n\
             esac\n",
        );
        // The wrapper drops the compiler word and answers as an aarch64
        // toolchain; a `--target` query reports riscv64.
        let wrapper = script(
            "answering-wrapper",
            "shift\n\
             case \"$*\" in\n\
             *V*) printf 'release: 1.99.0\\nhost: aarch64-unknown-linux-gnu\\n' ;;\n\
             *--target*) printf 'target_arch=\"riscv64\"\\ntarget_os=\"linux\"\\ntarget_pointer_width=\"64\"\\ntarget_endian=\"little\"\\nunix\\n' ;;\n\
             *) printf 'target_arch=\"aarch64\"\\ntarget_os=\"linux\"\\ntarget_pointer_width=\"64\"\\ntarget_endian=\"little\"\\nunix\\n' ;;\n\
             esac\n",
        );
        let pairs = [
            ("RUSTC", rustc.as_str()),
            ("RUSTC_WRAPPER", wrapper.as_str()),
        ];
        let env = EffectiveEnv::new(&pairs);
        let spec = TargetSpec::parse("{host_arch}-unknown-linux-musl").unwrap();
        assert_eq!(
            spec.resolve(console, &root, env, &[]).unwrap(),
            "aarch64-unknown-linux-musl"
        );
        let facts =
            TargetFacts::query(console, &root, "riscv64gc-unknown-linux-gnu", env, &[]).unwrap();
        assert_eq!(
            facts.cfg().key_matches("target_arch", "riscv64"),
            Some(true)
        );
        assert_eq!(
            differing_host(console, &root, "riscv64gc-unknown-linux-gnu", env, &[]).as_deref(),
            Some("aarch64-unknown-linux-gnu")
        );
        let host = CompilerHost::observe(console, &root, env, &[]);
        assert_eq!(host.triple(), Some("aarch64-unknown-linux-gnu"));
    }

    #[test]
    fn cargo_minor_reads_release_and_nightly_spellings() {
        assert_eq!(
            cargo_version("cargo 1.89.0 (abc 2025-06-01)\n"),
            Some((1, 89))
        );
        assert_eq!(
            cargo_version("cargo 1.101.0-nightly (e9bbadf68 2026-10-12)"),
            Some((1, 101))
        );
        assert_eq!(cargo_version("cargo 2.0.0"), Some((2, 0)));
        assert_eq!(cargo_version("cargo 0.9.0"), None);
        assert_eq!(cargo_version("garbage"), None);
    }

    fn config_files(docs: &[(&str, &str)]) -> Vec<(PathBuf, toml::Table)> {
        docs.iter()
            .map(|(path, text)| (PathBuf::from(path), text.parse().unwrap()))
            .collect()
    }

    #[test]
    fn build_settings_error_where_cargo_config_merge_or_decode_does() {
        let near = "/w/.cargo/config.toml";
        let far = "/home/u/.cargo/config.toml";
        let pick = |docs: &[(&str, &str)], key: &str| {
            let files = config_files(docs);
            build_file_setting(&files, key)
                .map(|found| found.map(|(value, path)| (value.to_owned(), path.to_path_buf())))
                .map_err(|e| e.to_string())
        };
        let refused = |docs: &[(&str, &str)], key: &str, needle: &str| {
            let error = pick(docs, key).unwrap_err();
            assert!(error.contains(needle), "{error}");
        };
        // Nearest string wins; a farther scalar of another type is shadowed.
        assert_eq!(
            pick(
                &[(near, "build.rustc = \"a\""), (far, "build.rustc = false")],
                "rustc"
            ),
            Ok(Some(("a".into(), PathBuf::from(near))))
        );
        assert_eq!(
            pick(
                &[(near, "build.rustc = \"a\""), (far, "build.rustc = 3")],
                "rustc"
            ),
            Ok(Some(("a".into(), PathBuf::from(near))))
        );
        // A file without the key or without build contributes nothing.
        assert_eq!(
            pick(
                &[(near, "[build]\njobs = 2"), (far, "build.rustc = \"b\"")],
                "rustc"
            ),
            Ok(Some(("b".into(), PathBuf::from(far))))
        );
        assert_eq!(pick(&[(near, "x = 1")], "rustc"), Ok(None));
        // The winning scalar must be a string.
        refused(
            &[(near, "build.rustc = 3"), (far, "build.rustc = \"b\"")],
            "rustc",
            "build.rustc in",
        );
        // An array, table, float or datetime holder errors even when farther.
        for bad in [
            "build.rustc = [\"r\"]",
            "build.rustc = { a = 1 }",
            "build.rustc = 1.5",
            "build.rustc = 1979-05-27",
        ] {
            refused(
                &[(near, "build.rustc = \"a\""), (far, bad)],
                "rustc",
                "must be a string",
            );
        }
        // A non-table build errors in any file, for every key.
        for key in ["rustc", "rustc-wrapper"] {
            refused(
                &[(near, "build.rustc = \"a\""), (far, "build = 1")],
                key,
                "must be a table",
            );
        }
    }

    #[test]
    fn compiler_decodes_build_before_the_environment_override() {
        let files = config_files(&[("/w/.cargo/config.toml", "build.rustc = false")]);
        for key in ["RUSTC", "CARGO_BUILD_RUSTC"] {
            let env = [(key, "my-rustc")];
            assert!(compiler(Path::new("/w"), EffectiveEnv::new(&env), &files).is_err());
            assert!(
                WrapperKind::General
                    .select(
                        EffectiveEnv::new(&env),
                        &config_files(&[("/w/.cargo/config.toml", "build = \"x\"")])
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn compiler_follows_cargo_precedence() {
        let compiler = |root: &Path, env: EffectiveEnv<'_>, files: &[(PathBuf, toml::Table)]| {
            compiler(root, env, files).unwrap()
        };
        let root = Path::new("/w");
        let config: toml::Table = "[build]\nrustc = \"tools/rustc\"\n".parse().unwrap();
        let files = vec![(PathBuf::from("/w/.cargo/config.toml"), config)];
        assert_eq!(
            compiler(root, EffectiveEnv::new(&[("RUSTC", "my-rustc")]), &files),
            OsStr::new("my-rustc")
        );
        assert_eq!(
            compiler(
                root,
                EffectiveEnv::new(&[("RUSTC", ""), ("CARGO_BUILD_RUSTC", "bin/rc")]),
                &files
            ),
            OsStr::new("")
        );
        // A present empty value wins over every lower setting, as in Cargo.
        assert_eq!(
            compiler(
                root,
                EffectiveEnv::new(&[("CARGO_BUILD_RUSTC", "")]),
                &files
            ),
            OsStr::new("")
        );
        assert_eq!(
            compiler(
                root,
                EffectiveEnv::new(&[("CARGO_BUILD_RUSTC", "bin/rc")]),
                &files
            ),
            OsStr::new("/w/bin/rc")
        );
        // The config path is anchored at the directory holding `.cargo`.
        assert_eq!(
            compiler(root, EffectiveEnv::new(&[]), &files),
            OsStr::new("/w/tools/rustc")
        );
        // A direct RUSTC with a backslash is cwd-anchored, as Cargo treats
        // it as a path on Unix.
        assert_eq!(
            compiler(root, EffectiveEnv::new(&[("RUSTC", "bin\\rc")]), &files),
            OsStr::new("/w/bin\\rc")
        );
    }

    #[test]
    fn a_non_utf8_config_env_takes_the_file_text_and_the_cwd_anchor() {
        use std::os::unix::ffi::OsStringExt;
        let root = Path::new("/w/member");
        let with = |vars: &[(&str, OsString)]| -> crate::process::spawn::FullEnv {
            vars.iter()
                .map(|(name, value)| (OsString::from(*name), value.clone()))
                .collect()
        };
        let bad = OsString::from_vec(vec![0xff]);
        let files = config_files(&[("/w/.cargo/config.toml", "build.rustc = \"tools/rustc\"")]);
        let env = with(&[("CARGO_BUILD_RUSTC", bad.clone())]);
        assert_eq!(
            compiler(root, EffectiveEnv::full(&env), &files).unwrap(),
            OsStr::new("/w/member/tools/rustc")
        );
        // No file string: Cargo reports a missing key, even under RUSTC.
        let env = with(&[
            ("CARGO_BUILD_RUSTC", bad.clone()),
            ("RUSTC", "my-rustc".into()),
        ]);
        assert!(compiler(root, EffectiveEnv::full(&env), &[]).is_err());
        // A non-UTF-8 direct override is ignored.
        let env = with(&[("RUSTC", bad.clone())]);
        assert_eq!(
            compiler(root, EffectiveEnv::full(&env), &files).unwrap(),
            OsStr::new("/w/tools/rustc")
        );
        // The wrapper's config-env layer follows the same rule.
        let files = config_files(&[("/w/.cargo/config.toml", "build.rustc-wrapper = \"w\"")]);
        let env = with(&[("CARGO_BUILD_RUSTC_WRAPPER", bad.clone())]);
        let Some(WrapperSelection::Enabled { value, source }) = WrapperKind::General
            .select(EffectiveEnv::full(&env), &files)
            .unwrap()
        else {
            panic!("the wrapper is selected");
        };
        assert_eq!(value, OsStr::new("w"));
        assert_eq!(
            source.description("rustc-wrapper"),
            "build.rustc-wrapper in /w/.cargo/config.toml, anchored by the non-UTF-8 CARGO_BUILD_RUSTC_WRAPPER"
        );
        // A wrapper field Cargo cannot decode refuses the compiler probe.
        let env = with(&[
            ("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", bad),
            ("RUSTC", "my-rustc".into()),
        ]);
        assert!(compiler(root, EffectiveEnv::full(&env), &[]).is_err());
    }
}
