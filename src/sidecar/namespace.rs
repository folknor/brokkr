//! Marker FIFO names and the inventory of abandoned project-state FIFOs.
//!
//! Measured calls use fresh `.sidecar-TOKEN.fifo` names in their leased
//! working directories. Only obsolete FIFOs in the project state root are
//! enumerated by clean. A non-blocking write open checks for a reader.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::error::DevError;

const PREFIX: &str = ".sidecar-";
const SUFFIX: &str = ".fifo";

/// The FIFO name for `token`.
pub(crate) fn fifo_name(token: &str) -> String {
    format!("{PREFIX}{token}{SUFFIX}")
}

/// Whether `name` has the reserved envelope: the prefix, a nonempty token,
/// the suffix. The envelope reserves the name, so a PID-named leftover
/// matches alongside a random token. The FIFO type and reader probe still
/// determine whether it can be removed.
fn is_fifo_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(SUFFIX))
        .is_some_and(|token| !token.is_empty())
}

/// Find legacy FIFOs that have no reader. Preserve confirmed candidates
/// from a partial scan.
pub(crate) fn abandoned(dir: &Path) -> Scan {
    let mut scan = Scan::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            scan.failed("cannot list", dir, &error);
            return scan;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                scan.failed("cannot read entry in", dir, &error);
                continue;
            }
        };
        if !entry.file_name().to_str().is_some_and(is_fifo_name) {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_fifo() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                scan.failed("cannot inspect", &path, &error);
                continue;
            }
        }
        match has_no_reader(&path) {
            Ok(true) => scan.paths.push(path),
            Ok(false) => {}
            Err(error) => scan.failed("cannot probe", &path, &error),
        }
    }
    scan
}

/// What a sweep could establish and the first reason it stopped short.
#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) failures: usize,
    pub(crate) first_error: Option<DevError>,
}

impl Scan {
    fn failed(&mut self, action: &str, path: &Path, error: &io::Error) {
        self.failures += 1;
        self.first_error
            .get_or_insert_with(|| io_error(action, path, error));
    }
}

fn has_no_reader(path: &Path) -> io::Result<bool> {
    match OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        // A reader holds it; the probe writes nothing and closes at once.
        Ok(_) => Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn io_error(action: &str, path: &Path, source: &io::Error) -> DevError {
    DevError::Io(io::Error::new(
        source.kind(),
        format!("{action} {}: {source}", crate::output::path(path)),
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs::File;

    fn mkfifo(path: &Path) {
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    fn open_reader(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap()
    }

    #[test]
    fn the_envelope_takes_any_nonempty_token_and_nothing_else() {
        assert!(is_fifo_name(&fifo_name("0123abcd")));
        assert!(is_fifo_name(".sidecar-1394754.fifo"));
        assert!(!is_fifo_name(".sidecar-.fifo"));
        assert!(!is_fifo_name(".sidecar.lock"));
        assert!(!is_fifo_name(".sidecar-x.fifo.new"));
    }

    #[test]
    fn only_a_reserved_fifo_without_a_reader_is_abandoned() {
        let dir = crate::test_scratch::SCRATCH.dir("sidecar_namespace", "abandoned");
        let dead = dir.join(fifo_name("dead"));
        let live = dir.join(fifo_name("live"));
        let foreign = dir.join("other.fifo");
        let plain = dir.join(fifo_name("plain"));
        mkfifo(&dead);
        mkfifo(&live);
        mkfifo(&foreign);
        std::fs::write(&plain, b"").unwrap();
        let reader = open_reader(&live);

        assert_eq!(abandoned(&dir).paths, vec![dead.clone()]);

        drop(reader);
        let mut found = abandoned(&dir).paths;
        found.sort();
        let mut expected = vec![dead, live];
        expected.sort();
        assert_eq!(found, expected);
    }

    #[test]
    fn a_probe_leaves_a_live_reader_its_records() {
        use std::io::{Read as _, Write as _};
        let dir = crate::test_scratch::SCRATCH.dir("sidecar_namespace", "probe_inert");
        let path = dir.join(fifo_name("t"));
        mkfifo(&path);
        let mut reader = open_reader(&path);
        let mut writer = OpenOptions::new().write(true).open(&path).unwrap();
        writer.write_all(b"1 A\n").unwrap();
        assert!(abandoned(&dir).paths.is_empty());
        drop(writer);
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"1 A\n");
    }
}
