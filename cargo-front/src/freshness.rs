//! Inputs outside rustc's dep-info. Use Cargo's package file list for
//! documentation and legacy build scripts, and the previous run's recorded
//! rerun-if-changed paths for scripts with explicit inputs.

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use brokkr_build_plan::Operation;
use cargo::compiler::{BuildRunner, CompileMode, Unit};
use cargo::sources::path::list_files;

/// One front-end invocation. Keep path names and traversal in each digest,
/// but share file contents across overlapping watches and package lists.
pub type Cache = HashMap<(u64, u64, i64, i64, u64), blake3::Hash>;

pub struct Inputs {
    unit: Unit,
    fingerprint: PathBuf,
    stamp: PathBuf,
    before: Option<(i64, i64)>,
}

fn changed(meta: &fs::Metadata) -> (i64, i64) {
    (meta.ctime(), meta.ctime_nsec())
}

// Cargo's dep-info reader is private. Walk only the file entries of
// EncodedDepInfo v1. Cargo validates the rest but accepts an empty list.
fn names_root(unit: &Unit, data: &[u8]) -> Option<bool> {
    fn length(bytes: &mut &[u8]) -> Option<usize> {
        Some(u32::from_le_bytes(*bytes.split_off(..4)?.first_chunk()?) as usize)
    }

    let root = unit
        .target
        .src_path()
        .path()?
        .strip_prefix(unit.pkg.root())
        .ok()?;
    let mut bytes = data.strip_prefix(&[1, 0, 0, 0, 255, 1])?;
    for _ in 0..length(&mut bytes)? {
        let kind = *bytes.split_off_first()?;
        let len = length(&mut bytes)?;
        let path = bytes.split_off(..len)?;
        if kind == 0 && path == root.as_os_str().as_encoded_bytes() {
            return Some(true);
        }
        if *bytes.split_off_first()? != 0 {
            bytes.split_off(..8)?; // File size before the checksum.
            let len = length(&mut bytes)?;
            bytes.split_off(..len)?;
        }
    }
    Some(false)
}

impl Inputs {
    pub fn check(
        runner: &BuildRunner<'_, '_>,
        operation: &Operation,
        cache: &mut Cache,
    ) -> Result<Vec<Self>> {
        let mut inputs = Vec::new();
        for unit in runner.bcx.unit_graph.keys() {
            if !unit.pkg.package_id().source_id().is_path()
                || !matches!(
                    unit.mode,
                    CompileMode::Doc | CompileMode::Docscrape | CompileMode::RunCustomBuild
                )
            {
                continue;
            }
            let fingerprint = runner.files().fingerprint_file_path(unit, "");
            let stamp = runner.files().fingerprint_file_path(unit, "brokkr-inputs-");
            let checking = unit.mode.is_doc() && operation.is_doc_check();
            if checking {
                let gctx = runner.bcx.gctx;
                let custom =
                    gctx.get_env_os("RUSTDOC").is_some() || gctx.build_config()?.rustdoc.is_some();
                // Cargo checks rustdoc's dep-info. Without it the package
                // list misses includes outside the crate and env! inputs.
                // Cargo translates any .d it finds after a run. Never let
                // it translate a previous run's file if rustdoc emits none.
                let raw = fingerprint.with_extension("d");
                if raw.try_exists()? {
                    fs::remove_file(raw)?;
                }
                let dep = runner.files().fingerprint_file_path(unit, "dep-");
                let timestamp = runner.files().timestamp_file(unit);
                // Cargo sets the translated file's mtime to the invocation
                // time. An older translation belongs to a different run.
                if fingerprint.try_exists()?
                    && (custom
                        || !gctx.cli_unstable().rustdoc_depinfo
                        || !dep.try_exists()?
                        || !timestamp.try_exists()?
                        || dep.metadata()?.modified()? != timestamp.metadata()?.modified()?
                        || names_root(unit, &fs::read(dep)?) != Some(true))
                {
                    fs::remove_file(&fingerprint)?;
                }
                if custom {
                    if stamp.try_exists()? {
                        fs::remove_file(stamp)?;
                    }
                    continue;
                }
            }
            let mut input = Self {
                unit: unit.clone(),
                fingerprint,
                stamp,
                before: None,
            };
            if input.fingerprint.try_exists()? && fs::metadata(&input.fingerprint)?.len() > 0 {
                let time = changed(&fs::metadata(&input.fingerprint)?);
                let digest = match input.digest(runner.bcx.gctx, cache) {
                    Ok(digest) => Some(digest),
                    // Cargo can be killed writing the fingerprint JSON.
                    Err(error) if error.is::<serde_json::Error>() => None,
                    Err(error) => return Err(error),
                };
                // Plain cargo can have built this unit first. Only adopt it
                // if none of the inputs changed since it wrote the fingerprint.
                let fresh = match digest {
                    Some(digest) if input.stamp.try_exists()? => {
                        fs::read(&input.stamp)? == digest.hash.finalize().as_bytes()
                    }
                    Some(digest) if !checking && digest.latest <= time => {
                        input.save(&digest)?;
                        true
                    }
                    _ => false,
                };
                if fresh {
                    input.before = Some(time);
                } else {
                    // Removing only the hash makes Cargo rerun the script
                    // but leaves the script's dependents fresh. A missing
                    // output propagates through Cargo's filesystem checks.
                    if unit.mode == CompileMode::RunCustomBuild {
                        let stdout = runner.files().build_script_run_dir(unit).join("stdout");
                        if stdout.try_exists()? {
                            fs::remove_file(stdout)?;
                        }
                    }
                    fs::remove_file(&input.fingerprint)?;
                }
            }
            inputs.push(input);
        }
        Ok(inputs)
    }

    // The script can have changed its list of inputs. Only save new
    // baselines after success. A failed or killed run can leave an old
    // digest, which costs at most another rerun.
    pub fn finish(&self, gctx: &cargo::GlobalContext, cache: &mut Cache) -> Result<()> {
        if self.fingerprint.try_exists()?
            && self.before != Some(changed(&fs::metadata(&self.fingerprint)?))
        {
            self.save(&self.digest(gctx, cache)?)?;
        }
        Ok(())
    }

    fn save(&self, digest: &Digest) -> Result<()> {
        fs::write(&self.stamp, digest.hash.finalize().as_bytes())?;
        Ok(())
    }

    fn digest(&self, gctx: &cargo::GlobalContext, cache: &mut Cache) -> Result<Digest> {
        let mut digest = Digest::default();
        // Another run may have replaced this unit before failing elsewhere,
        // leaving our previous stamp beside a different generation.
        let meta = fs::metadata(&self.fingerprint)?;
        // Moving a lint fingerprint between directories changes its ctime
        // even when Cargo left it untouched.
        let (seconds, nanos) = if self.unit.mode.is_doc() {
            (meta.mtime(), meta.mtime_nsec())
        } else {
            changed(&meta)
        };
        digest
            .hash
            .update(&seconds.to_le_bytes())
            .update(&nanos.to_le_bytes());
        let pkg = &self.unit.pkg;
        if self.unit.mode == CompileMode::RunCustomBuild {
            let json = self.fingerprint.with_extension("json");
            if json.try_exists()? {
                let fp: serde_json::Value = serde_json::from_slice(&fs::read(json)?)?;
                let mut explicit = false;
                for item in fp["local"]
                    .as_array()
                    .context("missing local fingerprints")?
                {
                    if let Some(paths) = item.get("RerunIfChanged") {
                        for path in paths["paths"].as_array().context("missing script inputs")? {
                            digest.add(
                                &pkg.root()
                                    .join(path.as_str().context("invalid script input")?),
                                true,
                                cache,
                            )?;
                        }
                        explicit = true;
                    }
                    explicit |= item.get("RerunIfEnvChanged").is_some();
                }
                if explicit {
                    return Ok(digest);
                }
            }
        }
        let mut entries: Vec<_> = list_files(pkg, gctx)?
            .into_iter()
            .map(cargo::sources::PathEntry::into_path_buf)
            .collect();
        entries.sort_unstable();
        for path in entries {
            digest.add(&path, false, cache)?;
        }
        Ok(digest)
    }
}

#[derive(Default)]
struct Digest {
    hash: blake3::Hasher,
    latest: (i64, i64),
    visited: HashSet<(u64, u64)>,
}

impl Digest {
    fn add(&mut self, path: &Path, recurse: bool, cache: &mut Cache) -> Result<()> {
        self.hash
            .update(path.as_os_str().as_encoded_bytes())
            .update(&[0]);
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", path.display())),
        };
        self.latest = self.latest.max(changed(&meta));
        if meta.is_file() {
            self.hash.update(&meta.len().to_le_bytes());
            let key = (
                meta.dev(),
                meta.ino(),
                meta.ctime(),
                meta.ctime_nsec(),
                meta.len(),
            );
            let hash = match cache.entry(key) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let mut hash = blake3::Hasher::new();
                    hash.update_reader(fs::File::open(path)?)?;
                    *entry.insert(hash.finalize())
                }
            };
            self.hash.update(hash.as_bytes());
        } else if recurse && meta.is_dir() && self.visited.insert((meta.dev(), meta.ino())) {
            let mut entries = fs::read_dir(path)?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            entries.sort_unstable();
            for child in entries {
                self.add(&child, true, cache)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    brokkr_test_scratch::declare!(SCRATCH, root = ".");

    #[test]
    fn overlapping_watches_share_file_hashes_but_keep_their_paths() -> Result<()> {
        let root = SCRATCH.dir("freshness", "overlap");
        let file = root.join("data");
        fs::write(&file, "one")?;
        let mut cache = Cache::new();
        let mut directory = Digest::default();
        directory.add(&root, true, &mut cache)?;
        let mut explicit = Digest::default();
        explicit.add(&file, true, &mut cache)?;
        assert_eq!(cache.len(), 1);
        assert_ne!(directory.hash.finalize(), explicit.hash.finalize());
        fs::write(&file, "longer")?;
        let mut changed = Digest::default();
        changed.add(&file, true, &mut cache)?;
        assert_eq!(cache.len(), 2);
        assert_ne!(changed.hash.finalize(), explicit.hash.finalize());
        Ok(())
    }
}
