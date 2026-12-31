//! Loading, composing and validating `brokkr.toml`.
//!
//! Composition (`compose`, with the user-wide layer as its child) folds every
//! layer into one table before any section is decoded. Each section family
//! then has one owning module under `config_parts/`, holding its types, its
//! decoder and validators, and its tests; `keys` owns the top-level key
//! grammar that decides which keys are sections and which are hostnames.
//! This module assembles `DevConfig` from them in a fixed order, which is
//! also the order in which a config with several invalid sections reports.
//!
//! This stays a module of the `brokkr` package, not a workspace crate: its
//! validators reach `check_cmd`, `profile`, `bench`, `datasets`, `textlint`
//! and `cargo_env`, so a crate boundary would fence nothing. No sibling
//! project depends on it; they track the config contract by fixture.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::project::Project;

#[path = "config_parts/bench.rs"]
pub mod bench;
#[path = "config_parts/bench_annotations.rs"]
pub mod bench_annotations;
#[path = "config_parts/check.rs"]
pub mod check;
#[path = "config_parts/command_words.rs"]
mod command_words;
pub(crate) use command_words::argv_names_cargo;
#[path = "config_parts/compose.rs"]
pub mod compose;
#[path = "config_parts/dependency_rules.rs"]
pub mod dependency_rules;
#[path = "config_parts/deps.rs"]
pub mod deps;
#[path = "config_parts/feature_claims.rs"]
pub mod feature_claims;
#[path = "config_parts/fixture_lint.rs"]
pub mod fixture_lint;
#[path = "config_parts/gremlins.rs"]
pub mod gremlins;
#[path = "config_parts/header.rs"]
pub mod header;
#[path = "config_parts/hosts.rs"]
pub mod hosts;
#[path = "config_parts/invocation.rs"]
pub mod invocation;
#[path = "config_parts/keys.rs"]
mod keys;
#[path = "config_parts/lints.rs"]
pub mod lints;
#[path = "config_parts/manifest.rs"]
pub mod manifest;
#[path = "config_parts/member_check.rs"]
pub mod member_check;
#[path = "config_parts/programs.rs"]
pub mod programs;
#[path = "config_parts/project_config/mod.rs"]
pub mod project_config;
#[path = "config_parts/rustdoc.rs"]
pub mod rustdoc;
#[path = "config_parts/script_check.rs"]
pub mod script_check;
#[path = "config_parts/stacks.rs"]
pub mod stacks;
#[cfg(test)]
#[path = "config_parts/test_support.rs"]
mod test_support;
#[cfg(test)]
pub(crate) use test_support::parse_dev_config as parse_table_for_tests;
#[cfg(test)]
#[path = "config_parts/tests.rs"]
mod tests;
#[path = "config_parts/textlint.rs"]
pub mod textlint;

pub(crate) use check::{CONFIG_PARSER_POLICIES, Claim, referenced_check_entries};
pub use check::{
    Cadence, Certifies, CheckEntry, CheckRuntimeConfig, Harness, Isolation, LintSweep,
    ParallelBinaries, ProfileDef, ProfilePin, QuarantineEntry, Resolve, SkipSpec, SweepProfile,
    TestConfig,
};
pub use compose::{ConfigSources, ResultsServer, compose, compose_user_only};
pub use dependency_rules::DependencyRule;
pub use deps::DepsConfig;
pub use feature_claims::FeatureClaim;
pub use fixture_lint::{FixtureLint, FixtureVariant};
pub use gremlins::{CodepointSet, GremlinsConfig};
pub use header::HeaderConfig;
pub use hosts::{
    Dataset, HostConfig, PbfEntry, ResolvedPaths, host_features, host_target_dir, resolve_paths,
};
pub(crate) use hosts::{
    HostDataPaths, check_host_section, hostname, raw_host_section, select_host,
};
pub use invocation::captured_env_map;
pub(crate) use keys::is_host_key;
pub use lints::{LintsConfig, SitedAllow};
pub use manifest::{AdapterGroup, ManifestConfig, VersionAlign};
pub use member_check::{
    InstallMembers, MemberCheckConfig, MemberProfile, MemberSkip, MemberTarget,
};
pub use programs::{BinConfig, InstallAction, InstallStep, Program, ProgramKind, SelectedKind};
pub use rustdoc::RustdocConfig;
pub use script_check::{Diagnostics, MatchMode, ScriptCheck, Stage, Stream};
pub use stacks::{MemberKind, Readiness, Segment, Stack, peer_template};
#[cfg(test)]
pub(crate) use textlint::parse_textlint;
pub use textlint::{AuthoredTextlintRule, ContextWindow, TestCode, TextlintRule};

#[derive(Debug)]
pub struct DevConfig {
    pub hosts: HashMap<String, HostConfig>,
    /// Static Cargo package dependency boundary rules enforced by
    /// `brokkr check` before clippy/tests. Empty when the project does
    /// not define any `[[dependency_rule]]` entries.
    pub dependency_rules: Vec<DependencyRule>,
    /// Each `[[check]]` entry in `brokkr.toml`. One entry = one
    /// (clippy + test) sweep with the entry's feature flags. Empty
    /// when the file has no `[[check]]` arrays - in that case
    /// `brokkr check` falls back to today's single
    /// `--all-features` sweep for backward compatibility with
    /// projects that haven't configured anything.
    pub check: Vec<CheckEntry>,
    /// Each `[[lint_sweep]]` entry: a build shape clippy and rustdoc check
    /// and the test phase never sees. Empty when none are declared.
    pub lint_sweeps: Vec<LintSweep>,
    pub test: Option<TestConfig>,
    /// `[[quarantine]]` entries: the justification ledger for coverage
    /// accounting. Under a `certifies =
    /// "complete"` profile, every (sweep, test) pair that no lane runs must
    /// match one of these or the check fails as orphaned. Empty when the
    /// project declares none.
    pub quarantine: Vec<QuarantineEntry>,
    /// Env var names / globs to capture into `run_kv` on every measured
    /// run (as `env.<NAME>` pairs). Supports exact names (`MALLOC_CONF`)
    /// and `PREFIX_*` globs (`PBFHOGG_*`). Empty by default.
    pub capture_env: Vec<String>,
    /// `[gremlins]` config: the gremlin scanner's file selection (extra
    /// `include` globs, `exclude` directories) and banned-set adjustments.
    /// `None` when the project has no `[gremlins]` section. See
    /// [`GremlinsConfig`].
    pub gremlins: Option<GremlinsConfig>,
    /// `[header]` config: required text anywhere in selected files, with a current-year check.
    /// `None` when the project has no `[header]` section. See [`HeaderConfig`].
    pub header: Option<HeaderConfig>,
    /// `[[textlint]]` rules: declarative forbid-a-pattern line checks run by
    /// `brokkr check`. Empty when the project defines no `[[textlint]]`
    /// entries. See [`TextlintRule`].
    pub textlint: Vec<TextlintRule>,
    /// `[manifest]` config: native structural `Cargo.toml` conventions
    /// (dependency ordering, ...) run by `brokkr check`. `None` when the
    /// project enables no manifest check. See [`ManifestConfig`].
    pub manifest: Option<ManifestConfig>,
    /// `[rustdoc]` config: its presence turns on `brokkr check`'s `rustdoc`
    /// phase. `None` when the project has no `[rustdoc]` section. See
    /// [`RustdocConfig`].
    pub rustdoc: Option<RustdocConfig>,
    /// `[[script_check]]` gates: run a command and assert its output matches a
    /// sentinel, for pre-commit checks brokkr's native phases can't express.
    /// Empty when the project defines no `[[script_check]]` entries. See
    /// [`ScriptCheck`] and [`crate::script_check`].
    pub script_checks: Vec<ScriptCheck>,
    /// `[deps]` config: tuning for the `brokkr deps` audit. `None` when the
    /// project has no `[deps]` section. See [`DepsConfig`].
    pub deps: Option<DepsConfig>,
    /// `[lints]` config: lint suppressions consumed by *both* build phases
    /// (`brokkr check`'s clippy and test phases, and `brokkr clippy`). `None`
    /// when the project has neither `[lints]` nor its `[clippy]` alias. See
    /// [`LintsConfig`].
    pub lints: Option<LintsConfig>,
    /// `[bin]` config: shared defaults for `brokkr run` and `brokkr install`.
    /// `None` when the project has no `[bin]` section (discovery still
    /// works; the section only curates ambiguity). See [`BinConfig`].
    pub bin: Option<BinConfig>,
    /// Named invocations of `brokkr run` from `[program.NAME]`.
    pub programs: BTreeMap<String, Program>,
    /// `[stack.NAME]` development stacks by name, validated against
    /// `programs`. Empty when none are declared. See [`Stack`] and
    /// `crate::stack` for the plan an operation resolves from one.
    pub stacks: BTreeMap<String, Stack>,
    /// `[[install]]` steps `brokkr install` runs after every package's
    /// `cargo install` succeeded, in composed order. Empty when none are
    /// declared. See [`InstallStep`] and [`crate::install_step`].
    pub install_steps: Vec<InstallStep>,
    /// `[member_check]`: per-member isolated production compile. `None` only
    /// in a project without `[[check]]` entries (the phase is then inert).
    pub member_check: Option<MemberCheckConfig>,
    /// `[[fixture_lint]]` entries. Empty when none are declared.
    pub fixture_lints: Vec<FixtureLint>,
    /// Top-level `disable_toolchain = true`: move the project's
    /// `rust-toolchain.toml` (or legacy `rust-toolchain`) aside for the
    /// duration of every brokkr command, so rustup ignores the pin and falls
    /// back to its default. For driving a foreign checkout whose pinned
    /// toolchain we don't have or don't want. `false` by default. See
    /// [`crate::toolchain`].
    pub disable_toolchain: bool,
    /// Top-level `strip_rustflags`: flags removed from the tree's own cargo
    /// config for the locked window. Empty when the key is absent, and then
    /// nothing is edited. See [`crate::cargo_config_strip`].
    pub strip_rustflags: Vec<crate::cargo_config_strip::StripSpec>,
    /// `[cargo_env]`: variable name -> the entry (a shell command, and the
    /// path that must exist for it to apply) whose output brokkr sets on
    /// every cargo it launches. See [`crate::cargo_env`].
    pub cargo_env: BTreeMap<String, crate::cargo_env::Entry>,
    /// `[bench.*]` script benches by name, their params composed with the
    /// `[bench_params]` sets they use. Empty when none are declared. See
    /// [`bench`](mod@bench).
    pub benches: BTreeMap<String, bench::Bench>,
    /// `bench_lib`, resolved beside the file that set it, including when
    /// only the contract tests need to check whether a file is a module.
    pub bench_lib: Option<PathBuf>,
    /// `bench_scripts` and `bench_scripts_exempt`: the directory every bench
    /// script lives under and every `.lua` under which a bench must name,
    /// `None` when unset. See [`bench::Registry`].
    pub bench_registry: Option<bench::Registry>,
    /// `bench_tests`: the directory of contract-test files `brokkr check`'s
    /// `bench` phase and `brokkr bench --test` run, resolved beside the file
    /// that set it; `None` when unset.
    pub bench_tests: Option<PathBuf>,
    /// Absolute paths of the project files this config's `include` graph
    /// pulled in (composition provenance, not a TOML key; the user-wide layer
    /// is not among them). They are pieces of the project config, so the
    /// measurement dirty-tree check exempts in-checkout paths it classifies as
    /// included config, just as it exempts the checkout-root `brokkr.toml`,
    /// whoever edits them (a project's dataset tool registering a dataset,
    /// say; brokkr itself never writes config). Set by
    /// [`load_with_sources`]; empty for a config parsed without composition.
    pub included_config_files: Vec<PathBuf>,
    /// The results server the user-wide `results_server` names, where
    /// script-bench runs are published and read; `None` keeps them in the
    /// local bench store. Never set by a project config, which refuses the
    /// key.
    pub results_server: Option<ResultsServer>,
}

impl DevConfig {
    /// The bench settings with their paths as this read resolved them. Equal
    /// config text can resolve to other files, through the file that declares
    /// it or a directory symlink.
    pub(crate) fn resolved_benches(&self) -> String {
        format!(
            "{:?}",
            (
                &self.benches,
                &self.bench_lib,
                &self.bench_registry,
                &self.bench_tests
            )
        )
    }
}

impl DevConfig {
    /// Replace `{root}` with `build_root` in every env map that takes it:
    /// `[[check]]`, `[[lint_sweep]]`, `[test.profiles.*]` and fixture-lint
    /// variants. Done once at detection, where the live build root is known;
    /// the commands that read these maps never run on a `--commit` worktree.
    /// The composed TOML keeps the authored template.
    pub(crate) fn expand_root(&mut self, build_root: &Path) {
        let root = build_root.to_string_lossy();
        let expand = |env: &mut BTreeMap<String, String>| {
            for value in env.values_mut() {
                if value.contains("{root}") {
                    *value = value.replace("{root}", &root);
                }
            }
        };
        self.check.iter_mut().for_each(|e| expand(&mut e.env));
        self.lint_sweeps.iter_mut().for_each(|e| expand(&mut e.env));
        if let Some(test) = &mut self.test {
            test.profiles
                .values_mut()
                .filter_map(|p| p.env.as_mut())
                .for_each(expand);
        }
        self.fixture_lints
            .iter_mut()
            .flat_map(|f| f.variants.iter_mut())
            .for_each(|v| expand(&mut v.env));
    }
}

/// Load a project config while retaining the composition provenance for
/// callers that need to report or apply file-level policy without composing
/// the config a second time.
pub fn load_with_sources(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<
    (
        Project,
        DevConfig,
        project_config::ProjectConfig,
        ConfigSources,
    ),
    DevError,
> {
    let sources = compose(console, &project_root.join("brokkr.toml"))?;
    let root = sources.composed();
    let project = parse_project(root)?;
    let project_config = project_config::ProjectConfig::parse(console, &project, root)?;
    let mut config = parse_dev_config(&sources)?;
    script_check::refuse_gate_scripts_without_gate(
        &config,
        sources.user_layer().map(|u| &u.script_check_names),
    )?;
    config.included_config_files = sources.included().to_vec();
    Ok((project, config, project_config, sources))
}

/// Load `brokkr.toml` from the project root directory, with the user-wide
/// config composed beneath its include layers. The tuple carries project
/// identity, shared settings, and the project-owned section in that order.
#[cfg(test)]
pub fn load(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<(Project, DevConfig, project_config::ProjectConfig), DevError> {
    let (project, config, project_config, _) = load_with_sources(console, project_root)?;
    Ok((project, config, project_config))
}

/// Load a normal config from the user-wide layer alone, for a check run in a
/// tree without `brokkr.toml`, with the composition it was decoded from. Every
/// call reads the file again.
pub fn load_user_only(console: &ConsoleSession) -> Result<(DevConfig, ConfigSources), DevError> {
    let sources = compose_user_only(console)?;
    Ok((parse_dev_config(&sources)?, sources))
}

fn parse_project(table: &toml::Table) -> Result<Project, DevError> {
    let project_str = table
        .get("project")
        .and_then(|v| v.as_str())
        .ok_or_else(|| DevError::Config("brokkr.toml missing required 'project' field".into()))?;

    let project = Project::from_builtin_name(project_str)
        .unwrap_or_else(|| Project::Other(project_str.to_owned()));
    Ok(project)
}

/// Decode the shared sections of a composition. The order is fixed: it is
/// the order a config with several invalid sections reports in.
fn parse_dev_config(sources: &ConfigSources) -> Result<DevConfig, DevError> {
    let table = sources.composed();
    let dependency_rules = dependency_rules::parse(table)?;
    let sweeps = check::parse(table)?;
    check::require_resolve(&sweeps)?;
    check::refuse_interchangeable(
        &sweeps.check,
        &sweeps.lint_sweeps,
        sweeps.test.as_ref(),
        &dependency_rules,
        &|operands| operands.to_vec(),
    )?;
    let check::Sweeps {
        check,
        lint_sweeps,
        test,
        quarantine,
    } = sweeps;
    dependency_rules::validate_sweep_names(&dependency_rules, &check, &lint_sweeps)?;
    let capture_env = invocation::parse_capture_env(table)?;
    let gremlins = gremlins::parse(table)?;
    let header = header::parse(table)?;
    let textlint = textlint::parse_textlint(table)?;
    let script_checks = script_check::parse(table)?;
    let manifest = manifest::parse(table)?.filter(crate::manifest::enabled);
    let rustdoc = rustdoc::parse(table)?;
    let deps = deps::parse(table)?;
    let lints = lints::parse(table)?;
    let bin = programs::parse_bin(table)?;
    let programs = programs::parse_programs(table)?;
    let stacks = stacks::parse(table, &programs)?;
    let install_steps = programs::parse_install_steps(table)?;
    let member_check = member_check::parse(table, bin.as_ref(), !check.is_empty())?;
    let fixture_lints = fixture_lint::parse(table)?;
    let disable_toolchain = invocation::parse_disable_toolchain(table)?;
    let strip_rustflags = invocation::parse_strip_rustflags(table)?;
    let cargo_env = invocation::parse_cargo_env(table, &capture_env)?;
    let (benches, bench_lib) = bench::parse(table, sources)?;
    let bench_registry = bench::parse_registry(table, sources, bench_lib.as_deref())?;
    let bench_tests = bench::parse_tests(table, sources)?;
    let hosts = hosts::parse(table)?;

    Ok(DevConfig {
        hosts,
        dependency_rules,
        check,
        lint_sweeps,
        test,
        quarantine,
        capture_env,
        gremlins,
        header,
        textlint,
        script_checks,
        manifest,
        rustdoc,
        deps,
        lints,
        bin,
        programs,
        stacks,
        install_steps,
        member_check,
        fixture_lints,
        disable_toolchain,
        strip_rustflags,
        cargo_env,
        benches,
        bench_lib,
        bench_registry,
        bench_tests,
        included_config_files: Vec::new(),
        results_server: sources
            .user_layer()
            .and_then(|user| user.results_server.clone()),
    })
}
