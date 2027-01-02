//! The inputs to one successful convention scan. Replay through the locked
//! snapshot so later phases and the final markdown check see the same reads.
//! Stop at the first difference: subsequent probes may no longer apply.

use super::*;
use crate::test_code::Root;
use serde::{Deserialize, Serialize};

type Digest = String;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScanReads {
    inventory: Digest,
    reads: Vec<ReadOp>,
    #[serde(skip)]
    seen: HashSet<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
enum ReadOp {
    File(PathBuf, Option<Digest>),
    Presence(PathBuf, bool),
    Repaired(PathBuf),
    Text(PathBuf, usize, usize, Option<Digest>),
    Roots(Digest),
    Source(PathBuf, usize, Option<(PathBuf, Digest)>),
}

fn digest(bytes: &[u8]) -> Digest {
    blake3::hash(bytes).to_string()
}

fn paths<'a>(items: impl Iterator<Item = &'a Path>) -> Digest {
    let mut hash = blake3::Hasher::new();
    for path in items {
        hash.update(path.as_os_str().as_encoded_bytes())
            .update(&[0]);
    }
    hash.finalize().to_string()
}

fn inventory(tree: &TreeSnapshot) -> Digest {
    paths(std::iter::once(tree.root()).chain(tree.files().iter().map(PathBuf::as_path)))
}

fn roots_digest(roots: &[Root]) -> Digest {
    paths(roots.iter().flat_map(|r| {
        [
            r.path.as_path(),
            Path::new(if r.test { "test" } else { "prod" }),
        ]
    }))
}

fn source_key(source: &Source) -> Option<Option<(PathBuf, Digest)>> {
    match source {
        Source::Absent => Some(None),
        Source::Present { canon, bytes } => Some(Some((canon.clone(), digest(bytes)))),
        Source::Unsupported(_) | Source::Unreadable(_) => None,
    }
}

impl ScanReads {
    pub(crate) fn matches(&self, tree: &TreeSnapshot) -> bool {
        let same = inventory(tree) == self.inventory
            && self.reads.iter().all(|op| {
                if crate::shutdown::should_unwind() {
                    return false;
                }
                match op {
                    ReadOp::File(path, key) => tree
                        .read_file(path)
                        .is_ok_and(|v| v.as_deref().map(digest) == *key),
                    ReadOp::Presence(path, present) => {
                        tree.presence(path).is_ok_and(|v| v == *present)
                    }
                    ReadOp::Repaired(path) => matches!(tree.unfinished_repair(path), Ok(None)),
                    ReadOp::Text(path, max, probe, key) => tree
                        .read_bounded_text(path, *max, *probe)
                        .is_ok_and(|v| v.as_deref().map(digest) == *key),
                    ReadOp::Roots(key) => {
                        let roots = crate::test_code::workspace_roots(&tree.console, tree.root());
                        let same = roots.as_ref().is_ok_and(|r| roots_digest(r) == *key);
                        // On a miss the classifier must see this very answer,
                        // including a metadata failure or interruption.
                        tree.replay_roots.replace(Some(roots));
                        same
                    }
                    ReadOp::Source(path, max, key) => {
                        source_key(&tree.resolve_source(path, *max)).as_ref() == Some(key)
                    }
                }
            });
        if same {
            tree.replay_roots.take();
        }
        same
    }

    /// Only for a clean gremlin scan. Every byte string it read is free
    /// of banned characters and so also needs no replacement.
    pub(crate) fn clean_files(&self) -> HashSet<&str> {
        self.reads
            .iter()
            .filter_map(|op| match op {
                ReadOp::File(_, Some(key)) => Some(key.as_str()),
                _ => None,
            })
            .collect()
    }
}

impl TreeSnapshot {
    pub(crate) fn begin_scan(&self) {
        self.record.replace(Some(ScanReads {
            inventory: inventory(self),
            reads: Vec::new(),
            seen: HashSet::new(),
        }));
    }

    pub(crate) fn end_scan(&self) -> Option<ScanReads> {
        self.record.take()
    }

    fn note(&self, op: impl FnOnce() -> Option<ReadOp>) {
        let mut record = self.record.borrow_mut();
        let Some(scan) = record.as_mut() else { return };
        // Falling back is cheaper than growing an unbounded worker record.
        if let Some(op) = op()
            && scan.reads.len() < 65_536
        {
            scan.reads.push(op);
        } else {
            *record = None;
        }
    }

    pub(crate) fn workspace_roots(&self, console: &ConsoleSession) -> Result<Vec<Root>, DevError> {
        let roots = self
            .replay_roots
            .take()
            .unwrap_or_else(|| crate::test_code::workspace_roots(console, self.root()))?;
        self.note(|| Some(ReadOp::Roots(roots_digest(&roots))));
        Ok(roots)
    }

    pub(crate) fn presence(&self, rel: &Path) -> Result<bool, DevError> {
        let present = self.observe(rel)?.is_some();
        // A path can match hundreds of selectors. The snapshot observes
        // it once and answers all later presence queries from that cache.
        let first = self
            .record
            .borrow_mut()
            .as_mut()
            .is_some_and(|scan| !scan.seen.contains(rel) && scan.seen.insert(rel.to_owned()));
        if first {
            self.note(|| Some(ReadOp::Presence(rel.to_owned(), present)));
        }
        Ok(present)
    }

    pub(crate) fn read_file(&self, rel: &Path) -> Result<Option<Arc<[u8]>>, DevError> {
        let result = self.file_bytes(rel);
        self.note(|| {
            Some(ReadOp::File(
                rel.to_owned(),
                result.as_ref().ok()?.as_deref().map(digest),
            ))
        });
        result
    }

    pub(crate) fn read_bounded_text(
        &self,
        rel: &Path,
        max: usize,
        probe: usize,
    ) -> Result<Option<Arc<[u8]>>, DevError> {
        let bytes = self.bounded_text(rel, max, probe)?;
        self.note(|| {
            Some(ReadOp::Text(
                rel.to_owned(),
                max,
                probe,
                bytes.as_deref().map(digest),
            ))
        });
        Ok(bytes)
    }

    pub(crate) fn resolve_source(&self, path: &Path, max: usize) -> Source {
        let source = self.source(path, max);
        self.note(|| Some(ReadOp::Source(path.to_owned(), max, source_key(&source)?)));
        source
    }

    pub(crate) fn unfinished_repair(&self, rel: &Path) -> Result<Option<io::Error>, DevError> {
        let result = self.pending_repair(rel)?;
        self.note(|| result.is_none().then(|| ReadOp::Repaired(rel.to_owned())));
        Ok(result)
    }
}
