//! `duplicate_version` phase.
//!
//! Finds crate names with >=2 resolved versions in `cargo metadata` and
//! reports direct Normal-kind parents plus workspace routes that can be
//! changed to influence each pin. The indexed metadata graph owns package
//! identity, membership, and Normal-kind reachability.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::Serialize;

use super::{CargoMetadata, CargoPackage, PackageId};

#[derive(Serialize)]
pub(super) struct DuplicateVersionEvent {
    #[serde(rename = "crate")]
    pub(super) krate: String,
    pub(super) pins: Vec<VersionPin>,
}

#[derive(Serialize)]
pub(super) struct VersionPin {
    pub(super) version: String,
    /// Direct Normal-kind parents. `direct` identifies workspace members;
    /// `version` is absent for those members, so consumers do not need to
    /// parse the prose used by the text renderer.
    pub(super) picked_by: Vec<Picker>,
    /// Workspace-direct dep names that lead to this pin through a transitive
    /// immediate parent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) via_workspace: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Picker {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) version: Option<String>,
    pub(super) direct: bool,
}

impl Picker {
    pub(super) fn label(&self) -> String {
        if self.direct {
            format!("{} (direct)", self.name)
        } else if let Some(version) = &self.version {
            format!("{} {version}", self.name)
        } else {
            self.name.clone()
        }
    }
}

pub fn run(metadata: &CargoMetadata) -> Vec<DuplicateVersionEvent> {
    let reachable = metadata.normal_reachable_from_members();
    let mut by_name: BTreeMap<&str, BTreeMap<&str, Vec<&CargoPackage>>> = BTreeMap::new();
    for pkg in &metadata.packages {
        if reachable.contains(&pkg.id) {
            by_name
                .entry(&pkg.name)
                .or_default()
                .entry(&pkg.version)
                .or_default()
                .push(pkg);
        }
    }

    let mut events = Vec::new();
    for (name, versions) in by_name {
        if versions.len() < 2 {
            continue;
        }
        let pins = versions
            .into_iter()
            .map(|(version, packages)| {
                let (picked_by, via_workspace) = blame_routes(metadata, &packages, &reachable);
                VersionPin {
                    version: version.to_owned(),
                    picked_by,
                    via_workspace,
                }
            })
            .collect();
        events.push(DuplicateVersionEvent {
            krate: name.to_owned(),
            pins,
        });
    }
    events
}

/// One reverse step over Normal-kind edges, sorted and deduplicated by the
/// typed fields that the JSON event exposes.
fn blame_routes(
    metadata: &CargoMetadata,
    packages: &[&CargoPackage],
    reachable: &HashSet<&PackageId>,
) -> (Vec<Picker>, Vec<String>) {
    let mut anchors = BTreeSet::new();
    let mut blame: BTreeMap<(String, Option<String>, bool), Picker> = BTreeMap::new();
    for parent in packages
        .iter()
        .flat_map(|pkg| metadata.normal_parents(&pkg.id))
        .filter(|parent| reachable.contains(*parent))
    {
        let direct = metadata.is_member(parent);
        // Start above this picker so a direct selection of the picker
        // itself adds no label. Other routes can still have an anchor.
        if !direct {
            for anchor in metadata.normal_workspace_anchors(parent) {
                if let Some(name) = metadata.name(anchor) {
                    anchors.insert(name.to_owned());
                }
            }
        }
        let name = metadata
            .name(parent)
            .map(str::to_owned)
            .unwrap_or_else(|| parent.to_string());
        let version = (!direct)
            .then(|| metadata.version(parent).map(str::to_owned))
            .flatten();
        blame
            .entry((name.clone(), version.clone(), direct))
            .or_insert(Picker {
                name,
                version,
                direct,
            });
    }
    (blame.into_values().collect(), anchors.into_iter().collect())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn anchors_survive_picker_label_collisions() {
        for version in ["2.0.0", "1.0.0"] {
            let metadata = serde_json::from_value(serde_json::json!({
                "packages": [
                    {"id": "app", "name": "app", "version": "1"},
                    {"id": "reg", "name": "bridge", "version": version, "source": "registry+x"},
                    {"id": "git", "name": "bridge", "version": "1.0.0", "source": "git+y"},
                    {"id": "helper", "name": "helper", "version": "1"},
                    {"id": "other", "name": "other", "version": "1"},
                    {"id": "one", "name": "leaf", "version": "1"},
                    {"id": "two", "name": "leaf", "version": "2"}
                ],
                "workspace_members": ["app"],
                "resolve": {"nodes": [
                    {"id": "app", "deps": [
                        {"pkg": "reg", "dep_kinds": [{}]},
                        {"pkg": "other", "dep_kinds": [{}]},
                        {"pkg": "two", "dep_kinds": [{}]}
                    ]},
                    {"id": "reg", "deps": [{"pkg": "helper", "dep_kinds": [{}]}]},
                    {"id": "helper", "deps": [{"pkg": "one", "dep_kinds": [{}]}]},
                    {"id": "other", "deps": [{"pkg": "git", "dep_kinds": [{}]}]},
                    {"id": "git", "deps": [{"pkg": "one", "dep_kinds": [{}]}]}
                ]}
            }))
            .unwrap();
            let events = run(&metadata);
            let leaf = events.iter().find(|event| event.krate == "leaf").unwrap();
            assert_eq!(leaf.pins[0].via_workspace, ["bridge", "other"]);
            assert_eq!(leaf.pins[0].picked_by.len(), 2);
            assert!(leaf.pins[1].via_workspace.is_empty());
        }
    }

    #[test]
    fn only_distinct_normal_reachable_versions_count() {
        let metadata = |include_normal_v2: bool| {
            let mut deps = vec![
                serde_json::json!({"pkg": "v1-registry", "dep_kinds": [{}]}),
                serde_json::json!({"pkg": "v1-git", "dep_kinds": [{}]}),
                serde_json::json!({"pkg": "dev", "dep_kinds": [{"kind": "dev"}]}),
                serde_json::json!({"pkg": "build", "dep_kinds": [{"kind": "build"}]}),
            ];
            if include_normal_v2 {
                deps.push(serde_json::json!({"pkg": "v2", "dep_kinds": [{}]}));
            }
            serde_json::from_value(serde_json::json!({
                "packages": [
                    {"id": "member", "name": "member", "version": "1.0.0"},
                    {"id": "v1-registry", "name": "sample", "version": "1.0.0",
                     "source": "registry+https://example.invalid/index"},
                    {"id": "v1-git", "name": "sample", "version": "1.0.0",
                     "source": "git+https://example.invalid/sample"},
                    {"id": "v2", "name": "sample", "version": "2.0.0"},
                    {"id": "v3", "name": "sample", "version": "3.0.0"},
                    {"id": "dev", "name": "dev", "version": "1.0.0"},
                    {"id": "build", "name": "sample", "version": "4.0.0"}
                ],
                "workspace_members": ["member"],
                "resolve": {"nodes": [
                    {"id": "member", "deps": deps},
                    {"id": "dev", "deps": [
                        {"pkg": "v3", "dep_kinds": [{}]},
                        {"pkg": "v1-registry", "dep_kinds": [{}]}
                    ]}
                ]}
            }))
            .unwrap()
        };

        assert!(run(&metadata(false)).is_empty());
        let events = run(&metadata(true));
        assert_eq!(events.len(), 1);
        let pins = &events[0].pins;
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].version, "1.0.0");
        assert_eq!(pins[1].version, "2.0.0");
        assert_eq!(pins[0].picked_by.len(), 1);
        assert_eq!(pins[0].picked_by[0].name, "member");
    }
}
