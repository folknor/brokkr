//! Descriptor-level filesystem and I/O probes.
//!
//! The regular-file opens live in the `brokkr-fs-regular` crate, shared with
//! the results-server bin, and are re-exported here; their tests live in the crate.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::Path;

pub(crate) use brokkr_fs_regular::{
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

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
}
