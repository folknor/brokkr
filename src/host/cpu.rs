//! CPU model and frequency facts read from procfs and sysfs.

/// CPU facts used by the environment report, measurement provenance and bench
/// baseline stamp.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CpuInfo {
    pub model: Option<String>,
    pub physical_cores: Option<u32>,
    pub threads: Option<u32>,
    pub frequency_range: Option<String>,
    pub boost: Option<String>,
    pub governor: Option<String>,
}

impl CpuInfo {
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
        let model = self.model.as_deref().unwrap_or("unknown");
        if details.is_empty() {
            model.to_owned()
        } else {
            format!("{} ({})", model, details.join(", "))
        }
    }
}

pub(crate) fn collect() -> CpuInfo {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let (model, threads) = parse_cpuinfo(&cpuinfo);
    CpuInfo {
        model,
        physical_cores: crate::cpu_topology::online_physical_cores(),
        threads,
        frequency_range: read_freq_range(),
        boost: read_boost(),
        governor: governor(),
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

fn read_freq_range() -> Option<String> {
    let min = read_khz("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_min_freq")?;
    let max = read_khz("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")?;
    Some(format!("{}-{} GHz", format_ghz(min), format_ghz(max)))
}

fn read_khz(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub(crate) fn format_ghz(khz: u64) -> String {
    format!("{:.1}", khz as f64 / 1_000_000.0)
}

fn read_boost() -> Option<String> {
    if let Ok(v) = std::fs::read_to_string("/sys/devices/system/cpu/cpufreq/boost") {
        let state = if v.trim() == "0" { "off" } else { "on" };
        return Some(format!("boost {state}"));
    }
    if let Ok(v) = std::fs::read_to_string("/sys/devices/system/cpu/intel_pstate/no_turbo") {
        let state = if v.trim() == "0" { "on" } else { "off" };
        return Some(format!("boost {state}"));
    }
    None
}

/// One host-wide value only when the visible CPUFreq policies agree.
pub(crate) fn governor() -> Option<String> {
    let mut common = None;
    for policy in std::fs::read_dir("/sys/devices/system/cpu/cpufreq").ok()? {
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
