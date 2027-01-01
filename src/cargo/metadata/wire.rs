//! Cargo's metadata JSON: the subset brokkr reads, and the checks a live
//! query's answer passes before anything is indexed from it.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};

use super::Query;
use super::graph::CargoMetadata;
use crate::error::DevError;

pub(super) fn decode(
    stdout: &[u8],
    query: &Query,
    invocation: &str,
) -> Result<CargoMetadata, DevError> {
    let json = std::str::from_utf8(stdout).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} returned non-UTF-8 JSON: {error}"))
    })?;
    let raw: RawCargoMetadata = serde_json::from_str(json).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} returned invalid JSON: {error}"))
    })?;
    raw.validate(query).map_err(|error| {
        DevError::ContractViolation(format!("{invocation} returned invalid metadata: {error}"))
    })?;
    let mut metadata = CargoMetadata::from_raw(raw);
    metadata.raw_json = Some(Arc::from(json));
    Ok(metadata)
}

/// Cargo's opaque package identity. Names and versions are not unique in a
/// resolved graph, so phase code keys graph operations by this type.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub(crate) struct PackageId(String);

impl From<&str> for PackageId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for PackageId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for PackageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Cargo dependency kind shared by metadata edges, declared dependencies,
/// manifest tables, and dependency-rule diagnostics.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DependencyKind {
    Normal,
    Dev,
    Build,
    // Cargo may report a kind outside this policy enum. Config accepts
    // only the kinds from parse_config, and the snapshot keeps the wire JSON.
    Unknown,
}

impl DependencyKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Dev => "dev",
            Self::Build => "build",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn from_metadata(value: Option<&str>) -> Self {
        value.map_or(Self::Normal, |kind| {
            Self::parse_config(kind).unwrap_or(Self::Unknown)
        })
    }

    pub(crate) fn parse_config(value: &str) -> Option<Self> {
        [Self::Normal, Self::Dev, Self::Build]
            .into_iter()
            .find(|kind| kind.as_str() == value)
    }

    pub(crate) fn is_normal(self) -> bool {
        self == Self::Normal
    }
}

fn deserialize_cargo_kind<'de, D>(deserializer: D) -> Result<DependencyKind, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(DependencyKind::from_metadata(value.as_deref()))
}

fn unknown_kind() -> DependencyKind {
    DependencyKind::Unknown
}

/// Track whether Cargo sent a nullable field. Serde otherwise maps both an
/// omitted field and an explicit JSON null to None.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
pub(super) struct RawCargoMetadata {
    pub(super) packages: Vec<CargoPackage>,
    pub(super) workspace_members: Vec<PackageId>,
    #[serde(default)]
    pub(super) workspace_default_members: Option<Vec<PackageId>>,
    /// Cargo writes null under `--no-deps`.
    #[serde(default, deserialize_with = "present")]
    pub(super) resolve: Option<Option<CargoResolve>>,
    #[serde(default)]
    pub(super) workspace_root: String,
    #[serde(default)]
    pub(super) target_directory: String,
    #[serde(default)]
    pub(super) build_directory: Option<String>,
}

impl RawCargoMetadata {
    fn validate(&self, query: &Query) -> Result<(), String> {
        validate_path("workspace_root", Path::new(&self.workspace_root))?;
        validate_path("target_directory", Path::new(&self.target_directory))?;
        if let Some(path) = &self.build_directory {
            validate_path("build_directory", Path::new(path))?;
        }

        let mut packages = HashSet::new();
        for package in &self.packages {
            if package.id.0.is_empty() || !packages.insert(&package.id) {
                return Err(format!("empty or duplicate package ID {:?}", package.id.0));
            }
            if package.source.as_deref() == Some("") {
                return Err(format!(
                    "package {} has missing or empty source",
                    package.id
                ));
            }
            if package.version.is_empty() {
                return Err(format!(
                    "package {} has missing or empty version",
                    package.id
                ));
            }
            validate_path("manifest_path", Path::new(&package.manifest_path))
                .map_err(|error| format!("package {}: {error}", package.id))?;
            for target in &package.targets {
                validate_path("src_path", Path::new(&target.src_path)).map_err(|error| {
                    format!(
                        "target {:?} of package {}: {error}",
                        target.name, package.id
                    )
                })?;
            }
            for dep in &package.dependencies {
                if dep.req.is_empty() {
                    return Err(format!(
                        "dependency {:?} of package {} has missing or empty req",
                        dep.name, package.id
                    ));
                }
                if let Some(path) = &dep.path {
                    validate_path("dependency path", path).map_err(|error| {
                        format!(
                            "dependency {:?} of package {}: {error}",
                            dep.name, package.id
                        )
                    })?;
                }
            }
        }
        let members: HashSet<_> = self.workspace_members.iter().collect();
        for id in &self.workspace_members {
            if !packages.contains(id) {
                return Err(format!("workspace member {id} has no package"));
            }
        }
        if let Some(defaults) = &self.workspace_default_members {
            for id in defaults {
                if !members.contains(id) {
                    return Err(format!("default member {id} is outside the workspace"));
                }
            }
        }

        match (&self.resolve, query.no_deps) {
            (None, _) => Err("missing resolve field".into()),
            (Some(None), true) => Ok(()),
            (Some(Some(_)), true) => Err("--no-deps query returned a resolve graph".into()),
            (Some(None), false) => Err("resolving query returned no resolve graph".into()),
            (Some(Some(resolve)), false) => resolve.validate(&packages, &self.workspace_members),
        }
    }
}

fn validate_path(field: &str, path: &Path) -> Result<(), String> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(format!("{field} must be an absolute path, got {path:?}"))
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct CargoPackage {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) version: String,
    pub(crate) id: PackageId,
    #[serde(default = "missing_source")]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) manifest_path: String,
    #[serde(default)]
    pub(crate) links: Option<String>,
    #[serde(default)]
    pub(crate) publish: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) dependencies: Vec<PackageDep>,
    #[serde(default)]
    pub(crate) targets: Vec<CargoTarget>,
    #[serde(default)]
    pub(crate) features: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) authors: Vec<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) homepage: Option<String>,
    #[serde(default)]
    pub(crate) license: Option<String>,
    #[serde(default)]
    pub(crate) license_file: Option<String>,
    #[serde(default)]
    pub(crate) repository: Option<String>,
    #[serde(default)]
    pub(crate) rust_version: Option<String>,
}

impl CargoPackage {
    /// The library an explicit `cargo test --doc` tests, if the package has
    /// one: cargo refuses `--doc` where no selected package does.
    ///
    /// Read from `kind`, which for a library lists its crate types. An example
    /// can have a library crate type too, but its kind is `example`. The
    /// target's `doctest` flag is not consulted, since an explicit `--doc`
    /// tests the library whatever it says.
    pub(crate) fn doctestable_library(&self) -> Option<&CargoTarget> {
        self.targets.iter().find(|target| {
            target
                .kind
                .iter()
                .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "proc-macro"))
        })
    }
}

// Cargo's non-null source IDs are nonempty. Keep an omitted field separate
// from the null it writes for local packages without widening CargoPackage.
fn missing_source() -> Option<String> {
    Some(String::new())
}

#[derive(Clone, Deserialize)]
pub(crate) struct CargoTarget {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) kind: Vec<String>,
    /// The target's root source file (absolute).
    #[serde(default)]
    pub(crate) src_path: String,
    /// The target's `required-features`: cargo skips building (and
    /// installing) it unless every one is enabled.
    #[serde(default, rename = "required-features")]
    pub(crate) required_features: Vec<String>,
    #[serde(default)]
    pub(crate) crate_types: Vec<String>,
    #[serde(default)]
    pub(crate) doctest: Option<bool>,
}

/// One entry of `packages[].dependencies`.
#[derive(Clone, Deserialize)]
pub(crate) struct PackageDep {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) rename: Option<String>,
    // The shared policy enum is used for config and manifest rules. A
    // declared kind outside that enum is still available in the wire JSON.
    // Cargo writes null for Normal. Missing data does not establish a kind.
    #[serde(default = "unknown_kind", deserialize_with = "deserialize_cargo_kind")]
    pub(crate) kind: DependencyKind,
    #[serde(default)]
    pub(crate) target: Option<String>,
    #[serde(default)]
    pub(crate) optional: bool,
    #[serde(default)]
    pub(crate) features: Vec<String>,
    /// Absolute directory of a local path dependency.
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
    /// Cargo uses `*` for both an implicit and an explicit wildcard.
    #[serde(default)]
    pub(crate) req: String,
}

impl PackageDep {
    pub(crate) fn unknown_kind_error(&self, from: &str, operation: &str) -> DevError {
        DevError::ContractViolation(format!(
            "cargo metadata returned an unrecognized dependency kind for {from} -> {} while {operation}",
            self.name,
        ))
    }
}

#[derive(Clone, Deserialize, Default)]
pub(crate) struct CargoResolve {
    #[serde(default)]
    pub(crate) root: Option<PackageId>,
    pub(crate) nodes: Vec<ResolveNode>,
}

impl CargoResolve {
    fn validate(
        &self,
        packages: &HashSet<&PackageId>,
        members: &[PackageId],
    ) -> Result<(), String> {
        let mut nodes = HashSet::new();
        for node in &self.nodes {
            if !packages.contains(&node.id) {
                return Err(format!("resolve node {} has no package", node.id));
            }
            if !nodes.insert(&node.id) {
                return Err(format!("duplicate resolve node {}", node.id));
            }
        }
        // Cargo lists exactly the packages its graph has nodes for. The graph
        // lookups answer "no edges" for a package without a node, so refuse
        // one here, where the answer can still be told from a real leaf.
        if let Some(id) = packages.difference(&nodes).min() {
            return Err(format!("package {id} has no resolve node"));
        }
        if let Some(root) = &self.root
            && !nodes.contains(root)
        {
            return Err(format!("resolve root {root} has no node"));
        }
        for member in members {
            if !nodes.contains(member) {
                return Err(format!("workspace member {member} has no resolve node"));
            }
        }
        for node in &self.nodes {
            for dep in &node.deps {
                if !nodes.contains(&dep.pkg) {
                    return Err(format!(
                        "resolve edge {} -> {} has no target node",
                        node.id, dep.pkg
                    ));
                }
                for kind in &dep.dep_kinds {
                    if kind.kind.is_none() || kind.target.is_none() {
                        return Err(format!(
                            "resolve edge {} -> {} is missing a kind or target field",
                            node.id, dep.pkg
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct ResolveNode {
    pub(crate) id: PackageId,
    pub(crate) deps: Vec<NodeDep>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct NodeDep {
    pub(crate) pkg: PackageId,
    // Cargo can emit an empty array for an artifact dependency. Require the
    // array itself, and infer no kind when it is empty.
    pub(crate) dep_kinds: Vec<DepKind>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct DepKind {
    // Keep new Cargo kinds in the resolve even when graph policy treats all
    // of them alike. A filtered snapshot drops the original wire JSON.
    #[serde(default, deserialize_with = "present")]
    kind: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    target: Option<Option<String>>,
}

impl DepKind {
    pub(super) fn kind(&self) -> DependencyKind {
        // Live decode requires the field. Synthetic graphs can omit it
        // when constructing a Normal edge.
        DependencyKind::from_metadata(self.kind.as_ref().and_then(Option::as_deref))
    }

    pub(super) fn target(&self) -> Option<&str> {
        self.target.as_ref().and_then(Option::as_deref)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::rustflags::Platform;

    const INVOCATION: &str = "cargo metadata --format-version 1 in /workspace";

    fn resolving_document() -> serde_json::Value {
        serde_json::json!({
            "workspace_root": "/workspace",
            "target_directory": "/workspace/target",
            "workspace_members": ["app"],
            "workspace_default_members": ["app"],
            "packages": [
                {
                    "id": "app", "name": "app", "version": "0.1.0", "source": null,
                    "manifest_path": "/workspace/Cargo.toml",
                    "targets": [{ "name": "app", "src_path": "/workspace/src/lib.rs" }],
                    "dependencies": [{ "name": "dep", "kind": "future-dep", "req": "*" }]
                },
                {
                    "id": "dep", "name": "dep", "version": "0.1.0",
                    "manifest_path": "/dep/Cargo.toml",
                    "source": "future+https://example.invalid/dep"
                }
            ],
            "resolve": { "root": "app", "nodes": [
                { "id": "app", "deps": [
                    { "pkg": "dep", "dep_kinds": [{ "kind": "future-dep", "target": null }] }
                ] },
                { "id": "dep", "deps": [] }
            ] }
        })
    }

    #[test]
    fn live_decode_requires_usable_paths_and_graph_references() {
        for (pointer, value, diagnostic) in [
            ("/workspace_root", "", "workspace_root"),
            ("/target_directory", "relative", "target_directory"),
            ("/packages/0/manifest_path", "", "manifest_path"),
            ("/packages/0/targets/0/src_path", "", "src_path"),
            ("/workspace_members/0", "missing", "has no package"),
            (
                "/workspace_default_members/0",
                "dep",
                "is outside the workspace",
            ),
            ("/resolve/root", "missing", "has no node"),
            ("/resolve/nodes/1/id", "missing", "has no package"),
            (
                "/resolve/nodes/0/deps/0/pkg",
                "missing",
                "has no target node",
            ),
        ] {
            let mut document = resolving_document();
            *document.pointer_mut(pointer).unwrap() = value.into();
            let error = decode(
                document.to_string().as_bytes(),
                &Query::resolving(),
                INVOCATION,
            )
            .err()
            .unwrap()
            .to_string();
            assert!(
                error.contains(INVOCATION) && error.contains(diagnostic),
                "{error}"
            );
        }

        let mut document = resolving_document();
        document["resolve"]["nodes"] = serde_json::json!([{ "id": "app", "deps": [] }]);
        let error = decode(
            document.to_string().as_bytes(),
            &Query::resolving(),
            INVOCATION,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("package dep has no resolve node"), "{error}");

        let mut document = resolving_document();
        let removed = document.as_object_mut().unwrap().remove("target_directory");
        assert!(removed.is_some());
        let error = decode(
            document.to_string().as_bytes(),
            &Query::resolving(),
            INVOCATION,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("target_directory"), "{error}");

        let error = decode(b"not JSON", &Query::resolving(), INVOCATION)
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains(INVOCATION) && error.contains("invalid JSON"),
            "{error}"
        );
    }

    #[test]
    fn query_mode_distinguishes_workspace_facts_from_a_resolve() {
        let mut document = resolving_document();
        assert!(
            decode(
                document.to_string().as_bytes(),
                &Query::workspace(),
                INVOCATION
            )
            .is_err()
        );
        document["resolve"] = serde_json::Value::Null;
        let json = document.to_string();
        let workspace = decode(json.as_bytes(), &Query::workspace(), INVOCATION).unwrap();
        assert!(workspace.resolve.is_none());
        let error = decode(json.as_bytes(), &Query::resolving(), INVOCATION)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("no resolve graph"), "{error}");

        document["resolve"] = serde_json::json!({ "root": "app" });
        let error = decode(
            document.to_string().as_bytes(),
            &Query::resolving(),
            INVOCATION,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("missing field `nodes`"), "{error}");
    }

    #[test]
    fn wire_kinds_and_sources_survive_policy_classification() {
        let document = resolving_document().to_string();
        let metadata = decode(document.as_bytes(), &Query::resolving(), INVOCATION).unwrap();
        assert_eq!(metadata.raw_json(), Some(document.as_str()));
        assert_eq!(
            metadata.packages[0].dependencies[0].kind,
            DependencyKind::Unknown
        );
        assert_eq!(DependencyKind::parse_config("future-dep"), None);
        for kind in [
            DependencyKind::Normal,
            DependencyKind::Dev,
            DependencyKind::Build,
        ] {
            assert_eq!(DependencyKind::parse_config(kind.as_str()), Some(kind));
            assert_eq!(DependencyKind::from_metadata(Some(kind.as_str())), kind);
        }

        let triple = "x86_64-unknown-linux-gnu";
        let (platform, _) =
            metadata.filtered_for_platform(Some(triple), Platform::Unknown(Some(triple)));
        let resolve = platform.resolve.unwrap();
        let kind = &resolve.nodes[0].deps[0].dep_kinds[0];
        assert_eq!(
            kind.kind.as_ref().and_then(Option::as_deref),
            Some("future-dep")
        );
        assert_eq!(kind.kind(), DependencyKind::Unknown);
        assert_eq!(
            platform.packages[1].source.as_deref(),
            Some("future+https://example.invalid/dep")
        );
    }

    #[test]
    fn a_dependency_without_kind_entries_still_has_an_identity() {
        let mut document = resolving_document();
        document["resolve"]["nodes"][0]["deps"][0]["dep_kinds"] = serde_json::json!([]);
        let json = document.to_string();
        let metadata = decode(json.as_bytes(), &Query::resolving(), INVOCATION).unwrap();
        let app = PackageId::from("app");
        assert_eq!(
            metadata.direct_dependency_ids(&app).next(),
            Some(&PackageId::from("dep"))
        );
        assert!(metadata.resolved_dependencies(&app).is_empty());
    }
}
