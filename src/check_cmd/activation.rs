//! Check and clippy sweep activation, effective profile selection and the
//! shared ad-hoc environment merge.
//!
//! `check` takes the first rung of this ladder that applies:
//!
//! 1. `--features`, `--no-default-features`, `--group` or `--alone`: one ad-hoc
//!    sweep. It keeps a resolved profile's run shaping and the union of every
//!    `[[check]]` entry's `env`.
//! 2. `--profile NAME` or `[test] default_profile`: the profile's sweeps.
//! 3. `[[check]]` entries and no profile: every entry, in declaration order.
//! 4. Nothing configured: one `--all-features` sweep.
//!
//! `brokkr clippy` is always ad-hoc unless `--sweep NAME` names a
//! `[[check]]` or `[[lint_sweep]]` entry. The ad-hoc env union reads
//! `[[check]]` entries only.

use crate::config::{CheckEntry, LintSweep, Resolve, TestConfig};
use crate::error::DevError;
use crate::profile::{self, SweepDecl};

#[derive(Clone, Copy)]
enum ActivationPurpose {
    Check,
    Clippy,
}

struct SweepPolicy {
    always_adhoc: bool,
    profile_shaping: bool,
    label: &'static str,
    env_remedy: &'static str,
}

impl ActivationPurpose {
    fn sweep_policy(self) -> SweepPolicy {
        match self {
            Self::Clippy => SweepPolicy {
                always_adhoc: true,
                profile_shaping: false,
                label: "clippy",
                env_remedy: "`brokkr clippy` can't pick one; pass `--env KEY=...` to choose, or `--sweep NAME` to run one entry.",
            },
            Self::Check => SweepPolicy {
                always_adhoc: false,
                profile_shaping: true,
                label: "default",
                env_remedy: "an ad-hoc `--features` run takes no `[[check]]` entry and can't pick one; run a profile (or `-p` with no `--features`) instead, or reconcile the entries' `env`.",
            },
        }
    }
}

/// Build the list of sweep declarations both phases iterate, applying the
/// priority ladder from the check-purpose policy. The caller plans them
/// once the invocation's scope is known.
///
/// Returns `Err` for an unresolved requested profile or an ad-hoc env
/// conflict across `[[check]]` entries. Every successful branch has at least
/// one sweep.
pub(crate) fn decide_active_sweeps(
    check_entries: &[CheckEntry],
    test_cfg: Option<&TestConfig>,
    profile_name: Option<&str>,
    features: &[String],
    no_default_features: bool,
) -> Result<Vec<SweepDecl>, DevError> {
    resolve_sweeps(
        ActivationPurpose::Check,
        SweepInputs {
            check_entries,
            lint_sweeps: &[],
            test_cfg,
            profile_name,
            features,
            no_default_features,
            all_features: false,
            sweep_name: None,
            packages: &[],
            resolve: None,
            env_overrides: &[],
        },
    )
}

/// The one sweep of `check --group` and `check --alone`: `packages`, resolved
/// as `resolve` says, with the features given on the command line.
pub(crate) fn sweep_of_packages(
    check_entries: &[CheckEntry],
    test_cfg: Option<&TestConfig>,
    resolve: Resolve,
    packages: &[String],
    features: &[String],
    no_default_features: bool,
) -> Result<Vec<SweepDecl>, DevError> {
    let mut sweeps = resolve_sweeps(
        ActivationPurpose::Check,
        SweepInputs {
            check_entries,
            lint_sweeps: &[],
            test_cfg,
            profile_name: None,
            features,
            no_default_features,
            all_features: false,
            sweep_name: None,
            packages,
            resolve: Some(resolve),
            env_overrides: &[],
        },
    )?;
    for sweep in &mut sweeps {
        resolve.as_str().clone_into(&mut sweep.label);
    }
    Ok(sweeps)
}

#[derive(Clone, Copy)]
struct SweepInputs<'a> {
    check_entries: &'a [CheckEntry],
    /// Reached only by `brokkr clippy --sweep NAME`; never unioned into an
    /// ad-hoc env, so a cross-target or `off` lint sweep cannot reach a probe
    /// that did not name it.
    lint_sweeps: &'a [LintSweep],
    test_cfg: Option<&'a TestConfig>,
    profile_name: Option<&'a str>,
    features: &'a [String],
    no_default_features: bool,
    all_features: bool,
    sweep_name: Option<&'a str>,
    packages: &'a [String],
    /// How an ad-hoc sweep of `packages` resolves; the workspace if unsaid.
    resolve: Option<Resolve>,
    env_overrides: &'a [(String, String)],
}

fn resolve_sweeps(
    purpose: ActivationPurpose,
    inputs: SweepInputs<'_>,
) -> Result<Vec<SweepDecl>, DevError> {
    let policy = purpose.sweep_policy();
    let overridden = inputs
        .env_overrides
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    let mut sweeps = if let Some(name) = inputs.sweep_name {
        // A `[[lint_sweep]]` replays as the test-free `[[check]]` entry of its
        // shape. Load validation keeps the two name sets disjoint.
        let entry = inputs
            .check_entries
            .iter()
            .find(|entry| entry.name == name)
            .cloned()
            .or_else(|| {
                inputs
                    .lint_sweeps
                    .iter()
                    .find(|sweep| sweep.name == name)
                    .map(LintSweep::as_check_entry)
            })
            .ok_or_else(|| {
                DevError::Config(format!(
                    "--sweep '{name}' matches no [[check]] or [[lint_sweep]] entry in brokkr.toml"
                ))
            })?;
        vec![profile::sweep_from_check_entry(&entry)?]
    } else if policy.always_adhoc
        || !inputs.features.is_empty()
        || inputs.no_default_features
        || inputs.resolve.is_some()
    {
        let mut sweep = SweepDecl {
            label: policy.label.into(),
            features: profile::FeatureConfig::explicit(
                if inputs.all_features {
                    &[]
                } else {
                    inputs.features
                },
                !inputs.all_features && inputs.no_default_features,
                inputs.all_features,
            ),
            packages: inputs.packages.to_vec(),
            resolve: inputs.resolve.unwrap_or_default(),
            ..Default::default()
        };
        // Feature overrides replace build selection, not a named profile's
        // run shaping. Selection decides what cargo compiles; the profile's
        // `skip`/`only`/`test_threads`/`isolation` decide which tests run and
        // how, and a test that cannot pass in-process cannot pass at any
        // feature shape. Dropping both together once made `check -p <pkg>
        // --features x` fail on tests the profile always excluded, a red
        // indistinguishable from a code failure. Profile env is part of the
        // shaping; entry env overlays it below.
        //
        // The entry env union is what keeps an ad-hoc probe compiling the
        // gate's shape: an invariant a build script reads from the env would
        // otherwise be dropped silently. It does not reach an invariant
        // expressed as a cargo feature, and `test_exclude_packages` is
        // deliberately not unioned (a per-entry selection workaround, not an
        // invariant).
        if policy.profile_shaping
            && let Some(cfg) = inputs.test_cfg
            && let Some(name) = effective_profile_name(inputs.test_cfg, inputs.profile_name)?
        {
            profile::run_shaping(cfg, &name)?.apply(&mut sweep);
        }
        sweep.env.extend(merge_check_envs(
            inputs.check_entries,
            &overridden,
            policy.env_remedy,
        )?);
        vec![sweep]
    } else if let Some(name) = effective_profile_name(inputs.test_cfg, inputs.profile_name)? {
        let cfg = inputs.test_cfg.ok_or_else(|| {
            DevError::Internal("resolved profile requires test config".to_owned())
        })?;
        profile::resolve(cfg, inputs.check_entries, &name)?
    } else if !inputs.check_entries.is_empty() {
        inputs
            .check_entries
            .iter()
            .map(profile::sweep_from_check_entry)
            .collect::<Result<_, _>>()?
    } else {
        vec![SweepDecl {
            label: "all-features".into(),
            features: profile::FeatureConfig {
                all_features: true,
                ..Default::default()
            },
            ..Default::default()
        }]
    };
    for sweep in &mut sweeps {
        sweep.env.extend(inputs.env_overrides.iter().cloned());
        sweep.env_overridden = !inputs.env_overrides.is_empty();
    }
    // Every path a test run's sweeps take passes here - an entry on its own,
    // a profile, an ad-hoc sweep carrying a profile's shaping - so an
    // exclusion no lane can honour is refused once, whichever built it.
    // Clippy runs no tests: there is nothing for an exclusion to leave out.
    if matches!(purpose, ActivationPurpose::Check) {
        for sweep in &sweeps {
            profile::refuse_unhonoured_exclusions(sweep)?;
        }
    }
    Ok(sweeps)
}

/// Return `Some(name)` if a profile should be resolved. Errors when
/// the user passed `--profile <name>` but the project has no `[test]`
/// section at all (loud failure beats silent fallback).
pub(crate) fn effective_profile_name(
    test_cfg: Option<&TestConfig>,
    profile_name: Option<&str>,
) -> Result<Option<String>, DevError> {
    match (test_cfg, profile_name) {
        (Some(_), Some(n)) => Ok(Some(n.to_owned())),
        (Some(cfg), None) => Ok(cfg.default_profile.clone()),
        (None, Some(n)) => Err(DevError::Config(format!(
            "--profile {n} requires `[test.profiles.{n}]` in brokkr.toml; \
             no `[test]` section is defined."
        ))),
        (None, None) => Ok(None),
    }
}

/// Construct the single `SweepDecl` a `brokkr clippy` invocation runs; the
/// caller plans it as `check` plans its own.
///
/// `--sweep NAME` borrows the named `[[check]]` or `[[lint_sweep]]` entry
/// wholesale (packages, features, env, target). Otherwise it is ad-hoc:
/// packages from `-p`, features from the flags, env unioned from every
/// `[[check]]` entry. `--env` overrides win over both and are applied last;
/// keys an override sets are exempt from cross-sweep conflict detection, so
/// `--env` can *resolve* a conflict rather than be masked by it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_clippy_sweep(
    check_entries: &[CheckEntry],
    lint_sweeps: &[LintSweep],
    packages: &[String],
    all_features: bool,
    features: &[String],
    no_default_features: bool,
    sweep_name: Option<&str>,
    env_overrides: &[(String, String)],
) -> Result<SweepDecl, DevError> {
    let mut sweeps = resolve_sweeps(
        ActivationPurpose::Clippy,
        SweepInputs {
            check_entries,
            lint_sweeps,
            test_cfg: None,
            profile_name: None,
            features,
            no_default_features,
            all_features,
            sweep_name,
            packages,
            resolve: None,
            env_overrides,
        },
    )?;
    // The investigative purpose always produces exactly one declaration.
    Ok(sweeps.remove(0))
}

/// Union the `env` of every `[[check]]` entry, erroring on a key two entries set
/// to *different* values - **unless** that key is in `overridden`, where an
/// explicit `--env` will set it anyway and the cross-sweep disagreement is moot.
///
/// Union (not intersection) is deliberate: a build-affecting invariant present
/// in most-but-not-all entries must not be silently dropped - that is the exact
/// failure a dropped build-affecting variable can cause. Entries setting
/// *disjoint* keys contribute all of them; the escape is `--env KEY=...` (or
/// `--sweep NAME` to replay one entry exactly).
///
/// Every entry `env` is carried, load-bearing or not: telling the two apart
/// would mean knowing what each `build.rs` reads. So this guarantees the same
/// *env* on both paths, and nothing about what that env achieves - an
/// invariant a project expresses as a cargo feature follows feature
/// resolution, and no env union reaches it.
///
/// Shared by `brokkr clippy`'s ad-hoc path and `brokkr check`'s, so the two
/// commands resolve the same env from the same config - they used to disagree,
/// `clippy --features x` unioning the entries' env while `check --features x`
/// silently ran without it. `remedy` carries the escape sentence, since the
/// two commands offer different flags for it.
fn merge_check_envs(
    entries: &[CheckEntry],
    overridden: &std::collections::BTreeSet<&str>,
    remedy: &str,
) -> Result<std::collections::BTreeMap<String, String>, DevError> {
    let mut merged: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for e in entries {
        for (k, v) in &e.env {
            if overridden.contains(k.as_str()) {
                continue;
            }
            match merged.get(k) {
                Some(existing) if existing != v => {
                    return Err(DevError::Config(format!(
                        "[[check]] env conflict on `{k}`: '{existing}' vs '{v}' across \
                         sweeps - {remedy}"
                    )));
                }
                _ => {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
    }
    Ok(merged)
}

#[cfg(test)]
mod clippy_sweep_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::collections::BTreeSet;

    fn entry(name: &str, env: &[(&str, &str)]) -> CheckEntry {
        CheckEntry {
            name: name.into(),
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Default::default()
        }
    }

    fn overrides(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    // ----- merge_check_envs -----

    #[test]
    fn merge_unions_disjoint_keys() {
        let entries = [entry("a", &[("FOO", "1")]), entry("b", &[("BAR", "2")])];
        let merged = merge_check_envs(
            &entries,
            &BTreeSet::new(),
            ActivationPurpose::Clippy.sweep_policy().env_remedy,
        )
        .unwrap();
        assert_eq!(merged.get("FOO").map(String::as_str), Some("1"));
        assert_eq!(merged.get("BAR").map(String::as_str), Some("2"));
    }

    #[test]
    fn merge_agreeing_duplicate_is_fine() {
        let entries = [entry("a", &[("HP", "1")]), entry("b", &[("HP", "1")])];
        let merged = merge_check_envs(
            &entries,
            &BTreeSet::new(),
            ActivationPurpose::Clippy.sweep_policy().env_remedy,
        )
        .unwrap();
        assert_eq!(merged.get("HP").map(String::as_str), Some("1"));
    }

    #[test]
    fn merge_conflicting_duplicate_errors_naming_key() {
        let entries = [entry("a", &[("HP", "1")]), entry("b", &[("HP", "2")])];
        let err = merge_check_envs(
            &entries,
            &BTreeSet::new(),
            ActivationPurpose::Clippy.sweep_policy().env_remedy,
        )
        .unwrap_err();
        assert!(err.to_string().contains("HP"), "got: {err}");
    }

    #[test]
    fn merge_conflict_is_exempt_when_overridden() {
        // The key both entries disagree on is in `overridden`, so no error - the
        // --env override will set it. (The P1-1 fix: --env resolves a conflict.)
        let entries = [entry("a", &[("HP", "1")]), entry("b", &[("HP", "2")])];
        let overridden: BTreeSet<&str> = ["HP"].into_iter().collect();
        let merged = merge_check_envs(
            &entries,
            &overridden,
            ActivationPurpose::Clippy.sweep_policy().env_remedy,
        )
        .unwrap();
        // The overridden key is skipped entirely here; build_clippy_sweep layers
        // the override on afterwards.
        assert!(!merged.contains_key("HP"));
    }

    #[test]
    fn a_group_from_the_command_line_is_one_sweep_of_exactly_its_packages() {
        let entries = [entry("all", &[("CODEGEN", "1")])];
        let packages = ["a".to_owned(), "b".to_owned()];
        for resolve in [Resolve::Group, Resolve::Alone] {
            let sweeps = sweep_of_packages(&entries, None, resolve, &packages, &[], false).unwrap();
            assert_eq!(sweeps.len(), 1);
            assert_eq!(sweeps[0].resolve, resolve);
            assert_eq!(sweeps[0].packages, packages);
            assert_eq!(sweeps[0].label, resolve.as_str());
            assert!(sweeps[0].env.contains_key("CODEGEN"));
            // So its builds are kept until the next of its kind, and no longer.
            assert!(sweeps[0].features.invocation_explicit);
        }
    }

    // ----- build_clippy_sweep: ad-hoc -----

    #[test]
    fn check_and_clippy_adhoc_build_inputs_agree() {
        let entries = vec![entry("core", &[("CODEGEN", "1")])];
        let features = vec!["ffi".to_owned()];
        let check = decide_active_sweeps(&entries, None, None, &features, true).unwrap();
        let clippy =
            build_clippy_sweep(&entries, &[], &[], false, &features, true, None, &[]).unwrap();
        assert_eq!(
            check[0].features.configured_key(),
            clippy.features.configured_key()
        );
        assert_eq!(check[0].env, clippy.env);
        assert_eq!(check[0].packages, clippy.packages);
        assert_eq!(check[0].profile_pin, clippy.profile_pin);
    }

    #[test]
    fn adhoc_all_features() {
        let s = build_clippy_sweep(&[], &[], &[], true, &[], false, None, &[]).unwrap();
        assert_eq!(s.features.configured_key(), vec!["--all-features"]);
        // Ad-hoc features are the invocation's own: never projected.
        assert!(s.features.invocation_explicit);
        assert_eq!(s.label, "clippy");
    }

    #[test]
    fn adhoc_no_default_plus_features() {
        let feats = vec!["x".to_owned(), "y".to_owned()];
        let s = build_clippy_sweep(&[], &[], &[], false, &feats, true, None, &[]).unwrap();
        assert_eq!(
            s.features.configured_key(),
            vec!["--no-default-features", "--features", "x,y"]
        );
        assert!(s.features.invocation_explicit);
    }

    #[test]
    fn adhoc_packages_copied() {
        let pkgs = vec!["crate_a".to_owned(), "crate_b".to_owned()];
        let s = build_clippy_sweep(&[], &[], &pkgs, false, &[], false, None, &[]).unwrap();
        assert_eq!(s.packages, vec!["crate_a", "crate_b"]);
    }

    #[test]
    fn adhoc_env_override_resolves_conflict() {
        // Two entries disagree on HP; --env HP=chosen must make the whole thing
        // succeed AND land the chosen value on the sweep. This is the end-to-end
        // P1-1 regression: conflict no longer errors before the override applies.
        let entries = [entry("a", &[("HP", "1")]), entry("b", &[("HP", "2")])];
        let ov = overrides(&[("HP", "chosen")]);
        let s = build_clippy_sweep(&entries, &[], &[], false, &[], false, None, &ov).unwrap();
        assert_eq!(s.env.get("HP").map(String::as_str), Some("chosen"));
    }

    #[test]
    fn adhoc_env_override_wins_over_agreeing_value() {
        let entries = [entry("a", &[("HP", "1")])];
        let ov = overrides(&[("HP", "9")]);
        let s = build_clippy_sweep(&entries, &[], &[], false, &[], false, None, &ov).unwrap();
        assert_eq!(s.env.get("HP").map(String::as_str), Some("9"));
    }

    // ----- build_clippy_sweep: --sweep -----

    #[test]
    fn sweep_unknown_name_errors() {
        let entries = [entry("known", &[])];
        let err = build_clippy_sweep(&entries, &[], &[], false, &[], false, Some("missing"), &[])
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "got: {err}");
    }

    #[test]
    fn sweep_copies_entry_env_and_features() {
        let mut e = entry("ffi", &[("HP", "1")]);
        e.features = vec!["ffi".into()];
        e.packages = vec!["nautilus-model".into()];
        let entries = [e];
        let s =
            build_clippy_sweep(&entries, &[], &[], false, &[], false, Some("ffi"), &[]).unwrap();
        assert_eq!(s.features.configured_key(), vec!["--features", "ffi"]);
        // A replayed entry's features are the entry's: projected like any
        // gate sweep's (an identity here, over the entry's own selection).
        assert!(!s.features.invocation_explicit);
        assert_eq!(s.packages, vec!["nautilus-model"]);
        assert_eq!(s.env.get("HP").map(String::as_str), Some("1"));
    }

    #[test]
    fn sweep_replays_a_lint_sweep_and_the_ad_hoc_env_never_takes_its_env() {
        let lint: crate::config::LintSweep = toml::from_str(
            "name = \"arm\"\ntarget = \"aarch64-unknown-linux-gnu\"\nenv = { CC = \"arm-cc\" }\n",
        )
        .unwrap();
        let lint = [lint];
        let s = build_clippy_sweep(&[], &lint, &[], false, &[], false, Some("arm"), &[]).unwrap();
        assert_eq!(
            s.target_spec
                .as_ref()
                .map(crate::target_platform::TargetSpec::configured),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(s.env.get("CC").map(String::as_str), Some("arm-cc"));
        // A probe that did not name it compiles none of its shape.
        let adhoc = build_clippy_sweep(&[], &lint, &[], false, &[], false, None, &[]).unwrap();
        assert!(adhoc.env.is_empty() && adhoc.target_spec.is_none());
        let err =
            build_clippy_sweep(&[], &lint, &[], false, &[], false, Some("x"), &[]).unwrap_err();
        assert!(err.to_string().contains("[[lint_sweep]]"), "{err}");
    }

    #[test]
    fn sweep_env_override_wins_over_entry() {
        let entries = [entry("ffi", &[("HP", "1")])];
        let ov = overrides(&[("HP", "0")]);
        let s =
            build_clippy_sweep(&entries, &[], &[], false, &[], false, Some("ffi"), &ov).unwrap();
        assert_eq!(s.env.get("HP").map(String::as_str), Some("0"));
        // Its builds are not the entry's, whose own they would retire.
        let plain =
            build_clippy_sweep(&entries, &[], &[], false, &[], false, Some("ffi"), &[]).unwrap();
        let owner = |sweep| {
            crate::profile::PlannedSweep::literal(sweep)
                .owner("clippy", None)
                .sweep
        };
        use brokkr_build_store::Sweep;
        assert!(matches!(owner(s), Sweep::AdHoc { .. }));
        assert!(matches!(owner(plain), Sweep::Configured(_)));
    }
}

#[cfg(test)]
mod decide_active_sweeps_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn decide_active_sweeps_legacy_default_when_nothing_configured() {
        let sweeps = decide_active_sweeps(&[], None, None, &[], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        // The legacy-fallback label tracks the cargo flag so callers
        // that need to recognize this branch don't have to compare
        // feature-arg vectors. Don't change without updating
        // `brokkr test` (it relied on this distinction pre-fix).
        assert_eq!(sweeps[0].label, "all-features");
        assert_eq!(sweeps[0].features.configured_key(), vec!["--all-features"]);
        assert!(sweeps[0].build_packages.is_empty());
        assert!(sweeps[0].filters.libtest_args().is_empty());
    }

    #[test]
    fn decide_active_sweeps_cli_features_create_ad_hoc() {
        // --features commands → single ad-hoc sweep, taking no `[[check]]`
        // entry. (It still inherits profile run shaping when a `[test]`
        // section exists - see the ad_hoc_inherits_* tests below.)
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: vec!["pbfhogg-cli".into()],
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, None, None, &["commands".to_owned()], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert_eq!(sweeps[0].label, "default");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--features", "commands"]
        );
        // The invocation named them: never projected onto a `-p` selection.
        assert!(sweeps[0].features.invocation_explicit);
        // No build_packages on ad-hoc - the user is spot-checking.
        assert!(sweeps[0].build_packages.is_empty());
    }

    #[test]
    fn decide_active_sweeps_no_default_features_alone_is_ad_hoc() {
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let sweeps = decide_active_sweeps(&entries, None, None, &[], true).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert_eq!(sweeps[0].label, "default");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--no-default-features"]
        );
    }

    #[test]
    fn decide_active_sweeps_check_entries_no_profile() {
        let entries = vec![
            CheckEntry {
                name: "all".into(),
                features: vec!["a".into(), "b".into()],
                no_default_features: false,
                build_packages: vec!["pbfhogg-cli".into()],
                ..Default::default()
            },
            CheckEntry {
                name: "consumer".into(),
                features: vec!["commands".into()],
                no_default_features: true,
                build_packages: vec!["pbfhogg-cli".into()],
                ..Default::default()
            },
        ];
        let sweeps = decide_active_sweeps(&entries, None, None, &[], false).unwrap();
        assert_eq!(sweeps.len(), 2);
        assert_eq!(sweeps[0].label, "all");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--features", "a,b"]
        );
        assert_eq!(sweeps[0].build_packages, vec!["pbfhogg-cli"]);
        assert!(sweeps[0].filters.libtest_args().is_empty());
        assert_eq!(sweeps[1].label, "consumer");
    }

    #[test]
    fn decide_active_sweeps_default_profile_when_no_explicit() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
skip = ["tier2::"]
include_ignored = false
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: vec!["pbfhogg-cli".into()],
            ..Default::default()
        }];
        let sweeps = decide_active_sweeps(&entries, Some(&test_cfg), None, &[], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert_eq!(sweeps[0].label, "all");
        assert_eq!(sweeps[0].filters.libtest_args(), vec!["--skip", "tier2::"]);
    }

    #[test]
    fn decide_active_sweeps_explicit_profile_overrides_default() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]

[profiles.full]
sweeps = ["all"]
include_ignored = true
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), Some("full"), &[], false).unwrap();
        assert_eq!(sweeps.len(), 1);
        assert!(
            sweeps[0]
                .filters
                .libtest_args()
                .contains(&"--include-ignored".into())
        );
    }

    /// The regression this whole split exists for: `check -p <pkg>
    /// --features x` used to issue a bare `cargo test` with no `--skip` at
    /// all, because the ad-hoc branch dropped the profile's run shaping
    /// along with its sweep selection. It then failed on tests the default
    /// profile had always excluded (nautilus: 8 `serial_tests::` + 2
    /// `logging::macros::`, deterministic), reporting a red that reads as a
    /// code failure.
    #[test]
    fn ad_hoc_inherits_default_profile_run_shaping() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
skip = ["serial_tests::", "logging::macros::"]
test_threads = 0
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: vec!["ignored".into()],
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), None, &["defi".to_owned()], false)
                .unwrap();
        assert_eq!(sweeps.len(), 1);
        // Sweep selection IS overridden: the ad-hoc feature set, and no
        // `[[check]]` entry (hence no build_packages).
        assert_eq!(sweeps[0].label, "default");
        assert_eq!(
            sweeps[0].features.configured_key(),
            vec!["--features", "defi"]
        );
        assert!(sweeps[0].build_packages.is_empty());
        // Run shaping is NOT: the profile's filters and thread policy ride along.
        assert_eq!(
            sweeps[0].filters.libtest_args(),
            vec!["--skip", "serial_tests::", "--skip", "logging::macros::"]
        );
        assert_eq!(
            sweeps[0].lane_exec,
            crate::profile::LaneExec::Serial {
                threads: crate::profile::Threads::CargoDefault
            }
        );
    }

    /// The quiet half of the same defect: entry-level `env` is a
    /// build-affecting invariant (the `HIGH_PRECISION` class), and an ad-hoc
    /// run dropping it went green having compiled a different width than the
    /// gate. `brokkr clippy`'s ad-hoc path already unioned it; `check` now
    /// takes the same union from the same function, so the two commands can't
    /// resolve different widths from one config.
    #[test]
    fn ad_hoc_inherits_unioned_check_entry_env() {
        let entries = vec![
            CheckEntry {
                name: "default".into(),
                env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            CheckEntry {
                name: "cli".into(),
                env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ];
        let sweeps =
            decide_active_sweeps(&entries, None, None, &["defi".to_owned()], false).unwrap();
        assert_eq!(
            sweeps[0].env.get("HIGH_PRECISION").map(String::as_str),
            Some("1")
        );
    }

    /// Disagreement is a hard error naming the key, never a coin flip - the
    /// property that makes the union safe to take implicitly.
    #[test]
    fn ad_hoc_env_conflict_across_entries_errors() {
        let entries = vec![
            CheckEntry {
                name: "high".into(),
                env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            CheckEntry {
                name: "std".into(),
                env: [("HIGH_PRECISION".to_owned(), "0".to_owned())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ];
        let err = decide_active_sweeps(&entries, None, None, &["defi".to_owned()], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("HIGH_PRECISION"), "got: {err}");
        // The remedy must name flags `check` actually has - not clippy's
        // `--env` / `--sweep`.
        assert!(err.contains("run a profile"), "got: {err}");
    }

    /// Entry env overlays profile env on a key collision, matching
    /// `build_resolved_sweep`'s precedence for non-ad-hoc sweeps.
    #[test]
    fn ad_hoc_entry_env_overlays_profile_env() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
env = { HIGH_PRECISION = "0", ONLY_PROFILE = "p" }
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            env: [("HIGH_PRECISION".to_owned(), "1".to_owned())]
                .into_iter()
                .collect(),
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), None, &["defi".to_owned()], false)
                .unwrap();
        assert_eq!(
            sweeps[0].env.get("HIGH_PRECISION").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            sweeps[0].env.get("ONLY_PROFILE").map(String::as_str),
            Some("p")
        );
    }

    /// `test_exclude_packages` stays out of the union: a selection
    /// workaround, not an invariant, so inheriting it would narrow what a
    /// scoped run tests while the rest of the run claims to be wider.
    #[test]
    fn ad_hoc_does_not_inherit_test_exclude_packages() {
        let entries = vec![CheckEntry {
            name: "default".into(),
            test_exclude_packages: vec!["nautilus-pyo3".into()],
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, None, None, &["defi".to_owned()], false).unwrap();
        assert!(sweeps[0].test_exclude_packages.is_empty());
    }

    /// A `lanes` profile shapes nothing of its own, so an ad-hoc run under
    /// one inherits no filters rather than silently borrowing one lane's.
    #[test]
    fn ad_hoc_under_lanes_profile_inherits_nothing() {
        let toml_text = r#"
default_profile = "gate"

[profiles.gate]
lanes = ["tier1"]

[profiles.tier1]
sweeps = ["all"]
skip = ["serial_tests::"]
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            ..Default::default()
        }];
        let sweeps =
            decide_active_sweeps(&entries, Some(&test_cfg), None, &["defi".to_owned()], false)
                .unwrap();
        assert_eq!(sweeps.len(), 1);
        assert!(sweeps[0].filters.libtest_args().is_empty());
    }

    /// `--profile` still selects which shaping an ad-hoc run inherits.
    #[test]
    fn ad_hoc_honours_explicit_profile_for_shaping() {
        let toml_text = r#"
default_profile = "tier1"

[profiles.tier1]
sweeps = ["all"]
skip = ["tier1_only::"]

[profiles.edit]
sweeps = ["all"]
skip = ["edit_only::"]
"#;
        let test_cfg: TestConfig = toml::from_str(toml_text).unwrap();
        let entries = vec![CheckEntry {
            name: "all".into(),
            ..Default::default()
        }];
        let sweeps = decide_active_sweeps(
            &entries,
            Some(&test_cfg),
            Some("edit"),
            &["defi".to_owned()],
            false,
        )
        .unwrap();
        assert_eq!(
            sweeps[0].filters.libtest_args(),
            vec!["--skip", "edit_only::"]
        );
    }

    /// No `[test]` section at all: nothing to inherit, and the ad-hoc sweep
    /// stays exactly as it was.
    #[test]
    fn ad_hoc_without_test_config_is_unshaped() {
        let sweeps = decide_active_sweeps(&[], None, None, &["defi".to_owned()], false).unwrap();
        assert!(sweeps[0].filters.libtest_args().is_empty());
        assert_eq!(sweeps[0].lane_exec, crate::profile::LaneExec::default());
    }

    #[test]
    fn decide_active_sweeps_profile_without_test_section_errors() {
        let entries = vec![CheckEntry {
            name: "all".into(),
            features: vec!["a".into()],
            no_default_features: false,
            build_packages: Vec::new(),
            ..Default::default()
        }];
        let err = decide_active_sweeps(&entries, None, Some("tier1"), &[], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--profile tier1"), "got: {err}");
    }
}
