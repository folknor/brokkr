//! Non-failing dataset inventory and content-pin status for environment reports.
//! Each report shares one digest session. Unless asked to hash, it reads no
//! dataset contents and reports only what the hash cache already knows.

use std::path::Path;

use crate::config;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::preflight::PathDigest;
use crate::preflight::digest::{CacheMiss, DigestWork};

use super::registry::Input;

/// Whether a configured dataset path exists and passes its content pin.
pub enum DatasetStatus {
    /// The configured content pin matches.
    Verified,
    /// The input exists but has no configured pin; contains its digest.
    Present(PathDigest),
    /// The input exists but differs from its configured pin.
    HashMismatch(PathDigest),
    /// The input exists, but its digest is not cached and was not computed.
    NotHashed,
    /// The configured input path is missing.
    Missing,
    /// The path could not be inspected.
    InspectError(String),
    /// A `file` entry points to something other than a regular file.
    NotRegularFile,
    /// The input digest could not be computed.
    HashError(String),
    /// The dataset has no file entries or plain input path.
    NoFiles,
}

impl config::ResolvedPaths {
    /// Inventory the selected host's registry in display order.
    pub(crate) fn dataset_status(
        &self,
        console: &ConsoleSession,
        project_root: &Path,
        on_miss: CacheMiss,
    ) -> Vec<(String, DatasetStatus)> {
        let mut rows = Vec::new();
        for (name, dataset) in &self.datasets {
            let label = inventory_key(name);
            let start = rows.len();
            for input in dataset.inputs(&self.data_dir, project_root) {
                let label = match input.key {
                    Some(key) => {
                        let suffix = key
                            .segments()
                            .into_iter()
                            .map(inventory_key)
                            .collect::<Vec<_>>()
                            .join(".");
                        format!("{label}/{suffix}")
                    }
                    None => label.clone(),
                };
                rows.push((label, Some(input)));
            }
            if rows.len() == start {
                rows.push((label, None));
            }
        }

        rows.sort_by(|a, b| a.0.cmp(&b.0));
        if rows.iter().all(|(_, input)| input.is_none()) {
            return rows
                .into_iter()
                .map(|(label, _)| (label, DatasetStatus::NoFiles))
                .collect();
        }
        let mut work = DigestWork::inventory(project_root, on_miss);
        let statuses = rows
            .into_iter()
            .map(|(label, input)| {
                let status = input
                    .as_ref()
                    .map_or(DatasetStatus::NoFiles, |input| check(input, &mut work));
                (label, status)
            })
            .collect();
        // An interrupted report keeps the digests it finished.
        work.save(console);
        statuses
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

fn check(input: &Input<'_>, work: &mut DigestWork) -> DatasetStatus {
    if let Err(error) = work.check_interrupt() {
        return hash_error(error);
    }
    let meta = match std::fs::metadata(&input.path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return DatasetStatus::Missing;
        }
        Err(error) => return DatasetStatus::InspectError(error.to_string()),
    };
    let tree = input.pin.tree();
    let result = if meta.is_file() {
        work.file(&input.path).map(PathDigest::File)
    } else if let Some(codec) = tree {
        if !meta.is_dir() {
            return DatasetStatus::HashError(
                "input is neither a regular file nor a directory".into(),
            );
        }
        work.tree(&input.path, codec).map(PathDigest::Tree)
    } else {
        return DatasetStatus::NotRegularFile;
    };
    let digest = match result {
        Ok(digest) => digest,
        Err(_) if work.take_skipped() => return DatasetStatus::NotHashed,
        Err(error) => return hash_error(error),
    };

    match input.pin.expected() {
        None => DatasetStatus::Present(digest),
        Some(pin) if digest.value() == pin => DatasetStatus::Verified,
        Some(_) => DatasetStatus::HashMismatch(digest),
    }
}

fn hash_error(error: DevError) -> DatasetStatus {
    let message = match error {
        DevError::Preflight(reasons) => reasons.join("\n"),
        error => error.to_string(),
    };
    DatasetStatus::HashError(message.lines().map(str::trim).collect::<Vec<_>>().join(" "))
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
        let root = crate::test_scratch::SCRATCH.dir("dataset_status", "inventory_labels");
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
        let rows = paths.dataset_status(&ConsoleSession::new(), &root, CacheMiss::Hash);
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
    fn inventory_distinguishes_missing_paths_and_preserves_digest_errors() {
        let root = crate::test_scratch::SCRATCH.dir("dataset_status", "errors");
        std::fs::create_dir_all(root.join("data/empty")).unwrap();
        std::os::unix::fs::symlink("loop", root.join("data/loop")).unwrap();
        let paths = paths(
            &root,
            r#"
                [empty]
                path = "data/empty"
                [loop.pbf.raw]
                file = "loop"
                [missing]
                path = "data/missing"
                "#,
        );
        let rows = paths.dataset_status(&ConsoleSession::new(), &root, CacheMiss::Hash);
        assert!(matches!(
            &rows[0].1,
            DatasetStatus::HashError(why) if why.contains("empty directory")
                && why.contains("A directory with no files")
        ));
        assert!(matches!(&rows[1].1, DatasetStatus::InspectError(_)));
        assert!(matches!(&rows[2].1, DatasetStatus::Missing));
    }

    #[test]
    fn inventory_uses_the_selected_tree_codec_only_for_plain_paths() {
        let root = crate::test_scratch::SCRATCH.dir("dataset_status", "file_and_tree");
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
        let rows = paths.dataset_status(&ConsoleSession::new(), &root, CacheMiss::Hash);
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
