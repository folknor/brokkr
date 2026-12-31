//! The sweep configuration: `[[check]]`, `[test]` and its profiles,
//! `[[quarantine]]` and `[[lint_sweep]]`, decoded and cross-validated as one
//! unit, since lint sweeps share the check entries' label namespace and every
//! profile names the entries it runs. Also the claim policy execution reads
//! with the same meaning: [`Claim`], [`Cadence`], the phase-name universes,
//! and the cargo-unification and lane-budget types a sweep resolves to.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::error::DevError;

/// The sweep sections of one config, validated against each other.
pub(super) struct Sweeps {
    pub(super) check: Vec<CheckEntry>,
    pub(super) lint_sweeps: Vec<LintSweep>,
    pub(super) test: Option<TestConfig>,
    pub(super) quarantine: Vec<QuarantineEntry>,
}

/// Decode the sweep sections in their fixed order: `[[check]]`, `[test]`,
/// `[[quarantine]]`, the profiles against the entries, then `[[lint_sweep]]`.
pub(super) fn parse(table: &toml::Table) -> Result<Sweeps, DevError> {
    let check = parse_check(table)?;
    let test = parse_test(table)?;
    let quarantine = parse_quarantine(table)?;
    validate_check_against_test(&check, test.as_ref())?;
    let lint_sweeps = parse_lint_sweeps(table, &check, test.as_ref())?;
    Ok(Sweeps {
        check,
        lint_sweeps,
        test,
        quarantine,
    })
}

/// Whether any `[test.profiles.*]` declares `certifies = "complete"`: the
/// only claim that runs a `when = "gate"` entry.
pub(super) fn complete_profile_declared(test: Option<&TestConfig>) -> bool {
    test.is_some_and(|t| {
        t.profiles
            .values()
            .any(|p| p.certifies == Some(Certifies::Complete))
    })
}

/// When a phase or entry runs: `off`, `gate` (only under a `certifies =
/// "complete"` profile - the pre-landing run), or `always`. The type's
/// default, `gate`, is what the gate-priced compiling phases (`member_check`,
/// `fixture_lint`) take, because both compile graphs the edit loop does not:
/// per-member package-mode resolves, and a fixture workspace's own dependency
/// build. `[[script_check]]` defaults its `when` to `always` instead, since
/// every script check ran on every check before the key existed, and
/// `[[lint_sweep]]` follows it: a lint sweep is a clippy and rustdoc pass like
/// the ones every check already runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cadence {
    Off,
    #[default]
    Gate,
    Always,
}

impl Cadence {
    /// The `[[lint_sweep]]` default (a serde `default` path).
    const fn always() -> Self {
        Self::Always
    }
}

/// One `[[lint_sweep]]` entry: a build shape `brokkr check` lints with clippy
/// and documents with rustdoc, and never tests. For a shape whose test phase
/// cannot run here - a cross-target triple the host cannot execute, such as
/// aarch64 to lint a `cfg(not(target_arch = "x86_64"))` fallback.
///
/// The keys are exactly the build-shape keys of [`CheckEntry`], with the same
/// meaning, plus `when`; every test-shaping key is an unknown field. Never
/// referenced by a profile and never given a profile's `env`: the entry is
/// the whole shape. See `docs/brokkr.toml.sweeps.md`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintSweep {
    pub name: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub rustflags: Vec<String>,
    #[serde(default)]
    pub profile: Option<SweepProfile>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub feature_unification: FeatureUnification,
    /// As on [`CheckEntry`].
    #[serde(default)]
    pub resolve: Option<Resolve>,
    /// Which runs lint it; `always` when absent, like `[[script_check]]`.
    #[serde(default = "Cadence::always")]
    pub when: Cadence,
}

impl LintSweep {
    /// The `[[check]]` entry of this build shape with every test key at its
    /// default: what validation and sweep planning run on, so a lint sweep
    /// compiles exactly what a `[[check]]` entry of the same keys would.
    pub fn as_check_entry(&self) -> CheckEntry {
        CheckEntry {
            name: self.name.clone(),
            features: self.features.clone(),
            no_default_features: self.no_default_features,
            packages: self.packages.clone(),
            env: self.env.clone(),
            rustflags: self.rustflags.clone(),
            profile: self.profile,
            target: self.target.clone(),
            feature_unification: self.feature_unification,
            resolve: self.resolve,
            ..CheckEntry::default()
        }
    }
}

/// One `[[check]]` entry: a single named cargo invocation shape that
/// both `cargo clippy` and `cargo test` execute against.
///
/// `features` is an explicit list - the previous `features = "all"`
/// sentinel was removed because it silently broadens the test sweep
/// every time a new feature lands in `Cargo.toml` (the bug class that
/// motivated the explicit-list refactor). Enumerate features by name
/// or use `--features` on the CLI for one-shot runs.
///
/// `build_packages` rebuilds each listed cargo package with the same
/// feature flags before the test phase, so CLI integration tests run
/// binaries built for the sweep's feature set.
///
/// `features` is a configured list, not an argv: each run projects it onto
/// the packages that run selects, dropping a token that only a package
/// outside the run's selection routes (a `-p` narrowing, a package-mode
/// resolution, a support build). See `check_cmd`'s feature routing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckEntry {
    pub name: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    #[serde(default)]
    pub build_packages: Vec<String>,
    /// Packages to scope the sweep's `cargo clippy` / `cargo test`
    /// invocation to, emitted as `-p <pkg>` per entry. Required to use
    /// `features` in a virtual workspace (one with no root package):
    /// cargo rejects `--features` at the root, so the sweep must name the
    /// package(s) the features belong to. Distinct from `build_packages`,
    /// which only pre-builds CLI binaries for the test phase.
    #[serde(default)]
    pub packages: Vec<String>,
    /// Packages to omit from the **test phase** of this sweep, emitted as
    /// `cargo test --workspace --exclude <pkg>`. Clippy keeps Cargo's default
    /// selection unless you pass `-p`. For workspace members that can't
    /// link a test binary in this environment (e.g. a crate whose test
    /// executable needs a system library absent on the build host), which
    /// would otherwise fail the whole test phase. Mutually exclusive with
    /// `packages` (you can't both select `-p` and exclude from `--workspace`).
    #[serde(default)]
    pub test_exclude_packages: Vec<String>,
    /// Environment variables exported to every cargo subprocess this sweep
    /// runs - clippy, the test-phase pre-build, and the test run. Lets a
    /// sweep pin a build-affecting var (e.g. a codegen toggle) so
    /// `brokkr check` is reproducible without the caller exporting it by
    /// hand. Merged under any profile `env`, with the entry winning on a
    /// key collision.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Extra `rustc` flags, appended to any inherited `RUSTFLAGS` and scoped
    /// to this sweep's cargo processes only (clippy, pre-build, tests). Given
    /// as a token list (`["--cfg", "madsim"]`). A non-empty value auto-isolates
    /// the sweep into its own target dir (`target/.brokkr-targets/.rustflags-<hash>`, keyed by
    /// the flag content) so a global cfg change does not thrash the shared
    /// target cache of the other sweeps; sweeps sharing the same flags share
    /// the dir. Setting `RUSTFLAGS` or `CARGO_TARGET_DIR` in `env` alongside
    /// this is rejected at parse time (one unambiguous source each).
    #[serde(default)]
    pub rustflags: Vec<String>,
    /// Per-check cargo `--test <name>` target filters, ANDed with any profile
    /// `tests` filters (they append, never replace). Scopes the test phase to
    /// named test targets - the curated-subset knob a sim sweep needs.
    #[serde(default)]
    pub tests: Vec<String>,
    /// Select the library unit-test harness: cargo `--lib`, unioned with the
    /// `tests` selectors and any profile's (cargo's explicit-selection
    /// semantics: every selected package's library, `test = false` or not).
    #[serde(default)]
    pub lib_tests: bool,
    /// Integration-test targets (names or globs) this sweep does not run,
    /// removed from the enumerated binaries after the build. Honoured only
    /// by lanes that execute their binaries themselves - `parallel`,
    /// `harness = "nextest"`, or a profile's `isolation = "process"` - and
    /// refused on any other. Unioned with any profile `exclude_tests`.
    #[serde(default)]
    pub exclude_tests: Vec<String>,
    /// Per-check libtest `--skip <substr>` filters, ANDed with any profile
    /// `skip` filters.
    #[serde(default)]
    pub skip: Vec<String>,
    /// Per-check libtest positional substring filters (run only tests whose
    /// name contains one of these), ANDed with any profile `only` filters.
    #[serde(default)]
    pub only: Vec<String>,
    /// Tests this entry has to run and pass, each named by its binary and its
    /// whole path. Selects nothing: a filter says what runs, this says what
    /// must have. Judged once the tests have run
    /// (`check_cmd::required_tests`), per build of the entry, over the lanes
    /// that run it. Never part of the build shape.
    #[serde(default)]
    pub required_tests: Vec<RequiredTest>,
    /// This entry exists to run a hand-picked subset: its build shape's
    /// non-run pairs are exempt from a `complete` profile's coverage
    /// universe (reported in the trailer, like `test_exclude_packages`),
    /// and a `complete` profile need not reference it at all. Requires
    /// the entry to carry its own `tests`/`skip`/`only` filters - an
    /// unfiltered "curated" entry is just an uncounted full sweep.
    /// Coverage policy only, never part of the build shape.
    #[serde(default)]
    pub curated: bool,
    /// The cargo profile this sweep compiles and runs under. Unset means
    /// the command's own default - dev for `brokkr check`, and `brokkr
    /// test`'s CLI/`[test] debug` resolution - which is what every sweep
    /// did before this key existed.
    ///
    /// This is the only way to express a per-sweep profile split: `[test]
    /// debug` is one project-wide default for `brokkr test` alone, and a
    /// profile lane cannot carry a profile (a lane selects *which tests*
    /// run, never *how they are built*). A repo with a wall-clock contract
    /// that only holds under optimization declares one `[[check]]` entry
    /// with `profile = "release"` and puts the timing tests in it; the rest
    /// of the suite keeps the fast dev build.
    ///
    /// Part of the build shape (the sweep's build shape key):
    /// `cfg(debug_assertions)` decides which code exists, so a dev and a
    /// release sweep of the same features are two different compiles and
    /// two different lint surfaces, and neither may dedupe into the other.
    #[serde(default)]
    pub profile: Option<SweepProfile>,
    /// The sweep can only be run under its `profile`: a `brokkr test
    /// --debug`/`--release` asking for the other profile leaves it out of the
    /// run (a `SKIP`, never a build) instead of overriding the pin. For a
    /// sweep whose features or tests need `debug_assertions` (or need them
    /// off). Requires `profile`. Not part of the build shape: it decides
    /// which invocations run the sweep, never what is compiled. Absent or
    /// false, a CLI flag overrides the pin as it always has.
    #[serde(default)]
    pub profile_required: bool,
    /// The target triple this sweep compiles and runs for, passed as
    /// `--target` to every cargo run of the sweep. Unset builds for the host,
    /// which is what every sweep did before this key existed. A bare triple
    /// name (`x86_64-unknown-linux-musl`), or one opening with `{host_arch}`
    /// (`{host_arch}-unknown-linux-musl`), which planning resolves from the
    /// compiler host triple; load checks the spelling only. Custom `.json`
    /// target specs are not accepted, because brokkr derives the artifact
    /// directory from the name.
    ///
    /// Part of the build shape: `cfg(target_env)` and friends decide which
    /// code exists, so a host and a musl sweep of the same features are two
    /// compiles and two lint surfaces. The sweep's binaries are executed
    /// directly, so the host must be able to run them: a triple with a
    /// configured runner is refused, and one the host cannot execute fails
    /// when its binaries are first run. Nothing is refused before building on
    /// that ground; a triple whose facts differ from the compiler host's is
    /// only said so.
    #[serde(default)]
    pub target: Option<String>,
    /// Run this sweep's test binaries concurrently under a budget of
    /// in-flight tests, instead of letting cargo run them one at a time.
    /// Execution policy only - never part of the build shape, since it
    /// changes neither what is compiled nor which tests are selected.
    /// See [`ParallelBinaries`].
    #[serde(default)]
    pub parallel: Option<ParallelBinaries>,
    /// Which feature graph this sweep resolves against. See
    /// [`FeatureUnification`] - the default (`auto`) is what every sweep
    /// did before this key existed.
    ///
    /// Part of the build shape: package and workspace resolution compile
    /// different code for the same source, so two sweeps differing only
    /// here are two compiles and two lint surfaces, and neither may dedupe
    /// into the other.
    #[serde(default)]
    pub feature_unification: FeatureUnification,
    /// Which packages' features are resolved together: the sweep's claim about
    /// what its build proves. Set instead of `feature_unification`.
    #[serde(default)]
    pub resolve: Option<Resolve>,
    /// Which test harness runs this sweep. `libtest` (the default) is
    /// brokkr's own lanes - serial, `test_threads`, `parallel`,
    /// `isolation = "process"`. `nextest` hands the sweep to the linked
    /// nextest engine as a process-per-test executor, for suites that rely on
    /// that isolation contract. brokkr synthesizes the engine's config: the
    /// checkout's `.config/nextest.toml` is never read, and brokkr owns the
    /// filters, concurrency and per-test timeout. See [`Harness`].
    ///
    /// NOT part of the compile shape: a nextest and a libtest sweep with
    /// equal compile inputs share the target dir and dedupe in clippy - the
    /// harness decides how tests execute, never what cargo compiles.
    #[serde(default)]
    pub harness: Harness,
    /// Whether a nextest sweep stops at its first failed test. Unset means
    /// true. `false` runs every selected test and reports every failure; a
    /// test that exceeds the per-test cap still ends the lane. Refused
    /// without `harness = "nextest"`: brokkr's own lanes have no such choice.
    /// Execution policy, never part of the build shape.
    #[serde(default)]
    pub fail_fast: Option<bool>,
    /// This entry runs `cargo test --doc` - doctests and nothing else - with
    /// its selection, features, unification pin and cargo profile. The
    /// doctest twin for a `parallel` workspace sweep: doctests live in
    /// cargo's `--doc` pseudo-target, which no binary fan-out can carry, so
    /// a project that parallelizes its main sweep pairs it with a serial
    /// doc-only entry and keeps `[test] doctests = true` honest.
    ///
    /// Runs doctests regardless of `[test] doctests` (the key IS this
    /// entry's opt-in). Owns cargo target selection outright: `tests` on the
    /// entry and forwarded target selectors are refused, as are entry-level
    /// `skip`/`only` (doctests cannot be enumerated, so a filter on them can
    /// never be audited for liveness). Execution policy, never part of the
    /// build shape.
    #[serde(default)]
    pub doc_only: bool,
}

/// One `required_tests` entry: a test by its binary and its whole path, both
/// compared by equality.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredTest {
    pub binary: RequiredBinary,
    /// The path libtest lists, such as `vm::frame::tests::grows`.
    pub test: String,
}

/// A test binary as the config names it, in the spelling reports use for one:
/// `PACKAGE` for the library's harness, `PACKAGE::TARGET` for an integration
/// test, `PACKAGE::KIND/TARGET` for a bin, example or bench. That spelling is
/// a config contract here, whatever the engine that shares it does later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredBinary {
    pub package: String,
    /// The target kind as cargo's selectors name it: `lib`, `test`, `bin`,
    /// `example` or `bench`.
    pub kind: &'static str,
    /// `None` for the library, which a package has one of whatever its name.
    pub target: Option<String>,
}

// By hand: the derive takes the `&'static str` for data borrowed from the
// input and asks for a `'static` one.
impl<'de> Deserialize<'de> for RequiredBinary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<String> for RequiredBinary {
    type Error = String;

    fn try_from(id: String) -> Result<Self, String> {
        let word = |s: &str| {
            !s.is_empty()
                && !s
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, ':' | '/' | '@' | '*' | '?'))
        };
        let (package, rest) = match id.split_once("::") {
            Some((package, rest)) => (package, Some(rest)),
            None => (id.as_str(), None),
        };
        let parsed = match rest {
            None => Some(("lib", None)),
            Some(rest) => match rest.split_once('/') {
                None => Some(("test", Some(rest))),
                Some((kind, target)) => ["bin", "example", "bench"]
                    .into_iter()
                    .find(|known| *known == kind)
                    .map(|kind| (kind, Some(target))),
            },
        };
        match parsed {
            Some((kind, target)) if word(package) && target.is_none_or(word) => Ok(Self {
                package: package.to_owned(),
                kind,
                target: target.map(str::to_owned),
            }),
            _ => Err(format!(
                "{id:?} names no test binary; write `PACKAGE` for the library's tests, \
                 `PACKAGE::TARGET` for an integration test, or `PACKAGE::bin/TARGET` \
                 (`example/`, `bench/`) for another target's"
            )),
        }
    }
}

impl std::fmt::Display for RequiredBinary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.package)?;
        match (&self.target, self.kind) {
            (None, _) => Ok(()),
            (Some(target), "test") => write!(f, "::{target}"),
            (Some(target), kind) => write!(f, "::{kind}/{target}"),
        }
    }
}

/// Which test harness runs a `[[check]]` sweep's test phase.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    /// Brokkr's own libtest lanes.
    #[default]
    Libtest,
    /// The linked nextest engine as a process-per-test executor, under a
    /// config brokkr synthesizes (the checkout's `.config/nextest.toml` is
    /// never read); brokkr owns the compile shape.
    Nextest,
}

/// Which feature graph a sweep's cargo invocations resolve against.
///
/// The three explicit values mirror cargo's own `resolver.feature-unification`
/// vocabulary exactly (`selected`, `workspace`, `package` - verified against
/// cargo's own error text, which lists those three and nothing else), and each
/// **pins** its value on the argv, so the resolution a sweep declares does not
/// depend on whether the consuming repository happens to carry a matching
/// `[resolver]` block in `.cargo/config.toml`. A CLI `--config` outranks a
/// config file, so the pin is authoritative.
///
/// `auto` is brokkr's own policy rather than a cargo mode, which is why it is
/// spelled rather than left as an absent key: it emits no flags in the ordinary
/// case and lets the parallel lane (`src/check_cmd/parallel.rs`) promote an eligible
/// whole-workspace fan-out to `workspace`, which is exactly what every sweep did
/// before this key existed. Absence and `auto` mean the same thing, so a config
/// rewrite that materializes the default cannot change behaviour.
///
/// The distinction that matters: `auto` DEFERS to ambient config, `selected`
/// PINS cargo's selected mode. Spelling the policy as `selected` would promise
/// a pin that the unpromoted case does not perform.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureUnification {
    /// Brokkr policy: no flags, except the parallel lane's workspace
    /// promotion. The pre-existing behaviour.
    #[default]
    Auto,
    /// Pin cargo's default: each selected package resolved with only the
    /// features that selection requires.
    Selected,
    /// Pin workspace-wide unification: every member contributes features,
    /// whatever the selection.
    Workspace,
    /// Pin per-package resolution - the shape `cargo install` produces, and
    /// the only one that catches a crate depending on features a sibling
    /// member donates. Requires a non-empty `packages` list, and resolves
    /// one cargo invocation per package (see
    /// [`crate::config::check::CargoUnification::Package`]).
    Package,
}

/// Which packages' features a sweep resolves together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolve {
    /// Every workspace member: the workspace works together.
    Workspace,
    /// Exactly the sweep's `packages`: they work together with no help from
    /// another member.
    Group,
    /// Each of the sweep's `packages` by itself: each works without its
    /// siblings.
    Alone,
}

impl Resolve {
    /// The same choice in the vocabulary of `feature_unification`.
    fn as_unification(self) -> FeatureUnification {
        match self {
            Self::Workspace => FeatureUnification::Workspace,
            Self::Group => FeatureUnification::Selected,
            Self::Alone => FeatureUnification::Package,
        }
    }
}

impl CheckEntry {
    /// How the entry's features are resolved, whichever key says it.
    pub fn unification(&self) -> FeatureUnification {
        self.resolve
            .map_or(self.feature_unification, Resolve::as_unification)
    }
}

/// The cargo build profile a `[[check]]` entry may name. `dev` and
/// `release` are cargo's own names for the two built-in profiles;
/// `debug` is accepted as an alias for `dev` because that is what the
/// directory under `target/` is called and what brokkr's `--debug` flag
/// says.
///
/// Deliberately not open to custom `[profile.*]` names: sweeps build under
/// dev or release only (the `build_purpose` policy). Custom profiles are a
/// harness, run and install feature - [`crate::build::RustProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SweepProfile {
    #[serde(alias = "debug")]
    Dev,
    Release,
}

/// A sweep's `[[check]]` `profile` and `profile_required`, as one value, so
/// a requirement without a profile cannot be represented.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProfilePin {
    /// No `profile`: the command's own default decides.
    #[default]
    Unset,
    /// `profile` alone: a `brokkr test --debug`/`--release` overrides it.
    Pinned(SweepProfile),
    /// `profile` with `profile_required`: the only profile the sweep runs
    /// under; an invocation asking for the other leaves the sweep out.
    Required(SweepProfile),
}

impl ProfilePin {
    /// The pinned profile, required or not: what the sweep's build shape
    /// and every compile read.
    pub fn profile(self) -> Option<SweepProfile> {
        match self {
            Self::Unset => None,
            Self::Pinned(p) | Self::Required(p) => Some(p),
        }
    }

    /// The profile the sweep must run under, when it has one.
    pub fn required(self) -> Option<SweepProfile> {
        match self {
            Self::Required(p) => Some(p),
            _ => None,
        }
    }
}

/// `[test]` section.
///
/// - `default_package` is the cargo package `brokkr test` should pass to
///   `cargo test -p <pkg>` when the user doesn't supply `-p`. Required for
///   multi-crate workspaces (e.g. ratatoskr) where there's no single
///   "obvious" package; optional for single-crate projects that have a
///   built-in default via [`crate::project::Project::cli_package`]. An explicit CLI `-p`
///   always wins; TOML `default_package` wins over `cli_package()`.
/// - `default_profile` is the named [`ProfileDef`] used by `brokkr check`
///   when no `--profile` is passed. Without it, bare `brokkr check` runs
///   every `[[check]]` entry with no libtest filters; that's slow but
///   predictable. With it, the inner-loop signal is whatever profile the
///   project chose (typically a fast `tier1`).
/// - `[test.profiles.*]` declares named test selections that layer
///   libtest-level filters (`only` / `skip` / `tests` /
///   `include_ignored` / `test_threads` / `env`) on top of one or more
///   `[[check]]` entries (referenced by name in the profile's
///   `sweeps` field). Profiles can chain via `extends`.
/// - `debug` flips `brokkr test`'s cargo profile from release (the
///   default) to dev, so projects whose tests aren't profile-sensitive can
///   pin the faster-compiling build without typing `--debug` every time.
///   It is the last word on a sweep with no `[[check]] profile` of its own:
///   a sweep's pin beats it, and `--debug`/`--release` beat both, except
///   that a sweep with `profile_required` is left out of a run asking for
///   the other profile rather than overridden.
/// - `doctests` decides whether the test phase's serial lanes run doctests
///   inline, outside a complete claim. It defaults to `false` for cost:
///   rustdoc compiles and runs doctests in a pass of its own (each example
///   separately before edition 2024; in 2024 every one it cannot merge),
///   which can be too slow for the edit loop. A `certifies = "complete"`
///   profile runs them in derived doctest carriers whatever this key says.
///   With the default, brokkr scopes `cargo test` to `--tests` (lib + bins +
///   integration, no doctests) unless the sweep already carries an explicit
///   target selector (`--test <name>`), which then decides the targets. Set
///   `doctests = true` to opt a project back in to the full `cargo test`
///   default (doctests included).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TestConfig {
    pub default_package: Option<String>,
    pub default_profile: Option<String>,
    /// The profile `brokkr check --gate` runs. Must name an existing
    /// profile with `certifies = "complete"` (both checked at load time),
    /// so AGENTS.md and pre-commit hooks can say `brokkr check --gate`
    /// and stay correct through profile renames.
    pub gate_profile: Option<String>,
    pub check_runtime: Option<CheckRuntimeConfig>,
    #[serde(default)]
    pub debug: bool,
    #[serde(default)]
    pub doctests: bool,
    /// Run every cargo invocation of clippy, rustdoc and the prepare phase's
    /// builds one after another, instead of one chain per target directory
    /// with the chains concurrent. For a project whose build scripts write
    /// outside their `OUT_DIR` (into the source tree or a shared directory),
    /// which no target-dir boundary separates.
    #[serde(default)]
    pub serial_builds: bool,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileDef>,
}

/// Opts a project into runtime comparison at the end of a full check. An empty
/// table warns, and either key makes its limit an enforced one.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRuntimeConfig {
    pub max_seconds: Option<std::num::NonZeroU32>,
    pub tolerance_percent: Option<u32>,
}

/// What a green result from this profile claims.
///
/// `Complete` may print the success verdict and exit 0, and in exchange
/// rejects what narrows the run outside the plan: `skip_phases`, package
/// scoping (`-p`) and trailing `-- ...` test args. The profile's own
/// `skip`/`only` filters are allowed, because the plan is built from them
/// and the coverage audit accounts for every pair they remove. `Partial`
/// gets the narrowing permissions and pays with exit code 10 and a
/// `check partial` verdict that no `passed` grep can mistake for a gate
/// result. Profiles without `certifies` keep binary exit codes and
/// `check passed`, with neither set of permissions or restrictions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Certifies {
    Complete,
    Partial,
}

/// One entry in a profile's `skip` list: either a bare test-name
/// substring (libtest `--skip` semantics, applied by libtest itself) or a
/// package-qualified skip. See `LaneExec::applies_qualified_skips` for the
/// execution modes that can distinguish identical paths across packages.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum SkipSpec {
    Name(String),
    Qualified(QualifiedSkip),
}

/// The `{ package = "...", pattern = "..." }` form of a skip entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualifiedSkip {
    /// Cargo package whose test binaries the pattern applies to.
    pub package: String,
    /// Test-name substring, matched within that package only.
    pub pattern: String,
}

/// How a profile's tests execute relative to process boundaries. The only
/// mode is `process`: the prebuilt test binary is executed once per selected
/// test, giving the fresh-process guarantee (fresh logger, fresh globals)
/// that CI's nextest provides and a shared-process libtest run cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Isolation {
    Process,
}

/// Check phase identifiers, in execution order. The universe for the
/// `failed_phase` field of the `check --json` summary - every phase can be the
/// one that failed, `coverage` included.
///
/// It is **not** the `skip_phases` universe: `prepare` and `coverage` are not
/// skippable (they run only under a `certifies = "complete"` profile, while
/// `skip_phases` requires `certifies = "partial"`, and they are not gated on
/// the skip predicate anyway). [`skippable_phase_names`] is that universe, so
/// `skip_phases = ["coverage"]` cannot load clean and announce a no-op.
pub fn phase_names() -> impl Iterator<Item = &'static str> {
    crate::check_cmd::Phase::ALL
        .into_iter()
        .map(crate::check_cmd::Phase::as_str)
}

/// The phases a `skip_phases` list may name: every phase the check phase
/// type marks skippable. `prepare` and `coverage` belong to the complete
/// claim alone, so they are not.
pub fn skippable_phase_names() -> impl Iterator<Item = &'static str> {
    crate::check_cmd::Phase::ALL
        .into_iter()
        .filter(|phase| phase.skippable())
        .map(crate::check_cmd::Phase::as_str)
}

/// One `[[quarantine]]` entry: a justified, counted suppression.
/// `issue` is required, not decorative - it
/// is what turns the list from a graveyard with good manners into a
/// countdown that cannot silently grow, and staleness is mechanical: an
/// entry justifying nothing fails the check.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuarantineEntry {
    /// Substring matched against test names (libtest filter semantics).
    /// Exactly one of `pattern` / `category` must be set.
    pub pattern: Option<String>,
    /// Restrict `pattern` to one package's pairs. Without it, a name-only
    /// pattern absorbs same-named pairs in every package - so a test that
    /// later stops running for an unrelated reason lands as accounted
    /// instead of orphaned, a green tick for something nobody checked.
    /// Only valid alongside `pattern`.
    pub package: Option<String>,
    /// Non-test suppression channels. The only category is `"doctests"`,
    /// which suppresses the doctest carriers a complete run derives, whatever
    /// `[test] doctests` says.
    /// `parse_quarantine` enforces this at config load; this remains a string
    /// because coverage consumers render the category label.
    pub category: Option<String>,
    /// Backlog / issue identifier (e.g. "B14"). Opaque to brokkr; its
    /// stability is the repo's contract.
    pub issue: String,
    /// One line on why the suppression exists.
    pub reason: String,
}

/// A named test selection layered onto one or more `[[check]]` entries.
///
/// All collection fields are optional `Option<Vec<_>>` so `extends`
/// merging can distinguish "child does not specify, inherit parent"
/// (None) from "child explicitly empty, override parent" (Some(vec![])).
///
/// The `extends` field walks up to one parent profile; cycles are
/// rejected at resolve time. Field merge semantics: child wins where
/// `Some`, parent fills in where the child is `None`. Collections are
/// **replaced**, not concatenated - this matches the hand-off doc's
/// example where `sort` extends `tier1` but ships its own `skip` list.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileDef {
    /// Accepted string metadata. This field does not shape test selection
    /// or execution. Script benches can still read the composed value.
    #[allow(dead_code, reason = "accepted profile metadata")]
    pub description: Option<String>,
    /// The claim this profile's green makes; permissions derive from it
    /// (see [`Certifies`]). Deliberately NOT inherited through `extends`
    /// and not merged: a claim is per-profile and explicit, or absent.
    pub certifies: Option<Certifies>,
    /// Check phases this profile skips, subtractive (a new native phase
    /// is included everywhere until opted out, never silently excluded).
    /// Requires `certifies = "partial"` - the claim is what grants the
    /// permission. Valid names are [`skippable_phase_names`] - every check
    /// phase but `prepare` and `coverage`, which run only under a complete
    /// claim. Not inherited through `extends`.
    pub skip_phases: Option<Vec<String>>,
    /// Run each of this profile's tests in its own process.
    /// `--test-threads=1` serializes tests
    /// inside one process per test binary; it does not isolate them, and
    /// tests touching process-global state (a global logger) need the
    /// process-per-test guarantee CI's nextest provides. Requires
    /// `test_threads` unset or 1 - per-process execution is serial by
    /// construction. Merges through `extends` like other run-shaping
    /// fields.
    pub isolation: Option<Isolation>,
    /// Compose other profiles as a *list of runs*:
    /// each lane resolves independently and the test phase runs every
    /// lane's sweeps in order, while clippy dedupes on build shape so two
    /// lanes sharing a `[[check]]` entry are linted once. The opposite of
    /// `extends` (which merges): tier1's skips and serial's `only` are
    /// contradictory by construction, so no merge can express them. A
    /// profile with `lanes` carries no run-shaping fields of its own, a
    /// lane may not declare `certifies` (the claim belongs to the
    /// composing profile), and lanes do not nest - all load-time errors.
    pub lanes: Option<Vec<String>>,
    pub extends: Option<String>,
    /// Names of `[[check]]` entries to execute. Each is one cargo test
    /// invocation with the entry's feature flags. Empty / unset after
    /// `extends` resolution is an error.
    pub sweeps: Option<Vec<String>>,
    /// `--test <name>` for each entry. Limits cargo to specific test
    /// binaries (the `tests/<name>.rs` files).
    pub tests: Option<Vec<String>>,
    /// `--lib`: select the library unit-test harness, unioned with `tests`.
    /// An explicit value replaces an inherited one (`false` clears it).
    pub lib_tests: Option<bool>,
    /// Integration-test targets (names or globs) the profile's lanes do not
    /// run, removed after the build; see the `[[check]]` field of the same
    /// name for which lanes honour it.
    pub exclude_tests: Option<Vec<String>>,
    /// Positional substring filter passed to libtest. Tests whose name
    /// contains any of these strings run; everything else is filtered
    /// out by libtest. Use module path prefixes (e.g. `tier2::`) to
    /// match every test inside a module.
    pub only: Option<Vec<String>>,
    /// Skip entries: bare substrings become libtest `--skip` flags;
    /// `{ package, pattern }` tables are package-qualified skips filtered
    /// by package (see [`SkipSpec`]). Cumulative with a `[[check]]` entry's
    /// own `skip`.
    pub skip: Option<Vec<SkipSpec>>,
    /// `--include-ignored` (run `#[ignore]`d tests too).
    pub include_ignored: Option<bool>,
    /// libtest thread count for the profile's plain libtest sweeps: unset or
    /// 1 is serial under the per-test watchdog, 0 is libtest's default, N is
    /// `--test-threads=N`. A nextest sweep maps it onto the engine's in-flight
    /// count. A `parallel` entry never consults it - its budget decides - so
    /// any value over a parallel entry is a load-time error: `1` would
    /// promise a serial run the key does not control, any other value a
    /// tuning that does nothing. Merges through `extends`, and a child cannot
    /// unset an inherited value.
    pub test_threads: Option<u32>,
    /// Extra environment variables exported to the test process.
    pub env: Option<BTreeMap<String, String>>,
}

/// The `parallel` key on a `[[check]]` entry: run the sweep's test binaries
/// concurrently instead of letting cargo run them one after another.
///
/// The floor this exists to dissolve: cargo runs each test binary
/// sequentially, and `--test-threads` parallelizes only *within* a binary, so
/// a sweep's wall time cannot fall below the sum, over binaries, of each
/// binary's slowest test. A single-test binary contributes its full duration
/// because it has nobody to overlap with. Running the binaries concurrently
/// collapses that sum to a maximum.
///
/// # Why the budget counts tests, not binaries
///
/// `budget` is the number of tests allowed in flight across the whole sweep,
/// not the number of concurrent binaries. Binaries times `test_threads` is the
/// real in-flight count, and a key that named binaries would let a config ask
/// for seven binaries at eight threads - fifty-six concurrent tests - while
/// looking like it asked for seven. The number a project has already tuned is
/// the total, so the total is what the key takes: each binary claims a slice
/// of the budget and runs with a matching `--test-threads`.
///
/// # What it does not do
///
/// It does not isolate. Tests within one binary still share a process, which
/// is deliberate - a shared-process parallel lane is the only place the
/// process-global-state class (two tests contending over a global logger) is
/// visible at all. Process-per-test dissolves that contention along with the
/// bug's visibility; see `isolation = "process"` for the case where isolation
/// is what is actually wanted.
///
/// What it *adds* is exposure to **machine-global** state: several test
/// binaries at once is several processes at once, so a per-machine singleton
/// (a daemon holding an instance lock, a fixed socket path, a shared state
/// dir) becomes contended where a sequential lane never showed it. There is no
/// per-entry serial-group key for this, because the sweep list already
/// composes: `[[check]]` entries run strictly one after another, so a second
/// unfiltered entry with no `parallel` key is the serial lane, and the
/// enumerated `tests` list on the parallel entry is the opt-in.
///
/// Enumerate the parallel side and leave the complement unfiltered, never the
/// reverse: a binary added later then shows up serial and slow rather than
/// parallel and flaky, and a *stale* name in the enumerated list is a hard
/// cargo error (`no test target named X`) rather than a silent shrink.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParallelBinaries {
    /// Tests allowed in flight across the sweep. Each binary claims a share
    /// proportional to its recorded serial cost (`binary_timings::allocate`),
    /// at least one slot and at most its test count, and runs under
    /// `--test-threads=<claim>` for its whole run.
    ///
    /// Unset means **the physical cores sharing one last-level cache** - a
    /// full CCX/CCD on AMD, the die on Intel (see `crate::cpu_topology`).
    /// Capped by visible cgroup v2 CPU quotas when present.
    /// Not logical CPUs: two tests on the SMT siblings of one core contend
    /// for that core, and on a chiplet part two tests on separate dies pay
    /// fabric latency on every shared line. Both look like parallelism
    /// without delivering it, and a default that overstates the machine
    /// turns a lane meant to save wall time into one that spends it.
    ///
    /// `"cores"` means every physical core the process may run on, across
    /// cache domains, under the same affinity and quota caps: the spelling
    /// for a suite the one-domain default starves that must still follow the
    /// host, which a fixed number cannot.
    #[serde(default)]
    pub budget: Option<BudgetSpec>,
}

/// A `parallel.budget` value: a fixed count, or a host-relative policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetSpec {
    /// `budget = N`: exactly N tests in flight on every host, uncapped.
    Count(u32),
    /// `budget = "cores"`: every physical core available to the process.
    Cores,
}

impl<'de> Deserialize<'de> for BudgetSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = BudgetSpec;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a positive integer or \"cores\"")
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<BudgetSpec, E> {
                u32::try_from(v).map(BudgetSpec::Count).map_err(|_| {
                    E::custom(format!(
                        "budget {v} is out of range; expected a positive integer or \"cores\""
                    ))
                })
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<BudgetSpec, E> {
                u32::try_from(v).map(BudgetSpec::Count).map_err(|_| {
                    E::custom(format!(
                        "budget {v} is out of range; expected a positive integer or \"cores\""
                    ))
                })
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<BudgetSpec, E> {
                if v == "cores" {
                    Ok(BudgetSpec::Cores)
                } else {
                    Err(E::custom(format!(
                        "unknown budget \"{v}\"; expected a positive integer or \"cores\""
                    )))
                }
            }
        }
        d.deserialize_any(Visitor)
    }
}
/// The obligations a profile claim places on config validation and check
/// execution. Keep the complete-claim policy here so parsers and phases ask
/// the same named question instead of interpreting `Certifies::Complete`
/// independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Claim(Option<Certifies>);

impl Claim {
    pub(crate) const fn new(certifies: Option<Certifies>) -> Self {
        Self(certifies)
    }

    const fn is_complete(self) -> bool {
        matches!(self.0, Some(Certifies::Complete))
    }

    pub(crate) const fn allows_skipping_phases(self) -> bool {
        matches!(self.0, Some(Certifies::Partial))
    }

    pub(crate) const fn refuses_scoping(self) -> bool {
        self.is_complete()
    }

    pub(crate) const fn refuses_trailing_args(self) -> bool {
        self.is_complete()
    }

    pub(crate) const fn enumerates_universe(self) -> bool {
        self.is_complete()
    }

    pub(crate) const fn requires_attribution(self) -> bool {
        self.is_complete()
    }

    /// Whether a gate-priced phase with this cadence runs under this claim.
    pub(crate) fn runs(self, cadence: Cadence) -> bool {
        match cadence {
            Cadence::Off => false,
            Cadence::Gate => self.enumerates_universe(),
            Cadence::Always => true,
        }
    }
}

brokkr_policy::declare! {
    pub(crate) CONFIG_PARSER_POLICIES in "src/config_parts/check.rs" {
        /// Shortest test-name substring a `skip` / `only` filter may carry.
        ///
        /// A very short substring is a substring of nearly every test name, so it
        /// excludes (or selects) tests nobody chose while satisfying the coverage
        /// phase's alive-check vacuously - it always matches something. The floor is
        /// the cheap half of the same principle: the alive-check catches a filter that
        /// matches too little, this catches one that matches too much.
        ///
        /// Enforced at LOAD rather than in the coverage phase, deliberately. The
        /// coverage phase runs only under `certifies = "complete"`, so a floor living
        /// there would never see a filter on any other profile - and a degenerate
        /// filter is degenerate wherever it is declared. Loading is also where the
        /// config location is known exactly, without carrying provenance forward.
        ///
        /// The escape hatch for a genuinely broad filter is a longer substring, not an
        /// opt-in flag: no case has needed one, and a `broad = true` marker is config
        /// surface that would be copied more often than it is earned.
        const MIN_FILTER_LEN: Bytes(usize) = 4;
        "Minimum config filter length";
    }
}

/// Validate `exclude_tests` entries: target names or globs over the characters
/// a cargo target name and a glob use. The names are also interpolated into a
/// nextest filterset for the nextest lane, so anything else is refused rather
/// than escaped - a wrongly escaped exclusion silently changes what runs.
fn validate_exclude_tests(names: &[String], at: &str) -> Result<(), DevError> {
    for name in names {
        let ok = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*' | '?'));
        if !ok {
            return Err(DevError::Config(format!(
                "{at} has `exclude_tests` entry {name:?}; an entry is a test target name, or a \
                 glob over one using `*` and `?` (letters, digits, `_`, `-`)."
            )));
        }
    }
    Ok(())
}

/// Reject a degenerate `skip` / `only` substring. `at` names the config block.
fn validate_filter_floor(kind: &str, pattern: &str, at: &str) -> Result<(), DevError> {
    let trimmed = pattern.trim();
    if trimmed.chars().count() >= MIN_FILTER_LEN {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "{at} has `{kind}` filter \"{pattern}\", shorter than {MIN_FILTER_LEN} \
         characters. A substring that short matches nearly every test name, so \
         it suppresses (or selects) tests nobody chose while still matching \
         something - which is exactly what the coverage phase's alive-check \
         cannot detect. Write the longer substring you meant."
    )))
}

/// Parse the optional `[[check]]` array of tables.
///
/// Rejects:
/// - the legacy `[check]` singular table form (with `consumer_features`),
///   pointing the user at the migration path;
/// - duplicate `name` values across entries;
/// - empty `name` strings.
///
/// Returns an empty `Vec` when no `[[check]]` arrays are configured;
/// callers fall back to today's single `--all-features` sweep in that
/// case.
fn parse_check(table: &toml::map::Map<String, toml::Value>) -> Result<Vec<CheckEntry>, DevError> {
    let Some(value) = table.get("check") else {
        return Ok(Vec::new());
    };

    // [check] (singular table) is the old shape; reject loudly so a
    // stale brokkr.toml doesn't silently fall through to "no [[check]]
    // configured" behaviour and start running the wrong sweeps.
    if value.is_table() {
        return Err(DevError::Config(
            "[check] (table form) is no longer supported. Migrate to \
             one or more `[[check]]` array-of-table entries with \
             `name`, `features`, optional `no_default_features`, and \
             optional `build_packages`. See `brokkr man sweeps` for examples."
                .into(),
        ));
    }

    let entries: Vec<CheckEntry> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[check]]: {e}")))?;

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for entry in &entries {
        if !seen.insert(entry.name.as_str()) && !entry.name.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[[check]] has duplicate name '{}' - each entry must have a unique name.",
                entry.name
            )));
        }
        validate_check_entry(entry, "[[check]]")?;
    }
    Ok(entries)
}

/// Parse the optional `[[lint_sweep]]` array. Absent -> empty, and so is a
/// `[lint_sweep]` table: that key is claimed only when its value is not a
/// table ([`VALUE_KEYS`](super::keys::VALUE_KEYS)), so a hostname section of that name loads as it
/// always did. Each entry is validated as the test-free `[[check]]` entry of
/// its shape ([`LintSweep::as_check_entry`]).
///
/// Refused: a name used twice, or also used by a `[[check]]` entry (the two
/// share the run's sweep labels and `brokkr clippy --sweep`); a name holding
/// `/`, the separator of a lanes profile's `lane/entry` labels; and a `when =
/// "gate"` entry where no `[test.profiles.*]` declares `certifies =
/// "complete"`, since only a complete claim runs it.
fn parse_lint_sweeps(
    table: &toml::map::Map<String, toml::Value>,
    check: &[CheckEntry],
    test: Option<&TestConfig>,
) -> Result<Vec<LintSweep>, DevError> {
    let Some(value) = table.get("lint_sweep").filter(|value| !value.is_table()) else {
        return Ok(Vec::new());
    };
    let entries: Vec<LintSweep> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[lint_sweep]]: {e}")))?;
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for entry in &entries {
        validate_check_entry(&entry.as_check_entry(), "[[lint_sweep]]")?;
        if !seen.insert(entry.name.as_str()) {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] has duplicate name '{}' - each entry must have a unique name.",
                entry.name
            )));
        }
        if check.iter().any(|c| c.name == entry.name) {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] '{0}' has the name of a [[check]] entry; the two share the run's \
                 sweep labels and `brokkr clippy --sweep {0}`, so rename one.",
                entry.name
            )));
        }
        if entry.name.contains('/') {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] '{}' has a `/` in its name, the separator of a lanes profile's \
                 `lane/entry` sweep labels; pick a name without one.",
                entry.name
            )));
        }
    }
    let complete_declared = complete_profile_declared(test);
    if let Some(stranded) = entries
        .iter()
        .find(|e| e.when == Cadence::Gate && !complete_declared)
    {
        return Err(DevError::Config(format!(
            "[[lint_sweep]] '{0}' has when = \"gate\", but no [test.profiles.*] declares \
             certifies = \"complete\", so it would never run. Add a complete profile, or set \
             when = \"off\" and lint it on demand with `brokkr clippy --sweep {0}` (clippy only - \
             rustdoc has no on-demand runner for a lint sweep).",
            stranded.name
        )));
    }
    Ok(entries)
}

/// Reject any [`brokkr_child_env::RESERVED_SWEEP_ENV`] key in an env map that feeds a
/// sweep, **unconditionally** - not gated on `rustflags` being present, because
/// the hazard is the hand-set key itself: it defeats the per-sweep isolation
/// brokkr owns these keys for. cargo would build into one `CARGO_TARGET_DIR`
/// while `BROKKR_TEST_BIN_DIR` still points at another (a silent wrong-binary),
/// or a set `RUSTFLAGS` would drop the composed `--cfg` and a sim gate would
/// report green without its cfg. `at` labels the offending block.
fn reject_reserved_sweep_env(env: &BTreeMap<String, String>, at: &str) -> Result<(), DevError> {
    for &banned in brokkr_child_env::RESERVED_SWEEP_ENV {
        if env.contains_key(banned) {
            return Err(DevError::Config(format!(
                "{at} sets `env.{banned}`, a key brokkr composes itself (the \
                 sweep's target-dir / RUSTFLAGS isolation, or its own child \
                 protocol). A hand-set value either silently replaces the \
                 composed one (a wrong-binary BROKKR_TEST_BIN_DIR, or a dropped \
                 `--cfg`) or never takes effect. Remove it; pass extra rustc \
                 flags through a `[[check]]` entry's `rustflags` field, which \
                 auto-isolates the target dir."
            )));
        }
    }
    Ok(())
}

/// Each `required_tests` path is a whole test path, and no pair is listed twice.
fn validate_required_tests(required_tests: &[RequiredTest], at: &str) -> Result<(), DevError> {
    for (i, required) in required_tests.iter().enumerate() {
        // libtest lists no name with whitespace in it, so such a path could
        // only ever be missing.
        if required.test.is_empty() || required.test.chars().any(char::is_whitespace) {
            return Err(DevError::Config(format!(
                "{at} has `required_tests` test {:?}; write the test's whole path, as \
                 `cargo test -- --list` prints it.",
                required.test
            )));
        }
        if required_tests[..i].contains(required) {
            return Err(DevError::Config(format!(
                "{at} lists `{}` in {} twice in `required_tests`.",
                required.test, required.binary
            )));
        }
    }
    Ok(())
}

/// Validate one `[[check]]` entry's fields (name, package lists, env, and the
/// rustflags/filter fields). Split out of `parse_check` to keep that function
/// under the line ceiling; duplicate-name detection stays in the caller since
/// it is cross-entry. `section` names the table in messages: a `[[lint_sweep]]`
/// is validated as the test-free `[[check]]` entry of its shape.
fn validate_check_entry(entry: &CheckEntry, section: &str) -> Result<(), DevError> {
    if entry.name.trim().is_empty() {
        return Err(DevError::Config(format!(
            "{section} entry has empty `name` - every entry needs a label \
             used by output and by name references."
        )));
    }
    let at = format!("{section} entry '{}'", entry.name);
    for (field, values) in [
        ("packages", &entry.packages),
        ("test_exclude_packages", &entry.test_exclude_packages),
        ("build_packages", &entry.build_packages),
        ("rustflags", &entry.rustflags),
        ("tests", &entry.tests),
        ("exclude_tests", &entry.exclude_tests),
        ("skip", &entry.skip),
        ("only", &entry.only),
    ] {
        for v in values {
            if v.trim().is_empty() {
                return Err(DevError::Config(format!(
                    "{at} has a blank string in `{field}`."
                )));
            }
        }
    }
    validate_exclude_tests(&entry.exclude_tests, &at)?;
    validate_required_tests(&entry.required_tests, &at)?;
    for s in &entry.skip {
        validate_filter_floor("skip", s, &at)?;
    }
    for o in &entry.only {
        validate_filter_floor("only", o, &at)?;
    }
    // A budget of zero would run nothing while reading as "parallel on".
    // There is no "unlimited" spelling on purpose: the whole point of the key
    // is that the in-flight count is bounded by a number the project chose,
    // and an unbounded lane is the 56-concurrent-tests mistake the budget
    // exists to make unspellable. `"cores"` is bounded too: by the host's
    // physical cores, never its logical CPUs.
    if let Some(p) = &entry.parallel
        && p.budget == Some(BudgetSpec::Count(0))
    {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `parallel.budget = 0`; the budget is a \
             count of tests allowed in flight and must be at least 1.",
            entry.name
        )));
    }
    if !entry.packages.is_empty() && !entry.test_exclude_packages.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `packages` (-p scoping) and \
             `test_exclude_packages` (--workspace --exclude); they are \
             mutually exclusive test-selection modes.",
            entry.name
        )));
    }
    validate_check_entry_resolve(entry, &at)?;
    validate_check_entry_harness(entry)?;
    validate_check_entry_doc_only(entry)?;
    for key in entry.env.keys() {
        if key.trim().is_empty() {
            return Err(DevError::Config(format!("{at} has a blank `env` key.")));
        }
    }
    reject_reserved_sweep_env(&entry.env, &at)?;
    validate_check_entry_target(entry, &at)?;
    if entry.profile_required && entry.profile.is_none() {
        return Err(DevError::Config(format!(
            "{at} sets `profile_required = true` with no `profile`. The key says the sweep runs \
             only under its pinned profile - name it with `profile = \"dev\"` or \
             `profile = \"release\"`, or drop `profile_required`."
        )));
    }
    if entry.curated
        && entry.tests.is_empty()
        && !entry.lib_tests
        && entry.exclude_tests.is_empty()
        && entry.skip.is_empty()
        && entry.only.is_empty()
    {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `curated = true` but carries no \
             `tests`/`lib_tests`/`exclude_tests`/`skip`/`only` filters of its own. Curated means \"this \
             shape exists to run a hand-picked subset\"; an unfiltered entry \
             is a full sweep and must stay in the coverage universe - drop \
             `curated` or add the filters that define the subset.",
            entry.name
        )));
    }
    Ok(())
}

/// What `resolve`, or `feature_unification`, needs of the entry's packages.
fn validate_check_entry_resolve(entry: &CheckEntry, at: &str) -> Result<(), DevError> {
    // Package mode resolves ONE cargo invocation per selected package, so it
    // needs an explicit positive package set to enumerate. It is also what
    // keeps this pin and the parallel lane's workspace promotion from ever
    // being live at once: promotion requires an empty `packages`, so a
    // non-empty one makes the two mutually exclusive by construction rather
    // than by a runtime check that could be forgotten.
    if let Some(resolve) = entry.resolve {
        if entry.feature_unification != FeatureUnification::Auto {
            return Err(DevError::Config(format!(
                "{at} sets both `resolve` and `feature_unification`, which say the same thing. \
                 Keep `resolve`."
            )));
        }
        if resolve != Resolve::Workspace && entry.packages.is_empty() {
            return Err(DevError::Config(format!(
                "{at} sets `resolve = {:?}` with no `packages`; name the packages it resolves, or \
                 use `resolve = \"workspace\"`.",
                if resolve == Resolve::Group { "group" } else { "alone" }
            )));
        }
    }
    if entry.unification() == FeatureUnification::Package && entry.packages.is_empty() {
        return Err(DevError::Config(format!(
            "{at} sets `feature_unification = \"package\"` with no `packages`. \
             Package mode resolves each selected package on its own, so it needs an explicit \
             package list to resolve - name the package(s) whose install-shape you are checking."
        )));
    }
    // Contradictory selection models: package mode names packages positively
    // and resolves each alone, while `test_exclude_packages` is a
    // `--workspace --exclude` subtraction. The `packages` refusal above
    // already makes this unreachable, but the diagnostic is worth having
    // explicitly - the two keys read as compatible and are not.
    if entry.unification() == FeatureUnification::Package
        && !entry.test_exclude_packages.is_empty()
    {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `feature_unification = \"package\"` with \
             `test_exclude_packages`. Package mode selects packages positively and resolves each \
             one separately; `--workspace --exclude` is the opposite model. Use `packages`.",
            entry.name
        )));
    }
    Ok(())
}

/// The `target` key on one `[[check]]` entry: a bare triple name, and the one
/// source of the sweep's build target.
fn validate_check_entry_target(entry: &CheckEntry, at: &str) -> Result<(), DevError> {
    let Some(target) = &entry.target else {
        return Ok(());
    };
    // Spelling only: what a `{host_arch}` template names depends on the host,
    // and config load must not.
    if crate::target_platform::TargetSpec::parse(target).is_none() {
        return Err(DevError::Config(format!(
            "{at} sets `target = {target:?}`; it must be a bare target triple \
             such as \"x86_64-unknown-linux-musl\", or one opening with `{}` for the \
             host's architecture (\"{}-unknown-linux-musl\"). Custom .json target specs \
             are not supported.",
            crate::target_platform::HOST_ARCH,
            crate::target_platform::HOST_ARCH,
        )));
    }
    if entry.env.contains_key("CARGO_BUILD_TARGET") {
        return Err(DevError::Config(format!(
            "{at} sets both `target` and `env.CARGO_BUILD_TARGET`; `target` is \
             the sweep's build target. Drop the env key."
        )));
    }
    Ok(())
}

/// The `doc_only = true` composition rules on one `[[check]]` entry.
fn validate_check_entry_doc_only(entry: &CheckEntry) -> Result<(), DevError> {
    if !entry.doc_only {
        return Ok(());
    }
    // Doctests live in the `--doc` pseudo-target: no binaries to fan out
    // over, and nextest never executes them.
    if entry.parallel.is_some() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `doc_only` and `parallel`; doctests have no test \
             binaries to fan out over. Drop one.",
            entry.name
        )));
    }
    if entry.harness == Harness::Nextest {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `doc_only` and `harness = \"nextest\"`; nextest \
             never executes doctests. Drop one.",
            entry.name
        )));
    }
    // `--doc` is exclusive in cargo: it cannot combine with any other target
    // selector, so a doc-only entry owns target selection outright.
    if !entry.tests.is_empty() || entry.lib_tests || !entry.exclude_tests.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `doc_only` with `tests`/`lib_tests`/`exclude_tests`; \
             cargo's `--doc` cannot combine with other target selectors, and a doc-only run \
             has no test binaries to exclude. Scope with `packages` or features instead.",
            entry.name
        )));
    }
    // Doctests cannot be enumerated (rustdoc has no stable listing contract),
    // so a filter on a doc-only entry could never be audited for liveness -
    // a dead one would silently widen or narrow the doctest run forever.
    if !entry.skip.is_empty() || !entry.only.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `doc_only` with `skip`/`only` filters; doctests cannot \
             be enumerated, so these filters could never be checked for liveness. Scope with \
             `packages` or features instead.",
            entry.name
        )));
    }
    if !entry.required_tests.is_empty() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets `doc_only` with `required_tests`; a doc-only run has no \
             test binaries, so it can never run one of them. Put the key on an entry that runs \
             the tests.",
            entry.name
        )));
    }
    Ok(())
}

/// The `harness = "nextest"` composition rules on one `[[check]]` entry.
fn validate_check_entry_harness(entry: &CheckEntry) -> Result<(), DevError> {
    if entry.harness != Harness::Nextest {
        if entry.fail_fast.is_some() {
            return Err(DevError::Config(format!(
                "[[check]] entry '{}' sets `fail_fast` without `harness = \"nextest\"`; only \
                 the nextest lane reads it. Drop the key.",
                entry.name
            )));
        }
        return Ok(());
    }
    // Two execution owners cannot share one sweep: nextest schedules its own
    // process-per-test concurrency, so brokkr's binary fan-out has nothing to
    // add and the two would fight over the machine.
    if entry.parallel.is_some() {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' sets both `harness = \"nextest\"` and `parallel`; nextest \
             already runs tests concurrently (process-per-test, `.config/nextest.toml` \
             test-threads). Drop one.",
            entry.name
        )));
    }
    // Package mode plans one cargo resolution per package; the nextest lane
    // hands the whole build to one nextest invocation and has no per-package
    // plan. Refused rather than approximated.
    if entry.unification() == FeatureUnification::Package {
        return Err(DevError::Config(format!(
            "[[check]] entry '{}' combines `harness = \"nextest\"` with \
             `resolve = \"alone\"` (or `feature_unification = \"package\"`); the nextest lane runs one build per sweep and \
             cannot deliver per-package resolutions. Use a libtest entry for the package-mode \
             shape.",
            entry.name
        )));
    }
    Ok(())
}

/// Parse the optional `[test]` section from the root table.
///
/// Also detects the previous `[test.sweeps.*]` shape, now represented by
/// `[[check]]` entries referenced from `[test.profiles.*].sweeps`.
fn parse_test(table: &toml::map::Map<String, toml::Value>) -> Result<Option<TestConfig>, DevError> {
    let Some(value) = table.get("test") else {
        return Ok(None);
    };
    if let Some(t) = value.as_table()
        && t.contains_key("sweeps")
    {
        return Err(DevError::Config(
            "[test.sweeps] is no longer supported. Sweeps are now declared \
             as `[[check]]` array-of-table entries that profiles reference \
             by name in `[test.profiles.<name>].sweeps`."
                .into(),
        ));
    }
    let mut config: TestConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("test: {e}")))?;
    // The member-check phase was once `install_feature`; a profile written
    // against that name keeps skipping the same phase.
    for def in config.profiles.values_mut() {
        for phase in def.skip_phases.iter_mut().flatten() {
            if phase == "install_feature" {
                "member_check".clone_into(phase);
            }
        }
    }
    Ok(Some(config))
}

/// Parse the `[[quarantine]]` array (absent -> empty). Shape rules are
/// enforced here so a malformed ledger never reaches the coverage phase:
/// exactly one of `pattern`/`category`, non-empty `issue` and `reason`,
/// and `"doctests"` as the only category.
fn parse_quarantine(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<QuarantineEntry>, DevError> {
    let Some(value) = table.get("quarantine") else {
        return Ok(Vec::new());
    };
    let entries: Vec<QuarantineEntry> = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[[quarantine]]: {e}")))?;
    for (i, q) in entries.iter().enumerate() {
        let label = q.issue.trim();

        if q.pattern.is_some() == q.category.is_some() {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: set exactly one of `pattern` (a test-name \
                 substring) or `category`."
            )));
        }
        if q.pattern.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `pattern` is empty - it would match every test."
            )));
        }
        if let Some(cat) = &q.category
            && cat != "doctests"
        {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: unknown category '{cat}'. The only \
                 category is \"doctests\"."
            )));
        }

        if q.package.is_some() && q.pattern.is_none() {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `package` only qualifies a `pattern` \
                 entry."
            )));
        }
        if q.package.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `package` is empty."
            )));
        }
        if label.is_empty() || q.reason.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[[quarantine]] entry {i}: `issue` and `reason` are required - an \
                 unjustified quarantine is a graveyard with good manners."
            )));
        }
    }
    Ok(entries)
}

/// Validate a profile's `skip_phases`: it is a permission the `partial` claim
/// grants (a profile without `certifies = "partial"` may not skip phases), and
/// every named phase must be real AND skippable. `prepare` and `coverage` are
/// real (valid `failed_phase`s) but not skippable - they run only under a
/// complete claim, the opposite of the partial one `skip_phases` requires, so
/// skipping either is a guaranteed no-op and is rejected loudly rather than
/// announced.
fn validate_skip_phases(profile_name: &str, def: &ProfileDef) -> Result<(), DevError> {
    let Some(phases) = &def.skip_phases else {
        return Ok(());
    };
    if !Claim::new(def.certifies).allows_skipping_phases() {
        return Err(DevError::Config(format!(
            "[test.profiles.{profile_name}] sets `skip_phases` without \
             `certifies = \"partial\"`. Skipping phases is a permission \
             the partial claim grants; a complete or unclaimed profile \
             may not skip phases."
        )));
    }
    // Both universes come from the check phase type, so a renamed phase
    // cannot drift a second hard-coded list out of sync.
    let skippable = skippable_phase_names;
    for p in phases {
        if phase_names().any(|n| n == p.as_str()) && !skippable().any(|n| n == p.as_str()) {
            return Err(DevError::Config(format!(
                "[test.profiles.{profile_name}] skip_phases entry '{p}' \
                 cannot be skipped: it runs only under `certifies = \
                 \"complete\"`, while skip_phases requires `certifies = \
                 \"partial\"` - skipping it would do nothing. Remove it."
            )));
        }
        if !skippable().any(|n| n == p.as_str()) {
            return Err(DevError::Config(format!(
                "[test.profiles.{profile_name}] skip_phases entry '{p}' \
                 is not a skippable check phase. Valid phases: {}.",
                skippable().collect::<Vec<_>>().join(", ")
            )));
        }
    }
    Ok(())
}

/// Cross-check that every sweep name referenced by a profile resolves
/// to a `[[check]]` entry. Catches typos at parse time instead of at
/// `brokkr check --profile` time.
#[allow(clippy::too_many_lines)]
fn validate_check_against_test(
    check: &[CheckEntry],
    test: Option<&TestConfig>,
) -> Result<(), DevError> {
    let Some(t) = test else {
        return Ok(());
    };
    // A `parallel` sweep fans out over test BINARIES, and doctests have none -
    // they live in cargo's `--doc` pseudo-target. So doctests need at least
    // one entry without `parallel` to run under.
    //
    // The condition is "NOWHERE to run them", not "any parallel entry
    // exists". An earlier version tested the latter while its message told
    // the reader to add a serial sibling - so the remedy it named did not
    // clear it, and the only way out was `doctests = false` plus a
    // quarantine, which the complete-profile gate then correctly calls an
    // unaudited gap. A config that offers an escape must honour it; the
    // check and its message have to be the same check.
    if t.doctests
        && !check.is_empty()
        && check
            .iter()
            .all(|e| e.parallel.is_some() || e.harness == Harness::Nextest)
    {
        return Err(DevError::Config(
            "[test] doctests = true, but every [[check]] entry sets \
             `parallel` or `harness = \"nextest\"`. A parallel sweep fans out \
             over test binaries and doctests have none, and nextest never \
             executes doctests - so there is nowhere for them to run outside a \
             complete claim. Add a plain libtest [[check]] entry, or set doctests = \
             false: a `certifies = \"complete\"` profile runs every tested build's \
             doctests either way, in the doctest carriers it derives."
                .into(),
        ));
    }
    // `default_profile` must name an existing profile - catch a typo at load
    // time instead of at `brokkr check` time. (Checked even when `profiles` is
    // empty: a `default_profile` set with no profiles defined is always wrong.)
    if let Some(default) = &t.default_profile
        && !t.profiles.contains_key(default.as_str())
    {
        return Err(DevError::Config(format!(
            "[test].default_profile = '{default}' names no `[test.profiles.*]` entry."
        )));
    }
    // `gate_profile` must name an existing profile, and that profile must
    // certify "complete": `--gate` exists to be the invocation whose green
    // may be treated as a gate result, so a gate resolving to a partial
    // (or unaccounted legacy) profile is rejected at load time.
    if let Some(gate) = &t.gate_profile {
        let Some(def) = t.profiles.get(gate.as_str()) else {
            return Err(DevError::Config(format!(
                "[test].gate_profile = '{gate}' names no `[test.profiles.*]` entry."
            )));
        };
        if !Claim::new(def.certifies).enumerates_universe() {
            return Err(DevError::Config(format!(
                "[test].gate_profile = '{gate}' must name a profile with \
                 `certifies = \"complete\"` - the gate invocation is exactly \
                 the run whose green is allowed to mean \"ready\"."
            )));
        }
    }
    // A doctests quarantine is a complete claim's: it suppresses the doctest
    // carriers the claim derives, whatever `[test] doctests` says (that flag
    // governs inline doctests outside a complete claim only), so neither
    // combination of the two is stale at load.
    if t.profiles.is_empty() {
        return Ok(());
    }
    let names: BTreeSet<&str> = check.iter().map(|e| e.name.as_str()).collect();
    for (profile_name, def) in &t.profiles {
        let claim = Claim::new(def.certifies);
        // A profile's `env` reaches the sweep too (`build_resolved_sweep`
        // merges it into `sweep.env`, which then wins over the composed
        // isolation in `merged_env`), so the same reserved keys are rejected
        // here as on a `[[check]]` entry - a profile-set CARGO_TARGET_DIR or
        // RUSTFLAGS would silently redirect the build past the isolation.
        if let Some(env) = &def.env {
            reject_reserved_sweep_env(env, &format!("[test.profiles.{profile_name}]"))?;
        }
        // A profile's `extends` target must itself be a defined profile.
        if let Some(parent) = &def.extends
            && !t.profiles.contains_key(parent.as_str())
        {
            return Err(DevError::Config(format!(
                "[test.profiles.{profile_name}] extends '{parent}', \
                 but no `[test.profiles.*]` entry with that name exists."
            )));
        }
        validate_skip_phases(profile_name, def)?;
        let at = format!("[test.profiles.{profile_name}]");
        validate_exclude_tests(def.exclude_tests.as_deref().unwrap_or_default(), &at)?;
        for o in def.only.iter().flatten() {
            validate_filter_floor("only", o, &at)?;
        }
        for spec in def.skip.iter().flatten() {
            match spec {
                SkipSpec::Name(s) => validate_filter_floor("skip", s, &at)?,
                // The package half is an exact name, not a substring; only
                // the pattern half can be degenerate.
                SkipSpec::Qualified(q) => validate_filter_floor("skip", &q.pattern, &at)?,
            }
        }
        // A `lanes` profile is a list of runs, not a merged run: it carries
        // no run-shaping fields of its own, its lanes exist, don't nest,
        // and don't declare claims of their own.
        if let Some(lanes) = &def.lanes {
            validate_lanes_profile(profile_name, def, lanes, t)?;
        }
        // A "complete" profile's load-time rules; the finer-grained
        // narrowing (`skip`/`only`) is audited at run time by the coverage
        // phase against `[[quarantine]]`. A lanes profile was already
        // checked per-lane above.
        if claim.enumerates_universe() && def.lanes.is_none() {
            validate_complete_profile(profile_name, def)?;
        }
        // The universe of a complete profile is every `[[check]]` entry, not
        // its own sweep list - checked once at the certifying-profile level
        // (a single lane referencing a subset is correct; the composed
        // profile's union must be total).
        if claim.enumerates_universe() {
            validate_complete_universe(profile_name, t, check)?;
        }
        let Some(sweeps) = &def.sweeps else {
            continue;
        };
        for sweep in sweeps {
            if !names.contains(sweep.as_str()) {
                return Err(DevError::Config(format!(
                    "[test.profiles.{profile_name}] references sweep '{sweep}', \
                     but no `[[check]]` entry with that name exists."
                )));
            }
        }
    }
    let resolved_profiles = crate::profile::resolve_profiles_for_validation(t, check)?;
    validate_complete_test_threads(t, &resolved_profiles)?;
    Ok(())
}

/// A complete claim cannot attribute a plain libtest sweep run with cargo-
/// mediated parallelism (`test_threads` other than 1): every test shares one
/// output stream. Preparation refuses such a lane too, but only after clippy
/// and every build - and then nothing runs. Decided here from the config
/// alone, naming the profile and entry to change. Parallel-binaries, nextest
/// and doc-only entries carry their own concurrency and are not affected
/// (a count over a parallel entry is refused for every profile, in
/// `LaneExec::resolve`, before this runs).
fn validate_complete_test_threads(
    t: &TestConfig,
    resolved_profiles: &BTreeMap<String, Vec<crate::profile::SweepDecl>>,
) -> Result<(), DevError> {
    for (claim, def) in &t.profiles {
        if !Claim::new(def.certifies).requires_attribution() {
            continue;
        }
        let mut runs: BTreeSet<String> = BTreeSet::new();
        collect_run_profiles(&t.profiles, claim, &mut BTreeSet::new(), &mut runs);
        for run in &runs {
            let mut serial = BTreeSet::new();
            let mut configured_threads = None;
            for sweep in resolved_profiles.get(run).into_iter().flatten() {
                if let crate::profile::LaneExec::Serial { threads } = sweep.lane_exec()
                    && threads.is_cargo_mediated()
                {
                    configured_threads = threads.configured_count();
                    serial.insert(sweep.entry_name.clone());
                }
            }
            if serial.is_empty() {
                continue;
            }
            return Err(DevError::Config(format!(
                "[test.profiles.{run}] sets `test_threads = {}` and runs the libtest \
                 [[check]] entr{} {}, which [test.profiles.{claim}] certifies \"complete\". \
                 Cargo-mediated parallelism shares one output stream across tests and \
                 harnesses, so those executions cannot be attributed. Either drop \
                 `test_threads` from [test.profiles.{run}] or move {} to a profile without \
                 it; then `parallel = {{ budget = N }}` on {} is the concurrency the claim \
                 can attribute (a profile carrying `test_threads` may not reference a \
                 parallel entry). Either way the claim still runs the entry's doctests, in \
                 the doctest carrier it derives for a tested build no `doc_only` entry \
                 carries.",
                configured_threads.unwrap_or_default(),
                if serial.len() == 1 { "y" } else { "ies" },
                serial
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", "),
                if serial.len() == 1 { "it" } else { "them" },
                if serial.len() == 1 {
                    "the entry"
                } else {
                    "each entry"
                },
            )));
        }
    }
    Ok(())
}

/// The non-lanes profiles `name` runs: itself, or its lanes, recursively.
fn collect_run_profiles(
    profiles: &BTreeMap<String, ProfileDef>,
    name: &str,
    visited: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    if !visited.insert(name.to_owned()) {
        return;
    }
    match profiles.get(name).and_then(|d| d.lanes.as_ref()) {
        Some(lanes) => {
            for lane in lanes {
                collect_run_profiles(profiles, lane, visited, out);
            }
        }
        None => {
            out.insert(name.to_owned());
        }
    }
}

/// Composition rules for a `lanes` profile,
/// fixed at load time so implementation details never decide them: no
/// run-shaping fields beside `lanes`, every lane exists, lanes don't nest,
/// and a lane never declares `certifies` (the claim belongs to the
/// composing profile). Under a `complete` claim, every lane must
/// also pass [`validate_complete_profile`] itself.
fn validate_lanes_profile(
    name: &str,
    def: &ProfileDef,
    lanes: &[String],
    t: &TestConfig,
) -> Result<(), DevError> {
    if lanes.is_empty() {
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] declares `lanes = []` - list at least one \
             profile to compose."
        )));
    }
    if def.sweeps.is_some()
        || def.tests.is_some()
        || def.lib_tests.is_some()
        || def.exclude_tests.is_some()
        || def.only.is_some()
        || def.skip.is_some()
        || def.include_ignored.is_some()
        || def.test_threads.is_some()
        || def.isolation.is_some()
        || def.env.is_some()
        || def.extends.is_some()
    {
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] combines `lanes` with run-shaping fields. \
             A lanes profile is a list of runs, not a merged run: it may carry \
             only `lanes`, `certifies`, `skip_phases`, and `description` - \
             put sweeps/filters/env on the lane profiles themselves."
        )));
    }
    for lane in lanes {
        let Some(lane_def) = t.profiles.get(lane.as_str()) else {
            return Err(DevError::Config(format!(
                "[test.profiles.{name}] references lane '{lane}', but no \
                 `[test.profiles.*]` entry with that name exists."
            )));
        };
        if lane_def.certifies.is_some() {
            return Err(DevError::Config(format!(
                "[test.profiles.{name}] lane '{lane}' declares `certifies`. \
                 Certification belongs to the composing profile; a lane is a \
                 run, not a claim."
            )));
        }
        if lane_def.lanes.is_some() {
            return Err(DevError::Config(format!(
                "[test.profiles.{name}] lane '{lane}' has lanes of its own - \
                 lanes do not nest."
            )));
        }
        if Claim::new(def.certifies).enumerates_universe() {
            validate_complete_profile(lane, lane_def).map_err(|e| match e {
                DevError::Config(msg) => DevError::Config(format!(
                    "[test.profiles.{name}] certifies \"complete\" via lanes: {msg}"
                )),
                other => other,
            })?;
        }
    }
    Ok(())
}

/// A `certifies = "complete"` profile's load-time rules. Libtest-level
/// narrowing (`skip` / `only` / `tests` / `include_ignored`) is legal and audited
/// at run time by the coverage phase - every non-run (sweep, test) pair
/// must be quarantined or the check fails as orphaned. What remains
/// structural: no `extends` (an inherited filter set defeats an explicit
/// claim). Doctests need no load-time rule here: a complete run derives a
/// carrier for every tested build no `doc_only` entry carries (or a
/// `[[quarantine]] category = "doctests"` entry suppresses them), and which
/// builds reach a doctested library is a cargo metadata fact, known only
/// when the run plans.
fn validate_complete_profile(name: &str, def: &ProfileDef) -> Result<(), DevError> {
    if def.extends.is_some() {
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] cannot back a \"complete\" claim: uses `extends` (an \
             inherited filter set defeats an explicit claim)."
        )));
    }
    Ok(())
}

/// The `[[check]]` entry names a profile's runs reference, following
/// `lanes` (union across every lane) and `extends` (the closest `sweeps`
/// in the chain wins, matching resolution). A visited set guards against a
/// `lanes` cycle, and the inner walk against an `extends` cycle, so a
/// malformed config cannot spin here ahead of the resolver's own checks.
/// `brokkr check --audit` unions it over every profile.
pub(crate) fn referenced_check_entries(
    profiles: &BTreeMap<String, ProfileDef>,
    name: &str,
    visited: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    if !visited.insert(name.to_owned()) {
        return;
    }
    let Some(def) = profiles.get(name) else {
        return;
    };
    if let Some(lanes) = &def.lanes {
        for lane in lanes {
            referenced_check_entries(profiles, lane, visited, out);
        }
        return;
    }
    // Non-lanes: the effective sweep list is the closest `sweeps` up the
    // `extends` chain (child replaces parent), so walk until one is found.
    let mut cur = Some(name);
    let mut chain_seen: BTreeSet<&str> = BTreeSet::new();
    while let Some(n) = cur {
        if !chain_seen.insert(n) {
            break;
        }
        let Some(d) = profiles.get(n) else {
            break;
        };
        if let Some(sweeps) = &d.sweeps {
            for s in sweeps {
                out.insert(s.clone());
            }
            break;
        }
        cur = d.extends.as_deref();
    }
}

/// The universe of a `complete` profile is every `[[check]]` entry, not its
/// own sweep list. If the universe were the
/// sweeps a lane happens to reference, an entry no lane names would be
/// enumerated nowhere and the coverage audit would print `0 orphaned` over
/// tests that never ran - the exact hole the audit exists to close. Every
/// `[[check]]` entry is unconditional, so a complete profile must reference
/// every one. An omission is a resolve-time error. `curated = true` entries
/// are exempt: a curated
/// entry's non-run pairs are outside the universe by declaration, so an
/// unreferenced one certifies nothing without running it - which is what
/// lets a curated subset live in its own deliberately-run profile while a
/// complete gate exists.
fn validate_complete_universe(
    name: &str,
    t: &TestConfig,
    check: &[CheckEntry],
) -> Result<(), DevError> {
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    referenced_check_entries(&t.profiles, name, &mut visited, &mut referenced);
    let unreferenced: Vec<&str> = check
        .iter()
        .filter(|e| !e.curated)
        .map(|e| e.name.as_str())
        .filter(|n| !referenced.contains(*n))
        .collect();
    if !unreferenced.is_empty() {
        let (entry_word, it_word) = if unreferenced.len() == 1 {
            ("entry", "it")
        } else {
            ("entries", "them")
        };
        return Err(DevError::Config(format!(
            "[test.profiles.{name}] cannot back a \"complete\" claim: [[check]] \
             {entry_word} {} referenced by no sweep or lane. The universe of a \
             complete profile is every [[check]] entry - an unreferenced entry \
             is enumerated nowhere, so its tests would be certified without \
             running. Reference {it_word} from a lane, mark {it_word} \
             `curated = true` (a filtered hand-picked subset, outside the \
             universe), or delete the entry.",
            unreferenced.join(", "),
        )));
    }
    Ok(())
}

/// A cargo feature-unification mode, with brokkr's `auto` policy resolved
/// away. This is what actually reaches an argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CargoUnification {
    Selected,
    Workspace,
    Package,
}

impl CargoUnification {
    /// The value as cargo spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::Workspace => "workspace",
            Self::Package => "package",
        }
    }

    /// The argv fragment that pins this mode. Both halves are required:
    /// the config key is unstable, so the `-Z` must accompany it unless the
    /// consuming repo carries `[unstable] feature-unification = true` - and
    /// relying on that is the same class of ambient accident this mode
    /// exists to catch.
    pub fn cargo_args(self) -> [String; 3] {
        [
            "-Zfeature-unification".into(),
            "--config".into(),
            format!("resolver.feature-unification=\"{}\"", self.as_str()),
        ]
    }
}

/// The resolved unification policy for one sweep in one invocation.
///
/// `Ambient` is not a cargo mode - it is the absence of a pin, which leaves
/// whatever the config chain says in force. Keeping it distinct from
/// `Pinned(Selected)` is what lets `auto` preserve existing behaviour byte
/// for byte while explicit `selected` makes a real promise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectiveUnification {
    /// No pin. The default, and what `auto` resolves to outside the parallel
    /// lane's promotion - i.e. what every sweep did before this key existed.
    #[default]
    Ambient,
    Pinned(CargoUnification),
}

impl EffectiveUnification {
    /// The argv fragment, empty when nothing is pinned.
    pub fn cargo_args(self) -> Vec<String> {
        match self {
            Self::Ambient => Vec::new(),
            Self::Pinned(mode) => mode.cargo_args().to_vec(),
        }
    }

    /// Whether this mode requires one cargo resolution per package.
    pub fn is_per_package(self) -> bool {
        self == Self::Pinned(CargoUnification::Package)
    }

    /// How the mode reads in a run line. `Ambient` prints nothing - it is
    /// the status quo and naming it on every line would be noise.
    pub fn describe(self) -> Option<&'static str> {
        match self {
            Self::Ambient => None,
            Self::Pinned(mode) => Some(mode.as_str()),
        }
    }
}

impl CheckEntry {
    /// The entry's `profile` and `profile_required` as one value. Loading
    /// refuses `profile_required` without a `profile`, the one pair this
    /// would otherwise have to drop.
    pub fn profile_pin(&self) -> ProfilePin {
        match (self.profile, self.profile_required) {
            (None, _) => ProfilePin::Unset,
            (Some(p), false) => ProfilePin::Pinned(p),
            (Some(p), true) => ProfilePin::Required(p),
        }
    }
}

impl SweepProfile {
    /// The profile's name as the config spells it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Release => "release",
        }
    }

    /// The subdirectory of `target/` this profile's artifacts land in -
    /// what `BROKKR_TEST_BIN_DIR` must point at.
    pub fn target_subdir(self) -> &'static str {
        match self {
            Self::Dev => "debug",
            Self::Release => "release",
        }
    }

    /// The cargo argv fragment that selects this profile. Dev is cargo's
    /// default and needs no flag.
    #[cfg(test)]
    pub fn cargo_args(self) -> Vec<String> {
        crate::build_purpose::profile_args(
            crate::build_purpose::Purpose::Check,
            &crate::build_purpose::Profile::from(self),
        )
    }
}

/// Stable key suffix for sweeps with the same configured rustflags tokens.
/// An empty list adds no rustflags isolation.
/// The suffix addresses the sweep recipe. Cargo fingerprints the effective
/// compiler flags inside that directory, including placement and lint allows.
pub fn rustflags_target_key(rustflags: &[String]) -> Option<String> {
    (!rustflags.is_empty())
        .then(|| crate::target_namespace::RustflagsKeyDomain::Sweep.key(rustflags))
}

impl ParallelBinaries {
    /// Keep the configured policy through profile resolution and validation.
    pub fn lane_budget(self) -> LaneBudget {
        match self.budget {
            Some(BudgetSpec::Count(n)) => LaneBudget::Fixed(n),
            None => LaneBudget::CacheDomain,
            Some(BudgetSpec::Cores) => LaneBudget::Cores,
        }
    }
}

/// A parallel lane's concurrency policy, before consulting the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneBudget {
    Fixed(u32),
    CacheDomain,
    Cores,
}

impl LaneBudget {
    #[cfg(test)]
    pub fn fixed(count: u32) -> Self {
        Self::Fixed(count)
    }

    /// The in-flight count and the plan line's provenance suffix.
    pub(crate) fn resolve(self) -> (u32, String) {
        match self {
            Self::Fixed(count) => (count, String::new()),
            Self::CacheDomain => self.probed(crate::cpu_topology::current().cache_domain),
            Self::Cores => self.probed(crate::cpu_topology::current().all_cores),
        }
    }

    fn probed(self, probe: crate::cpu_topology::CoreProbe) -> (u32, String) {
        let source = match self {
            Self::Fixed(count) => return (count, String::new()),
            Self::CacheDomain if probe.topology_fallback => {
                "parallelism fallback; no usable topology"
            }
            Self::CacheDomain if !probe.cache_domain_detected => {
                "physical cores; no usable L3 domain"
            }
            Self::CacheDomain => "cache domain",
            Self::Cores if probe.topology_fallback => "cores; no usable topology",
            Self::Cores => "cores",
        };
        let mut suffix = format!(" ({source}");
        if probe.budget < probe.counted {
            suffix.push_str(&format!("; quota capped from {}", probe.counted));
        }
        suffix.push(')');
        (probe.budget, suffix)
    }
}

#[cfg(test)]
mod lane_budget_tests {
    use super::*;
    use crate::cpu_topology::CoreProbe;

    #[test]
    fn default_budget_names_the_count_it_used() {
        let budget = LaneBudget::CacheDomain;
        let l3 = CoreProbe {
            budget: 4,
            counted: 4,
            cache_domain_detected: true,
            quota: None,
            topology_fallback: false,
        };
        assert_eq!(budget.probed(l3), (4, " (cache domain)".into()));
        let physical = CoreProbe {
            budget: 4,
            counted: 8,
            cache_domain_detected: false,
            quota: Some(4),
            topology_fallback: false,
        };
        assert_eq!(
            budget.probed(physical),
            (
                4,
                " (physical cores; no usable L3 domain; quota capped from 8)".into()
            )
        );
        let fallback = CoreProbe {
            cache_domain_detected: false,
            topology_fallback: true,
            ..l3
        };
        assert_eq!(
            budget.probed(fallback),
            (4, " (parallelism fallback; no usable topology)".into())
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::needless_pass_by_value,
        clippy::useless_vec
    )]
    use super::*;
    use crate::config::test_support::*;

    #[test]
    fn parse_check_rejects_packages_and_test_exclude_together() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[[check]]\nname = \"x\"\npackages = [\"a\"]\ntest_exclude_packages = [\"b\"]\n",
        )
        .unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("mutually exclusive"), "got: {err}");
    }

    fn check_table(body: &str) -> toml::map::Map<String, toml::Value> {
        toml::from_str(&format!("[[check]]\nname = \"x\"\n{body}")).unwrap()
    }

    #[test]
    fn target_selection_keys_compose_with_the_entry_rules() {
        // A lib selection is a filter `curated` accepts...
        assert!(parse_check(&check_table("lib_tests = true\ncurated = true\n")).is_ok());
        assert!(
            parse_check(&check_table(
                "exclude_tests = [\"slow_*\"]\ncurated = true\n"
            ))
            .is_ok()
        );
        // ...and `--doc` combines with neither selector nor exclusion.
        for body in ["lib_tests = true\n", "exclude_tests = [\"slow\"]\n"] {
            let err = parse_check(&check_table(&format!("doc_only = true\n{body}")))
                .unwrap_err()
                .to_string();
            assert!(err.contains("doc_only"), "got: {err}");
        }
        // An exclusion is a target name or a glob over one, nothing a nextest
        // filterset would have to escape.
        let err = parse_check(&check_table("exclude_tests = [\"a)|all(\"]\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("exclude_tests"), "got: {err}");
    }

    #[test]
    fn required_tests_name_a_binary_and_a_whole_path() {
        let entry = |list: &str| parse_check(&check_table(&format!("required_tests = [{list}]\n")));
        let checks = entry(
            "{ binary = \"core\", test = \"vm::t\" }, { binary = \"core::cli\", test = \"t\" }, \
             { binary = \"core::bin/tool\", test = \"t\" }",
        )
        .unwrap();
        let seen: Vec<_> = checks[0]
            .required_tests
            .iter()
            .map(|r| (r.binary.kind, r.binary.target.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [("lib", None), ("test", Some("cli")), ("bin", Some("tool"))]
        );
        for r in &checks[0].required_tests {
            let id = r.binary.to_string();
            assert_eq!(RequiredBinary::try_from(id).unwrap(), r.binary);
        }
        for bad in [
            "{ binary = \"\", test = \"t\" }",
            "{ binary = \"core::\", test = \"t\" }",
            "{ binary = \"core::lib/core\", test = \"t\" }",
            "{ binary = \"core::a::b\", test = \"t\" }",
            "{ binary = \"core::cli*\", test = \"t\" }",
            "{ binary = \"core\", test = \"\" }",
            "{ binary = \"core\", test = \"two words\" }",
            "{ binary = \"core\" }",
            "{ target = \"lib\", binary = \"core\", test = \"t\" }",
            "{ binary = \"core\", test = \"t\" }, { binary = \"core\", test = \"t\" }",
        ] {
            assert!(entry(bad).is_err(), "{bad}");
        }
        // Needs no filter beside it, and has nothing to run on a doc entry.
        let doc = "doc_only = true\nrequired_tests = [{ binary = \"core\", test = \"t\" }]\n";
        let err = parse_check(&check_table(doc)).unwrap_err().to_string();
        assert!(err.contains("required_tests"), "{err}");
    }

    #[test]
    fn parse_check_rejects_unfiltered_curated_entry() {
        // Curated means "a hand-picked subset"; without its own filters the
        // entry is a full sweep that would silently drop out of the coverage
        // universe.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[[check]]\nname = \"sim-live\"\ncurated = true\n").unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("curated"), "got: {err}");

        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[[check]]\nname = \"sim-live\"\ncurated = true\nonly = [\"targeted\"]\n",
        )
        .unwrap();
        assert!(parse_check(&table).unwrap()[0].curated);
    }

    #[test]
    fn parse_check_rejects_package_unification_without_packages() {
        // Package mode resolves one cargo invocation per selected package, so
        // an empty package list gives it nothing to resolve. The refusal is
        // also what keeps this pin and the parallel lane's workspace promotion
        // from ever being live at once: promotion requires an empty
        // `packages`, so a non-empty one makes them exclusive by construction.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[[check]]\nname = \"daemon\"\nfeature_unification = \"package\"\n")
                .unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("no `packages`"), "got: {err}");

        // With a package list it parses, and the other three values are
        // accepted unconditionally - only `package` carries this requirement.
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[[check]]\nname = \"daemon\"\npackages = [\"d\"]\nfeature_unification = \"package\"\n",
        )
        .unwrap();
        assert_eq!(
            parse_check(&table).unwrap()[0].feature_unification,
            FeatureUnification::Package
        );
        for value in ["auto", "selected", "workspace"] {
            let src = format!("[[check]]\nname = \"x\"\nfeature_unification = \"{value}\"\n");
            let table: toml::map::Map<String, toml::Value> = toml::from_str(&src).unwrap();
            assert!(parse_check(&table).is_ok(), "{value} must parse bare");
        }
    }

    #[test]
    fn resolve_says_which_packages_resolve_together() {
        let parse = |body: &str| {
            let table: toml::map::Map<String, toml::Value> =
                toml::from_str(&format!("[[check]]\nname = \"x\"\n{body}")).unwrap();
            parse_check(&table)
        };
        for (body, expected) in [
            ("", FeatureUnification::Auto),
            ("resolve = \"workspace\"\n", FeatureUnification::Workspace),
            (
                "resolve = \"group\"\npackages = [\"a\"]\n",
                FeatureUnification::Selected,
            ),
            (
                "resolve = \"alone\"\npackages = [\"a\"]\n",
                FeatureUnification::Package,
            ),
        ] {
            assert_eq!(parse(body).unwrap()[0].unification(), expected, "{body}");
        }
        for (body, why) in [
            ("resolve = \"group\"\n", "no `packages`"),
            ("resolve = \"alone\"\n", "no `packages`"),
            (
                "resolve = \"workspace\"\nfeature_unification = \"workspace\"\n",
                "both",
            ),
            ("resolve = \"selected\"\n", "unknown variant"),
        ] {
            let error = parse(body).unwrap_err().to_string();
            assert!(error.contains(why), "{body}: {error}");
        }
    }

    #[test]
    fn check_entry_target_is_a_bare_triple_and_the_only_build_target() {
        let parse = |body: &str| {
            let src = format!("[[check]]\nname = \"musl\"\n{body}");
            let table: toml::map::Map<String, toml::Value> = toml::from_str(&src).unwrap();
            parse_check(&table)
        };
        assert_eq!(
            parse("target = \"x86_64-unknown-linux-musl\"\n").unwrap()[0]
                .target
                .as_deref(),
            Some("x86_64-unknown-linux-musl")
        );
        assert!(parse("").unwrap()[0].target.is_none());
        // A host-arch template loads as spelled; planning resolves it.
        assert_eq!(
            parse("target = \"{host_arch}-unknown-linux-musl\"\n").unwrap()[0]
                .target
                .as_deref(),
            Some("{host_arch}-unknown-linux-musl")
        );
        for bad in [
            "",
            "custom.json",
            "../x",
            "a b",
            "{host_arch}",
            "{arch}-unknown-linux-musl",
        ] {
            let err = parse(&format!("target = \"{bad}\"\n"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("bare target triple"), "{bad}: {err}");
        }
        let err = parse(
            "target = \"x86_64-unknown-linux-musl\"\nenv = { CARGO_BUILD_TARGET = \"other\" }\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("CARGO_BUILD_TARGET"), "{err}");
    }

    #[test]
    fn check_entry_defaults_to_auto_unification() {
        // Absence and `auto` mean the same thing, so a config rewrite that
        // materializes the default cannot change behaviour.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[[check]]\nname = \"plain\"\n").unwrap();
        assert_eq!(
            parse_check(&table).unwrap()[0].feature_unification,
            FeatureUnification::Auto
        );
    }

    #[test]
    fn parse_check_rejects_a_degenerate_filter_substring() {
        // A three-character substring is a substring of nearly every test
        // name: it suppresses tests nobody chose while still matching
        // something, so the coverage phase's alive-check can never see it.
        for field in ["skip", "only"] {
            let table: toml::map::Map<String, toml::Value> =
                toml::from_str(&format!("[[check]]\nname = \"x\"\n{field} = [\"ser\"]\n")).unwrap();
            let err = parse_check(&table).unwrap_err().to_string();
            assert!(err.contains("shorter than 4"), "{field}: {err}");
            assert!(err.contains(field), "{field}: {err}");
        }
        // Four characters is the floor, not past it.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[[check]]\nname = \"x\"\nskip = [\"seri\"]\n").unwrap();
        assert!(parse_check(&table).is_ok());
    }

    #[test]
    fn parse_check_rejects_rustflags_with_env_rustflags() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[[check]]\nname = \"sim\"\nrustflags = [\"--cfg\", \"madsim\"]\n\
             env = { RUSTFLAGS = \"--cfg madsim\" }\n",
        )
        .unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(
            err.contains("rustflags") && err.contains("RUSTFLAGS"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_check_rejects_rustflags_with_env_target_dir() {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[[check]]\nname = \"sim\"\nrustflags = [\"--cfg\", \"madsim\"]\n\
             env = { CARGO_TARGET_DIR = \"target/madsim\" }\n",
        )
        .unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("CARGO_TARGET_DIR"), "got: {err}");
    }

    #[test]
    fn parse_check_rejects_blank_rustflag() {
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[[check]]\nname = \"sim\"\nrustflags = [\"--cfg\", \"\"]\n").unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(
            err.contains("blank") && err.contains("rustflags"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_check_rejects_env_target_dir_without_rustflags() {
        // Brokkr owns CARGO_TARGET_DIR for the sweep's isolation
        // unconditionally - the old guard only fired when `rustflags` was also
        // set, so a plain entry hand-setting it slipped through.
        let table: toml::map::Map<String, toml::Value> = toml::from_str(
            "[[check]]\nname = \"x\"\nenv = { CARGO_TARGET_DIR = \"target/foo\" }\n",
        )
        .unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("CARGO_TARGET_DIR"), "got: {err}");
    }

    #[test]
    fn parse_check_rejects_env_encoded_rustflags() {
        // CARGO_ENCODED_RUSTFLAGS wins over a plain RUSTFLAGS, so a
        // hand-set one would silently defeat the composed flags too.
        let table: toml::map::Map<String, toml::Value> =
            toml::from_str("[[check]]\nname = \"x\"\nenv = { CARGO_ENCODED_RUSTFLAGS = \"x\" }\n")
                .unwrap();
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("CARGO_ENCODED_RUSTFLAGS"), "got: {err}");
    }

    /// Parse `[[check]]`/`[test]`/`[[quarantine]]` from a fragment and run the
    /// cross-check that guards profile-level invariants.
    fn validate_fragment(src: &str) -> Result<(), DevError> {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(src).unwrap();
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        parse_quarantine(&table)?;
        validate_check_against_test(&check, test.as_ref())
    }

    #[test]
    fn profile_env_rejects_reserved_target_dir() {
        // A profile's env reaches the sweep (build_resolved_sweep merges
        // it in) and would win over the composed isolation, so the reserved
        // keys are rejected on a profile too, not only on a `[[check]]` entry.
        let err = validate_fragment(
            "[[check]]\nname = \"all\"\n\n[test.profiles.p]\nsweeps = [\"all\"]\n\
             env = { CARGO_TARGET_DIR = \"target/foo\" }\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("CARGO_TARGET_DIR") && err.contains("test.profiles.p"),
            "got: {err}"
        );
    }

    #[test]
    fn skip_phases_coverage_rejected() {
        // Coverage is a valid `failed_phase` but not skippable - it runs
        // only under a complete claim, so skipping it under the required partial
        // claim could never do anything.
        let err = validate_fragment(
            "[[check]]\nname = \"all\"\n\n[test.profiles.p]\nsweeps = [\"all\"]\n\
             certifies = \"partial\"\nskip_phases = [\"coverage\"]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("coverage") && err.contains("cannot be skipped"),
            "got: {err}"
        );
    }

    #[test]
    fn skip_phases_real_phase_accepted_under_partial() {
        assert!(
            validate_fragment(
                "[[check]]\nname = \"all\"\n\n[test.profiles.p]\nsweeps = [\"all\"]\n\
             certifies = \"partial\"\nskip_phases = [\"clippy\", \"test\"]\n",
            )
            .is_ok()
        );
    }

    #[test]
    fn non_skippable_phases_are_real_phases() {
        // The non-skippable set must be a subset of the real phase set -
        // `coverage` stays a valid `failed_phase` value even though it can't be
        // skipped.
        let all: Vec<&str> = phase_names().collect();
        let skippable: Vec<&str> = skippable_phase_names().collect();
        for p in &skippable {
            assert!(all.contains(p), "{p} missing from the phase names");
        }
        for p in ["coverage", "prepare"] {
            assert!(all.contains(&p), "{p} is a real phase");
            assert!(!skippable.contains(&p), "{p} is not skippable");
        }
    }

    #[test]
    fn rustflags_target_key_is_stable_and_content_keyed() {
        // Deterministic across calls and shared by identical flag lists;
        // different flags key to a different dir; empty -> no isolation.
        let a = rustflags_target_key(&["--cfg".into(), "madsim".into()]).unwrap();
        let b = rustflags_target_key(&["--cfg".into(), "madsim".into()]).unwrap();
        assert_eq!(a, b);
        let c = rustflags_target_key(&["--cfg".into(), "turmoil".into()]).unwrap();
        assert_ne!(a, c);
        assert!(rustflags_target_key(&[]).is_none());
    }

    #[test]
    fn parse_check_returns_empty_when_absent() {
        let table = root_table(r#"project = "pbfhogg""#);
        let check = parse_check(&table).unwrap();
        assert!(check.is_empty());
    }

    #[test]
    fn parse_check_array_of_tables() {
        let table = root_table(
            r#"
project = "pbfhogg"

[[check]]
name = "all"
features = ["test-hooks", "linux-direct-io"]

[[check]]
name = "consumer"
no_default_features = true
features = ["commands"]
build_packages = ["pbfhogg-cli"]
"#,
        );
        let check = parse_check(&table).unwrap();
        assert_eq!(check.len(), 2);
        assert_eq!(check[0].name, "all");
        assert_eq!(check[0].features, vec!["test-hooks", "linux-direct-io"]);
        assert!(!check[0].no_default_features);
        assert!(check[0].build_packages.is_empty());

        assert_eq!(check[1].name, "consumer");
        assert_eq!(check[1].features, vec!["commands"]);
        assert!(check[1].no_default_features);
        assert_eq!(check[1].build_packages, vec!["pbfhogg-cli"]);
    }

    #[test]
    fn parse_check_rejects_legacy_table_form() {
        // The previous shape was `[check]\nconsumer_features = [...]`.
        // Detect the singular table and error loudly so a stale config
        // doesn't silently fall through.
        let table = root_table(
            r#"
project = "pbfhogg"
[check]
consumer_features = ["commands"]
"#,
        );
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("[[check]]"), "got: {err}");
    }

    #[test]
    fn parse_check_rejects_duplicate_names() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
features = ["a"]
[[check]]
name = "all"
features = ["b"]
"#,
        );
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("duplicate name 'all'"), "got: {err}");
    }

    #[test]
    fn parse_check_rejects_empty_name() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = ""
features = ["a"]
"#,
        );
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("empty `name`"), "got: {err}");
    }

    #[test]
    fn parse_check_rejects_blank_build_packages() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
build_packages = [""]
"#,
        );
        let err = parse_check(&table).unwrap_err().to_string();
        assert!(err.contains("build_packages"), "got: {err}");
    }

    #[test]
    fn parse_check_rejects_features_all_sentinel() {
        // The `features = "all"` shorthand is gone - explicit lists only.
        // serde rejects with a type-mismatch error, which is loud enough
        // (the user sees "expected sequence" pointing at the offending line).
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "everything"
features = "all"
"#,
        );
        assert!(parse_check(&table).is_err());
    }

    #[test]
    fn parse_test_rejects_legacy_sweeps_section() {
        let table = root_table(
            r#"
project = "pbfhogg"

[test]

[test.sweeps.all]
features = ["a"]
"#,
        );
        let err = parse_test(&table).unwrap_err().to_string();
        assert!(err.contains("[test.sweeps]"), "got: {err}");
    }

    #[test]
    fn validate_check_against_test_catches_dangling_sweep_reference() {
        let check = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "tier1".into(),
            ProfileDef {
                description: None,
                certifies: None,
                skip_phases: None,
                isolation: None,
                lanes: None,
                extends: None,
                sweeps: Some(vec!["all".into(), "consumer".into()]),
                tests: None,
                lib_tests: None,
                exclude_tests: None,
                only: None,
                skip: None,
                include_ignored: None,
                test_threads: None,
                env: None,
            },
        );
        let test = TestConfig {
            check_runtime: None,
            default_package: None,
            default_profile: None,
            gate_profile: None,
            debug: false,
            doctests: false,
            serial_builds: false,
            profiles,
        };
        let err = validate_check_against_test(&check, Some(&test))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'consumer'"), "got: {err}");
    }

    #[test]
    fn validate_check_against_test_catches_typoed_default_profile() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
default_profile = "teir1"
[test.profiles.tier1]
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("teir1"), "got: {err}");
    }

    #[test]
    fn validate_check_against_test_catches_dangling_extends() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.tier1]
extends = "nope"
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("'nope'"), "got: {err}");
    }

    #[test]
    fn profile_filters_are_held_to_the_same_floor_as_entry_filters() {
        // The floor lives at load precisely so it reaches profiles the
        // coverage phase never enumerates - this one certifies nothing, so
        // the alive-check would never see it.
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.tier1]
sweeps = ["all"]
skip = [{ package = "core", pattern = "io" }]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("shorter than 4"), "got: {err}");
        assert!(err.contains("[test.profiles.tier1]"), "got: {err}");
    }

    #[test]
    fn gate_profile_must_name_existing_profile() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
gate_profile = "nope"
[test.profiles.tier1]
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("gate_profile"), "got: {err}");
        assert!(err.contains("'nope'"), "got: {err}");
    }

    #[test]
    fn gate_profile_must_certify_complete() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
gate_profile = "edit"
[test.profiles.edit]
certifies = "partial"
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("complete"), "got: {err}");
    }

    #[test]
    fn gate_profile_accepts_clean_complete_profile() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
doctests = true
gate_profile = "gate"
[test.profiles.gate]
certifies = "complete"
sweeps = ["all"]
include_ignored = true
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        validate_check_against_test(&check, test.as_ref()).unwrap();
    }

    #[test]
    fn skip_phases_requires_partial_claim() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.edit]
skip_phases = ["textlint"]
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("skip_phases"), "got: {err}");
        assert!(err.contains("partial"), "got: {err}");
    }

    #[test]
    fn skip_phases_validates_phase_names() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.edit]
certifies = "partial"
skip_phases = ["clipy"]
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("'clipy'"), "got: {err}");
        assert!(err.contains("not a skippable check phase"), "got: {err}");
    }

    #[test]
    fn the_old_install_feature_phase_name_still_skips_the_phase() {
        let table = root_table(
            r#"
[[check]]
name = "all"
[test.profiles.edit]
certifies = "partial"
skip_phases = ["install_feature"]
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        validate_check_against_test(&check, test.as_ref()).unwrap();
        let skips = test.unwrap().profiles["edit"].skip_phases.clone().unwrap();
        assert_eq!(skips, vec!["member_check".to_owned()]);
    }

    #[test]
    fn lint_sweep_is_a_build_shape_defaulting_to_always_and_a_table_stays_a_host() {
        let cfg = parse_dev_config(&root_table(
            "[[lint_sweep]]\nname = \"aarch64\"\ntarget = \"aarch64-unknown-linux-gnu\"\n\
             features = [\"simd\"]\n",
        ))
        .unwrap();
        let [sweep] = cfg.lint_sweeps.as_slice() else {
            panic!("one lint sweep")
        };
        assert_eq!(sweep.when, Cadence::Always);
        let entry = sweep.as_check_entry();
        assert_eq!(entry.target.as_deref(), Some("aarch64-unknown-linux-gnu"));
        assert_eq!(entry.features, vec!["simd".to_owned()]);
        assert!(entry.tests.is_empty() && entry.parallel.is_none() && !entry.doc_only);
        assert!(cfg.hosts.is_empty());

        // A host that happens to bear the name keeps loading as one.
        let cfg = parse_dev_config(&root_table("[lint_sweep]\nport = 3034\n")).unwrap();
        assert!(cfg.lint_sweeps.is_empty());
        assert!(cfg.hosts.contains_key("lint_sweep"));
    }

    #[test]
    fn lint_sweep_refuses_test_keys_names_it_cannot_own_and_bad_shapes() {
        let err = |src: &str| parse_dev_config(&root_table(src)).unwrap_err().to_string();
        // Every test-shaping key is an unknown field, not a refusal list.
        for key in [
            "skip = [\"x\"]",
            "parallel = {}",
            "doc_only = true",
            "build_packages = [\"p\"]",
        ] {
            let msg = err(&format!("[[lint_sweep]]\nname = \"a\"\n{key}\n"));
            assert!(msg.contains("[[lint_sweep]]"), "{key}: {msg}");
        }
        let msg = err("[[check]]\nname = \"a\"\n\n[[lint_sweep]]\nname = \"a\"\n");
        assert!(msg.contains("name of a [[check]] entry"), "{msg}");
        let msg = err("[[lint_sweep]]\nname = \"a\"\n\n[[lint_sweep]]\nname = \"a\"\n");
        assert!(msg.contains("duplicate name 'a'"), "{msg}");
        let msg = err("[[lint_sweep]]\nname = \"tier1/a\"\n");
        assert!(msg.contains("`/`"), "{msg}");
        // The shared [[check]] validator, speaking as the lint table.
        let msg = err("[[lint_sweep]]\nname = \"a\"\nfeature_unification = \"package\"\n");
        assert!(msg.contains("[[lint_sweep]] entry 'a'"), "{msg}");
        let msg = err("[[lint_sweep]]\nname = \"a\"\ntarget = \"spec.json\"\n");
        assert!(msg.contains("[[lint_sweep]] entry 'a'"), "{msg}");
        let msg = err("[[lint_sweep]]\nname = \"a\"\nenv = { RUSTFLAGS = \"-Cx\" }\n");
        assert!(msg.contains("[[lint_sweep]] entry 'a'"), "{msg}");
    }

    /// `profile_required` needs a `profile` to require, and only `[[check]]`
    /// takes it: no invocation overrides a lint sweep's profile.
    #[test]
    fn profile_required_needs_a_profile_and_a_check_entry() {
        let parse = |src: &str| parse_dev_config(&root_table(src));
        let msg = parse("[[check]]\nname = \"a\"\nprofile_required = true\n")
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("[[check]] entry 'a'") && msg.contains("no `profile`"),
            "{msg}"
        );
        let cfg =
            parse("[[check]]\nname = \"a\"\nprofile = \"dev\"\nprofile_required = true\n").unwrap();
        assert_eq!(
            cfg.check[0].profile_pin(),
            ProfilePin::Required(SweepProfile::Dev)
        );
        // Absent, and false, keep today's overridable pin.
        let cfg = parse("[[check]]\nname = \"a\"\nprofile = \"dev\"\n").unwrap();
        assert_eq!(
            cfg.check[0].profile_pin(),
            ProfilePin::Pinned(SweepProfile::Dev)
        );
        let cfg = parse("[[check]]\nname = \"a\"\nprofile_required = false\n").unwrap();
        assert_eq!(cfg.check[0].profile_pin(), ProfilePin::Unset);
        assert!(
            parse("[[lint_sweep]]\nname = \"a\"\nprofile = \"dev\"\nprofile_required = true\n")
                .is_err()
        );
    }

    #[test]
    fn a_gate_lint_sweep_needs_a_complete_profile() {
        const GATE: &str = "[[lint_sweep]]\nname = \"arm\"\nwhen = \"gate\"\n\n\
                            [[lint_sweep]]\nname = \"spare\"\nwhen = \"off\"\n";
        let msg = parse_dev_config(&root_table(GATE)).unwrap_err().to_string();
        assert!(
            msg.contains("'arm'") && msg.contains("clippy only"),
            "{msg}"
        );
        let partial = format!(
            "{GATE}\n[[check]]\nname = \"d\"\n\n[test.profiles.quick]\nsweeps = [\"d\"]\ncertifies = \"partial\"\n"
        );
        assert!(parse_dev_config(&root_table(&partial)).is_err());
        let complete = partial.replace("\"partial\"", "\"complete\"");
        let cfg = parse_dev_config(&root_table(&complete)).unwrap();
        let whens: Vec<Cadence> = cfg.lint_sweeps.iter().map(|s| s.when).collect();
        assert_eq!(whens, vec![Cadence::Gate, Cadence::Off]);
    }

    #[test]
    fn partial_profile_with_skips_and_skip_phases_is_accepted() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.edit]
certifies = "partial"
skip_phases = ["script_check", "textlint"]
sweeps = ["all"]
skip = ["tier2::"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        validate_check_against_test(&check, test.as_ref()).unwrap();
    }

    #[test]
    fn complete_profile_allows_audited_narrowing() {
        // Feature 4 relaxed the interim rule: skip lists, sweep-level
        // filters, and include_ignored left unset are all legal at load
        // time now - the coverage phase audits them against [[quarantine]]
        // at run time.
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
skip = ["flaky::"]
[test]
doctests = true
[test.profiles.gate]
certifies = "complete"
sweeps = ["all"]
skip = ["tier2::"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        validate_check_against_test(&check, test.as_ref()).unwrap();
    }

    /// A complete profile owes doctests whatever `[test] doctests` says, and
    /// the run derives a carrier for every tested build no `doc_only` entry
    /// carries - so neither a doc entry nor a quarantine is required at load
    /// any more. Which builds reach a doctested library is a metadata fact the
    /// run plans with; the load-time ledger that demanded one or the other
    /// (and called a quarantine beside a doc entry stale) is retired.
    #[test]
    fn complete_profile_needs_no_doctest_declaration_at_load() {
        const QUARANTINE: &str = "\n[[quarantine]]\ncategory = \"doctests\"\nissue = \"B42\"\n\
                                  reason = \"42/55 persistence doctests fail to compile\"\n";
        let with_doc = "[[check]]\nname = \"all\"\n[[check]]\nname = \"doc\"\ndoc_only = true\n\
                        [test.profiles.gate]\ncertifies = \"complete\"\nsweeps = [\"all\", \"doc\"]\n\
                        include_ignored = true\n";
        let without_doc = "[[check]]\nname = \"all\"\n\
                           [test.profiles.gate]\ncertifies = \"complete\"\nsweeps = [\"all\"]\n";
        for fragment in [with_doc, without_doc] {
            validate_fragment(fragment).unwrap();
            // A doctests quarantine suppresses the derived carriers; beside a
            // doc entry it is no longer stale at load, since whether it
            // suppresses anything depends on the builds' metadata.
            validate_fragment(&format!("{fragment}{QUARANTINE}")).unwrap();
        }
    }

    /// A doctests quarantine is a complete claim's: it suppresses the
    /// carriers the claim derives whatever `[test] doctests` says, which now
    /// governs inline doctests outside a complete claim only - so the pair is
    /// no longer stale at load.
    #[test]
    fn a_doctests_quarantine_beside_doctests_true_loads() {
        validate_fragment(
            "[[check]]\nname = \"all\"\n[test]\ndoctests = true\n\
             [test.profiles.gate]\ncertifies = \"complete\"\nsweeps = [\"all\"]\n\
             [[quarantine]]\ncategory = \"doctests\"\nissue = \"B42\"\nreason = \"fails\"\n",
        )
        .unwrap();
    }

    #[test]
    fn complete_profile_rejects_extends() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
doctests = true
[test.profiles.base]
sweeps = ["all"]
[test.profiles.gate]
certifies = "complete"
extends = "base"
include_ignored = true
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("extends"), "got: {err}");
    }

    #[test]
    fn lanes_profile_rejects_run_shaping_fields() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.tier1]
sweeps = ["all"]
[test.profiles.combo]
lanes = ["tier1"]
sweeps = ["all"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("combines `lanes`"), "got: {err}");
    }

    #[test]
    fn lanes_must_reference_existing_profiles() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.combo]
lanes = ["nope"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("lane 'nope'"), "got: {err}");
    }

    #[test]
    fn lane_may_not_declare_certifies() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.tier1]
certifies = "partial"
sweeps = ["all"]
[test.profiles.combo]
lanes = ["tier1"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("declares `certifies`"), "got: {err}");
    }

    #[test]
    fn lanes_do_not_nest() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.tier1]
sweeps = ["all"]
[test.profiles.inner]
lanes = ["tier1"]
[test.profiles.outer]
lanes = ["inner"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("do not nest"), "got: {err}");
    }

    #[test]
    fn complete_lanes_profile_validates_each_lane() {
        // The structural rule (`extends` under a complete claim) is still
        // enforced per lane, with the composing profile named in the error.
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
doctests = true
[test.profiles.base]
sweeps = ["all"]
[test.profiles.tier1]
extends = "base"
[test.profiles.gate]
certifies = "complete"
lanes = ["tier1"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("via lanes"), "got: {err}");
        assert!(err.contains("extends"), "got: {err}");
    }

    #[test]
    fn complete_lanes_profile_with_clean_lanes_passes() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test]
doctests = true
gate_profile = "gate"
[test.profiles.lane-a]
sweeps = ["all"]
include_ignored = true
[test.profiles.lane-b]
sweeps = ["all"]
test_threads = 1
[test.profiles.gate]
certifies = "complete"
lanes = ["lane-a", "lane-b"]
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        validate_check_against_test(&check, test.as_ref()).unwrap();
    }

    #[test]
    fn process_isolation_requires_serial_threads() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.serial]
sweeps = ["all"]
isolation = "process"
test_threads = 4
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        let err = validate_check_against_test(&check, test.as_ref())
            .unwrap_err()
            .to_string();
        assert!(err.contains("serial by construction"), "got: {err}");
    }

    #[test]
    fn process_isolation_accepts_serial_profile() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.serial]
sweeps = ["all"]
only = ["serial::"]
isolation = "process"
test_threads = 1
"#,
        );
        let check = parse_check(&table).unwrap();
        let test = parse_test(&table).unwrap();
        validate_check_against_test(&check, test.as_ref()).unwrap();
    }

    #[test]
    fn certifies_rejects_unknown_value_at_parse() {
        let table = root_table(
            r#"
project = "pbfhogg"
[[check]]
name = "all"
[test.profiles.gate]
certifies = "full"
sweeps = ["all"]
"#,
        );
        let err = parse_test(&table).unwrap_err().to_string();
        assert!(err.contains("full"), "got: {err}");
    }

    #[test]
    fn check_entry_cargo_feature_args_shapes() {
        // The configured argv of an entry's features (what a run projects
        // from; see `profile::FeatureConfig`).
        let args = |e: &CheckEntry| crate::profile::FeatureConfig::from_entry(e).configured_key();
        // No flags → no args at all (use cargo defaults).
        let bare = CheckEntry {
            name: "bare".into(),
            features: Vec::new(),
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        };
        assert!(args(&bare).is_empty());

        // --features only.
        let feats = CheckEntry {
            name: "f".into(),
            features: vec!["a".into(), "b".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        };
        assert_eq!(args(&feats), vec!["--features", "a,b"]);

        // --no-default-features only.
        let nd = CheckEntry {
            name: "nd".into(),
            features: Vec::new(),
            no_default_features: true,
            build_packages: Vec::new(),
            ..Default::default()
        };
        assert_eq!(args(&nd), vec!["--no-default-features"]);

        // Both.
        let consumer = CheckEntry {
            name: "consumer".into(),
            features: vec!["commands".into()],
            no_default_features: true,
            build_packages: vec!["pbfhogg-cli".into()],
            ..Default::default()
        };
        assert_eq!(
            args(&consumer),
            vec!["--no-default-features", "--features", "commands"]
        );
    }
}

#[cfg(test)]
mod universe_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn check_entries(names: &[&str]) -> Vec<CheckEntry> {
        names
            .iter()
            .map(|n| CheckEntry {
                name: (*n).into(),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn complete_lanes_profile_must_reference_every_check_entry() {
        // A complete profile whose lanes name only
        // default+ffi leaves live+sim enumerated nowhere, so the audit would
        // print `0 orphaned` over tests that never ran.
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["tier1"]
[profiles.tier1]
sweeps = ["default", "ffi"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi", "live", "sim"]);
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("live"), "got: {err}");
        assert!(err.contains("sim"), "got: {err}");
        assert!(err.contains("referenced by no sweep or lane"), "got: {err}");
    }

    #[test]
    fn complete_single_profile_must_reference_every_check_entry() {
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
sweeps = ["default"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi"]);
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ffi"), "got: {err}");
        assert!(
            err.contains("cannot back a \"complete\" claim"),
            "got: {err}"
        );
    }

    #[test]
    fn complete_profile_covering_every_entry_across_lanes_passes() {
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["a", "b"]
[profiles.a]
sweeps = ["default", "ffi"]
[profiles.b]
sweeps = ["live", "sim"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi", "live", "sim"]);
        validate_check_against_test(&check, Some(&cfg)).unwrap();
    }

    #[test]
    fn curated_entry_may_go_unreferenced_by_the_complete_profile() {
        // The sim shape: curated entries live in their own deliberately-run
        // profile while the gate exists. Their non-run pairs are outside the
        // universe by declaration, so an unreferenced curated entry certifies
        // nothing without running - not a hole, not an error. The uncurated
        // sibling still triggers.
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
sweeps = ["default"]
[profiles.sim]
sweeps = ["sim-live"]
"#,
        )
        .unwrap();
        let mut check = check_entries(&["default", "sim-live"]);
        check[1].curated = true;
        check[1].only = vec!["targeted".into()];
        validate_check_against_test(&check, Some(&cfg)).unwrap();

        check[1].curated = false;
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sim-live"), "got: {err}");
    }

    #[test]
    fn partial_profile_may_reference_a_subset() {
        // The universe rule is complete-only: a partial profile is allowed
        // to narrow, and legitimately references a subset of entries.
        let cfg: TestConfig = toml::from_str(
            r#"
[profiles.edit]
certifies = "partial"
sweeps = ["default"]
"#,
        )
        .unwrap();
        let check = check_entries(&["default", "ffi", "live"]);
        validate_check_against_test(&check, Some(&cfg)).unwrap();
    }

    /// A lane profile with `test_threads = 8` over plain libtest entries,
    /// composed into the gate beside a parallel lane that carries no count.
    /// The libtest entries cannot be attributed, so the config is refused at
    /// load, naming the lane and the entries - not minutes later in
    /// preparation - and the parallel entry is not among them.
    #[test]
    fn complete_claim_refuses_cargo_threaded_libtest_entry() {
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["fanned", "threaded", "serial"]
[profiles.fanned]
sweeps = ["default"]
[profiles.threaded]
sweeps = ["telemetry", "replay"]
test_threads = 8
[profiles.serial]
sweeps = ["doc-carrier"]
"#,
        )
        .unwrap();
        let mut check = check_entries(&["default", "telemetry", "replay", "doc-carrier"]);
        check[0].parallel = Some(ParallelBinaries {
            budget: Some(BudgetSpec::Count(8)),
        });
        let err = validate_check_against_test(&check, Some(&cfg))
            .unwrap_err()
            .to_string();
        assert!(err.contains("[test.profiles.threaded]"), "got: {err}");
        assert!(err.contains("'replay', 'telemetry'"), "got: {err}");
        assert!(!err.contains("'default'"), "got: {err}");
        assert!(err.contains("drop `test_threads`"), "got: {err}");

        // Without the count, the libtest entries run serial: attributable.
        let cfg: TestConfig = toml::from_str(
            r#"
doctests = true
[profiles.gate]
certifies = "complete"
lanes = ["fanned", "threaded", "serial"]
[profiles.fanned]
sweeps = ["default"]
[profiles.threaded]
sweeps = ["telemetry", "replay"]
[profiles.serial]
sweeps = ["doc-carrier"]
"#,
        )
        .unwrap();
        validate_check_against_test(&check, Some(&cfg)).unwrap();
    }

    /// Load-time, not only at invocation, and with no claim in play: a
    /// profile whose `test_threads` meets a `parallel` entry - set on it or
    /// inherited through `extends`, any value - fails the config load.
    #[test]
    fn test_threads_over_parallel_entry_fails_load() {
        for (fixture, named, remedy) in [
            (
                "[profiles.serial]\nsweeps = [\"all\"]\ntest_threads = 1\n",
                "[test.profiles.serial]:",
                "non-parallel twin of 'all'",
            ),
            (
                "[profiles.base]\ntest_threads = 1\n\
                 [profiles.child]\nextends = \"base\"\nsweeps = [\"all\"]\n",
                "[test.profiles.child]:",
                "non-parallel twin of 'all'",
            ),
            (
                "[profiles.fast]\nsweeps = [\"all\"]\ntest_threads = 16\n",
                "[test.profiles.fast]:",
                "Drop the key",
            ),
        ] {
            let cfg: TestConfig = toml::from_str(fixture).unwrap();
            let mut check = check_entries(&["all"]);
            validate_check_against_test(&check, Some(&cfg)).unwrap();
            check[0].parallel = Some(ParallelBinaries { budget: None });
            let err = validate_check_against_test(&check, Some(&cfg))
                .unwrap_err()
                .to_string();
            assert!(err.contains(named), "got: {err}");
            assert!(err.contains(remedy), "got: {err}");
        }
    }

    #[test]
    fn partial_claim_may_thread_libtest_entries() {
        let cfg: TestConfig = toml::from_str(
            r#"
[profiles.edit]
sweeps = ["default"]
test_threads = 8
"#,
        )
        .unwrap();
        validate_check_against_test(&check_entries(&["default"]), Some(&cfg)).unwrap();
    }
}
