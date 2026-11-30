//! Descriptor-level filesystem and I/O probes.
//!
//! The regular-file opens live in `fs_regular.rs`, shared by path with the
//! results-server bin, and are re-exported here; their tests stay here.

crate::policy::declare! {
    FS_PROBE_POLICIES in "src/fs_probe.rs" {
        const CANCELLED_READ_POLL: Milliseconds = 100;
        "Cancellable pipe read poll";
    }
}

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "process/pipe_capture.rs"]
mod pipe_capture;

#[path = "fs_regular.rs"]
mod regular;

pub(crate) use regular::{
    LeafSymlinks, PathPin, Pinned, ProcCandidate, ProcRoot, is_not_pinned, is_over_limit,
    open_regular, read_regular,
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

/// Read a TOML text input, following stable symlinks, through
/// [`read_toml_text`].
pub(crate) fn read_text_input(path: &Path) -> io::Result<String> {
    read_toml_text(open_text_input(path, LeafSymlinks::Follow)?)
}

/// Read `input` to EOF as the text of a TOML document, refusing at the first
/// literal NUL byte or the first byte sequence that cannot be UTF-8.
///
/// No size bound applies: a regular file is finite, and any cap would refuse
/// a config Cargo or brokkr loads today. The stop is exact instead, since no
/// TOML document holds a literal NUL and every one is UTF-8, so it refuses
/// nothing that could load. What it bounds is a device read to the end:
/// `/dev/zero` and `/dev/full` stop on the first read and random data within
/// a few bytes, while `/dev/null` still reads as an empty document. A stream
/// of endless valid text is still read without limit, and one that goes
/// silent still waits. The open policy (blocking or not, FIFOs refused or
/// not) stays the caller's. Errors never quote the input.
pub(crate) fn read_toml_text(mut input: impl Read) -> io::Result<String> {
    let refuse = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let mut bytes = Vec::new();
    // `bytes[..checked]` is known to be complete UTF-8; only the new bytes
    // and an incomplete trailing sequence are validated again.
    let mut checked = 0;
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let new = chunk.get(..read).unwrap_or_default();
        if new.contains(&0) {
            return Err(refuse(
                "input holds a NUL byte, which no TOML document may contain",
            ));
        }
        bytes.extend_from_slice(new);
        match std::str::from_utf8(bytes.get(checked..).unwrap_or_default()) {
            Ok(_) => checked = bytes.len(),
            Err(error) if error.error_len().is_none() => checked += error.valid_up_to(),
            Err(_) => return Err(refuse("input is not UTF-8")),
        }
    }
    String::from_utf8(bytes).map_err(|_| refuse("input is not UTF-8"))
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
        (!cancel.load(Ordering::Acquire)).then_some(CANCELLED_READ_POLL)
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
    fn a_toml_text_read_stops_at_bytes_no_document_holds() {
        assert_eq!(read_toml_text(&b"a = 1\n"[..]).unwrap(), "a = 1\n");
        assert_eq!(
            read_toml_text(File::open("/dev/null").unwrap()).unwrap(),
            ""
        );
        // An endless device stops on its first read instead of filling memory.
        let zero = read_toml_text(File::open("/dev/zero").unwrap()).unwrap_err();
        assert_eq!(zero.kind(), io::ErrorKind::InvalidData);
        let random = read_toml_text(File::open("/dev/urandom").unwrap()).unwrap_err();
        assert_eq!(random.kind(), io::ErrorKind::InvalidData);
        // A multi-byte character split across reads is not refused.
        let split = io::Read::chain(&"é".as_bytes()[..1], &"é = 1".as_bytes()[1..]);
        assert_eq!(read_toml_text(split).unwrap(), "é = 1");
        // A sequence cut off at EOF is.
        assert!(read_toml_text(&"é".as_bytes()[..1]).is_err());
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
