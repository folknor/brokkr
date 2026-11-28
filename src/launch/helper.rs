//! The embedded `brokkr-launch` executable and its copy on disk.
//!
//! `build.rs` compiles `helper_main.rs` with no ELF interpreter and hands the
//! bytes to this crate. brokkr writes them, once, to a path named by their
//! digest under the per-user launch directory, so the helper a brokkr runs is
//! always the one it was built with, and no install step can leave a stale
//! one behind.

use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::maintenance::{Candidate, Location, Scan};
use crate::runnables::{Staging, ensure_cache_dir};

#[cfg(launch_helper)]
static BYTES: &[u8] = include_bytes!(env!("BROKKR_LAUNCH_HELPER"));

/// The helper's file name. It switches mode on it: under this name it takes
/// `--plan` and `--probe`; a copy under any other name is a peer launcher.
pub(crate) const NAME: &str = "brokkr-launch";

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
pub(crate) fn path() -> Result<PathBuf, DevError> {
    #[cfg(not(launch_helper))]
    {
        Err(DevError::Refused(
            "brokkr-launch is not built for this platform (it needs Linux on x86_64 or \
             aarch64), so brokkr cannot launch programs through cargo here"
                .into(),
        ))
    }
    #[cfg(launch_helper)]
    {
        let base = crate::user_dirs::launch_dir().ok_or_else(|| {
            DevError::Config("cannot place brokkr-launch: $HOME is not set".into())
        })?;
        install_at(&base, BYTES)
    }
}

/// Write `bytes` to `base/helper/DIGEST/brokkr-launch`, executable, unless an
/// regular file with matching bytes and permissions is already there.
#[cfg_attr(not(launch_helper), allow(dead_code))]
fn install_at(base: &Path, bytes: &[u8]) -> Result<PathBuf, DevError> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    std::fs::create_dir_all(base)?;
    let helpers = base.join(HELPERS_DIR);
    ensure_cache_dir(&helpers)?;
    let dir = helpers.join(digest_name(bytes));
    // The publication lock serializes helper writers. Reuse and launch by
    // path assume other processes leave this per-user cache alone.
    ensure_cache_dir(&dir)?;
    let file = dir.join(NAME);
    let matches = || {
        std::fs::symlink_metadata(&file)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o7777 == 0o755)
            && std::fs::read(&file).is_ok_and(|on_disk| on_disk == bytes)
    };
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(helpers.join(".publish.lock"))
        .and_then(|file| {
            file.lock()?;
            Ok(file)
        });
    let _publication = match lock {
        Ok(lock) => lock,
        // A valid copy can still be reused when the cache is read-only.
        Err(_) if matches() => return Ok(file),
        Err(e) => return Err(e.into()),
    };
    if let Err(e) = remove_staging(&helpers) {
        crate::output::warn(&format!(
            "could not scan for interrupted launch helper copies in {}: {e}",
            crate::output::path(&helpers)
        ));
    }
    if matches() {
        return Ok(file);
    }
    let (staging, mut copy) = Staging::create(&dir)?;
    copy.write_all(bytes)?;
    copy.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    drop(copy);
    staging.publish(&file)?;
    Ok(file)
}

/// Sweep only helper staging files, while the publication lock is held.
#[cfg_attr(not(launch_helper), allow(dead_code))]
fn remove_staging(helpers: &Path) -> std::io::Result<()> {
    for dir in std::fs::read_dir(helpers)?.flatten() {
        let is_digest = dir.file_name().to_str().is_some_and(is_digest_dir_name);
        if !is_digest || !dir.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = dir.path();
        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(e) => {
                crate::output::warn(&format!(
                    "could not scan for interrupted launch helper copies in {}: {e}",
                    crate::output::path(&path)
                ));
                continue;
            }
        };
        for entry in entries.flatten() {
            let is_staging = entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix(".staging-")
                    .is_some_and(crate::maintenance::is_number_pair)
            });
            if is_staging && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let path = entry.path();
                if let Err(e) = std::fs::remove_file(&path)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    crate::output::warn(&format!(
                        "could not remove launch helper staging copy {}: {e}",
                        crate::output::path(&path)
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_copy_is_content_addressed_and_repaired() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = crate::test_scratch::scratch("launch", "helper");
        let first = install_at(&base, b"helper bytes").unwrap();
        assert_eq!(first.file_name().unwrap(), NAME);
        assert_eq!(install_at(&base, b"helper bytes").unwrap(), first);
        // A truncated copy is rewritten rather than run.
        std::fs::write(&first, b"helper").unwrap();
        assert_eq!(install_at(&base, b"helper bytes").unwrap(), first);
        assert_eq!(std::fs::read(&first).unwrap(), b"helper bytes");
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(install_at(&base, b"helper bytes").unwrap(), first);
        assert_eq!(
            std::fs::metadata(&first).unwrap().permissions().mode() & 0o7777,
            0o755
        );

        let other = base.join("same-bytes");
        std::fs::rename(&first, &other).unwrap();
        symlink(&other, &first).unwrap();
        assert_eq!(install_at(&base, b"helper bytes").unwrap(), first);
        assert!(std::fs::symlink_metadata(&first).unwrap().is_file());
        assert_eq!(std::fs::read(&other).unwrap(), b"helper bytes");
        // Other bytes get their own directory.
        assert_ne!(install_at(&base, b"other").unwrap(), first);
    }

    #[test]
    fn helper_reuse_sweeps_only_staging_files_in_real_digest_directories() {
        use std::os::unix::fs::symlink;

        let base = crate::test_scratch::scratch("launch", "helper-staging");
        let old = install_at(&base, b"old helper").unwrap();
        let current = install_at(&base, b"current helper").unwrap();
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

        assert_eq!(install_at(&base, b"current helper").unwrap(), current);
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
        let base = crate::test_scratch::scratch("launch", "helper-lock-unavailable");
        let first = install_at(&base, b"helper bytes").unwrap();
        let lock = base.join("helper/.publish.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();

        assert_eq!(install_at(&base, b"helper bytes").unwrap(), first);
        std::fs::write(&first, b"partial").unwrap();
        assert!(install_at(&base, b"helper bytes").is_err());
        assert_eq!(std::fs::read(first).unwrap(), b"partial");
    }

    /// The embedded helper has no ELF interpreter and no dynamic section: a
    /// target's LD_PRELOAD or loader path cannot run code inside it.
    #[cfg(launch_helper)]
    #[test]
    fn the_embedded_helper_is_static() {
        let elf = BYTES;
        assert_eq!(&elf[..4], b"\x7fELF");
        assert_eq!(elf[4], 2, "64-bit");
        let u16_at = |o: usize| u16::from_le_bytes([elf[o], elf[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes(elf[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(elf[o..o + 8].try_into().unwrap());
        let phoff = usize::try_from(u64_at(0x20)).unwrap();
        let phentsize = usize::from(u16_at(0x36));
        let phnum = usize::from(u16_at(0x38));
        const PT_DYNAMIC: u32 = 2;
        const PT_INTERP: u32 = 3;
        for i in 0..phnum {
            let kind = u32_at(phoff + i * phentsize);
            assert_ne!(kind, PT_INTERP, "the helper names an ELF interpreter");
            assert_ne!(kind, PT_DYNAMIC, "the helper has a dynamic section");
        }
    }
}
