//! Lane selection for `check` and `brokkr test`: eligibility, package
//! admission, dedupe, reach accounting, identities and repro rendering.
//!
//! Build requests cross into `build_purpose` only after selection is
//! settled. `LintedLanes` holds the lanes clippy and rustdoc cover, the tested
//! sweeps then the `[[lint_sweep]]` lanes, and `CheckSelections` selects over
//! them. The test phase's selection is built over the tested sweeps alone.
//! `derive_doctest_carriers` derives a complete claim's carriers, and
//! `tested_lanes` is what two plans of the test lanes are compared by.
//! `reference/check-internals.md` ("Invocation selection") states the rules.

use crate::output::ConsoleSession;
use std::fmt::{self, Display, Formatter};
use std::path::Path;

use super::lanes::{LaneIdx, LaneKind, Lanes};
use crate::build_purpose::ProfileConflict;
use crate::build_purpose::features::{DroppedToken, FeatureOracle};
use crate::build_purpose::requests::SupportRequest;
use crate::cargo::packages::{PackageSelection, WorkspaceMembers, is_plain_name};
use crate::check_cmd::Phase;
use crate::config::check::{CargoUnification, EffectiveUnification};
use crate::config::{Certifies, FeatureUnification, SweepProfile};
use crate::error::DevError;
use crate::profile::{LaneExec, PlannedSweep, SweepDecl};

/// Where `brokkr test`'s one package came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TestPackageSource {
    /// `-p` on the command line.
    Cli,
    /// `[test] default_package`.
    DefaultPackage,
    /// The project's built-in default package.
    ProjectDefault,
}

/// Who replaced a sweep's own selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Provenance {
    /// `brokkr check -p` / `brokkr clippy -p`.
    Cli,
    /// `brokkr test`'s resolved package, whatever its source.
    ResolvedPackage(TestPackageSource),
}

/// The effective package selection of one phase of one sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selection {
    /// The sweep's own `packages` list.
    Explicit(Vec<String>),
    /// `--workspace --exclude ...` from `test_exclude_packages`. Test phase
    /// only - the exclusions never narrow clippy or rustdoc.
    WorkspaceExcluding(Vec<String>),
    /// No package flags: cargo's default selection (the default members
    /// of a virtual workspace, the root package otherwise). Not the same
    /// claim as workspace coverage, and never described as one.
    Bare,
    /// An invocation-level package set REPLACING the sweep's own selection
    /// (cargo unions selection flags, so it can never combine with it).
    /// The packages are the ones the sweep's rules admitted.
    Override {
        packages: Vec<String>,
        provenance: Provenance,
    },
}

impl Selection {
    /// The package operands of a positive selection; `None` for `Bare` and
    /// `WorkspaceExcluding`, which have none. Which members they select is a
    /// question for [`WorkspaceMembers`].
    pub(crate) fn packages(&self) -> Option<&[String]> {
        match self {
            Self::Explicit(p) | Self::Override { packages: p, .. } => Some(p),
            Self::WorkspaceExcluding(_) | Self::Bare => None,
        }
    }

    /// The same selection narrowed to one of its packages: one cargo
    /// resolution of a per-package lane. Keeps the provenance.
    pub(crate) fn narrowed_to(&self, pkg: &str) -> Self {
        match self {
            Self::Override { provenance, .. } => Self::Override {
                packages: vec![pkg.to_owned()],
                provenance: *provenance,
            },
            _ => Self::Explicit(vec![pkg.to_owned()]),
        }
    }
}

/// One classified Cargo target selector: the vocabulary forwarded argv and
/// configured target filters share, which `artifacts::filter_binaries`
/// evaluates against a build's binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CargoTargetSelector {
    /// `--test NAME` / `--bin NAME` / `--example NAME` / `--bench NAME`, or
    /// the `=`-attached spelling: the named targets of that kind. `NAME` may
    /// be a glob, as cargo allows.
    Named { kind: &'static str, name: String },
    /// `--lib` / `--bins` / `--examples` / `--benches`.
    Kind(&'static str),
    /// `--tests` / `--all-targets`: everything the enumeration built. `--tests`
    /// depends on per-target `test = true` manifest flags this struct does not
    /// carry, so it is read as "whatever cargo built", which is exact whenever
    /// the enumeration saw the flag.
    Everything,
    /// `--doc` (and the `--doctests` spelling): the doctest pseudo-target,
    /// which has no binary to select.
    Nothing,
}

impl CargoTargetSelector {
    /// Whether this selects the target `name` of the normalized `kind`
    /// (`lib` for every library flavour).
    pub(crate) fn selects(&self, kind: &str, name: &str) -> bool {
        match self {
            Self::Named {
                kind: wanted,
                name: pattern,
            } => kind == *wanted && crate::profile::target_selector_matches(pattern, name),
            Self::Kind(wanted) => kind == *wanted,
            Self::Everything => true,
            Self::Nothing => false,
        }
    }
}

impl From<&crate::profile::TargetSelector> for CargoTargetSelector {
    fn from(selector: &crate::profile::TargetSelector) -> Self {
        match selector {
            crate::profile::TargetSelector::Lib => Self::Kind("lib"),
            crate::profile::TargetSelector::Test(name) => Self::Named {
                kind: "test",
                name: name.as_str().to_owned(),
            },
        }
    }
}

#[cfg(test)]
pub(crate) fn package_args(selection: &Selection) -> Vec<String> {
    crate::cargo::packages::package_args(&selection.build_selection())
}

impl Selection {
    /// What cargo is asked for, without who asked.
    pub(crate) fn build_selection(&self) -> PackageSelection {
        match self {
            Self::Explicit(p) | Self::Override { packages: p, .. } => {
                PackageSelection::Packages(p.clone())
            }
            Self::WorkspaceExcluding(p) => PackageSelection::WorkspaceExcluding(p.clone()),
            Self::Bare => PackageSelection::Bare,
        }
    }
}

/// Lane provenance paired with a build owner's projected Cargo request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolutionRun {
    pub(crate) resolution: Option<String>,
    pub(crate) selection: Selection,
    request: crate::build_purpose::requests::ResolutionRun,
}

impl ResolutionRun {
    fn new(
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        resolution: Option<String>,
        selection: Selection,
        domain: &Selection,
        oracle: &FeatureOracle<'_>,
    ) -> Result<Self, DevError> {
        let request = crate::build_purpose::requests::ResolutionRun::new(
            console,
            sweep,
            selection.build_selection(),
            &domain.build_selection(),
            oracle,
        )?;
        Ok(Self {
            resolution,
            selection,
            request,
        })
    }

    pub(crate) fn package_args(&self) -> Vec<String> {
        self.request.package_args()
    }

    pub(crate) fn feature_args(&self) -> &[String] {
        self.request.feature_args()
    }

    pub(crate) fn dropped(&self) -> &[DroppedToken] {
        self.request.dropped()
    }

    #[cfg(test)]
    pub(crate) fn cargo_args(&self) -> Vec<String> {
        self.request.cargo_args()
    }
}

/// Cargo-level arguments the invocation forwarded after `brokkr check --`
/// and libtest arguments after the optional second `--`, classified once
/// for every selection decision and runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardedArgs {
    cargo: Vec<String>,
    libtest: Vec<String>,
    classified: Vec<ForwardedCargoArg>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ForwardedCargoArg {
    /// A target selector's raw tokens and its typed projection. `selector`
    /// is `None` when a valued selector lost its operand; Cargo diagnoses
    /// that on the original argv.
    Target {
        tokens: Vec<String>,
        selector: Option<CargoTargetSelector>,
    },
    Package(Vec<String>),
    Workspace(Vec<String>),
    Unsupported(Vec<String>),
    Other(Vec<String>),
}

impl ForwardedCargoArg {
    fn positional_test_name(&self) -> Option<&str> {
        match self {
            Self::Other(tokens) if tokens[0] == "-" || !tokens[0].starts_with('-') => {
                Some(tokens[0].as_str())
            }
            _ => None,
        }
    }
}

impl ForwardedArgs {
    pub(crate) fn parse(args: &[String]) -> Self {
        let separator = args.iter().position(|arg| arg == "--");
        let (cargo, libtest) = separator.map_or((args, &[][..]), |i| (&args[..i], &args[i + 1..]));
        Self {
            cargo: cargo.to_vec(),
            libtest: libtest.to_vec(),
            classified: classify_cargo_args(cargo),
        }
    }

    pub(crate) fn cargo(&self) -> &[String] {
        &self.cargo
    }

    pub(crate) fn libtest(&self) -> &[String] {
        &self.libtest
    }

    /// Split out target selectors from the remaining cargo options for a
    /// per-binary repro. TESTNAME already appears in the rendered harness argv.
    pub(crate) fn partition_targets(&self) -> (Vec<String>, Vec<String>) {
        let mut targets = Vec::new();
        let mut rest = Vec::new();
        for arg in &self.classified {
            if arg.positional_test_name().is_some() {
                continue;
            }
            let (tokens, is_target) = match arg {
                ForwardedCargoArg::Target { tokens, .. } => (tokens, true),
                ForwardedCargoArg::Package(tokens)
                | ForwardedCargoArg::Workspace(tokens)
                | ForwardedCargoArg::Unsupported(tokens)
                | ForwardedCargoArg::Other(tokens) => (tokens, false),
            };
            if is_target {
                targets.extend(tokens.iter().cloned());
            } else {
                rest.extend(tokens.iter().cloned());
            }
        }
        (targets, rest)
    }

    /// Keep operand boundaries and positional TESTNAME intact during projection.
    pub(super) fn projected_cargo(
        &self,
        mut keep: impl FnMut(&CargoTargetSelector) -> bool,
    ) -> Vec<String> {
        let mut args = Vec::new();
        for arg in &self.classified {
            let tokens = match arg {
                ForwardedCargoArg::Target { tokens, selector } => {
                    if selector.as_ref().is_some_and(|s| !keep(s)) {
                        continue;
                    }
                    tokens
                }
                ForwardedCargoArg::Package(tokens)
                | ForwardedCargoArg::Workspace(tokens)
                | ForwardedCargoArg::Unsupported(tokens)
                | ForwardedCargoArg::Other(tokens) => tokens,
            };
            args.extend_from_slice(tokens);
        }
        args
    }

    pub(crate) fn has_target_selector(&self) -> bool {
        self.classified
            .iter()
            .any(|arg| matches!(arg, ForwardedCargoArg::Target { .. }))
    }

    /// The typed projection of every forwarded target selector that kept
    /// its operand, in argv order.
    pub(crate) fn target_selectors(&self) -> impl Iterator<Item = &CargoTargetSelector> {
        self.classified.iter().filter_map(|arg| match arg {
            ForwardedCargoArg::Target { selector, .. } => selector.as_ref(),
            _ => None,
        })
    }

    pub(crate) fn selects_doctests(&self) -> bool {
        self.classified.iter().any(
            |arg| matches!(arg, ForwardedCargoArg::Target { tokens, .. } if tokens[0] == "--doc"),
        )
    }

    pub(crate) fn positional_test_name(&self) -> Option<&str> {
        self.classified
            .iter()
            .find_map(ForwardedCargoArg::positional_test_name)
    }

    pub(crate) fn no_run(&self) -> bool {
        self.classified.iter().any(
            |arg| matches!(arg, ForwardedCargoArg::Unsupported(tokens) if tokens[0] == "--no-run"),
        )
    }

    /// A package or exclusion selector narrows a bare workspace request;
    /// `--workspace` and its alias `--all` leave it wide.
    pub(crate) fn narrows_package_selection(&self) -> bool {
        self.classified
            .iter()
            .any(|arg| matches!(arg, ForwardedCargoArg::Package(_)))
    }

    /// Whether `--workspace` or its alias `--all` is forwarded.
    pub(crate) fn selects_workspace(&self) -> bool {
        self.classified
            .iter()
            .any(|arg| matches!(arg, ForwardedCargoArg::Workspace(_)))
    }

    /// The first forwarded argument that asks for another project, package
    /// set, platform, feature set or cargo profile than the lane's own, or
    /// for no test run at all. A redundant one (`--release` on a release
    /// sweep) counts: what cargo makes of an override is not modelled here.
    /// An argument this does not know is not one of them.
    pub(crate) fn build_override(&self) -> Option<&str> {
        self.classified.iter().find_map(|arg| {
            let token = match arg {
                ForwardedCargoArg::Package(tokens) => return Some(tokens[0].as_str()),
                ForwardedCargoArg::Unsupported(tokens) | ForwardedCargoArg::Other(tokens) => {
                    tokens[0].as_str()
                }
                ForwardedCargoArg::Target { .. } | ForwardedCargoArg::Workspace(_) => return None,
            };
            let head = token.split_once('=').map_or(token, |(head, _)| head);
            let long = [
                "--no-run",
                "--manifest-path",
                "--config",
                "--target",
                "--features",
                "--all-features",
                "--no-default-features",
                "--release",
                "--profile",
            ]
            .contains(&head);
            // `-r` can sit in a cluster ahead of the option that takes the
            // rest of it.
            let short = matches!(short_operand(token), Some(('F', _)))
                || (!token.starts_with("--")
                    && token.strip_prefix('-').is_some_and(|flags| {
                        flags
                            .chars()
                            .take_while(|flag| matches!(flag, 'r' | 'v' | 'q' | 'h'))
                            .any(|flag| flag == 'r')
                    }));
            (long || short).then_some(token)
        })
    }

    fn package_mode_selectors(&self) -> Vec<String> {
        self.classified
            .iter()
            .filter_map(|arg| match arg {
                ForwardedCargoArg::Package(tokens) | ForwardedCargoArg::Workspace(tokens) => {
                    Some(tokens)
                }
                _ => None,
            })
            .flatten()
            .cloned()
            .collect()
    }

    fn unsupported_direct_options(&self) -> Vec<String> {
        self.classified
            .iter()
            .filter_map(|arg| match arg {
                ForwardedCargoArg::Unsupported(tokens) => tokens.first().cloned(),
                _ => None,
            })
            .collect()
    }

    /// The forwarded `--target`, `--config`, `--manifest-path` and
    /// `--target-dir` args: each moves the platform, config chain, project or
    /// artifact root a target sweep's preflight resolved.
    pub(crate) fn platform_overrides(&self) -> Vec<String> {
        self.unsupported_direct_options()
            .into_iter()
            .filter(|token| {
                let head = token
                    .split_once('=')
                    .map_or(token.as_str(), |(head, _)| head);
                head != "--no-run"
            })
            .collect()
    }

    /// Whether the forwarded cargo args carry `--config` or `--target`
    /// (either spelling), which change the config chain or the build
    /// platform out from under anything brokkr installs into cargo.
    pub(crate) fn changes_config_or_target(&self) -> bool {
        self.classified.iter().any(|arg| match arg {
            ForwardedCargoArg::Unsupported(tokens) => tokens.first().is_some_and(|token| {
                let head = token
                    .split_once('=')
                    .map_or(token.as_str(), |(head, _)| head);
                head == "--config" || head == "--target"
            }),
            _ => false,
        })
    }

    /// A single valid-looking `--target-dir` operand in a lane that admits it.
    /// Cargo diagnoses duplicates or missing operands on the original argv.
    pub(crate) fn support_target_dir(&self, sweep: &PlannedSweep) -> Option<&Path> {
        if sweep.target().is_some()
            || !matches!(
                sweep.lane_exec(),
                LaneExec::Serial { .. } | LaneExec::DocOnly { .. }
            )
        {
            return None;
        }
        let mut options = self.unsupported_options_named("--target-dir");
        let tokens = options.next()?;
        if options.next().is_some() {
            return None;
        }
        let value = if let Some((_, value)) = tokens[0].split_once('=') {
            value
        } else {
            let value = tokens.get(1)?;
            if value.starts_with('-') {
                return None;
            }
            value.as_str()
        };
        (!value.is_empty()).then(|| Path::new(value))
    }

    /// Support builds take only the artifact-root override from the test
    /// argv. Package selection, platform, and config stay the support build's
    /// own, and the test command still takes the user's original argv.
    pub(crate) fn support_config_args<'a>(
        &self,
        sweep: &PlannedSweep,
        args: &'a [String],
    ) -> std::borrow::Cow<'a, [String]> {
        let Some(dir) = self.support_target_dir(sweep) else {
            return std::borrow::Cow::Borrowed(args);
        };
        let mut args = args.to_vec();
        args.push(format!("--target-dir={}", dir.display())); // display-contract: Cargo argument
        std::borrow::Cow::Owned(args)
    }

    /// Forwarded options that can change either write directory. A scheduler
    /// that also runs support builds must account for both invocations.
    pub(crate) fn changes_build_directories(&self) -> bool {
        ["--target-dir", "--config", "--manifest-path"]
            .iter()
            .any(|name| self.unsupported_options_named(name).next().is_some())
    }

    fn unsupported_options_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a [String]> {
        self.classified.iter().filter_map(move |arg| {
            let ForwardedCargoArg::Unsupported(tokens) = arg else {
                return None;
            };
            let head = tokens[0]
                .split_once('=')
                .map_or(tokens[0].as_str(), |(head, _)| head);
            (head == name).then_some(tokens.as_slice())
        })
    }
}

#[allow(clippy::too_many_lines)] // One table of cargo flags and the class each belongs to.
fn classify_cargo_args(args: &[String]) -> Vec<ForwardedCargoArg> {
    const VALUED_TARGETS: [&str; 4] = ["--test", "--bin", "--example", "--bench"];
    const BARE_TARGETS: [&str; 8] = [
        "--lib",
        "--doc",
        "--tests",
        "--bins",
        "--examples",
        "--benches",
        "--all-targets",
        "--doctests",
    ];
    let mut classified = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let head = arg.split_once('=').map_or(arg.as_str(), |(head, _)| head);
        let short = short_operand(head);
        if VALUED_TARGETS.contains(&head) {
            let kind = match head {
                "--test" => "test",
                "--bin" => "bin",
                "--example" => "example",
                _ => "bench",
            };
            let (tokens, operand) = if let Some((_, value)) = arg.split_once('=') {
                (vec![arg.clone()], Some(value.to_owned()))
            } else if let Some(value) = args.get(i + 1) {
                i += 1;
                (vec![arg.clone(), value.clone()], Some(value.clone()))
            } else {
                (vec![arg.clone()], None)
            };
            let selector = operand.map(|name| CargoTargetSelector::Named { kind, name });
            classified.push(ForwardedCargoArg::Target { tokens, selector });
        } else if BARE_TARGETS.contains(&arg.as_str()) {
            let selector = match arg.as_str() {
                "--lib" => CargoTargetSelector::Kind("lib"),
                "--bins" => CargoTargetSelector::Kind("bin"),
                "--examples" => CargoTargetSelector::Kind("example"),
                "--benches" => CargoTargetSelector::Kind("bench"),
                "--tests" | "--all-targets" => CargoTargetSelector::Everything,
                _ => CargoTargetSelector::Nothing,
            };
            classified.push(ForwardedCargoArg::Target {
                tokens: vec![arg.clone()],
                selector: Some(selector),
            });
        } else if ["--package", "--exclude"].contains(&head) || matches!(short, Some(('p', _))) {
            let tokens = if arg.contains('=') || matches!(short, Some(('p', true))) {
                vec![arg.clone()]
            } else if let Some(value) = args.get(i + 1) {
                i += 1;
                vec![arg.clone(), value.clone()]
            } else {
                vec![arg.clone()]
            };
            classified.push(ForwardedCargoArg::Package(tokens));
        } else if matches!(arg.as_str(), "--workspace" | "--all") {
            classified.push(ForwardedCargoArg::Workspace(vec![arg.clone()]));
        } else {
            let is_unsupported = [
                "--no-run",
                "--target",
                "--config",
                "--manifest-path",
                "--target-dir",
            ]
            .contains(&head);
            // Keep option values from looking like Cargo's positional TESTNAME.
            let mut tokens = vec![arg.clone()];
            if ([
                "--target",
                "--config",
                "--manifest-path",
                "--target-dir",
                "--profile",
                "--features",
                "--jobs",
                "--color",
                "--message-format",
                "--lockfile-path",
            ]
            .contains(&head)
                || matches!(short, Some((_, false))))
                && !arg.contains('=')
                && let Some(value) = args.get(i + 1)
            {
                i += 1;
                tokens.push(value.clone());
            }
            classified.push(if is_unsupported {
                ForwardedCargoArg::Unsupported(tokens)
            } else {
                ForwardedCargoArg::Other(tokens)
            });
        }
        i += 1;
    }
    classified
}

/// The first value-taking option owns the rest of the cluster. The boolean
/// says whether its operand is attached, so `-vFpkg` never selects a package.
fn short_operand(token: &str) -> Option<(char, bool)> {
    let mut flags = token.strip_prefix('-')?.chars();
    while let Some(flag) = flags.next() {
        match flag {
            'r' | 'v' | 'q' | 'h' => {}
            'p' | 'F' | 'j' | 'Z' | 'C' => return Some((flag, !flags.as_str().is_empty())),
            _ => return None,
        }
    }
    None
}

/// The one invocation-wide resolution point: package scope, forwarded
/// cargo selectors, the lazy whole-workspace metadata fact, promotion,
/// configured unification, and package-mode refusals are resolved before
/// any phase can construct a cargo request.
pub(crate) fn resolve_invocation_sweeps(
    console: &ConsoleSession,
    sweeps: Vec<SweepDecl>,
    project_root: &Path,
    packages: &[String],
    forwarded: &ForwardedArgs,
) -> Result<Vec<PlannedSweep>, DevError> {
    let any_candidate = sweeps.iter().any(|sweep| {
        matches!(sweep.lane_exec(), LaneExec::Parallel { .. })
            && sweep.packages.is_empty()
            && sweep.test_exclude_packages.is_empty()
            && packages.is_empty()
            && !forwarded.narrows_package_selection()
    });
    let whole_workspace = if any_candidate {
        crate::cargo::metadata::load(
            console,
            project_root,
            crate::cargo::metadata::Query::workspace(),
            &[],
            None,
        )?
        .members_are_all_default()
    } else {
        false
    };

    sweeps
        .into_iter()
        .map(|sweep| {
            let promotion_eligible = matches!(sweep.lane_exec(), LaneExec::Parallel { .. })
                && sweep.packages.is_empty()
                && sweep.test_exclude_packages.is_empty()
                && packages.is_empty()
                && whole_workspace
                && !forwarded.narrows_package_selection();
            let planned = plan_sweep(console, sweep, project_root, promotion_eligible)?;
            reject_forwarded_package_selectors(&planned, forwarded)?;
            Ok(planned)
        })
        .collect()
}

/// Plan one declaration: its unification answer and its concrete target.
/// Every production path from a declaration to a [`PlannedSweep`] comes
/// through here, so a `{host_arch}` template never reaches a consumer.
pub(crate) fn plan_sweep(
    console: &ConsoleSession,
    declaration: SweepDecl,
    project_root: &Path,
    promotion_eligible: bool,
) -> Result<PlannedSweep, DevError> {
    let target = resolve_target(console, project_root, &declaration)?;
    Ok(resolve_planned_sweep(
        declaration,
        promotion_eligible,
        target,
    ))
}

/// The concrete triple a declaration's `target` names here. A literal is
/// itself, with nothing probed; a `{host_arch}` template asks the compiler
/// chain cargo would run under the sweep's own env (profile env and `--env`
/// overrides already composed into it) for its host triple, and Cargo's
/// `host-tuple` asks that env's cargo for the host it was built for.
/// The sweep's triple, a template resolved once at planning and frozen.
/// Later reads of the config chain (the lane's preflight, the host note, the
/// loader path) do not share this one, on purpose: every lane build passes
/// `--target` with the frozen triple, and the lane's own read judges that
/// triple against the toolchain it builds with, so no build or run decision
/// rests on this observation. Re-resolving the template at the lane would
/// change which triple a planned lane builds for partway through the plan.
fn resolve_target(
    console: &ConsoleSession,
    project_root: &Path,
    declaration: &SweepDecl,
) -> Result<Option<String>, DevError> {
    let Some(spec) = &declaration.target_spec else {
        return Ok(None);
    };
    resolve_declared_target(console, project_root, spec, &declaration.env)
        .map(Some)
        .map_err(|e| match e {
            DevError::Interrupted => DevError::Interrupted,
            e => DevError::Config(format!(
                "sweep '{}': cannot resolve `target = {:?}`: {e}",
                declaration.label,
                spec.configured()
            )),
        })
}

/// A declared `target` resolved under the sweep's own env, the one rule
/// planning and `clean --cargo` share so both name the same triple.
pub(crate) fn resolve_declared_target(
    console: &ConsoleSession,
    project_root: &Path,
    spec: &crate::target_platform::TargetSpec,
    sweep_env: &std::collections::BTreeMap<String, String>,
) -> Result<String, DevError> {
    if !spec.is_template() {
        return Ok(spec.configured().to_owned());
    }
    let env = super::merged_env(sweep_env, &[]);
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let effective = crate::rustflags::EffectiveEnv::new(&env_refs);
    let files = crate::rustflags::read_config_files_under(project_root, effective)?;
    spec.resolve(console, project_root, effective, &files)
}

/// Resolve the configured unification policy using the invocation's one
/// promotion answer. This is a runtime decision: package scope, forwarded
/// cargo selectors, and cargo metadata determine whether `auto` promotes.
/// An explicit `selected` remains pinned on promoted sweeps because the
/// fan-out executes the prebuilt binaries directly; it no longer needs a
/// runner-side cargo re-entry to preserve the same graph.
pub(crate) fn resolve_planned_sweep(
    declaration: SweepDecl,
    promotion_eligible: bool,
    target: Option<String>,
) -> PlannedSweep {
    let effective = resolve_unification(&declaration, promotion_eligible);
    PlannedSweep::with_effective_unification(declaration, effective, target)
}

pub(crate) fn resolve_unification(
    sweep: &SweepDecl,
    promotion_eligible: bool,
) -> EffectiveUnification {
    match sweep.feature_unification {
        FeatureUnification::Package => EffectiveUnification::Pinned(CargoUnification::Package),
        FeatureUnification::Workspace => EffectiveUnification::Pinned(CargoUnification::Workspace),
        FeatureUnification::Selected => EffectiveUnification::Pinned(CargoUnification::Selected),
        FeatureUnification::Auto if promotion_eligible => {
            EffectiveUnification::Pinned(CargoUnification::Workspace)
        }
        FeatureUnification::Auto => EffectiveUnification::Ambient,
    }
}

/// Reject forwarded package selectors that would escape a per-package
/// cargo resolution. The parsed selector set is shared with promotion.
pub(crate) fn reject_forwarded_package_selectors(
    sweep: &PlannedSweep,
    forwarded: &ForwardedArgs,
) -> Result<(), DevError> {
    if !sweep.effective_unification().is_per_package() {
        return Ok(());
    }
    let offending = forwarded.package_mode_selectors();
    if offending.is_empty() {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "[[check]] '{}' runs under `feature_unification = \"package\"`, which resolves one cargo \
         invocation per package, but the forwarded args carry package selectors ({}). cargo unions \
         selection flags, so these would widen a resolution that must hold exactly one package. \
         Use brokkr's own `-p`, or the entry's `packages`.",
        sweep.label,
        offending.join(" ")
    )))
}

/// Direct execution can only honour args that shape the prebuild. These
/// flags would change the selected platform, execution policy, config, or
/// artifact roots and therefore fail before any build starts.
pub(crate) fn reject_direct_execution_args(
    sweep: &PlannedSweep,
    forwarded: &ForwardedArgs,
) -> Result<(), DevError> {
    let offending = forwarded.unsupported_direct_options();
    if offending.is_empty() {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "sweep '{}' runs its test binaries directly, and the forwarded cargo args carry {} - \
         which only cargo-mediated execution can honour. Drop the flag, or configure a \
         cargo-mediated test lane.",
        sweep.label,
        offending.join(" ")
    )))
}

/// Cargo target selector for one known test binary. Library-flavoured
/// targets all map to `--lib`; the four named target kinds keep their name.
pub(crate) fn cargo_target_selector(kind: &str, target: &str) -> Vec<String> {
    match kind {
        "test" | "bin" | "example" | "bench" => vec![format!("--{kind}"), target.to_owned()],
        _ => vec!["--lib".to_owned()],
    }
}

/// The target-kind args a serial or doc-only lane's `cargo test` carries. A
/// doc-only sweep runs doctests and nothing else - `--doc` is cargo's
/// exclusive doctest pseudo-target, and forwarded or configured selectors were
/// refused up front, so nothing can widen it. Otherwise doctests are excluded
/// unless the project opted in (`[test] doctests = true`): rustdoc's separate
/// doctest pass is too costly for the edit loop, and a complete claim runs
/// them in its derived carriers instead. `--tests` selects lib + bins +
/// integration but not doctests. A sweep that already carries an explicit
/// target selector (a profile's `--test <name>`, a forwarded one) decides its
/// targets itself, and `--tests` would wrongly broaden it. The serial lane's
/// preparation builds with exactly these (`prepare`'s `build_serial`).
pub(crate) fn serial_target_args(
    sweep: &PlannedSweep,
    doctests: bool,
    forwarded: &ForwardedArgs,
) -> Vec<String> {
    if sweep.lane_exec().is_doc_only() {
        vec!["--doc".into()]
    } else if !doctests && !serial_has_explicit_targets(sweep, forwarded) {
        vec!["--tests".into()]
    } else {
        Vec::new()
    }
}

pub(crate) fn serial_has_explicit_targets(sweep: &PlannedSweep, forwarded: &ForwardedArgs) -> bool {
    !sweep.lane_filters().targets.is_empty() || forwarded.has_target_selector()
}

pub(crate) fn lane_selects_only_doctests(sweep: &PlannedSweep, forwarded: &ForwardedArgs) -> bool {
    match lane_kind(sweep) {
        LaneKind::DocOnly => true,
        LaneKind::Serial => forwarded.selects_doctests(),
        LaneKind::Parallel | LaneKind::Isolated | LaneKind::Nextest => false,
    }
}

/// Doctest policy for complete claims, which refuse forwarded arguments.
pub(crate) fn lane_runs_doctests(sweep: &PlannedSweep, doctests: bool) -> bool {
    lane_runs_doctests_with_args(sweep, doctests, &ForwardedArgs::parse(&[]))
}

/// Cargo's default doctest pass is absent for an explicit target selector.
/// A positional TESTNAME only filters it: rustdoc still runs. An explicit
/// `--doc` selects only doctests.
pub(crate) fn lane_runs_doctests_with_args(
    sweep: &PlannedSweep,
    doctests: bool,
    forwarded: &ForwardedArgs,
) -> bool {
    !forwarded.no_run()
        && (lane_selects_only_doctests(sweep, forwarded)
            || (lane_kind(sweep) == LaneKind::Serial
                && doctests
                && !serial_has_explicit_targets(sweep, forwarded)))
}

/// Whether a cargo request carries the sweep's target selectors or only its
/// build shape. The latter leaves lane filters to the per-binary inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CargoSelectionPurpose {
    TestLane,
    Shape,
}

/// The cargo selection for one already planned resolution. This is the one
/// builder for profile, unification, package and projected feature flags; only
/// a test-lane request additionally carries the sweep's cargo target filters.
///
/// Every cargo run that compiles a sweep (clippy, rustdoc, the pre-build, the
/// test run, the per-binary reproduction and the coverage enumeration) goes
/// through here, because a profile or unification mismatch between any two
/// of them is a silent rebuild at best and lint results for a build that
/// never ran at worst.
pub(crate) fn cargo_selection_args(
    sweep: &PlannedSweep,
    run: &ResolutionRun,
    profile: crate::config::SweepProfile,
    purpose: CargoSelectionPurpose,
) -> Vec<String> {
    crate::build_purpose::sweep_args(
        sweep,
        run.package_args(),
        run.feature_args(),
        profile,
        if purpose == CargoSelectionPurpose::TestLane {
            sweep.lane_filters().cargo_args()
        } else {
            Vec::new()
        },
    )
}

/// The profile, unification pin, and projected package request for one
/// `build_packages` support build. Both `check` and `brokkr test` use this
/// fragment so the support executable is built under the sweep's graph.
pub(crate) fn support_selection_args(
    sweep: &PlannedSweep,
    request: &SupportRequest,
    profile: crate::config::SweepProfile,
) -> Vec<String> {
    crate::build_purpose::sweep_args(
        sweep,
        request.package_args(),
        request.feature_args(),
        profile,
        Vec::new(),
    )
}

/// How a sweep's tests execute.
pub(crate) fn lane_kind(sweep: &PlannedSweep) -> LaneKind {
    match sweep.lane_exec() {
        crate::profile::LaneExec::Serial { .. } => LaneKind::Serial,
        crate::profile::LaneExec::Parallel { .. } => LaneKind::Parallel,
        crate::profile::LaneExec::Isolated => LaneKind::Isolated,
        crate::profile::LaneExec::Nextest { .. } => LaneKind::Nextest,
        crate::profile::LaneExec::DocOnly { .. } => LaneKind::DocOnly,
    }
}

/// The consistent, copy-pasteable cargo command rendered from a planned
/// request and one binary's target. Forwarded target selectors are already
/// reflected in the planned binary list and do not broaden the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReproLine(String);

impl ReproLine {
    /// The command for one binary of a parallel lane, named by its selector
    /// kind (`lib` for every library flavour) and target.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn parallel_binary(
        sweep: &PlannedSweep,
        kind: &str,
        target: &str,
        request: &ResolutionRun,
        cwd: &Path,
        config_args: &[String],
        forwarded_cargo: &[String],
        libtest: &[String],
    ) -> Self {
        let mut args = vec!["test".to_owned()];
        args.extend(config_args.iter().cloned());
        // The resolution keeps its package and feature selection. The
        // binary narrows the target selector.
        args.extend(cargo_selection_args(
            sweep,
            request,
            sweep.cargo_profile(),
            CargoSelectionPurpose::Shape,
        ));
        args.extend(cargo_target_selector(kind, target));
        args.extend(forwarded_cargo.iter().cloned());
        if !libtest.is_empty() {
            args.push("--".into());
            args.extend(libtest.iter().cloned());
        }
        let command = crate::output::CommandLine {
            program: "cargo".as_ref(),
            args: &args,
            cwd,
        };
        Self(format!("failing command: {command}"))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A versioned, length-prefixed encoder for identity keys. Fields are
/// encoded in declaration order and enums use explicit tags; changing a
/// Rust `Debug` implementation therefore cannot silently change identity.
#[derive(Default)]
struct StableEncoder(Vec<u8>);

impl StableEncoder {
    fn tag(&mut self, value: u8) {
        self.0.push(value);
    }

    fn count(&mut self, value: usize) {
        self.0.extend_from_slice(&(value as u64).to_be_bytes());
    }

    fn string(&mut self, value: &str) {
        self.count(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    fn strings(&mut self, values: &[String]) {
        self.count(values.len());
        for value in values {
            self.string(value);
        }
    }

    fn pairs(&mut self, values: &[(String, String)]) {
        self.count(values.len());
        for (key, value) in values {
            self.string(key);
            self.string(value);
        }
    }

    fn profile(&mut self, value: Option<SweepProfile>) {
        match value {
            None => self.tag(0),
            Some(SweepProfile::Dev) => self.tag(1),
            Some(SweepProfile::Release) => self.tag(2),
        }
    }

    /// A sweep's target triple, appended last and only when set, so every
    /// host shape keeps the encoding (and so the id) it had before the key
    /// existed.
    fn target(&mut self, value: Option<&str>) {
        if let Some(triple) = value {
            self.string("target");
            self.string(triple);
        }
    }

    fn unification(&mut self, value: EffectiveUnification) {
        match value.describe() {
            None => self.tag(0),
            Some(mode) => {
                self.tag(1);
                self.string(mode);
            }
        }
    }

    fn finish(self) -> Vec<u8> {
        self.0
    }
}

/// Compile inputs shared by declared policy shapes and effective build
/// comparisons. The caller supplies the profile each identity accounts for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompileInputs {
    rustflags: Vec<String>,
    env: Vec<(String, String)>,
    profile: Option<SweepProfile>,
    unification: EffectiveUnification,
    target: Option<String>,
}

impl CompileInputs {
    fn of(sweep: &PlannedSweep, profile: Option<SweepProfile>) -> Self {
        Self {
            rustflags: sweep.rustflags.clone(),
            env: sweep
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            profile,
            unification: sweep.effective_unification(),
            target: sweep.target().map(str::to_owned),
        }
    }
}

/// The configured package/feature shape used to group policy universes.
/// Test exclusions change the universe. Support binaries are execution
/// inputs and have no effect on the set of test pairs it contains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredShape {
    packages: Vec<String>,
    test_exclude_packages: Vec<String>,
    features: Vec<String>,
    compile: CompileInputs,
}

impl DeclaredShape {
    pub(crate) fn of(sweep: &PlannedSweep) -> Self {
        Self {
            packages: sweep.packages.clone(),
            test_exclude_packages: sweep.test_exclude_packages.clone(),
            features: sweep.features.configured_key(),
            compile: CompileInputs::of(sweep, sweep.profile()),
        }
    }

    fn stable_encoding(&self) -> Vec<u8> {
        let mut out = StableEncoder::default();
        out.string("brokkr.declared-shape.v1");
        out.strings(&self.packages);
        out.strings(&self.test_exclude_packages);
        out.strings(&self.features);
        // Keep the persisted v1 field order even if CompileInputs changes
        // for the in-memory effective comparison.
        out.strings(&self.compile.rustflags);
        out.pairs(&self.compile.env);
        out.profile(self.compile.profile);
        out.unification(self.compile.unification);
        out.target(self.compile.target.as_deref());
        out.finish()
    }

    pub(crate) fn id(&self) -> ShapeId {
        let encoding = self.stable_encoding();
        ShapeId(format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&encoding)))
    }
}

/// Stable text form of one declared policy shape. It is minted only from
/// `DeclaredShape`, never from an effective request or a debug rendering.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub(crate) struct ShapeId(String);

impl From<String> for ShapeId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ShapeId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl Display for ShapeId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The phases a per-sweep selection exists for. Preparation reads Test's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionPhase {
    Clippy,
    Rustdoc,
    Test,
}

impl SelectionPhase {
    pub(crate) fn name(self) -> &'static str {
        self.phase().as_str()
    }

    // This subset makes other phases unrepresentable in lane selection.
    fn phase(self) -> Phase {
        match self {
            Self::Clippy => Phase::Clippy,
            Self::Rustdoc => Phase::Rustdoc,
            Self::Test => Phase::Test,
        }
    }

    /// `test_exclude_packages` narrows the test invocation only: clippy
    /// and rustdoc keep cargo's default selection.
    fn honours_test_exclusions(self) -> bool {
        self == Self::Test
    }
}

/// How many cargo resolutions a lane's selection is run as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolutions {
    /// One resolution over the whole selection.
    Combined,
    /// One resolution per operand (`feature_unification = "package"`):
    /// a batched multi-`-p` run resolves a graph none of them install
    /// under. Always EQUAL to the selection's operand list - same set,
    /// same order, no duplicates - so a configured glob is one resolution
    /// over every member it selects. That is accepted and documented, not
    /// an oversight: splitting the glob would change what a passing config
    /// runs, and a config that names its packages gets the split.
    PerPackage(Vec<String>),
}

impl Resolutions {
    /// The only constructor: derived from the selection, so it cannot
    /// disagree with it. Package mode over a selection that names no
    /// packages is a construction error, never repaired into one
    /// unscoped resolution.
    fn for_selection(
        sweep: &PlannedSweep,
        selection: &Selection,
        phase: SelectionPhase,
    ) -> Result<Self, DevError> {
        if let Some(p) = selection.packages()
            && has_duplicates(p)
        {
            return Err(DevError::Config(format!(
                "sweep '{}': its {} selection names a package twice ({}) - a brokkr bug, \
                 please report the `[[check]]` entry",
                sweep.label,
                phase.name(),
                p.join(", ")
            )));
        }
        if !sweep.effective_unification().is_per_package() {
            return Ok(Self::Combined);
        }
        match selection.packages() {
            Some(p) => Ok(Self::PerPackage(p.to_vec())),
            None => Err(DevError::Config(format!(
                "sweep '{}' resolves once per package (`feature_unification = \"package\"`), \
                 but its {} selection names no packages; package mode needs an explicit \
                 `packages` list",
                sweep.label,
                phase.name()
            ))),
        }
    }
}

/// A selection with its provenance dropped: what decides what cargo
/// selects, and nothing about who asked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProjectedSelection {
    Packages(Vec<String>),
    WorkspaceExcluding(Vec<String>),
    Bare,
}

impl ProjectedSelection {
    fn of(selection: &Selection) -> Self {
        match selection {
            Selection::Explicit(p) | Selection::Override { packages: p, .. } => {
                Self::Packages(p.clone())
            }
            Selection::WorkspaceExcluding(x) => Self::WorkspaceExcluding(x.clone()),
            Selection::Bare => Self::Bare,
        }
    }
}

/// A package name inside a build-identity key, where its type must not be
/// confused with a feature, flag, path, or test filter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct PkgName(String);

impl PkgName {
    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Resolution boundary for one request in an effective build.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Resolution {
    Combined,
    Package(PkgName),
}

impl serde::Serialize for Resolution {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Combined => serializer.serialize_none(),
            Self::Package(package) => serializer.serialize_some(package.as_str()),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Resolution {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self::from_option(value.as_deref()))
    }
}

impl Resolution {
    pub(crate) fn from_option(value: Option<&str>) -> Self {
        match value {
            Some(package) => Self::Package(PkgName(package.to_owned())),
            None => Self::Combined,
        }
    }

    pub(crate) fn as_option(&self) -> Option<&str> {
        match self {
            Self::Combined => None,
            Self::Package(package) => Some(package.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EffectiveBuildRequest {
    selection: ProjectedSelection,
    resolution: Resolution,
    features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SupportBuild {
    package: PkgName,
    features: Vec<String>,
}

/// What a lane effectively builds. In-memory dedupe uses field equality
/// over the compile inputs and concrete requests with provenance removed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EffectiveBuild {
    compile: CompileInputs,
    runs: Vec<EffectiveBuildRequest>,
    support: Vec<SupportBuild>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupportIdentity {
    Exclude,
    Include,
}

/// Which package rule ruled a `-p` package out of a sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionRule {
    /// The sweep's `test_exclude_packages` names it (test phase only).
    TestExcluded,
    /// The sweep has a `packages` list and it is not on it.
    NotListed,
    /// The sweep selects test targets (`tests`, `lib_tests`) and the package
    /// has none of them. Only a focused `brokkr test` run rules a package out
    /// for that. `check` admits it, and a package-mode lane then projects the
    /// selectors onto each resolution (`prepare::lane_selections`).
    NoSelectedTarget,
    /// No selected member in this resolution has a library for --doc.
    NoDocLibrary,
}

/// A package the invocation named and a sweep's rules did not admit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmissionNote {
    pub(crate) package: String,
    pub(crate) rule: AdmissionRule,
}

impl std::fmt::Display for AdmissionNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.rule {
            AdmissionRule::TestExcluded => {
                write!(
                    f,
                    "-p {} is in this sweep's test_exclude_packages",
                    self.package
                )
            }
            AdmissionRule::NotListed => {
                write!(
                    f,
                    "-p {} is not in this sweep's packages list",
                    self.package
                )
            }
            AdmissionRule::NoDocLibrary => {
                write!(
                    f,
                    "-p {} has no library that `cargo test --doc` can test",
                    self.package
                )
            }
            AdmissionRule::NoSelectedTarget => {
                write!(
                    f,
                    "-p {} has none of the test targets this sweep selects",
                    self.package
                )
            }
        }
    }
}

/// What a sweep's rules made of the invocation's package set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Admission {
    /// The admitted package operands, in invocation order, each once.
    pub(crate) kept: Vec<String>,
    /// One note per package not admitted, each once.
    pub(crate) notes: Vec<AdmissionNote>,
}

impl Admission {
    /// Drop whole resolutions only. Removing a bin from a combined build
    /// could change the features of the library tested alongside it. Cargo
    /// must still judge any operand we cannot resolve.
    fn filter_doc_resolutions(
        &mut self,
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        oracle: &FeatureOracle<'_>,
    ) -> Result<(), DevError> {
        let env: Vec<_> = sweep
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let workspace = oracle.in_env(console, &env)?;
        let empty = |operands: &[String]| {
            let selected = workspace.roster().matching_any(operands);
            selected.unmatched.is_empty()
                && selected
                    .members
                    .iter()
                    .all(|m| !workspace.has_doc_library(&m.name))
        };
        let per_package = sweep.effective_unification().is_per_package();
        if per_package || empty(&self.kept) {
            self.kept.retain(|package| {
                if per_package && !empty(std::slice::from_ref(package)) {
                    return true;
                }
                self.notes.push(AdmissionNote {
                    package: package.clone(),
                    rule: AdmissionRule::NoDocLibrary,
                });
                false
            });
        }
        Ok(())
    }

    fn keep(&mut self, operand: &str) {
        if !self.kept.iter().any(|kept| kept == operand) {
            self.kept.push(operand.to_owned());
        }
    }

    fn refuse(&mut self, package: &str, rule: AdmissionRule) {
        let note = AdmissionNote {
            package: package.to_owned(),
            rule,
        };
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }
}

/// The package rules of one sweep in one phase, as the operands it configures.
/// Every selection shares them. The exclusions come before the packages list,
/// so a package both rule out is reported as excluded.
struct PackageRules<'a> {
    excluded: &'a [String],
    /// Empty when the sweep lists no packages, which admits every one.
    listed: &'a [String],
    /// The lane runs once per kept operand, so each must select one member.
    per_package: bool,
}

impl<'a> PackageRules<'a> {
    fn of(sweep: &'a PlannedSweep, phase: SelectionPhase) -> Self {
        Self {
            excluded: if phase.honours_test_exclusions() {
                &sweep.test_exclude_packages
            } else {
                &[]
            },
            listed: &sweep.packages,
            per_package: sweep.effective_unification().is_per_package(),
        }
    }

    /// Judge the invocation's `-p` operands. The workspace is read only when
    /// the rules hold something to judge against and some operand is more
    /// than a plain name: plain names compare as strings, exactly.
    fn admit(
        &self,
        console: &ConsoleSession,
        operands: &[String],
        oracle: &FeatureOracle<'_>,
    ) -> Result<Admission, DevError> {
        let mut rules = self.excluded.iter().chain(self.listed).peekable();
        let by_name =
            rules.peek().is_none() || rules.chain(operands).all(|operand| is_plain_name(operand));
        if !by_name {
            return Ok(self.admit_members(operands, oracle.get(console)?.roster()));
        }
        let mut out = Admission::default();
        for operand in operands {
            self.admit_spelling(operand, &mut out);
        }
        Ok(out)
    }

    fn rule_against(&self, excluded: bool, listed: bool) -> Option<AdmissionRule> {
        if excluded {
            Some(AdmissionRule::TestExcluded)
        } else {
            (!self.listed.is_empty() && !listed).then_some(AdmissionRule::NotListed)
        }
    }

    /// Judge an operand by its spelling. Right for plain names, and all there
    /// is for one that selects no member.
    fn admit_spelling(&self, operand: &String, out: &mut Admission) {
        let (excluded, listed) = (
            self.excluded.contains(operand),
            self.listed.contains(operand),
        );
        match self.rule_against(excluded, listed) {
            Some(rule) => out.refuse(operand, rule),
            None => out.keep(operand),
        }
    }

    /// Judge the members each operand selects.
    ///
    /// An operand admitted whole stays as the user wrote it. The sweep's own
    /// spelling of the package never replaces it: `-p foo` then means the same
    /// in every sweep, and two sweeps narrowed to one package still fold.
    /// Where the rules split an operand, or a glob must become one resolution
    /// per member, each member is named by its package ID. Its bare name could
    /// be ambiguous beside a dependency, which the glob never was.
    fn admit_members(&self, operands: &[String], members: &WorkspaceMembers) -> Admission {
        let excluded = members.matching_any(self.excluded);
        let listed = members.matching_any(self.listed);
        let mut out = Admission::default();
        let mut covered: Vec<&str> = Vec::new();
        for operand in operands {
            let found = members.matching(operand);
            if found.is_empty() {
                self.admit_spelling(operand, &mut out);
                continue;
            }
            let mut admitted = Vec::new();
            for member in &found {
                let (excluded, listed) = (
                    excluded.contains(&member.name),
                    listed.contains(&member.name),
                );
                match self.rule_against(excluded, listed) {
                    None => admitted.push(*member),
                    Some(rule) if found.len() == 1 => out.refuse(operand, rule),
                    Some(rule) => out.refuse(&member.name, rule),
                }
            }
            let whole = admitted.len() == found.len();
            let fresh: Vec<_> = admitted
                .iter()
                .filter(|m| !covered.contains(&m.name.as_str()))
                .collect();
            if whole && !self.per_package {
                // Cargo unions overlapping operands, and judges each one.
                out.keep(operand);
            } else if whole && found.len() == 1 {
                if !fresh.is_empty() {
                    out.keep(operand);
                }
            } else {
                for member in &fresh {
                    out.keep(&member.id.to_string());
                }
            }
            covered.extend(admitted.iter().map(|m| m.name.as_str()));
        }
        out
    }
}

/// A lane the phase is eligible to attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attempt {
    selection: Selection,
    resolutions: Resolutions,
    notes: Vec<AdmissionNote>,
    /// One request per resolution, in order - constructed once, with the
    /// selection, never recreated on demand.
    runs: Vec<ResolutionRun>,
    /// One request per `build_packages` entry, in order.
    support: Vec<SupportRequest>,
    /// The feature argv the lane carries in at least one run: what a
    /// lane-level description renders.
    features: Vec<String>,
}

impl Attempt {
    /// Build an attempt and its requests. `domain` is the sweep's
    /// configured selection for the phase (before any override or
    /// per-package split): what its feature tokens were written against.
    fn build(
        console: &ConsoleSession,
        sweep: &PlannedSweep,
        selection: Selection,
        resolutions: Resolutions,
        notes: Vec<AdmissionNote>,
        domain: &Selection,
        oracle: &FeatureOracle<'_>,
    ) -> Result<Self, DevError> {
        let selections: Vec<(Option<String>, Selection)> = match &resolutions {
            Resolutions::Combined => vec![(None, selection.clone())],
            Resolutions::PerPackage(packages) => packages
                .iter()
                .map(|p| (Some(p.clone()), selection.narrowed_to(p)))
                .collect(),
        };
        let mut runs = Vec::with_capacity(selections.len());
        for (resolution, sel) in selections {
            runs.push(ResolutionRun::new(
                console, sweep, resolution, sel, domain, oracle,
            )?);
        }
        let mut support = Vec::with_capacity(sweep.build_packages.len());
        for pkg in &sweep.build_packages {
            support.push(SupportRequest::new(
                console,
                sweep,
                pkg.clone(),
                &domain.build_selection(),
                oracle,
            )?);
        }
        let cfg = &sweep.features;
        let carried: Vec<String> = cfg
            .tokens
            .iter()
            .filter(|t| {
                runs.iter()
                    .any(|r| !r.dropped().iter().any(|d| &d.token == *t))
            })
            .cloned()
            .collect();
        let features = cfg.argv_with(&carried);
        Ok(Self {
            selection,
            resolutions,
            notes,
            runs,
            support,
            features,
        })
    }

    pub(crate) fn selection(&self) -> &Selection {
        &self.selection
    }

    /// The support pre-builds, in `build_packages` order.
    pub(crate) fn support(&self) -> &[SupportRequest] {
        &self.support
    }

    /// The one request of a lane that runs a single combined resolution;
    /// `None` under package mode.
    pub(crate) fn combined_run(&self) -> Option<&ResolutionRun> {
        match (&self.resolutions, self.runs.as_slice()) {
            (Resolutions::Combined, [one]) => Some(one),
            _ => None,
        }
    }

    /// The feature argv the lane carries in at least one of its runs -
    /// for a lane-level description, never a cargo argv.
    pub(crate) fn described_features(&self) -> &[String] {
        &self.features
    }

    /// The effective key of what this lane compiles: everything
    /// compile-affecting about the sweep plus every request, provenance
    /// excluded. `profile` is `None` where the caller substitutes its own
    /// answer (`brokkr test`'s effective debug).
    fn effective_build(
        &self,
        sweep: &PlannedSweep,
        profile: Option<SweepProfile>,
        support_identity: SupportIdentity,
    ) -> EffectiveBuild {
        EffectiveBuild {
            compile: CompileInputs::of(sweep, profile),
            runs: self
                .runs
                .iter()
                .map(|r| EffectiveBuildRequest {
                    selection: ProjectedSelection::of(&r.selection),
                    resolution: Resolution::from_option(r.resolution.as_deref()),
                    features: r.feature_args().to_vec(),
                })
                .collect(),
            support: match support_identity {
                SupportIdentity::Exclude => Vec::new(),
                SupportIdentity::Include => self
                    .support
                    .iter()
                    .map(|s| SupportBuild {
                        package: PkgName(s.package().to_owned()),
                        features: s.feature_args().to_vec(),
                    })
                    .collect(),
            },
        }
    }

    /// Consumers iterate [`Self::runs`]; this is the invariant's witness.
    #[cfg(test)]
    pub(crate) fn resolutions(&self) -> &Resolutions {
        &self.resolutions
    }

    /// The invocation packages this sweep's rules did not admit.
    pub(crate) fn notes(&self) -> &[AdmissionNote] {
        &self.notes
    }

    /// The cargo resolutions this lane runs as, in order.
    pub(crate) fn runs(&self) -> &[ResolutionRun] {
        &self.runs
    }

    /// The request of the resolution `resolution` names.
    pub(crate) fn run_for(&self, resolution: Option<&str>) -> Option<&ResolutionRun> {
        self.runs
            .iter()
            .find(|r| r.resolution.as_deref() == resolution)
    }
}

/// A lane the invocation leaves out before anything is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Excluded {
    cause: ExclusionCause,
    /// The invocation packages the lane's rules did not admit. Under
    /// [`ExclusionCause::Packages`] they are the whole explanation; under a
    /// profile cause they are only what the package rules also said.
    notes: Vec<AdmissionNote>,
}

/// Why a lane was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExclusionCause {
    /// Its rules admit none of the invocation's packages; the notes say how.
    Packages,
    /// It requires the profile the invocation's `--debug`/`--release` did
    /// not ask for (`profile_required`, `brokkr test` only).
    Profile(ProfileConflict),
}

impl Excluded {
    fn packages(notes: Vec<AdmissionNote>) -> Self {
        Self {
            cause: ExclusionCause::Packages,
            notes,
        }
    }

    pub(crate) fn cause(&self) -> ExclusionCause {
        self.cause
    }

    pub(crate) fn package_notes(&self) -> &[AdmissionNote] {
        &self.notes
    }

    /// Why the lane is not attempted.
    pub(crate) fn reason(&self) -> String {
        match self.cause {
            ExclusionCause::Packages => join_notes(&self.notes),
            ExclusionCause::Profile(conflict) => conflict.to_string(),
        }
    }
}

/// A lane whose work an EARLIER attempted lane of the same phase already
/// covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Deduped {
    onto: LaneIdx,
    selection: Selection,
    notes: Vec<AdmissionNote>,
    /// The tokens this lane's own requests dropped, kept although the
    /// requests themselves are not: a lane folded onto another still
    /// narrowed its own features, and that is announced like any other.
    drops: Vec<(String, DroppedToken)>,
}

impl Deduped {
    /// The index of the earlier attempted lane.
    pub(crate) fn onto(&self) -> LaneIdx {
        self.onto
    }

    pub(crate) fn selection(&self) -> &Selection {
        &self.selection
    }

    pub(crate) fn notes(&self) -> &[AdmissionNote] {
        &self.notes
    }
}

/// A lane this phase does not apply to at all (rustdoc's doctest
/// carriers), with what the rules made of the invocation regardless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotApplicable {
    reason: &'static str,
    admission: Admission,
}

impl NotApplicable {
    pub(crate) fn reason(&self) -> &'static str {
        self.reason
    }

    pub(crate) fn admission(&self) -> &Admission {
        &self.admission
    }
}

/// One sweep's disposition in one phase. An enum by disposition, so a
/// pairing that makes no sense (a deduped lane with resolutions, an
/// excluded lane with a selection) cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaneEntry {
    /// The phase does not run: no admission was computed.
    Disabled(&'static str),
    Excluded(Excluded),
    Attempt(Attempt),
    Deduped(Deduped),
    NotApplicable(NotApplicable),
}

impl LaneEntry {
    pub(crate) fn attempt(&self) -> Option<&Attempt> {
        match self {
            Self::Attempt(a) => Some(a),
            _ => None,
        }
    }

    /// The invocation packages this sweep's rules did not admit, whatever
    /// its disposition.
    pub(crate) fn notes(&self) -> &[AdmissionNote] {
        match self {
            Self::Disabled(_) => &[],
            Self::Excluded(e) => e.package_notes(),
            Self::Attempt(a) => a.notes(),
            Self::Deduped(d) => d.notes(),
            Self::NotApplicable(n) => &n.admission().notes,
        }
    }

    /// Why this lane is not attempted; `None` for an attempt.
    pub(crate) fn skip_reason(&self) -> Option<String> {
        match self {
            Self::Attempt(_) => None,
            Self::Disabled(r) | Self::NotApplicable(NotApplicable { reason: r, .. }) => {
                Some((*r).to_owned())
            }
            Self::Excluded(e) => Some(e.reason()),
            Self::Deduped(d) => Some(format!("deduped onto lane {}", d.onto.get())),
        }
    }
}

pub(super) const PHASE_SKIPPED: &str = "the phase does not run";
const DOCTEST_CARRIER: &str = "doctest carrier, no build shape of its own";
const DERIVED_CARRIER: &str = "derived doctest carrier, linted with the lane it was derived from";

/// The doctest carriers a `certifies = "complete"` run adds: one per tested
/// build its configured lanes leave without one.
///
/// The obligation is per tested build, not per profile: a doctest under
/// `cfg(feature = "ffi")` compiles only in a build with that feature, so one
/// workspace doc twin cannot stand in for a package-scoped feature lane. A
/// build is identified by the test phase's [`EffectiveBuild`] with support
/// builds included - every concrete request (selection, resolution boundary,
/// projected features), unification, profile, target, rustflags, env and the
/// `build_packages` a doctest can run - which is exactly what a clone of the
/// lane with doc-only execution builds, since a complete claim refuses `-p`
/// and every request comes from the lane's own configuration.
///
/// A configured `doc_only` lane discharges the build it equals. Every other
/// non-curated lane whose resolutions reach a doctested member and whose build
/// no carrier holds yet gets [`PlannedSweep::doctest_carrier`]; equal builds
/// collapse onto the first. A curated lane runs a hand-picked subset by
/// declaration and owes nothing on its own.
///
/// `reserved` holds labels a carrier may not take beyond the tested lanes'
/// own: the run's lint lanes, which are no part of the obligation and so are
/// kept out of `sweeps`.
pub(crate) fn derive_doctest_carriers(
    console: &ConsoleSession,
    sweeps: &[PlannedSweep],
    reserved: &[&str],
    mut owes_doctests: impl FnMut(&PlannedSweep, &Attempt) -> Result<bool, DevError>,
    oracle: &FeatureOracle<'_>,
) -> Result<Vec<PlannedSweep>, DevError> {
    let test = PhaseSelection::for_check(console, SelectionPhase::Test, sweeps, &[], oracle)?;
    let key = |i: usize, sweep: &PlannedSweep| {
        test.attempt(LaneIdx::new(i))
            .map(|a| a.effective_build(sweep, sweep.profile(), SupportIdentity::Include))
    };
    let mut carried: Vec<EffectiveBuild> = sweeps
        .iter()
        .enumerate()
        .filter(|(_, s)| s.lane_exec().is_doc_only())
        .filter_map(|(i, s)| key(i, s))
        .collect();
    let mut labels: Vec<String> = sweeps
        .iter()
        .map(|s| s.label.clone())
        .chain(reserved.iter().map(|r| (*r).to_owned()))
        .collect();
    let mut out = Vec::new();
    for (i, sweep) in sweeps.iter().enumerate() {
        if sweep.lane_exec().is_doc_only() || sweep.curated {
            continue;
        }
        let Some(attempt) = test.attempt(LaneIdx::new(i)) else {
            continue;
        };
        if !owes_doctests(sweep, attempt)? {
            continue;
        }
        let build = attempt.effective_build(sweep, sweep.profile(), SupportIdentity::Include);
        if carried.contains(&build) {
            continue;
        }
        carried.push(build);
        // The display label only: identity is the typed origin. Kept unique
        // because every report names a sweep by its label.
        let mut label = format!("{} (doctests)", sweep.label);
        let mut n = 2;
        while labels.contains(&label) {
            label = format!("{} (doctests {n})", sweep.label);
            n += 1;
        }
        labels.push(label.clone());
        out.push(sweep.doctest_carrier(label));
    }
    Ok(out)
}

/// What a phase dedupes on.
enum Dedupe<'a> {
    /// `check`'s test lanes never dedupe: their filters and execution
    /// policies differ even where their builds do not.
    Never,
    /// Clippy and rustdoc: two lanes compiling the same requests under
    /// the same compile inputs ([`EffectiveBuild`]) are one lint (or doc)
    /// surface.
    BuildShape,
    /// `brokkr test`: two lanes that would execute identically
    /// ([`ExecProjection`]), with each sweep's effective profile. A sweep
    /// whose required profile the invocation contradicts has none: it is
    /// excluded before any request or dedupe candidate is built.
    Execution(&'a dyn Fn(&PlannedSweep) -> Result<SweepProfile, ProfileConflict>),
}

impl Dedupe<'_> {
    /// The profile a lane executes under where the dedupe compares it
    /// (`None` elsewhere), or the conflict that leaves the lane out.
    fn execution_profile(
        &self,
        sweep: &PlannedSweep,
    ) -> Result<Option<SweepProfile>, ProfileConflict> {
        match self {
            Self::Execution(profile_of) => profile_of(sweep).map(Some),
            Self::Never | Self::BuildShape => Ok(None),
        }
    }
}

/// A selection refusal with structured fields; its displayed wording is
/// the user-facing message passed to the existing command error path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectionRefusal {
    NothingReached {
        phase: SelectionPhase,
        packages: Vec<String>,
        applicable: Vec<String>,
    },
}

impl Display for SelectionRefusal {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NothingReached {
                phase: SelectionPhase::Test,
                packages,
                ..
            } => write!(
                f,
                "-p {}: no test sweep admits the selection; zero tests ran",
                packages.join(" -p ")
            ),
            Self::NothingReached {
                phase,
                packages,
                applicable,
            } => write!(
                f,
                "-p {}: every sweep's config rules the selection out ({}); nothing reached {}",
                packages.join(" -p "),
                applicable.join(", "),
                phase.name()
            ),
        }
    }
}

/// One phase's selection: one entry per active sweep, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhaseSelection {
    phase: SelectionPhase,
    enabled: bool,
    /// The invocation's override package set (CLI `-p`, or `brokkr test`'s
    /// package); empty when the sweeps' own selections stand.
    overrides: Vec<String>,
    entries: Lanes<LaneEntry>,
    /// "Nothing reached this phase" - stored here at construction and
    /// reported at the phase boundary, never raised here.
    refusal: Option<SelectionRefusal>,
}

impl PhaseSelection {
    /// A phase that does not run: every entry `Disabled`, nothing
    /// validated, no refusal.
    pub(crate) fn disabled(
        phase: SelectionPhase,
        sweeps: &[PlannedSweep],
        reason: &'static str,
    ) -> Self {
        Self {
            phase,
            enabled: false,
            overrides: Vec::new(),
            entries: Lanes::from_sweeps(sweeps, |_, _| LaneEntry::Disabled(reason)),
            refusal: None,
        }
    }

    /// `brokkr check`'s (and `brokkr clippy`'s) selection for one enabled
    /// phase. `cli` is the CLI `-p` set; empty leaves every sweep's own
    /// selection standing.
    pub(crate) fn for_check(
        console: &ConsoleSession,
        phase: SelectionPhase,
        sweeps: &[PlannedSweep],
        cli: &[String],
        oracle: &FeatureOracle<'_>,
    ) -> Result<Self, DevError> {
        let dedupe = match phase {
            SelectionPhase::Test => Dedupe::Never,
            SelectionPhase::Clippy | SelectionPhase::Rustdoc => Dedupe::BuildShape,
        };
        let provenance = (!cli.is_empty()).then_some(Provenance::Cli);
        let mut selection = Self::construct(
            console,
            phase,
            sweeps,
            cli,
            provenance,
            &[],
            &dedupe,
            oracle,
        )?;
        selection.refusal = selection.nothing_reached(sweeps);
        Ok(selection)
    }

    /// `brokkr test`'s selection: its resolved package ALWAYS overrides,
    /// whatever its source, and lanes that would execute identically
    /// dedupe ([`ExecProjection`]). `profile_of` is each sweep's effective
    /// profile, or the conflict that leaves it out of the run
    /// (`resolve_eligible`). Apply `--sweep` before this.
    /// `untargeted[i]` marks a sweep whose target selection, projected onto
    /// `package`, selects nothing: it is excluded, ahead of the dedupe and of
    /// any support build, rather than run with no selector - which would
    /// select every test target. A profile conflict excludes a sweep at the
    /// same point, after the package rules.
    pub(crate) fn for_brokkr_test(
        console: &ConsoleSession,
        sweeps: &[PlannedSweep],
        package: &str,
        source: TestPackageSource,
        untargeted: &[bool],
        profile_of: &dyn Fn(&PlannedSweep) -> Result<SweepProfile, ProfileConflict>,
        oracle: &FeatureOracle<'_>,
    ) -> Result<Self, DevError> {
        Self::construct(
            console,
            SelectionPhase::Test,
            sweeps,
            &[package.to_owned()],
            Some(Provenance::ResolvedPackage(source)),
            untargeted,
            &Dedupe::Execution(profile_of),
            oracle,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn construct(
        console: &ConsoleSession,
        phase: SelectionPhase,
        sweeps: &[PlannedSweep],
        overrides: &[String],
        provenance: Option<Provenance>,
        untargeted: &[bool],
        dedupe: &Dedupe<'_>,
        oracle: &FeatureOracle<'_>,
    ) -> Result<Self, DevError> {
        let mut shapes: Vec<(EffectiveBuild, LaneIdx)> = Vec::new();
        let mut projections: Vec<(ExecProjection, LaneIdx)> = Vec::new();
        let entries = Lanes::try_from_sweeps(sweeps, |i, sweep| -> Result<LaneEntry, DevError> {
            let mut admission = match provenance {
                Some(_) => PackageRules::of(sweep, phase).admit(console, overrides, oracle)?,
                None => Admission::default(),
            };
            if untargeted.get(i.get()).copied().unwrap_or(false) && !admission.kept.is_empty() {
                return Ok(LaneEntry::Excluded(Excluded::packages(
                    admission
                        .kept
                        .iter()
                        .map(|package| AdmissionNote {
                            package: package.clone(),
                            rule: AdmissionRule::NoSelectedTarget,
                        })
                        .collect(),
                )));
            }
            if phase == SelectionPhase::Rustdoc
                && matches!(sweep.lane_exec(), crate::profile::LaneExec::DocOnly { .. })
            {
                return Ok(LaneEntry::NotApplicable(NotApplicable {
                    reason: DOCTEST_CARRIER,
                    admission,
                }));
            }
            // A derived carrier compiles exactly what its source lane does,
            // which that lane's own entry already lints.
            if phase != SelectionPhase::Test && sweep.origin.is_derived_carrier() {
                return Ok(LaneEntry::NotApplicable(NotApplicable {
                    reason: DERIVED_CARRIER,
                    admission,
                }));
            }
            if phase == SelectionPhase::Test
                && !admission.kept.is_empty()
                && sweep.lane_exec().is_doc_only()
                && !sweep.origin.is_derived_carrier()
            {
                admission.filter_doc_resolutions(console, sweep, oracle)?;
            }
            let Admission { kept, notes } = admission;
            // The domain the sweep's feature tokens were written against:
            // its own selection for this phase, before any override or
            // per-package split.
            let configured = Selection::configured(sweep, phase);
            let selection = match provenance {
                Some(_) if kept.is_empty() => {
                    return Ok(LaneEntry::Excluded(Excluded::packages(notes)));
                }
                Some(provenance) => Selection::Override {
                    packages: kept,
                    provenance,
                },
                None => configured.clone(),
            };
            // A required profile the invocation contradicts leaves the lane
            // out like a package rule does: no request, no dedupe candidate,
            // so it neither absorbs an eligible twin nor folds onto one.
            let execution_profile = match dedupe.execution_profile(sweep) {
                Ok(profile) => profile,
                Err(conflict) => {
                    let cause = ExclusionCause::Profile(conflict);
                    return Ok(LaneEntry::Excluded(Excluded { cause, notes }));
                }
            };
            // Validated for every lane that has a selection, deduped ones
            // included: an invalid pairing is never repaired, nor hidden.
            let resolutions = Resolutions::for_selection(sweep, &selection, phase)?;
            let attempt = Attempt::build(
                console,
                sweep,
                selection,
                resolutions,
                notes,
                &configured,
                oracle,
            )?;
            let onto = match dedupe {
                Dedupe::Never => None,
                Dedupe::BuildShape => {
                    let build =
                        attempt.effective_build(sweep, sweep.profile(), SupportIdentity::Exclude);
                    let onto = shapes
                        .iter()
                        .find(|(candidate, _)| *candidate == build)
                        .map(|(_, j)| *j);
                    if onto.is_none() {
                        shapes.push((build, i));
                    }
                    onto
                }
                Dedupe::Execution(_) => {
                    let debug = execution_profile == Some(SweepProfile::Dev);
                    let p = ExecProjection::of(sweep, &attempt, debug);
                    let onto = projections.iter().find(|(k, _)| *k == p).map(|(_, j)| *j);
                    if onto.is_none() {
                        projections.push((p, i));
                    }
                    onto
                }
            };
            Ok(match onto {
                Some(onto) => {
                    let drops = attempt.drop_records();
                    LaneEntry::Deduped(Deduped {
                        onto,
                        selection: attempt.selection,
                        notes: attempt.notes,
                        drops,
                    })
                }
                None => LaneEntry::Attempt(attempt),
            })
        })?;
        Ok(Self {
            phase,
            enabled: true,
            overrides: overrides.to_vec(),
            entries,
            refusal: None,
        })
    }

    /// The refusal of a run whose CLI `-p` rules every applicable sweep
    /// out of this phase: nothing would be checked, which must not read as
    /// clean. A phase with no applicable sweep at all (rustdoc over only
    /// doctest carriers) is not refused.
    fn nothing_reached(&self, sweeps: &[PlannedSweep]) -> Option<SelectionRefusal> {
        if !self.enabled || self.overrides.is_empty() {
            return None;
        }
        if self
            .entries
            .iter()
            .any(|e| matches!(e, LaneEntry::Attempt(_)))
        {
            return None;
        }
        let applicable: Vec<&str> = self
            .entries
            .iter_with(sweeps)
            .filter(|(_, _, e)| !matches!(e, LaneEntry::NotApplicable(_) | LaneEntry::Disabled(_)))
            .map(|(_, s, _)| s.label.as_str())
            .collect();
        if applicable.is_empty() {
            return None;
        }
        Some(SelectionRefusal::NothingReached {
            phase: self.phase,
            packages: self.overrides.clone(),
            applicable: applicable.into_iter().map(str::to_owned).collect(),
        })
    }

    pub(crate) fn phase(&self) -> SelectionPhase {
        self.phase
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The invocation's override package set; empty when none.
    pub(crate) fn overrides(&self) -> &[String] {
        &self.overrides
    }

    pub(crate) fn entries(&self) -> &Lanes<LaneEntry> {
        &self.entries
    }

    pub(crate) fn entry(&self, sweep: LaneIdx) -> Option<&LaneEntry> {
        self.entries.get(sweep)
    }

    pub(crate) fn attempt(&self, sweep: LaneIdx) -> Option<&Attempt> {
        self.entry(sweep).and_then(LaneEntry::attempt)
    }

    pub(crate) fn refusal(&self) -> Option<&SelectionRefusal> {
        self.refusal.as_ref()
    }

    /// Report the stored refusal, at the phase boundary.
    pub(crate) fn check_refusal(&self) -> Result<(), DevError> {
        match &self.refusal {
            Some(refusal) => Err(DevError::Config(refusal.to_string())),
            None => Ok(()),
        }
    }
}

/// What `brokkr test` dedupes on: everything that decides what a lane
/// builds and executes, and nothing about where its selection came from.
///
/// The lane's [`EffectiveBuild`] - every run request (effective selection
/// WITHOUT provenance, resolution boundary, projected features) and
/// support request, unification, rustflags, env - with the effective
/// debug answer in place of the configured profile (which `--debug`/
/// `--release` can override), and `doc_only` - a sweep and its doctest
/// twin run different things. Admission notes are outside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExecProjection {
    key: EffectiveBuild,
    debug: bool,
    doc_only: bool,
    /// The (projected) target selection and exclusions: two sweeps of one
    /// build that select different harnesses search different tests, and
    /// folding one onto the other would lose a test only the second holds.
    targets: Vec<crate::profile::TargetSelector>,
    exclude: Vec<crate::profile::TargetName>,
}

impl ExecProjection {
    fn of(sweep: &PlannedSweep, attempt: &Attempt, debug: bool) -> Self {
        Self {
            key: attempt.effective_build(sweep, None, SupportIdentity::Include),
            debug,
            doc_only: matches!(sweep.lane_exec(), crate::profile::LaneExec::DocOnly { .. }),
            targets: sweep.lane_filters().targets.clone(),
            exclude: sweep.lane_filters().exclude.clone(),
        }
    }
}

/// One line per dropped token per lane: the run (or support build) that
/// does not carry it, and the members that route it. Rendered once per
/// lane however many phases share the request - the same text from two
/// phases is one line. Each selection comes with the lanes it was built over:
/// a `check` run's test selection covers fewer lanes than its clippy one.
pub(crate) fn feature_drop_lines(phases: &[(&[PlannedSweep], &PhaseSelection)]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut push = |line: String| {
        if !lines.contains(&line) {
            lines.push(line);
        }
    };
    for (sweeps, phase) in phases.iter().filter(|(_, p)| p.is_enabled()) {
        for (_, sweep, entry) in phase.entries().iter_with(sweeps) {
            // Attempted and deduped lanes alike: a dedupe decides who runs,
            // never whether a lane's narrowing is said.
            let drops = match entry {
                LaneEntry::Attempt(a) => a.drop_records(),
                LaneEntry::Deduped(d) => d.drops.clone(),
                _ => continue,
            };
            for (scope, d) in &drops {
                push(drop_line(&sweep.label, scope, d));
            }
        }
    }
    lines
}

impl Attempt {
    /// Every token this lane's requests dropped, with the request's scope
    /// as the announcement names it (`-p x`, `build y`).
    fn drop_records(&self) -> Vec<(String, DroppedToken)> {
        let mut out = Vec::new();
        for run in &self.runs {
            let scope = match run.selection.packages() {
                Some(p) => p
                    .iter()
                    .map(|p| format!("-p {p}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                None => "default selection".to_owned(),
            };
            out.extend(run.dropped().iter().map(|d| (scope.clone(), d.clone())));
        }
        for s in &self.support {
            out.extend(
                s.dropped()
                    .iter()
                    .map(|d| (format!("build {}", s.package()), d.clone())),
            );
        }
        out
    }
}

fn drop_line(label: &str, scope: &str, d: &DroppedToken) -> String {
    format!(
        "sweep {label}, {scope}: dropped {} (applies to {} only)",
        d.token,
        d.routed_by.join(", ")
    )
}

/// The member-check phase's selection. Which members exist is a cargo
/// metadata fact, so the member set itself is resolved when the phase runs;
/// this decides only whether it runs.
#[derive(Debug, Clone)]
pub(crate) enum MemberSelection {
    /// The phase does not apply to this run: no `[member_check]`, its
    /// cadence rules the claim out, or the phase is skipped.
    NotApplicable(&'static str),
    /// Run it, over the workspace members (less `skip`), intersected with
    /// the invocation's `-p` set when there is one.
    Eligible {
        cfg: crate::config::MemberCheckConfig,
        cli: Vec<String>,
    },
}

impl MemberSelection {
    pub(crate) fn build(
        cfg: Option<&crate::config::MemberCheckConfig>,
        cli: &[String],
        certifies: Option<Certifies>,
        enabled: bool,
    ) -> Self {
        if !enabled {
            return Self::NotApplicable(PHASE_SKIPPED);
        }
        let Some(cfg) = cfg else {
            return Self::NotApplicable("no [member_check] table or [bin] install list");
        };
        if !crate::config::Claim::new(certifies).runs(cfg.when) {
            return Self::NotApplicable("the member check's cadence rules this run out");
        }
        Self::Eligible {
            cfg: cfg.clone(),
            cli: cli.to_vec(),
        }
    }
}

/// The `[[fixture_lint]]` entries this run lints: each entry's own cadence
/// against the claim. Independent of `-p` - a fixture is not a workspace
/// package.
pub(crate) fn fixture_lint_selection(
    entries: &[crate::config::FixtureLint],
    certifies: Option<Certifies>,
    enabled: bool,
) -> Vec<crate::config::FixtureLint> {
    if !enabled {
        return Vec::new();
    }
    let claim = crate::config::Claim::new(certifies);
    entries
        .iter()
        .filter(|e| claim.runs(e.when))
        .cloned()
        .collect()
}

/// What one tested lane executes, as far as planning decides it: the identity
/// two test plans are compared by. Everything else about a lane comes from the
/// config, which one run reads once. The build leaves out who asked for it and
/// why a feature was dropped, so a change in an explanation is not a change of
/// lanes. The concrete members, targets and doctest obligations behind an
/// equal request are preparation's to read, never compared here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TestedLane {
    label: String,
    /// A configured `doc_only` lane owes every resolution a rustdoc stream. A
    /// derived carrier owes only some, so equal builds are not equal lanes.
    origin: crate::profile::SweepOrigin,
    doc_only: bool,
    /// `None` for a lane the selection does not attempt.
    build: Option<EffectiveBuild>,
}

impl TestedLane {
    pub(crate) fn label(&self) -> &str {
        &self.label
    }
}

/// The identities of the tested lanes, in lane order. The order is part of the
/// answer, because the warm-up builds are kept by lane index.
pub(crate) fn tested_lanes(sweeps: &[PlannedSweep], test: &PhaseSelection) -> Vec<TestedLane> {
    sweeps
        .iter()
        .enumerate()
        .map(|(i, sweep)| TestedLane {
            label: sweep.label.clone(),
            origin: sweep.origin.clone(),
            doc_only: sweep.lane_exec().is_doc_only(),
            build: test
                .attempt(LaneIdx::new(i))
                .map(|a| a.effective_build(sweep, sweep.profile(), SupportIdentity::Include)),
        })
        .collect()
}

/// Every lane clippy and rustdoc cover in one `brokkr check` run: the tested
/// sweeps (configured, then any doctest carriers a complete claim derived),
/// then the `[[lint_sweep]]` lanes. The test machinery - preparation, the test
/// phase, the coverage audit, the doc-only rules - takes the test plan's own
/// sweeps and never sees a lint lane. The lint lanes sit at the end, so a
/// [`LaneIdx`] means the same sweep in every phase of one plan.
///
/// The test lanes can be planned again after the diagnostics are done. These
/// stay what the diagnostics ran, so the tested prefix has no accessor.
///
/// A lint lane equal to a tested build folds onto it in clippy and rustdoc
/// (never the reverse: dedupe folds onto an earlier lane), and label
/// reservation may rename a derived doctest carrier. The tested lanes'
/// compile inputs, test obligations and preparation scheduling are untouched.
#[derive(Debug, Clone)]
pub(crate) struct LintedLanes {
    lanes: Vec<PlannedSweep>,
    tested: usize,
}

impl LintedLanes {
    /// Refuses a lint label equal to a tested one: the two would read as one
    /// sweep in the `--json` trailer. Load validation and carrier label
    /// reservation leave only the legacy `all-features` sweep to reach this.
    pub(crate) fn new(
        tested: Vec<PlannedSweep>,
        lint: Vec<PlannedSweep>,
    ) -> Result<Self, DevError> {
        if let Some(clash) = lint
            .iter()
            .find(|l| tested.iter().any(|t| t.label == l.label))
        {
            return Err(DevError::Config(format!(
                "[[lint_sweep]] '{}' has the label of a sweep this run tests; rename the lint sweep",
                clash.label
            )));
        }
        let count = tested.len();
        let mut lanes = tested;
        lanes.extend(lint);
        Ok(Self {
            lanes,
            tested: count,
        })
    }

    /// The lint lanes alone.
    pub(crate) fn lint(&self) -> &[PlannedSweep] {
        &self.lanes[self.tested..]
    }

    /// Every lane, tested first: what clippy and rustdoc select over.
    pub(crate) fn all(&self) -> &[PlannedSweep] {
        &self.lanes
    }
}

/// Every selection one `brokkr check` run makes beside the test phase's, which
/// belongs to the test plan.
#[derive(Debug, Clone)]
pub(crate) struct CheckSelections {
    pub(crate) clippy: PhaseSelection,
    pub(crate) rustdoc: PhaseSelection,
    pub(crate) members: MemberSelection,
    pub(crate) fixtures: Vec<crate::config::FixtureLint>,
}

impl CheckSelections {
    /// `skip` is the run's phase-skip predicate (profile `skip_phases` and
    /// the prose-only shortcut); a skipped phase constructs nothing. `lanes`
    /// is [`LintedLanes::all`].
    #[allow(
        clippy::too_many_arguments,
        reason = "Lane selection receives separate profile, scope and feature policy inputs."
    )]
    pub(crate) fn build(
        console: &ConsoleSession,
        lanes: &[PlannedSweep],
        cli: &[String],
        skip: &dyn Fn(crate::check_cmd::Phase) -> bool,
        rustdoc_configured: bool,
        gated: GatedPhases<'_>,
        certifies: Option<Certifies>,
        oracle: &FeatureOracle<'_>,
    ) -> Result<Self, DevError> {
        let phase = |p: SelectionPhase, off: Option<&'static str>| match off {
            Some(reason) => Ok(PhaseSelection::disabled(p, lanes, reason)),
            None => PhaseSelection::for_check(console, p, lanes, cli, oracle),
        };
        let rustdoc_off = if skip(SelectionPhase::Rustdoc.phase()) {
            Some(PHASE_SKIPPED)
        } else if !rustdoc_configured {
            Some("no [rustdoc] table")
        } else {
            None
        };
        Ok(Self {
            clippy: phase(
                SelectionPhase::Clippy,
                skip(SelectionPhase::Clippy.phase()).then_some(PHASE_SKIPPED),
            )?,
            rustdoc: phase(SelectionPhase::Rustdoc, rustdoc_off)?,
            members: MemberSelection::build(
                gated.member_check,
                cli,
                certifies,
                !skip(crate::check_cmd::Phase::MemberCheck),
            ),
            fixtures: fixture_lint_selection(
                gated.fixture_lints,
                certifies,
                !skip(crate::check_cmd::Phase::FixtureLint),
            ),
        })
    }
}

/// The config of the gate-priced compiling phases a check run may select.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GatedPhases<'a> {
    pub(crate) member_check: Option<&'a crate::config::MemberCheckConfig>,
    pub(crate) fixture_lints: &'a [crate::config::FixtureLint],
}

/// Which sweeps a run actually worked on, for the `--json` trailer's
/// `sweeps` list. Clippy, rustdoc and the test phase each record a sweep as
/// they start working on it - before cargo returns, so a lane that failed
/// still counts as reached. A sweep may be reached by any of them.
///
/// Kept by label, which is unique in a run ([`LintedLanes::new`]), because the
/// test lanes can be planned again after the diagnostics ran and a carrier
/// that appears moves the lanes after it. Only a derived carrier can come or
/// go, and the diagnostics never reach one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReachLedger {
    labels: std::collections::BTreeSet<String>,
}

impl ReachLedger {
    pub(crate) fn reach(&mut self, sweep: &PlannedSweep) {
        self.labels.insert(sweep.label.clone());
    }

    /// The labels of the reached sweeps, in the order given.
    pub(crate) fn reached_labels<'a>(
        &self,
        sweeps: impl IntoIterator<Item = &'a PlannedSweep>,
    ) -> Vec<&'a str> {
        sweeps
            .into_iter()
            .map(|sweep| sweep.label.as_str())
            .filter(|label| self.labels.contains(*label))
            .collect()
    }
}

pub(crate) fn join_notes(notes: &[AdmissionNote]) -> String {
    notes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn unique(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(list.len());
    for item in list {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

fn has_duplicates(list: &[String]) -> bool {
    list.iter().enumerate().any(|(i, a)| list[..i].contains(a))
}

impl Selection {
    /// The sweep's own selection for `phase`, with no invocation override.
    /// Parse refuses a sweep setting both `packages` and
    /// `test_exclude_packages`, so the order here never decides anything.
    pub(crate) fn configured(sweep: &PlannedSweep, phase: SelectionPhase) -> Self {
        if !sweep.packages.is_empty() {
            Self::Explicit(unique(&sweep.packages))
        } else if phase.honours_test_exclusions() && !sweep.test_exclude_packages.is_empty() {
            Self::WorkspaceExcluding(unique(&sweep.test_exclude_packages))
        } else {
            Self::Bare
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::config::{FeatureUnification, ProfilePin, SweepProfile};

    fn planned(declaration: crate::profile::SweepDecl) -> PlannedSweep {
        PlannedSweep::resolve(declaration, false)
    }

    fn with_sweep(
        sweep: PlannedSweep,
        update: impl FnOnce(&mut crate::profile::SweepDecl),
    ) -> PlannedSweep {
        let mut declaration = sweep.into_declaration();
        update(&mut declaration);
        planned(declaration)
    }

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_owned()).collect()
    }

    fn sweep(label: &str) -> PlannedSweep {
        planned(crate::profile::SweepDecl {
            label: label.into(),
            ..Default::default()
        })
    }

    #[test]
    fn a_target_is_build_shape_and_leaves_host_shapes_unchanged() {
        let host = sweep("host");
        let musl = with_sweep(sweep("musl"), |d| {
            d.target_spec = Some(crate::target_platform::TargetSpec::validated(
                "x86_64-unknown-linux-musl",
            ));
        });
        let host_shape = DeclaredShape::of(&host);
        let musl_shape = DeclaredShape::of(&musl);
        assert_ne!(host_shape.id(), musl_shape.id());
        // A host shape encodes exactly what it did before the key existed:
        // nothing is appended for an unset target.
        let mut expected = StableEncoder::default();
        expected.string("brokkr.declared-shape.v1");
        expected.strings(&[]);
        expected.strings(&[]);
        expected.strings(&host_shape.features);
        expected.strings(&[]);
        expected.pairs(&[]);
        expected.profile(None);
        expected.unification(host.effective_unification());
        assert_eq!(host_shape.stable_encoding(), expected.finish());
        // Every cargo run of a target sweep names the triple.
        assert_eq!(
            crate::build_purpose::triple_args(&musl),
            s(&["--target", "x86_64-unknown-linux-musl"])
        );
        assert!(crate::build_purpose::triple_args(&host).is_empty());
    }

    // A `{host_arch}` template is planned into the concrete triple, taking
    // the architecture of the host triple reported by the compiler the
    // sweep's own env selects, so the shape, the cargo argv and every other
    // consumer see that triple and never the template. A literal and the
    // template naming the same triple plan to the same shape.
    #[cfg(unix)]
    #[test]
    fn a_host_arch_target_plans_to_the_compiler_hosts_triple() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt;
        let root = crate::test_scratch::SCRATCH.dir("selection", "host_arch_target");
        let rustc = root.join("fake-rustc");
        std::fs::write(
            &rustc,
            "#!/bin/sh\necho 'release: 1.99.0'\necho 'host: aarch64-unknown-linux-gnu'\n",
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let decl = |spelling: &str| crate::profile::SweepDecl {
            label: "musl".into(),
            target_spec: Some(crate::target_platform::TargetSpec::validated(spelling)),
            env: [("RUSTC".to_owned(), rustc.display().to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let template = plan_sweep(
            console,
            decl("{host_arch}-unknown-linux-musl"),
            &root,
            false,
        )
        .unwrap();
        assert_eq!(template.target(), Some("aarch64-unknown-linux-musl"));
        assert_eq!(
            crate::build_purpose::triple_args(&template),
            s(&["--target", "aarch64-unknown-linux-musl"])
        );
        let literal =
            plan_sweep(console, decl("aarch64-unknown-linux-musl"), &root, false).unwrap();
        assert_eq!(
            DeclaredShape::of(&template).id(),
            DeclaredShape::of(&literal).id()
        );

        // A compiler that cannot answer fails planning, naming the sweep.
        let mut broken = decl("{host_arch}-unknown-linux-musl");
        broken.env.insert(
            "RUSTC".into(),
            root.join("missing-rustc").display().to_string(),
        );
        let err = plan_sweep(console, broken, &root, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sweep 'musl'") && err.contains("{host_arch}"),
            "{err}"
        );
    }

    fn listed(label: &str, packages: &[&str]) -> PlannedSweep {
        with_sweep(sweep(label), |sweep| sweep.packages = s(packages))
    }

    fn excluding(label: &str, excluded: &[&str]) -> PlannedSweep {
        with_sweep(sweep(label), |sweep| {
            sweep.test_exclude_packages = s(excluded);
        })
    }

    fn package_mode(sweep: PlannedSweep) -> PlannedSweep {
        with_sweep(sweep, |sweep| {
            sweep.feature_unification = FeatureUnification::Package;
        })
    }

    fn cli(packages: &[&str]) -> Selection {
        Selection::Override {
            packages: s(packages),
            provenance: Provenance::Cli,
        }
    }

    /// `for_check` over sweeps whose features never need metadata.
    fn for_check(
        console: &crate::output::ConsoleSession,
        phase: SelectionPhase,
        sweeps: &[PlannedSweep],
        cli: &[String],
    ) -> Result<PhaseSelection, DevError> {
        PhaseSelection::for_check(console, phase, sweeps, cli, &FeatureOracle::unavailable())
    }

    fn for_brokkr_test(
        console: &crate::output::ConsoleSession,
        sweeps: &[PlannedSweep],
        package: &str,
        source: TestPackageSource,
        profile_of: &dyn Fn(&PlannedSweep) -> Result<SweepProfile, ProfileConflict>,
    ) -> Result<PhaseSelection, DevError> {
        PhaseSelection::for_brokkr_test(
            console,
            sweeps,
            package,
            source,
            &[],
            profile_of,
            &FeatureOracle::empty(),
        )
    }

    /// Admission of operands that must not need the workspace.
    fn admit(sweep: &PlannedSweep, cli: &[&str], phase: SelectionPhase) -> Admission {
        let console = &crate::output::ConsoleSession::new();
        PackageRules::of(sweep, phase)
            .admit(console, &s(cli), &FeatureOracle::unavailable())
            .unwrap()
    }

    #[test]
    fn the_exclusion_rule_is_checked_before_the_packages_list() {
        // A package both rules rule out is reported as excluded.
        let both = with_sweep(sweep("t"), |sweep| {
            sweep.packages = s(&["a"]);
            sweep.test_exclude_packages = s(&["x"]);
        });
        let a = admit(&both, &["x"], SelectionPhase::Test);
        assert_eq!(
            a.notes,
            vec![AdmissionNote {
                package: "x".into(),
                rule: AdmissionRule::TestExcluded
            }]
        );
        // Outside the test phase the exclusion list does not exist.
        let a = admit(&both, &["x"], SelectionPhase::Clippy);
        assert_eq!(a.notes[0].rule, AdmissionRule::NotListed);
        assert_eq!(
            a.notes[0].to_string(),
            "-p x is not in this sweep's packages list"
        );
    }

    #[test]
    fn admission_keeps_invocation_order_each_package_once() {
        let a = admit(&sweep("w"), &["b", "a", "b"], SelectionPhase::Test);
        assert_eq!(a.kept, s(&["b", "a"]));
        assert!(a.notes.is_empty());
        // Without rules nothing is judged, so not even a glob needs metadata.
        let a = admit(&sweep("w"), &["b*", "a@1"], SelectionPhase::Test);
        assert_eq!(a.kept, s(&["b*", "a@1"]));
    }

    /// Admission in a workspace of `foo`, `foobar` and `bar`, all at 0.1.0.
    fn admit_in_workspace(sweep: &PlannedSweep, cli: &[&str]) -> (Vec<String>, Vec<String>) {
        let members = WorkspaceMembers::named(&["foo", "foobar", "bar"]);
        let a = PackageRules::of(sweep, SelectionPhase::Test).admit_members(&s(cli), &members);
        (a.kept, a.notes.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn a_package_operand_is_admitted_by_the_member_it_selects() {
        // However each side spells the member, and always as the user did.
        for listing in ["foo", "foo@0.1", "fo?", "path+file:///ws/foo#0.1.0"] {
            for cli in ["foo", "foo@0.1.0", "file:///ws/foo"] {
                let (kept, notes) = admit_in_workspace(&listed("l", &[listing]), &[cli]);
                assert_eq!((kept, notes.len()), (s(&[cli]), 0), "{listing} {cli}");
                let (kept, notes) = admit_in_workspace(&excluding("x", &[listing]), &[cli]);
                assert!(kept.is_empty(), "{listing} {cli}");
                assert_eq!(
                    notes,
                    [format!("-p {cli} is in this sweep's test_exclude_packages")]
                );
            }
        }
        // A version the member lacks selects nothing. The spelling decides.
        let stale = listed("l", &["foo@9"]);
        assert!(admit_in_workspace(&stale, &["foo"]).0.is_empty());
        assert_eq!(admit_in_workspace(&stale, &["foo@9"]).0, s(&["foo@9"]));
    }

    #[test]
    fn a_glob_the_rules_split_becomes_exact_members() {
        let id = |name: &str| format!("path+file:///ws/{name}#0.1.0");
        let both = listed("l", &["foo*"]);
        assert_eq!(admit_in_workspace(&both, &["f*"]).0, s(&["f*"]));
        let (kept, notes) = admit_in_workspace(&both, &["*"]);
        assert_eq!(kept, [id("foo"), id("foobar")]);
        assert_eq!(notes, ["-p bar is not in this sweep's packages list"]);
        let (kept, notes) = admit_in_workspace(&excluding("x", &["foob*"]), &["foo*"]);
        assert_eq!(kept, [id("foo")]);
        assert_eq!(
            notes,
            ["-p foobar is in this sweep's test_exclude_packages"]
        );
        // Cargo judges every operand that stands, so none is dropped as
        // covered. A split one adds only what is new.
        for cli in [["foo", "foo*"], ["foo*", "foo"]] {
            assert_eq!(admit_in_workspace(&both, &cli).0, s(&cli));
        }
        assert_eq!(
            admit_in_workspace(&both, &["foo", "*"]).0,
            ["foo".to_owned(), id("foobar")]
        );
    }

    #[test]
    fn package_mode_takes_each_member_once() {
        let id = |name: &str| format!("path+file:///ws/{name}#0.1.0");
        let sweep = package_mode(listed("l", &["foo*"]));
        assert_eq!(
            admit_in_workspace(&sweep, &["foo", "foo@0.1.0", "foo*"]).0,
            ["foo".to_owned(), id("foobar")]
        );
        assert_eq!(
            admit_in_workspace(&sweep, &["foo*", "foo"]).0,
            [id("foo"), id("foobar")]
        );
    }

    #[test]
    fn a_scoped_run_reads_the_workspace_only_for_operands_that_need_it() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = [
            listed("spec", &["piners-vm@0.1.0"]),
            listed("vm", &["piners-vm"]),
        ];
        let cli = s(&["piners-vm"]);
        let run = |sweeps: &[PlannedSweep], oracle: &FeatureOracle<'_>| {
            PhaseSelection::for_check(console, SelectionPhase::Test, sweeps, &cli, oracle)
        };
        assert!(run(&sweeps, &FeatureOracle::unavailable()).is_err());
        run(&sweeps[1..], &FeatureOracle::unavailable()).unwrap();
        // The scoped requests are equal, so `brokkr test` runs them once.
        let oracle = FeatureOracle::fixed(crate::build_purpose::features::fixture::piners());
        let selection = PhaseSelection::for_brokkr_test(
            console,
            &sweeps,
            "piners-vm",
            TestPackageSource::Cli,
            &[],
            &|_| Ok(SweepProfile::Dev),
            &oracle,
        )
        .unwrap();
        assert!(matches!(
            selection.entry(LaneIdx::new(1)),
            Some(LaneEntry::Deduped(_))
        ));
    }

    #[test]
    fn test_exclusions_narrow_the_test_phase_only() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![excluding("default", &["x"])];
        let clippy = for_check(console, SelectionPhase::Clippy, &sweeps, &[]).unwrap();
        assert_eq!(
            clippy.attempt(LaneIdx::new(0)).unwrap().selection(),
            &Selection::Bare
        );
        let test = for_check(console, SelectionPhase::Test, &sweeps, &[]).unwrap();
        assert_eq!(
            test.attempt(LaneIdx::new(0)).unwrap().selection(),
            &Selection::WorkspaceExcluding(s(&["x"]))
        );
        assert_eq!(
            package_args(test.attempt(LaneIdx::new(0)).unwrap().selection()),
            s(&["--workspace", "--exclude", "x"])
        );

        // Under `-p x` the exclusion rules the lane out of the test phase
        // and nowhere else.
        let x = s(&["x"]);
        let clippy = for_check(console, SelectionPhase::Clippy, &sweeps, &x).unwrap();
        assert_eq!(
            clippy.attempt(LaneIdx::new(0)).unwrap().selection(),
            &cli(&["x"])
        );
        let test = for_check(console, SelectionPhase::Test, &sweeps, &x).unwrap();
        assert!(matches!(
            test.entry(LaneIdx::new(0)),
            Some(LaneEntry::Excluded(_))
        ));
        assert_eq!(
            test.entry(LaneIdx::new(0)).unwrap().skip_reason().unwrap(),
            "-p x is in this sweep's test_exclude_packages"
        );
    }

    #[test]
    fn an_override_replaces_the_sweeps_own_selection_with_what_its_rules_kept() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![listed("ffi", &["a", "b"])];
        let sel = for_check(console, SelectionPhase::Test, &sweeps, &s(&["a", "x"])).unwrap();
        let attempt = sel.attempt(LaneIdx::new(0)).unwrap();
        assert_eq!(attempt.selection(), &cli(&["a"]));
        assert_eq!(attempt.notes().len(), 1);
        assert_eq!(package_args(attempt.selection()), s(&["-p", "a"]));
        // Without an override the sweep's own list stands.
        let own = for_check(console, SelectionPhase::Test, &sweeps, &[]).unwrap();
        assert_eq!(
            own.attempt(LaneIdx::new(0)).unwrap().selection(),
            &Selection::Explicit(s(&["a", "b"]))
        );
    }

    #[test]
    fn clustered_package_flags_control_admission_and_promotion() {
        let sweep = package_mode(listed("pkg", &["a"]));
        for args in [&["-vp", "beta"][..], &["-vpbeta"], &["-vp=beta"]] {
            let forwarded = ForwardedArgs::parse(&s(args));
            assert!(forwarded.narrows_package_selection());
            assert!(reject_forwarded_package_selectors(&sweep, &forwarded).is_err());
        }
        for args in [&["-vF", "pkg/feat"][..], &["-vFpkg/feat"], &["--", "-vp"]] {
            let forwarded = ForwardedArgs::parse(&s(args));
            assert!(!forwarded.narrows_package_selection());
            assert!(reject_forwarded_package_selectors(&sweep, &forwarded).is_ok());
        }
    }

    #[test]
    fn forwarded_all_is_a_workspace_selector_under_package_mode() {
        let sweep = package_mode(listed("pkg", &["a"]));
        for flag in ["--workspace", "--all"] {
            let forwarded = ForwardedArgs::parse(&s(&[flag, "--lib"]));
            assert!(!forwarded.narrows_package_selection());
            assert_eq!(forwarded.partition_targets().1, s(&[flag]));
            let error = reject_forwarded_package_selectors(&sweep, &forwarded).unwrap_err();
            assert!(error.to_string().contains(&format!("({flag})")), "{error}");
        }
        for args in [
            &["--", "--all"][..],
            &["--features", "--all"][..],
            &["--all-targets"][..],
        ] {
            let forwarded = ForwardedArgs::parse(&s(args));
            assert!(
                reject_forwarded_package_selectors(&sweep, &forwarded).is_ok(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn package_mode_over_a_selection_naming_no_packages_is_an_error() {
        let console = &crate::output::ConsoleSession::new();
        let bare = package_mode(sweep("pkg"));
        let err = for_check(console, SelectionPhase::Clippy, &[bare], &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("names no packages"), "{err}");
        let excl = package_mode(excluding("pkg", &["x"]));
        assert!(for_check(console, SelectionPhase::Test, &[excl], &[]).is_err());
    }

    #[test]
    fn doc_only_overrides_keep_or_drop_whole_resolutions() {
        let console = &ConsoleSession::new();
        let root = crate::test_scratch::cargo_fixture("doc-resolutions");
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = ['foo', 'tool']\nresolver = '2'\n",
        )
        .unwrap();
        for (name, target) in [("foo", "lib"), ("tool", "main")] {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join(format!("src/{target}.rs")), "").unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n"),
            )
            .unwrap();
        }
        let oracle = FeatureOracle::at(&root);
        let docs = with_exec(sweep("docs"), LaneExec::doc_only());
        let split = package_mode(with_exec(
            listed("split", &["foo", "tool"]),
            LaneExec::doc_only(),
        ));
        let select = |lane: &PlannedSweep, packages: &[&str]| {
            PhaseSelection::for_check(
                console,
                SelectionPhase::Test,
                std::slice::from_ref(lane),
                &s(packages),
                &oracle,
            )
            .unwrap()
        };
        let index = LaneIdx::new(0);
        for packages in [["foo", "tool"], ["tool", "unknown"]] {
            let combined = select(&docs, &packages);
            assert_eq!(
                combined.attempt(index).unwrap().runs()[0].selection,
                cli(&packages)
            );
        }
        let narrowed = select(&split, &["tool", "foo"]);
        let attempt = narrowed.attempt(index).unwrap();
        assert_eq!(attempt.selection(), &cli(&["foo"]));
        assert_eq!(attempt.runs().len(), 1);
        assert_eq!(attempt.runs()[0].resolution.as_deref(), Some("foo"));
        assert_eq!(
            narrowed.entry(index).unwrap().notes()[0].rule,
            AdmissionRule::NoDocLibrary
        );
        assert_eq!(select(&split, &[]).attempt(index).unwrap().runs().len(), 2);
        let empty = select(&docs, &["tool"]);
        assert!(empty.attempt(index).is_none());
        assert!(
            empty
                .refusal()
                .unwrap()
                .to_string()
                .contains("zero tests ran")
        );
    }

    #[test]
    fn only_an_attempted_doc_lane_refuses_a_forwarded_selector_on_replan() {
        use crate::check_cmd::check_plan::{Narrator, PlanInputs, plan_check};
        use crate::check_cmd::conventions::LazyTree;
        use crate::config::CheckEntry;

        let console = &ConsoleSession::new();
        let root = crate::test_scratch::cargo_fixture("doc-selector");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        let manifest =
            "[workspace]\n[package]\nname = 'tool'\nversion = '0.1.0'\nedition = '2024'\n";
        std::fs::write(root.join("Cargo.toml"), manifest).unwrap();
        let entries = [
            CheckEntry {
                name: "full".into(),
                ..Default::default()
            },
            CheckEntry {
                name: "docs".into(),
                doc_only: true,
                env: [("DOC_LANE".into(), "1".into())].into(),
                ..Default::default()
            },
        ];
        let inputs = PlanInputs {
            project_root: &root,
            check_entries: &entries,
            lint_sweeps: &[],
            quarantine: &[],
            test_cfg: None,
            gated: GatedPhases::default(),
            script_checks: &[],
            rustdoc_configured: false,
            features: &[],
            no_default_features: false,
            packages: &s(&["tool"]),
            profile_name: None,
            gate: false,
            force_rust: true,
            extra_args: &s(&["--bins"]),
            tests_only: false,
        };
        let tree = LazyTree::new(&root);
        let mut plan = plan_check(console, &inputs, &tree, &Narrator::collecting()).unwrap();
        plan.tests.doc_refusal().unwrap();
        assert!(plan.tests.selection.attempt(LaneIdx::new(0)).is_some());
        assert!(plan.tests.selection.attempt(LaneIdx::new(1)).is_none());

        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!("{manifest}[lib]\ndoctest = false\n"),
        )
        .unwrap();
        crate::cargo::metadata::forget();
        plan.replan_tests(console, &inputs).unwrap();
        assert!(plan.tests.selection.attempt(LaneIdx::new(1)).is_some());
        assert!(
            plan.tests
                .doc_refusal()
                .unwrap_err()
                .to_string()
                .contains("--bins")
        );
    }

    #[test]
    fn per_package_resolutions_equal_the_selection() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![package_mode(listed("pkg", &["a", "b", "c"]))];
        let own = for_check(console, SelectionPhase::Test, &sweeps, &[]).unwrap();
        let attempt = own.attempt(LaneIdx::new(0)).unwrap();
        assert_eq!(
            attempt.resolutions(),
            &Resolutions::PerPackage(s(&["a", "b", "c"]))
        );
        let runs = attempt.runs();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[1].resolution.as_deref(), Some("b"));
        assert_eq!(runs[1].selection, Selection::Explicit(s(&["b"])));

        // Narrowed by `-p`, in invocation order, each once.
        let narrowed =
            for_check(console, SelectionPhase::Test, &sweeps, &s(&["c", "a", "c"])).unwrap();
        let attempt = narrowed.attempt(LaneIdx::new(0)).unwrap();
        assert_eq!(
            attempt.resolutions(),
            &Resolutions::PerPackage(s(&["c", "a"]))
        );
        assert_eq!(
            attempt.selection().packages().unwrap(),
            s(&["c", "a"]).as_slice()
        );
        assert_eq!(attempt.runs()[0].selection, cli(&["c"]));

        // Any other mode is one combined resolution over the selection.
        let combined = for_check(
            console,
            SelectionPhase::Test,
            &[listed("x", &["a", "b"])],
            &[],
        )
        .unwrap();
        let runs = combined.attempt(LaneIdx::new(0)).unwrap().runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].resolution, None);
        assert_eq!(runs[0].selection, Selection::Explicit(s(&["a", "b"])));
    }

    #[test]
    fn diagnostics_dedupe_only_onto_an_earlier_attempt() {
        let console = &crate::output::ConsoleSession::new();
        // Two lanes of one entry: one build shape.
        let sweeps = vec![
            listed("tier1/x", &["a"]),
            listed("tier2/x", &["a"]),
            listed("other", &["b"]),
        ];
        let sel = for_check(console, SelectionPhase::Clippy, &sweeps, &[]).unwrap();
        assert!(sel.attempt(LaneIdx::new(0)).is_some());
        match sel.entry(LaneIdx::new(1)).unwrap() {
            LaneEntry::Deduped(d) => {
                assert_eq!(d.onto(), LaneIdx::new(0));
                assert!(sel.attempt(d.onto()).is_some(), "onto names an attempt");
            }
            other => panic!("expected deduped, got {other:?}"),
        }
        assert!(sel.attempt(LaneIdx::new(2)).is_some());

        // A lane the rules exclude is never a dedupe target: the first
        // lane of the shape that is ATTEMPTED is.
        let sweeps = vec![listed("a-only", &["a"]), listed("a-only-twin", &["a"])];
        let sel = for_check(console, SelectionPhase::Clippy, &sweeps, &s(&["z"])).unwrap();
        assert!(
            sel.entries()
                .iter()
                .all(|e| matches!(e, LaneEntry::Excluded(_)))
        );

        // The test phase never dedupes.
        let sweeps = vec![listed("tier1/x", &["a"]), listed("tier2/x", &["a"])];
        let test = for_check(console, SelectionPhase::Test, &sweeps, &[]).unwrap();
        assert!(test.entries().iter().all(|e| e.attempt().is_some()));
    }

    #[test]
    fn rustdoc_does_not_apply_to_doctest_carriers() {
        let console = &crate::output::ConsoleSession::new();
        let doc = with_sweep(excluding("docs", &["bin"]), |sweep| {
            sweep.lane_exec = crate::profile::LaneExec::doc_only();
        });
        let sweeps = vec![sweep("default"), doc];
        let sel = for_check(console, SelectionPhase::Rustdoc, &sweeps, &s(&["lib"])).unwrap();
        assert!(sel.attempt(LaneIdx::new(0)).is_some());
        match sel.entry(LaneIdx::new(1)).unwrap() {
            LaneEntry::NotApplicable(n) => assert_eq!(n.admission().kept, s(&["lib"])),
            other => panic!("expected not applicable, got {other:?}"),
        }
        // A rustdoc phase over carriers alone is not refused.
        let only_doc = vec![with_sweep(sweep("docs"), |sweep| {
            sweep.lane_exec = crate::profile::LaneExec::doc_only();
        })];
        let sel = for_check(console, SelectionPhase::Rustdoc, &only_doc, &s(&["x"])).unwrap();
        assert!(sel.refusal().is_none());
    }

    fn with_exec(sweep: PlannedSweep, exec: LaneExec) -> PlannedSweep {
        with_sweep(sweep, |d| d.lane_exec = exec)
    }

    fn derive(
        console: &crate::output::ConsoleSession,
        sweeps: &[PlannedSweep],
        facts: &crate::check_cmd::DocFacts,
    ) -> Vec<PlannedSweep> {
        derive_doctest_carriers(
            console,
            sweeps,
            &[],
            |_, attempt| Ok(!facts.obliged_resolutions(attempt).is_empty()),
            &FeatureOracle::unavailable(),
        )
        .unwrap()
    }

    /// A lint lane's label is reserved: the carrier takes the next free one
    /// rather than reading as the lint lane in the run's sweep list.
    #[test]
    fn a_carrier_does_not_take_a_lint_lane_label() {
        let console = &crate::output::ConsoleSession::new();
        let facts = crate::check_cmd::DocFacts::for_members(&[("a", true)]);
        let a = listed("a", &["a"]);
        let labels = |reserved: &[&str]| -> Vec<String> {
            derive_doctest_carriers(
                console,
                std::slice::from_ref(&a),
                reserved,
                |_, attempt| Ok(!facts.obliged_resolutions(attempt).is_empty()),
                &FeatureOracle::unavailable(),
            )
            .unwrap()
            .into_iter()
            .map(|c| c.label.clone())
            .collect()
        };
        assert_eq!(labels(&[]), ["a (doctests)"]);
        assert_eq!(labels(&["a (doctests)"]), ["a (doctests 2)"]);
    }

    /// brokkr#22: a complete claim owes every tested build's doctests, not
    /// one carrier somewhere. A parallel lane gets a carrier of exactly its
    /// build - filters dropped, run under the watchdog, its unification
    /// answer kept; its nextest twin (same build) adds none; a `doc_only`
    /// entry of a lane's build discharges it; a lane reaching no doctested
    /// member, and a curated one, owe nothing.
    #[test]
    fn a_complete_claim_derives_one_carrier_per_tested_build_without_one() {
        let console = &crate::output::ConsoleSession::new();
        let facts =
            crate::check_cmd::DocFacts::for_members(&[("a", true), ("b", true), ("bin", false)]);
        let a = with_sweep(
            with_exec(
                listed("a", &["a"]),
                LaneExec::Parallel {
                    budget: crate::profile::LaneBudget::fixed(4),
                },
            ),
            |d| {
                d.filters.include_ignored = true;
            },
        );
        let a_twin = with_exec(
            listed("a-serial", &["a"]),
            LaneExec::Nextest {
                threads: None,
                fail_fast: true,
            },
        );
        let b = with_exec(
            listed("b", &["b"]),
            LaneExec::Parallel {
                budget: crate::profile::LaneBudget::fixed(4),
            },
        );
        let b_doc = with_exec(listed("b-doc", &["b"]), LaneExec::doc_only());
        let bin = listed("bin", &["bin"]);
        let curated = with_sweep(listed("cur", &["a"]), |d| {
            d.curated = true;
            d.env.insert("SHAPE".into(), "curated".into());
        });
        let sweeps = vec![a.clone(), a_twin, b, b_doc, bin, curated];
        let derived = derive(console, &sweeps, &facts);
        assert_eq!(
            derived.len(),
            1,
            "{:?}",
            derived.iter().map(|s| &s.label).collect::<Vec<_>>()
        );
        let carrier = &derived[0];
        assert_eq!(carrier.label, "a (doctests)");
        assert_eq!(
            carrier.origin,
            crate::profile::SweepOrigin::DoctestCarrier { source: "a".into() }
        );
        assert!(carrier.lane_exec().is_doc_only());
        assert!(
            !carrier
                .lane_exec()
                .threads()
                .is_some_and(crate::profile::Threads::is_cargo_mediated)
        );
        assert_eq!(
            carrier.lane_filters(),
            &crate::profile::LaneFilters::default()
        );
        assert_eq!(carrier.packages, a.packages);
        assert_eq!(carrier.effective_unification(), a.effective_unification());

        // The carrier is a test lane only: clippy and rustdoc lint its source.
        let mut all = sweeps;
        all.extend(derived);
        let last = LaneIdx::new(all.len() - 1);
        for phase in [SelectionPhase::Clippy, SelectionPhase::Rustdoc] {
            let sel = for_check(console, phase, &all, &[]).unwrap();
            assert!(
                matches!(sel.entry(last), Some(LaneEntry::NotApplicable(_))),
                "{phase:?}"
            );
        }
        assert!(
            for_check(console, SelectionPhase::Test, &all, &[])
                .unwrap()
                .attempt(last)
                .is_some()
        );

        // Once derived, a build is carried: a second derivation adds nothing.
        assert!(derive(console, &all, &facts).is_empty());
    }

    /// The derived label never collides with a configured one, since reports
    /// name sweeps by label, and identity is the typed origin either way.
    #[test]
    fn a_derived_carrier_label_never_collides() {
        let console = &crate::output::ConsoleSession::new();
        let facts = crate::check_cmd::DocFacts::for_members(&[("a", true)]);
        let sweeps = vec![
            with_exec(
                listed("a", &["a"]),
                LaneExec::Parallel {
                    budget: crate::profile::LaneBudget::fixed(2),
                },
            ),
            with_sweep(listed("a (doctests)", &["a"]), |d| {
                d.env.insert("X".into(), "1".into());
            }),
        ];
        let labels: Vec<String> = derive(console, &sweeps, &facts)
            .iter()
            .map(|s| s.label.clone())
            .collect();
        assert_eq!(labels, s(&["a (doctests 2)", "a (doctests) (doctests)"]));
    }

    /// A package-mode lane's carrier keeps its per-package resolutions, and
    /// owes a stream only on the ones that reach a doctested member: a
    /// bin-only package beside a library neither blocks the carrier nor is
    /// required to present doctests.
    #[test]
    fn a_package_mode_carrier_owes_doctests_per_resolution() {
        let console = &crate::output::ConsoleSession::new();
        let facts = crate::check_cmd::DocFacts::for_members(&[("a", true), ("bin", false)]);
        let lane = package_mode(with_exec(
            listed("pkg", &["a", "bin"]),
            LaneExec::Parallel {
                budget: crate::profile::LaneBudget::fixed(2),
            },
        ));
        let derived = derive(console, std::slice::from_ref(&lane), &facts);
        assert_eq!(derived.len(), 1);
        let sel = for_check(console, SelectionPhase::Test, &derived, &[]).unwrap();
        let attempt = sel.attempt(LaneIdx::new(0)).unwrap();
        assert_eq!(
            attempt.runs().len(),
            2,
            "one resolution per package, as the source lane"
        );
        assert_eq!(
            facts.obliged_resolutions(attempt),
            vec![Resolution::Package(PkgName("a".into()))]
        );
        // A package-mode lane over bin-only packages owes nothing.
        let bins = package_mode(listed("bins", &["bin"]));
        assert!(derive(console, &[bins], &facts).is_empty());
    }

    #[test]
    fn a_disabled_phase_constructs_and_validates_nothing() {
        let console = &crate::output::ConsoleSession::new();
        // Package mode with no packages would be a construction error -
        // but not in a phase that does not run.
        let invalid = package_mode(sweep("pkg"));
        let sweeps = [invalid.clone(), sweep("other")];
        let sel = PhaseSelection::disabled(SelectionPhase::Test, &sweeps, "skipped");
        assert_eq!(sel.entries().len(), 2);
        assert!(
            sel.entries()
                .iter()
                .all(|e| matches!(e, LaneEntry::Disabled(_)) && e.notes().is_empty())
        );
        assert!(!sel.is_enabled() && sel.refusal().is_none());

        use crate::check_cmd::Phase;
        let skip = |p: Phase| matches!(p, Phase::Test | Phase::Clippy);
        let oracle = FeatureOracle::unavailable();
        let all = CheckSelections::build(
            console,
            std::slice::from_ref(&invalid),
            &[],
            &skip,
            false,
            GatedPhases::default(),
            None,
            &oracle,
        )
        .unwrap();
        assert!(!all.clippy.is_enabled() && !all.rustdoc.is_enabled());
        // The same sweep in an enabled phase is the construction error.
        assert!(
            CheckSelections::build(
                console,
                &[invalid],
                &[],
                &|_| false,
                false,
                GatedPhases::default(),
                None,
                &oracle
            )
            .is_err()
        );
    }

    /// Lint lanes reach clippy and rustdoc only, after the tested lanes, and
    /// one compiling a tested lane's build folds onto it there.
    #[test]
    fn lint_lanes_follow_the_tested_ones_in_the_diagnostic_phases() {
        let console = &crate::output::ConsoleSession::new();
        let lanes = LintedLanes::new(
            vec![sweep("default")],
            vec![sweep("same-shape"), listed("arm", &["a"])],
        )
        .unwrap();
        assert_eq!(lanes.lint().len(), 2);
        let oracle = FeatureOracle::unavailable();
        let all = CheckSelections::build(
            console,
            lanes.all(),
            &[],
            &|_| false,
            true,
            GatedPhases::default(),
            None,
            &oracle,
        )
        .unwrap();
        for phase in [&all.clippy, &all.rustdoc] {
            assert_eq!(phase.entries().len(), 3);
            assert!(phase.attempt(LaneIdx::new(0)).is_some());
            assert!(
                matches!(phase.entry(LaneIdx::new(1)), Some(LaneEntry::Deduped(d)) if d.onto() == LaneIdx::new(0))
            );
            assert!(phase.attempt(LaneIdx::new(2)).is_some());
        }
        // Each selection is read against the lanes it was built over.
        let tested = [sweep("default")];
        let test = for_check(console, SelectionPhase::Test, &tested, &[]).unwrap();
        assert!(feature_drop_lines(&[(lanes.all(), &all.clippy), (&tested, &test)]).is_empty());
        // A lint label equal to a tested one would be one name for two sweeps.
        let err =
            LintedLanes::new(vec![sweep("all-features")], vec![sweep("all-features")]).unwrap_err();
        assert!(err.to_string().contains("'all-features'"), "{err}");
    }

    #[test]
    fn a_refusal_is_stored_not_raised() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![listed("ffi", &["a"]), listed("vm", &["b"])];
        let test = for_check(console, SelectionPhase::Test, &sweeps, &s(&["z"])).unwrap();
        assert_eq!(
            test.refusal().unwrap().to_string(),
            "-p z: no test sweep admits the selection; zero tests ran"
        );
        assert!(test.check_refusal().is_err());
        let clippy = for_check(console, SelectionPhase::Clippy, &sweeps, &s(&["z"])).unwrap();
        assert_eq!(
            clippy.refusal().unwrap().to_string(),
            "-p z: every sweep's config rules the selection out (ffi, vm); nothing reached clippy"
        );
        // One admitting sweep is enough; no `-p` never refuses.
        let ok = for_check(console, SelectionPhase::Test, &sweeps, &s(&["a"])).unwrap();
        assert!(ok.refusal().is_none());
        assert!(
            for_check(console, SelectionPhase::Test, &sweeps, &[])
                .unwrap()
                .refusal()
                .is_none()
        );
    }

    /// Every sweep under the same profile, whatever it pins.
    fn debug_of(debug: bool) -> impl Fn(&PlannedSweep) -> Result<SweepProfile, ProfileConflict> {
        move |_| {
            Ok(if debug {
                SweepProfile::Dev
            } else {
                SweepProfile::Release
            })
        }
    }

    /// The real `brokkr test` rule under an invocation's flag (`Some(true)`
    /// is `--debug`) and `[test] debug = configured`.
    fn under(
        invocation: Option<bool>,
        configured: Option<bool>,
    ) -> impl Fn(&PlannedSweep) -> Result<SweepProfile, ProfileConflict> {
        move |s| {
            crate::build_purpose::eligible_sweep_profile(
                crate::build_purpose::SweepPurpose::Test,
                crate::build_purpose::SweepProfiles {
                    invocation,
                    sweep: s.profile(),
                    configured,
                },
                s.profile_pin.required(),
            )
        }
    }

    fn pinned(label: &str, pin: ProfilePin) -> PlannedSweep {
        with_sweep(sweep(label), |sweep| sweep.profile_pin = pin)
    }

    #[test]
    fn exec_projection_collapses_profile_pins_under_one_override() {
        let console = &crate::output::ConsoleSession::new();
        // `--debug` overrides both sweeps' pins: they execute identically.
        let dev = pinned("dev", ProfilePin::Pinned(SweepProfile::Dev));
        let rel = pinned("rel", ProfilePin::Pinned(SweepProfile::Release));
        let sel = for_brokkr_test(
            console,
            &[dev.clone(), rel.clone()],
            "a",
            TestPackageSource::Cli,
            &under(Some(true), None),
        )
        .unwrap();
        assert!(
            matches!(sel.entry(LaneIdx::new(1)), Some(LaneEntry::Deduped(d)) if d.onto() == LaneIdx::new(0))
        );
        // Without the override each pin decides its own profile.
        let sel = for_brokkr_test(
            console,
            &[dev, rel],
            "a",
            TestPackageSource::Cli,
            &under(None, None),
        )
        .unwrap();
        assert!(sel.entries().iter().all(|e| e.attempt().is_some()));
    }

    /// A contrary flag excludes a required sweep before the dedupe, in either
    /// order beside an otherwise identical eligible sweep: the excluded one
    /// neither absorbs the eligible one nor folds onto it.
    #[test]
    fn a_contrary_flag_excludes_a_required_sweep_ahead_of_the_dedupe() {
        let console = &crate::output::ConsoleSession::new();
        let required = pinned("required", ProfilePin::Required(SweepProfile::Dev));
        let plain = sweep("plain");
        for sweeps in [
            vec![required.clone(), plain.clone()],
            vec![plain.clone(), required.clone()],
        ] {
            let sel = for_brokkr_test(
                console,
                &sweeps,
                "a",
                TestPackageSource::Cli,
                &under(Some(false), None),
            )
            .unwrap();
            for (s, e) in sweeps.iter().zip(sel.entries().iter()) {
                if s.label == "required" {
                    let LaneEntry::Excluded(x) = e else {
                        panic!("required sweep not excluded: {e:?}");
                    };
                    assert_eq!(
                        x.cause(),
                        ExclusionCause::Profile(ProfileConflict {
                            required: SweepProfile::Dev,
                            requested: SweepProfile::Release,
                        })
                    );
                    assert!(x.package_notes().is_empty());
                    assert_eq!(x.reason(), "requires dev; requested release");
                } else {
                    assert!(e.attempt().is_some(), "eligible sweep not attempted: {e:?}");
                }
            }
        }
        // The agreeing flag, and no flag, run it; under the agreeing flag it
        // executes what the unpinned sweep does and dedupes onto it.
        let sweeps = [plain.clone(), required.clone()];
        let sel = for_brokkr_test(
            console,
            &sweeps,
            "a",
            TestPackageSource::Cli,
            &under(Some(true), None),
        )
        .unwrap();
        assert!(
            matches!(sel.entry(LaneIdx::new(1)), Some(LaneEntry::Deduped(d)) if d.onto() == LaneIdx::new(0))
        );
        // No flag: the required pin beats an opposite `[test] debug` default.
        let sel = for_brokkr_test(
            console,
            std::slice::from_ref(&required),
            "a",
            TestPackageSource::Cli,
            &under(None, Some(false)),
        )
        .unwrap();
        assert!(sel.entries().iter().all(|e| e.attempt().is_some()));
        assert_eq!(under(None, Some(false))(&required), Ok(SweepProfile::Dev));
        // A merely pinned sweep is overridden, as it always was.
        let overridable = pinned("pinned", ProfilePin::Pinned(SweepProfile::Dev));
        assert_eq!(
            under(Some(false), Some(true))(&overridable),
            Ok(SweepProfile::Release)
        );
    }

    #[test]
    fn exec_projection_collapses_two_sweeps_narrowed_to_one_package() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![listed("ab", &["a", "b"]), listed("ac", &["a", "c"])];
        let sel = for_brokkr_test(
            console,
            &sweeps,
            "a",
            TestPackageSource::DefaultPackage,
            &debug_of(false),
        )
        .unwrap();
        assert_eq!(
            sel.attempt(LaneIdx::new(0)).unwrap().selection(),
            &Selection::Override {
                packages: s(&["a"]),
                provenance: Provenance::ResolvedPackage(TestPackageSource::DefaultPackage)
            }
        );
        assert!(matches!(
            sel.entry(LaneIdx::new(1)),
            Some(LaneEntry::Deduped(_))
        ));
    }

    #[test]
    fn exec_projection_keeps_a_doctest_twin_and_differing_support_builds_apart() {
        let console = &crate::output::ConsoleSession::new();
        let twin = with_sweep(sweep("docs"), |sweep| {
            sweep.lane_exec = crate::profile::LaneExec::doc_only();
        });
        let sel = for_brokkr_test(
            console,
            &[sweep("default"), twin],
            "a",
            TestPackageSource::Cli,
            &debug_of(false),
        )
        .unwrap();
        assert!(
            sel.entries().iter().all(|e| e.attempt().is_some()),
            "the doc twin is its own run"
        );

        let server = with_sweep(sweep("server"), |sweep| {
            sweep.build_packages = s(&["server"]);
        });
        let sel = for_brokkr_test(
            console,
            &[sweep("plain"), server],
            "a",
            TestPackageSource::Cli,
            &debug_of(false),
        )
        .unwrap();
        assert!(sel.entries().iter().all(|e| e.attempt().is_some()));
    }

    #[test]
    fn exec_projection_ignores_provenance() {
        let console = &crate::output::ConsoleSession::new();
        let sw = sweep("x");
        let oracle = FeatureOracle::unavailable();
        let of = |selection: Selection| {
            let a = Attempt::build(
                console,
                &sw,
                selection,
                Resolutions::Combined,
                Vec::new(),
                &Selection::Bare,
                &oracle,
            )
            .unwrap();
            ExecProjection::of(&sw, &a, false)
        };
        let from_cli = of(cli(&["a"]));
        let from_default = of(Selection::Override {
            packages: s(&["a"]),
            provenance: Provenance::ResolvedPackage(TestPackageSource::ProjectDefault),
        });
        let explicit = of(Selection::Explicit(s(&["a"])));
        assert_eq!(from_cli, from_default);
        assert_eq!(from_cli, explicit);
    }

    // ---- feature projection ------------------------------------------

    use crate::build_purpose::features::fixture;

    /// A sweep over `packages` with configured feature `tokens`.
    fn featured(label: &str, packages: &[&str], tokens: &[&str]) -> PlannedSweep {
        with_sweep(listed(label, packages), |sweep| {
            sweep.features = crate::profile::FeatureConfig {
                tokens: s(tokens),
                ..Default::default()
            };
        })
    }

    const PINERS: [&str; 4] = [
        "piners-vm",
        "piners-strategy",
        "piners-runner",
        "piners-harness",
    ];
    const PINERS_TOKENS: [&str; 4] = [
        "piners-vm/opcode-counts",
        "piners-strategy/hotpath",
        "piners-runner/trace",
        "piners-harness/bench",
    ];

    fn piners_sweep() -> PlannedSweep {
        featured("piners", &PINERS, &PINERS_TOKENS)
    }

    #[test]
    fn a_full_run_carries_every_token_without_reading_metadata() {
        let console = &crate::output::ConsoleSession::new();
        // The configured selection is the domain: nothing can drop, and
        // the oracle (which would fail) is never consulted.
        let sel = for_check(console, SelectionPhase::Clippy, &[piners_sweep()], &[]).unwrap();
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        assert_eq!(
            run.feature_args(),
            s(&["--features", &PINERS_TOKENS.join(",")]).as_slice()
        );
        assert!(run.dropped().is_empty());
    }

    #[test]
    fn dash_p_keeps_only_the_tokens_the_narrowed_selection_routes() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        let sweeps = [piners_sweep()];
        // piners-strategy defines `hotpath` and depends on piners-vm, so
        // `piners-vm/opcode-counts` routes too; runner and harness do not.
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            &sweeps,
            &s(&["piners-strategy"]),
            &oracle,
        )
        .unwrap();
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        assert_eq!(
            run.cargo_args(),
            s(&[
                "-p",
                "piners-strategy",
                "--features",
                "piners-vm/opcode-counts,piners-strategy/hotpath"
            ])
        );
        let dropped: Vec<&str> = run.dropped().iter().map(|d| d.token.as_str()).collect();
        assert_eq!(dropped, ["piners-runner/trace", "piners-harness/bench"]);
        assert_eq!(
            feature_drop_lines(&[(&sweeps[..], &sel)]),
            s(&[
                "sweep piners, -p piners-strategy: dropped piners-runner/trace (applies to piners-runner, piners-harness only)",
                "sweep piners, -p piners-strategy: dropped piners-harness/bench (applies to piners-harness only)",
            ])
        );

        // piners-harness depends on every other member: all kept.
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            &sweeps,
            &s(&["piners-harness"]),
            &oracle,
        )
        .unwrap();
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        assert_eq!(
            run.feature_args(),
            s(&["--features", &PINERS_TOKENS.join(",")]).as_slice()
        );
        assert!(run.dropped().is_empty());
    }

    #[test]
    fn brokkr_test_projects_onto_its_one_package() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        let sel = PhaseSelection::for_brokkr_test(
            console,
            &[piners_sweep()],
            "piners-vm",
            TestPackageSource::Cli,
            &[],
            &debug_of(false),
            &oracle,
        )
        .unwrap();
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        assert_eq!(
            run.feature_args(),
            s(&["--features", "piners-vm/opcode-counts"]).as_slice()
        );
        assert_eq!(run.dropped().len(), 3);
    }

    #[test]
    fn package_mode_projects_each_resolution_without_dash_p() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        let sweeps = [package_mode(piners_sweep())];
        let sel = PhaseSelection::for_check(console, SelectionPhase::Test, &sweeps, &[], &oracle)
            .unwrap();
        let attempt = sel.attempt(LaneIdx::new(0)).unwrap();
        let features: Vec<&[String]> = attempt
            .runs()
            .iter()
            .map(ResolutionRun::feature_args)
            .collect();
        assert_eq!(
            features,
            [
                s(&["--features", "piners-vm/opcode-counts"]).as_slice(),
                s(&[
                    "--features",
                    "piners-vm/opcode-counts,piners-strategy/hotpath"
                ])
                .as_slice(),
                s(&["--features", "piners-vm/opcode-counts,piners-runner/trace"]).as_slice(),
                s(&["--features", &PINERS_TOKENS.join(",")]).as_slice(),
            ]
        );
        // The lane-level description carries every token some run carries.
        assert_eq!(
            attempt.described_features(),
            s(&["--features", &PINERS_TOKENS.join(",")]).as_slice()
        );
    }

    #[test]
    fn a_token_no_domain_member_routes_is_left_for_cargo() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        let sweeps = [featured(
            "typo",
            &PINERS,
            &["piners-vm/opcode-count", "nonsense", "a/b/c"],
        )];
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Clippy,
            &sweeps,
            &s(&["piners-runner"]),
            &oracle,
        )
        .unwrap();
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        // `piners-vm/...` routes through runner's dependency on vm (the
        // feature name is cargo's to check); the rest route nowhere.
        assert_eq!(
            run.feature_args(),
            s(&["--features", "piners-vm/opcode-count,nonsense,a/b/c"]).as_slice()
        );
        assert!(run.dropped().is_empty());
    }

    #[test]
    fn support_builds_project_onto_the_support_package() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        // The lane tests vm and strategy; the support build is the runner.
        let sweep = with_sweep(
            featured(
                "bin",
                &["piners-vm", "piners-strategy"],
                &[
                    "piners-vm/opcode-counts",
                    "piners-strategy/hotpath",
                    "piners-runner/trace",
                ],
            ),
            |sweep| sweep.build_packages = s(&["piners-runner"]),
        );
        let sel = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            std::slice::from_ref(&sweep),
            &[],
            &oracle,
        )
        .unwrap();
        let attempt = sel.attempt(LaneIdx::new(0)).unwrap();
        let support = &attempt.support()[0];
        assert_eq!(support.package(), "piners-runner");
        assert_eq!(
            support.feature_args(),
            s(&["--features", "piners-vm/opcode-counts,piners-runner/trace"]).as_slice()
        );
        assert_eq!(support.package_args(), s(&["-p", "piners-runner"]));
        assert_eq!(support.dropped()[0].token, "piners-strategy/hotpath");
        // The lane's own run IS its configured selection, so it is the
        // identity - `piners-runner/trace` included, which no lane package
        // routes: cargo rejects it there exactly as a full run always has.
        // Only support builds widen the domain by `build_packages`.
        let run = &attempt.runs()[0];
        assert!(
            run.dropped().is_empty(),
            "the test run's selection is the domain"
        );
        assert!(run.feature_args()[1].contains("piners-runner/trace"));
        let lines = feature_drop_lines(&[(std::slice::from_ref(&sweep), &sel)]);
        assert_eq!(
            lines,
            s(&[
                "sweep bin, build piners-runner: dropped piners-strategy/hotpath (applies to piners-strategy only)"
            ])
        );
    }

    /// Features project onto the members an operand selects, on every side: the
    /// run, the entry's own selection and its support packages.
    #[test]
    fn features_project_through_package_specs_and_globs() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        let tokens = ["piners-vm/opcode-counts", "piners-runner/trace"];
        let build = |packages: &[&str], support: &[&str], cli: &[&str]| {
            let sweep = with_sweep(featured("spec", packages, &tokens), |sweep| {
                sweep.build_packages = s(support);
            });
            let sweeps = std::slice::from_ref(&sweep);
            let phase = SelectionPhase::Test;
            PhaseSelection::for_check(console, phase, sweeps, &s(cli), &oracle).unwrap()
        };
        let dropped = |list: &[DroppedToken]| -> Vec<(String, Vec<String>)> {
            list.iter()
                .map(|d| (d.token.clone(), d.routed_by.clone()))
                .collect()
        };
        let runner = vec![("piners-runner/trace".to_owned(), s(&["piners-runner"]))];

        for packages in [
            ["piners-vm@0.1.0", "piners-runner@0.1"],
            ["piners-v*", "piners-r*"],
        ] {
            let sel = build(&packages, &[], &["piners-vm"]);
            let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
            assert_eq!(dropped(run.dropped()), runner, "{packages:?}");
        }
        // The support build of vm lacks what only the other support package
        // routes, and is told whose it is.
        let sel = build(
            &["piners-strategy"],
            &["piners-vm@0.1.0", "piners-runner@0.1.0"],
            &[],
        );
        let support = sel.attempt(LaneIdx::new(0)).unwrap().support();
        assert_eq!(dropped(support[0].dropped()), runner);
        // Nothing is known of an operand that selects no member.
        let sel = build(&["piners-vm", "gone"], &[], &["gone"]);
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        assert!(run.dropped().is_empty());
    }

    #[test]
    fn invocation_explicit_features_are_never_projected() {
        let console = &crate::output::ConsoleSession::new();
        let adhoc = with_sweep(piners_sweep(), |sweep| {
            sweep.features.invocation_explicit = true;
        });
        // No oracle consulted, every token kept, under `-p` too.
        let sel = for_check(console, SelectionPhase::Test, &[adhoc], &s(&["piners-vm"])).unwrap();
        let run = &sel.attempt(LaneIdx::new(0)).unwrap().runs()[0];
        assert_eq!(
            run.feature_args(),
            s(&["--features", &PINERS_TOKENS.join(",")]).as_slice()
        );
    }

    #[test]
    fn diagnostics_dedupe_on_the_effective_key() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        // Two sweeps differing only in a token piners-vm does not route:
        // under `-p piners-vm` they compile the same thing.
        let a = featured("a", &PINERS, &["piners-vm/opcode-counts"]);
        let b = featured(
            "b",
            &PINERS,
            &["piners-vm/opcode-counts", "piners-runner/trace"],
        );
        let sweeps = [a.clone(), b.clone()];
        let narrowed = PhaseSelection::for_check(
            console,
            SelectionPhase::Clippy,
            &sweeps,
            &s(&["piners-vm"]),
            &oracle,
        )
        .unwrap();
        assert!(
            matches!(narrowed.entry(LaneIdx::new(1)), Some(LaneEntry::Deduped(d)) if d.onto() == LaneIdx::new(0))
        );
        // Without `-p` their requests differ: both attempted.
        let full =
            PhaseSelection::for_check(console, SelectionPhase::Clippy, &sweeps, &[], &oracle)
                .unwrap();
        assert!(full.entries().iter().all(|e| e.attempt().is_some()));
        // A compile input outside the requests still keeps them apart.
        let c = with_sweep(a, |sweep| sweep.rustflags = s(&["--cfg", "x"]));
        let apart = PhaseSelection::for_check(
            console,
            SelectionPhase::Clippy,
            &[b, c],
            &s(&["piners-vm"]),
            &oracle,
        )
        .unwrap();
        assert!(apart.entries().iter().all(|e| e.attempt().is_some()));
    }

    #[test]
    fn brokkr_test_dedupes_on_projected_features() {
        let console = &crate::output::ConsoleSession::new();
        let oracle = FeatureOracle::fixed(fixture::piners());
        let a = featured("a", &PINERS, &["piners-vm/opcode-counts"]);
        let b = featured(
            "b",
            &PINERS,
            &["piners-vm/opcode-counts", "piners-harness/bench"],
        );
        let sweeps = [a, b];
        let sel = PhaseSelection::for_brokkr_test(
            console,
            &sweeps,
            "piners-vm",
            TestPackageSource::Cli,
            &[],
            &debug_of(false),
            &oracle,
        )
        .unwrap();
        assert!(
            matches!(sel.entry(LaneIdx::new(1)), Some(LaneEntry::Deduped(d)) if d.onto() == LaneIdx::new(0))
        );
        // The deduped lane's own drop is still said: folding it onto `a`
        // decides who runs, not whether its narrowing is announced.
        assert_eq!(
            feature_drop_lines(&[(&sweeps[..], &sel)]),
            s(&[
                "sweep b, -p piners-vm: dropped piners-harness/bench (applies to piners-harness only)"
            ])
        );
    }

    #[test]
    fn brokkr_test_never_dedupes_an_excluded_lane() {
        let console = &crate::output::ConsoleSession::new();
        let sweeps = vec![excluding("excl", &["a"]), sweep("plain")];
        let sel = for_brokkr_test(
            console,
            &sweeps,
            "a",
            TestPackageSource::Cli,
            &debug_of(false),
        )
        .unwrap();
        assert!(matches!(
            sel.entry(LaneIdx::new(0)),
            Some(LaneEntry::Excluded(_))
        ));
        assert!(sel.attempt(LaneIdx::new(1)).is_some());
    }

    // Gate-only by default: per-member package-mode resolves are priced for
    // the pre-landing run, not the edit loop.
    #[test]
    fn the_member_selection_follows_its_cadence() {
        use crate::config::{Cadence, MemberCheckConfig, MemberProfile, MemberTarget};
        let cfg = |when| MemberCheckConfig {
            when,
            targets: vec![MemberTarget::Lib, MemberTarget::Bins],
            profile: MemberProfile::Dev,
            skip: Vec::new(),
            only: None,
        };
        let runs = |c: &MemberCheckConfig, certifies, enabled| {
            matches!(
                MemberSelection::build(Some(c), &[], certifies, enabled),
                MemberSelection::Eligible { .. }
            )
        };
        assert!(runs(&cfg(Cadence::Gate), Some(Certifies::Complete), true));
        assert!(!runs(&cfg(Cadence::Gate), Some(Certifies::Partial), true));
        assert!(!runs(&cfg(Cadence::Gate), None, true));
        assert!(runs(&cfg(Cadence::Always), None, true));
        assert!(!runs(&cfg(Cadence::Off), Some(Certifies::Complete), true));
        assert!(!runs(&cfg(Cadence::Always), None, false));
        assert!(matches!(
            MemberSelection::build(None, &[], Some(Certifies::Complete), true),
            MemberSelection::NotApplicable(_)
        ));
    }

    #[test]
    fn the_ledger_lists_reached_sweeps_in_the_order_of_the_final_lanes() {
        let [a, b, c] = [sweep("a"), sweep("b"), sweep("c")];
        let mut ledger = ReachLedger::default();
        assert!(ledger.reached_labels([&a, &b, &c]).is_empty());
        ledger.reach(&c);
        ledger.reach(&a);
        ledger.reach(&a);
        assert_eq!(ledger.reached_labels([&a, &b, &c]), vec!["a", "c"]);
        // A carrier planned after `c` was linted moves `c`, not its record.
        let carrier = a.doctest_carrier("a (doctests)".into());
        assert_eq!(
            ledger.reached_labels([&a, &b, &carrier, &c]),
            vec!["a", "c"]
        );
    }

    #[test]
    fn tested_lanes_compare_what_runs_and_not_why() {
        use fixture::member;
        let console = &crate::output::ConsoleSession::new();
        let lane = with_sweep(featured("ffi", &["a", "b"], &["x"]), |sweep| {
            sweep.build_packages = s(&["helper"]);
        });
        let lanes = |members: &[serde_json::Value]| {
            let oracle = FeatureOracle::fixed(fixture::workspace(members));
            let sweeps = [lane.clone()];
            let test =
                PhaseSelection::for_check(console, SelectionPhase::Test, &sweeps, &[], &oracle)
                    .unwrap();
            (tested_lanes(&sweeps, &test), test)
        };
        let (planned, first) = lanes(&[
            member("a", &["x"], &[]),
            member("b", &["y"], &[]),
            member("helper", &[], &[]),
        ]);
        // `b` starts routing `x` too. The helper's build still drops it, and
        // only the reason names one member more.
        let (same, second) = lanes(&[
            member("a", &["x"], &[]),
            member("b", &["x", "y"], &[]),
            member("helper", &[], &[]),
        ]);
        assert_ne!(first, second);
        assert_eq!(planned, same);
        // The helper routing `x` changes what it is built with.
        let (moved, _) = lanes(&[
            member("a", &["x"], &[]),
            member("b", &["y"], &[]),
            member("helper", &["x"], &[]),
        ]);
        assert_ne!(planned, moved);
        // A derived carrier is not the configured doc-only lane it equals.
        let derived = listed("a", &["a"]).doctest_carrier("a docs".into());
        let configured = with_sweep(derived.clone(), |sweep| {
            sweep.origin = crate::profile::SweepOrigin::Configured;
        });
        let key = |sweep: PlannedSweep| {
            let sweeps = [sweep];
            let test = for_check(console, SelectionPhase::Test, &sweeps, &[]).unwrap();
            tested_lanes(&sweeps, &test)
        };
        assert_ne!(key(derived), key(configured));
    }
}

/// Forwarded cargo args, workspace promotion and the reproduction line of a
/// directly executed binary: the selection contract the parallel and
/// process-isolated lanes run on.
#[cfg(test)]
mod forwarded_args_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn bare_decl() -> crate::profile::SweepDecl {
        crate::profile::sweep_from_check_entry(&crate::config::CheckEntry {
            name: "default".into(),
            ..Default::default()
        })
        .expect("sweep resolves")
    }

    fn bare_sweep() -> PlannedSweep {
        crate::profile::PlannedSweep::from(bare_decl())
    }

    // The failure reprint stays cargo-shaped (rebuilds and supplies env when
    // pasted), and carries the sweep's pin so it resolves the same graph the
    // prebuild did.
    #[test]
    fn the_repro_line_is_cargo_shaped_and_carries_the_pin() {
        let console = &crate::output::ConsoleSession::new();
        let request_for = |sweep: &crate::profile::PlannedSweep| {
            let selection = PhaseSelection::for_check(
                console,
                SelectionPhase::Test,
                std::slice::from_ref(sweep),
                &[],
                &FeatureOracle::unavailable(),
            )
            .unwrap();
            selection.attempt(LaneIdx::new(0)).unwrap().runs()[0].clone()
        };
        let owner = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            feature_unification: crate::config::FeatureUnification::Workspace,
            packages: vec!["pkg".into()],
            ..bare_decl()
        });
        let request = request_for(&owner);
        let line = ReproLine::parallel_binary(
            &owner,
            "test",
            "t",
            &request,
            Path::new("/ws"),
            &[],
            &[],
            &[],
        );
        let line = line.as_str();
        assert!(
            line.starts_with("failing command: (cd -- /ws && cargo test"),
            "{line}"
        );
        assert!(line.contains("-Zfeature-unification"), "{line}");
        assert!(line.contains("-p pkg --test t"), "{line}");
        let bare = bare_sweep();
        let request = request_for(&bare);
        let plain = ReproLine::parallel_binary(
            &bare,
            "test",
            "t",
            &request,
            Path::new("/ws"),
            &[],
            &[],
            &[],
        );
        assert!(
            !plain.as_str().contains("-Zfeature-unification"),
            "{}",
            plain.as_str()
        );
    }

    // The repro keeps the building request whole: a combined resolution
    // over `a` and `b` reproduces as that selection with its features, the
    // binary narrowing only the target - `-p a` alone would re-unify the
    // graph.
    #[test]
    fn the_repro_line_keeps_the_planned_requests_selection() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: vec!["a".into(), "b".into()],
            ..bare_sweep().declaration().clone()
        });
        let selection = PhaseSelection::for_check(
            console,
            SelectionPhase::Test,
            std::slice::from_ref(&sweep),
            &[],
            &FeatureOracle::unavailable(),
        )
        .unwrap();
        let request = selection.attempt(LaneIdx::new(0)).unwrap().runs()[0].clone();
        let line = ReproLine::parallel_binary(
            &sweep,
            "test",
            "t",
            &request,
            Path::new("/ws"),
            &[],
            &[],
            &[],
        );
        assert!(line.as_str().contains("-p a -p b"), "{}", line.as_str());
        assert!(line.as_str().contains("--test t"), "{}", line.as_str());
        let lib = ReproLine::parallel_binary(
            &sweep,
            "lib",
            "a",
            &request,
            Path::new("/ws"),
            &[],
            &[],
            &[],
        );
        assert!(lib.as_str().contains("-p a -p b"), "{}", lib.as_str());
        assert!(lib.as_str().ends_with("--lib)"), "{}", lib.as_str());
    }

    // Forwarded cargo args only cargo-mediated execution can honour are
    // refused: `--no-run` contradicts running, and `--target` / `--config` /
    // `--manifest-path` / `--target-dir` move the platform, env, or artifact
    // paths out from under the direct launch envelope.
    #[test]
    fn unsupported_forwarded_cargo_args_are_refused() {
        let sweep = bare_sweep();
        for extra in [
            v(&["--no-run"]),
            v(&["--target", "aarch64-unknown-linux-gnu"]),
            v(&["--target=wasm32-wasip1"]),
            v(&["--config", "target.x.runner=\"qemu\""]),
            v(&["--manifest-path", "../other/Cargo.toml"]),
            v(&["--target-dir=/elsewhere"]),
        ] {
            assert!(
                reject_direct_execution_args(&sweep, &ForwardedArgs::parse(&extra)).is_err(),
                "{extra:?}"
            );
        }
        for extra in [v(&["--release"]), v(&["--offline"]), v(&["-j", "4"])] {
            assert!(
                reject_direct_execution_args(&sweep, &ForwardedArgs::parse(&extra)).is_ok(),
                "{extra:?}"
            );
        }
    }

    #[test]
    fn package_mode_refuses_forwarded_package_selectors() {
        let pkg = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            feature_unification: crate::config::FeatureUnification::Package,
            ..bare_sweep().declaration().clone()
        });
        // Every spelling cargo accepts, including the attached short form:
        // one that slipped through would union a second package into a
        // resolution promised to hold exactly one.
        for extra in [
            vec!["-p".to_owned(), "other".to_owned()],
            vec!["-pother".to_owned()],
            vec!["--package=other".to_owned()],
            vec!["--workspace".to_owned()],
            vec!["--exclude=x".to_owned()],
        ] {
            assert!(
                reject_forwarded_package_selectors(&pkg, &ForwardedArgs::parse(&extra)).is_err(),
                "{extra:?} must be refused"
            );
        }
        // Non-selection args are none of this rule's business.
        assert!(
            reject_forwarded_package_selectors(
                &pkg,
                &ForwardedArgs::parse(&["--release".to_owned()])
            )
            .is_ok()
        );
        // And the rule applies to package mode alone.
        assert!(
            reject_forwarded_package_selectors(
                &bare_sweep(),
                &ForwardedArgs::parse(&["-p".to_owned(), "o".to_owned()]),
            )
            .is_ok()
        );
    }

    // A selector forwarded after `--` narrows the selection the same way
    // brokkr's own `-p` does, so it rules workspace promotion out
    // (`resolve_invocation_sweeps`). Every spelling cargo accepts has to
    // count: the attached short form is the one a hand-written scan misses,
    // and missing it means a one-package run resolving against the whole
    // workspace's features. (The sweep-side conditions - its own `packages`
    // and `test_exclude_packages`, a CLI `-p`, a default-members subset - are
    // the same resolver's, read before it asks cargo.)
    #[test]
    fn a_forwarded_package_selector_rules_promotion_out() {
        for extra in [
            vec!["-p".to_owned(), "one".to_owned()],
            vec!["-p=one".to_owned()],
            vec!["-pone".to_owned()],
            vec!["--package".to_owned(), "one".to_owned()],
            vec!["--package=one".to_owned()],
            vec!["--exclude".to_owned(), "bad".to_owned()],
            vec!["--exclude=bad".to_owned()],
            // Incomplete, and cargo will reject it - but brokkr does not
            // get to guess what it meant, so it reads as narrowing.
            vec!["-p".to_owned()],
        ] {
            assert!(
                ForwardedArgs::parse(&extra).narrows_package_selection(),
                "{extra:?} must rule promotion out"
            );
        }

        // Non-selection args leave the whole-workspace reading intact.
        for extra in [
            vec!["--no-fail-fast".to_owned()],
            vec!["--release".to_owned()],
            vec!["--profile=release".to_owned()],
            vec!["--workspace".to_owned()],
        ] {
            assert!(
                !ForwardedArgs::parse(&extra).narrows_package_selection(),
                "{extra:?} must not rule promotion out"
            );
        }
    }

    // Promotion turns an `auto` parallel sweep's unification into the
    // workspace pin; without eligibility it stays ambient.
    #[test]
    fn promotion_pins_auto_to_the_workspace() {
        let mut parallel = bare_decl();
        parallel.lane_exec = crate::profile::LaneExec::Parallel {
            budget: crate::profile::LaneBudget::fixed(4),
        };
        let promoted = resolve_planned_sweep(parallel.clone(), true, None);
        assert!(
            promoted
                .unification_args()
                .iter()
                .any(|a| a.contains("feature-unification"))
        );
        let ambient = resolve_planned_sweep(parallel, false, None);
        assert!(ambient.unification_args().is_empty());
    }

    // `--test <name>` does not select a package's unit tests at all - those
    // live in the lib/bin harness - so a selector that assumed `--test` would
    // silently run nothing for every unit-test binary in the fan-out.
    #[test]
    fn each_target_kind_gets_the_selector_that_actually_selects_it() {
        use crate::check_cmd::selection::cargo_target_selector;
        assert_eq!(
            cargo_target_selector("test", "integration"),
            vec!["--test", "integration"]
        );
        assert_eq!(cargo_target_selector("bin", "cli"), vec!["--bin", "cli"]);
        assert_eq!(cargo_target_selector("lib", "pkg"), vec!["--lib"]);
        assert_eq!(
            cargo_target_selector("something-cargo-added-later", "t"),
            vec!["--lib"]
        );
    }

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    // THE OTHER REGRESSION. Each per-binary command already carries its own
    // selector and cargo UNIONS selection flags, so a `--test cli` copied
    // onto all of them ran `cli` once per planned binary and dragged in
    // binaries the caller meant to exclude. Selectors shape the plan instead.
    #[test]
    fn target_selectors_are_split_out_of_the_per_binary_args() {
        let (sel, rest) = ForwardedArgs::parse(&v(&["--test", "read_paths"])).partition_targets();
        assert_eq!(sel, v(&["--test", "read_paths"]));
        assert!(rest.is_empty());
    }

    // A value-taking selector must carry its value across with it; leaving
    // the name behind would make the plan select nothing and the per-binary
    // command inherit a stray positional.
    #[test]
    fn a_selectors_value_travels_with_it_in_both_spellings() {
        let (sel, rest) =
            ForwardedArgs::parse(&v(&["--bin", "cli", "--release"])).partition_targets();
        assert_eq!(sel, v(&["--bin", "cli"]));
        assert_eq!(rest, v(&["--release"]));

        let (sel, rest) =
            ForwardedArgs::parse(&v(&["--test=cli", "--release"])).partition_targets();
        assert_eq!(sel, v(&["--test=cli"]));
        assert_eq!(rest, v(&["--release"]));
    }

    #[test]
    fn bare_selectors_need_no_value_and_non_selectors_are_untouched() {
        let (sel, rest) =
            ForwardedArgs::parse(&v(&["--lib", "--no-fail-fast", "--tests"])).partition_targets();
        assert_eq!(sel, v(&["--lib", "--tests"]));
        assert_eq!(rest, v(&["--no-fail-fast"]));
    }

    // An unknown flag stays in `rest`: treating it as a selector would
    // silently change which binaries the sweep plans, which is the worse
    // direction to be wrong in.
    #[test]
    fn an_unknown_flag_is_left_for_the_cargo_build() {
        let (sel, rest) = ForwardedArgs::parse(&v(&["--offline", "-j", "4"])).partition_targets();
        assert!(sel.is_empty());
        assert_eq!(rest, v(&["--offline", "-j", "4"]));
    }

    // A trailing value-taking selector with nothing after it must not index
    // past the end.
    #[test]
    fn a_dangling_selector_does_not_panic() {
        let (sel, rest) = ForwardedArgs::parse(&v(&["--test"])).partition_targets();
        assert_eq!(sel, v(&["--test"]));
        assert!(rest.is_empty());
    }
}

#[cfg(test)]
mod invocation_selection_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::super::*;
    use super::*;

    fn s(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    fn sweep(label: &str) -> PlannedSweep {
        crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: label.into(),
            ..crate::profile::SweepDecl::default()
        })
    }

    fn override_of(packages: &[&str]) -> Selection {
        Selection::Override {
            packages: s(packages),
            provenance: crate::check_cmd::selection::Provenance::Cli,
        }
    }

    #[test]
    fn forwarded_args_split_no_separator_all_cargo_level() {
        // `brokkr check -- --test read_paths` (clap consumed the leading
        // `--`, leaving us with the two tokens). Cargo gets `--test
        // read_paths`; nothing crosses to libtest.
        let extra = s(&["--test", "read_paths"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert_eq!(cargo, &["--test", "read_paths"]);
        assert!(libtest.is_empty());
    }

    /// Every spelling of an argument that replaces the lane's build is found,
    /// and one that only changes how cargo works is not.
    #[test]
    fn a_build_override_is_told_from_an_execution_option() {
        let found = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            ForwardedArgs::parse(&args)
                .build_override()
                .map(str::to_owned)
        };
        for args in [
            &["-Ffoo"][..],
            &["-vFfoo"],
            &["-F", "foo"],
            &["--features=foo"],
            &["--no-default-features"],
            &["-r"],
            &["-qr"],
            &["--profile", "dev"],
            &["--manifest-path=x/Cargo.toml"],
            &["--no-run"],
            &["-pfoo"],
            &["--exclude", "foo"],
        ] {
            assert_eq!(found(args).as_deref(), Some(args[0]), "{args:?}");
        }
        for args in [
            &["--offline"][..],
            &["-j", "4"],
            &["-j4"],
            &["-Zfoo-r"],
            &["-vv"],
            &["--workspace"],
            &["--target-dir", "t"],
            &["--lib"],
            &["name"],
            &["--not-known"],
            &["--", "--release"],
        ] {
            assert_eq!(found(args), None, "{args:?}");
        }
    }

    #[test]
    fn forwarded_args_split_double_dash_routes_to_libtest() {
        // `brokkr check -- -- --ignored`: clap consumed the first `--`,
        // we see `["--", "--ignored"]`. The literal `--` we observe is
        // the *cargo/libtest* boundary - everything after it is libtest.
        let extra = s(&["--", "--ignored"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert!(cargo.is_empty());
        assert_eq!(libtest, &["--ignored"]);
    }

    #[test]
    fn forwarded_args_split_mixed_form_routes_each_side() {
        // `brokkr check -- --test cli -- --ignored --nocapture`: cargo
        // gets the test filter, libtest gets the runtime flags.
        let extra = s(&["--test", "cli", "--", "--ignored", "--nocapture"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert_eq!(cargo, &["--test", "cli"]);
        assert_eq!(libtest, &["--ignored", "--nocapture"]);
    }

    #[test]
    fn forwarded_args_split_empty_input() {
        let extra: Vec<String> = Vec::new();
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert!(cargo.is_empty());
        assert!(libtest.is_empty());
    }

    #[test]
    fn forwarded_target_selector_detects_explicit_targets() {
        // A profile's `--test <name>` scope, or any user-supplied target
        // flag, means doctests are already off and `--tests` must not be
        // appended on top.
        assert!(ForwardedArgs::parse(&s(&["test", "--test", "cli_sort"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--tests"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--lib"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--bins"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--bin=foo"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--doc"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--all-targets"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--example", "e"])).has_target_selector());
        assert!(ForwardedArgs::parse(&s(&["test", "--bench", "b"])).has_target_selector());
    }

    #[test]
    fn forwarded_target_selector_ignores_non_target_flags() {
        // The default sweep shape: feature scoping + package, no target
        // selector - so `--tests` is what suppresses doctests here.
        assert!(
            !ForwardedArgs::parse(&s(&[
                "test",
                "-p",
                "pkg",
                "--features",
                "a,b",
                "--message-format=json",
            ]))
            .has_target_selector()
        );
        assert!(
            !ForwardedArgs::parse(&s(&["test", "--workspace", "--exclude", "slow",]))
                .has_target_selector()
        );
    }

    #[test]
    fn forwarded_args_split_only_dashes_separator() {
        // Just `-- --` after the brokkr `--`. First `--` is consumed by
        // clap, the second is our split point: both sides empty.
        let extra = s(&["--"]);
        let forwarded = ForwardedArgs::parse(&extra);
        let (cargo, libtest) = (forwarded.cargo(), forwarded.libtest());
        assert!(cargo.is_empty());
        assert!(libtest.is_empty());
    }

    /// One sweep's entry in one `check` phase under a CLI `-p` set.
    fn entry(
        console: &crate::output::ConsoleSession,
        sweep: &PlannedSweep,
        phase: SelectionPhase,
        cli: &[&str],
    ) -> LaneEntry {
        let sel = PhaseSelection::for_check(
            console,
            phase,
            std::slice::from_ref(sweep),
            &s(cli),
            &FeatureOracle::empty(),
        )
        .unwrap();
        sel.entry(LaneIdx::new(0)).unwrap().clone()
    }

    #[test]
    fn cli_package_replaces_sweep_selection_or_skips() {
        let console = &crate::output::ConsoleSession::new();
        // Default-selection sweep: `-p` applies; without `-p` the sweep stands.
        let plain = sweep("default");
        assert_eq!(
            entry(console, &plain, SelectionPhase::Test, &["x"])
                .attempt()
                .unwrap()
                .selection(),
            &override_of(&["x"])
        );
        assert_eq!(
            entry(console, &plain, SelectionPhase::Test, &[])
                .attempt()
                .unwrap()
                .selection(),
            &Selection::Bare
        );

        // The exclusion list rules the package out - but only for the test
        // phase; clippy ignores test_exclude_packages by design.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["x"]),
            ..sweep("default").declaration().clone()
        });
        assert!(matches!(
            entry(console, &excluded, SelectionPhase::Test, &["x"]),
            LaneEntry::Excluded(_)
        ));
        assert_eq!(
            entry(console, &excluded, SelectionPhase::Clippy, &["x"])
                .attempt()
                .unwrap()
                .selection(),
            &override_of(&["x"])
        );

        // A `packages` list admits members and skips everything else.
        let scoped = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: s(&["a", "b"]),
            ..sweep("ffi").declaration().clone()
        });
        assert_eq!(
            entry(console, &scoped, SelectionPhase::Test, &["a"])
                .attempt()
                .unwrap()
                .selection(),
            &override_of(&["a"])
        );
        assert!(matches!(
            entry(console, &scoped, SelectionPhase::Clippy, &["x"]),
            LaneEntry::Excluded(_)
        ));
    }

    #[test]
    fn cli_package_set_intersects_per_sweep() {
        let console = &crate::output::ConsoleSession::new();
        // A multi `-p` set runs the in-scope subset with a note per dropped
        // package; the sweep is excluded only when nothing survives.
        let scoped = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            packages: s(&["a", "b"]),
            ..sweep("ffi").declaration().clone()
        });
        let mixed = entry(console, &scoped, SelectionPhase::Test, &["a", "x"]);
        assert_eq!(mixed.attempt().unwrap().selection(), &override_of(&["a"]));
        assert_eq!(mixed.notes().len(), 1);
        assert!(mixed.notes()[0].to_string().contains("-p x"));
        assert!(matches!(
            entry(console, &scoped, SelectionPhase::Test, &["x", "y"]),
            LaneEntry::Excluded(_)
        ));

        // Test-phase exclusion drops per package too.
        let excluded = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            test_exclude_packages: s(&["x"]),
            ..sweep("default").declaration().clone()
        });
        let mixed = entry(console, &excluded, SelectionPhase::Test, &["a", "x"]);
        assert_eq!(mixed.attempt().unwrap().selection(), &override_of(&["a"]));
        assert_eq!(mixed.notes().len(), 1);
    }

    #[test]
    fn cli_package_excluded_from_doc_only_sweep_skips_the_lane() {
        let console = &crate::output::ConsoleSession::new();
        // A documented contract, not an accident: downstream configs close a
        // bin-only crate's doctest failure with `test_exclude_packages` on a
        // `doc_only` sweep, and `check -p <that crate>` must then skip the
        // doctest lane rather than run `cargo test --doc -p <crate>`.
        let doctests = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            lane_exec: crate::profile::LaneExec::doc_only(),
            test_exclude_packages: s(&["bin-only"]),
            ..sweep("doctests").declaration().clone()
        });
        assert!(matches!(
            entry(console, &doctests, SelectionPhase::Test, &["bin-only"]),
            LaneEntry::Excluded(_)
        ));
        let mixed = entry(
            console,
            &doctests,
            SelectionPhase::Test,
            &["bin-only", "lib"],
        );
        assert_eq!(mixed.attempt().unwrap().selection(), &override_of(&["lib"]));
        assert_eq!(mixed.notes().len(), 1);
    }

    /// The serial lane's target args are the one spelling its preparation
    /// and its run share.
    #[test]
    fn serial_target_args_follow_doctests_and_selectors() {
        let plain = crate::profile::PlannedSweep::from(crate::profile::SweepDecl {
            label: "default".into(),
            ..crate::profile::SweepDecl::default()
        });
        let none = ForwardedArgs::parse(&[]);
        assert_eq!(
            serial_target_args(&plain, false, &none),
            vec!["--tests".to_owned()]
        );
        assert!(serial_target_args(&plain, true, &none).is_empty());
        let selected = ForwardedArgs::parse(&["--test".to_owned(), "x".to_owned()]);
        assert!(serial_target_args(&plain, false, &selected).is_empty());
    }

    #[test]
    fn carrier_derivation_checks_each_sweeps_doctest_facts() {
        let console = &crate::output::ConsoleSession::new();
        let sweep = |label: &str| {
            PlannedSweep::from(crate::profile::SweepDecl {
                label: label.into(),
                packages: vec!["lib".into()],
                env: [("RUSTUP_TOOLCHAIN".into(), label.into())]
                    .into_iter()
                    .collect(),
                ..crate::profile::SweepDecl::default()
            })
        };
        let sweeps = [sweep("without-docs"), sweep("with-docs")];
        let carriers = derive_doctest_carriers(
            console,
            &sweeps,
            &[],
            |source, attempt| {
                let facts = DocFacts::for_members(&[("lib", source.label == "with-docs")]);
                Ok(!facts.obliged_resolutions(attempt).is_empty())
            },
            &FeatureOracle::unavailable(),
        )
        .expect("derive from the lane's facts");
        assert_eq!(carriers.len(), 1);
        assert_eq!(carriers[0].label, "with-docs (doctests)");
        assert_eq!(carriers[0].env, sweeps[1].env);
    }
}

#[cfg(test)]
mod doctest_selection_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn doctest_accounting_follows_serial_cargo_selection() {
        let sweep = PlannedSweep::from(crate::profile::SweepDecl::default());
        for (args, inline, runs, only) in [
            (&[][..], false, false, false),
            (&[][..], true, true, false),
            (&["--test", "integration"][..], true, false, false),
            (&["--test=integration"][..], true, false, false),
            (&["matching_test"][..], true, true, false),
            (&["--features", "serde"][..], true, true, false),
            (
                &["--config", "build.jobs=2", "matching_test"][..],
                true,
                true,
                false,
            ),
            (&["--", "matching_test"][..], true, true, false),
            (&["--doc"][..], false, true, true),
            (&["--doc", "matching_test"][..], false, true, true),
            (&["--no-run"][..], true, false, false),
        ] {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let forwarded = ForwardedArgs::parse(&args);
            assert_eq!(
                lane_runs_doctests_with_args(&sweep, inline, &forwarded),
                runs,
                "{args:?}"
            );
            assert_eq!(
                lane_selects_only_doctests(&sweep, &forwarded),
                only,
                "{args:?}"
            );
        }
    }

    /// The carrier flag says whether the lane will actually run doctests: a
    /// serial lane under `doctests = true` does, unless a target selector
    /// switches cargo's doctest pass off; a direct lane never does.
    #[test]
    fn only_lanes_that_run_doctests_are_carriers() {
        let planned = |declaration| PlannedSweep::resolve(declaration, false);
        let serial = planned(SweepDecl {
            label: "serial".into(),
            ..SweepDecl::default()
        });
        assert!(lane_runs_doctests(&serial, true));
        assert!(!lane_runs_doctests(&serial, false));
        let narrowed = planned(SweepDecl {
            label: "narrowed".into(),
            filters: crate::profile::LaneFilters {
                targets: vec![crate::profile::TargetSelector::Test(
                    crate::profile::TargetName::new("cli"),
                )],
                ..Default::default()
            },
            ..SweepDecl::default()
        });
        assert!(
            !lane_runs_doctests(&narrowed, true),
            "a target selector turns doctests off"
        );
        let doc = planned(SweepDecl {
            label: "doc".into(),
            lane_exec: crate::profile::LaneExec::doc_only(),
            ..SweepDecl::default()
        });
        assert!(lane_runs_doctests(&doc, false));
        let parallel = planned(SweepDecl {
            label: "p".into(),
            lane_exec: crate::profile::LaneExec::Parallel {
                budget: crate::profile::LaneBudget::fixed(4),
            },
            ..SweepDecl::default()
        });
        assert!(!lane_runs_doctests(&parallel, true));
    }
}
