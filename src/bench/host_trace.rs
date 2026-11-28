//! The host's memory writeback and scratch-device state around and through
//! one script-bench iteration, and the cell cursor that names the iteration
//! before it on this host.
//!
//! Every reading is stamped with `CLOCK_BOOTTIME`, read just after it, so
//! readings with the same boot and clock offset order and subtract across
//! iterations, arms and invocations. The device is the block device holding
//! the iteration container, resolved through sysfs. Counters are cumulative.
//! Readers derive deltas within one boot and one device instance.
//!
//! A [`Sampler`] thread reads between the readings taken before `bench()`
//! and after it, under the run-wide [`RUN_READINGS`] budget. The cursor is
//! written in progress at an iteration's start and ended after its release.
//! The reader's derivations, [`window`] and [`gap`], live here so
//! `brokkr results` and the sidecar phase views derive them alike.

use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::bench::store::{Cell, Cursor, Device, DeviceCounters, DeviceLayer, Reading};
use crate::host::memory::ProcMeminfo;

/// How often the sampler reads, as the sidecar samples a child.
const INTERVAL: Duration = crate::sidecar::DEFAULT_MEASUREMENT_TUNABLES.sample_interval;

/// The periodic readings one run may keep across its iterations.
pub(crate) const RUN_READINGS: usize = 100_000;

/// The block device holding `path`: the whole disk when the filesystem is
/// on a partition, else the filesystem's own node. `None` for a filesystem
/// with no single block device behind its `st_dev` (btrfs, overlay, tmpfs).
pub(crate) fn resolve_device(path: &Path) -> Option<Device> {
    use std::os::unix::fs::MetadataExt;
    let dev = std::fs::metadata(path).ok()?.dev();
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    // A synthetic filesystem can span several backing stores or have no
    // device at all. Keep memory readings without guessing a backing disk.
    if major == 0 {
        return None;
    }
    let node = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    let (node, major, minor) = if node.join("partition").exists() {
        let parent = node.parent()?.to_path_buf();
        let (pmaj, pmin) = dev_numbers(&parent)?;
        (parent, pmaj, pmin)
    } else {
        (node, major, minor)
    };
    let name = node.file_name()?.to_str()?.to_owned();
    let layer = if node
        .join("slaves")
        .read_dir()
        .is_ok_and(|mut d| d.next().is_some())
        || name.starts_with("loop")
    {
        DeviceLayer::Mapped
    } else {
        DeviceLayer::Disk
    };
    let diskseq = std::fs::read_to_string(node.join("diskseq"))
        .ok()
        .and_then(|s| s.trim().parse().ok());
    Some(Device {
        name,
        major,
        minor,
        layer,
        diskseq,
    })
}

/// A sysfs block node's `dev` file, `MAJOR:MINOR`.
fn dev_numbers(node: &Path) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(node.join("dev")).ok()?;
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The counters of a `/sys/class/block/NAME/stat` line: fields 5 to 9 and,
/// where the kernel has them, 14 (`Documentation/block/stat.rst`).
pub(crate) fn parse_stat(text: &str) -> Option<DeviceCounters> {
    let fields: Vec<i64> = text
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    if fields.len() < 11 {
        return None;
    }
    Some(DeviceCounters {
        writes_completed: fields[4],
        sectors_written: fields[6],
        write_ticks_ms: fields[7],
        in_flight: fields[8],
        sectors_discarded: fields.get(13).copied(),
    })
}

/// One reading now: meminfo, then the device, then the boot clock, which
/// keeps counting through suspend. The device's counters are kept only while
/// its name still holds the instance resolved: its numbers and, where it has
/// one, its `diskseq` unchanged. `None` when the clock can't be read, so no
/// reading carries a made-up stamp.
pub(crate) fn read(device: Option<&Device>) -> Option<Reading> {
    let memory = ProcMeminfo::read();
    let device = device.and_then(|d| {
        let node = PathBuf::from(format!("/sys/class/block/{}", d.name));
        let stat = std::fs::read_to_string(node.join("stat")).ok()?;
        let same = dev_numbers(&node) == Some((d.major, d.minor))
            && d.diskseq.is_none_or(|seq| {
                std::fs::read_to_string(node.join("diskseq"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    == Some(seq)
            });
        same.then(|| parse_stat(&stat)).flatten()
    });
    let at = crate::boot_clock::BootInstant::now().ok()?;
    Some(Reading {
        at_us: at.as_us(),
        dirty_kb: memory.dirty_kib.and_then(|kib| i64::try_from(kib).ok()),
        writeback_kb: memory.writeback_kib.and_then(|kib| i64::try_from(kib).ok()),
        device,
    })
}

/// The periodic sampler: a thread reading every [`INTERVAL`] until stopped.
pub(crate) struct Sampler {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<std::thread::JoinHandle<(Vec<Reading>, bool)>>,
}

impl Sampler {
    /// Start sampling `device`, keeping at most `budget` readings.
    pub(crate) fn start(device: Option<Device>, budget: usize) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("host-trace".to_owned())
            .spawn(move || {
                let (lock, wake) = &*flag;
                let mut readings = Vec::new();
                let mut capped = false;
                let Ok(mut stopped) = lock.lock() else {
                    return (readings, capped);
                };
                loop {
                    // A stop signalled before this thread first took the
                    // lock has already notified: never wait past it.
                    if *stopped {
                        return (readings, capped);
                    }
                    let Ok((guard, timeout)) = wake.wait_timeout(stopped, INTERVAL) else {
                        return (readings, capped);
                    };
                    stopped = guard;
                    if *stopped {
                        return (readings, capped);
                    }
                    if !timeout.timed_out() {
                        continue;
                    }
                    if readings.len() < budget {
                        // A reading whose clock read failed is left out.
                        readings.extend(read(device.as_ref()));
                    } else {
                        capped = true;
                    }
                }
            });
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(error) => {
                crate::output::detail(&format!("host trace sampler did not start: {error}"));
                None
            }
        };
        Self { stop, thread }
    }

    /// Stop and join: the readings kept and whether any were dropped.
    pub(crate) fn finish(mut self) -> (Vec<Reading>, bool) {
        self.signal();
        // Boundary readings still describe the iteration when periodic
        // sampling fails. The document has no sampler-status field.
        match self.thread.take().map(std::thread::JoinHandle::join) {
            Some(Ok(result)) => result,
            Some(Err(_)) => {
                crate::output::detail("host trace sampler did not return its readings");
                (Vec::new(), false)
            }
            None => (Vec::new(), false),
        }
    }

    fn signal(&self) {
        let (lock, wake) = &*self.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
        }
        wake.notify_all();
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.signal();
    }
}

/// Host state shared by consecutive cells under the global lock. The guard
/// stays live through release, including when the command is stopping.
pub(crate) struct CellCursor {
    _hold: crate::lockfile::LockGuard,
    path: PathBuf,
    boot_offset: Option<(i64, u32)>,
}

/// Why a cell's in-progress cursor was not written.
#[derive(Debug)]
pub(crate) enum CursorStartError {
    /// No cursor could be opened: no hold, or no home to keep it in.
    Locate(io::Error),
    /// The start write failed. `cleanup` is the removal of the older entry,
    /// which must not outlive this cell unseen.
    Write {
        path: PathBuf,
        source: io::Error,
        cleanup: io::Result<()>,
    },
}

impl std::fmt::Display for CursorStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locate(error) => write!(f, "bench cell cursor not opened: {error}"),
            Self::Write {
                path,
                source,
                cleanup,
            } => {
                write!(
                    f,
                    "bench cell cursor {} not written: {source}; ",
                    crate::output::path(path)
                )?;
                match cleanup {
                    Ok(()) => f.write_str("the older entry was cleared"),
                    Err(error) => write!(f, "could not clear the older entry ({error})"),
                }
            }
        }
    }
}

/// `PROJECT/BENCH run UUID iteration N`, counting iterations from one.
fn cell_label(cell: &Cell) -> String {
    format!(
        "{}/{} run {} iteration {}",
        cell.project,
        cell.bench,
        cell.run,
        u64::from(cell.iteration) + 1
    )
}

/// This envelope belongs to the local cursor only. A stored run embeds the
/// cursor evidence with its existing schema, after the writer checks it.
#[derive(Deserialize, Serialize)]
struct CursorFile {
    boot_offset: Option<(i64, u32)>,
    cursor: Cursor,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PersistedCursor {
    Scoped(CursorFile),
    Legacy(Cursor),
}

impl CellCursor {
    fn locked() -> io::Result<Self> {
        let hold = crate::lockfile::live_hold()
            .ok_or_else(|| io::Error::other("no brokkr lock is held for the bench cell cursor"))?;
        let path = crate::lockfile::cell_cursor_path()
            .ok_or_else(|| io::Error::other("no home to keep the bench cell cursor in"))?;
        Ok(Self {
            _hold: hold,
            path,
            boot_offset: boot_clock_offset(),
        })
    }

    /// Read the predecessor and publish this cell before its reset or sample.
    /// A start that could not be written is returned for the caller to
    /// report, once, with its cause.
    pub(crate) fn begin(
        cell: &Cell,
    ) -> (Option<Self>, Option<Cursor>, Result<(), CursorStartError>) {
        let cursor = match Self::locked() {
            Ok(cursor) => cursor,
            Err(error) => return (None, None, Err(CursorStartError::Locate(error))),
        };
        let previous = match cursor.read(cell.boot_id.as_deref()) {
            Ok(previous) => previous,
            Err(error) => {
                crate::output::detail(&format!(
                    "bench cell cursor {} could not be read for {}: {error}",
                    crate::output::path(&cursor.path),
                    cell_label(cell)
                ));
                None
            }
        };
        let started = match cursor.write(Cursor::InProgress { cell: cell.clone() }) {
            Ok(()) => Ok(()),
            Err(source) => Err(CursorStartError::Write {
                path: cursor.path.clone(),
                source,
                cleanup: cursor.clear(),
            }),
        };
        (Some(cursor), previous, started)
    }

    /// Publish the release observation, or keep the in-progress entry when
    /// the boot clock could not stamp the release.
    pub(crate) fn end(&self, cell: &Cell, ended: Option<Cursor>) {
        match ended.map(|cursor| self.write(cursor)) {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                crate::output::warn(&format!(
                    "bench cell cursor {} not written for {}: {error}",
                    crate::output::path(&self.path),
                    cell_label(cell)
                ));
            }
            None => {
                crate::output::warn(&format!(
                    "bench cell cursor {} not ended for {}: the boot clock could not be read",
                    crate::output::path(&self.path),
                    cell_label(cell)
                ));
            }
        }
    }

    /// A missing file or an ending with an unproven clock gives no
    /// predecessor. Read and decode failures remain distinct I/O errors.
    fn read(&self, boot_id: Option<&str>) -> io::Result<Option<Cursor>> {
        // Replacement writes a regular file. A damaged state entry must
        // not wait for a FIFO writer or follow a link to unrelated data.
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let (cursor, offset) = match serde_json::from_str(&text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        {
            PersistedCursor::Scoped(file) => (file.cursor, file.boot_offset),
            PersistedCursor::Legacy(cursor) => (cursor, None),
        };
        // A time namespace can change CLOCK_BOOTTIME without changing the
        // boot ID. Keep unended and other-boot predecessors, whose readings
        // cannot produce a gap, without requiring an offset for them.
        if let Cursor::Ended { cell, .. } = &cursor
            && boot_id.is_some()
            && cell.boot_id.as_deref() == boot_id
            && (offset.is_none() || offset != self.boot_offset)
        {
            return Ok(None);
        }
        Ok(Some(cursor))
    }

    fn write(&self, cursor: Cursor) -> io::Result<()> {
        write_cursor_at(
            &self.path,
            &CursorFile {
                boot_offset: self.boot_offset,
                cursor,
            },
        )
    }

    /// Clear a failed cell's stale predecessor, reporting a removal error
    /// so the caller can say that the older entry may still be there.
    fn clear(&self) -> io::Result<()> {
        let removed = std::fs::remove_file(&self.path); // gate: brokkr's own state, no launch uses it
        match removed {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

fn boot_clock_offset() -> Option<(i64, u32)> {
    let offsets = std::fs::read_to_string("/proc/thread-self/timens_offsets").ok()?;
    for line in offsets.lines() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() == Some("boottime") {
            let seconds = fields.next()?.parse().ok()?;
            let nanos = fields.next()?.parse().ok()?;
            return (fields.next().is_none() && nanos < 1_000_000_000).then_some((seconds, nanos));
        }
    }
    None
}

fn write_cursor_at(path: &Path, cursor: &impl Serialize) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec(cursor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // Diagnostic state uses the atomic tier. Replace the cursor entry itself.
    crate::atomic_write::replace_no_follow(path, &bytes, None)
}

/// Which iteration a cursor names.
pub(crate) fn cell(run: &str, project: &str, bench: &str, iteration: usize) -> Cell {
    // A running invocation stays on one kernel. Reuse the shared boot ID
    // reader and keep its answer across cells.
    static BOOT_ID: LazyLock<Option<crate::process::BootId>> =
        LazyLock::new(crate::process::local_boot_id);
    Cell {
        run: run.to_owned(),
        project: project.to_owned(),
        bench: bench.to_owned(),
        iteration: u32::try_from(iteration).unwrap_or(u32::MAX),
        boot_id: BOOT_ID.as_ref().map(|id| id.as_str().to_owned()),
    }
}

/// When `fstrim.timer` last triggered: its persistent stamp's mtime.
pub(crate) fn fstrim_timer_unix_ms() -> Option<i64> {
    // This field observes the standard persistent system timer stamp.
    // Other schedulers and nonpersistent timers have no equivalent stamp.
    // This is wall-clock provenance, independent of the cell's boot clock.
    let modified = std::fs::metadata("/var/lib/systemd/timers/stamp-fstrim.timer")
        .ok()?
        .modified()
        .ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// What a window of readings shows: sampled gauges, and device deltas
/// between its first and last reading that carry counters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Window {
    pub readings: usize,
    pub peak_dirty_kb: Option<i64>,
    pub peak_writeback_kb: Option<i64>,
    pub peak_in_flight: Option<i64>,
    /// Absent with fewer than two device readings, or across a counter
    /// regression (a reset). Whole KiB, an odd sector rounded down.
    pub written_kb: Option<i64>,
    pub discarded_kb: Option<i64>,
    /// Mean block-layer write wait per completed request, queueing
    /// included; absent when no write completed.
    pub write_wait_ms: Option<f64>,
}

/// Every reading of `trace` stamped within `[from_us, to_us]`, boundary
/// readings included, summarized.
pub(crate) fn window(trace: &crate::bench::store::HostTrace, from_us: i64, to_us: i64) -> Window {
    let all = trace
        .start
        .iter()
        .chain(&trace.readings)
        .chain(&trace.end)
        .filter(|r| r.at_us >= from_us && r.at_us <= to_us);
    summarize(all)
}

pub(crate) fn summarize<'a>(readings: impl Iterator<Item = &'a Reading>) -> Window {
    let mut w = Window::default();
    let mut first: Option<DeviceCounters> = None;
    let mut last: Option<DeviceCounters> = None;
    let mut regressed = false;
    let mut counted = 0_usize;
    let mut last_discarded: Option<i64> = None;
    for r in readings {
        w.readings += 1;
        w.peak_dirty_kb = w.peak_dirty_kb.max(r.dirty_kb);
        w.peak_writeback_kb = w.peak_writeback_kb.max(r.writeback_kb);
        if let Some(d) = r.device {
            w.peak_in_flight = w.peak_in_flight.max(Some(d.in_flight));
            if let Some(prev) = last
                && (d.sectors_written < prev.sectors_written
                    || d.writes_completed < prev.writes_completed
                    || d.write_ticks_ms < prev.write_ticks_ms)
            {
                regressed = true;
            }
            // Against the last reading that had one, so a reading without
            // discards between two cannot hide a reset.
            if let Some(now) = d.sectors_discarded {
                if last_discarded.is_some_and(|before| now < before) {
                    regressed = true;
                }
                last_discarded = Some(now);
            }
            first.get_or_insert(d);
            last = Some(d);
            counted += 1;
        }
    }
    if let (Some(a), Some(b)) = (first, last)
        && !regressed
        && counted > 1
    {
        apply_delta(&mut w, &a, &b);
    }
    w
}

fn apply_delta(w: &mut Window, a: &DeviceCounters, b: &DeviceCounters) {
    w.written_kb = Some((b.sectors_written - a.sectors_written) / 2);
    w.discarded_kb = a
        .sectors_discarded
        .zip(b.sectors_discarded)
        .map(|(x, y)| (y - x) / 2);
    let writes = b.writes_completed - a.writes_completed;
    #[allow(clippy::cast_precision_loss)] // a display mean
    {
        w.write_wait_ms =
            (writes > 0).then(|| (b.write_ticks_ms - a.write_ticks_ms) as f64 / writes as f64);
    }
}

/// The gap from the previous recorded cell end to an iteration's start.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Gap {
    /// No cursor was found.
    None,
    /// The previous cell started and never recorded its end.
    Unended { cell: Cell },
    /// Another boot, an unknown one, or an end stamped after this start: no
    /// elapsed time or delta applies.
    OtherBoot { cell: Cell },
    /// The previous cell recorded its end, but this iteration's start
    /// reading is absent (its boot clock read failed): the gap is unknown.
    NoStart { cell: Cell },
    Ended {
        cell: Cell,
        elapsed_us: i64,
        release_completed: bool,
        /// Device deltas over the gap; absent when the device instance is
        /// not the same one (or not shown to be, without a diskseq on both)
        /// or the counters went backwards.
        device: Option<Window>,
    },
}

pub(crate) fn gap(trace: &crate::bench::store::HostTrace) -> Gap {
    let Some(previous) = &trace.previous else {
        return Gap::None;
    };
    // The predecessor is named whatever this start holds; only the gap's
    // size needs the start reading.
    match previous {
        Cursor::InProgress { cell } => Gap::Unended { cell: cell.clone() },
        Cursor::Ended {
            cell,
            device,
            reading,
            release_completed,
        } => {
            let Some(start) = &trace.start else {
                return Gap::NoStart { cell: cell.clone() };
            };
            // Validation refuses a same-boot predecessor ending after this
            // start; a reversed pair is treated as another boot all the same.
            if cell.boot_id.is_none()
                || cell.boot_id != trace.boot_id
                || reading.at_us > start.at_us
            {
                return Gap::OtherBoot { cell: cell.clone() };
            }
            let same_device = match (device, &trace.device) {
                (Some(a), Some(b)) => {
                    a.name == b.name
                        && a.major == b.major
                        && a.minor == b.minor
                        && a.diskseq.is_some()
                        && a.diskseq == b.diskseq
                }
                _ => false,
            };
            let device = same_device
                .then(|| summarize([reading, start].into_iter()))
                .filter(|w| w.written_kb.is_some());
            Gap::Ended {
                cell: cell.clone(),
                elapsed_us: start.at_us - reading.at_us,
                release_completed: *release_completed,
                device,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn cursor_updates_with_an_obstruction_at_the_old_stage_name() {
        let dir = crate::test_scratch::scratch("host_trace", "cursor_publication");
        let path = dir.join("bench-cell.json");
        let legacy_stage = path.with_extension("json.tmp");
        std::fs::create_dir(&legacy_stage).unwrap();
        let cell = Cell {
            run: "run".into(),
            project: "project".into(),
            bench: "bench".into(),
            iteration: 0,
            boot_id: Some("boot".into()),
        };
        let started = Cursor::InProgress { cell: cell.clone() };
        write_cursor_at(&path, &started).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(serde_json::from_slice::<Cursor>(&bytes).unwrap(), started);

        let ended = Cursor::Ended {
            cell,
            device: None,
            reading: Reading {
                at_us: 10,
                dirty_kb: None,
                writeback_kb: None,
                device: None,
            },
            release_completed: true,
        };
        write_cursor_at(&path, &ended).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(serde_json::from_slice::<Cursor>(&bytes).unwrap(), ended);
        assert!(legacy_stage.is_dir());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn stat_line_parses_write_counters_and_discards() {
        let line = "  100 2 300 4   50 6 7000 80 3 90 100 9 1 4096 5 0 0";
        let c = parse_stat(line).unwrap();
        assert_eq!(
            (
                c.writes_completed,
                c.sectors_written,
                c.write_ticks_ms,
                c.in_flight
            ),
            (50, 7000, 80, 3)
        );
        assert_eq!(c.sectors_discarded, Some(4096));
        let old = "100 2 300 4 50 6 7000 80 3 90 100";
        assert_eq!(parse_stat(old).unwrap().sectors_discarded, None);
        assert!(parse_stat("1 2 3").is_none());
    }

    #[test]
    fn a_filesystem_without_a_block_device_resolves_none() {
        assert_eq!(resolve_device(Path::new("/proc")), None);
    }

    #[test]
    fn sampler_stops_promptly_and_respects_budget() {
        let sampler = Sampler::start(None, 0);
        std::thread::sleep(INTERVAL * 3);
        let (readings, capped) = sampler.finish();
        assert!(readings.is_empty());
        assert!(capped);
    }
}
