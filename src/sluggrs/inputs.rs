//! The declared render and comparison inputs behind a sluggrs result.

use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use xxhash_rust::xxh3::Xxh3;

use crate::config::project_config::sluggrs::{SluggrsConfig, SluggrsSnapshot};
use crate::fs_probe::{LeafSymlinks, PathPin, Pinned, ProcCandidate};
use crate::preflight::digest::Sha256State;

use super::receipt::{FontStatus, Receipt};

/// Wall time the font samples behind one fingerprint use between them. It
/// is separate from the renderer's own limit: a render whose samples run out
/// still produces an image and a score, only without an approvable digest.
pub(super) const FONT_SAMPLING_BUDGET: Duration = Duration::from_secs(5 * 60);

/// Sampling time left across the samples of one fingerprint. It is a
/// duration rather than a deadline, so the time a render takes between two
/// samples is not charged to them.
///
/// The bound is cooperative: it is checked after every open, metadata lookup
/// and read, so a slow or large font cannot run past it by more than one
/// syscall, but a single syscall blocked on a hung filesystem is not
/// interrupted.
pub(super) struct SamplingBudget {
    remaining: Duration,
}

impl SamplingBudget {
    pub(super) fn new(total: Duration) -> Self {
        Self { remaining: total }
    }
}

/// One sample of every font, required first then optional: the SHA-256 of
/// its bytes, or `None` for an unavailable optional font.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FontSample {
    fonts: Vec<Option<String>>,
}

enum FontRead {
    Digest(String),
    Unavailable,
    /// No stable digest: a special file or a length change during the read.
    Unstable,
    Expired,
}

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

    /// Sample every font, or `None` when a required font is unavailable, a
    /// font has no stable digest, or the budget ran out. Running out is never
    /// recorded as an unavailable font.
    pub(super) fn sample(&self, budget: &mut SamplingBudget) -> Option<FontSample> {
        let deadline = Instant::now() + budget.remaining;
        let sample = self.sample_until(deadline);
        budget.remaining = deadline.saturating_duration_since(Instant::now());
        sample
    }

    fn sample_until(&self, deadline: Instant) -> Option<FontSample> {
        let mut fonts = Vec::with_capacity(self.required.len() + self.optional.len());
        for (required, paths) in [(true, &self.required), (false, &self.optional)] {
            for path in paths {
                crate::visual::engine::check_stop().ok()?;
                match font_digest(path, deadline) {
                    FontRead::Digest(digest) => fonts.push(Some(digest)),
                    FontRead::Unavailable if !required => fonts.push(None),
                    FontRead::Unavailable | FontRead::Unstable | FontRead::Expired => {
                        return None;
                    }
                }
            }
        }
        (Instant::now() < deadline).then_some(FontSample { fonts })
    }

    /// The input digest of a render: the comparison config, and for each
    /// font its path and what the renderer's receipt says it loaded. `None`
    /// when the sample disagrees with the receipt: a font brokkr read with
    /// other bytes than the renderer, or read where the renderer could not.
    ///
    /// The receipt must already have passed `Receipt::validate` against
    /// these fonts, so its entries line up with the sample's.
    pub(super) fn input_digest(
        &self,
        config: &SluggrsConfig,
        sample: &FontSample,
        receipt: &Receipt,
    ) -> Option<String> {
        if sample.fonts.len() != receipt.fonts.len() {
            return None;
        }
        let policy = config.comparison_policy();
        let mut hash = Xxh3::new();
        hash.update(b"sluggrs-inputs-v2");
        hash.update(&config.width.to_be_bytes());
        hash.update(&config.height.to_be_bytes());
        hash.update(&config.pixel_diff_threshold.to_bits().to_be_bytes());
        hash.update(&policy.regression_tolerance.to_bits().to_be_bytes());
        hash.update(&[policy.pixel_fuzz_percent]);
        hash.update(&(self.required.len() as u64).to_be_bytes());
        hash.update(&(self.optional.len() as u64).to_be_bytes());
        let paths = self.required.iter().chain(&self.optional);
        for ((path, sampled), font) in paths.zip(&sample.fonts).zip(&receipt.fonts) {
            if sampled != &font.digest {
                return None;
            }
            let bytes = path.as_os_str().as_bytes();
            hash.update(&(bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
            hash.update(&[match font.status {
                FontStatus::Loaded => 1,
                FontStatus::Skipped => 2,
                FontStatus::Error => 3,
            }]);
            match &font.digest {
                Some(digest) => {
                    hash.update(&[1]);
                    hash.update(digest.as_bytes());
                }
                None => hash.update(&[0]),
            }
        }
        Some(format!("{:032x}", hash.digest128()))
    }
}

// Keep the renderer's optional-file semantics. An unavailable font is a
// comparable input. Special files cannot be sampled independently of the
// renderer, since a second read of a stream can consume different bytes.
// The deadline is checked after each syscall and before its result is
// classified, so an open or read that returns an error only after the budget
// ran out is expiry, not an unavailable font.
//
// The path is pinned with O_PATH and only a regular inode is reopened for
// reading (fs_regular's staged pin, one syscall per stage, the reopen under
// a /proc checked to be a procfs root), so a device,
// FIFO or socket at a font path is never opened for I/O by brokkr. Only a
// pin failure that names the path itself (missing, not a directory, denied
// search, a symlink loop, too long) is an unavailable font; any other error
// says nothing about what the renderer saw and withholds the digest. Every
// reopen or verify failure withholds too: a reopen EACCES cannot be told
// apart from a denial on the /proc route, so a mode-000 font is not
// approvable, deliberately, rather than risk matching a stored absence.
fn font_digest(path: &Path, deadline: Instant) -> FontRead {
    let expired = || crate::shutdown::should_unwind() || Instant::now() >= deadline;
    let pinned = PathPin::open(path, LeafSymlinks::Follow);
    if expired() {
        return FontRead::Expired;
    }
    let pin = match pinned {
        Ok(pin) => pin,
        Err(error) => {
            return match error.raw_os_error() {
                Some(
                    libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ELOOP | libc::ENAMETOOLONG,
                ) => FontRead::Unavailable,
                _ => FontRead::Unstable,
            };
        }
    };
    let inspected = pin.inspect();
    if expired() {
        return FontRead::Expired;
    }
    let regular = match inspected {
        Ok(Pinned::Regular(regular)) => regular,
        Ok(Pinned::Other(meta)) if meta.is_dir() => return FontRead::Unavailable,
        Ok(Pinned::Other(_)) | Err(_) => return FontRead::Unstable,
    };
    // The procfs root is checked before any readable open, one stage per
    // syscall like the pin; any failure there withholds.
    let candidate = ProcCandidate::open();
    if expired() {
        return FontRead::Expired;
    }
    let Ok(candidate) = candidate else {
        return FontRead::Unstable;
    };
    let typed = candidate.check_type();
    if expired() {
        return FontRead::Expired;
    }
    let Ok(typed) = typed else {
        return FontRead::Unstable;
    };
    let root = typed.check_root();
    if expired() {
        return FontRead::Expired;
    }
    let Ok(root) = root else {
        return FontRead::Unstable;
    };
    let reopened = regular.reopen(&root);
    if expired() {
        return FontRead::Expired;
    }
    let Ok(pending) = reopened else {
        return FontRead::Unstable;
    };
    let verified = pending.verify();
    if expired() {
        return FontRead::Expired;
    }
    let Ok((mut file, meta)) = verified else {
        return FontRead::Unstable;
    };
    // Read the length observed at open and no more: a font growing in place
    // cannot hold the sample open, and one whose length changed has no
    // stable digest. A read error stays an unavailable font, as the renderer
    // skips an optional font on any read error; the receipt check withholds
    // the digest when the renderer read it.
    let len = meta.len();
    let mut limited = (&mut file).take(len.saturating_add(1));
    let mut hash = Sha256State::new();
    let mut read = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let chunk = limited.read(&mut buf);
        if expired() {
            return FontRead::Expired;
        }
        match chunk {
            Ok(0) => break,
            Ok(n) => {
                hash.update(&buf[..n]);
                read += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return FontRead::Unavailable,
        }
    }
    if read == len {
        FontRead::Digest(hash.finish().to_string())
    } else {
        FontRead::Unstable
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn config() -> SluggrsConfig {
        SluggrsConfig {
            width: 4,
            height: 3,
            pixel_diff_threshold: 0.5,
            regression_tolerance: None,
            pixel_fuzz_percent: None,
            snapshots: Vec::new(),
        }
    }

    fn receipt(optional: &str) -> Receipt {
        let json = format!(
            r#"{{"version":1,"digest_algorithm":"sha256","id":"s","width":4,"height":3,
            "renderer":{{"adapter":"GPU","backend":"Vulkan"}},
            "fonts":[{{"path":"/f/a.ttf","optional":false,"status":"loaded","digest":"{DIGEST}"}},
            {optional}]}}"#
        );
        serde_json::from_str(&json).expect("receipt")
    }

    #[test]
    fn the_digest_binds_what_the_renderer_loaded() {
        let fonts = SnapshotFonts {
            required: vec![PathBuf::from("/f/a.ttf")],
            optional: vec![PathBuf::from("/f/b.ttf")],
        };
        let config = config();
        let skipped =
            receipt(r#"{"path":"/f/b.ttf","optional":true,"status":"skipped","digest":null}"#);
        let loaded = receipt(&format!(
            r#"{{"path":"/f/b.ttf","optional":true,"status":"loaded","digest":"{DIGEST}"}}"#
        ));
        let faceless = receipt(&format!(
            r#"{{"path":"/f/b.ttf","optional":true,"status":"skipped","digest":"{DIGEST}"}}"#
        ));
        let absent = FontSample {
            fonts: vec![Some(DIGEST.into()), None],
        };
        let present = FontSample {
            fonts: vec![Some(DIGEST.into()), Some(DIGEST.into())],
        };

        let skipped_digest = fonts.input_digest(&config, &absent, &skipped).unwrap();
        let loaded_digest = fonts.input_digest(&config, &present, &loaded).unwrap();
        let faceless_digest = fonts.input_digest(&config, &present, &faceless).unwrap();
        assert_ne!(skipped_digest, loaded_digest);
        assert_ne!(loaded_digest, faceless_digest);

        // brokkr and the renderer disagree on whether the font was readable.
        assert!(fonts.input_digest(&config, &present, &skipped).is_none());
        assert!(fonts.input_digest(&config, &absent, &loaded).is_none());
        let other = FontSample {
            fonts: vec![Some("0".repeat(64)), Some(DIGEST.into())],
        };
        assert!(fonts.input_digest(&config, &other, &loaded).is_none());
    }

    #[test]
    fn an_expired_budget_is_not_an_unavailable_font() {
        let font = std::env::current_dir().expect("cwd").join("Cargo.toml");
        assert!(matches!(
            font_digest(&font, Instant::now()),
            FontRead::Expired
        ));
        let missing = Path::new("/nonexistent/brokkr-font.ttf");
        assert!(matches!(
            font_digest(missing, Instant::now()),
            FontRead::Expired
        ));
        let later = Instant::now() + Duration::from_secs(60);
        assert!(matches!(font_digest(missing, later), FontRead::Unavailable));
        assert!(matches!(font_digest(&font, later), FontRead::Digest(_)));
    }

    #[test]
    fn special_files_withhold_and_directories_are_unavailable() {
        let later = Instant::now() + Duration::from_secs(60);
        let cwd = std::env::current_dir().expect("cwd");
        assert!(matches!(font_digest(&cwd, later), FontRead::Unavailable));
        assert!(matches!(
            font_digest(Path::new("/dev/null"), later),
            FontRead::Unstable
        ));
        let not_dir = cwd.join("Cargo.toml").join("font.ttf");
        assert!(matches!(
            font_digest(&not_dir, later),
            FontRead::Unavailable
        ));
    }
}
