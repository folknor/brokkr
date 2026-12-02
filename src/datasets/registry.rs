//! Dataset file addresses, input paths and pins shared by config consumers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::{Dataset, PbfEntry};
use crate::preflight::{FileDigest, TreeDigestVersion, Xxh128};

pub(crate) const SNAPSHOT: &str = "snapshot";
/// The bench view's alias for the primary dataset and its legacy cache key.
pub(crate) const BASE_SNAPSHOT: &str = "base";

/// An OSC key as configured. Keep its spelling for bench keys and legacy
/// scratch names. Requiring or normalizing a decimal sequence would change
/// existing configuration, including keys differing only in leading zeroes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(transparent)]
pub struct SequenceKey(String);

impl From<&str> for SequenceKey {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl std::borrow::Borrow<str> for SequenceKey {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl SequenceKey {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The shared schema of an OSC, PMTiles or polygon file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredFile {
    pub file: String,
    pub xxhash: Option<FileDigest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Pbf,
    Osc,
    Pmtiles,
    Polygon,
}

impl FileKind {
    pub(crate) fn table(self) -> &'static str {
        match self {
            Self::Pbf => "pbf",
            Self::Osc => "osc",
            Self::Pmtiles => "pmtiles",
            Self::Polygon => "polygon",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FileKey<'a> {
    pub(crate) kind: FileKind,
    pub(crate) name: &'a str,
    snapshot: Option<&'a str>,
}

impl<'a> FileKey<'a> {
    /// The configured address relative to the dataset table.
    pub(crate) fn segments(self) -> Vec<&'a str> {
        let mut segments = Vec::with_capacity(4);
        if let Some(snapshot) = self.snapshot {
            segments.extend([SNAPSHOT, snapshot]);
        }
        segments.extend([self.kind.table(), self.name]);
        segments
    }
}

pub(crate) struct FileEntry<'a> {
    pub(crate) key: FileKey<'a>,
    pub(crate) file: &'a str,
    pin: Option<FileDigest>,
}

impl<'a> FileEntry<'a> {
    fn new(key: FileKey<'a>, file: &'a str, pin: Option<FileDigest>) -> Self {
        Self { key, file, pin }
    }

    fn resolve(self, data_dir: &Path) -> Input<'a> {
        // Retain literal filenames and Path::join semantics. An absolute
        // registration or one using ".." can intentionally reach other data.
        Input {
            key: Some(self.key),
            path: data_dir.join(self.file),
            pin: InputPin::File(self.pin),
        }
    }
}

/// A pin may cover one regular file or take its shape from a plain path.
pub(crate) enum InputPin {
    File(Option<FileDigest>),
    FileOrTree {
        expected: Option<Xxh128>,
        codec: TreeDigestVersion,
    },
}

impl InputPin {
    pub(crate) fn path_field(&self) -> &'static str {
        match self {
            Self::File(_) => "file",
            Self::FileOrTree { .. } => "path",
        }
    }

    pub(crate) fn pin_field(&self) -> &'static str {
        match self {
            Self::File(_) => "xxhash",
            Self::FileOrTree { .. } => "xxh128",
        }
    }

    pub(crate) fn expected(&self) -> Option<Xxh128> {
        match *self {
            Self::File(pin) => pin.map(|pin| pin.value()),
            Self::FileOrTree { expected, .. } => expected,
        }
    }

    pub(crate) fn tree(&self) -> Option<TreeDigestVersion> {
        match *self {
            Self::File(_) => None,
            Self::FileOrTree { codec, .. } => Some(codec),
        }
    }
}

/// One configured input with its native resolved path. A plain input uses
/// the dataset table itself as its address.
pub(crate) struct Input<'a> {
    pub(crate) key: Option<FileKey<'a>>,
    pub(crate) path: PathBuf,
    pub(crate) pin: InputPin,
}

struct SnapshotFiles<'a> {
    name: Option<&'a str>,
    pbf: &'a HashMap<String, PbfEntry>,
    osc: &'a HashMap<SequenceKey, RegisteredFile>,
}

impl Dataset {
    fn snapshots(&self) -> impl Iterator<Item = SnapshotFiles<'_>> {
        std::iter::once(SnapshotFiles {
            name: None,
            pbf: &self.pbf,
            osc: &self.osc,
        })
        .chain(self.snapshot.iter().map(|(name, snapshot)| SnapshotFiles {
            name: Some(name),
            pbf: &snapshot.pbf,
            osc: &snapshot.osc,
        }))
    }

    pub(crate) fn files(&self) -> impl Iterator<Item = FileEntry<'_>> {
        self.snapshots()
            .flat_map(|snapshot| {
                let pbf = snapshot.pbf.iter().map(move |(name, pbf)| {
                    let key = FileKey {
                        kind: FileKind::Pbf,
                        name,
                        snapshot: snapshot.name,
                    };
                    FileEntry::new(key, &pbf.file, pbf.xxhash)
                });
                let osc = snapshot.osc.iter().map(move |(seq, osc)| {
                    let key = FileKey {
                        kind: FileKind::Osc,
                        name: seq.as_str(),
                        snapshot: snapshot.name,
                    };
                    FileEntry::new(key, &osc.file, osc.xxhash)
                });
                pbf.chain(osc)
            })
            .chain(named_files(FileKind::Pmtiles, &self.pmtiles))
            .chain(named_files(FileKind::Polygon, &self.polygon))
    }

    pub(crate) fn inputs<'a>(
        &'a self,
        data_dir: &'a Path,
        project_root: &Path,
    ) -> impl Iterator<Item = Input<'a>> {
        // Keep the wire fields independent for compatibility. Without a
        // path, an existing bare pin stays accepted and defines no input.
        let plain = self.path.as_ref().map(|path| Input {
            key: None,
            path: project_root.join(path),
            pin: InputPin::FileOrTree {
                expected: self.xxh128,
                codec: self.tree_digest,
            },
        });
        self.files()
            .map(|entry| entry.resolve(data_dir))
            .chain(plain)
    }

    /// Registered source names used to construct retired merge-cache names.
    /// The old resolver could fall back to the primary OSC chain for a named
    /// snapshot. Keep both sets of candidates so cleanup can find old caches.
    pub(crate) fn legacy_merge_sources(&self) -> impl Iterator<Item = (&str, &Path, &SequenceKey)> {
        self.snapshots().flat_map(move |snapshot| {
            snapshot.pbf.values().flat_map(move |pbf| {
                let fallback = snapshot.name.into_iter().flat_map(|_| self.osc.keys());
                snapshot.osc.keys().chain(fallback).map(move |seq| {
                    (
                        snapshot.name.unwrap_or(BASE_SNAPSHOT),
                        Path::new(&pbf.file),
                        seq,
                    )
                })
            })
        })
    }
}

fn named_files(
    kind: FileKind,
    files: &HashMap<String, RegisteredFile>,
) -> impl Iterator<Item = FileEntry<'_>> {
    files.iter().map(move |(name, entry)| {
        let key = FileKey {
            kind,
            name,
            snapshot: None,
        };
        FileEntry::new(key, &entry.file, entry.xxhash)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    #[test]
    fn cleanup_includes_each_snapshot_and_the_retired_primary_osc_fallback() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("dataset_registry", "compatibility");
        std::fs::write(
            root.join("brokkr.toml"),
            include_str!("fixtures/registry.toml"),
        )
        .unwrap();
        let (_, config, _, _) = crate::config::load_with_sources(console, &root).unwrap();
        let paths = crate::config::resolve_paths(&config, "box", &root);
        let files = crate::clean::layout::PbfhoggLayout::new(&paths).scratch_files();
        for name in [
            "dk.osm-snapbase-osc4705-bench-merged.osm.pbf",
            "dk.osm-snapbase-osc04705-bench-merged.osm.pbf",
            "dk.osm-snapbase-oscolder.key-bench-merged.osm.pbf",
            "dk.osm-snaps1-osc99-bench-merged.osm.pbf",
            "dk.osm-snaps1-osc4705-bench-merged.osm.pbf",
        ] {
            assert!(files.contains(&paths.scratch_dir.join(name)), "{name}");
        }
    }
}
