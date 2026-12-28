//! Page-cache preparation of a script bench call's inputs (`cold` and
//! `warm`, `docs/commands/bench.md`), and the prerequisites a preflight
//! checks of them (`page_cache()`).
//!
//! Everything acts on a descriptor brokkr opened, never on a path again.
//! Every file of a call is prepared before any is scanned, so preparing one
//! cannot silently undo the observation of another. What a scan reports is
//! what brokkr accumulated while it queried every page of each file, not
//! one simultaneous snapshot; the kernel reports a page under read as not
//! resident, and nothing here keeps the cache as it was found once the
//! child runs.
//!
//! Residency is believed only where the kernel discloses it. To a process
//! that neither owns the file, is capable over it nor may write it, Linux
//! reports every page resident, which would pass a warm check on a
//! fabricated answer. brokkr reconstructs none of those conditions: user
//! namespaces and mapped mounts can make unequal owners compare equal, a
//! read-only mount refuses a write the kernel's own check would allow, and a
//! stacked filesystem can map a backing file whose owner differs from the
//! descriptor's. It asks `mincore` itself about a page of the same open file
//! far beyond ordinary inputs. The withheld answer is never "not resident",
//! so that answer shows residency disclosed, for the file actually mapped and
//! by whichever condition; any other answer is a refusal, including a page
//! really cached there.
//!
//! It is asked before the preparation and again after the scan. The kernel
//! decides anew for each stretch of a scan, and hides an error met in
//! deciding as it hides a refusal, so this rests on two assumptions: that its
//! decision, and the file a mapping of the descriptor reaches, stay the same
//! between the two askings. An empty file has no residency to disclose and is
//! never mapped.

use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};

use brokkr_bench_store::{CacheFile, CacheMode};

brokkr_policy::declare! {
    pub(crate) CACHE_POLICIES in "src/bench/cache.rs" {
        /// Bytes of a file one scan window maps.
        const SCAN_WINDOW: Bytes(u64) = 1 << 30;
        "Page residency scan window";
        /// Bytes one warming read asks for.
        const READ_WINDOW: Bytes(usize) = 8 << 20;
        "Page cache warm-read window";
    }
}

/// Where in a file the disclosure probe looks: a multiple of any page size,
/// far beyond ordinary inputs, within what 64-bit Linux maps of a regular
/// file unless its filesystem refuses.
/// A page really cached there is only a refusal.
const PROBE_OFFSET: u64 = 1 << 62;

/// Why a preparation or a check did not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Interrupted,
    Failed(String),
}

/// One file a call prepares: every path it was listed under, the mode, and
/// the descriptor brokkr opened it through.
pub(crate) struct Target {
    pub(crate) paths: Vec<String>,
    pub(crate) mode: CacheMode,
    pub(crate) file: File,
}

/// What became of one file, for a failure's account.
enum State {
    NotAttempted,
    Prepared,
    Scanned(u64),
    Failed(String),
}

/// Prepare every target, then scan each, then check sizes and disclosure
/// again. `stop` is asked between windows. Returns each file's account and
/// the scan interval as instants, or a failure whose reason accounts for
/// every file.
pub(crate) fn prepare(
    targets: &[Target],
    stop: &dyn Fn() -> bool,
) -> Result<(Vec<CacheFile>, std::time::Instant, std::time::Instant), Failure> {
    let mut states: Vec<State> = targets.iter().map(|_| State::NotAttempted).collect();
    let account = |states: &[State], why: String| account(targets, states, &why);
    let mut sizes = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        let step = size(&target.file).and_then(|size| {
            observable(&target.file, size)?;
            match target.mode {
                CacheMode::Cold => evict(&target.file)?,
                CacheMode::Warm => warm(&target.file, size, stop)?,
            }
            Ok(size)
        });
        match step {
            Ok(size) => {
                sizes.push(size);
                states[idx] = State::Prepared;
            }
            Err(Failure::Interrupted) => return Err(Failure::Interrupted),
            Err(Failure::Failed(why)) => {
                states[idx] = State::Failed(why);
                return Err(account(&states, "a file could not be prepared".to_owned()));
            }
        }
    }
    let scan_from = std::time::Instant::now();
    let mut resident = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        match resident_bytes(&target.file, sizes[idx], stop) {
            Ok(bytes) => {
                resident.push(bytes);
                states[idx] = State::Scanned(bytes);
            }
            Err(Failure::Interrupted) => return Err(Failure::Interrupted),
            Err(Failure::Failed(why)) => {
                states[idx] = State::Failed(why);
                return Err(account(&states, "a file could not be scanned".to_owned()));
            }
        }
    }
    let scan_to = std::time::Instant::now();
    for (idx, target) in targets.iter().enumerate() {
        // The size it was scanned at decides whether its residency needed
        // disclosing; one that changed fails either way.
        let (what, step) = match size(&target.file) {
            Ok(now) if now == sizes[idx] => (
                "a file's residency could not be established again",
                observable(&target.file, now),
            ),
            Ok(now) => (
                "a file changed",
                Err(Failure::Failed(format!(
                    "its size changed from {} to {now} bytes during preparation",
                    sizes[idx]
                ))),
            ),
            Err(failure) => ("a file could not be inspected again", Err(failure)),
        };
        match step {
            Ok(()) => {}
            Err(Failure::Interrupted) => return Err(Failure::Interrupted),
            Err(Failure::Failed(why)) => {
                states[idx] = State::Failed(format!("after the scan, {why}"));
                return Err(account(&states, what.to_owned()));
            }
        }
    }
    let mut files = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        let (bytes, found) = (sizes[idx], resident[idx]);
        if let Some(why) = unestablished(target.mode, bytes, found) {
            states[idx] = State::Failed(why);
            return Err(account(
                &states,
                "a file is not in the state asked".to_owned(),
            ));
        }
        files.push(CacheFile {
            paths: target.paths.clone(),
            mode: target.mode,
            bytes,
            resident: found,
        });
    }
    Ok((files, scan_from, scan_to))
}

/// A failure naming `why` and what became of every file.
fn account(targets: &[Target], states: &[State], why: &str) -> Failure {
    let files: Vec<String> = targets
        .iter()
        .zip(states)
        .map(|(target, state)| {
            let shown = format!("{} {}", target.mode.name(), target.paths.join(", "));
            match state {
                State::NotAttempted => format!("{shown}: not attempted"),
                State::Prepared => format!("{shown}: prepared, not scanned"),
                State::Scanned(resident) => format!("{shown}: {resident} bytes resident"),
                State::Failed(why) => format!("{shown}: {why}"),
            }
        })
        .collect();
    Failure::Failed(format!(
        "page-cache preparation not established: {why} ({})",
        files.join("; ")
    ))
}

/// Why `found` resident bytes of `bytes` is not `mode`, stating what was
/// seen and what can cause it, never one cause as fact.
fn unestablished(mode: CacheMode, bytes: u64, found: u64) -> Option<String> {
    match mode {
        CacheMode::Cold if found != 0 => Some(format!(
            "{found} of its {bytes} bytes stayed resident after it was advised out: a filesystem \
             whose pages are its storage (tmpfs), a mapping or another reader can keep them"
        )),
        CacheMode::Warm if found != bytes => Some(format!(
            "{found} of its {bytes} bytes were resident after it was read through: memory \
             pressure, a memory limit on brokkr or other warm files can reclaim them"
        )),
        _ => None,
    }
}

/// Check the descriptor and scan primitives both modes use. The execution
/// scan decides cold or warm. A filesystem type alone cannot rule out a
/// cold file with no data pages, such as an empty or sparse tmpfs file.
pub(crate) fn prerequisites(file: &File, _mode: CacheMode) -> Result<(), String> {
    let len = size(file).map_err(reason)?;
    observable(file, len).map_err(reason)?;
    let page = page_size().map_err(reason)?;
    if len > 0 {
        scan_window(file, 0, len.min(page), page).map_err(reason)?;
    }
    Ok(())
}

fn reason(failure: Failure) -> String {
    match failure {
        Failure::Interrupted => "interrupted".to_owned(),
        Failure::Failed(why) => why,
    }
}

/// Whether the kernel discloses the residency of `file`, of `size` bytes, to
/// brokkr: it answers for a far page that it is not resident, which it never
/// does while withholding (module doc).
fn observable(file: &File, size: u64) -> Result<(), Failure> {
    if size == 0 {
        return Ok(());
    }
    pages_are_cached(file)?;
    let page = page_size()?;
    let probed = scan_window(file, PROBE_OFFSET, page, page).map_err(|failure| match failure {
        Failure::Interrupted => Failure::Interrupted,
        Failure::Failed(why) => Failure::Failed(format!(
            "brokkr cannot establish that its page-cache residency is observable: {why}"
        )),
    })?;
    if probed.iter().all(|held| held & 1 == 0) {
        return Ok(());
    }
    Err(Failure::Failed(
        "brokkr cannot establish that its page-cache residency is observable: the probe page \
         is reported resident, as the kernel reports every page when it withholds a file's \
         residency; it discloses one to a process that owns the file, is capable over it or may \
         write it"
            .to_owned(),
    ))
}

/// Refuse a file directly on hugetlbfs: `mincore` answers there from the
/// mapping's own huge pages, not from what the file holds, and a mapping of
/// it cannot be released by the page. One behind a stacked filesystem is not
/// seen here.
fn pages_are_cached(file: &File) -> Result<(), Failure> {
    // SAFETY: an all-zero statfs is a valid out-struct.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid descriptor and a live out-struct.
    if unsafe { libc::fstatfs(file.as_raw_fd(), &raw mut stat) } != 0 {
        return Err(Failure::Failed(format!(
            "cannot inspect its filesystem: {}",
            std::io::Error::last_os_error()
        )));
    }
    if stat.f_type == libc::HUGETLBFS_MAGIC {
        return Err(Failure::Failed(
            "it is on hugetlbfs, where the kernel does not report what a file keeps in memory"
                .to_owned(),
        ));
    }
    Ok(())
}

fn size(file: &File) -> Result<u64, Failure> {
    file.metadata()
        .map(|m| m.size())
        .map_err(|e| Failure::Failed(format!("cannot inspect it: {e}")))
}

fn page_size() -> Result<u64, Failure> {
    // SAFETY: sysconf with a valid name.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| Failure::Failed("the page size is unknown".to_owned()))
}

/// Write back what is dirty, then advise the whole file out of the cache.
fn evict(file: &File) -> Result<(), Failure> {
    file.sync_data().map_err(|e| {
        Failure::Failed(format!("cannot write it back before advising it out: {e}"))
    })?;
    // SAFETY: a valid descriptor; offset and length 0 cover the whole file.
    let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Failure::Failed(format!(
            "cannot advise it out of the page cache: {}",
            std::io::Error::from_raw_os_error(rc)
        )))
    }
}

/// Read the whole of `size` bytes through, positionally, so no shared
/// offset moves; a file that ends early is refused.
fn warm(file: &File, size: u64, stop: &dyn Fn() -> bool) -> Result<(), Failure> {
    let mut buffer = vec![0u8; READ_WINDOW];
    let mut offset = 0u64;
    while offset < size {
        if stop() {
            return Err(Failure::Interrupted);
        }
        let want = usize::try_from((size - offset).min(READ_WINDOW as u64)).unwrap_or(READ_WINDOW);
        match file.read_at(&mut buffer[..want], offset) {
            Ok(0) => {
                return Err(Failure::Failed(format!(
                    "it ended at {offset} of the {size} bytes it held when prepared"
                )));
            }
            Ok(n) => offset += n as u64,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(Failure::Failed(format!("cannot read it through: {e}")));
            }
        }
    }
    Ok(())
}

/// The bytes of the first `size` the page cache holds, each resident page
/// counted up to the file's end, scanned in bounded windows of an untouched
/// read-only mapping.
fn resident_bytes(file: &File, size: u64, stop: &dyn Fn() -> bool) -> Result<u64, Failure> {
    let page = page_size()?;
    let window = SCAN_WINDOW - SCAN_WINDOW % page;
    let mut resident = 0u64;
    let mut offset = 0u64;
    while offset < size {
        if stop() {
            return Err(Failure::Interrupted);
        }
        let span = (size - offset).min(window);
        let pages = scan_window(file, offset, span, page)?;
        for (idx, held) in pages.iter().enumerate() {
            if held & 1 == 1 {
                let start = offset + idx as u64 * page;
                resident += (size - start).min(page);
            }
        }
        offset += span;
    }
    Ok(resident)
}

/// One window's residency vector: a byte per page of `span` bytes at
/// `offset`, a page-aligned offset, which need not be inside the file.
fn scan_window(file: &File, offset: u64, span: u64, page: u64) -> Result<Vec<u8>, Failure> {
    let fail = |why: String| Failure::Failed(why);
    let map_len =
        usize::try_from(span).map_err(|_| fail("a scan window does not fit memory".to_owned()))?;
    let pages = usize::try_from(span.div_ceil(page))
        .map_err(|_| fail("a scan window does not fit memory".to_owned()))?;
    let map_offset = libc::off_t::try_from(offset)
        .map_err(|_| fail(format!("offset {offset} is out of range")))?;
    // SAFETY: a new read-only shared mapping, unmapped below. It is never
    // touched, so a range past the file's end cannot fault.
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            map_offset,
        )
    };
    if addr == libc::MAP_FAILED {
        return Err(fail(format!(
            "cannot map it to scan its residency: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut vec = vec![0u8; pages];
    // SAFETY: `addr` maps `map_len` bytes and `vec` holds one byte per page.
    let rc = unsafe { libc::mincore(addr, map_len, vec.as_mut_ptr()) };
    let error = std::io::Error::last_os_error();
    // SAFETY: the mapping made above, unmapped once.
    let unmapped = unsafe { libc::munmap(addr, map_len) };
    let unmap_error = std::io::Error::last_os_error();
    if rc != 0 {
        return Err(fail(format!(
            "cannot read its page-cache residency: {error}"
        )));
    }
    if unmapped != 0 {
        return Err(fail(format!(
            "cannot unmap it after reading its residency: {unmap_error}"
        )));
    }
    Ok(vec)
}

/// A file's identity, for grouping and alias checks.
pub(crate) fn inode(file: &File) -> std::io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
