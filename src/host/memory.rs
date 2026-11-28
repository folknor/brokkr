//! Physical, swap and writeback readings from `/proc/meminfo`.

const KIB_PER_MIB: u64 = 1024;

/// The host-wide procfs readings, in KiB. A missing, unreadable or invalid
/// field stays absent, independently of the other fields.
#[derive(Debug, Default)]
pub(crate) struct ProcMeminfo {
    total_kib: Option<u64>,
    available_kib: Option<u64>,
    swap_total_kib: Option<u64>,
    swap_free_kib: Option<u64>,
    pub(crate) dirty_kib: Option<u64>,
    pub(crate) writeback_kib: Option<u64>,
}

impl ProcMeminfo {
    pub(crate) fn read() -> Self {
        std::fs::read_to_string("/proc/meminfo")
            .map_or_else(|_| Self::default(), |text| Self::parse(&text))
    }

    fn parse(text: &str) -> Self {
        let mut result = Self::default();
        for line in text.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            let field = match key {
                "MemTotal" => &mut result.total_kib,
                "MemAvailable" => &mut result.available_kib,
                "SwapTotal" => &mut result.swap_total_kib,
                "SwapFree" => &mut result.swap_free_kib,
                "Dirty" => &mut result.dirty_kib,
                "Writeback" => &mut result.writeback_kib,
                _ => continue,
            };
            let mut parts = rest.split_ascii_whitespace();
            if let (Some(value), Some("kB"), None) = (parts.next(), parts.next(), parts.next()) {
                *field = value.parse().ok();
            }
        }
        result
    }

    fn available_mib(&self) -> Option<u64> {
        self.available_kib.map(|kib| kib / KIB_PER_MIB)
    }
}

/// Host-wide `MemAvailable` in whole MiB, for stored bench and history evidence.
pub(crate) fn host_available_mib() -> Option<i64> {
    // A cgroup ceiling describes a different scope (and can belong to an
    // ancestor or the measured child). Keep this comparable to prior host
    // readings. Any cgroup headroom needs its own field and source.
    ProcMeminfo::read()
        .available_mib()
        .and_then(|mib| i64::try_from(mib).ok())
}

/// The `env` report's existing whole-MiB fields, with its zero fallback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MemoryInfo {
    pub total_mb: u64,
    pub available_mb: u64,
    pub swap_total_mb: u64,
    pub swap_free_mb: u64,
}

pub(crate) fn collect() -> MemoryInfo {
    // Keep the env report's numeric interface at this boundary. New stored
    // evidence uses the optional procfs readings above.
    let memory = ProcMeminfo::read();
    MemoryInfo {
        total_mb: memory.total_kib.unwrap_or_default() / KIB_PER_MIB,
        available_mb: memory.available_mib().unwrap_or_default(),
        swap_total_mb: memory.swap_total_kib.unwrap_or_default() / KIB_PER_MIB,
        swap_free_mb: memory.swap_free_kib.unwrap_or_default() / KIB_PER_MIB,
    }
}

#[cfg(test)]
mod tests {
    use super::ProcMeminfo;

    #[test]
    fn reads_the_host_fields_in_kib_and_rounds_available_memory_to_mib() {
        let memory = ProcMeminfo::parse(
            "MemTotal: 8192 kB\nMemAvailable: 3071 kB\nSwapTotal: 2048 kB\n\
             SwapFree: 1024 kB\nDirty:    12 kB\nWriteback: 0 kB\nWritebackTmp: 5 kB\n",
        );
        assert_eq!(memory.total_kib, Some(8192));
        assert_eq!(memory.available_mib(), Some(2));
        assert_eq!(memory.swap_total_kib, Some(2048));
        assert_eq!(memory.swap_free_kib, Some(1024));
        assert_eq!(memory.dirty_kib, Some(12));
        assert_eq!(memory.writeback_kib, Some(0));
    }

    #[test]
    fn preserves_measured_zero_and_rejects_missing_or_invalid_readings() {
        for value in ["0 kB", "1 kB"] {
            let memory = ProcMeminfo::parse(&format!("MemAvailable: {value}\n"));
            assert_eq!(memory.available_mib(), Some(0));
        }
        for value in [
            "",
            "2048",
            "4 MB",
            "4 kB extra",
            "-1 kB",
            "18446744073709551616 kB",
        ] {
            let memory = ProcMeminfo::parse(&format!("MemAvailable: {value}\nDirty: 7 kB\n"));
            assert_eq!(memory.available_mib(), None);
            assert_eq!(memory.dirty_kib, Some(7));
            assert_eq!(memory.writeback_kib, None);
        }
        let absent = ProcMeminfo::parse("MemFree: 64 kB\nWritebackTmp: 7 kB\n");
        assert_eq!(absent.available_mib(), None);
        assert_eq!(absent.dirty_kib, None);
        assert_eq!(absent.writeback_kib, None);
    }
}
