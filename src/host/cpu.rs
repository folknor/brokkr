//! CPU model and frequency facts from procfs, sysfs and the CPU snapshot.

use std::path::Path;

use crate::cpu_topology::{self, CPU_ROOT};

/// CPU facts used by the environment report, measurement provenance and bench
/// baseline stamp.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CpuInfo {
    pub model: Option<String>,
    cpuinfo_error: Option<String>,
    pub physical_cores: Option<u32>,
    pub threads: Option<u32>,
    pub frequency_range: Option<String>,
    pub boost: Option<String>,
    pub governor: Option<String>,
}

impl CpuInfo {
    // Keep diagnostics out of the model used for baseline comparisons.
    fn from_cpuinfo(read: std::io::Result<String>) -> Self {
        match read {
            Ok(text) => {
                let (model, threads) = parse_cpuinfo(&text);
                Self {
                    model,
                    threads,
                    ..Self::default()
                }
            }
            Err(error) => Self {
                cpuinfo_error: Some(format!("reading /proc/cpuinfo: {error}")),
                ..Self::default()
            },
        }
    }

    pub(crate) fn summary(&self) -> String {
        let mut details: Vec<String> = Vec::with_capacity(3);
        match (self.physical_cores, self.threads) {
            (Some(cores), Some(threads)) => details.push(format!("{cores}c/{threads}t")),
            (Some(cores), None) => details.push(format!("{cores}c")),
            (None, Some(threads)) => details.push(format!("{threads}t")),
            (None, None) => {}
        }
        if let Some(range) = &self.frequency_range {
            details.push(range.clone());
        }
        if let Some(boost) = &self.boost {
            details.push(boost.clone());
        }
        if let Some(error) = &self.cpuinfo_error {
            details.push(error.clone());
        }
        let model = self.model.as_deref().unwrap_or("unknown");
        if details.is_empty() {
            model.to_owned()
        } else {
            format!("{} ({})", model, details.join(", "))
        }
    }
}

pub(crate) fn collect() -> CpuInfo {
    let proc = CpuInfo::from_cpuinfo(std::fs::read_to_string("/proc/cpuinfo"));
    let topology = cpu_topology::current();
    CpuInfo {
        physical_cores: topology.online_cores,
        threads: topology.online_threads.or(proc.threads),
        frequency_range: read_freq_range(Path::new(CPU_ROOT), topology.frequency_cpus()),
        boost: read_boost(),
        governor: governor(),
        ..proc
    }
}

pub(crate) fn parse_cpuinfo(content: &str) -> (Option<String>, Option<u32>) {
    let mut model: Option<String> = None;
    let mut threads: u32 = 0;
    for line in content.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "processor" => threads += 1,
            "model name" if model.is_none() => model = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    let threads = (threads > 0).then_some(threads);
    (model, threads)
}

/// Report the first usable CPU's policy limits within the snapshot's CPU set.
fn read_freq_range(cpu_root: &Path, mut cpus: impl Iterator<Item = u32>) -> Option<String> {
    cpus.find_map(|cpu| {
        let freq = cpu_root.join(format!("cpu{cpu}/cpufreq"));
        let min = read_khz(&freq.join("cpuinfo_min_freq"))?;
        let max = read_khz(&freq.join("cpuinfo_max_freq"))?;
        (min > 0 && min <= max).then(|| format!("{}-{} GHz", format_ghz(min), format_ghz(max)))
    })
}

fn read_khz(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub(crate) fn format_ghz(khz: u64) -> String {
    format!("{:.1}", khz as f64 / 1_000_000.0)
}

fn read_boost() -> Option<String> {
    if let Ok(v) = std::fs::read_to_string(Path::new(CPU_ROOT).join("cpufreq/boost")) {
        let state = if v.trim() == "0" { "off" } else { "on" };
        return Some(format!("boost {state}"));
    }
    if let Ok(v) = std::fs::read_to_string(Path::new(CPU_ROOT).join("intel_pstate/no_turbo")) {
        let state = if v.trim() == "0" { "on" } else { "off" };
        return Some(format!("boost {state}"));
    }
    None
}

/// One host-wide value only when the visible CPUFreq policies agree.
pub(crate) fn governor() -> Option<String> {
    let mut common = None;
    for policy in std::fs::read_dir(Path::new(CPU_ROOT).join("cpufreq")).ok()? {
        let policy = policy.ok()?;
        let name = policy.file_name();
        if !name
            .to_str()
            .and_then(|name| name.strip_prefix("policy"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let current = std::fs::read_to_string(policy.path().join("scaling_governor")).ok()?;
        let current = current.trim();
        if current.is_empty() || common.as_deref().is_some_and(|saved| saved != current) {
            return None;
        }
        common.get_or_insert_with(|| current.to_owned());
    }
    common
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn cpuinfo_read_failure_is_distinct_from_a_missing_model() {
        let error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let cpu = CpuInfo::from_cpuinfo(Err(error));
        assert_eq!(cpu.model, None);
        assert_eq!(cpu.threads, None);
        assert_eq!(cpu.summary(), "unknown (reading /proc/cpuinfo: denied)");

        let cpu = CpuInfo::from_cpuinfo(Ok("processor: 0".to_owned()));
        assert_eq!(cpu.summary(), "unknown (1t)");
    }

    #[test]
    fn frequency_limits_follow_the_candidate_cpus() {
        let root = crate::test_scratch::SCRATCH.dir("host_cpu", "frequency_limits");
        for (cpu, min, max) in [
            (0, "800000", "3000000"),
            (7, "4000000", "3000000"),
            (9, "1000000", "4200000"),
        ] {
            let freq = root.join(format!("cpu{cpu}/cpufreq"));
            std::fs::create_dir_all(&freq).unwrap();
            std::fs::write(freq.join("cpuinfo_min_freq"), min).unwrap();
            std::fs::write(freq.join("cpuinfo_max_freq"), max).unwrap();
        }
        assert_eq!(
            read_freq_range(&root, [6, 7, 9].into_iter()).as_deref(),
            Some("1.0-4.2 GHz")
        );
        assert_eq!(read_freq_range(&root, [6, 7].into_iter()), None);
    }
}
