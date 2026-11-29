//! Descriptor-level filesystem and I/O probes.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[path = "process/pipe_capture.rs"]
mod pipe_capture;

/// How to open a symlink at the final path component.
#[derive(Clone, Copy)]
pub(crate) enum LeafSymlinks {
    Follow,
    Reject,
}

/// Open a regular file for reading. A non-regular entry (with `Reject`, a
/// leaf symlink too) yields `None` without ever being opened for I/O, so a
/// FIFO cannot block and a device driver or socket is never invoked.
///
/// The path is resolved once with `O_PATH`, and only a regular inode is
/// reopened through `/proc/self/fd`; the returned metadata is the readable
/// descriptor's. `NotFound` means only the path lookup missed; a failed
/// reopen is an `Other` error naming the reopen.
pub(crate) fn open_regular(
    path: &Path,
    symlinks: LeafSymlinks,
) -> io::Result<Option<(File, Metadata)>> {
    let Some((anchor, _)) = pin_regular(path, symlinks)? else {
        return Ok(None);
    };
    let file = reopen_pinned(&anchor)?;
    let meta = file.metadata()?;
    Ok(Some((file, meta)))
}

/// Resolve `path` with `O_PATH`, which pins the inode without opening a FIFO
/// or invoking a device driver, and keep it only when it is a regular file.
fn pin_regular(path: &Path, symlinks: LeafSymlinks) -> io::Result<Option<(File, Metadata)>> {
    let flags = libc::O_PATH
        | match symlinks {
            LeafSymlinks::Follow => 0,
            LeafSymlinks::Reject => libc::O_NOFOLLOW,
        };
    let anchor = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let meta = anchor.metadata()?;
    Ok(meta.is_file().then_some((anchor, meta)))
}

/// Reopen a pinned inode for reading. The procfs link resolves to the pinned
/// inode itself, so a rename or replacement at the path cannot redirect it.
fn reopen_pinned(anchor: &File) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", anchor.as_raw_fd()))
        .map_err(|e| io::Error::other(format!("cannot reopen the pinned file through procfs: {e}")))
}

/// Read a whole regular file of at most `limit` bytes. A non-regular entry
/// (with `Reject`, a leaf symlink too) yields `None`; a longer file is an
/// `InvalidData` error naming the limit, and no more than `limit` bytes are
/// buffered.
///
/// The pin and reopen are `open_regular`'s, with the size checked on the
/// pinned inode before any readable open, so an oversized file reports its
/// size even when it could not be read. `NotFound` means only the path
/// lookup missed, so a caller cannot mistake an existing file for an absent
/// one.
pub(crate) fn read_regular(
    path: &Path,
    symlinks: LeafSymlinks,
    limit: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some((anchor, meta)) = pin_regular(path, symlinks)? else {
        return Ok(None);
    };
    if meta.len() > limit {
        return Err(over_limit(limit));
    }
    let mut file = reopen_pinned(&anchor)?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    (&mut file).take(limit).read_to_end(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err(over_limit(limit));
    }
    Ok(Some(bytes))
}

fn over_limit(limit: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("exceeds the {limit}-byte file limit"),
    )
}

/// Open a text input without waiting for a FIFO writer. Some text inputs
/// deliberately resolve to a device such as /dev/null, so keep those reads.
pub(crate) fn open_text_input(path: &Path, symlinks: LeafSymlinks) -> io::Result<File> {
    let file = open_nonblocking(path, symlinks)?;
    if file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input is a FIFO",
        ));
    }
    Ok(file)
}

/// Read a UTF-8 text input, following stable symlinks.
pub(crate) fn read_text_input(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_text_input(path, LeafSymlinks::Follow)?.read_to_string(&mut text)?;
    Ok(text)
}

fn open_nonblocking(path: &Path, symlinks: LeafSymlinks) -> io::Result<File> {
    let flags = libc::O_NONBLOCK
        | match symlinks {
            LeafSymlinks::Follow => 0,
            LeafSymlinks::Reject => libc::O_NOFOLLOW,
        };
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

/// Read a ready chunk. Zero bytes means EOF, and `None` means cancellation.
///
/// Polling with a short timeout makes cancellation observable even while the
/// descriptor is idle. This is used for child pipes whose reader thread must
/// be joined before the owning run finishes.
pub(crate) fn read_unless_cancelled<R: Read + AsRawFd>(
    pipe: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<Option<usize>> {
    pipe_capture::read_until(pipe, buf, || {
        (!cancel.load(Ordering::Acquire)).then_some(Duration::from_millis(100))
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    #[test]
    fn a_regular_open_refuses_special_files_before_opening_them() {
        let root = crate::test_scratch::scratch("fs_probe", "open_regular");
        let socket = root.join("socket");
        // The scratch path can exceed SUN_LEN, so bind through a short
        // procfs name for the directory.
        let dir = File::open(&root).unwrap();
        let short = format!("/proc/self/fd/{}/socket", dir.as_raw_fd());
        let _listener = std::os::unix::net::UnixListener::bind(short).unwrap();
        assert!(
            std::fs::symlink_metadata(&socket)
                .unwrap()
                .file_type()
                .is_socket()
        );
        // An open for I/O of a socket fails with ENXIO; the pin must not.
        assert!(
            open_regular(&socket, LeafSymlinks::Follow)
                .unwrap()
                .is_none()
        );
        let device = root.join("null");
        std::os::unix::fs::symlink("/dev/null", &device).unwrap();
        assert!(
            open_regular(&device, LeafSymlinks::Follow)
                .unwrap()
                .is_none()
        );
        let fifo = root.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a live NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&fifo, LeafSymlinks::Follow).unwrap().is_none());
        let file = root.join("file");
        std::fs::write(&file, b"1234").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(open_regular(&link, LeafSymlinks::Reject).unwrap().is_none());
        let (mut opened, meta) = open_regular(&link, LeafSymlinks::Follow).unwrap().unwrap();
        assert_eq!(meta.len(), 4);
        let mut text = String::new();
        opened.read_to_string(&mut text).unwrap();
        assert_eq!(text, "1234");
        let missing = open_regular(&root.join("missing"), LeafSymlinks::Follow).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_bounded_regular_read_refuses_fifos_and_oversize() {
        let root = crate::test_scratch::scratch("fs_probe", "read_regular");
        let fifo = root.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a live NUL-terminated string.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(
            read_regular(&fifo, LeafSymlinks::Follow, 8)
                .unwrap()
                .is_none()
        );
        let file = root.join("file");
        std::fs::write(&file, b"12345678").unwrap();
        assert_eq!(
            read_regular(&file, LeafSymlinks::Follow, 8)
                .unwrap()
                .unwrap(),
            b"12345678"
        );
        let error = read_regular(&file, LeafSymlinks::Follow, 7).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let link = root.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(
            read_regular(&link, LeafSymlinks::Reject, 8)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            read_regular(&link, LeafSymlinks::Follow, 8)
                .unwrap()
                .unwrap(),
            b"12345678"
        );
        assert!(
            read_regular(&root, LeafSymlinks::Follow, 8)
                .unwrap()
                .is_none()
        );
    }
}
