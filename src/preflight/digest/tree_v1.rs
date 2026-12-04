//! The v1 dataset tree codec and its single-mount Linux walk.
//!
//! Sort native relative path bytes and frame every directory and regular
//! file. Refuse links and nested mounts instead of omitting reachable data.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::Xxh3;

use super::{DigestWork, FileStamp, TreeDigest, Xxh128, hash_open_file_cached};
use crate::error::DevError;
use crate::fs_probe::{PathPin, Pinned, ProcRoot};

enum Entry {
    Directory,
    File(Xxh128),
}

pub(super) fn compute(path: &Path, work: &mut DigestWork) -> Result<TreeDigest, DevError> {
    // Resolve the configured path normally. The pinned directory sets the
    // boundary for every lookup beneath it, even if it is a mount root.
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
        .open(path)
        .map_err(|e| DevError::io_at("cannot open tree digest root", path, e))?;
    let proc = ProcRoot::acquire()
        .map_err(|e| DevError::io_at("cannot verify procfs for tree digest v1", path, e))?;
    let mut entries = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        work.check_interrupt()?;
        let location = path.join(&relative);
        let dir = open_beneath(&root, &relative, libc::O_DIRECTORY)
            .map_err(|e| lookup_error(&location, e))?;
        let before = dir.metadata().map_err(|e| inspect_error(&location, e))?;
        // The directory descriptor is live throughout enumeration. As with
        // regular-file reopening, this assumes no overmount within procfs.
        let reader = std::fs::read_dir(format!("/proc/thread-self/fd/{}", dir.as_raw_fd()))
            .map_err(|e| DevError::io_at("cannot list tree digest directory", &location, e))?;
        for entry in reader {
            work.visit_tree_entry()?;
            let entry = entry.map_err(|e| {
                DevError::io_at("cannot read tree digest directory entry in", &location, e)
            })?;
            let child = relative.join(entry.file_name());
            let location = path.join(&child);
            let entry = read_entry(&root, &child, &location, &proc, work)?;
            if matches!(entry, Entry::Directory) {
                pending.push(child.clone());
            }
            entries.push((child.into_os_string().into_encoded_bytes(), entry));
        }
        let named = open_beneath(&root, &relative, libc::O_DIRECTORY)
            .and_then(|dir| dir.metadata())
            .map_err(|e| lookup_error(&location, e))?;
        check_directory_stamp(&location, &before, &named)?;
    }
    let opened = root.metadata().map_err(|e| inspect_error(path, e))?;
    let named = std::fs::metadata(path).map_err(|e| inspect_error(path, e))?;
    check_directory_stamp(path, &opened, &named)?;
    Ok(encode(&mut entries))
}

fn read_entry(
    root: &File,
    relative: &Path,
    path: &Path,
    proc: &ProcRoot,
    work: &mut DigestWork,
) -> Result<Entry, DevError> {
    let file = open_beneath(root, relative, 0).map_err(|e| lookup_error(path, e))?;
    match PathPin::from_file(file)
        .inspect()
        .map_err(|e| inspect_error(path, e))?
    {
        Pinned::Regular(pin) => {
            let opened = pin
                .reopen_verified(proc)
                .map_err(|e| DevError::io_at("cannot reopen digest input", path, e))?;
            hash_open_file_cached(path, opened, work, || {
                open_beneath(root, relative, 0)?.metadata()
            })
            .map(Entry::File)
        }
        Pinned::Other(meta) if meta.is_dir() => Ok(Entry::Directory),
        Pinned::Other(_) => Err(DevError::Preflight(vec![format!(
            "tree digest v1 refuses a symlink or special file at {}",
            crate::output::path(path)
        )])),
    }
}

fn check_directory_stamp(
    path: &Path,
    before: &std::fs::Metadata,
    named: &std::fs::Metadata,
) -> Result<(), DevError> {
    if !named.is_dir() || FileStamp::of(before) != FileStamp::of(named) {
        return Err(DevError::Preflight(vec![format!(
            "tree digest directory {} changed during the walk",
            crate::output::path(path)
        )]));
    }
    Ok(())
}

fn inspect_error(path: &Path, error: io::Error) -> DevError {
    DevError::io_at("cannot inspect tree digest entry", path, error)
}

fn lookup_error(path: &Path, error: io::Error) -> DevError {
    let action = match error.raw_os_error() {
        Some(libc::EXDEV) => "tree digest v1 refuses a mount crossing at",
        Some(libc::ENOSYS) => "tree digest v1 requires Linux openat2 to open",
        _ => "cannot resolve tree digest entry",
    };
    DevError::io_at(action, path, error)
}

fn open_beneath(root: &File, relative: &Path, flags: libc::c_int) -> io::Result<File> {
    let bytes = relative.as_os_str().as_bytes();
    let name = CString::new(if bytes.is_empty() { b"." } else { bytes })?;
    // SAFETY: open_how stores integers and all zeroes are valid.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags =
        u64::from((libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags).cast_unsigned());
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV;
    // O_PATH with O_NOFOLLOW pins a leaf link itself for the caller to
    // refuse. The kernel forbids following intermediate links and detects
    // same-device bind mounts as well as mounts on other devices.
    // SAFETY: live root descriptor and valid pointers for the syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            name.as_ptr(),
            &raw const how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = libc::c_int::try_from(fd)
        .map_err(|_| io::Error::other("openat2 returned an invalid descriptor"))?;
    // SAFETY: successful openat2 returned a fresh owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn encode(entries: &mut [(Vec<u8>, Entry)]) -> TreeDigest {
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Xxh3::new();
    hasher.update(b"brokkr-tree-v1\0");
    for (relative, entry) in entries {
        hasher.update(match entry {
            Entry::Directory => b"d",
            Entry::File(_) => b"f",
        });
        hasher.update(&(relative.len() as u64).to_le_bytes());
        hasher.update(relative);
        if let Entry::File(digest) = entry {
            hasher.update(&digest.0);
        }
    }
    TreeDigest(Xxh128(hasher.digest128().to_be_bytes()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::preflight::digest::{TreeDigestVersion, bytes_digest, read_only_path_digest};
    use std::ffi::OsStr;

    #[test]
    fn v1_frames_raw_path_bytes_and_empty_directories() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("preflight-tree", "v1-bytes");
        let tree = base.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let digest = || {
            read_only_path_digest(console, &tree, &base, TreeDigestVersion::V1)
                .unwrap()
                .value()
        };
        assert_eq!(digest(), bytes_digest(b"brokkr-tree-v1\0").value());

        let name = tree.join(OsStr::from_bytes(b"\x81"));
        std::fs::write(&name, b"file data").unwrap();
        let without_empty_dir = digest();
        std::fs::create_dir(tree.join("sub")).unwrap();

        // A directory sorts before this file even though it was created
        // after it. The whole frame is hashed in one pass.
        let mut frame = b"brokkr-tree-v1\0d\x03\0\0\0\0\0\0\0subf\x01\0\0\0\0\0\0\0\x81".to_vec();
        frame.extend_from_slice(&bytes_digest(b"file data").value().0);
        let original = digest();
        assert_eq!(original, bytes_digest(&frame).value());
        assert_ne!(original, without_empty_dir);

        std::fs::rename(name, tree.join(OsStr::from_bytes(b"\x80"))).unwrap();
        assert_ne!(original, digest());
    }

    #[test]
    fn v1_follows_the_configured_root_but_refuses_links_inside() {
        let console = &crate::output::ConsoleSession::new();
        let base = crate::test_scratch::SCRATCH.dir("preflight-tree", "v1-links");
        let tree = base.join("tree");
        let alias = base.join("alias");
        std::fs::create_dir(&tree).unwrap();
        std::os::unix::fs::symlink(&tree, &alias).unwrap();
        let digest = |path| read_only_path_digest(console, path, &base, TreeDigestVersion::V1);
        assert_eq!(digest(&tree).unwrap(), digest(&alias).unwrap());
        std::os::unix::fs::symlink("missing", tree.join("link")).unwrap();
        let error = digest(&alias).unwrap_err();
        assert!(error.to_string().contains("refuses a symlink"));
    }

    #[test]
    fn v1_kernel_lookup_refuses_a_nested_mount() {
        let root = File::open("/").unwrap();
        let error = open_beneath(&root, Path::new("proc"), 0).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
    }
}
