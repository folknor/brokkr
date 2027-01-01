//! A public invocation can change images once, at its first admission.
//! The installer commits the identities of the finished set last. A checkout
//! stamp alone cannot distinguish two dirty builds of the same commit.

use crate::build_info::companions::GUARD;
use crate::lockfile::queue::Ticket;
use crate::output::ConsoleSession;
use crate::process::owned_child::monotonic_ns;
use brokkr_build_plan::{COMPATIBLE, FRONT_END};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const RECEIPT: &str = ".brokkr-installed-v1";
const VERSION: &str = crate::cli::LONG_VERSION;

// The front's name can change between the two images. The time is the
// existing version banner's build time, including SOURCE_DATE_EPOCH.
// SAFETY: this unique ELF section contains only bytes. It neither replaces
// a linker-defined section nor supplies any code or pointers.
#[used]
#[unsafe(link_section = ".brokkr.restart.v1")]
static INFO: [u8; COMPATIBLE.len() + VERSION.len()] = {
    let mut bytes = [0; COMPATIBLE.len() + VERSION.len()];
    let (front, version) = bytes.split_at_mut(COMPATIBLE.len());
    front.copy_from_slice(COMPATIBLE.as_bytes());
    version.copy_from_slice(VERSION.as_bytes());
    bytes
};

fn open(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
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
        let mut cli = open(&dir.join("brokkr")).ok()?;
        let info = brokkr_build_stamp::restart_info(&mut cli)?;
        let (name, version) = std::str::from_utf8(&info)
            .ok()?
            .split_at_checked(COMPATIBLE.len())?;
        if !brokkr_build_plan::compatibility_name(name) {
            return None;
        }
        let front = open(&dir.join(FRONT_END)).ok()?.metadata().ok()?;
        if identity(&front) != identity(&open(&dir.join(name)).ok()?.metadata().ok()?) {
            return None;
        }
        let mut receipt = String::new();
        for m in [
            cli.metadata().ok()?,
            front,
            open(&dir.join(GUARD)).ok()?.metadata().ok()?,
        ] {
            if m.mode() & 0o111 == 0 {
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

static ORIGINAL: OnceLock<PathBuf> = OnceLock::new();

/// Save the local name before unlink makes procfs append " (deleted)".
/// Never resolve `argv[0]`, PATH, or a path reported by another namespace.
pub(crate) fn remember() {
    if let Ok(path) = std::env::current_exe()
        && path.ends_with("bin/brokkr")
        && let (Ok(named), Ok(running)) = (
            fs::symlink_metadata(&path),
            fs::metadata(brokkr_build_stamp::RUNNING_EXE),
        )
        && identity(&named) == identity(&running)
    {
        ORIGINAL.set(path).ok();
    }
}

static DISABLED: AtomicBool = AtomicBool::new(false);
static INSTALL: OnceLock<String> = OnceLock::new();

pub(crate) fn disable() {
    DISABLED.store(true, Ordering::Relaxed);
}

/// Restart must not silently accept a different install plan. The new
/// process still does its normal post-wait check for the second leg.
pub(crate) fn install_inputs(
    detection: Option<&crate::project::Detection>,
) -> Result<(), crate::error::DevError> {
    let observed = detection.map_or_else(
        || Some("none".to_owned()),
        |d| d.config_sources.install_identity(),
    );
    if resumed() {
        if observed.as_ref() != INSTALL.get() {
            return Err(crate::error::DevError::Refused(
                "install config changed while waiting for the lock - run install again".into(),
            ));
        }
    } else if let Some(id) = observed {
        INSTALL.set(id).ok();
    } else {
        disable();
    }
    Ok(())
}

pub(crate) fn candidate() -> Option<File> {
    if DISABLED.load(Ordering::Relaxed) {
        return None;
    }
    let path = ORIGINAL.get()?;
    let running = fs::metadata(brokkr_build_stamp::RUNNING_EXE).ok()?;
    if identity(&fs::symlink_metadata(path).ok()?) == identity(&running) {
        return None;
    }
    let dir = path.parent()?;
    let set = Installation::read(dir)?;
    let mut receipt = String::new();
    open(&dir.join(RECEIPT))
        .ok()?
        .take(512)
        .read_to_string(&mut receipt)
        .ok()?;
    let (current, before) = built(VERSION)?;
    let (replacement, after) = built(&set.version)?;
    (receipt == set.receipt && replacement.cmp_precedence(&current).is_ge() && after > before)
        .then_some(set.cli)
}

static QUEUED: OnceLock<u64> = OnceLock::new();
static START: OnceLock<u64> = OnceLock::new();
static RESUMED: OnceLock<u64> = OnceLock::new();
static RETIRED: Mutex<Option<Ticket>> = Mutex::new(None);

pub(crate) fn resumed() -> bool {
    RESUMED.get().is_some()
}

pub(crate) fn elapsed_before_start() -> Duration {
    let now = monotonic_ns().unwrap_or_default();
    Duration::from_nanos(now.saturating_sub(*START.get_or_init(|| now)))
}

fn take_retired() -> Option<Ticket> {
    RETIRED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn retain(ticket: Ticket) {
    *RETIRED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ticket);
}

/// A restart can end before another join, for example on a config error.
pub(crate) fn finish_wait() {
    if take_retired().is_some() {
        credit_wait();
    }
}

pub(crate) fn joining() -> Option<Ticket> {
    let retired = take_retired();
    if retired.is_some() {
        credit_wait();
    } else if ORIGINAL.get().is_some()
        && let Some(now) = monotonic_ns()
    {
        QUEUED.set(now).ok();
    }
    retired
}

/// Include the exec and second startup, even on immediate readmission.
fn credit_wait() {
    if let Some(first) = RESUMED.get()
        && let Some(now) = monotonic_ns()
    {
        crate::lockfile::add_lock_wait(Duration::from_nanos(now.saturating_sub(*first)));
    }
}

// lock run catches these signals while queued. Block them across the
// final stop check and exec, then unmask only with handlers in place.
const STOPS: [i32; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

struct Blocked(u8);

impl Blocked {
    fn block() -> Option<Self> {
        // SAFETY: the signal sets are initialized before use.
        unsafe {
            let mut set = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            for signal in STOPS {
                libc::sigaddset(&raw mut set, signal);
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, &raw mut old) != 0 {
                return None;
            }
            let mut undo = 0;
            for (i, signal) in STOPS.into_iter().enumerate() {
                if libc::sigismember(&raw const old, signal) == 0 {
                    undo |= 1 << i;
                }
            }
            Some(Self(undo))
        }
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        // SAFETY: unblock only signals this invocation blocked.
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            for (i, signal) in STOPS.into_iter().enumerate() {
                if self.0 & (1 << i) != 0 {
                    libc::sigaddset(&raw mut set, signal);
                }
            }
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
        }
    }
}

pub(crate) fn resume(
    console: &ConsoleSession,
    value: &str,
) -> Option<crate::shutdown::CommandSignals> {
    let fields = value.split(':').collect::<Vec<_>>();
    let ["restart1", pid, fd, token, start, joined, mask, install] = fields.as_slice() else {
        return None;
    };
    if pid.parse::<u32>().ok()? != std::process::id() {
        return None;
    }
    let start = start.parse().ok()?;
    let joined = joined.parse().ok()?;
    let fd = fd.parse().ok()?;
    let token = brokkr_lock::RunToken::parse(token)?;
    let blocked = if *mask == "-" {
        None
    } else {
        Some(Blocked(mask.parse().ok()?))
    };
    let Some(ticket) = Ticket::retired(console, fd, token) else {
        // Never apply -C again or run past a cancellation we cannot check.
        console.error("cannot recover the cancellation record after restarting brokkr");
        std::process::exit(if blocked.is_some() {
            125
        } else {
            crate::error::EXIT_INTERRUPTED
        });
    };
    if *install != "-" {
        INSTALL.set((*install).to_owned()).ok()?;
    }
    retain(ticket);
    START.set(start).ok()?;
    RESUMED.set(joined).ok()?;
    let blocked = blocked?;
    let signals = crate::shutdown::CommandSignals::install(console);
    drop(blocked);
    Some(signals)
}

pub(crate) fn attempt(exe: &File, ticket: Ticket, lock_run: bool) {
    let blocked = lock_run.then(Blocked::block).flatten();
    if (!lock_run || blocked.is_some())
        && let Ok((fd, token)) = ticket.cancellation()
        && let Some(start) = START.get()
        && let Some(joined) = QUEUED.get()
        && !crate::shutdown::should_unwind()
    {
        let mask = blocked
            .as_ref()
            .map_or_else(|| "-".to_owned(), |m| m.0.to_string());
        let install = INSTALL.get().map_or("-", String::as_str);
        let marker = format!(
            "restart1:{}:{}:{token}:{start}:{joined}:{mask}:{install}",
            std::process::id(),
            fd.as_raw_fd()
        );
        crate::startup::restart(exe, &marker);
    }
    // exec failed. Rejoin with the original image and its existing clock.
    retain(ticket);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        fs::copy("/bin/true", dir.join("next"))?;
        fs::rename(dir.join("next"), dir.join(GUARD))?;
        assert_ne!(installed()?.receipt, receipt);
        Ok(())
    }
}
