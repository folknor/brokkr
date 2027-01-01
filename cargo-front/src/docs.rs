//! Cargo gives all documentation variants of a package one directory.
//! Lend it just the selected targets' records for one diagnostic build.
//! Cargo still judges freshness and replays the diagnostics itself.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use brokkr_build_plan::Plan;
use cargo::compiler::BuildRunner;

pub struct Variants(HashMap<u64, Variant>);

struct Variant {
    saved: PathBuf,
    fingerprint: PathBuf,
    records: Vec<PathBuf>,
    page: PathBuf,
    lint: bool,
    parked: bool,
}

impl Variants {
    pub fn new(runner: &BuildRunner<'_, '_>, plan: &Plan) -> Result<Self> {
        let mut variants = HashMap::new();
        let files = runner.files();
        for unit in runner
            .bcx
            .unit_graph
            .keys()
            .filter(|unit| unit.mode.is_doc())
        {
            let index = runner.bcx.unit_to_index[unit].0;
            let position = plan
                .units
                .binary_search_by_key(&index, |u| u.index)
                .ok()
                .context("missing documentation unit")?;
            let planned = &plan.units[position];
            let Some(dir) = &planned.doc_variant else {
                continue;
            };
            let fingerprint = files.fingerprint_file_path(unit, "");
            let records = vec![
                fingerprint.with_extension("json"),
                files.timestamp_file(unit),
                files.message_cache_path(unit),
                files.fingerprint_file_path(unit, "dep-"),
            ];
            variants.insert(
                index,
                Variant {
                    saved: dir.join("fingerprint"),
                    fingerprint,
                    records,
                    page: planned
                        .outputs
                        .first()
                        .context("missing rustdoc output")?
                        .path
                        .clone(),
                    lint: unit.rustdocflags.iter().any(|arg| arg == "--check"),
                    parked: false,
                },
            );
        }
        Ok(Self(variants))
    }

    pub fn saved(&self, index: u64, path: PathBuf) -> Result<PathBuf> {
        match self.0.get(&index) {
            Some(variant) => variant.path(&path),
            None => Ok(path),
        }
    }

    pub fn restore(&mut self, target: &Path) -> Result<()> {
        for variant in self.0.values_mut() {
            variant.restore(target)?;
        }
        Ok(())
    }

    pub fn save(&self, success: bool) -> Result<()> {
        for variant in self.0.values() {
            variant.save(success)?;
        }
        Ok(())
    }
}

impl Variant {
    fn path(&self, path: &Path) -> Result<PathBuf> {
        Ok(self
            .saved
            .join(path.file_name().context("missing fingerprint name")?))
    }

    fn restore(&mut self, target: &Path) -> Result<()> {
        let shared = self
            .fingerprint
            .parent()
            .context("missing fingerprint directory")?;
        fs::create_dir_all(&self.saved)?;
        fs::create_dir_all(shared)?;
        // Never associate a normal render's hash with a missing page that
        // we are about to replace. Keep an intact site fresh across a lint.
        let rendered = rendered(&self.page)?;
        if self.lint && rendered && self.fingerprint.try_exists()? {
            let parked = self.saved.join("render");
            fs::create_dir_all(&parked)?;
            self.transfer(shared, &parked)?;
            self.parked = true;
        }
        remove(&self.fingerprint)?;
        if self.lint {
            ensure_page(target, &self.page)?;
        } else if !rendered {
            remove(&self.path(&self.fingerprint)?)?;
        }
        self.transfer(&self.saved, shared)
    }

    fn save(&self, success: bool) -> Result<()> {
        let shared = self
            .fingerprint
            .parent()
            .context("missing fingerprint directory")?;
        if success {
            self.transfer(shared, &self.saved)?;
        } else {
            remove(&self.fingerprint)?;
        }
        if self.parked {
            self.transfer(&self.saved.join("render"), shared)?;
        }
        Ok(())
    }

    // A nonempty fingerprint commits a set. Withdraw it before moving any
    // files and publish it last in both directions. A kill costs a rerun.
    fn transfer(&self, from: &Path, to: &Path) -> Result<()> {
        let name = self
            .fingerprint
            .file_name()
            .context("missing fingerprint name")?;
        let pending = self.saved.join("pending");
        let valid = move_if_present(&from.join(name), &pending)?;
        for path in &self.records {
            let file = path.file_name().context("missing record name")?;
            let dest = to.join(file);
            remove(&dest)?;
            if valid {
                move_if_present(&from.join(file), &dest)?;
            }
        }
        if valid {
            fs::rename(pending, to.join(name))?;
        }
        Ok(())
    }
}

const PLACEHOLDER: &[u8] = b"<!-- brokkr rustdoc --check -->\n";

fn rendered(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file()
            && (meta.len() != PLACEHOLDER.len() as u64 || fs::read(path)? != PLACEHOLDER)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn move_if_present(from: &Path, to: &Path) -> io::Result<bool> {
    match fs::rename(from, to) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

// Cargo checks only existence here. Dependency times come from the
// variant's .timestamp. Never rewrite or retime a renderer's page.
fn ensure_page(target: &Path, page: &Path) -> Result<()> {
    let relative = page.strip_prefix(target)?;
    ensure!(relative.file_name().is_some_and(|s| s == "index.html"));
    let mut dir = File::open(target)?;
    for part in relative
        .parent()
        .context("missing doc directory")?
        .components()
    {
        let Component::Normal(name) = part else {
            anyhow::bail!("invalid rustdoc output")
        };
        let path = descriptor_path(&dir).join(name);
        match fs::create_dir(&path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error.into()),
            _ => {}
        }
        dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
    }
    match File::create_new(descriptor_path(&dir).join("index.html")) {
        Ok(mut file) => file.write_all(PLACEHOLDER)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn descriptor_path(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    brokkr_test_scratch::declare!(SCRATCH, root = ".");

    #[test]
    fn placeholders_never_follow_output_links() -> Result<()> {
        let root = SCRATCH.dir("docs", "links");
        let outside = root.join("outside");
        let target = root.join("target");
        fs::create_dir_all(target.join("doc"))?;
        fs::create_dir(&outside)?;
        let krate = target.join("doc/sample");
        let page = krate.join("index.html");
        symlink(&outside, &krate)?;
        assert!(ensure_page(&target, &page).is_err());
        assert!(!outside.join("index.html").exists());
        fs::remove_file(&krate)?;
        fs::create_dir(&krate)?;
        symlink(outside.join("index.html"), &page)?;
        ensure_page(&target, &page)?;
        assert!(!outside.join("index.html").exists());
        Ok(())
    }
}
