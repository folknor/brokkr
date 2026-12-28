//! The producers' report on a marker FIFO: how many lines they tried to send,
//! how each attempt went, and which clock their stamps count on.
//!
//! The FIFO drops lines, so nothing sent through it can say what it dropped.
//! This report travels beside it, in one page of memory brokkr shares with
//! every producer of one capture. Counting costs a producer no system call,
//! no lock and no allocation, and what it counted survives any end of the
//! process, SIGKILL included.
//!
//! - brokkr makes an [`Offer`] beside the FIFO before it launches the child,
//!   and takes its [`Snapshot`] once no process can still write to it.
//! - A producer opens a [`Reporter`] from the FIFO's path. Around each line it
//!   takes an [`Attempt`] before it does anything else for the line, and
//!   states the outcome after the write.
//!
//! ```no_run
//! use brokkr_marker_fifo::{Record, emit, encode};
//! use brokkr_marker_report::{Clock, Reporter};
//! # fn stamp() -> Option<i64> { Some(0) }

//! let path = std::path::Path::new("/the/BROKKR_MARKER_FIFO/path");
//! // The report first, so that a FIFO that won't open is counted too. An
//! // error means there is no report: send lines all the same.
//! let reporter = Reporter::open(path, Clock::Monotonic, stamp).ok();
//! // Opened to never wait for the reader (`O_NONBLOCK`) in a real producer.
//! let mut fifo = std::fs::OpenOptions::new().write(true).open(path).ok();
//!
//! let attempt = reporter.as_ref().map(Reporter::attempt);
//! let line = stamp().and_then(|ts| {
//!     encode(&Record::Marker { ts, call: None, name: "LOADED" }).ok()
//! });
//! let sent = match (&mut fifo, &line) {
//!     (Some(fifo), Some(line)) => Some(emit(fifo, line)),
//!     _ => None,
//! };
//! if let Some(attempt) = attempt {
//!     match &sent {
//!         Some(sent) => attempt.record(sent),
//!         None => attempt.failed(),
//!     }
//! }
//! ```
//!
//! # What the counts mean
//!
//! `attempted` is counted before the write, `whole` and `failed` after it. A
//! writer killed in between, or an [`Attempt`] dropped without an outcome,
//! leaves an attempt with no known outcome ([`Snapshot::unresolved`]), never
//! one counted as sent. The counts speak only for producers that report: one
//! that doesn't, or whose open failed, is invisible here.
//!
//! # Rules for a producer
//!
//! - One [`Attempt`] per line, taken first and settled by whoever made the
//!   write. Lines lost before the write (no clock, too long to encode, no
//!   descriptor) are failed attempts.
//! - A process that forks may go on using an inherited [`Reporter`], but no
//!   attempt and no declaration may be open across the fork: both copies
//!   would settle it.
//! - [`Reporter::declare`] again whenever the stamps change their clock or
//!   zero, in a forked child that starts its own timer for example.
//! - A process that can still count must still hold the call's borrow, as one
//!   that writes to the FIFO must. It does unless it closes descriptors it
//!   was not told about.
//!
//! # How the two ends meet
//!
//! The page is a sealed memfd, so no producer can resize it under another.
//! A small file beside the FIFO, [`locator_path`], names brokkr's process and
//! descriptor, and the producer reopens the memfd through procfs. A stale or
//! copied locator can name a descriptor brokkr has since reused, so the page
//! holds the name of its FIFO and a producer refuses any other. Where procfs
//! doesn't show brokkr's process to the producer, the open fails and nothing
//! is reported.
//!
//! The first line of the locator and the page's magic name this layout. A
//! layout that differs takes a new magic; there is no negotiation.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};

use brokkr_marker_fifo::Sent;

/// How many clock declarations a report holds. Later ones are only counted.
pub const CLOCKS_MAX: usize = 16;

/// The locator's first line, and the memfd's name.
const LOCATOR_MAGIC: &str = "brokkr-marker-report-1";
/// The first eight bytes of the page.
const PAGE_MAGIC: u64 = u64::from_le_bytes(*b"BRKMRPT1");
/// The memfd's size: a whole page on every page size a producer runs on is
/// more than the layout needs, and the mapping only covers the layout.
const PAGE_BYTES: usize = 4096;
/// Longest file name Linux takes.
const NAME_MAX: usize = 255;
/// Bytes read of a locator: its magic, two numbers and the separators.
const LOCATOR_MAX: usize = 128;

const PUBLISHED: u64 = 1;
const CLOCK_BOOT: u64 = 1;
const CLOCK_MONOTONIC: u64 = 2;

/// The shared page. Every field is an atomic, since other processes write it
/// at any time. All zeros is a valid empty report but for the magic.
#[repr(C)]
struct Page {
    magic: AtomicU64,
    fifo_len: AtomicU64,
    fifo: [AtomicU8; NAME_MAX + 1],
    /// The time namespace of brokkr's boot readings, 0 when unknown.
    time_ns: AtomicU64,
    declarations: AtomicU64,
    attempted: AtomicU64,
    whole: AtomicU64,
    failed: AtomicU64,
    clocks: [ClockSlot; CLOCKS_MAX],
}

/// One declaration. `state` is stored last, so a writer killed while filling
/// a slot leaves it unpublished.
#[repr(C)]
struct ClockSlot {
    state: AtomicU64,
    clock: AtomicU64,
    calibrated: AtomicU64,
    stamp_us: AtomicI64,
    boot_from_us: AtomicI64,
    boot_to_us: AtomicI64,
}

const _: () = assert!(size_of::<Page>() <= PAGE_BYTES);

/// The clock a producer's stamps advance on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// `CLOCK_BOOTTIME`, which counts through a system suspend: the clock the
    /// marker contract asks for.
    Boot,
    /// `CLOCK_MONOTONIC`, Rust's `Instant` on Linux, which stops in suspend.
    Monotonic,
}

/// One reading of a producer's stamp between two readings of the boot clock,
/// which place the stamp on brokkr's timeline to within the gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calibration {
    pub stamp_us: i64,
    /// `CLOCK_BOOTTIME` in microseconds, just before the stamp was made.
    pub boot_from_us: i64,
    /// The same clock, just after.
    pub boot_to_us: i64,
}

/// What one producer declared of its stamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declaration {
    pub clock: Clock,
    /// `None` when the producer could make no stamp, the boot clock could not
    /// be read, or it is not known to be in brokkr's time namespace.
    pub calibration: Option<Calibration>,
}

/// A report as brokkr read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Declarations begun. More than `clocks` holds says that some were past
    /// [`CLOCKS_MAX`] or never finished.
    pub declarations: u64,
    /// Lines the producers set out to send.
    pub attempted: u64,
    /// Lines whose one write to the FIFO took them whole.
    pub whole: u64,
    /// Lines known not to have gone out whole.
    pub failed: u64,
    pub clocks: Vec<Declaration>,
}

impl Snapshot {
    /// Attempts whose outcome nobody stated; `None` when more outcomes than
    /// attempts were counted, which no producer following the rules does.
    #[must_use]
    pub fn unresolved(&self) -> Option<u64> {
        self.attempted
            .checked_sub(self.whole)?
            .checked_sub(self.failed)
    }
}

/// Where the locator of `fifo`'s report is: the FIFO's own path, extended.
#[must_use]
pub fn locator_path(fifo: &Path) -> PathBuf {
    let mut path = fifo.as_os_str().to_owned();
    path.push(".report");
    PathBuf::from(path)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn fifo_name(fifo: &Path) -> io::Result<&OsStr> {
    fifo.file_name()
        .filter(|name| name.len() <= NAME_MAX)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a FIFO's path"))
}

/// The page mapped shared into this process.
struct Mapping(std::ptr::NonNull<Page>);

// SAFETY: the page is reached only through shared references to atomics.
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}

impl Mapping {
    /// `file` must be a memfd of [`PAGE_BYTES`] sealed against shrinking, so
    /// that no access past the mapping's end can fault.
    fn new(file: &File) -> io::Result<Self> {
        // SAFETY: a fresh shared mapping of an open descriptor; the result is
        // checked before use.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_of::<Page>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        std::ptr::NonNull::new(at.cast::<Page>())
            .map(Self)
            .ok_or_else(|| invalid("the report was mapped at address zero"))
    }

    fn page(&self) -> &Page {
        // SAFETY: mapped for this value's whole life, page aligned, large
        // enough, and any bytes are valid atomics.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the range `new` mapped, which nothing borrows any more.
        unsafe { libc::munmap(self.0.as_ptr().cast(), size_of::<Page>()) };
    }
}

/// brokkr's end: a report page offered to the producers of one FIFO.
pub struct Offer {
    /// Producers reopen this descriptor through procfs, so it stays open for
    /// as long as they may attach.
    _file: File,
    mapping: Mapping,
}

impl Offer {
    /// Make an empty report for the FIFO at `fifo` and write its locator
    /// beside it, which must not exist. Producers find this process by its
    /// PID, so procfs must show this process's own PID namespace.
    ///
    /// # Errors
    ///
    /// The page or the locator could not be made. The error says so when a
    /// partial locator could not be removed again.
    pub fn beside(fifo: &Path) -> io::Result<Self> {
        let name = fifo_name(fifo)?;
        let file = sealed_page()?;
        let mapping = Mapping::new(&file)?;
        let page = mapping.page();
        for (to, from) in page.fifo.iter().zip(name.as_bytes()) {
            to.store(*from, Ordering::Relaxed);
        }
        page.fifo_len.store(name.len() as u64, Ordering::Relaxed);
        page.time_ns.store(time_namespace(), Ordering::Relaxed);
        page.magic.store(PAGE_MAGIC, Ordering::Release);

        let path = locator_path(fifo);
        let mut locator = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let text = format!(
            "{LOCATOR_MAGIC}\n{} {}\n",
            std::process::id(),
            file.as_raw_fd()
        );
        if let Err(error) = io::Write::write_all(&mut locator, text.as_bytes()) {
            return Err(match std::fs::remove_file(&path) {
                Ok(()) => error,
                Err(kept) => io::Error::new(
                    error.kind(),
                    format!("{error}; its partial locator could not be removed: {kept}"),
                ),
            });
        }
        Ok(Self {
            _file: file,
            mapping,
        })
    }

    /// Read the report. Its counts agree with each other only once no
    /// producer can still write.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let page = self.mapping.page();
        Snapshot {
            declarations: page.declarations.load(Ordering::SeqCst),
            attempted: page.attempted.load(Ordering::SeqCst),
            whole: page.whole.load(Ordering::SeqCst),
            failed: page.failed.load(Ordering::SeqCst),
            clocks: page.clocks.iter().filter_map(ClockSlot::read).collect(),
        }
    }
}

/// A zeroed memfd of [`PAGE_BYTES`] whose size can no longer change.
fn sealed_page() -> io::Result<File> {
    let name = std::ffi::CString::new(LOCATOR_MAGIC)?;
    // SAFETY: a NUL-terminated name; the result is checked before use.
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor just made, owned by nothing else.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(PAGE_BYTES as u64)?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: F_ADD_SEALS takes an int and touches no memory of ours.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

impl ClockSlot {
    fn read(&self) -> Option<Declaration> {
        if self.state.load(Ordering::Acquire) != PUBLISHED {
            return None;
        }
        let clock = match self.clock.load(Ordering::Relaxed) {
            CLOCK_BOOT => Clock::Boot,
            CLOCK_MONOTONIC => Clock::Monotonic,
            _ => return None,
        };
        let calibration = (self.calibrated.load(Ordering::Relaxed) == 1).then(|| Calibration {
            stamp_us: self.stamp_us.load(Ordering::Relaxed),
            boot_from_us: self.boot_from_us.load(Ordering::Relaxed),
            boot_to_us: self.boot_to_us.load(Ordering::Relaxed),
        });
        Some(Declaration { clock, calibration })
    }

    fn publish(&self, declaration: Declaration) {
        let clock = match declaration.clock {
            Clock::Boot => CLOCK_BOOT,
            Clock::Monotonic => CLOCK_MONOTONIC,
        };
        self.clock.store(clock, Ordering::Relaxed);
        if let Some(c) = declaration.calibration {
            self.stamp_us.store(c.stamp_us, Ordering::Relaxed);
            self.boot_from_us.store(c.boot_from_us, Ordering::Relaxed);
            self.boot_to_us.store(c.boot_to_us, Ordering::Relaxed);
            self.calibrated.store(1, Ordering::Relaxed);
        }
        self.state.store(PUBLISHED, Ordering::Release);
    }
}

/// A producer's end of the report, shared by all its threads.
pub struct Reporter {
    mapping: Mapping,
}

impl Reporter {
    /// Attach to the report beside the FIFO at `fifo`, the path in
    /// `BROKKR_MARKER_FIFO`, and [`declare`](Self::declare) the clock.
    ///
    /// # Errors
    ///
    /// There is no report to attach to: this brokkr offers none (`NotFound`),
    /// procfs doesn't show its process, or what is there is not this FIFO's
    /// report. The lines are worth sending all the same.
    pub fn open(
        fifo: &Path,
        clock: Clock,
        stamp: impl FnOnce() -> Option<i64>,
    ) -> io::Result<Self> {
        let name = fifo_name(fifo)?;
        let file = open_page(&read_locator(&locator_path(fifo))?)?;
        let mapping = Mapping::new(&file)?;
        let page = mapping.page();
        let ours = page.magic.load(Ordering::Acquire) == PAGE_MAGIC
            && page.fifo_len.load(Ordering::Relaxed) == name.len() as u64
            && page
                .fifo
                .iter()
                .zip(name.as_bytes())
                .all(|(held, byte)| held.load(Ordering::Relaxed) == *byte);
        if !ours {
            return Err(invalid("the report belongs to another FIFO"));
        }
        let reporter = Self { mapping };
        reporter.declare(clock, stamp);
        Ok(reporter)
    }

    /// Say which clock the stamps advance on from here on, and make one stamp
    /// for brokkr to place on its own timeline. `stamp` returns what a line
    /// written now would carry, `None` when no stamp can be made. A process
    /// not known to share brokkr's time namespace may read a boot clock with
    /// an offset, so its stamp is not placed.
    pub fn declare(&self, clock: Clock, stamp: impl FnOnce() -> Option<i64>) {
        let page = self.mapping.page();
        let index = page.declarations.fetch_add(1, Ordering::SeqCst);
        let from = boot_us();
        let stamp_us = stamp();
        let to = boot_us();
        // Two unknown namespaces are not known to be one.
        let ours = time_namespace();
        let comparable = ours != 0 && page.time_ns.load(Ordering::Relaxed) == ours;
        let calibration = match (from, stamp_us, to) {
            (Some(boot_from_us), Some(stamp_us), Some(boot_to_us)) if comparable => {
                Some(Calibration {
                    stamp_us,
                    boot_from_us,
                    boot_to_us,
                })
            }
            _ => None,
        };
        if let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|index| page.clocks.get(index))
        {
            slot.publish(Declaration { clock, calibration });
        }
    }

    /// Count one line before doing anything for it, its stamp included.
    pub fn attempt(&self) -> Attempt<'_> {
        let page = self.mapping.page();
        page.attempted.fetch_add(1, Ordering::SeqCst);
        Attempt { page }
    }
}

/// One line on its way out. Dropped without an outcome, it stays an attempt
/// with no known one.
#[must_use = "an attempt without an outcome is reported as unknown"]
pub struct Attempt<'a> {
    page: &'a Page,
}

impl Attempt<'_> {
    /// One write took the whole line, newline included.
    pub fn whole(self) {
        self.page.whole.fetch_add(1, Ordering::SeqCst);
    }

    /// The line did not go out whole, or no write was made for it.
    pub fn failed(self) {
        self.page.failed.fetch_add(1, Ordering::SeqCst);
    }

    /// The outcome of [`emit`](brokkr_marker_fifo::emit).
    pub fn record(self, sent: &Sent) {
        match sent {
            Sent::Whole => self.whole(),
            Sent::Dropped | Sent::Torn | Sent::Failed(_) => self.failed(),
        }
    }
}

/// The process and descriptor a locator names.
struct Locator {
    pid: u32,
    fd: u32,
}

fn read_locator(path: &Path) -> io::Result<Locator> {
    use std::io::Read as _;

    // Whatever is at the path is opened without waiting for a peer, and only
    // a regular file is read.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("the report locator is not a regular file"));
    }
    let mut text = String::new();
    file.take(LOCATOR_MAX as u64).read_to_string(&mut text)?;
    parse_locator(&text).ok_or_else(|| invalid("not a report locator of this version"))
}

fn parse_locator(text: &str) -> Option<Locator> {
    let line = text
        .strip_prefix(LOCATOR_MAGIC)?
        .strip_prefix('\n')?
        .strip_suffix('\n')?;
    let (pid, fd) = line.split_once(' ')?;
    Some(Locator {
        pid: pid.parse().ok()?,
        fd: fd.parse().ok()?,
    })
}

/// Reopen the memfd a locator names. The descriptor may be another one by
/// now, so its name is read before it is opened and its seals after.
fn open_page(locator: &Locator) -> io::Result<File> {
    let entry = PathBuf::from(format!("/proc/{}/fd/{}", locator.pid, locator.fd));
    let target = std::fs::read_link(&entry)?;
    let named = target
        .as_os_str()
        .as_bytes()
        .strip_prefix(b"/memfd:")
        .is_some_and(|rest| rest.starts_with(LOCATOR_MAGIC.as_bytes()));
    if !named {
        return Err(invalid("the report's descriptor is gone"));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(&entry)?;
    // SAFETY: F_GET_SEALS takes no argument and touches no memory of ours.
    let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(io::Error::last_os_error());
    }
    if seals & libc::F_SEAL_SHRINK == 0 || file.metadata()?.len() != PAGE_BYTES as u64 {
        return Err(invalid("the report's descriptor is not a sealed report"));
    }
    Ok(file)
}

/// This process's time namespace, by inode. 0 when procfs doesn't name one.
fn time_namespace() -> u64 {
    std::fs::metadata("/proc/self/ns/time").map_or(0, |ns| std::os::unix::fs::MetadataExt::ino(&ns))
}

/// `CLOCK_BOOTTIME` in microseconds.
fn boot_us() -> Option<i64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call's duration.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut ts) } != 0 {
        return None;
    }
    ts.tv_sec
        .checked_mul(1_000_000)?
        .checked_add(ts.tv_nsec / 1_000)
}

#[cfg(test)]
mod tests;
