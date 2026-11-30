//! Non-failing dataset inventory and content-pin status for environment reports.
//! The report may reuse eligible file digests, and leaves the cache untouched.

use crate::config;
use crate::output::ConsoleSession;
use crate::preflight::{self, FileDigest, PathDigest, TreeDigestVersion};
use std::collections::HashMap;
use std::path::Path;

/// The file and content pin every dataset entry kind carries.
trait FileEntry {
    fn file(&self) -> &str;
    fn xxhash(&self) -> Option<&FileDigest>;
}

impl FileEntry for config::PbfEntry {
    fn file(&self) -> &str {
        &self.file
    }
    fn xxhash(&self) -> Option<&FileDigest> {
        self.xxhash.as_ref()
    }
}

impl FileEntry for config::OscEntry {
    fn file(&self) -> &str {
        &self.file
    }
    fn xxhash(&self) -> Option<&FileDigest> {
        self.xxhash.as_ref()
    }
}

impl FileEntry for config::PmtilesEntry {
    fn file(&self) -> &str {
        &self.file
    }
    fn xxhash(&self) -> Option<&FileDigest> {
        self.xxhash.as_ref()
    }
}

impl FileEntry for config::PolygonEntry {
    fn file(&self) -> &str {
        &self.file
    }
    fn xxhash(&self) -> Option<&FileDigest> {
        self.xxhash.as_ref()
    }
}

/// Whether a configured dataset path exists and passes its content pin.
/// Computed digests retain file-versus-tree shape, and configured pins are
/// compared as typed values rather than hexadecimal text.
pub enum DatasetStatus {
    /// The configured content pin matches.
    Verified,
    /// The input exists but has no configured pin; contains its digest.
    Present(PathDigest),
    /// The input exists but differs from its configured pin; contains the
    /// actual digest.
    HashMismatch(PathDigest),
    /// The configured input path is missing.
    Missing,
    /// A `file` entry points to something other than a regular file.
    NotRegularFile,
    /// The input exists but could not be hashed; contains a one-line reason.
    HashError(String),
    /// The dataset has no file entries or plain input path.
    NoFiles,
}

impl config::ResolvedPaths {
    /// Resolve and check every configured dataset entry for the environment
    /// report. Keeping this beside normal dataset resolution makes all callers
    /// share the same path and digest rules; `env` only formats the result.
    pub fn dataset_status(
        &self,
        console: &ConsoleSession,
        project_root: &Path,
    ) -> Vec<(String, DatasetStatus)> {
        let mut out = Vec::new();

        for (key, dataset) in &self.datasets {
            let name = inventory_key(key);
            let start = out.len();
            check_file_entries(
                console,
                &mut out,
                &name,
                &dataset.pbf,
                "pbf",
                &self.data_dir,
                project_root,
            );
            check_file_entries(
                console,
                &mut out,
                &name,
                &dataset.osc,
                "osc",
                &self.data_dir,
                project_root,
            );
            check_file_entries(
                console,
                &mut out,
                &name,
                &dataset.pmtiles,
                "pmtiles",
                &self.data_dir,
                project_root,
            );
            check_file_entries(
                console,
                &mut out,
                &name,
                &dataset.polygon,
                "polygon",
                &self.data_dir,
                project_root,
            );
            for (key, snap) in &dataset.snapshot {
                let key = inventory_key(key);
                check_file_entries(
                    console,
                    &mut out,
                    &name,
                    &snap.pbf,
                    &format!("snapshot.{key}.pbf"),
                    &self.data_dir,
                    project_root,
                );
                check_file_entries(
                    console,
                    &mut out,
                    &name,
                    &snap.osc,
                    &format!("snapshot.{key}.osc"),
                    &self.data_dir,
                    project_root,
                );
            }

            // Plain out-of-git inputs have one configured path and digest.
            // Reporting the computed digest lets the user register the pin.
            if let Some(path) = dataset.resolve_path(project_root) {
                let status = check_hash_status(
                    console,
                    &path,
                    dataset.xxh128,
                    project_root,
                    Some(dataset.tree_digest),
                );
                out.push((name, status));
            } else if out.len() == start {
                out.push((name, DatasetStatus::NoFiles));
            }
        }

        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

/// Quote keys containing separators or whitespace so a name cannot look
/// like several segments or break the row across lines.
fn inventory_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        key.to_owned()
    } else {
        format!("{key:?}")
    }
}

fn check_file_entries<E: FileEntry>(
    console: &ConsoleSession,
    out: &mut Vec<(String, DatasetStatus)>,
    dataset_name: &str,
    entries: &HashMap<String, E>,
    prefix: &str,
    data_dir: &Path,
    project_root: &Path,
) {
    for (key, entry) in entries {
        let label = format!("{dataset_name}/{prefix}.{}", inventory_key(key));
        let path = data_dir.join(entry.file());
        let status = check_hash_status(
            console,
            &path,
            entry.xxhash().map(FileDigest::value),
            project_root,
            None,
        );
        out.push((label, status));
    }
}

fn check_hash_status(
    console: &ConsoleSession,
    path: &Path,
    expected: Option<crate::preflight::Xxh128>,
    project_root: &Path,
    tree: Option<TreeDigestVersion>,
) -> DatasetStatus {
    // Check shape before hashing so a directory registered as `file` does
    // not trigger a tree walk. Bench preflight uses the same file contract.
    match std::fs::metadata(path) {
        Ok(meta) if tree.is_none() && !meta.is_file() => return DatasetStatus::NotRegularFile,
        Ok(_) => {}
        Err(_) => return DatasetStatus::Missing,
    }
    let digest = match preflight::digest::read_only_path_digest(
        console,
        path,
        project_root,
        tree.unwrap_or_default(),
    ) {
        // The digester stats the path again. A replacement between the two
        // reads can yield a tree digest, which cannot satisfy a `file` pin.
        Ok(PathDigest::Tree(_)) if tree.is_none() => return DatasetStatus::NotRegularFile,
        Ok(digest) => digest,
        Err(error) => return DatasetStatus::HashError(first_line(&error.to_string())),
    };

    match expected {
        None => DatasetStatus::Present(digest),
        Some(pin) if digest.value() == pin => DatasetStatus::Verified,
        Some(_) => DatasetStatus::HashMismatch(digest),
    }
}

fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or(message).trim().to_owned()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn paths(root: &Path, registry: &str) -> config::ResolvedPaths {
        config::ResolvedPaths {
            hostname: "test".into(),
            data_dir: root.join("data"),
            scratch_dir: root.join("scratch"),
            drives: None,
            features: Vec::new(),
            datasets: toml::from_str(registry).unwrap(),
        }
    }

    #[test]
    fn names_distinguish_entry_kinds_and_literal_separators() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("dataset_status", "inventory_labels");
        let paths = paths(
            &root,
            r#"
            [maps.pbf."osc.1"]
            file = "missing.pbf"
            [maps.osc.1]
            file = "missing.osc"
            [maps.snapshot.past.pbf.raw]
            file = "missing-snapshot.pbf"
            ["maps/osc.1".snapshot.empty]
            "#,
        );
        let rows = paths.dataset_status(console, &root);
        let labels: Vec<_> = rows.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "\"maps/osc.1\"",
                "maps/osc.1",
                "maps/pbf.\"osc.1\"",
                "maps/snapshot.past.pbf.raw",
            ]
        );
        assert!(matches!(&rows[0].1, DatasetStatus::NoFiles));
        assert!(
            rows[1..]
                .iter()
                .all(|(_, status)| matches!(status, DatasetStatus::Missing))
        );
    }

    #[test]
    fn inventory_uses_the_selected_tree_codec_only_for_plain_paths() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("dataset_status", "file_and_tree");
        let delivery = root.join("data/delivery");
        std::fs::create_dir_all(&delivery).unwrap();
        std::fs::write(delivery.join("input"), b"contents").unwrap();
        let paths = paths(
            &root,
            r#"
                [legacy]
                path = "data/delivery"
                xxh128 = "a9f65c3ec88ec2ee2a0c0985a9c55fb1"
                [mixed]
                path = "data/delivery"
                tree_digest = "v1"
                xxh128 = "6a7bfd08ada54d9bfe96cf9b44ce993a"
                [mixed.pbf.pinned]
                file = "delivery"
                xxhash = "a9f65c3ec88ec2ee2a0c0985a9c55fb1"
                [mixed.pbf.unpinned]
                file = "delivery"
                [mixed.pbf.regular]
                file = "delivery/input"
                [unpinned]
                path = "data/delivery"
                tree_digest = "v1"
                "#,
        );
        let rows = paths.dataset_status(console, &root);
        assert!(matches!(
            rows.as_slice(),
            [
                (_, DatasetStatus::Verified),
                (_, DatasetStatus::Verified),
                (_, DatasetStatus::NotRegularFile),
                (_, DatasetStatus::Present(PathDigest::File(_))),
                (_, DatasetStatus::NotRegularFile),
                (_, DatasetStatus::Present(PathDigest::Tree(tree))),
            ] if tree.to_string() == "6a7bfd08ada54d9bfe96cf9b44ce993a"
        ));
    }
}
