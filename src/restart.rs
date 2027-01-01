//! A public invocation can change images once, while waiting for admission.
//! The installer commits the identities of the finished set last. A checkout
//! stamp alone cannot distinguish two dirty builds of the same commit.

use crate::build_info::companions::GUARD;
use crate::error::DevError;
use crate::lockfile::queue::Ticket;
use crate::output::ConsoleSession;
use crate::process::owned_child::monotonic_ns;
use brokkr_build_plan::{COMPATIBLE, FRONT_END};
use brokkr_lock::AcqId;
use std::fs::{self, File};
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const RECEIPT: &str = ".brokkr-installed-v1";
const VERSION: &str = crate::cli::LONG_VERSION;

// The front's name can change between the two images. The time is the
// existing version banner's build time, including SOURCE_DATE_EPOCH.
// SAFETY: this unique ELF section contains only bytes. It neither replaces
// a linker-defined section nor supplies any code or pointers.
#[used]
#[unsafe(link_section = ".brokkr.restart.v2")]
static INFO: [u8; COMPATIBLE.len() + VERSION.len()] = {
    let mut bytes = [0; COMPATIBLE.len() + VERSION.len()];
    let (front, version) = bytes.split_at_mut(COMPATIBLE.len());
    front.copy_from_slice(COMPATIBLE.as_bytes());
    version.copy_from_slice(VERSION.as_bytes());
    bytes
};

fn open(path: &Path) -> Option<File> {
    crate::fs_probe::open_regular(path, crate::fs_probe::LeafSymlinks::Reject)
        .ok()?
        .map(|(file, _)| file)
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

struct Installation {
    cli: File,
    version: String,
    receipt: String,
}

impl Installation {
    fn read(dir: &Path) -> Option<Self> {
        let mut cli = open(&dir.join("brokkr"))?;
        let info = brokkr_build_stamp::restart_info(&mut cli)?;
        let (name, version) = std::str::from_utf8(&info)
            .ok()?
            .split_at_checked(COMPATIBLE.len())?;
        if !brokkr_build_plan::compatibility_name(name) {
            return None;
        }
        let front = open(&dir.join(FRONT_END))?;
        if identity(&front.metadata().ok()?) != identity(&open(&dir.join(name))?.metadata().ok()?) {
            return None;
        }
        let mut receipt = String::new();
        let guard = open(&dir.join(GUARD))?;
        for file in [&cli, &front, &guard] {
            let m = file.metadata().ok()?;
            // SAFETY: query effective execute access to this open file.
            if unsafe {
                libc::faccessat(
                    file.as_raw_fd(),
                    c"".as_ptr(),
                    libc::X_OK,
                    libc::AT_EMPTY_PATH | libc::AT_EACCESS,
                )
            } != 0
            {
                return None;
            }
            receipt.push_str(&format!(
                "{} {} {} {} {}\n",
                m.dev(),
                m.ino(),
                m.len(),
                m.ctime(),
                m.ctime_nsec()
            ));
        }
        Some(Self {
            cli,
            version: version.to_owned(),
            receipt,
        })
    }
}

/// Only after every package and the compatible front link succeeded.
pub(crate) fn publish(console: &ConsoleSession, dir: &Path) {
    if let Err(error) = crate::atomic_write::clear_per_process_stages(&dir.join(RECEIPT)) {
        console.warn(&format!(
            "cannot clear unfinished installation records: {error}"
        ));
    }
    let Some(set) = Installation::read(dir) else {
        console
            .warn("cannot identify the installed brokkr and its companions for waiting commands");
        return;
    };
    if let Err(error) = crate::atomic_write::replace_no_follow(
        console,
        &dir.join(RECEIPT),
        set.receipt.as_bytes(),
        Some(0o600),
    ) {
        console.warn(&format!(
            "cannot record the installation for waiting commands: {error}"
        ));
    }
}

fn built(version: &str) -> Option<(semver::Version, &str)> {
    let release = semver::Version::parse(version.split_once(' ')?.0).ok()?;
    let date = version
        .strip_suffix(" UTC)")?
        .rsplit_once('(')?
        .1
        .split_once(' ')?
        .1;
    let pattern = b"0000-00-00 00:00:00";
    (date.len() == pattern.len()
        && date.bytes().zip(pattern).all(|(actual, expected)| {
            if *expected == b'0' {
                actual.is_ascii_digit()
            } else {
                actual == *expected
            }
        }))
    .then_some((release, date))
}

static START: OnceLock<u64> = OnceLock::new();
static RESUME: OnceLock<Resume> = OnceLock::new();
static WATCH: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);
static STREAM: OnceLock<()> = OnceLock::new();

struct Resume {
    inputs: String,
    joined: u64,
    pending: Mutex<Option<(AcqId, Ticket)>>,
}

pub(crate) fn disable() {
    STREAM.set(()).ok();
}

pub(crate) fn resumed() -> bool {
    RESUME.get().is_some()
}

pub(crate) fn elapsed_before_start() -> Duration {
    let now = monotonic_ns().unwrap_or_default();
    Duration::from_nanos(now.saturating_sub(*START.get_or_init(|| now)))
}

pub(crate) fn resume(console: &ConsoleSession, marker: &str) -> Option<bool> {
    let fields = marker.split(':').collect::<Vec<_>>();
    let ["restart2", pid, fd, id, first, start, joined, inputs] = fields.as_slice() else {
        return None;
    };
    if pid.parse::<u32>().ok()? != std::process::id() {
        return None;
    }
    let id = AcqId::parse(id)?;
    let first = first.parse().ok()?;
    let start = start.parse().ok()?;
    let joined = joined.parse().ok()?;
    let Some(ticket) = Ticket::resume(console, fd.parse().ok()?, &id, first) else {
        console.error("cannot recover the lock queue record after restarting brokkr");
        std::process::exit(crate::error::EXIT_INTERRUPTED);
    };
    START.set(start).ok()?;
    RESUME
        .set(Resume {
            inputs: (*inputs).to_owned(),
            joined,
            pending: Mutex::new(Some((id, ticket))),
        })
        .ok()?;
    Some(first)
}

/// Also called on startup failure, for history and queue cleanup.
pub(crate) fn take_ticket() -> Option<(AcqId, Ticket)> {
    let resume = RESUME.get()?;
    let pending = resume
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()?;
    if let Some(now) = monotonic_ns() {
        crate::lockfile::add_lock_wait(Duration::from_nanos(now.saturating_sub(resume.joined)));
    }
    Some(pending)
}

/// Only these commands reach dispatch's standard hold with all
/// pre-queue inputs covered by the sharing key. Dispatch itself refuses
/// an unlocked path when there is a ticket to reclaim.
pub(crate) fn prepare(
    command: &crate::cli::Command,
    detection: Option<&crate::project::Detection>,
) -> Result<(), DevError> {
    use crate::cli::Command;
    let eligible = matches!(command, Command::Check(c) if !c.audit && !c.graph)
        || matches!(
            command,
            Command::Test(_) | Command::Clippy(_) | Command::Build(_) | Command::Run(_)
        );
    let inputs = || detection.and_then(|d| crate::lockfile::share::key_of(d).ok());
    if let Some(resume) = RESUME.get() {
        if !eligible || inputs().as_ref() != Some(&resume.inputs) {
            return Err(DevError::Refused(
                "command or config changed while waiting for the lock - run it again".into(),
            ));
        }
    } else if eligible
        && STREAM.get().is_none()
        && let Ok(path) = std::env::current_exe()
        && path.ends_with("bin/brokkr")
        && let Some(inputs) = inputs()
        && let Ok(mut watch) = WATCH.lock()
    {
        *watch = Some((path, inputs));
    }
    Ok(())
}

pub(crate) struct Watch {
    path: PathBuf,
    inputs: String,
    joined: u64,
    seen: Option<(u64, u64, i64, i64)>,
}

pub(crate) fn watch() -> Option<Watch> {
    let (path, inputs) = WATCH.lock().ok()?.take()?;
    Some(Watch {
        path,
        inputs,
        joined: monotonic_ns()?,
        seen: None,
    })
}

impl Watch {
    fn receipt(&self) -> Option<(u64, u64, i64, i64)> {
        let m = fs::symlink_metadata(self.path.with_file_name(RECEIPT)).ok()?;
        Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
    }

    pub(crate) fn changed(&self) -> bool {
        self.seen != self.receipt()
    }

    // Publication replaces the receipt atomically. Inspect each new file
    // once. A failed exec leaves the original process waiting as before.
    pub(crate) fn poll(&mut self, id: &AcqId, ticket: &Ticket) {
        let receipt = self.receipt();
        if receipt == self.seen {
            return;
        }
        self.seen = receipt;
        let joined = self.joined;
        if let Some(exe) = candidate(&self.path)
            && let Some(start) = START.get()
            && let Ok((fd, first)) = ticket.inherit()
        {
            let marker = format!(
                "restart2:{}:{}:{}:{first}:{start}:{joined}:{}",
                std::process::id(),
                fd.as_raw_fd(),
                id.as_str(),
                self.inputs
            );
            crate::startup::restart(&exe, &marker);
        }
    }
}

fn candidate(path: &Path) -> Option<File> {
    let running = fs::metadata(brokkr_build_stamp::RUNNING_EXE).ok()?;
    if identity(&fs::symlink_metadata(path).ok()?) == identity(&running) {
        return None;
    }
    let dir = path.parent()?;
    let set = Installation::read(dir)?;
    let mut receipt = String::new();
    open(&dir.join(RECEIPT))?
        .take(512)
        .read_to_string(&mut receipt)
        .ok()?;
    let (current, before) = built(VERSION)?;
    let (replacement, after) = built(&set.version)?;
    (receipt == set.receipt && replacement.cmp_precedence(&current).is_ge() && after > before)
        .then_some(set.cli)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn publication_requires_the_link_and_identifies_each_companion() -> io::Result<()> {
        let dir = crate::test_scratch::SCRATCH.dir("restart", "publish");
        fs::copy(brokkr_build_stamp::RUNNING_EXE, dir.join("brokkr"))?;
        for name in [FRONT_END, GUARD] {
            fs::copy("/bin/true", dir.join(name))?;
        }
        assert!(Installation::read(&dir).is_none());
        fs::hard_link(dir.join(FRONT_END), dir.join(COMPATIBLE))?;
        publish(&ConsoleSession::new(), &dir);
        let receipt = fs::read_to_string(dir.join(RECEIPT))?;
        let installed = || Installation::read(&dir).ok_or(io::ErrorKind::InvalidData);
        assert_eq!(installed()?.version, VERSION);
        assert_eq!(installed()?.receipt, receipt);
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(dir.join(GUARD), fs::Permissions::from_mode(0o600))?;
        assert!(Installation::read(&dir).is_none());
        fs::copy("/bin/true", dir.join("next"))?;
        fs::rename(dir.join("next"), dir.join(GUARD))?;
        assert_ne!(installed()?.receipt, receipt);
        Ok(())
    }
}
