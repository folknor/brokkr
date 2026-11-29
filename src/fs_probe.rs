//! Descriptor-level filesystem and I/O probes.
//!
//! The regular-file opens live in `fs_regular.rs`, shared by path with the
//! results-server bin, and are re-exported here; their tests stay here.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[path = "process/pipe_capture.rs"]
mod pipe_capture;

#[path = "fs_regular.rs"]
mod regular;

pub(crate) use regular::{
    LeafSymlinks, PathPin, Pinned, ProcCandidate, is_not_pinned, is_over_limit, open_regular,
    read_regular,
};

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
        assert_eq!(
            read_regular(&file, LeafSymlinks::Follow, 9)
                .unwrap()
                .unwrap(),
            b"12345678"
        );
        let error = read_regular(&file, LeafSymlinks::Follow, 7).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(is_over_limit(&error));
        assert!(!is_over_limit(&io::Error::new(
            io::ErrorKind::InvalidData,
            "other"
        )));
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

    #[test]
    fn the_reopen_runs_only_under_a_procfs_root() {
        let root = crate::test_scratch::scratch("fs_probe", "proc_root");
        // A plain directory, as in a chroot without procfs, fails the type.
        assert!(
            ProcCandidate::open_path(&root)
                .unwrap()
                .check_type()
                .is_err()
        );
        // A procfs entry that is not the root, as a planted link to another
        // process's directory would be, fails the root check.
        let typed = ProcCandidate::open_path(Path::new("/proc/self"))
            .unwrap()
            .check_type()
            .unwrap();
        assert!(typed.check_root().is_err());
        let file = root.join("file");
        std::fs::write(&file, b"abc").unwrap();
        let Pinned::Regular(pin) = PathPin::open(&file, LeafSymlinks::Follow)
            .unwrap()
            .inspect()
            .unwrap()
        else {
            panic!("a regular file pins as regular");
        };
        let proc_root = regular::ProcRoot::acquire().unwrap();
        let (mut opened, meta) = pin.reopen(&proc_root).unwrap().verify().unwrap();
        assert_eq!(meta.len(), 3);
        let mut text = String::new();
        opened.read_to_string(&mut text).unwrap();
        assert_eq!(text, "abc");
        assert!(!is_not_pinned(&io::Error::other("other")));
    }
}
