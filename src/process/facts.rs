//! Local procfs boot and namespace identity, uptime and clock tick units.

use std::num::NonZeroU32;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use super::{BootId, HostScope, NsInode};

/// Read the kernel's boot UUID. Record decoders also accept opaque tokens
/// from stored data, but a local reading must have the kernel's UUID shape.
pub fn local_boot_id() -> Option<BootId> {
    let value = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    parse_boot_id(&value)
}

fn parse_boot_id(value: &str) -> Option<BootId> {
    let uuid = value.trim().as_bytes();
    if uuid.len() != 36
        || !uuid.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    BootId::new(value)
}

/// Read an inode number from a namespace link.
pub fn namespace_inode(path: &str) -> Option<NsInode> {
    std::fs::metadata(path)
        .ok()
        .map(|metadata| NsInode::new(metadata.ino()))
}

/// Namespace facts remain individually optional for lock diagnostics.
#[derive(Clone, Copy)]
pub(crate) struct ProcNamespaces {
    pub(crate) pid: Option<NsInode>,
    pub(crate) time: Option<NsInode>,
}

impl ProcNamespaces {
    pub(crate) fn current() -> Self {
        Self {
            pid: namespace_inode("/proc/self/ns/pid"),
            // The reading thread's time namespace offsets the start ticks
            // and uptime it reads.
            time: namespace_inode("/proc/thread-self/ns/time"),
        }
    }

    pub(crate) fn scope(self) -> Option<HostScope> {
        Some(HostScope::new(local_boot_id()?, self.pid?, self.time?))
    }
}

/// The reading thread's boot-clock offset as seconds and nanoseconds.
pub(crate) fn boot_clock_offset() -> Option<(i64, u32)> {
    boot_clock_offset_at(Path::new("/proc"))
}

/// A kernel built without time namespaces has no `timens_offsets` entry
/// but a readable `thread-self`: no namespace can offset its boot clock,
/// so the offset is zero, not unknown.
fn boot_clock_offset_at(procfs: &Path) -> Option<(i64, u32)> {
    let thread = procfs.join("thread-self");
    let offsets = match std::fs::read_to_string(thread.join("timens_offsets")) {
        Ok(offsets) => offsets,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::metadata(&thread).is_ok_and(|m| m.is_dir()) =>
        {
            return Some((0, 0));
        }
        Err(_) => return None,
    };
    let mut fields = offsets.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.next() == Some("boottime")).then_some(fields)
    })?;
    let seconds = fields.next()?.parse().ok()?;
    let nanos = fields.next()?.parse().ok()?;
    (fields.next().is_none() && nanos < 1_000_000_000).then_some((seconds, nanos))
}

/// The rate used by procfs CPU and process start counters.
pub(crate) fn clock_ticks_per_second() -> Option<NonZeroU32> {
    // SAFETY: sysconf receives a constant selector and no pointers.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    NonZeroU32::new(u32::try_from(ticks).ok()?)
}

/// Convert procfs ticks to a duration using the rate at their source.
pub(crate) fn ticks_duration(ticks: u64, rate: NonZeroU32) -> Duration {
    let rate = u64::from(rate.get());
    Duration::from_secs(ticks / rate) + Duration::from_nanos(ticks % rate * 1_000_000_000 / rate)
}

pub(crate) fn uptime() -> Option<Duration> {
    uptime_at(Path::new("/proc"))
}

pub(super) fn uptime_at(procfs: &Path) -> Option<Duration> {
    let text = std::fs::read_to_string(procfs.join("uptime")).ok()?;
    parse_uptime(&text)
}

fn parse_uptime(text: &str) -> Option<Duration> {
    // The first field is decimal seconds. Parse it as an integer and
    // fractional part so every consumer rounds from the same reading.
    let reading = text.split_ascii_whitespace().next()?;
    let (seconds, fraction) = reading.split_once('.').unwrap_or((reading, "0"));
    let digits = u32::try_from(fraction.len()).ok()?;
    if digits > 9
        || !seconds.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let nanos = fraction.parse::<u32>().ok()? * 10_u32.pow(9 - digits);
    Some(Duration::new(seconds.parse().ok()?, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_keeps_fractional_seconds_and_rejects_invalid_readings() {
        assert_eq!(
            parse_uptime("19.98 6.01\n"),
            Some(Duration::from_millis(19_980))
        );
        assert_eq!(
            parse_uptime("0.000000001 0.00"),
            Some(Duration::from_nanos(1))
        );
        assert_eq!(parse_uptime("20"), Some(Duration::from_secs(20)));
        for bad in ["", "-1.00", "NaN", "1.", "1.0e3", "1.0000000001"] {
            assert_eq!(parse_uptime(bad), None);
        }
    }

    /// Without time namespaces the offset is zero, so consecutive cells
    /// agree on it and a same-boot predecessor is named.
    #[test]
    fn a_kernel_without_time_namespaces_reads_a_zero_boot_offset() {
        #![allow(clippy::unwrap_used)]
        let procfs = crate::test_scratch::SCRATCH.dir("facts", "timens_offsets");
        assert_eq!(boot_clock_offset_at(&procfs), None);
        let thread = procfs.join("thread-self");
        std::fs::create_dir_all(&thread).unwrap();
        assert_eq!(boot_clock_offset_at(&procfs), Some((0, 0)));
        std::fs::write(
            thread.join("timens_offsets"),
            "monotonic 0 0\nboottime 5 7\n",
        )
        .unwrap();
        assert_eq!(boot_clock_offset_at(&procfs), Some((5, 7)));
    }

    #[test]
    fn only_kernel_shaped_boot_ids_count_as_local_observations() {
        let uuid = "12c385f6-a12e-4c4f-9ade-b906438695c3";
        assert!(parse_boot_id(&format!("{uuid}\n")).is_some());
        assert!(parse_boot_id("not-a-kernel-uuid").is_none());
    }
}
