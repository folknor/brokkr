//! The declared render and comparison inputs behind a sluggrs result.

use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use xxhash_rust::xxh3::Xxh3;

use crate::config::project_config::sluggrs::{SluggrsConfig, SluggrsSnapshot};
use crate::fs_probe::{LeafSymlinks, PathPin, Pinned, ProcCandidate};

/// Wall time the font samples behind one fingerprint use between them. It
/// is separate from the renderer's own limit: a render whose samples run out
/// still produces an image and a score, only without an approvable digest.
pub(super) const FONT_SAMPLING_BUDGET: Duration = Duration::from_secs(5 * 60);

/// The renderer's diagnostic for an optional font it could not read.
const OPTIONAL_SKIP_PREFIX: &[u8] = b"optional font skipped: ";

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

/// One fingerprint and the optional fonts it recorded as unavailable.
#[derive(PartialEq, Eq)]
pub(super) struct FontSample {
    pub(super) digest: String,
    optional_absent: Vec<bool>,
}

enum FontRead {
    Digest(u128),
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

    /// The input fingerprint, or `None` when a required font is unavailable,
    /// a font has no stable digest, or the budget ran out. Running out is
    /// never recorded as an unavailable font.
    pub(super) fn fingerprint(
        &self,
        config: &SluggrsConfig,
        budget: &mut SamplingBudget,
    ) -> Option<FontSample> {
        let deadline = Instant::now() + budget.remaining;
        let sample = self.sample(config, deadline);
        budget.remaining = deadline.saturating_duration_since(Instant::now());
        sample
    }

    fn sample(&self, config: &SluggrsConfig, deadline: Instant) -> Option<FontSample> {
        let policy = config.comparison_policy();
        let mut hash = Xxh3::new();
        hash.update(b"sluggrs-inputs-v1");
        hash.update(&config.width.to_be_bytes());
        hash.update(&config.height.to_be_bytes());
        hash.update(&config.pixel_diff_threshold.to_bits().to_be_bytes());
        hash.update(&policy.regression_tolerance.to_bits().to_be_bytes());
        hash.update(&[policy.pixel_fuzz_percent]);
        let mut optional_absent = Vec::with_capacity(self.optional.len());
        for (required, fonts) in [(true, &self.required), (false, &self.optional)] {
            hash.update(&(fonts.len() as u64).to_be_bytes());
            for path in fonts {
                // Native bytes keep the existing digest for UTF-8 paths.
                let bytes = path.as_os_str().as_bytes();
                hash.update(&(bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
                match font_digest(path, deadline) {
                    FontRead::Digest(digest) => {
                        hash.update(&[1]);
                        hash.update(&digest.to_be_bytes());
                        if !required {
                            optional_absent.push(false);
                        }
                    }
                    FontRead::Unavailable if !required => {
                        hash.update(&[0]);
                        optional_absent.push(true);
                    }
                    FontRead::Unavailable | FontRead::Unstable | FontRead::Expired => {
                        return None;
                    }
                }
            }
        }
        (Instant::now() < deadline).then(|| FontSample {
            digest: format!("{:032x}", hash.digest128()),
            optional_absent,
        })
    }

    /// Whether the renderer's skip diagnostics contradict the optional fonts
    /// a sample recorded as unavailable. The renderer prints one stderr line
    /// per optional font it could not read, so the lines must name, byte for
    /// byte and in argument order, exactly the fonts the sample found
    /// unavailable.
    ///
    /// This only withholds a digest, never grants one: a renderer that skips
    /// a font the samples read and prints no line, or reads different bytes
    /// than they did, is not caught. An exact account of what the renderer
    /// loaded has to come from a receipt the renderer writes. A path holding
    /// a line feed, or an unavailable path that appears more than once,
    /// cannot be matched to one argument and always vetoes.
    pub(super) fn skips_contradict(&self, sample: &FontSample, stderr: &[u8]) -> bool {
        let mut expected = Vec::new();
        for (index, (path, &absent)) in self
            .optional
            .iter()
            .zip(&sample.optional_absent)
            .enumerate()
        {
            let bytes = path.as_os_str().as_bytes();
            if bytes.contains(&b'\n') {
                return true;
            }
            if absent {
                let repeated = self
                    .optional
                    .iter()
                    .enumerate()
                    .any(|(other, candidate)| other != index && candidate == path);
                if repeated {
                    return true;
                }
                expected.push(bytes);
            }
        }
        let skipped: Vec<&[u8]> = stderr
            .split(|&byte| byte == b'\n')
            .filter_map(|line| line.strip_prefix(OPTIONAL_SKIP_PREFIX))
            .collect();
        skipped != expected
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
    let expired = || Instant::now() >= deadline;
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
    // skips an optional font on any read error; the caller's skip check
    // withholds the digest when the renderer disagrees.
    let len = meta.len();
    let mut limited = (&mut file).take(len.saturating_add(1));
    let mut hash = Xxh3::new();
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
        FontRead::Digest(hash.digest128())
    } else {
        FontRead::Unstable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fonts(optional: &[&str]) -> SnapshotFonts {
        SnapshotFonts {
            required: Vec::new(),
            optional: optional.iter().map(PathBuf::from).collect(),
        }
    }

    fn sample(absent: &[bool]) -> FontSample {
        FontSample {
            digest: String::new(),
            optional_absent: absent.to_vec(),
        }
    }

    #[test]
    fn skip_lines_must_name_exactly_the_unavailable_fonts() {
        let fonts = fonts(&["/f/a.ttf", "/f/b.ttf"]);
        let absent_b = sample(&[false, true]);
        let stderr = b"warn: noise\noptional font skipped: /f/b.ttf\n";
        assert!(!fonts.skips_contradict(&absent_b, stderr));
        assert!(fonts.skips_contradict(&absent_b, b""));
        assert!(fonts.skips_contradict(&sample(&[false, false]), stderr));
        let both = b"optional font skipped: /f/b.ttf\noptional font skipped: /f/a.ttf\n";
        assert!(fonts.skips_contradict(&sample(&[true, true]), both));
        assert!(!fonts.skips_contradict(&sample(&[false, false]), b"other\n"));
    }

    #[test]
    fn ambiguous_paths_always_veto() {
        let repeated = fonts(&["/f/a.ttf", "/f/b.ttf", "/f/a.ttf"]);
        let stderr = b"optional font skipped: /f/a.ttf\n";
        assert!(repeated.skips_contradict(&sample(&[true, false, false]), stderr));
        assert!(!repeated.skips_contradict(&sample(&[false, false, false]), b""));
        let newline = fonts(&["/f/a\noptional font skipped: /f/b.ttf"]);
        assert!(newline.skips_contradict(&sample(&[false]), b""));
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
