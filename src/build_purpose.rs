//! Cargo build intent, shared by standalone commands and sweep planning.
//!
//! Discovery chooses targets; activation chooses sweeps; selection admits
//! packages and projects configured features. This owner turns those inputs
//! into the Cargo shape. Command differences are policy data, not launcher
//! decisions. This module owns profile defaults, feature admission and
//! Cargo profile flags, and a sweep's profile precedence and eligibility: a
//! `profile_required` pin a `brokkr test` flag contradicts leaves the sweep
//! out (`eligible_sweep_profile`). Host `features` never enter here:
//! script benches pass feature lists already merged by `command_args`, and
//! the standalone
//! purposes (run, install, check, clippy, test, crit) do not inherit them -
//! the host feature policy in `docs/brokkr.toml.md`. Computed `[cargo_env]`
//! values remain spawn-time inputs: resolving a shape must not evaluate or
//! cache commands that the contract requires before every Cargo launch.

use crate::output::ConsoleSession;
pub(crate) mod environment;
pub(crate) mod features;
pub(crate) mod requests;

use crate::build::RustProfile;
use crate::config::{BinConfig, SweepProfile};
use crate::profile::PlannedSweep;

#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Run,
    Build,
    Install,
    MemberCheck,
    Check,
    /// `brokkr crit`'s `cargo bench`.
    Crit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Dev,
    Release,
    Bench,
    /// A custom `[profile.<name>]` for a program build, run or install.
    Named(NamedProfile),
}

/// A custom profile from a program recipe's resolved [`RustProfile`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamedProfile(crate::build::ProfileName);

impl NamedProfile {
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<RustProfile> for Profile {
    fn from(profile: RustProfile) -> Self {
        match profile {
            RustProfile::Dev => Self::Dev,
            RustProfile::Release => Self::Release,
            RustProfile::Named(name) => Self::Named(NamedProfile(name)),
        }
    }
}

struct Policy {
    features: bool,
    dev_flag: Option<&'static str>,
    release_flag: Option<&'static str>,
}

impl Purpose {
    fn policy(self) -> Policy {
        // Cargo install and cargo bench have different implicit profiles from
        // cargo run/test/clippy. The flags belong to the purpose, not its caller.
        match self {
            Self::Run | Self::Build => Policy {
                features: true,
                dev_flag: None,
                release_flag: Some("--release"),
            },
            Self::Install => Policy {
                features: false,
                dev_flag: Some("--debug"),
                release_flag: None,
            },
            Self::MemberCheck => Policy {
                features: false,
                dev_flag: None,
                release_flag: Some("--release"),
            },
            Self::Check => Policy {
                features: true,
                dev_flag: None,
                release_flag: Some("--release"),
            },
            Self::Crit => Policy {
                features: false,
                dev_flag: None,
                release_flag: None,
            },
        }
    }
}

/// Resolve a program recipe's profile from the invocation, `[bin] profile`,
/// `[bin] debug` or release. Read the config even when the invocation wins
/// so a conflict between the two config keys still gets reported.
pub(crate) fn profile(
    console: &ConsoleSession,
    bin: Option<&BinConfig>,
    invocation: Option<RustProfile>,
) -> RustProfile {
    let configured = bin.and_then(|config| config.configured_profile(console));
    invocation.or(configured).unwrap_or_default()
}

/// Resolve `install`'s profile: the invocation, `[bin] install_profile`,
/// then the shared `[bin]` default as [`profile`] reads it, else release.
pub(crate) fn install_profile(
    console: &ConsoleSession,
    bin: Option<&BinConfig>,
    invocation: Option<RustProfile>,
) -> RustProfile {
    let configured = bin.and_then(|config| config.configured_install_profile(console));
    invocation.or(configured).unwrap_or_default()
}

/// Sweep profile inputs: the CLI `--debug`/`--release`, the `[[check]]`
/// entry's pin, and `[test] debug`. Precedence invocation > sweep pin >
/// config > purpose default. Sweeps build under dev or release only. A sweep
/// whose pin is required never reaches this under a contrary invocation:
/// [`sweep_profile_conflict`] leaves it out of the run first.
#[derive(Default, Clone, Copy)]
pub(crate) struct SweepProfiles {
    pub(crate) invocation: Option<bool>,
    pub(crate) sweep: Option<SweepProfile>,
    pub(crate) configured: Option<bool>,
}

impl From<SweepProfile> for Profile {
    fn from(p: SweepProfile) -> Self {
        match p {
            SweepProfile::Dev => Self::Dev,
            SweepProfile::Release => Self::Release,
        }
    }
}

/// Sweep callers can only select profiles valid for cargo check/test/clippy.
#[derive(Clone, Copy)]
pub(crate) enum SweepPurpose {
    Check,
    Test,
}

pub(crate) fn profile_for_sweep(purpose: SweepPurpose, inputs: SweepProfiles) -> SweepProfile {
    let default = match purpose {
        SweepPurpose::Check => SweepProfile::Dev,
        SweepPurpose::Test => SweepProfile::Release,
    };
    let from_debug = |debug| {
        if debug {
            SweepProfile::Dev
        } else {
            SweepProfile::Release
        }
    };
    inputs
        .invocation
        .map(from_debug)
        .or(inputs.sweep)
        .or_else(|| inputs.configured.map(from_debug))
        .unwrap_or(default)
}

/// An invocation's `--debug`/`--release` against a sweep that requires the
/// other profile (`profile_required`): the sweep is left out of that run,
/// never overridden and never built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProfileConflict {
    pub(crate) required: SweepProfile,
    pub(crate) requested: SweepProfile,
}

impl std::fmt::Display for ProfileConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "requires {}; requested {}",
            self.required.name(),
            self.requested.name()
        )
    }
}

/// Whether a sweep may run under this invocation's profile choice. Only an
/// explicit `--debug`/`--release` can conflict: a required pin already
/// beats `[test] debug` and the purpose default in [`profile_for_sweep`].
pub(crate) fn sweep_profile_conflict(
    invocation: Option<bool>,
    required: Option<SweepProfile>,
) -> Option<ProfileConflict> {
    let requested = match invocation? {
        true => SweepProfile::Dev,
        false => SweepProfile::Release,
    };
    let required = required?;
    (required != requested).then_some(ProfileConflict {
        required,
        requested,
    })
}

/// A sweep's profile for this invocation, or the conflict that leaves it out:
/// eligibility first, then [`profile_for_sweep`]'s precedence. `required` is
/// the sweep's required pin (`ProfilePin::required`); `inputs.sweep` its pin
/// either way.
pub(crate) fn eligible_sweep_profile(
    purpose: SweepPurpose,
    inputs: SweepProfiles,
    required: Option<SweepProfile>,
) -> Result<SweepProfile, ProfileConflict> {
    match sweep_profile_conflict(inputs.invocation, required) {
        Some(conflict) => Err(conflict),
        None => Ok(profile_for_sweep(purpose, inputs)),
    }
}

/// One prepared feature argv representation for every build request.
#[derive(Default)]
pub(crate) struct Features(Vec<String>);

impl Features {
    /// Every value becomes its own `--features VALUE`, intact and in order,
    /// for every caller: CLI occurrences and config lists alike. Cargo splits
    /// each value on commas and whitespace and unions the pieces, so this
    /// resolves exactly as a comma join would, while forwarding what the user
    /// typed verbatim. Repeated `--features` needs cargo 1.38 or newer.
    pub(crate) fn values(values: &[String], all: bool, no_default: bool) -> Self {
        let mut args = Vec::new();
        for value in values {
            args.extend(["--features".into(), value.clone()]);
        }
        if all {
            args.push("--all-features".into());
        }
        if no_default {
            args.push("--no-default-features".into());
        }
        Self(args)
    }

    pub(crate) fn into_args(self) -> Vec<String> {
        self.0
    }
}

pub(crate) struct Request {
    pub(crate) purpose: Purpose,
    /// Already resolved: [`profile`] for build/run/install, the sweep's own
    /// profile for check and test, the purpose's fixed profile for crit.
    pub(crate) profile: Profile,
    /// Canonical package selection argv, produced by metadata discovery or
    /// the selection planner. The resolver never guesses workspace members.
    pub(crate) packages: Vec<String>,
    pub(crate) features: Features,
    /// What resolves together (`PlannedSweep::resolve_args`).
    pub(crate) resolve: Vec<String>,
    pub(crate) targets: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
}

pub(crate) struct Shape {
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
}

pub(crate) fn profile_args(purpose: Purpose, profile: &Profile) -> Vec<String> {
    let policy = purpose.policy();
    let flag = match profile {
        Profile::Dev => policy.dev_flag,
        Profile::Release => policy.release_flag,
        Profile::Bench => None,
        Profile::Named(name) => return vec!["--profile".into(), name.as_str().to_owned()],
    };
    flag.into_iter().map(str::to_owned).collect()
}

pub(crate) fn resolve(request: Request) -> Shape {
    let policy = request.purpose.policy();
    let mut args = Vec::new();
    args.extend(profile_args(request.purpose, &request.profile));
    args.extend(request.resolve);
    args.extend(request.packages);
    if policy.features {
        args.extend(request.features.0);
    }
    args.extend(request.targets);
    Shape {
        args,
        env: request.env,
    }
}

/// All sweep compilation fragments, including support builds, use the same
/// profile/resolve/package/feature resolver as standalone builds.
pub(crate) fn sweep_args(
    sweep: &PlannedSweep,
    packages: Vec<String>,
    features: &[String],
    profile: SweepProfile,
    targets: Vec<String>,
) -> Vec<String> {
    // Features arrive already projected by check's selection; they pass
    // through as argv, so the resolver does not re-render them.
    let resolves = if outside_group(sweep, &packages) {
        Vec::new()
    } else {
        sweep.resolve_args()
    };
    let mut args = resolve(Request {
        purpose: Purpose::Check,
        profile: profile.into(),
        packages,
        features: Features(features.to_vec()),
        resolve: resolves,
        targets,
        env: Vec::new(),
    })
    .args;
    args.extend(triple_args(sweep));
    args
}

/// Whether `packages`, a package argv, names one the sweep's group doesn't.
/// Only a support build does.
fn outside_group(sweep: &PlannedSweep, packages: &[String]) -> bool {
    sweep.resolve == crate::config::Resolve::Group
        && packages
            .chunks(2)
            .any(|flag| matches!(flag, [p, name] if p == "-p" && !sweep.packages.contains(name)))
}

/// The `--target <triple>` a sweep's `target` key puts on every one of its
/// cargo runs, or nothing for a host sweep.
pub(crate) fn triple_args(sweep: &PlannedSweep) -> Vec<String> {
    sweep
        .target()
        .iter()
        .flat_map(|t| ["--target".to_owned(), (*t).to_owned()])
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn program_profile_precedence_and_cargo_flags() {
        let console = &crate::output::ConsoleSession::new();
        assert_eq!(profile(console, None, None), RustProfile::Release);
        // Config profile, config debug, invocation, chosen name.
        for (named, debug, invocation, expected) in [
            (None, None, None, "release"),
            (None, Some(false), None, "release"),
            (None, Some(true), None, "dev"),
            (Some("corpus"), None, None, "corpus"),
            (Some("corpus"), Some(true), None, "corpus"),
            (Some("dev"), Some(false), None, "dev"),
            (Some("release"), Some(true), Some("dev"), "dev"),
            (None, Some(true), Some("release"), "release"),
            (Some("dev"), None, Some("corpus"), "corpus"),
        ] {
            let bin = BinConfig {
                profile: named.map(|name| RustProfile::parse(name).unwrap()),
                debug,
                ..BinConfig::default()
            };
            let invocation = invocation.map(|name| RustProfile::parse(name).unwrap());
            let resolved = profile(console, Some(&bin), invocation);
            assert_eq!(resolved.label(), expected, "{named:?} / {debug:?}");
            let named_flags = ["--profile", expected];
            let (build_flags, install_flags): (&[&str], &[&str]) = match expected {
                "dev" => (&[], &["--debug"]),
                "release" => (&["--release"], &[]),
                _ => (&named_flags, &named_flags),
            };
            let resolved = Profile::from(resolved);
            assert_eq!(profile_args(Purpose::Build, &resolved), build_flags);
            assert_eq!(profile_args(Purpose::Run, &resolved), build_flags);
            assert_eq!(profile_args(Purpose::Install, &resolved), install_flags);
        }
    }

    #[test]
    fn sweep_defaults_and_override_precedence() {
        assert_eq!(
            profile_for_sweep(SweepPurpose::Test, SweepProfiles::default()),
            SweepProfile::Release
        );
        assert_eq!(
            profile_for_sweep(SweepPurpose::Check, SweepProfiles::default()),
            SweepProfile::Dev
        );
        assert_eq!(
            profile_for_sweep(
                SweepPurpose::Test,
                SweepProfiles {
                    invocation: Some(false),
                    sweep: Some(SweepProfile::Dev),
                    configured: Some(true),
                }
            ),
            SweepProfile::Release
        );
        assert_eq!(
            profile_for_sweep(
                SweepPurpose::Test,
                SweepProfiles {
                    sweep: Some(SweepProfile::Release),
                    configured: Some(true),
                    ..Default::default()
                }
            ),
            SweepProfile::Release
        );
        assert_eq!(
            profile_for_sweep(
                SweepPurpose::Check,
                SweepProfiles {
                    sweep: Some(SweepProfile::Release),
                    ..Default::default()
                }
            ),
            SweepProfile::Release
        );
    }

    /// Only an explicit flag naming the other profile conflicts with a
    /// required pin; no flag, or the agreeing one, runs the sweep.
    #[test]
    fn only_a_contrary_flag_conflicts_with_a_required_profile() {
        let dev = Some(SweepProfile::Dev);
        assert_eq!(sweep_profile_conflict(None, dev), None);
        assert_eq!(sweep_profile_conflict(Some(true), dev), None);
        let conflict = sweep_profile_conflict(Some(false), dev).unwrap();
        assert_eq!(conflict.to_string(), "requires dev; requested release");
        assert_eq!(
            sweep_profile_conflict(Some(true), Some(SweepProfile::Release))
                .unwrap()
                .to_string(),
            "requires release; requested dev"
        );
        // An unrequired sweep never conflicts: the flag overrides its pin.
        assert_eq!(sweep_profile_conflict(Some(false), None), None);
    }

    #[test]
    fn run_preserves_feature_occurrences_and_featureless_purposes_drop_them() {
        let values = vec!["a,b c".into(), "pkg/feature".into()];
        for (purpose, profile) in [
            (Purpose::Run, Profile::Release),
            (Purpose::Install, Profile::Release),
            (Purpose::Check, Profile::Dev),
            (Purpose::Crit, Profile::Bench),
        ] {
            let shape = resolve(Request {
                purpose,
                profile,
                packages: vec!["-p".into(), "pkg".into()],
                features: Features::values(&values, false, true),
                resolve: Vec::new(),
                targets: Vec::new(),
                env: Vec::new(),
            });
            if matches!(purpose, Purpose::Install | Purpose::Crit) {
                assert!(
                    !shape
                        .args
                        .iter()
                        .any(|a| a.starts_with("--features") || a == "--no-default-features")
                );
            } else {
                assert_eq!(
                    &shape.args[shape.args.len() - 5..],
                    [
                        "--features",
                        "a,b c",
                        "--features",
                        "pkg/feature",
                        "--no-default-features"
                    ]
                );
            }
        }
    }
}
