//! One metadata snapshot and the dependency graph indexed from it: package
//! lookups, the target projection and the walks over Normal edges.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};

use super::source::PackageSource;
use super::wire::{
    CargoPackage, CargoResolve, DependencyKind, NodeDep, PackageId, RawCargoMetadata, ResolveNode,
};
use crate::rustflags::{self, Platform};

/// Typed workspace, target, package, and resolve facts with an index built
/// once as JSON is deserialized.
///
/// Metadata format v1 reports paths as JSON strings. The projection retains
/// Cargo's text. Lossless OS paths need a representation in the wire format.
#[derive(Clone)]
pub(crate) struct CargoMetadata {
    pub(crate) packages: Vec<CargoPackage>,
    pub(crate) workspace_root: String,
    pub(crate) target_directory: String,
    /// Where cargo keeps intermediate artifacts, when it reports one apart
    /// from `target_directory` (`build.build-dir`).
    pub(crate) build_directory: Option<String>,
    pub(crate) workspace_members: Vec<PackageId>,
    pub(crate) workspace_default_members: Option<Vec<PackageId>>,
    /// Original JSON for engines such as guppy that consume Cargo's complete
    /// wire format. Core brokkr consumers use the typed fields above.
    pub(super) raw_json: Option<Arc<str>>,
    pub(super) resolve: Option<CargoResolve>,
    /// Parsed once for the resolving snapshot and shared by its projections.
    sources: Arc<HashMap<PackageId, PackageSource>>,
    graph: Graph,
}

impl<'de> Deserialize<'de> for CargoMetadata {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // The bounded `env` diagnostic also reads this projection and checks
        // its target directory separately. Live queries use `decode` to
        // validate paths and the requested graph mode before indexing.
        let mut raw = RawCargoMetadata::deserialize(deserializer)?;
        // This projection also accepts synthetic graphs with no source field.
        // Live metadata uses decode and checks for the missing field sentinel.
        for package in &mut raw.packages {
            if package.source.as_deref() == Some("") {
                package.source = None;
            }
        }
        Ok(Self::from_raw(raw))
    }
}

impl CargoMetadata {
    pub(super) fn from_raw(raw: RawCargoMetadata) -> Self {
        let resolve = raw.resolve.flatten();
        let graph = Graph::build(&raw.packages, &raw.workspace_members, resolve.as_ref());
        let sources = raw
            .packages
            .iter()
            .map(|package| {
                let source = PackageSource::parse(
                    package.source.as_deref(),
                    graph.members.contains(&package.id),
                );
                (package.id.clone(), source)
            })
            .collect();
        Self {
            packages: raw.packages,
            workspace_root: raw.workspace_root,
            target_directory: raw.target_directory,
            build_directory: raw.build_directory,
            workspace_members: raw.workspace_members,
            workspace_default_members: raw.workspace_default_members,
            raw_json: None,
            resolve,
            sources: Arc::new(sources),
            graph,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        packages: Vec<CargoPackage>,
        workspace_members: &[PackageId],
        resolve: &CargoResolve,
        workspace_root: String,
    ) -> Self {
        Self::from_raw(RawCargoMetadata {
            packages,
            workspace_root,
            target_directory: String::new(),
            build_directory: None,
            workspace_members: workspace_members.to_vec(),
            workspace_default_members: None,
            resolve: Some(Some(resolve.clone())),
        })
    }

    /// Project the resolved edges to a single target. This can filter the
    /// available edges, but Cargo's target-specific feature resolver can
    /// select a different set of edges before it writes metadata.
    /// Cargo can also emit every kind for a package pair where one kind
    /// matches. Filtering each kind keeps an inactive Normal edge out of
    /// the audit when a Dev or Build edge to the same package stays active.
    pub(crate) fn filtered_for_platform(
        &self,
        triple: Option<&str>,
        platform: Platform<'_>,
    ) -> (Self, Projection) {
        let mut projection = Projection {
            target: triple.map(str::to_owned),
            undecided_selectors: BTreeSet::new(),
        };
        let Some(resolve) = &self.resolve else {
            return (self.clone(), projection);
        };
        let mut selectors = HashMap::new();
        let mut reachable = HashSet::new();
        let mut queue: VecDeque<_> = self
            .workspace_members
            .iter()
            .filter(|&id| reachable.insert(id))
            .collect();
        let mut nodes = Vec::new();
        while let Some(id) = queue.pop_front() {
            let Some(&index) = self.graph.node_indexes.get(id) else {
                continue;
            };
            let node = &resolve.nodes[index];
            let mut deps = Vec::new();
            for dep in &node.deps {
                let dep_kinds: Vec<_> = dep
                    .dep_kinds
                    .iter()
                    .filter(|kind| {
                        let Some(selector) = kind.target() else {
                            return true;
                        };
                        *selectors
                            .entry(selector)
                            .or_insert_with(|| projection.retains(selector, triple, platform))
                    })
                    .cloned()
                    .collect();
                if dep_kinds.is_empty() {
                    // Kindless edges still have an identity in the original
                    // resolve. They supply no selector or kind to project.
                    continue;
                }
                if reachable.insert(&dep.pkg) {
                    queue.push_back(&dep.pkg);
                }
                deps.push(NodeDep {
                    pkg: dep.pkg.clone(),
                    dep_kinds,
                });
            }
            nodes.push(ResolveNode {
                id: id.clone(),
                deps,
            });
        }
        let packages = self
            .packages
            .iter()
            .filter(|package| reachable.contains(&package.id))
            .cloned()
            .collect::<Vec<_>>();
        let resolve = CargoResolve {
            root: resolve.root.clone(),
            nodes,
        };
        let graph = Graph::build(&packages, &self.workspace_members, Some(&resolve));
        (
            Self {
                packages,
                workspace_root: self.workspace_root.clone(),
                target_directory: self.target_directory.clone(),
                build_directory: self.build_directory.clone(),
                workspace_members: self.workspace_members.clone(),
                workspace_default_members: self.workspace_default_members.clone(),
                raw_json: None,
                resolve: Some(resolve),
                sources: Arc::clone(&self.sources),
                graph,
            },
            projection,
        )
    }

    pub(crate) fn raw_json(&self) -> Option<&str> {
        self.raw_json.as_deref()
    }

    pub(crate) fn workspace_member_name_map(&self) -> HashMap<String, String> {
        self.packages
            .iter()
            .filter(|package| self.is_member(&package.id))
            .map(|package| (package.id.to_string(), package.name.clone()))
            .collect()
    }

    pub(crate) fn members_are_all_default(&self) -> bool {
        let Some(defaults) = &self.workspace_default_members else {
            return false;
        };
        let members: HashSet<&PackageId> = self.workspace_members.iter().collect();
        let defaults: HashSet<&PackageId> = defaults.iter().collect();
        members == defaults
    }

    pub(crate) fn member_manifests(&self) -> HashMap<PathBuf, String> {
        self.packages
            .iter()
            .filter(|package| self.is_member(&package.id))
            .map(|package| {
                (
                    PathBuf::from(&package.manifest_path),
                    package.id.to_string(),
                )
            })
            .collect()
    }

    pub(crate) fn is_member(&self, id: &PackageId) -> bool {
        self.graph.members.contains(id)
    }

    pub(crate) fn package(&self, id: &PackageId) -> Option<&CargoPackage> {
        self.graph
            .package_indexes
            .get(id)
            .and_then(|&index| self.packages.get(index))
    }

    pub(crate) fn name(&self, id: &PackageId) -> Option<&str> {
        self.package(id).map(|package| package.name.as_str())
    }

    pub(crate) fn version(&self, id: &PackageId) -> Option<&str> {
        self.package(id).map(|package| package.version.as_str())
    }

    pub(crate) fn label(&self, id: &PackageId) -> String {
        match (self.name(id), self.version(id)) {
            (Some(name), Some(version)) => format!("{name} {version}"),
            _ => id.to_string(),
        }
    }

    /// The packages with a Normal edge to this one, empty when it has none.
    /// Live metadata has a node for every package it lists, so for a package
    /// of a resolving snapshot, empty is a fact about the graph. A `--no-deps`
    /// snapshot has no graph, and every package's answer is empty there.
    pub(crate) fn normal_parents(&self, id: &PackageId) -> &[PackageId] {
        self.graph
            .normal_parents
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The edges out of a package, one per dependency and kind, empty when it
    /// has none. An empty answer means what it does for
    /// [`Self::normal_parents`]. Edges Cargo lists without a kind are absent:
    /// [`Self::direct_dependency_ids`] has those.
    pub(crate) fn resolved_dependencies(&self, id: &PackageId) -> &[ResolvedDependency] {
        self.graph
            .resolved_dependencies
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Cargo's direct dependency identities, including edges without kind
    /// entries. Use these for identity checks that do not depend on kind.
    pub(crate) fn direct_dependency_ids(&self, id: &PackageId) -> impl Iterator<Item = &PackageId> {
        self.graph
            .node_indexes
            .get(id)
            .and_then(|&index| self.resolve.as_ref()?.nodes.get(index))
            .into_iter()
            .flat_map(|node| &node.deps)
            .map(|dep| &dep.pkg)
    }

    pub(crate) fn source(&self, id: &PackageId) -> Option<&PackageSource> {
        if !self.graph.package_indexes.contains_key(id) {
            return None;
        }
        self.sources.get(id)
    }

    /// Members and packages reachable from them using only Normal edges.
    pub(crate) fn normal_reachable_from_members(&self) -> HashSet<&PackageId> {
        let mut queue: VecDeque<_> = self.workspace_members.iter().collect();
        let mut reachable = HashSet::new();
        while let Some(id) = queue.pop_front() {
            if reachable.insert(id) {
                queue.extend(
                    self.resolved_dependencies(id)
                        .iter()
                        .filter(|dep| dep.kind.is_normal())
                        .map(|dep| &dep.package),
                );
            }
        }
        reachable
    }

    /// Workspace-direct anchors above a pin. A nonmember needs visiting
    /// only once because blame records the anchor rather than each route.
    pub(crate) fn normal_workspace_anchors(&self, target: &PackageId) -> BTreeSet<&PackageId> {
        let mut queue: VecDeque<_> = self.normal_parents(target).iter().collect();
        let mut visited = HashSet::from([target]);
        let mut anchors = BTreeSet::new();
        while let Some(id) = queue.pop_front() {
            if self.is_member(id) || !visited.insert(id) {
                continue;
            }
            for parent in self.normal_parents(id) {
                if self.is_member(parent) {
                    anchors.insert(id);
                } else {
                    queue.push_back(parent);
                }
            }
        }
        anchors
    }

    /// Visit all simple Normal paths, tail first, ending at the first member.
    /// Converging routes can produce exponentially many paths. Keep ancestry
    /// per route because focus promises every chain through a shared node.
    /// Only the active route and its parent iterators are held by the walk.
    pub(crate) fn visit_normal_paths_to_members<'a, E>(
        &'a self,
        target: &'a PackageId,
        reachable: &HashSet<&PackageId>,
        mut poll: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(&[&'a PackageId]) -> Result<(), E>,
    ) -> Result<(), E> {
        poll()?;
        if self.is_member(target) {
            return visit(&[target]);
        }
        let mut path = vec![target];
        let mut active = HashSet::from([target]);
        let mut parents = vec![self.normal_parents(target).iter()];
        while let Some(frame) = parents.last_mut() {
            poll()?;
            let Some(parent) = frame.next() else {
                parents.pop();
                if let Some(id) = path.pop() {
                    active.remove(id);
                }
                continue;
            };
            if !reachable.contains(parent) || active.contains(parent) {
                continue;
            }
            path.push(parent);
            if self.is_member(parent) {
                visit(&path)?;
                path.pop();
            } else {
                active.insert(parent);
                parents.push(self.normal_parents(parent).iter());
            }
        }
        Ok(())
    }
}

/// Indexed package identities, membership and reverse Normal-kind edges
/// for one Cargo metadata view.
#[derive(Clone)]
pub(crate) struct Graph {
    package_indexes: HashMap<PackageId, usize>,
    node_indexes: HashMap<PackageId, usize>,
    members: HashSet<PackageId>,
    normal_parents: HashMap<PackageId, Vec<PackageId>>,
    resolved_dependencies: HashMap<PackageId, Vec<ResolvedDependency>>,
}

#[derive(Clone)]
pub(crate) struct ResolvedDependency {
    pub(crate) package: PackageId,
    pub(crate) kind: DependencyKind,
}

impl Graph {
    fn build(
        packages: &[CargoPackage],
        members: &[PackageId],
        resolve: Option<&CargoResolve>,
    ) -> Self {
        let members: HashSet<PackageId> = members.iter().cloned().collect();
        let package_indexes: HashMap<PackageId, usize> = packages
            .iter()
            .enumerate()
            .map(|(index, package)| (package.id.clone(), index))
            .collect();
        let mut parents: HashMap<PackageId, BTreeSet<PackageId>> = HashMap::new();
        let mut edges: HashMap<PackageId, BTreeSet<(PackageId, DependencyKind)>> = HashMap::new();
        let mut node_indexes = HashMap::new();
        for (index, node) in resolve
            .into_iter()
            .flat_map(|resolve| &resolve.nodes)
            .enumerate()
        {
            node_indexes.insert(node.id.clone(), index);
            for dep in &node.deps {
                for dep_kind in &dep.dep_kinds {
                    let kind = dep_kind.kind();
                    edges
                        .entry(node.id.clone())
                        .or_default()
                        .insert((dep.pkg.clone(), kind));
                    if kind.is_normal() {
                        parents
                            .entry(dep.pkg.clone())
                            .or_default()
                            .insert(node.id.clone());
                    }
                }
            }
        }
        let normal_parents = parents
            .into_iter()
            .map(|(id, parents)| (id, parents.into_iter().collect()))
            .collect();
        let resolved_dependencies = edges
            .into_iter()
            .map(|(id, edges)| {
                (
                    id,
                    edges
                        .into_iter()
                        .map(|(package, kind)| ResolvedDependency { package, kind })
                        .collect(),
                )
            })
            .collect();

        Self {
            package_indexes,
            node_indexes,
            members,
            normal_parents,
            resolved_dependencies,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Projection {
    pub(crate) target: Option<String>,
    pub(crate) undecided_selectors: BTreeSet<String>,
}

impl Projection {
    fn retains(&mut self, selector: &str, triple: Option<&str>, platform: Platform<'_>) -> bool {
        if let Some(applies) = target_applies(selector, triple, platform) {
            return applies;
        }
        // Keep uncertain edges so the audit can show their potential paths.
        self.undecided_selectors.insert(selector.to_owned());
        true
    }
}

fn target_applies(selector: &str, triple: Option<&str>, platform: Platform<'_>) -> Option<bool> {
    if let Some(expression) = selector
        .strip_prefix("cfg(")
        .and_then(|value| value.strip_suffix(')'))
    {
        return rustflags::eval_cfg_on(expression, platform);
    }
    triple.map(|triple| selector == triple)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::collections::BTreeMap;
    use std::fs;

    use super::super::{Query, load_fresh};
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)] // one projection checked against every platform filter
    fn projection_matches_cargo_filter_platform() {
        let console = &crate::output::ConsoleSession::new();
        use crate::rustflags::EffectiveEnv;
        use crate::target_platform::TargetFacts;

        let _serial = crate::test_scratch::process_global_lock();
        let root = crate::test_scratch::cargo_fixture("metadata-platform-projection");
        // One workspace member with external path dependencies. Its default
        // feature enables a Linux-only optional dependency. The test_support
        // pair stays present on Windows through its unconditional Dev kind.
        let app_manifest = r#"
[workspace]

[features]
default = ["dep:linux_dep"]

[dev-dependencies]
test_support = { path = "../test_support" }

[target.'cfg(target_os = "linux")'.dependencies]
linux_dep = { path = "../linux_dep", optional = true }
test_support = { path = "../test_support" }

[target.x86_64-pc-windows-msvc.dependencies]
windows_dep = { path = "../windows_dep" }
"#;
        for (name, manifest) in [
            ("app", app_manifest),
            (
                "linux_dep",
                "[dependencies]\nleaf = { path = \"../leaf\" }\n",
            ),
            ("windows_dep", ""),
            ("leaf", ""),
            ("test_support", ""),
        ] {
            let dir = root.join(name);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\
                     edition = \"2024\"\n{manifest}"
                ),
            )
            .unwrap();
        }
        let app = root.join("app");
        let env = [
            ("CARGO_HOME", "cargo-home"),
            ("CARGO_NET_OFFLINE", "true"),
            ("CARGO_TARGET_DIR", "target"),
            ("CARGO_BUILD_BUILD_DIR", "target"),
        ];
        let all = load_fresh(console, &app, &Query::resolving(), &env, None).unwrap();
        assert_eq!(all.packages.len(), 5);

        let package_ids = |metadata: &CargoMetadata| {
            metadata
                .packages
                .iter()
                .map(|pkg| pkg.id.clone())
                .collect::<BTreeSet<_>>()
        };
        let effective_env = EffectiveEnv::new(&env);
        let files = rustflags::read_config_files_under(&app, effective_env).unwrap();
        let cases: [(&str, &[&str], &[&str]); 2] = [
            (
                "x86_64-unknown-linux-gnu",
                &["app", "leaf", "linux_dep", "test_support"],
                &["app", "leaf", "linux_dep", "test_support"],
            ),
            (
                "x86_64-pc-windows-msvc",
                &["app", "test_support", "windows_dep"],
                &["app", "windows_dep"],
            ),
        ];
        for (triple, expected_packages, expected_normal) in cases {
            let query = Query {
                platform: Some(triple.to_owned()),
                locked: true,
                ..Query::resolving()
            };
            let cargo = load_fresh(console, &app, &query, &env, None).unwrap();
            let facts = TargetFacts::query(console, &app, triple, effective_env, &files).unwrap();
            let (projected, report) =
                all.filtered_for_platform(Some(triple), Platform::Target(&facts));
            assert!(report.undecided_selectors.is_empty(), "{triple}");
            let cargo_names: BTreeSet<_> =
                cargo.packages.iter().map(|pkg| pkg.name.as_str()).collect();
            assert_eq!(
                cargo_names,
                expected_packages.iter().copied().collect::<BTreeSet<_>>(),
                "{triple}"
            );
            assert_eq!(package_ids(&projected), package_ids(&cargo), "{triple}");
            let mut cargo_edges = resolve_edges(&cargo);
            if triple == "x86_64-pc-windows-msvc" {
                // Cargo can keep the inactive Normal kind because the Dev
                // declaration keeps the pair. Only that exact kind can
                // differ from the audit projection.
                let package_id = |name: &str| {
                    &cargo
                        .packages
                        .iter()
                        .find(|pkg| pkg.name == name)
                        .unwrap()
                        .id
                };
                cargo_edges.get_mut(package_id("app")).unwrap().remove(&(
                    package_id("test_support"),
                    DependencyKind::Normal,
                    Some("cfg(target_os = \"linux\")"),
                ));
            }
            assert_eq!(resolve_edges(&projected), cargo_edges, "{triple}");
            let reachable = projected.normal_reachable_from_members();
            let normal_names: BTreeSet<_> = projected
                .packages
                .iter()
                .filter(|pkg| reachable.contains(&pkg.id))
                .map(|pkg| pkg.name.as_str())
                .collect();
            assert_eq!(
                normal_names,
                expected_normal.iter().copied().collect::<BTreeSet<_>>(),
                "{triple}"
            );
        }
    }

    type ResolveEdge<'a> = (&'a PackageId, DependencyKind, Option<&'a str>);

    fn resolve_edges(metadata: &CargoMetadata) -> BTreeMap<&PackageId, BTreeSet<ResolveEdge<'_>>> {
        metadata
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .map(|node| {
                let edges = node.deps.iter().flat_map(|dep| {
                    dep.dep_kinds
                        .iter()
                        .map(move |kind| (&dep.pkg, kind.kind(), kind.target()))
                });
                (&node.id, edges.collect())
            })
            .collect()
    }

    #[test]
    fn metadata_deserialization_builds_one_typed_graph() {
        let json = serde_json::json!({
            "packages": [
                { "name": "app", "id": "member" },
                { "name": "transitive", "id": "transitive" },
                { "name": "leaf", "id": "leaf" },
                { "name": "dev-only", "id": "dev-only" },
                { "name": "registry-crate", "id": "registry", "source": "registry+https://example.com/index" },
                { "name": "git-crate", "id": "git", "source": "git+https://example.com/repo#abc" },
                { "name": "path-crate", "id": "path" }
            ],
            "workspace_members": ["member"],
            "resolve": {
                "nodes": [
                    { "id": "transitive", "deps": [
                        { "pkg": "leaf", "dep_kinds": [{ "kind": null }] }
                    ] },
                    { "id": "member", "deps": [
                        { "pkg": "transitive", "dep_kinds": [{ "kind": null }] },
                        { "pkg": "dev-only", "dep_kinds": [{ "kind": "dev" }] }
                    ] }
                ]
            },
            "workspace_root": "/workspace"
        });
        let metadata: CargoMetadata = serde_json::from_value(json).unwrap();

        assert!(metadata.is_member(&PackageId::from("member")));
        assert_eq!(
            metadata.normal_parents(&PackageId::from("leaf")),
            &[PackageId::from("transitive")]
        );
        assert!(
            metadata
                .normal_parents(&PackageId::from("dev-only"))
                .is_empty()
        );
        assert_eq!(
            metadata.source(&PackageId::from("member")),
            Some(&PackageSource::Member)
        );
        assert_eq!(
            metadata.source(&PackageId::from("registry")),
            Some(&PackageSource::Registry("https://example.com/index".into()))
        );
        assert!(matches!(
            metadata.source(&PackageId::from("git")),
            Some(PackageSource::Git(_))
        ));
        assert_eq!(
            metadata.source(&PackageId::from("path")),
            Some(&PackageSource::Path)
        );
        let mut paths = Vec::new();
        metadata
            .visit_normal_paths_to_members(
                &PackageId::from("leaf"),
                &metadata.normal_reachable_from_members(),
                || Ok::<(), ()>(()),
                |path| {
                    paths.push(path.iter().map(|&id| id.clone()).collect::<Vec<_>>());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            paths,
            vec![vec![
                PackageId::from("leaf"),
                PackageId::from("transitive"),
                PackageId::from("member"),
            ]]
        );
    }

    // Order must not matter: Cargo promises the same package IDs in both
    // lists, not the same sequence.
    #[test]
    fn whole_workspace_is_recognized_regardless_of_order() {
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [],
            "workspace_members": ["id-a", "id-b"],
            "workspace_default_members": ["id-b", "id-a"]
        }))
        .unwrap();
        assert!(metadata.members_are_all_default());
    }

    // A default-members subset means bare cargo selection builds less than
    // the workspace.
    #[test]
    fn a_default_members_subset_is_not_the_whole_workspace() {
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [],
            "workspace_members": ["id-a", "id-b"],
            "workspace_default_members": ["id-a"]
        }))
        .unwrap();
        assert!(!metadata.members_are_all_default());
    }

    // Older Cargo omits this field; selection remains conservative.
    #[test]
    fn missing_default_members_is_not_the_whole_workspace() {
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": [],
            "workspace_members": ["id-a"]
        }))
        .unwrap();
        assert!(!metadata.members_are_all_default());
    }
}
