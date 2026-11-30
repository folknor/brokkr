//! Delete a lease's owned directory without crossing mounts or following links.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, ReadDir};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use super::store::{descriptor_path, identity_of};

pub(super) fn remove_tree(
    parent: &File,
    name: &OsStr,
    expected: (u64, u64),
    path: &Path,
) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    let root = open_entry(parent, &name).map_err(|e| inspection_error(path, &e))?;
    let meta = root.metadata()?;
    if !meta.is_dir() || expected != identity_of(&meta) {
        return Err(io::Error::other(
            "the private directory changed before reclamation",
        ));
    }
    let mut stack = vec![Directory::new(root, name, path.to_owned())?];
    while let Some(dir) = stack.last_mut() {
        if let Some(entry) = dir.entries.next() {
            let entry = entry?.file_name();
            let name = CString::new(entry.as_bytes())?;
            let child = open_entry(&dir.file, &name)
                .map_err(|e| inspection_error(&dir.path.join(&entry), &e))?;
            if child.metadata()?.is_dir() {
                let path = dir.path.join(&entry);
                stack.push(Directory::new(child, name, path)?);
            } else {
                unlink(&dir.file, &name, 0)?;
            }
        } else if let Some(done) = stack.pop() {
            let parent = stack.last().map_or(parent, |dir| &dir.file);
            unlink(parent, &done.name, libc::AT_REMOVEDIR)?;
        }
    }
    Ok(())
}

struct Directory {
    file: File,
    entries: ReadDir,
    name: CString,
    path: PathBuf,
}

impl Directory {
    fn new(file: File, name: CString, path: PathBuf) -> io::Result<Self> {
        let entries = std::fs::read_dir(descriptor_path(&file))?;
        Ok(Self {
            file,
            entries,
            name,
            path,
        })
    }
}

fn inspection_error(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot inspect {} during private cleanup: {error}",
            crate::output::path(path)
        ),
    )
}

fn open_entry(parent: &File, name: &CStr) -> io::Result<File> {
    // SAFETY: open_how contains only integers, for which zero is valid.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = u64::try_from(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .map_err(io::Error::other)?;
    // O_PATH with O_NOFOLLOW can open a final symlink itself. NO_XDEV also
    // rejects bind mounts, including a bind mount of a single regular file.
    how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: a live parent fd, a component as a C string and a sized open_how.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            &raw const how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::EXDEV) => {
                io::Error::other("refusing to cross a mount during private cleanup")
            }
            Some(libc::ENOSYS) => {
                io::Error::other("private directory cleanup requires Linux openat2")
            }
            _ => error,
        });
    }
    let fd = libc::c_int::try_from(fd).map_err(io::Error::other)?;
    // SAFETY: the successful syscall returned a fresh owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unlink(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: the directory descriptor and C string are live for the syscall.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
#[test]
fn private_cleanup_refuses_mounts_including_at_the_root() -> io::Result<()> {
    let root = File::open("/")?;
    let error = open_entry(&root, c"proc");
    assert!(matches!(error, Err(e) if e.to_string().contains("cross a mount")));
    Ok(())
}
