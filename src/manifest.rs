//! `[manifest]` phase: native structural `Cargo.toml` conventions for
//! `brokkr check`. Each manifest is parsed with `toml_edit`, which preserves
//! the ordering and the whitespace/comment *decorations* around keys - so a
//! check can reason about blank-line dependency groups and key order that a
//! value-only parse (`toml`) throws away.
//!
//! The config is a set of named toggles, not a rule DSL. The phase is inert
//! unless a project opts a check in.
//!
//! `ManifestDeps` is the shared `toml_edit` walker over package, target and
//! workspace dependency tables. Worktree placement also reads the root's
//! source overrides through `dependency_paths`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::config::{AdapterGroup, ManifestConfig, VersionAlign};
use crate::deps::DependencyKind;
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::globs;

/// One structural convention violation in a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestViolation {
    pub file: PathBuf,
    /// Stable kebab-case check id, e.g. `sort-dependencies`.
    pub rule: &'static str,
    pub message: String,
}

/// Result counters for one manifest scan, used by the convention status line.
pub(crate) struct ManifestScan {
    pub violations: Vec<ManifestViolation>,
    pub files: usize,
}

/// `file:line-less: [rule] message` - manifests are reported at file scope.
pub fn format_one(v: &ManifestViolation) -> String {
    format!(
        "{}: [{}] {}",
        crate::output::path(&v.file),
        v.rule,
        v.message
    )
}

/// Cargo dependency table spellings and their shared kind. The underscore
/// aliases are accepted by Cargo's manifest parser as well as the hyphenated
/// forms. `ManifestDeps` applies these only in package, target, and workspace
/// dependency locations, never in arbitrary metadata tables.
const DEPENDENCY_TABLES: &[(&str, DependencyKind)] = &[
    ("dependencies", DependencyKind::Normal),
    ("dev-dependencies", DependencyKind::Dev),
    ("dev_dependencies", DependencyKind::Dev),
    ("build-dependencies", DependencyKind::Build),
    ("build_dependencies", DependencyKind::Build),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ManifestDependencyScope {
    Package,
    Workspace,
}

/// One dependency table, by its dotted path (`target.cfg(unix).build-dependencies`
/// carries the target and the kind in its spelling).
pub(crate) struct ManifestDepTable<'a> {
    pub(crate) table_path: String,
    pub(crate) scope: ManifestDependencyScope,
    table: &'a dyn TableLike,
}

pub(crate) struct ManifestDep<'a> {
    pub(crate) scope: ManifestDependencyScope,
    pub(crate) key: &'a str,
    pub(crate) real_name: String,
    pub(crate) spec: &'a Item,
}

/// The one Cargo-manifest dependency walker used by structural checks and the
/// workspace-inheritance audit. It follows only actual Cargo locations:
/// package dependency tables, each `target.<cfg>` dependency table, and the
/// declaration table at `workspace.dependencies`.
pub(crate) struct ManifestDeps<'a> {
    tables: Vec<ManifestDepTable<'a>>,
    workspace_dependencies: Option<&'a dyn TableLike>,
}

impl<'a> ManifestDeps<'a> {
    pub(crate) fn new(doc: &'a DocumentMut) -> Self {
        Self::with_workspace(doc, Self::workspace_table(doc.as_table()))
    }

    fn with_workspace(
        doc: &'a DocumentMut,
        workspace_dependencies: Option<&'a dyn TableLike>,
    ) -> Self {
        let root = doc.as_table();
        let mut tables = Vec::new();

        for (name, item) in root {
            if dependency_table_kind(name).is_some() {
                if let Some(table) = item.as_table_like() {
                    tables.push(ManifestDepTable {
                        table_path: name.to_owned(),
                        scope: ManifestDependencyScope::Package,
                        table,
                    });
                }
            } else if name == "target" {
                let Some(targets) = item.as_table_like() else {
                    continue;
                };
                for (target_cfg, target_item) in targets.iter() {
                    let Some(target_table) = target_item.as_table_like() else {
                        continue;
                    };
                    for (dependency_table, dependency_item) in target_table.iter() {
                        if dependency_table_kind(dependency_table).is_none() {
                            continue;
                        }
                        let Some(table) = dependency_item.as_table_like() else {
                            continue;
                        };
                        tables.push(ManifestDepTable {
                            table_path: format!("target.{target_cfg}.{dependency_table}"),
                            scope: ManifestDependencyScope::Package,
                            table,
                        });
                    }
                }
            } else if name == "workspace"
                && let Some(table) = Self::workspace_table(root)
            {
                tables.push(ManifestDepTable {
                    table_path: "workspace.dependencies".to_owned(),
                    // Workspace declarations can be inherited as normal,
                    // dev, or build dependencies; the member table supplies
                    // that kind, so the declaration itself is untyped.
                    scope: ManifestDependencyScope::Workspace,
                    table,
                });
            }
        }

        Self {
            tables,
            workspace_dependencies,
        }
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = &ManifestDepTable<'a>> {
        self.tables.iter()
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = ManifestDep<'a>> + '_ {
        let workspace_dependencies = self.workspace_dependencies;
        self.tables.iter().flat_map(move |table| {
            table.table.iter().map(move |(key, spec)| ManifestDep {
                scope: table.scope,
                key,
                real_name: effective_package_name(key, spec, workspace_dependencies),
                spec,
            })
        })
    }

    pub(crate) fn workspace_table(root: &'a Table) -> Option<&'a dyn TableLike> {
        root.get("workspace")
            .and_then(Item::as_table_like)
            .and_then(|workspace| workspace.get("dependencies"))
            .and_then(Item::as_table_like)
    }
}

/// Paths declared in Cargo dependency tables, plus `[patch.<source>]` and
/// `[replace]` when this is the workspace root. Source overrides do not count
/// as dependency declarations for the structural or inheritance checks.
pub(crate) fn dependency_paths(
    doc: &DocumentMut,
    is_workspace_root: bool,
) -> impl Iterator<Item = &str> {
    let dependency_tables = ManifestDeps::new(doc)
        .tables
        .into_iter()
        .map(|dep| dep.table);
    let patches = doc
        .get("patch")
        .filter(|_| is_workspace_root)
        .and_then(Item::as_table_like)
        .into_iter()
        .flat_map(TableLike::iter)
        .filter_map(|(_, source)| source.as_table_like());
    let replacements = doc
        .get("replace")
        .filter(|_| is_workspace_root)
        .and_then(Item::as_table_like);
    dependency_tables
        .chain(patches)
        .chain(replacements)
        .flat_map(TableLike::iter)
        .filter_map(|(_, spec)| spec.as_table_like()?.get("path")?.as_str())
}

fn dependency_table_kind(name: &str) -> Option<DependencyKind> {
    DEPENDENCY_TABLES
        .iter()
        .find_map(|(table, kind)| (*table == name).then_some(*kind))
}

/// Parse the manifest bytes for structural checks, dependency inheritance
/// and worktree placement. `toml_edit` preserves the decorations needed for
/// grouping and ordering checks alongside the table values.
pub(crate) fn parse_manifest_bytes(bytes: &[u8]) -> Result<DocumentMut, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not valid UTF-8 ({e})"))?;
    text.parse::<DocumentMut>().map_err(|e| e.to_string())
}

pub(crate) fn read_manifest(path: &Path) -> Result<DocumentMut, String> {
    let label = crate::output::path(path);
    let read_error = |e| format!("cannot read {label}: {e}");
    let opened = open_regular(path, LeafSymlinks::Follow).map_err(read_error)?;
    let Some((mut file, _)) = opened else {
        return Err(format!("cannot read {label}: expected a regular file"));
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(read_error)?;
    parse_manifest_bytes(&bytes).map_err(|e| format!("cannot parse {label}: {e}"))
}

/// Whether the leading decoration of a key contains a blank line - i.e. the key
/// opens a new visual group. `toml_edit` hands us the raw prefix (the
/// whitespace and comments between the previous item and this key), with the
/// normal line-ending absorbed, so an adjacent key's prefix is empty and a
/// single blank line shows as `"\n"`. A comment line without a blank line
/// (`"# note\n"`) must NOT count, so we look for an actually-empty line: split
/// on `\n` and check whether any segment *before the trailing one* is blank.
fn starts_new_group(prefix: &str) -> bool {
    let mut segs = prefix.split('\n').peekable();
    while let Some(seg) = segs.next() {
        if segs.peek().is_none() {
            break; // text after the final newline is the next key's own line
        }
        if seg.trim().is_empty() {
            return true;
        }
    }
    false
}

/// Scan every snapshot manifest matching the config's globs and run the enabled
/// checks, newest concern first in declaration order.
#[cfg(test)]
pub fn scan(
    tree: &crate::scope::TreeSnapshot,
    cfg: &ManifestConfig,
) -> Result<Vec<ManifestViolation>, DevError> {
    Ok(scan_report(tree, cfg)?.violations)
}

/// Validate manifest globs and version granularity while config is loaded.
pub(crate) fn validate_config(cfg: &ManifestConfig) -> Result<(), DevError> {
    selectors(cfg)?;
    validate_granularity(cfg)
}

pub(crate) fn enabled(cfg: &ManifestConfig) -> bool {
    cfg.sort_dependencies
        || !cfg.section_order.is_empty()
        || !cfg.crate_type_order.is_empty()
        || !cfg.package_field_order.is_empty()
        || cfg.lints_workspace_required
        || cfg.bin_doc_false
        || cfg.bin_test_false
        || cfg.example_doc_false
        || cfg.cargo_machete_ignored_declared
        || !cfg.version_align.is_empty()
        || cfg.adapter_group.is_some()
}

pub(crate) struct Selectors<'a> {
    pub(crate) selection: globs::Selection<'a>,
    pub(crate) shape_exclude: globs::Selector<'a>,
}

/// Compile the same selectors for config validation, scanning and audit.
/// The config stores the authored globs, so each entry point compiles them.
pub(crate) fn selectors(cfg: &ManifestConfig) -> Result<Selectors<'_>, DevError> {
    Ok(Selectors {
        selection: globs::Selection {
            paths: globs::Selector::new(&cfg.paths, "[manifest] paths", Some("**/Cargo.toml"))?,
            exclude: globs::Selector::new(&cfg.exclude, "[manifest] exclude", None)?,
        },
        shape_exclude: globs::Selector::new(&cfg.shape_exclude, "[manifest] shape_exclude", None)?,
    })
}

fn validate_granularity(cfg: &ManifestConfig) -> Result<(), DevError> {
    for g in &cfg.version_align {
        if !matches!(g.granularity.as_str(), "" | "major" | "minor") {
            return Err(DevError::Config(format!(
                "[[manifest.version_align]] granularity {:?} must be \"major\" or \"minor\"",
                g.granularity
            )));
        }
    }
    Ok(())
}

pub(crate) fn scan_report(
    tree: &crate::scope::TreeSnapshot,
    cfg: &ManifestConfig,
) -> Result<ManifestScan, DevError> {
    if !enabled(cfg) {
        return Ok(ManifestScan {
            violations: Vec::new(),
            files: 0,
        });
    }
    let selectors = selectors(cfg)?;
    validate_granularity(cfg)?;

    // Dead globs are audit findings, not refusals.
    let included = tree
        .files()
        .iter()
        .filter(|rel| selectors.selection.selects(rel));

    let mut manifests: Vec<(PathBuf, DocumentMut)> = Vec::new();
    let mut out = Vec::new();
    let mut scanned = 0usize;
    for rel in included {
        // An unreadable file is an error (see `TreeSnapshot::read_file`); only a
        // path deleted from the working tree is skipped.
        let Some(bytes) = tree.read_file(rel)? else {
            continue;
        };
        scanned += 1;
        // A manifest that is not UTF-8 or not TOML is reported, not skipped:
        // skipping it passed every enabled check on a file none of them looked
        // at, and the adapter-group check silently lost that crate. A broken
        // template/fixture manifest must not down the whole phase either, so
        // it is one violation for that file - exempt it with
        // `[manifest].exclude` if it is deliberately not a real manifest.
        let parsed = parse_manifest_bytes(bytes.as_ref());
        match parsed {
            Ok(doc) => manifests.push((rel.clone(), doc)),
            Err(why) => out.push(unparseable(rel.clone(), &why)),
        }
    }

    let incomplete = scanned != manifests.len();
    let workspaces = (!cfg.version_align.is_empty() || cfg.adapter_group.is_some())
        .then(|| WorkspaceRoots::new(&manifests, |path| WorkspaceContext::read(tree, path)));
    for (rel, doc) in &manifests {
        let workspace_deps = if cfg.version_align.is_empty() {
            None
        } else {
            workspaces
                .as_ref()
                .and_then(|roots| roots.find(rel))
                .and_then(workspace_dependencies)
        };
        if let Err(error) = check_document(
            rel,
            doc,
            cfg,
            selectors.shape_exclude.matches(rel),
            workspace_deps,
            &mut out,
        ) {
            if !incomplete {
                return Err(error);
            }
            out.push(ManifestViolation {
                file: rel.clone(),
                rule: "version-align",
                message: format!("check incomplete: {error}"),
            });
        }
    }
    // Adapter groups are declared in workspace roots and checked in members.
    if let (Some(ag), Some(workspaces)) = (&cfg.adapter_group, &workspaces) {
        check_adapter_group(&manifests, workspaces, ag, incomplete, &mut out)?;
    }
    Ok(ManifestScan {
        violations: out,
        files: scanned,
    })
}

/// The violation for an in-scope manifest no check could read. `why` is
/// flattened to one line: `toml_edit`'s parse error is a multi-line snippet,
/// and the report format is one line per violation.
fn unparseable(file: PathBuf, why: &str) -> ManifestViolation {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    ManifestViolation {
        file,
        rule: "unparseable",
        message: format!("cannot be parsed, so no check ran on it: {why}"),
    }
}

/// A manifest read only to determine workspace ownership. An unavailable
/// candidate stops the walk because it might be a nearer workspace root.
enum WorkspaceContext {
    Root(DocumentMut),
    NotWorkspace,
    Unavailable,
}

impl WorkspaceContext {
    fn read(tree: &crate::scope::TreeSnapshot, path: &Path) -> Self {
        match tree.read_file(path) {
            Ok(None) => Self::NotWorkspace,
            Ok(Some(bytes)) => match parse_manifest_bytes(bytes.as_ref()) {
                Ok(doc) if is_workspace_root(&doc) => Self::Root(doc),
                Ok(_) => Self::NotWorkspace,
                Err(_) => Self::Unavailable,
            },
            Err(_) => Self::Unavailable,
        }
    }
}

/// Resolve ownership from manifest paths and declarations. Context roots
/// supply inherited versions and stop ancestor lookup. Adapter groups use
/// only scanned roots so existing selectors still control where they apply.
struct WorkspaceRoots<'a> {
    scanned: BTreeMap<&'a Path, &'a DocumentMut>,
    context: BTreeMap<PathBuf, WorkspaceContext>,
    owners: BTreeMap<&'a Path, PathBuf>,
}

impl<'a> WorkspaceRoots<'a> {
    fn new(
        manifests: &'a [(PathBuf, DocumentMut)],
        mut read_context: impl FnMut(&Path) -> WorkspaceContext,
    ) -> Self {
        let scanned: BTreeMap<_, _> = manifests
            .iter()
            .map(|(rel, doc)| (rel.as_path(), doc))
            .collect();
        let mut context = BTreeMap::new();
        let mut owners = BTreeMap::new();
        for (&rel, &doc) in &scanned {
            for candidate in workspace_candidates(rel, doc) {
                if let Some(scanned_doc) = scanned.get(candidate.as_path()) {
                    if !is_workspace_root(scanned_doc) {
                        continue;
                    }
                } else {
                    match context
                        .entry(candidate.clone())
                        .or_insert_with(|| read_context(&candidate))
                    {
                        WorkspaceContext::NotWorkspace => continue,
                        WorkspaceContext::Unavailable => break,
                        WorkspaceContext::Root(_) => {}
                    }
                }
                owners.insert(rel, candidate);
                break;
            }
        }
        Self {
            scanned,
            context,
            owners,
        }
    }

    fn root_for(&self, rel: &Path) -> Option<&Path> {
        self.owners.get(rel).map(PathBuf::as_path)
    }

    fn find(&self, rel: &Path) -> Option<&DocumentMut> {
        let root = self.root_for(rel)?;
        if let Some(doc) = self.scanned.get(root).copied() {
            return Some(doc);
        }
        match self.context.get(root)? {
            WorkspaceContext::Root(doc) => Some(doc),
            _ => None,
        }
    }
}

fn is_workspace_root(doc: &DocumentMut) -> bool {
    doc.get("workspace").and_then(Item::as_table_like).is_some()
}

fn workspace_candidates(rel: &Path, doc: &DocumentMut) -> Vec<PathBuf> {
    if is_workspace_root(doc) {
        return vec![rel.to_path_buf()];
    }
    let Some(dir) = rel.parent() else {
        return Vec::new();
    };
    let explicit = doc
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|package| package.get("workspace"))
        .and_then(Item::as_str);
    let Some(explicit) = explicit else {
        return dir.ancestors().map(|p| p.join("Cargo.toml")).collect();
    };
    // The convention scan resolves context paths within the project tree.
    let mut target = PathBuf::new();
    for component in dir.join(explicit).components() {
        match component {
            Component::Normal(name) => target.push(name),
            Component::CurDir => {}
            Component::ParentDir if target.pop() => {}
            _ => return Vec::new(),
        }
    }
    vec![target.join("Cargo.toml")]
}

/// Cargo-conv check 9: crates named in `forbidden_in` must not depend on any
/// member of their workspace's comment-labelled dependency group.
fn check_adapter_group(
    manifests: &[(PathBuf, DocumentMut)],
    workspaces: &WorkspaceRoots<'_>,
    ag: &AdapterGroup,
    incomplete: bool,
    out: &mut Vec<ManifestViolation>,
) -> Result<(), DevError> {
    let mut groups = BTreeMap::new();
    let mut has_workspace_deps = false;
    for (&root, doc) in &workspaces.scanned {
        let Some(deps) = workspace_dependencies(doc) else {
            continue;
        };
        has_workspace_deps = true;
        if let Some(group) = labelled_group(deps, &ag.marker) {
            let packages: BTreeSet<_> = group
                .keys
                .iter()
                .filter_map(|key| {
                    let spec = deps.get(key)?;
                    if spec.as_table().is_some_and(Table::is_empty) {
                        return None;
                    }
                    Some(effective_package_name(key, spec, None))
                })
                .collect();
            if packages.is_empty() {
                let message = format!(
                    "[manifest.adapter_group].marker {:?} matched a group with no dependencies",
                    ag.marker
                );
                if !incomplete {
                    return Err(DevError::Config(message));
                }
                out.push(ManifestViolation {
                    file: root.to_path_buf(),
                    rule: "adapter-group",
                    message,
                });
                continue;
            }
            groups.insert(root, (deps, packages));
        }
    }
    for (rel, doc) in manifests {
        let Some(name) = package_name(doc) else {
            continue;
        };
        if !ag.forbidden_in.iter().any(|f| f == name) {
            continue;
        }
        let Some((workspace_deps, adapter_packages)) =
            workspaces.root_for(rel).and_then(|root| groups.get(root))
        else {
            continue;
        };
        let declared: BTreeSet<String> = ManifestDeps::with_workspace(doc, Some(*workspace_deps))
            .entries()
            .filter(|dep| dep.scope == ManifestDependencyScope::Package)
            .map(|dep| dep.real_name)
            .collect();
        for dep in declared.intersection(adapter_packages) {
            out.push(ManifestViolation {
                file: rel.clone(),
                rule: "adapter-group",
                message: format!("`{name}` must not depend on adapter-group crate `{dep}`"),
            });
        }
    }
    // Only a complete scan can prove the marker or a package is absent.
    if incomplete {
        return Ok(());
    }
    if !has_workspace_deps {
        return Err(DevError::Config(
            "[manifest.adapter_group] has no scanned [workspace.dependencies] table".into(),
        ));
    }
    if groups.is_empty() {
        return Err(DevError::Config(format!(
            "[manifest.adapter_group].marker {:?} matches no comment-labelled group in [workspace.dependencies]",
            ag.marker
        )));
    }

    let package_names: BTreeSet<&str> = manifests
        .iter()
        .filter_map(|(_, doc)| package_name(doc))
        .collect();
    for name in &ag.forbidden_in {
        if !package_names.contains(name.as_str()) {
            return Err(DevError::Config(format!(
                "[manifest.adapter_group].forbidden_in names {name:?}, but no scanned manifest declares that package"
            )));
        }
    }

    Ok(())
}

fn workspace_dependencies(doc: &DocumentMut) -> Option<&dyn TableLike> {
    ManifestDeps::<'_>::workspace_table(doc.as_table())
}

pub(crate) fn package_name(doc: &DocumentMut) -> Option<&str> {
    doc.get("package")
        .and_then(Item::as_table_like)
        .and_then(|package| package.get("name"))
        .and_then(Item::as_str)
}

/// The effective package name of a dependency declaration, resolving aliases
/// and workspace inheritance the way Cargo does.
fn effective_package_name(
    name: &str,
    item: &Item,
    workspace_deps: Option<&dyn TableLike>,
) -> String {
    if let Some(package) = item
        .as_table_like()
        .and_then(|table| table.get("package"))
        .and_then(Item::as_str)
    {
        return package.to_owned();
    }
    let inherited = item
        .as_table_like()
        .and_then(|table| table.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true);
    if inherited
        && let Some(package) = workspace_deps
            .and_then(|deps| deps.get(name))
            .and_then(Item::as_table_like)
            .and_then(|table| table.get("package"))
            .and_then(Item::as_str)
    {
        return package.to_owned();
    }
    name.to_owned()
}

/// The dependency-table group whose header comment contains `marker`.
fn labelled_group(table: &dyn TableLike, marker: &str) -> Option<DepGroup> {
    // The configured marker is a substring. Keep the first match so broad
    // legacy markers still select the same group within a workspace.
    dependency_groups(table, Grouping::Adapter)
        .into_iter()
        .find(|group| group.labels.iter().any(|label| label.contains(marker)))
}

fn check_document(
    rel: &Path,
    doc: &DocumentMut,
    cfg: &ManifestConfig,
    shape_excluded: bool,
    workspace_deps: Option<&dyn TableLike>,
    out: &mut Vec<ManifestViolation>,
) -> Result<(), DevError> {
    // Dependency-content checks (1, 10, 8) apply to every manifest.
    if cfg.sort_dependencies {
        check_sorted_dependencies(rel, doc, out);
    }
    if cfg.cargo_machete_ignored_declared {
        check_cargo_machete(rel, doc, out);
    }
    // Finish independent checks even if inheritance cannot be resolved.
    let alignment = if cfg.version_align.is_empty() {
        Ok(())
    } else {
        check_version_align(rel, doc, &cfg.version_align, workspace_deps, out)
    };
    // The section/target-shape checks (2-6) describe a crate's own structure,
    // which is moot for a cargo-fuzz stub (its own tiny standalone workspace) -
    // the hook exempts those, as does an explicit `shape_exclude` glob (a
    // placeholder crate whose layout is deliberately non-conventional but whose
    // deps still sort).
    if is_cargo_fuzz(doc) || shape_excluded {
        return alignment;
    }
    if !cfg.section_order.is_empty() {
        for (name, before) in order_violations(top_level_keys(doc), &cfg.section_order) {
            out.push(ManifestViolation {
                file: rel.to_path_buf(),
                rule: "section-order",
                message: format!("[{name}] section should come before [{before}]"),
            });
        }
    }
    if !cfg.crate_type_order.is_empty() {
        check_crate_type_order(rel, doc, &cfg.crate_type_order, out);
    }
    if !cfg.package_field_order.is_empty() {
        for (name, before) in order_violations(package_keys(doc), &cfg.package_field_order) {
            out.push(ManifestViolation {
                file: rel.to_path_buf(),
                rule: "package-field-order",
                message: format!("[package] `{name}` should come before `{before}`"),
            });
        }
    }
    if cfg.lints_workspace_required {
        check_lints_workspace(rel, doc, out);
    }
    check_bin_example_flags(rel, doc, cfg, out);
    alignment
}

/// Project the first written Cargo comparator onto the requested granularity.
/// This is a declaration convention. Comparing intersections of allowed
/// versions would change the meaning of existing groups (including carets).
fn version_key(req: &str, granularity: &str) -> Option<String> {
    let requirement = semver::VersionReq::parse(req).ok()?;
    let comparator = requirement.comparators.first()?;
    let major = comparator.major;
    if granularity == "major" {
        return Some(major.to_string());
    }
    Some(format!("{major}.{}", comparator.minor.unwrap_or(0)))
}

/// The version requirement of a dependency item - a bare `"1.2"` string or the
/// `version = "..."` of an inline/full table dep.
fn dep_version(item: &Item) -> Option<&str> {
    if let Some(s) = item.as_str() {
        return Some(s);
    }
    item.as_table_like()?.get("version").and_then(Item::as_str)
}

/// Resolve one dependency requirement, including an inherited one.
fn resolved_dep_version<'a>(
    spec: &'a Item,
    name: &str,
    workspace_deps: Option<&'a dyn TableLike>,
) -> Result<Option<&'a str>, DevError> {
    if let Some(version) = dep_version(spec) {
        return Ok(Some(version));
    }
    if spec
        .as_table_like()
        .and_then(|table| table.get("workspace"))
        .and_then(Item::as_bool)
        != Some(true)
    {
        return Ok(None);
    }
    let deps = workspace_deps.ok_or_else(|| {
        DevError::Config(format!(
            "[[manifest.version_align]] cannot resolve inherited dependency {name:?}: \
             the owning workspace has no available [workspace.dependencies]"
        ))
    })?;
    let inherited = deps.get(name).ok_or_else(|| {
        DevError::Config(format!(
            "[[manifest.version_align]] cannot resolve inherited dependency {name:?}: \
             it is absent from [workspace.dependencies]"
        ))
    })?;
    Ok(dep_version(inherited))
}

/// `[package.metadata.cargo-machete] ignored` must reference declared deps.
fn check_cargo_machete(rel: &Path, doc: &DocumentMut, out: &mut Vec<ManifestViolation>) {
    let Some(ignored) = doc
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|p| p.get("metadata"))
        .and_then(Item::as_table_like)
        .and_then(|m| m.get("cargo-machete"))
        .and_then(Item::as_table_like)
        .and_then(|c| c.get("ignored"))
    else {
        return;
    };
    let array = ignored.as_array();
    if array.is_none_or(|array| array.iter().any(|entry| entry.as_str().is_none())) {
        out.push(ManifestViolation {
            file: rel.to_path_buf(),
            rule: "cargo-machete-ignored",
            message: "cargo-machete `ignored` must be an array of dependency names".into(),
        });
    }
    let Some(ignored) = array else {
        return;
    };
    let declared: std::collections::BTreeSet<String> = ManifestDeps::new(doc)
        .entries()
        .filter(|dep| dep.scope == ManifestDependencyScope::Package)
        .map(|dep| dep.key.to_owned())
        .collect();
    for entry in ignored.iter().filter_map(|v| v.as_str()) {
        if !declared.contains(entry) {
            out.push(ManifestViolation {
                file: rel.to_path_buf(),
                rule: "cargo-machete-ignored",
                message: format!(
                    "cargo-machete `ignored` names `{entry}`, not a declared dependency"
                ),
            });
        }
    }
}

/// Crates in a `version_align` group must share a version key.
fn check_version_align(
    rel: &Path,
    doc: &DocumentMut,
    groups: &[VersionAlign],
    workspace_deps: Option<&dyn TableLike>,
    out: &mut Vec<ManifestViolation>,
) -> Result<(), DevError> {
    let deps = ManifestDeps::new(doc);
    for g in groups {
        let gran = if g.granularity.is_empty() {
            "minor"
        } else {
            &g.granularity
        };
        let mut found = Vec::new();
        let mut present = BTreeSet::new();
        for name in g.crates.iter().map(String::as_str) {
            if present.contains(name) {
                continue;
            }
            // Authored keys let a group select one alias of a package without
            // including every declaration of the same package.
            let mut versions = BTreeSet::new();
            for spec in deps.tables().filter_map(|table| table.table.get(name)) {
                if let Some(key) = resolved_dep_version(spec, name, workspace_deps)?
                    .and_then(|version| version_key(version, gran))
                {
                    versions.insert(key);
                }
            }
            if !versions.is_empty() {
                present.insert(name);
                found.extend(versions.into_iter().map(|key| (name, key)));
            }
        }
        // Alignment compares configured dependency keys. A single versioned
        // key stays dormant even if its declarations differ, preserving the
        // behavior of groups that only apply where two keys are present.
        let Some((_, first)) = found.first() else {
            continue;
        };
        if present.len() >= 2 && found.iter().any(|(_, key)| key != first) {
            let desc = found
                .iter()
                .map(|(c, k)| format!("{c}={k}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(ManifestViolation {
                file: rel.to_path_buf(),
                rule: "version-align",
                message: format!("versions must align at {gran}: {desc}"),
            });
        }
    }
    Ok(())
}

fn top_level_keys(doc: &DocumentMut) -> impl Iterator<Item = &str> {
    doc.as_table().iter().map(|(k, _)| k)
}

fn package_keys(doc: &DocumentMut) -> impl Iterator<Item = &str> {
    doc.get("package")
        .and_then(Item::as_table)
        .into_iter()
        .flat_map(|t| t.iter().map(|(k, _)| k))
}

/// Each `(name, earlier_name)` where `name` (present in `order`) appears in the
/// stream before an item ranked earlier in `order`. Unlisted items are skipped.
fn order_violations<'a>(
    items: impl Iterator<Item = &'a str>,
    order: &[String],
) -> Vec<(String, String)> {
    let rank = |name: &str| order.iter().position(|s| s == name);
    let mut max_rank = 0usize;
    let mut max_name = String::new();
    let mut out = Vec::new();
    for name in items {
        let Some(r) = rank(name) else {
            continue;
        };
        if r < max_rank {
            out.push((name.to_string(), max_name.clone()));
        } else {
            max_rank = r;
            max_name = name.to_string();
        }
    }
    out
}

fn target_tables<'a>(doc: &'a DocumentMut, key: &str) -> impl Iterator<Item = &'a dyn TableLike> {
    let item = doc.get(key);
    let tables = item
        .and_then(Item::as_array_of_tables)
        .into_iter()
        .flatten()
        .map(|table| table as &dyn TableLike);
    let inline = item
        .and_then(Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml_edit::Value::as_inline_table)
        .map(|table| table as &dyn TableLike);
    tables.chain(inline)
}

/// Require workspace lint inheritance when the manifest declares a `[lib]`
/// or `[[bin]]` table.
fn check_lints_workspace(rel: &Path, doc: &DocumentMut, out: &mut Vec<ManifestViolation>) {
    // This opt-in rule checks authored target tables in selected manifests,
    // including files outside Cargo's workspace. Target discovery would
    // expand that scope and require a Cargo query for each independent workspace.
    let has_lib = doc.get("lib").is_some();
    let has_bin = target_tables(doc, "bin").next().is_some();
    if !has_lib && !has_bin {
        return;
    }
    let ok = doc
        .get("lints")
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true);
    if !ok {
        out.push(ManifestViolation {
            file: rel.to_path_buf(),
            rule: "lints-workspace",
            message: "a crate with [lib]/[[bin]] must set `[lints] workspace = true`".into(),
        });
    }
}

/// `[[bin]]` must set `doc`/`test` false and `[[example]]` must set `doc` false,
/// per the enabled toggles. A missing or `true` flag is a violation.
/// The toggle applies to authored tables, where the flag can be set.
fn check_bin_example_flags(
    rel: &Path,
    doc: &DocumentMut,
    cfg: &ManifestConfig,
    out: &mut Vec<ManifestViolation>,
) {
    let mut require = |kind: &str, key: &'static str, rule: &'static str| {
        for table in target_tables(doc, kind) {
            if table.get(key).and_then(Item::as_bool) != Some(false) {
                let name = table.get("name").and_then(Item::as_str).unwrap_or("?");
                out.push(ManifestViolation {
                    file: rel.to_path_buf(),
                    rule,
                    message: format!("[[{kind}]] `{name}` must set `{key} = false`"),
                });
            }
        }
    };
    if cfg.bin_doc_false {
        require("bin", "doc", "bin-doc-false");
    }
    if cfg.bin_test_false {
        require("bin", "test", "bin-test-false");
    }
    if cfg.example_doc_false {
        require("example", "doc", "example-doc-false");
    }
}

/// A `cargo-fuzz` crate declares `[package.metadata] cargo-fuzz = true`.
fn is_cargo_fuzz(doc: &DocumentMut) -> bool {
    doc.get("package")
        .and_then(Item::as_table)
        .and_then(|p| p.get("metadata"))
        .and_then(Item::as_table)
        .and_then(|m| m.get("cargo-fuzz"))
        .and_then(Item::as_bool)
        == Some(true)
}

/// Flag `[lib] crate-type` entries that are out of the required relative order.
fn check_crate_type_order(
    rel: &Path,
    doc: &DocumentMut,
    order: &[String],
    out: &mut Vec<ManifestViolation>,
) {
    let Some(arr) = doc
        .get("lib")
        .and_then(Item::as_table)
        // Cargo accepts both the hyphen and underscore spellings; hyphen wins.
        .and_then(|t| t.get("crate-type").or_else(|| t.get("crate_type")))
        .and_then(Item::as_array)
    else {
        return;
    };
    for (name, before) in order_violations(arr.iter().filter_map(|v| v.as_str()), order) {
        out.push(ManifestViolation {
            file: rel.to_path_buf(),
            rule: "crate-type-order",
            message: format!("crate-type `{name}` should come before `{before}`"),
        });
    }
}

/// Walk every Cargo dependency table and require each blank-line
/// group's keys to be in order. A key smaller than the previous key *in the
/// same group* is the violation; a new group resets the comparison.
fn check_sorted_dependencies(rel: &Path, doc: &DocumentMut, out: &mut Vec<ManifestViolation>) {
    for table in ManifestDeps::new(doc).tables() {
        check_sorted_table(rel, &table.table_path, table.table, out);
    }
}

fn check_sorted_table(
    rel: &Path,
    section: &str,
    table: &dyn TableLike,
    out: &mut Vec<ManifestViolation>,
) {
    for group in dependency_groups(table, Grouping::Assignments)
        .into_iter()
        .chain(dependency_groups(table, Grouping::Headers))
    {
        // Compare case-insensitively, but report the original spelling.
        let mut prev: Option<(String, &str)> = None;
        for key in &group.keys {
            let lower = key.to_ascii_lowercase();
            if let Some((prev_lower, prev_orig)) = &prev
                && &lower < prev_lower
            {
                out.push(ManifestViolation {
                    file: rel.to_path_buf(),
                    rule: "sort-dependencies",
                    message: format!("[{section}] `{key}` is out of order (after `{prev_orig}`)"),
                });
            }
            prev = Some((lower, key.as_str()));
        }
    }
}

/// A blank-line-separated group of a dependency table, with any comment lines
/// that head it (from the first key's leading decoration).
#[derive(Debug, Default)]
struct DepGroup {
    /// Comment lines heading the group, `#` and whitespace trimmed.
    labels: Vec<String>,
    keys: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grouping {
    Assignments,
    Headers,
    Adapter,
}

// The parser stores the line prefix on the last component of a dotted
// assignment. The first assignment introduces the dependency key.
fn assignment_prefix<'a>(table: &'a dyn TableLike, key: &str, item: &'a Item) -> Option<&'a str> {
    if let Some(fields) = item.as_table_like().filter(|t| t.is_dotted()) {
        let (field, value) = fields.iter().next()?;
        return assignment_prefix(fields, field, value);
    }
    table.key(key)?.leaf_decor().prefix()?.as_str()
}

/// Segment declarations once for both sorting and marker lookup.
fn dependency_groups(table: &dyn TableLike, grouping: Grouping) -> Vec<DepGroup> {
    let mut groups: Vec<DepGroup> = Vec::new();
    let mut cur = DepGroup::default();
    for (key, item) in table.iter() {
        let header = item.as_table().filter(|t| !t.is_dotted());
        let prefix = match (grouping, header) {
            (Grouping::Assignments, Some(_)) | (Grouping::Headers, None) => continue,
            (_, Some(section)) => section.decor().prefix().and_then(|p| p.as_str()),
            (_, None) => assignment_prefix(table, key, item),
        }
        .unwrap_or("");
        let labelled_subtable = grouping == Grouping::Adapter
            && item.is_table()
            && prefix
                .lines()
                .any(|line| line.trim_start().starts_with('#'));
        if (starts_new_group(prefix) || labelled_subtable) && !cur.keys.is_empty() {
            groups.push(std::mem::take(&mut cur));
        }
        if cur.keys.is_empty() {
            cur.labels = comment_lines(prefix);
        }
        cur.keys.push(key.to_string());
    }
    if !cur.keys.is_empty() {
        groups.push(cur);
    }
    groups
}

/// The `# ...` comment lines in a decoration prefix, `#` and surrounding
/// whitespace stripped.
fn comment_lines(prefix: &str) -> Vec<String> {
    prefix
        .lines()
        .filter_map(|l| l.trim().strip_prefix('#').map(|c| c.trim().to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn scanned_roots(manifests: &[(PathBuf, DocumentMut)]) -> WorkspaceRoots<'_> {
        WorkspaceRoots::new(manifests, |_| WorkspaceContext::NotWorkspace)
    }

    fn violations(section_and_body: &str) -> Vec<String> {
        let doc: DocumentMut = section_and_body.parse().unwrap();
        let mut out = Vec::new();
        check_sorted_dependencies(Path::new("Cargo.toml"), &doc, &mut out);
        out.iter().map(|v| v.message.clone()).collect()
    }

    fn run_doc(cfg: &ManifestConfig, src: &str) -> Vec<(&'static str, String)> {
        run_doc_shape(cfg, src, false)
    }

    fn run_doc_shape(
        cfg: &ManifestConfig,
        src: &str,
        shape_excluded: bool,
    ) -> Vec<(&'static str, String)> {
        let doc: DocumentMut = src.parse().unwrap();
        let mut out = Vec::new();
        check_document(
            Path::new("Cargo.toml"),
            &doc,
            cfg,
            shape_excluded,
            None,
            &mut out,
        )
        .unwrap();
        out.iter().map(|v| (v.rule, v.message.clone())).collect()
    }

    #[test]
    fn scan_walks_git_manifests_and_runs_enabled_checks() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "manifest", "scan_tree");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             [dependencies]\ntokio = \"1\"\nanyhow = \"1\"\n",
        )
        .unwrap();
        let cfg = ManifestConfig {
            paths: vec!["Cargo.toml".into()],
            sort_dependencies: true,
            ..ManifestConfig::default()
        };

        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let violations = scan(&tree, &cfg).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].file, PathBuf::from("Cargo.toml"));
        assert_eq!(violations[0].rule, "sort-dependencies");
    }

    #[test]
    fn broken_manifest_keeps_independent_and_incomplete_findings() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "manifest", "partial_scan");
        std::fs::write(root.join("Cargo.toml"), "[workspace").unwrap();
        let member = root.join("member");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = 'member'\n[dependencies]\nz.workspace = true\na = '1'\n",
        )
        .unwrap();
        let cfg = ManifestConfig {
            sort_dependencies: true,
            version_align: vec![VersionAlign {
                crates: vec!["z".into(), "a".into()],
                granularity: "major".into(),
            }],
            adapter_group: Some(AdapterGroup {
                marker: "Adapters".into(),
                forbidden_in: vec!["missing".into()],
            }),
            ..ManifestConfig::default()
        };
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let findings = scan(&tree, &cfg).unwrap();
        assert_eq!(findings.len(), 3, "{findings:?}");
        for rule in ["unparseable", "sort-dependencies", "version-align"] {
            assert!(findings.iter().any(|v| v.rule == rule), "{findings:?}");
        }
    }

    #[test]
    fn unparseable_manifest_is_one_single_line_violation() {
        let err = "[dependencies\nfoo = 1"
            .parse::<DocumentMut>()
            .map_err(|e| e.to_string())
            .unwrap_err();
        let v = unparseable(PathBuf::from("t/Cargo.toml"), &err);
        assert_eq!(v.rule, "unparseable");
        assert!(!format_one(&v).contains('\n'), "{}", format_one(&v));
    }

    #[test]
    fn assignments_and_headers_sort_independently_with_blank_line_resets() {
        for body in [
            "[dependencies]\nz.workspace = true\na.workspace = true\n",
            "[dependencies]\nz = '1'\n# comment\na.workspace = true\n",
            "[dependencies.z]\nversion = '1'\n[dependencies.a]\nversion = '1'\n",
        ] {
            assert_eq!(violations(body).len(), 1, "{body}");
        }
        let mixed = "[dependencies]\nz = '1'\n\nm.workspace = true\nn = '1'\n\
                     [dependencies.b]\nversion = '1'\n\n[dependencies.a]\nversion = '1'\n";
        assert!(violations(mixed).is_empty());
    }

    #[test]
    fn sorted_dependencies_pass() {
        let src = "[dependencies]\nanyhow = \"1\"\nserde = \"1\"\ntokio = \"1\"\n";
        assert!(violations(src).is_empty());
    }

    #[test]
    fn unsorted_dependencies_flagged() {
        let src = "[dependencies]\ntokio = \"1\"\nanyhow = \"1\"\n";
        let v = violations(src);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("anyhow"), "{v:?}");
    }

    #[test]
    fn sort_message_reports_original_cased_previous_key() {
        // Comparison is case-insensitive (Tokio > anyhow), but the "after `X`"
        // text must echo the original spelling, not the lowercased compare key.
        let src = "[dependencies]\nTokio = \"1\"\nanyhow = \"1\"\n";
        let v = violations(src);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("after `Tokio`"), "{v:?}");
    }

    #[test]
    fn blank_line_starts_a_new_group() {
        // Two sorted groups separated by a blank line: the reset means `serde`
        // following `zzz` across the blank line is fine.
        let src = "[dependencies]\ntokio = \"1\"\nzzz = \"1\"\n\nanyhow = \"1\"\nserde = \"1\"\n";
        assert!(violations(src).is_empty());
    }

    #[test]
    fn unsorted_within_a_later_group_flagged() {
        let src = "[dependencies]\nanyhow = \"1\"\n\nzzz = \"1\"\nserde = \"1\"\n";
        let v = violations(src);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("serde"), "{v:?}");
    }

    #[test]
    fn dev_and_build_and_target_tables_are_checked() {
        let src = "[dev-dependencies]\nb = \"1\"\na = \"1\"\n\n\
                   [target.'cfg(unix)'.dependencies]\nd = \"1\"\nc = \"1\"\n";
        let v = violations(src);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn comment_line_without_blank_does_not_reset_group() {
        // Groups are blank-line-separated; a bare comment line is not a
        // separator, so `anyhow` after `zzz` across only a comment is flagged.
        let src = "[dependencies]\nzzz = \"1\"\n# a comment\nanyhow = \"1\"\n";
        let v = violations(src);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("anyhow"), "{v:?}");
    }

    #[test]
    fn workspace_dependencies_are_checked() {
        let src = "[workspace.dependencies]\nb = \"1\"\na = \"1\"\n";
        assert_eq!(violations(src).len(), 1);
    }

    #[test]
    fn dotted_section_deps_are_not_ordered_against_the_inline_table() {
        // TOML grammar forces every `[dependencies.<name>]` section physically
        // after the inline table, so `nautilus-common` (which sorts before
        // `tokio`) cannot precede it - no edit satisfies an ordering check, so
        // dotted sections must not participate in the inline group's order.
        let src = "[dependencies]\ndotenvy = \"1\"\nlog = \"1\"\ntokio = \"1\"\n\n\
                   [dependencies.nautilus-common]\nversion = \"1\"\n";
        assert!(violations(src).is_empty(), "{:?}", violations(src));
    }

    #[test]
    fn inline_table_dep_values_are_still_ordered() {
        // An inline-table *value* (`tokio = { ... }`) is an `Item::Value`, not a
        // dotted section, so it stays in the ordered sequence.
        let src = "[dependencies]\ntokio = { version = \"1\" }\nanyhow = \"1\"\n";
        assert_eq!(violations(src).len(), 1);
    }

    fn order_cfg() -> ManifestConfig {
        ManifestConfig {
            section_order: ["package", "lib", "features", "dependencies"]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            crate_type_order: ["rlib", "staticlib", "cdylib"]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn shape_exclude_skips_structural_checks_but_keeps_sort() {
        let mut cfg = order_cfg();
        cfg.sort_dependencies = true;
        // `features` before `lib` trips section-order; `tokio` before `anyhow`
        // trips sort-dependencies.
        let src = "[package]\nname = \"x\"\n[features]\n[lib]\n\n\
                   [dependencies]\ntokio = \"1\"\nanyhow = \"1\"\n";
        // Shape-excluded: the structural violation is gone, the sort one stays.
        let excluded = run_doc_shape(&cfg, src, true);
        assert_eq!(excluded.len(), 1, "{excluded:?}");
        assert_eq!(excluded[0].0, "sort-dependencies");
        // Not excluded: both fire.
        let full = run_doc_shape(&cfg, src, false);
        assert!(full.iter().any(|(r, _)| *r == "section-order"), "{full:?}");
        assert!(
            full.iter().any(|(r, _)| *r == "sort-dependencies"),
            "{full:?}"
        );
    }

    #[test]
    fn section_order_pass_and_fail() {
        let good = "[package]\nname = \"x\"\n[features]\n[dependencies]\n";
        assert!(run_doc(&order_cfg(), good).is_empty());
        // features declared before lib -> lib is out of order.
        let bad = "[package]\nname = \"x\"\n[features]\n[lib]\n";
        let v = run_doc(&order_cfg(), bad);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "section-order");
        assert!(v[0].1.contains("[lib]"), "{v:?}");
    }

    #[test]
    fn crate_type_order_flags_reversed() {
        let bad = "[package]\nname = \"x\"\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n";
        let v = run_doc(&order_cfg(), bad);
        assert!(v.iter().any(|(r, _)| *r == "crate-type-order"), "{v:?}");
        let good = "[package]\nname = \"x\"\n[lib]\ncrate-type = [\"rlib\", \"cdylib\"]\n";
        assert!(
            !run_doc(&order_cfg(), good)
                .iter()
                .any(|(r, _)| *r == "crate-type-order")
        );
    }

    #[test]
    fn crate_type_order_reads_underscore_alias() {
        // Cargo accepts `crate_type` as well as `crate-type`; the underscore
        // spelling must still be ordered.
        let bad = "[package]\nname = \"x\"\n[lib]\ncrate_type = [\"cdylib\", \"rlib\"]\n";
        let v = run_doc(&order_cfg(), bad);
        assert!(v.iter().any(|(r, _)| *r == "crate-type-order"), "{v:?}");
        let good = "[package]\nname = \"x\"\n[lib]\ncrate_type = [\"rlib\", \"cdylib\"]\n";
        assert!(
            !run_doc(&order_cfg(), good)
                .iter()
                .any(|(r, _)| *r == "crate-type-order")
        );
    }

    #[test]
    fn package_field_order_checked() {
        let cfg = ManifestConfig {
            package_field_order: ["name", "version", "edition"]
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            ..Default::default()
        };
        let bad = "[package]\nname = \"x\"\nedition = \"2021\"\nversion = \"1\"\n";
        let v = run_doc(&cfg, bad);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "package-field-order");
        assert!(v[0].1.contains("version"), "{v:?}");
        let good = "[package]\nname = \"x\"\nversion = \"1\"\nedition = \"2021\"\n";
        assert!(run_doc(&cfg, good).is_empty());
    }

    #[test]
    fn lints_workspace_required_when_lib_present() {
        let cfg = ManifestConfig {
            lints_workspace_required: true,
            ..Default::default()
        };
        let bad = "[package]\nname = \"x\"\n\n[lib]\n";
        assert_eq!(run_doc(&cfg, bad).len(), 1);
        let good = "[package]\nname = \"x\"\n\n[lints]\nworkspace = true\n\n[lib]\n";
        assert!(run_doc(&cfg, good).is_empty());
        // No lib/bin -> not required.
        let none = "[package]\nname = \"x\"\n";
        assert!(run_doc(&cfg, none).is_empty());
    }

    #[test]
    fn bin_and_example_flags_required() {
        let cfg = ManifestConfig {
            bin_doc_false: true,
            bin_test_false: true,
            example_doc_false: true,
            ..Default::default()
        };
        // A bin missing both flags -> two violations; example missing doc -> one.
        let bad = "[package]\nname = \"x\"\n\n[[bin]]\nname = \"a\"\n\n\
                   [[example]]\nname = \"e\"\n";
        let rules: Vec<&str> = run_doc(&cfg, bad).iter().map(|(r, _)| *r).collect();
        assert!(rules.contains(&"bin-doc-false"), "{rules:?}");
        assert!(rules.contains(&"bin-test-false"), "{rules:?}");
        assert!(rules.contains(&"example-doc-false"), "{rules:?}");
        let good = "[package]\nname = \"x\"\n\n[[bin]]\nname = \"a\"\ndoc = false\ntest = false\n\n\
                    [[example]]\nname = \"e\"\ndoc = false\n";
        assert!(run_doc(&cfg, good).is_empty());
    }

    #[test]
    fn version_key_extracts_at_granularity() {
        assert_eq!(version_key("^54.1.2", "minor").as_deref(), Some("54.1"));
        assert_eq!(version_key("54.1", "major").as_deref(), Some("54"));
        assert_eq!(version_key("=7", "minor").as_deref(), Some("7.0"));
        assert_eq!(version_key(">=1.2, <2", "minor").as_deref(), Some("1.2"));
        assert_eq!(version_key("git-ref", "minor"), None);
    }

    #[test]
    fn version_align_flags_mismatch() {
        let cfg = ManifestConfig {
            version_align: vec![VersionAlign {
                crates: vec!["arrow".into(), "parquet".into()],
                granularity: "minor".into(),
            }],
            ..Default::default()
        };
        // Same major, different minor -> flagged at minor granularity.
        let bad = "[dependencies]\narrow = \"54.1\"\nparquet = \"54.2\"\n";
        let v = run_doc(&cfg, bad);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "version-align");
        // Aligned (inline-table version form also read) -> pass.
        let good = "[dependencies]\narrow = \"54.1\"\nparquet = { version = \"54.1.9\" }\n";
        assert!(run_doc(&cfg, good).is_empty());
        // Only one present -> group does not fire.
        let one = "[dependencies]\narrow = \"54.1\"\n";
        assert!(run_doc(&cfg, one).is_empty());
    }

    #[test]
    fn version_align_checks_later_target_and_kind_declarations() {
        let cfg = ManifestConfig {
            version_align: vec![VersionAlign {
                crates: vec!["alias".into(), "peer".into()],
                granularity: "minor".into(),
            }],
            ..Default::default()
        };
        let src = r#"
[dependencies]
alias = "1.2"
peer = "1.2"

[build-dependencies]
alias = "1.4"

[dev-dependencies]
alias = "1.2.3"

[target.'cfg(unix)'.dev-dependencies]
alias = "1.3"
"#;
        let out = run_doc(&cfg, src);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].0, "version-align");
        assert!(
            out[0]
                .1
                .contains("alias=1.2, alias=1.3, alias=1.4, peer=1.2"),
            "{out:?}"
        );

        let single_key = src.replace("peer = \"1.2\"\n", "");
        assert!(run_doc(&cfg, &single_key).is_empty());
    }

    #[test]
    fn cargo_machete_ignored_must_be_declared() {
        let cfg = ManifestConfig {
            cargo_machete_ignored_declared: true,
            ..Default::default()
        };
        let bad = "[package]\nname = \"x\"\n\n[package.metadata.cargo-machete]\n\
                   ignored = [\"serde\", \"ghost\"]\n\n[dependencies]\nserde = \"1\"\n";
        let v = run_doc(&cfg, bad);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "cargo-machete-ignored");
        assert!(v[0].1.contains("ghost"), "{v:?}");
    }

    #[test]
    fn inline_dependency_tables_are_checked_in_cargo_scopes() {
        let cfg = ManifestConfig {
            sort_dependencies: true,
            cargo_machete_ignored_declared: true,
            ..Default::default()
        };
        let spec = r#"{ zebra_build = "1", ant_build = "1" }"#;
        for target in [
            format!("target = {{ 'cfg(unix)' = {{ build_dependencies = {spec} }} }}"),
            format!("[target.'cfg(unix)']\nbuild_dependencies = {spec}"),
        ] {
            let src = format!(
                r#"
dependencies = {{ zebra = "1", ant = "1" }}
{target}

[package.metadata]
dependencies = {{ metadata_dep = "1" }}

[package.metadata.cargo-machete]
ignored = ["ant", "ant_build", "metadata_dep"]
"#
            );
            let out = run_doc(&cfg, &src);
            assert_eq!(out.len(), 3, "{out:?}");
            assert!(out.iter().any(|(rule, msg)| {
                *rule == "sort-dependencies" && msg.contains("[dependencies] `ant`")
            }));
            assert!(out.iter().any(|(rule, msg)| {
                *rule == "sort-dependencies"
                    && msg.contains("[target.cfg(unix).build_dependencies] `ant_build`")
            }));
            assert!(out.iter().any(|(rule, msg)| {
                *rule == "cargo-machete-ignored" && msg.contains("`metadata_dep`")
            }));
        }
    }

    #[test]
    fn dotted_assignment_starts_and_ends_an_adapter_group() {
        let doc: DocumentMut = "[workspace.dependencies]\nbase = '1'\n\n\
                                # Adapters\nfoo.workspace = true\nfoo.optional = true\n\
                                bar = '1'\n\nbaz.version = '2'\n"
            .parse()
            .unwrap();
        let group = labelled_group(workspace_dependencies(&doc).unwrap(), "Adapters").unwrap();
        assert_eq!(group.keys, ["foo", "bar"]);
    }

    #[test]
    fn dependency_groups_capture_header_comments() {
        let src = "[workspace.dependencies]\nserde = \"1\"\n\n\
                   # Adapter dependencies\ndydx-proto = \"1\"\nfoo = \"1\"\n";
        let doc: DocumentMut = src.parse().unwrap();
        let t = doc
            .get("workspace")
            .unwrap()
            .as_table()
            .unwrap()
            .get("dependencies")
            .unwrap()
            .as_table()
            .unwrap();
        let groups = dependency_groups(t, Grouping::Assignments);
        assert_eq!(groups.len(), 2);
        assert!(groups[1].labels.iter().any(|l| l == "Adapter dependencies"));
        assert_eq!(groups[1].keys, vec!["dydx-proto", "foo"]);
    }

    #[test]
    fn manifest_dependencies_follow_cargo_scopes_and_keep_one_kind_model() {
        let src = "\
[dependencies]\n\
alias = { package = \"real-package\", version = \"1\" }\n\
[dev_dependencies]\n\
test-util = { workspace = true }\n\
[target.'cfg(unix)'.build-dependencies]\n\
cc = \"1\"\n\
[workspace.dependencies]\n\
test-util = { package = \"real-test-util\", version = \"2\" }\n\
[package.metadata.third-party.dependencies]\n\
not-a-cargo-dependency = \"1\"\n";
        let doc: DocumentMut = src.parse().unwrap();
        let deps = ManifestDeps::new(&doc);
        let entries: Vec<ManifestDep<'_>> = deps.entries().collect();

        // Each walked table is a real Cargo location, named by its dotted
        // path; the target and the kind ride in the spelling.
        let paths: Vec<&str> = deps
            .tables()
            .map(|table| table.table_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "dependencies",
                "dev_dependencies",
                "target.cfg(unix).build-dependencies",
                "workspace.dependencies",
            ]
        );
        assert_eq!(
            dependency_table_kind("dependencies"),
            Some(DependencyKind::Normal)
        );
        assert_eq!(
            dependency_table_kind("dev_dependencies"),
            Some(DependencyKind::Dev)
        );
        assert_eq!(
            dependency_table_kind("build-dependencies"),
            Some(DependencyKind::Build)
        );
        assert_eq!(dependency_table_kind("metadata"), None);

        assert!(entries.iter().any(|dep| {
            dep.key == "alias"
                && dep.real_name == "real-package"
                && dep.scope == ManifestDependencyScope::Package
        }));
        assert!(entries.iter().any(|dep| {
            dep.key == "test-util"
                && dep.real_name == "real-test-util"
                && dep.scope == ManifestDependencyScope::Package
        }));
        assert!(entries.iter().any(|dep| dep.key == "cc"));
        assert!(entries.iter().any(|dep| {
            dep.key == "test-util"
                && dep.real_name == "real-test-util"
                && dep.scope == ManifestDependencyScope::Workspace
        }));
        assert!(
            !entries
                .iter()
                .any(|dep| dep.key == "not-a-cargo-dependency")
        );
    }

    #[test]
    fn adapter_group_forbids_core_crate_usage() {
        let cfg = ManifestConfig {
            adapter_group: Some(AdapterGroup {
                marker: "Adapter dependencies".into(),
                forbidden_in: vec!["nautilus-core".into()],
            }),
            ..Default::default()
        };
        let root = "[workspace]\nmembers = [\"a\"]\n\n[workspace.dependencies]\n\
                    serde = \"1\"\n\n# Adapter dependencies\ndydx-proto = \"1\"\n";
        // A core crate depending on an adapter-group crate is flagged.
        let core_bad = "[package]\nname = \"nautilus-core\"\n\n\
                        [dependencies]\ndydx-proto = { workspace = true }\n";
        let manifests = vec![
            (
                PathBuf::from("Cargo.toml"),
                root.parse::<DocumentMut>().unwrap(),
            ),
            (
                PathBuf::from("a/Cargo.toml"),
                core_bad.parse::<DocumentMut>().unwrap(),
            ),
        ];
        let mut out = Vec::new();
        if let Some(ag) = &cfg.adapter_group {
            check_adapter_group(&manifests, &scanned_roots(&manifests), ag, false, &mut out)
                .unwrap();
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rule, "adapter-group");
        assert!(out[0].message.contains("dydx-proto"), "{out:?}");

        // A non-core crate using the same dep is fine.
        let other = "[package]\nname = \"nautilus-adapter-x\"\n\n\
                     [dependencies]\ndydx-proto = { workspace = true }\n";
        let core_clean = "[package]\nname = \"nautilus-core\"\n";
        let manifests2 = vec![
            (
                PathBuf::from("Cargo.toml"),
                root.parse::<DocumentMut>().unwrap(),
            ),
            (
                PathBuf::from("core/Cargo.toml"),
                core_clean.parse::<DocumentMut>().unwrap(),
            ),
            (
                PathBuf::from("x/Cargo.toml"),
                other.parse::<DocumentMut>().unwrap(),
            ),
        ];
        let mut out2 = Vec::new();
        check_adapter_group(
            &manifests2,
            &scanned_roots(&manifests2),
            cfg.adapter_group.as_ref().unwrap(),
            false,
            &mut out2,
        )
        .unwrap();
        assert!(out2.is_empty(), "{out2:?}");
    }

    #[test]
    fn partial_scan_checks_known_packages_despite_a_missing_package() {
        let manifests = [
            (
                PathBuf::from("Cargo.toml"),
                "[workspace.dependencies]\n# Adapters\nfoo = '1'"
                    .parse()
                    .unwrap(),
            ),
            (
                PathBuf::from("core/Cargo.toml"),
                "[package]\nname = 'core'\n[dependencies]\nfoo = '1'"
                    .parse()
                    .unwrap(),
            ),
        ];
        let ag = AdapterGroup {
            marker: "Adapters".into(),
            forbidden_in: vec!["missing".into(), "core".into()],
        };
        let roots = scanned_roots(&manifests);
        let mut out = Vec::new();
        check_adapter_group(&manifests, &roots, &ag, true, &mut out).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rule, "adapter-group");
        assert!(check_adapter_group(&manifests, &roots, &ag, false, &mut out).is_err());
    }

    #[test]
    fn adapter_group_rejects_empty_dependency_group() {
        let manifests = [(
            PathBuf::from("Cargo.toml"),
            "[workspace.dependencies]\nordinary = \"1\"\n\n# Adapter dependencies\n\
             [workspace.dependencies.empty]\n"
                .parse()
                .unwrap(),
        )];
        let ag = AdapterGroup {
            marker: "Adapter dependencies".into(),
            forbidden_in: Vec::new(),
        };
        let err = check_adapter_group(
            &manifests,
            &scanned_roots(&manifests),
            &ag,
            false,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DevError::Config(message) if message.contains("matched a group with no dependencies")
        ));
    }

    #[test]
    fn scan_resolves_aliases_and_versions_in_each_member_workspace() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "manifest", "multiple_workspaces");
        let root_manifest = r#"
[workspace]
members = ["main"]

[workspace.dependencies]
alias = { package = "main-ordinary", version = "2" }

# Adapter dependencies
main-adapter = "2"
"#;
        let nested_manifest = r#"
[workspace]
members = ["core", "../explicit"]

[workspace.dependencies]
ordinary = "1"

# Adapter dependencies
[workspace.dependencies.alias]
package = "nested-adapter"
version = "1"
"#;
        let member_deps = r#"
[target.'cfg(unix)'.dependencies]
alias = { workspace = true }
peer = "1"
"#;
        let nested_deps = format!("{member_deps}main-adapter = \"2\"\n");
        for (rel, source) in [
            ("Cargo.toml", root_manifest.to_owned()),
            ("A/Cargo.toml", nested_manifest.to_owned()),
            (
                "A/core/Cargo.toml",
                format!("[package]\nname = \"nested-core\"\n{nested_deps}"),
            ),
            (
                "main/Cargo.toml",
                format!("[package]\nname = \"main-core\"\n{member_deps}"),
            ),
            (
                "explicit/Cargo.toml",
                format!("[package]\nname = \"explicit-core\"\nworkspace = \"../A\"\n{nested_deps}"),
            ),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }

        let cfg = ManifestConfig {
            version_align: vec![VersionAlign {
                crates: vec!["alias".into(), "peer".into()],
                granularity: "major".into(),
            }],
            adapter_group: Some(AdapterGroup {
                marker: "Adapter dep".into(),
                forbidden_in: vec![
                    "nested-core".into(),
                    "main-core".into(),
                    "explicit-core".into(),
                ],
            }),
            ..ManifestConfig::default()
        };
        let tree = crate::scope::TreeSnapshot::load(console, &root).unwrap();
        let out = scan(&tree, &cfg).unwrap();

        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out.iter().any(|v| {
            v.file == Path::new("main/Cargo.toml")
                && v.rule == "version-align"
                && v.message.contains("alias=2, peer=1")
        }));
        for path in ["A/core/Cargo.toml", "explicit/Cargo.toml"] {
            assert!(out.iter().any(|v| {
                v.file == Path::new(path)
                    && v.rule == "adapter-group"
                    && v.message.contains("nested-adapter")
            }));
        }

        for filtered in [
            ManifestConfig {
                exclude: vec!["A/Cargo.toml".into()],
                ..cfg.clone()
            },
            ManifestConfig {
                paths: vec![
                    "Cargo.toml".into(),
                    "main/Cargo.toml".into(),
                    "A/core/Cargo.toml".into(),
                    "explicit/Cargo.toml".into(),
                ],
                ..cfg
            },
        ] {
            let report = scan_report(&tree, &filtered).unwrap();
            assert_eq!(report.files, 4);
            assert_eq!(report.violations.len(), 1, "{:?}", report.violations);
            assert_eq!(report.violations[0].file, Path::new("main/Cargo.toml"));
            assert_eq!(report.violations[0].rule, "version-align");
        }
    }

    #[test]
    fn inline_workspace_dependencies_resolve_member_versions_and_aliases() {
        let member: DocumentMut = r#"
[package]
name = "member"

[dependencies]
alias = { workspace = true }
"#
        .parse()
        .unwrap();
        let manifests = [
            (
                PathBuf::from("Cargo.toml"),
                r#"workspace = { dependencies = { alias = { package = "actual", version = "2" } } }"#
                    .parse()
                    .unwrap(),
            ),
            (PathBuf::from("member/Cargo.toml"), member),
        ];
        let roots = scanned_roots(&manifests);
        let deps = roots
            .find(Path::new("member/Cargo.toml"))
            .and_then(workspace_dependencies);
        let walker = ManifestDeps::with_workspace(&manifests[1].1, deps);
        let dep = walker.entries().next().unwrap();
        assert_eq!(
            resolved_dep_version(dep.spec, dep.key, deps).unwrap(),
            Some("2")
        );
        assert_eq!(dep.real_name, "actual");
    }

    #[test]
    fn empty_nested_workspace_stops_inheritance_lookup() {
        for declaration in ["[workspace]", "workspace = {}"] {
            let path = Path::new("nested/member/Cargo.toml");
            let manifests = [
                (
                    PathBuf::from("Cargo.toml"),
                    "[workspace.dependencies]\nalias = \"2\"".parse().unwrap(),
                ),
                (
                    PathBuf::from("nested/Cargo.toml"),
                    declaration.parse().unwrap(),
                ),
                (
                    path.to_path_buf(),
                    "[package]\nname = \"member\"".parse().unwrap(),
                ),
            ];
            let workspaces = scanned_roots(&manifests);
            assert_eq!(
                workspaces.root_for(path),
                Some(Path::new("nested/Cargo.toml"))
            );
            assert!(
                workspaces
                    .find(path)
                    .and_then(workspace_dependencies)
                    .is_none()
            );
        }
    }

    #[test]
    fn unavailable_ancestor_does_not_lend_the_outer_workspace() {
        let member = Path::new("nested/member/Cargo.toml");
        let manifests = [
            (
                PathBuf::from("Cargo.toml"),
                "[workspace.dependencies]\nalias = \"2\"".parse().unwrap(),
            ),
            (
                member.to_path_buf(),
                "[package]\nname = \"member\"".parse().unwrap(),
            ),
        ];
        let workspaces = WorkspaceRoots::new(&manifests, |path| {
            if path == Path::new("nested/Cargo.toml") {
                WorkspaceContext::Unavailable
            } else {
                WorkspaceContext::NotWorkspace
            }
        });
        assert!(workspaces.find(member).is_none());
    }

    #[test]
    fn workspace_root_package_is_not_charged_workspace_deps() {
        // A single Cargo.toml that is BOTH the workspace root (holding the
        // adapter group under `[workspace.dependencies]`) AND a package named in
        // `forbidden_in`. Its own `[dependencies]` are clean, so declaring the
        // adapter crate at the workspace level must NOT count as the package
        // depending on it.
        let cfg = ManifestConfig {
            adapter_group: Some(AdapterGroup {
                marker: "Adapter dependencies".into(),
                forbidden_in: vec!["nautilus-core".into()],
            }),
            ..Default::default()
        };
        let root = "[package]\nname = \"nautilus-core\"\n\n\
                    [dependencies]\nserde = \"1\"\n\n\
                    [workspace]\nmembers = [\"a\"]\n\n[workspace.dependencies]\n\
                    serde = \"1\"\n\n# Adapter dependencies\ndydx-proto = \"1\"\n";
        let manifests = vec![(
            PathBuf::from("Cargo.toml"),
            root.parse::<DocumentMut>().unwrap(),
        )];
        let mut out = Vec::new();
        check_adapter_group(
            &manifests,
            &scanned_roots(&manifests),
            cfg.adapter_group.as_ref().unwrap(),
            false,
            &mut out,
        )
        .unwrap();
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn cargo_fuzz_crate_is_exempt_from_structure_checks() {
        // A reversed crate-type would fail crate-type-order, but a cargo-fuzz
        // stub is exempt from the structural checks.
        let src = "[package]\nname = \"x\"\n\n[package.metadata]\ncargo-fuzz = true\n\n\
                   [lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n";
        assert!(run_doc(&order_cfg(), src).is_empty());
        // Sanity: without the cargo-fuzz marker the same manifest is flagged.
        let plain = "[package]\nname = \"x\"\n\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n";
        assert!(!run_doc(&order_cfg(), plain).is_empty());
    }
}
