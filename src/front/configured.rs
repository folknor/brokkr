//! The builds the project's config asks for: what the build store keeps until
//! the config no longer does. A build missing here is dropped at every command,
//! and one that says other targets than its lane requests is dropped by the
//! next lane that plans fewer, so both have to follow what the phases build.

use std::collections::{BTreeMap, BTreeSet};

use brokkr_build_plan::{Names, Operation, Targets};
use brokkr_build_store::ConfiguredBuild;

use crate::cargo::packages::{PackageSelection, WorkspaceMembers};
use crate::config::{Certifies, CheckEntry, DevConfig, Resolve};
use crate::error::DevError;
use crate::profile::{SweepDecl, TargetSelector};

/// The store ignores an operation's arguments here.
const DOC: Operation = Operation::Doc {
    diagnostics: true,
    private_items: false,
};

fn clippy() -> Operation {
    Operation::Clippy { args: Vec::new() }
}

/// An operation and the targets it is asked for, `None` where the config
/// doesn't settle them.
type Asked = (Operation, Option<Targets>);

/// One sweep of the config, and what brokkr builds for it.
struct Configured {
    entry: CheckEntry,
    asked: Vec<Asked>,
    variant: Option<String>,
}

pub(super) struct ConfiguredBuilds(Vec<Configured>, Option<crate::config::MemberCheckConfig>);

impl ConfiguredBuilds {
    pub(super) fn of(config: &DevConfig) -> Result<Self, DevError> {
        let none = [CheckEntry::default()];
        let checks = match config.check.as_slice() {
            [] => none.as_slice(),
            entries => entries,
        };
        let documents = config.rustdoc.is_some();
        let mut sweeps = Vec::new();
        let test = config.test.as_ref();
        let profiles = test
            .map(|test| crate::profile::resolve_profiles_for_validation(test, checks))
            .transpose()?
            .unwrap_or_default();
        for entry in checks {
            let variants: BTreeSet<_> = profiles
                .values()
                .flatten()
                .filter(|lane| lane.entry_name == entry.name)
                .map(|lane| super::lane_part(None, &lane.env))
                .chain([super::lane_part(None, &entry.env)])
                .collect();
            for variant in variants {
                let mut asked = vec![(Operation::Doctest, Some(Targets::Default))];
                let tests = tests(entry, test, &profiles, variant.as_deref())?;
                asked.extend(tests.into_iter().map(|t| (Operation::Test, t)));
                if let Some(part) = super::named_test_part(variant.as_deref(), entry.profile, test)
                {
                    sweeps.push(Configured {
                        entry: entry.clone(),
                        variant: Some(part),
                        asked: asked.clone(),
                    });
                }
                asked.extend(shape(documents));
                sweeps.push(Configured {
                    entry: entry.clone(),
                    variant,
                    asked,
                });
            }
        }
        let lints = config.lint_sweeps.iter();
        sweeps.extend(lints.map(|lint| {
            let entry = lint.as_check_entry();
            Configured {
                variant: super::lane_part(None, &entry.env),
                entry,
                asked: shape(documents),
            }
        }));
        Ok(Self(sweeps, config.member_check.clone()))
    }

    pub(super) fn census(
        &self,
        metadata: &crate::cargo::metadata::CargoMetadata,
    ) -> Result<Vec<ConfiguredBuild>, DevError> {
        let mut builds = self.list(&WorkspaceMembers::of(metadata));
        // Alone lanes pass only the selectors each package has targets for.
        for build in &mut builds {
            if let (
                Operation::Test,
                Some(Targets::Only {
                    lib,
                    tests: Names::Only(names),
                    ..
                }),
            ) = (&build.operation, &mut build.targets)
                && let Some(part) = &build.part
                && let Some(package) = metadata
                    .packages
                    .iter()
                    .find(|p| metadata.is_member(&p.id) && part.split('@').next() == Some(&p.name))
            {
                *lib &= TargetSelector::Lib.selects_in(package);
                names.retain(|name| {
                    package.targets.iter().any(|target| {
                        target.kind.iter().any(|kind| kind == "test")
                            && crate::profile::target_selector_matches(name, &target.name)
                    })
                });
                if !*lib && names.is_empty() {
                    // Direct lanes still prebuild the default test selection.
                    build.targets = Some(only(false, Names::All));
                }
            }
        }
        if let Some(cfg) = &self.1 {
            builds.extend(
                crate::check_cmd::configured_members(metadata, cfg)?
                    .into_iter()
                    .map(|(member, targets)| ConfiguredBuild {
                        packages: Some([member.clone()].into()),
                        sweep: crate::check_cmd::MEMBER_BUILDS.to_owned(),
                        part: Some(member),
                        operation: Operation::Check,
                        targets: Some(targets),
                    }),
            );
        }
        Ok(builds)
    }

    fn list(&self, members: &WorkspaceMembers) -> Vec<ConfiguredBuild> {
        self.0
            .iter()
            .flat_map(|sweep| sweep.builds(members))
            .collect()
    }
}

impl Configured {
    fn builds(&self, members: &WorkspaceMembers) -> Vec<ConfiguredBuild> {
        let entry = &self.entry;
        let sweep = super::entry_name(&entry.name);
        let group = members.expand(&entry.packages);
        let build = |part: Option<String>, (operation, targets): Asked| ConfiguredBuild {
            packages: Some(if let Some(package) = &part {
                [package.clone()].into()
            } else if operation == Operation::Build {
                members.expand(&entry.build_packages).into_iter().collect()
            } else if !group.is_empty() {
                group.iter().cloned().collect()
            } else {
                let selection = if matches!(operation, Operation::Test | Operation::Doctest)
                    && !entry.test_exclude_packages.is_empty()
                {
                    PackageSelection::WorkspaceExcluding(entry.test_exclude_packages.clone())
                } else {
                    PackageSelection::Bare
                };
                members
                    .selected(&selection)
                    .names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }),
            sweep: sweep.to_owned(),
            part: match &self.variant {
                Some(suffix) => Some(format!("{}{suffix}", part.unwrap_or_default())),
                None => part,
            },
            operation,
            targets,
        };
        let resolve = entry.resolve.unwrap_or_default();
        // As planning names them (`check_cmd::plan_sweep`).
        let parts: Vec<Option<String>> = if resolve == Resolve::Alone {
            group.iter().cloned().map(Some).collect()
        } else {
            vec![None]
        };
        let own = parts.into_iter().flat_map(|part| {
            let build = &build;
            self.asked
                .iter()
                .map(move |asked| build(part.clone(), asked.clone()))
        });
        // As `PlannedSweep::part_of`.
        let support = members.expand(&entry.build_packages);
        let support = support.into_iter().map(|package| {
            let own = match resolve {
                Resolve::Workspace => false,
                Resolve::Group => !group.contains(&package),
                Resolve::Alone => true,
            };
            let asked = (Operation::Build, Some(Targets::Default));
            build(own.then_some(package), asked)
        });
        own.chain(support).collect()
    }
}

/// What every sweep has, one that only lints too.
fn shape(documents: bool) -> Vec<Asked> {
    let mut asked = vec![(clippy(), Some(Targets::All))];
    if documents {
        asked.push((DOC, Some(Targets::Default)));
    }
    asked
}

/// The target selections of `entry`'s test lanes: by itself, and in each
/// profile.
fn tests(
    entry: &CheckEntry,
    test: Option<&crate::config::TestConfig>,
    profiles: &BTreeMap<String, Vec<SweepDecl>>,
    variant: Option<&str>,
) -> Result<Vec<Option<Targets>>, DevError> {
    if entry.doc_only {
        return Ok(Vec::new());
    }
    let doctests = test.is_some_and(|test| test.doctests);
    let matches = |lane: &SweepDecl| {
        lane.entry_name == entry.name && super::lane_part(None, &lane.env).as_deref() == variant
    };
    let base = crate::profile::sweep_from_check_entry(entry)?;
    let mut lanes = Vec::new();
    if matches(&base) {
        lanes.push(&base);
    }
    let mut asked = Vec::new();
    for (name, sweeps) in profiles {
        let before = lanes.len();
        lanes.extend(sweeps.iter().filter(|lane| matches(lane)));
        if lanes.len() != before
            && test
                .and_then(|t| t.profiles.get(name))
                .and_then(|p| p.certifies)
                == Some(Certifies::Complete)
        {
            let lib = sweeps.iter().any(selects_lib);
            asked.extend([false, lib].map(|lib| Some(only(lib, Names::All))));
        }
    }
    for lane in lanes {
        let selectors = &lane.lane_filters().targets;
        if selectors.is_empty() {
            asked.push(Some(only(false, Names::All)));
            if doctests {
                asked.push(Some(Targets::Default));
            }
        } else {
            let tests = selectors.iter().filter_map(|selector| match selector {
                TargetSelector::Test(name) => Some(name.as_str().to_owned()),
                TargetSelector::Lib => None,
            });
            asked.push(Some(only(selects_lib(lane), Names::Only(tests.collect()))));
        }
    }
    let mut distinct: Vec<Option<Targets>> = Vec::new();
    for targets in asked {
        if !distinct.contains(&targets) {
            distinct.push(targets);
        }
    }
    Ok(distinct)
}

fn selects_lib(lane: &SweepDecl) -> bool {
    let selectors = &lane.lane_filters().targets;
    selectors.iter().any(|s| matches!(s, TargetSelector::Lib))
}

fn only(lib: bool, tests: Names) -> Targets {
    let none = || Names::Only(Vec::new());
    Targets::Only {
        lib,
        bins: none(),
        examples: none(),
        tests,
        benches: none(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The parts are the members the operands select, as the builds name them.
    #[test]
    fn parts_are_members_however_the_entry_spells_them() {
        let members = WorkspaceMembers::named(&["api-a", "api-b", "tool"]);
        let parts = |text: &str| -> Vec<Option<String>> {
            let sweep = Configured {
                variant: None,
                entry: toml::from_str(text).unwrap(),
                asked: vec![(clippy(), None)],
            };
            let builds = sweep.builds(&members).into_iter();
            builds.map(|build| build.part).collect()
        };
        let part = |name: &str| Some(name.to_owned());
        assert_eq!(
            parts("name = 'a'\nresolve = 'alone'\npackages = ['api-*', 'api-a@0.1']"),
            [part("api-a"), part("api-b")]
        );
        assert_eq!(
            parts(
                "name = 'g'\nresolve = 'group'\npackages = ['api-*']\n\
                 build_packages = ['api-a@0.1', 'tool@0.1']"
            ),
            [None, None, part("tool")]
        );
    }

    #[test]
    fn workspace_census_separates_support_from_test_packages() {
        let members = WorkspaceMembers::named(&["api", "tool", "removed"]);
        let sweep = Configured {
            variant: None,
            entry: toml::from_str(
                "name='all'\nresolve='workspace'\npackages=['api']\nbuild_packages=['tool']",
            )
            .unwrap(),
            asked: vec![(Operation::Test, Some(Targets::Default))],
        };
        let builds = sweep.builds(&members);
        assert_eq!(builds[0].packages, Some(["api".to_owned()].into()));
        assert_eq!(builds[1].packages, Some(["tool".to_owned()].into()));
    }

    #[test]
    fn the_default_release_part_covers_named_tests_and_support_only() {
        let table = toml::from_str(
            r#"
            project = "fixture"
            [[check]]
            name = "all"
            resolve = "alone"
            packages = ["a"]
            build_packages = ["tool"]
        "#,
        )
        .unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        let builds = ConfiguredBuilds::of(&config)
            .unwrap()
            .list(&WorkspaceMembers::named(&["a", "tool"]));
        let operations = |part: &str| {
            builds
                .iter()
                .filter(|b| b.sweep == "all" && b.part.as_deref() == Some(part))
                .map(|b| b.operation.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            operations("a@test-release"),
            [Operation::Doctest, Operation::Test]
        );
        assert_eq!(operations("tool@test-release"), [Operation::Build]);
        assert!(operations("a").contains(&clippy()));
    }

    #[test]
    fn the_census_keeps_both_builds_of_a_sweep_with_two_lane_environments() {
        let table = toml::from_str(
            r#"
            project = "fixture"
            [[check]]
            name = "all"
            resolve = "workspace"
            [test]
            debug = true
            [test.profiles.first]
            sweeps = ["all"]
            [test.profiles.second]
            sweeps = ["all"]
            env = { CARGO_PROFILE_TEST_OPT_LEVEL = "1" }
            [test.profiles.both]
            lanes = ["first", "second"]
        "#,
        )
        .unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        let builds = ConfiguredBuilds::of(&config)
            .unwrap()
            .list(&WorkspaceMembers::named(&["a"]));
        let parts: BTreeSet<_> = builds
            .into_iter()
            .filter(|b| b.operation == Operation::Test)
            .map(|b| b.part)
            .collect();
        let profiles = crate::profile::resolve_profiles_for_validation(
            config.test.as_ref().unwrap(),
            &config.check,
        )
        .unwrap();
        let owners: BTreeSet<_> = profiles["both"]
            .iter()
            .cloned()
            .map(|lane| {
                crate::profile::PlannedSweep::literal(lane)
                    .owner("check", None)
                    .part
            })
            .collect();
        assert_eq!(owners.len(), 2);
        assert_eq!(parts, owners);
    }

    /// Each lane's targets are those its cargo arguments ask for.
    #[test]
    fn test_lanes_ask_for_what_their_arguments_say() {
        let parsed = |args: &[&str]| super::super::request::tests::request(args).unwrap().targets;
        let entry = |text: &str| -> CheckEntry { toml::from_str(text).unwrap() };
        let of = |text: &str| tests(&entry(text), None, &BTreeMap::new(), None).unwrap();

        assert_eq!(of("name = 'a'"), [Some(parsed(&["test", "--tests"]))]);
        let narrow = "name = 'a'\ntests = ['x', 'y']\nlib_tests = true\n";
        let lane = crate::profile::sweep_from_check_entry(&entry(narrow)).unwrap();
        let mut args = vec!["test".to_owned()];
        args.extend(lane.lane_filters().cargo_args());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(of(narrow), [Some(parsed(&args))]);
        assert_eq!(
            of(&format!("{narrow}resolve = 'alone'\npackages = ['p']")),
            [Some(parsed(&args))]
        );
        assert!(of("name = 'a'\ndoc_only = true").is_empty());
    }
}
