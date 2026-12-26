//! The embedded `brokkr-launch` executable and its copy on disk.
//!
//! `build.rs` compiles `helper_main.rs` with no ELF interpreter and hands the
//! bytes to this crate. brokkr writes them, once, to a path named by their
//! digest under the per-user launch directory, so the helper a brokkr runs is
//! always the one it was built with, and no install step can leave a stale
//! one behind.

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};

use super::protocol::HELPER_NAME;
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::maintenance::{Candidate, Location, Scan};
use crate::runnables::{Staging, ensure_cache_dir};

#[cfg(launch_helper)]
static BYTES: &[u8] = include_bytes!(env!("BROKKR_LAUNCH_HELPER"));

const HELPERS_DIR: &str = "helper";

/// The digest an explicit clean must keep. With no embedded helper there
/// is no current digest to use as the basis for pruning the cache.
fn current_digest() -> Option<String> {
    #[cfg(launch_helper)]
    {
        Some(digest_name(BYTES))
    }
    #[cfg(not(launch_helper))]
    {
        None
    }
}

fn digest_name(bytes: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
}

fn is_digest_dir_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Exclusive publication authority for a single helper cache.
pub(crate) struct Publication<'a> {
    helpers: &'a Path,
    _lock: std::fs::File,
}

impl<'a> Publication<'a> {
    fn lock(helpers: &'a Path) -> Result<Self, DevError> {
        use std::os::unix::fs::OpenOptionsExt as _;

        let path = helpers.join(".publish.lock");
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| DevError::io_at("cannot open helper publication lock", &path, e))?;
        lock.lock()
            .map_err(|e| DevError::io_at("cannot acquire helper publication lock", &path, e))?;
        Ok(Self {
            helpers,
            _lock: lock,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        self.helpers
    }
}

/// Explicit clean prunes obsolete digests under its fresh global hold.
pub(crate) fn scan_obsolete(scan: &mut Scan<'_>, launch: &Location) {
    if let Some(current) = current_digest() {
        scan.matching(
            &launch.join(HELPERS_DIR),
            Candidate::ObsoleteHelper,
            |name, kind| kind.is_dir() && name != current.as_str() && is_digest_dir_name(name),
        );
    }
}

/// The path of this brokkr's helper, written there first if absent.
pub(crate) fn path(console: &ConsoleSession) -> Result<PathBuf, DevError> {
    #[cfg(not(launch_helper))]
    {
        Err(DevError::Refused(format!(
            "brokkr-launch is not built for this platform (it needs {}), so brokkr \
             cannot launch programs through cargo here",
            super::protocol::HELPER_PLATFORM
        )))
    }
    #[cfg(launch_helper)]
    {
        let base = crate::user_dirs::launch_dir().ok_or_else(|| {
            DevError::Config("cannot place brokkr-launch: $HOME is not set".into())
        })?;
        install_at(console, &base, BYTES)
    }
}

/// Write `bytes` to `base/helper/DIGEST/brokkr-launch`, executable, unless an
/// regular file with matching bytes and permissions is already there.
#[cfg_attr(not(launch_helper), allow(dead_code))]
fn install_at(console: &ConsoleSession, base: &Path, bytes: &[u8]) -> Result<PathBuf, DevError> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(base)
        .map_err(|e| DevError::io_at("cannot create launch cache", base, e))?;
    let helpers = base.join(HELPERS_DIR);
    ensure_cache_dir(&helpers)?;
    let dir = helpers.join(digest_name(bytes));
    // The publication lock serializes helper writers. Reuse and launch by
    // path assume other processes leave this per-user cache alone.
    ensure_cache_dir(&dir)?;
    let file = dir.join(HELPER_NAME);
    let matches = || {
        let Ok(Some((installed, meta))) = open_regular(&file, LeafSymlinks::Reject) else {
            return false;
        };
        let mut on_disk = Vec::new();
        meta.permissions().mode() & 0o7777 == 0o755
            && meta.len() == bytes.len() as u64
            && installed
                .take(meta.len() + 1)
                .read_to_end(&mut on_disk)
                .is_ok()
            && on_disk == bytes
    };
    let publication = match Publication::lock(&helpers) {
        Ok(lock) => lock,
        // A valid copy can still be reused when the cache is read-only.
        Err(_) if matches() => return Ok(file),
        Err(e) => return Err(e),
    };
    remove_staging(console, &publication);
    if matches() {
        return Ok(file);
    }
    // Use the same private stage as executable snapshots. The ordinary
    // atomic writer creates stages with 0666 less umask and requires a file
    // fsync. This rebuildable copy needs private creation, an explicit
    // executable mode and atomic visibility under the publication lock.
    let (staging, mut copy) = Staging::create(console, &dir)?;
    copy.write_all(bytes)
        .map_err(|e| DevError::io_at("cannot write staged launch helper", staging.path(), e))?;
    copy.set_permissions(std::fs::Permissions::from_mode(0o755))
        .map_err(|e| DevError::io_at("cannot set launch helper permissions", staging.path(), e))?;
    staging.publish(&copy, &file)?;
    Ok(file)
}

/// Sweep only helper staging files, while the publication lock is held.
/// The maintenance scanner reports partial listings and file-type errors.
#[cfg_attr(not(launch_helper), allow(dead_code))]
fn remove_staging(console: &ConsoleSession, publication: &Publication<'_>) {
    crate::maintenance::recover_files(console, publication, |scan, root| {
        scan.entries(
            root,
            |name, kind| kind.is_dir() && is_digest_dir_name(name),
            |scan, digest, _, _| {
                scan.matching(digest, Candidate::Leftover, |name, kind| {
                    kind.is_file()
                        && name
                            .strip_prefix(".staging-")
                            .is_some_and(crate::maintenance::is_number_pair)
                });
            },
        );
    })
    .report("launch helper staging scan", |message| {
        console.warn(message);
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_copy_is_content_addressed_and_repaired() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = crate::test_scratch::SCRATCH.dir("launch", "helper");
        let first = install_at(console, &base, b"helper bytes").unwrap();
        assert_eq!(first.file_name().unwrap(), HELPER_NAME);
        assert_eq!(install_at(console, &base, b"helper bytes").unwrap(), first);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&first)
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        assert_eq!(install_at(console, &base, b"helper bytes").unwrap(), first);
        assert_eq!(std::fs::read(&first).unwrap(), b"helper bytes");
        // A truncated copy is rewritten rather than run.
        std::fs::write(&first, b"helper").unwrap();
        assert_eq!(install_at(console, &base, b"helper bytes").unwrap(), first);
        assert_eq!(std::fs::read(&first).unwrap(), b"helper bytes");
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(install_at(console, &base, b"helper bytes").unwrap(), first);
        assert_eq!(
            std::fs::metadata(&first).unwrap().permissions().mode() & 0o7777,
            0o755
        );

        let other = base.join("same-bytes");
        std::fs::rename(&first, &other).unwrap();
        symlink(&other, &first).unwrap();
        assert_eq!(install_at(console, &base, b"helper bytes").unwrap(), first);
        assert!(std::fs::symlink_metadata(&first).unwrap().is_file());
        assert_eq!(std::fs::read(&other).unwrap(), b"helper bytes");
        // Other bytes get their own directory.
        assert_ne!(install_at(console, &base, b"other").unwrap(), first);
    }

    #[test]
    fn helper_reuse_sweeps_only_staging_files_in_real_digest_directories() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::symlink;

        let base = crate::test_scratch::SCRATCH.dir("launch", "helper-staging");
        let old = install_at(console, &base, b"old helper").unwrap();
        let current = install_at(console, &base, b"current helper").unwrap();
        let old_dir = old.parent().unwrap();
        let current_dir = current.parent().unwrap();
        let interrupted = [
            old_dir.join(".staging-42-0"),
            current_dir.join(".staging-42-1"),
        ];
        for path in &interrupted {
            std::fs::write(path, b"partial").unwrap();
        }

        let unrelated = current_dir.join(".staging-42-not-a-sequence");
        std::fs::write(&unrelated, b"keep").unwrap();
        let directory = current_dir.join(".staging-42-2");
        std::fs::create_dir(&directory).unwrap();
        let outside = base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let outside_file = outside.join(".staging-42-3");
        std::fs::write(&outside_file, b"outside").unwrap();
        symlink(&outside, base.join("helper").join("0".repeat(32))).unwrap();

        assert_eq!(
            install_at(console, &base, b"current helper").unwrap(),
            current
        );
        for path in interrupted {
            assert_eq!(
                std::fs::symlink_metadata(path).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
        }
        assert_eq!(std::fs::read(old).unwrap(), b"old helper");
        assert_eq!(std::fs::read(current).unwrap(), b"current helper");
        assert_eq!(std::fs::read(unrelated).unwrap(), b"keep");
        assert!(directory.is_dir());
        assert_eq!(std::fs::read(outside_file).unwrap(), b"outside");
    }

    #[test]
    fn an_unavailable_publication_lock_allows_reuse_but_requires_it_for_repair() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("launch", "helper-lock-unavailable");
        let first = install_at(console, &base, b"helper bytes").unwrap();
        let lock = base.join("helper/.publish.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();

        assert_eq!(install_at(console, &base, b"helper bytes").unwrap(), first);
        std::fs::write(&first, b"partial").unwrap();
        assert!(install_at(console, &base, b"helper bytes").is_err());
        assert_eq!(std::fs::read(first).unwrap(), b"partial");
    }

    /// The embedded helper passes the check `build.rs` gave it: a static
    /// executable for this machine, with no interpreter or dynamic section.
    #[cfg(launch_helper)]
    #[test]
    fn the_embedded_helper_is_static() {
        assert_eq!(
            crate::launch::protocol::check_helper_elf(BYTES, std::env::consts::ARCH),
            Ok(())
        );
    }

    /// The build-time check refuses what a stray link could produce.
    #[cfg(launch_helper)]
    #[test]
    fn the_helper_elf_check_refuses_dynamic_foreign_and_truncated_files() {
        use crate::launch::protocol::check_helper_elf;
        let other = if std::env::consts::ARCH == "x86_64" {
            "aarch64"
        } else {
            "x86_64"
        };
        assert!(check_helper_elf(BYTES, other).is_err(), "another machine");
        assert!(check_helper_elf(&BYTES[..40], std::env::consts::ARCH).is_err());
        let mut dynamic = BYTES.to_vec();
        let phoff =
            usize::try_from(u64::from_le_bytes(dynamic[0x20..0x28].try_into().unwrap())).unwrap();
        dynamic[phoff..phoff + 4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(
            check_helper_elf(&dynamic, std::env::consts::ARCH),
            Err("it names an ELF interpreter")
        );
        let mut no_headers = BYTES.to_vec();
        no_headers[0x38..0x3a].copy_from_slice(&0u16.to_le_bytes());
        assert!(check_helper_elf(&no_headers, std::env::consts::ARCH).is_err());
    }

    #[test]
    fn the_helper_platform_excludes_abis_sharing_an_arch_name() {
        use crate::launch::protocol::helper_supported;
        assert!(helper_supported("linux", "x86_64", "64", "little"));
        assert!(helper_supported("linux", "aarch64", "64", "little"));
        assert!(!helper_supported("linux", "x86_64", "32", "little"), "x32");
        assert!(
            !helper_supported("linux", "aarch64", "32", "little"),
            "ILP32"
        );
        assert!(
            !helper_supported("linux", "aarch64", "64", "big"),
            "aarch64_be"
        );
        assert!(!helper_supported("linux", "riscv64", "64", "little"));
        assert!(!helper_supported("macos", "aarch64", "64", "little"));
    }
}
