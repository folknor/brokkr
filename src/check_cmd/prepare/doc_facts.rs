//! The workspace's doctest facts, read from `cargo metadata`: which members a
//! selection reaches and which of them rustdoc tests. Preparation holds a
//! serial lane's doctests to them, and the planner reads them to derive a
//! complete claim's doctest carriers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::super::selection::{Attempt, Resolution, Selection};
use super::super::watchdog::current_phase;
use crate::cargo::packages::WorkspaceMembers;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::profile::PlannedSweep;

/// The workspace facts that decide whether a serial lane's `cargo test` runs
/// doctests at all: which members a selection reaches, and which of them have
/// a target rustdoc tests. Read from `cargo metadata`, never inferred from the
/// lane's harnesses - `[lib] test = true, doctest = false` has a library
/// harness and no doctests, `[lib] test = false, doctest = true` doctests and
/// no library harness.
#[derive(Debug, Clone, Default)]
pub(crate) struct DocFacts {
    /// Which members a lane's package operands select.
    members: WorkspaceMembers,
    /// Member names with a target cargo doctests: `doctest = true` on a
    /// library of crate type `lib`, `rlib` or `proc-macro` (cargo's
    /// `Target::doctestable`; a `cdylib`/`staticlib`/`dylib`-only library has
    /// no rustdoc test pass).
    doctestable: BTreeSet<String>,
    /// Every member whose library rustdoc can test at all, by manifest
    /// directory, and whether its manifest leaves `doctest` on. Positive in
    /// both directions: a library absent here is unknown, never opted out.
    libraries: BTreeMap<PathBuf, crate::test_runner::LibraryDoctest>,
}

/// A target rustdoc can run doctests for, whatever its `doctest` flag says.
pub(super) fn rustdoc_testable(target: &crate::cargo::metadata::CargoTarget) -> bool {
    target
        .crate_types
        .iter()
        .chain(&target.kind)
        .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "proc-macro"))
}

impl DocFacts {
    pub(crate) fn from_metadata(meta: &crate::cargo::metadata::CargoMetadata) -> Self {
        let doctestable = meta
            .packages
            .iter()
            .filter(|pkg| meta.is_member(&pkg.id))
            .filter(|pkg| {
                pkg.targets
                    .iter()
                    .any(|target| target.doctest.unwrap_or(false) && rustdoc_testable(target))
            })
            .map(|pkg| pkg.name.clone())
            .collect::<BTreeSet<_>>();
        let libraries = meta
            .packages
            .iter()
            .filter(|pkg| meta.is_member(&pkg.id))
            .filter_map(|pkg| {
                let lib = pkg.targets.iter().find(|target| rustdoc_testable(target))?;
                let dir = Path::new(&pkg.manifest_path).parent()?;
                Some((
                    crate::test_runner::canonical_package_dir(dir),
                    crate::test_runner::LibraryDoctest {
                        package: pkg.name.clone(),
                        doctested: lib.doctest.unwrap_or(false),
                    },
                ))
            })
            .collect();
        Self {
            members: WorkspaceMembers::of(meta),
            doctestable,
            libraries,
        }
    }

    /// Facts for a workspace of library members, each `(name, doctested)`,
    /// all default members, each at `/ws/<name>` and version 0.1.0.
    #[cfg(test)]
    pub(crate) fn for_members(members: &[(&str, bool)]) -> Self {
        let names: Vec<&str> = members.iter().map(|(n, _)| *n).collect();
        Self {
            members: WorkspaceMembers::named(&names),
            doctestable: members
                .iter()
                .filter(|(_, d)| *d)
                .map(|(n, _)| (*n).to_owned())
                .collect(),
            libraries: members
                .iter()
                .map(|(n, d)| {
                    (
                        PathBuf::from(format!("/ws/{n}")),
                        crate::test_runner::LibraryDoctest {
                            package: (*n).to_owned(),
                            doctested: *d,
                        },
                    )
                })
                .collect(),
        }
    }

    /// Whether any member has a doctested target at all: a workspace with
    /// none owes no doctest carrier.
    pub(crate) fn any_doctestable(&self) -> bool {
        !self.doctestable.is_empty()
    }

    /// The rustdoc admission table a derived carrier's strict session holds:
    /// a library whose manifest opts out is declined there rather than run,
    /// since an explicit `cargo test --doc` would test it regardless.
    pub(crate) fn rustdoc_dispositions(
        &self,
    ) -> BTreeMap<PathBuf, crate::test_runner::LibraryDoctest> {
        self.libraries.clone()
    }

    /// Whether this resolution's `cargo test` is obliged to run a rustdoc
    /// pass: some selected member has a doctested target. The lane's package
    /// operands are cargo's to read, so what they select is never judged by
    /// their spelling: a spec or a glob would then owe nothing, and doctests
    /// that never ran leave no trace a later step could find.
    pub(crate) fn obliges(&self, selection: &Selection) -> bool {
        self.members
            .selected(&selection.build_selection())
            .names()
            .iter()
            .any(|name| self.doctestable.contains(*name))
    }

    /// The resolutions of a lane that are obliged to present a rustdoc stream.
    pub(crate) fn obliged_resolutions(&self, attempt: &Attempt) -> Vec<Resolution> {
        attempt
            .runs()
            .iter()
            .filter(|run| self.obliges(&run.selection))
            .map(|run| Resolution::from_option(run.resolution.as_deref()))
            .collect()
    }
}

pub(crate) fn workspace_doc_facts(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
) -> Result<DocFacts, DevError> {
    let metadata = workspace_doc_metadata(console, project_root, env_refs)?;
    Ok(DocFacts::from_metadata(&metadata))
}

pub(crate) fn workspace_doc_metadata(
    console: &ConsoleSession,
    project_root: &Path,
    env_refs: &[(&str, &str)],
) -> Result<std::sync::Arc<crate::cargo::metadata::CargoMetadata>, DevError> {
    // The shared workspace snapshot, keyed on the lane's env, so preparing
    // several serial lanes under one env runs `cargo metadata` once.
    crate::cargo::metadata::load(
        console,
        project_root,
        crate::cargo::metadata::Query::workspace(),
        env_refs,
        current_phase(),
    )
}

/// The source and its derived carrier share the declared environment. For
/// workspace metadata, the lane adds only artifact paths and compiler flags.
pub(crate) fn sweep_doc_facts(
    console: &ConsoleSession,
    project_root: &Path,
    sweep: &PlannedSweep,
) -> Result<DocFacts, DevError> {
    let env_refs: Vec<_> = sweep
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    workspace_doc_facts(console, project_root, &env_refs)
}

#[cfg(test)]
mod doc_facts_tests {
    #![allow(clippy::unwrap_used)]

    use super::super::fixtures::{planned, selected};
    use super::*;
    use crate::check_cmd::LaneIdx;

    /// The doctest obligation comes from the selected targets' metadata. A
    /// library with `test = true, doctest = false` has a harness and no
    /// doctests - requiring a rustdoc stream there failed a healthy carrier;
    /// one with `test = false, doctest = true` has doctests and no harness -
    /// a carrier presenting no rustdoc stream there counted as completed.
    #[test]
    fn the_doctest_obligation_follows_cargo_metadata_not_harnesses() {
        let console = &crate::output::ConsoleSession::new();
        let lib = |name: &str, test: bool, doctest: bool| {
            serde_json::json!({
                "id": format!("path+file:///x/{name}#{name}@0.1.0"),
                "name": name,
                "targets": [{
                    "name": name, "kind": ["lib"], "crate_types": ["lib"],
                    "test": test, "doctest": doctest,
                }],
            })
        };
        let meta = serde_json::json!({
            "packages": [
                lib("harness_only", true, false),
                lib("doc_only", false, true),
                {
                    "id": "path+file:///x/cdy#cdy@0.1.0", "name": "cdy",
                    "targets": [{ "name": "cdy", "kind": ["cdylib"], "crate_types": ["cdylib"], "doctest": true }],
                },
            ],
            "workspace_members": [
                "path+file:///x/harness_only#harness_only@0.1.0",
                "path+file:///x/doc_only#doc_only@0.1.0",
                "path+file:///x/cdy#cdy@0.1.0",
            ],
            "workspace_default_members": ["path+file:///x/harness_only#harness_only@0.1.0"],
        });
        let meta: crate::cargo::metadata::CargoMetadata = serde_json::from_value(meta).unwrap();
        let facts = DocFacts::from_metadata(&meta);
        let only = |pkg: &str| Selection::Explicit(vec![pkg.into()]);
        assert!(
            !facts.obliges(&only("harness_only")),
            "a library harness without doctests obliges nothing"
        );
        assert!(
            facts.obliges(&only("doc_only")),
            "doctests without a library harness oblige a stream"
        );
        assert!(!facts.obliges(&only("cdy")), "rustdoc tests no cdylib");
        // The default selection is the default members; an exclusion list is
        // the whole workspace less it; an override replaces both.
        assert!(!facts.obliges(&Selection::Bare));
        assert!(facts.obliges(&Selection::WorkspaceExcluding(vec!["cdy".into()])));
        let narrowed = selected(
            console,
            &[planned(crate::profile::SweepDecl::default())],
            &["doc_only"],
        );
        assert!(facts.obliges(narrowed.attempt(LaneIdx::new(0)).unwrap().selection()));
    }

    /// Cargo runs `foo@0.1.0` and `fo*` as it runs `foo`, so they owe the same
    /// doctests, and an exclusion takes away what cargo excludes.
    #[test]
    fn a_spec_or_a_glob_owes_the_doctests_of_the_members_it_selects() {
        let facts = DocFacts::for_members(&[("foo", true), ("tool", false)]);
        for (operands, foo) in [
            (
                &["foo", "foo@0.1", "foo:0.1.0", "fo*", "file:///ws/foo#0.1.0"][..],
                true,
            ),
            (&["tool@0.1.0", "t*", "foo@9", "nope*"], false),
        ] {
            for operand in operands {
                let list = vec![(*operand).to_owned()];
                let selected = facts.obliges(&Selection::Explicit(list.clone()));
                assert_eq!(selected, foo, "{operand}");
                let left = facts.obliges(&Selection::WorkspaceExcluding(list));
                assert_eq!(left, !foo, "{operand}");
            }
        }
    }
}
