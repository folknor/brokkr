//! The declared render and comparison inputs behind a sluggrs result.

use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::Xxh3;

use crate::config::project_config::sluggrs::{SluggrsConfig, SluggrsSnapshot};

pub(super) struct SnapshotFonts {
    pub(super) required: Vec<PathBuf>,
    pub(super) optional: Vec<PathBuf>,
}

impl SnapshotFonts {
    pub(super) fn resolve(project_root: &Path, snapshot: &SluggrsSnapshot) -> Self {
        let resolve = |fonts: &[String]| fonts.iter().map(|path| project_root.join(path)).collect();
        Self {
            required: resolve(&snapshot.fonts),
            optional: resolve(snapshot.optional_fonts.as_deref().unwrap_or_default()),
        }
    }

    pub(super) fn fingerprint(&self, config: &SluggrsConfig) -> Option<String> {
        let policy = config.comparison_policy();
        let mut hash = Xxh3::new();
        hash.update(b"sluggrs-inputs-v1");
        hash.update(&config.width.to_be_bytes());
        hash.update(&config.height.to_be_bytes());
        hash.update(&config.pixel_diff_threshold.to_bits().to_be_bytes());
        hash.update(&policy.regression_tolerance.to_bits().to_be_bytes());
        hash.update(&[policy.pixel_fuzz_percent]);
        for (required, fonts) in [(true, &self.required), (false, &self.optional)] {
            hash.update(&(fonts.len() as u64).to_be_bytes());
            for path in fonts {
                // Native bytes keep the existing digest for UTF-8 paths.
                let bytes = path.as_os_str().as_bytes();
                hash.update(&(bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
                match font_digest(path)? {
                    Some(digest) => {
                        hash.update(&[1]);
                        hash.update(&digest.to_be_bytes());
                    }
                    None if required => return None,
                    None => hash.update(&[0]),
                }
            }
        }
        Some(format!("{:032x}", hash.digest128()))
    }
}

// Keep the renderer's optional-file semantics. An unavailable font is a
// comparable input. Special files cannot be sampled independently of the
// renderer, since a second read of a stream can consume different bytes.
fn font_digest(path: &Path) -> Option<Option<u128>> {
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return Some(None);
    };
    let meta = file.metadata().ok()?;
    let kind = meta.file_type();
    if kind.is_dir() {
        return Some(None);
    }
    if !kind.is_file() {
        return None;
    }
    // Read the length observed at open and no more: a font growing in place
    // cannot hold the sample open, and one whose length changed has no
    // stable digest. A read error stays an unavailable font, as the renderer
    // skips an optional font on any read error.
    let len = meta.len();
    let mut hash = Xxh3::new();
    let Ok(read) = io::copy(&mut (&mut file).take(len.saturating_add(1)), &mut hash) else {
        return Some(None);
    };
    (read == len).then(|| Some(hash.digest128()))
}
