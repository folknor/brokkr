//! The resolved config a script bench sees: `config()`'s table and the tree
//! `from` paths walk (`docs/brokkr.toml.bench.md`, The resolved view).
//!
//! A pure function of the composed table, the hostname and the project root,
//! which is what a run stores (`[config]` and `[run].project_root` in the
//! stored config, the document's hostname), so the view of any stored run
//! can be derived again and is not stored itself. Its shape:
//!
//! - every top-level table of the composed config that is not a host
//!   section, as composed;
//! - `host`: the selected host's section (`[<hostname>]` or
//!   `[host.<hostname>]`) without its datasets, with `name` the hostname and
//!   `data`, `scratch` and `output` absolute, defaults applied;
//! - `datasets`: the selected host's datasets, every file entry's `file`
//!   absolute against the host's data directory, a plain dataset's `path`
//!   against the project root, and each dataset's primary as
//!   `snapshot.base` (its `pbf`, `osc` and `download_date`);
//! - `data`: the project's `[data]`, every file entry's `file` absolute
//!   against the project root.
//!
//! A file entry is a table holding a string `file` under `datasets` or
//! `data`, its pin `xxhash`; a dataset holding a string `path` is one too,
//! its pin `xxh128`. Only a bound param makes one an input: the view itself
//! holds plain strings, and records where each file entry's pin was set so a
//! drifted pin can be named.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{json, lua};
use crate::datasets::registry::{BASE_SNAPSHOT, FileKey, FileKind, SNAPSHOT};
use crate::preflight::{TreeDigestVersion, Xxh128};

/// A config path as segments: a key may hold a dot, so a joined string
/// would alias two nodes.
pub(crate) type Segments = Vec<String>;

/// A file entry of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileNode {
    /// The field holding the path: `file`, or a plain dataset's `path`.
    pub(crate) field: &'static str,
    /// The path, absolute.
    pub(crate) path: PathBuf,
    pub(crate) pin: Option<Pin>,
    /// Where the pin is (or would be) in the composed config.
    pub(crate) pin_at: Segments,
    /// The codec if this is a plain dataset's path and names a directory.
    pub(crate) tree: Option<TreeDigestVersion>,
}

/// A registry pin has already been decoded at config load. Project data and
/// historical pins retain their original spelling for bind-time diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Pin {
    Registered(Xxh128),
    Raw(String),
}

impl Pin {
    pub(crate) fn parse(&self) -> Result<Xxh128, String> {
        match self {
            Self::Registered(expected) => Ok(*expected),
            Self::Raw(text) => text.parse(),
        }
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registered(expected) => fmt::Debug::fmt(expected, f),
            Self::Raw(text) => fmt::Debug::fmt(text, f),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct View {
    table: toml::Table,
    files: BTreeMap<Segments, FileNode>,
    /// The host the view was built for.
    hostname: String,
    /// Whether the composed config holds a section for it.
    has_section: bool,
}

impl View {
    /// The host whose section a resolved `path` lies in, worded for a
    /// refusal: `Some` when the path's first segment is `datasets` or `host`,
    /// the two tables that differ from host to host. It says only that this
    /// host's view has no such key, never why: a typo is absent too.
    pub(crate) fn host_of(&self, path: &[String]) -> Option<String> {
        match path.first().map(String::as_str) {
            Some("datasets" | "host") => Some(format!("host {}", self.hostname)),
            _ => None,
        }
    }

    /// The keys under a host-scoped table, or, when the host has no section
    /// at all, that context instead of an empty list.
    pub(crate) fn host_keys(&self, keys: &str) -> String {
        if self.has_section {
            format!("keys: {keys}")
        } else {
            format!("host {} has no section in the config", self.hostname)
        }
    }

    pub(crate) fn table(&self) -> &toml::Table {
        &self.table
    }

    /// The file entry at `path`, if that node is one.
    pub(crate) fn file(&self, path: &[String]) -> Option<&FileNode> {
        self.files.get(path)
    }

    /// The whole view as the script's `config()` returns it.
    pub(crate) fn lua(&self) -> lua::Value {
        table_value(&self.table)
    }
}

/// Build the view of `composed` on `hostname`, paths against `project_root`.
pub(crate) fn build(composed: &toml::Table, hostname: &str, project_root: &Path) -> View {
    let mut table = toml::Table::new();
    for (key, value) in composed {
        if key == "host" || crate::config::is_host_key(key, value) {
            continue;
        }
        table.insert(key.clone(), value.clone());
    }
    let mut files = BTreeMap::new();
    let (prefix, section) = crate::config::raw_host_section(composed, hostname);
    let has_section = section.is_some();
    let dirs = crate::config::HostDataPaths::from_raw(section);
    let data_dir = dirs.data_dir(project_root);
    let mut host = section.cloned().unwrap_or_default();
    let mut datasets = match host.remove("datasets") {
        Some(toml::Value::Table(datasets)) => datasets,
        _ => toml::Table::new(),
    };
    host.insert("data".into(), path_value(&data_dir));
    host.insert(
        "scratch".into(),
        path_value(&dirs.scratch_dir(project_root)),
    );
    host.insert("output".into(), path_value(&dirs.output_dir(project_root)));
    host.insert("name".into(), toml::Value::String(hostname.to_owned()));
    for (name, dataset) in &mut datasets {
        let toml::Value::Table(dataset) = dataset else {
            continue;
        };
        let at = vec!["datasets".to_owned(), name.clone()];
        let raw = [prefix.clone(), at.clone()].concat();
        dataset_view(dataset, &at, &raw, &data_dir, project_root, &mut files);
    }
    table.insert("datasets".into(), toml::Value::Table(datasets));
    table.insert("host".into(), toml::Value::Table(host));
    if let Some(toml::Value::Table(data)) = table.get_mut("data") {
        let at = vec!["data".to_owned()];
        walk_files(data, Some(&at), &at, project_root, &mut files);
    }
    View {
        table,
        files,
        hostname: hostname.to_owned(),
        has_section,
    }
}

fn dataset_view(
    dataset: &mut toml::Table,
    at: &[String],
    raw: &[String],
    data_dir: &Path,
    project_root: &Path,
    files: &mut BTreeMap<Segments, FileNode>,
) {
    if let Ok(registry) = crate::config::Dataset::deserialize(dataset.clone()) {
        for input in registry.inputs(data_dir, project_root) {
            let relative = input.key.map_or_else(Vec::new, FileKey::segments);
            let Some(entry) = table_at_mut(dataset, &relative) else {
                continue;
            };
            let segments: Vec<String> = relative.into_iter().map(str::to_owned).collect();
            let field = input.pin.path_field();
            entry.insert(field.into(), path_value(&input.path));
            let at = [at, &segments].concat();
            let raw = [raw, &segments].concat();
            files.insert(
                at.clone(),
                FileNode {
                    field,
                    path: input.path,
                    pin: input.pin.expected().map(Pin::Registered),
                    pin_at: [raw.as_slice(), &[input.pin.pin_field().to_owned()]].concat(),
                    tree: input.pin.tree(),
                },
            );
            // Retired verdict maps take literal OSC keys. The old recursive
            // view treated a verdict keyed "file" as a nested file entry.
            if input.key.is_some_and(|key| key.kind == FileKind::Pbf)
                && let Some(diff) = table_at_mut(entry, &["expect", "diff"])
                && diff.contains_key("file")
            {
                let suffix = ["expect".to_owned(), "diff".to_owned()];
                let at = [at.as_slice(), &suffix].concat();
                let raw = [raw.as_slice(), &suffix].concat();
                walk_files(diff, Some(&at), &raw, data_dir, files);
            }
        }
    } else {
        // The live loader validates datasets. Keep the original projection
        // for older stored tables whose schema predates the typed registry.
        legacy_dataset_view(dataset, at, raw, data_dir, project_root, files);
    }
    // The primary as a snapshot beside the named ones, whose files are the
    // primary's and whose pins are the primary's pins.
    let mut base = toml::Table::new();
    for section in [FileKind::Pbf.table(), FileKind::Osc.table()] {
        let entries = match dataset.get(section) {
            Some(value @ toml::Value::Table(_)) => value.clone(),
            _ => toml::Value::Table(toml::Table::new()),
        };
        base.insert(section.into(), entries);
        let from = [at, &[section.to_owned()]].concat();
        let to = [
            at,
            &[SNAPSHOT.into(), BASE_SNAPSHOT.into(), section.to_owned()],
        ]
        .concat();
        let copies: Vec<(Segments, FileNode)> = files
            .range(from.clone()..)
            .take_while(|(path, _)| path.starts_with(&from))
            .map(|(path, node)| ([to.as_slice(), &path[from.len()..]].concat(), node.clone()))
            .collect();
        files.extend(copies);
    }
    if let Some(date) = dataset.get("download_date") {
        base.insert("download_date".into(), date.clone());
    }
    match dataset.get_mut(SNAPSHOT) {
        Some(toml::Value::Table(snapshots)) => {
            snapshots.insert(BASE_SNAPSHOT.into(), toml::Value::Table(base));
        }
        _ => {
            let mut snapshots = toml::Table::new();
            snapshots.insert(BASE_SNAPSHOT.into(), toml::Value::Table(base));
            dataset.insert(SNAPSHOT.into(), toml::Value::Table(snapshots));
        }
    }
}

fn table_at_mut<'a>(
    mut table: &'a mut toml::Table,
    segments: &[&str],
) -> Option<&'a mut toml::Table> {
    for segment in segments {
        table = table.get_mut(*segment)?.as_table_mut()?;
    }
    Some(table)
}

fn legacy_dataset_view(
    dataset: &mut toml::Table,
    at: &[String],
    raw: &[String],
    data_dir: &Path,
    project_root: &Path,
    files: &mut BTreeMap<Segments, FileNode>,
) {
    if let Some(toml::Value::String(path)) = dataset.get("path") {
        let path = project_root.join(path);
        let pin_at = [raw, &["xxh128".to_owned()]].concat();
        files.insert(
            at.to_vec(),
            FileNode {
                field: "path",
                pin: dataset.get("xxh128").map(raw_pin),
                pin_at,
                path: path.clone(),
                // Live configs have already validated this field. The view
                // also reads stored TOML, which can predate the selector.
                tree: Some(
                    dataset
                        .get("tree_digest")
                        .and_then(|version| version.clone().try_into().ok())
                        .unwrap_or_default(),
                ),
            },
        );
        dataset.insert("path".into(), path_value(&path));
    }
    for (key, value) in dataset.iter_mut() {
        if key == "path" {
            continue;
        }
        let at = [at, std::slice::from_ref(key)].concat();
        let raw = [raw, std::slice::from_ref(key)].concat();
        walk_value(value, Some(&at), &raw, data_dir, files);
    }
}

/// Make every file entry at or below `table` absolute against `base`,
/// recording each reachable by a path of keys (`at` is `None` inside an
/// array, which no `from` path can enter). A file entry's subtables may be
/// entries too.
fn walk_files(
    table: &mut toml::Table,
    at: Option<&[String]>,
    raw: &[String],
    base: &Path,
    files: &mut BTreeMap<Segments, FileNode>,
) {
    if let Some(toml::Value::String(file)) = table.get("file") {
        let path = base.join(file);
        if let Some(at) = at {
            let pin_at = [raw, &["xxhash".to_owned()]].concat();
            files.insert(
                at.to_vec(),
                FileNode {
                    field: "file",
                    pin: table.get("xxhash").map(raw_pin),
                    pin_at,
                    path: path.clone(),
                    tree: None,
                },
            );
        }
        table.insert("file".into(), path_value(&path));
    }
    for (key, value) in table.iter_mut() {
        let at = at.map(|at| [at, std::slice::from_ref(key)].concat());
        let raw = [raw, std::slice::from_ref(key)].concat();
        walk_value(value, at.as_deref(), &raw, base, files);
    }
}

fn walk_value(
    value: &mut toml::Value,
    at: Option<&[String]>,
    raw: &[String],
    base: &Path,
    files: &mut BTreeMap<Segments, FileNode>,
) {
    match value {
        toml::Value::Table(inner) => walk_files(inner, at, raw, base, files),
        toml::Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                let raw = [raw, &[i.to_string()]].concat();
                walk_value(item, None, &raw, base, files);
            }
        }
        _ => {}
    }
}

fn raw_pin(value: &toml::Value) -> Pin {
    Pin::Raw(
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned),
    )
}

fn path_value(path: &Path) -> toml::Value {
    // This is the public text view. Keep its replacement characters for
    // scripts and stored configs. File bindings use FileNode::path for I/O
    // and check that it can cross the script's text boundary before binding.
    toml::Value::String(path.to_string_lossy().into_owned())
}

/// A TOML value as the script sees it: integers a number while exact, their
/// decimal text beyond; datetimes their TOML text.
pub(crate) fn value(value: &toml::Value) -> lua::Value {
    match value {
        toml::Value::String(text) => lua::Value::Text(text.clone()),
        #[allow(clippy::cast_precision_loss)] // Exact within 2^53.
        toml::Value::Integer(n) if n.unsigned_abs() <= json::EXACT_INTEGER => {
            lua::Value::Number(*n as f64)
        }
        toml::Value::Integer(n) => lua::Value::Text(n.to_string()),
        toml::Value::Float(n) => lua::Value::Number(*n),
        toml::Value::Boolean(b) => lua::Value::Bool(*b),
        toml::Value::Datetime(when) => lua::Value::Text(when.to_string()),
        toml::Value::Array(items) => lua::Value::List(items.iter().map(self::value).collect()),
        toml::Value::Table(table) => table_value(table),
    }
}

pub(crate) fn table_value(table: &toml::Table) -> lua::Value {
    lua::Value::Table(
        table
            .iter()
            .map(|(key, value)| (key.clone(), self::value(value)))
            .collect(),
    )
}

/// Display a config path: segments joined by dots, a segment that is not a
/// bare key quoted, as TOML writes it.
pub(crate) fn shown(path: &[String]) -> String {
    path.iter()
        .map(|segment| {
            let bare = !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if bare {
                segment.clone()
            } else {
                // A TOML basic string, escapes as TOML spells them.
                toml::Value::String(segment.clone()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
