//! Inputs outside rustc's dep-info. Use Cargo's package file list for
//! documentation and legacy build scripts, and the previous run's recorded
//! rerun-if-changed paths for scripts with explicit inputs.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use cargo::compiler::{BuildRunner, CompileMode, Unit};
use cargo::sources::path::list_files;

pub struct Inputs {
    unit: Unit,
    fingerprint: PathBuf,
    stamp: PathBuf,
    before: Option<(i64, i64)>,
}

fn changed(meta: &fs::Metadata) -> (i64, i64) {
    (meta.ctime(), meta.ctime_nsec())
}

impl Inputs {
    pub fn check(runner: &BuildRunner<'_, '_>) -> Result<Vec<Self>> {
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
            let mut input = Self {
                unit: unit.clone(),
                fingerprint,
                stamp,
                before: None,
            };
            if input.fingerprint.try_exists()? && fs::metadata(&input.fingerprint)?.len() > 0 {
                let time = changed(&fs::metadata(&input.fingerprint)?);
                let digest = match input.digest(runner.bcx.gctx) {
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
                    Some(digest) if digest.latest <= time => {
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
    pub fn finish(&self, gctx: &cargo::GlobalContext) -> Result<()> {
        if self.fingerprint.try_exists()?
            && self.before != Some(changed(&fs::metadata(&self.fingerprint)?))
        {
            self.save(&self.digest(gctx)?)?;
        }
        Ok(())
    }

    fn save(&self, digest: &Digest) -> Result<()> {
        fs::write(&self.stamp, digest.hash.finalize().as_bytes())?;
        Ok(())
    }

    fn digest(&self, gctx: &cargo::GlobalContext) -> Result<Digest> {
        let mut digest = Digest::default();
        // Another run may have replaced this unit before failing elsewhere,
        // leaving our previous stamp beside a different generation.
        let (seconds, nanos) = changed(&fs::metadata(&self.fingerprint)?);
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
            digest.add(&path, false)?;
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
    fn add(&mut self, path: &Path, recurse: bool) -> Result<()> {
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
            self.hash.update_reader(fs::File::open(path)?)?;
        } else if recurse && meta.is_dir() && self.visited.insert((meta.dev(), meta.ino())) {
            let mut entries = fs::read_dir(path)?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            entries.sort_unstable();
            for child in entries {
                self.add(&child, true)?;
            }
        }
        Ok(())
    }
}
