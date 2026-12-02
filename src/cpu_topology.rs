//! One CPU topology snapshot per brokkr invocation, collected on first use.
//!
//! The machine inventory counts online CPUs. The test budgets use the
//! calling thread's affinity, online CPUs and visible cgroup v2 quotas.
//! Parallel libtest defaults to the first usable L3 domain, or to all allowed
//! cores for `budget = "cores"`. The domain sizes the lane without changing
//! its placement. Nextest and artifact hashing use the same OS logical
//! parallelism sample with their own concurrency limits.

mod list;
mod quota;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::OnceLock;

use list::CpuList;

pub(crate) const CPU_ROOT: &str = "/sys/devices/system/cpu";
const PROC_STATUS: &str = "/proc/thread-self/status";
const FALLBACK_PARALLEL_LIBTEST: u32 = 4;

pub(crate) fn current() -> &'static CpuTopology {
    static CURRENT: OnceLock<CpuTopology> = OnceLock::new();
    CURRENT.get_or_init(|| {
        CpuTopology::read(
            Path::new(PROC_STATUS),
            Path::new(CPU_ROOT),
            std::thread::available_parallelism().ok(),
            quota::cpu_budget(),
        )
    })
}

#[derive(Debug)]
pub(crate) struct CpuTopology {
    pub(crate) online_threads: Option<u32>,
    pub(crate) online_cores: Option<u32>,
    pub(crate) cache_domain: CoreProbe,
    pub(crate) all_cores: CoreProbe,
    frequency_cpus: Option<CpuList>,
    os_parallelism: Option<NonZeroUsize>,
}

impl CpuTopology {
    fn read(
        status: &Path,
        cpu_root: &Path,
        os_parallelism: Option<NonZeroUsize>,
        quota: Option<u32>,
    ) -> Self {
        let online = read_list(&cpu_root.join("online"));
        let allowed = read_text(status).as_deref().and_then(parse_allowed_cpus);
        let online_allowed = online
            .as_ref()
            .zip(allowed.as_ref())
            .and_then(|(online, allowed)| online.intersection(allowed));
        let effective = match (&online, &allowed) {
            (Some(_), Some(_)) => online_allowed.as_ref(),
            (None, _) => allowed.as_ref(),
            _ => None,
        };
        // Preserve the default lane's affinity count during a contradictory
        // online/affinity read. The stricter "cores" policy requires agreement.
        let default_affinity = effective.or(allowed.as_ref());
        let mut masks = BTreeMap::new();
        for cpus in [online.as_ref(), default_affinity].into_iter().flatten() {
            for cpu in cpus.iter() {
                masks
                    .entry(cpu)
                    .or_insert_with(|| read_siblings(cpu_root, cpu));
            }
        }

        let online_cores = online
            .as_ref()
            .and_then(|cpus| sibling_groups(cpus, &masks));
        let affinity_cores = effective.and_then(|cpus| sibling_groups(cpus, &masks));
        let logical_fallback =
            CoreCount::LogicalFallback(os_parallelism.map_or(FALLBACK_PARALLEL_LIBTEST, |n| {
                u32::try_from(n.get()).unwrap_or(u32::MAX)
            }));
        let default_count = default_affinity
            .and_then(|cpus| default_libtest_count(cpu_root, cpus, &masks, affinity_cores))
            .unwrap_or(logical_fallback);
        let all_cores = affinity_cores.map_or(logical_fallback, CoreCount::Affinity);
        let online_threads = online
            .as_ref()
            .and_then(|cpus| u32::try_from(cpus.count()).ok());
        let frequency_cpus = match (online, allowed) {
            (Some(_), Some(_)) => online_allowed,
            (None, allowed) => allowed,
            (online, None) => online,
        };

        Self {
            online_threads,
            online_cores,
            cache_domain: CoreProbe::new(default_count, quota),
            all_cores: CoreProbe::new(all_cores, quota),
            frequency_cpus,
            os_parallelism,
        }
    }

    /// Candidate CPUs for a frequency read, restricted by known online and
    /// affinity lists.
    pub(crate) fn frequency_cpus(&self) -> impl Iterator<Item = u32> + '_ {
        self.frequency_cpus.iter().flat_map(CpuList::iter)
    }

    /// The OS logical count for nextest and artifact hashing. Applying the
    /// libtest quota cap here would change nextest's default in-flight count.
    pub(crate) fn os_logical_parallelism(&self) -> usize {
        self.os_parallelism.map_or(1, NonZeroUsize::get)
    }
}

#[derive(Clone, Copy)]
enum CoreCount {
    CacheDomain(u32),
    Affinity(u32),
    LogicalFallback(u32),
}

/// How a host-relative budget was counted, for the lane's plan line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CoreProbe {
    /// The budget after applying the lowest visible cgroup v2 quota.
    pub(crate) budget: u32,
    /// The topology count before the quota cap.
    pub(crate) counted: u32,
    pub(crate) cache_domain_detected: bool,
    pub(crate) quota: Option<u32>,
    /// The count came from OS logical parallelism or the fixed fallback.
    pub(crate) topology_fallback: bool,
}

impl CoreProbe {
    fn new(count: CoreCount, quota: Option<u32>) -> Self {
        let counted = match count {
            CoreCount::CacheDomain(n) | CoreCount::Affinity(n) | CoreCount::LogicalFallback(n) => n,
        };
        Self {
            budget: quota.map_or(counted, |q| counted.min(q)),
            counted,
            cache_domain_detected: matches!(count, CoreCount::CacheDomain(_)),
            quota,
            topology_fallback: matches!(count, CoreCount::LogicalFallback(_)),
        }
    }
}

fn read_text(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(list::MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= list::MAX_BYTES).then_some(text)
}

fn read_list(path: &Path) -> Option<CpuList> {
    CpuList::parse(&read_text(path)?)
}

fn parse_allowed_cpus(status: &str) -> Option<CpuList> {
    CpuList::parse(
        status
            .lines()
            .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))?,
    )
}

type SiblingMasks = BTreeMap<u32, Option<CpuList>>;

fn read_siblings(cpu_root: &Path, cpu: u32) -> Option<CpuList> {
    let topo = cpu_root.join(format!("cpu{cpu}/topology"));
    read_list(&topo.join("core_cpus_list"))
        .or_else(|| read_list(&topo.join("thread_siblings_list")))
}

/// Every CPU must belong to its own clipped mask. Distinct masks partition
/// the set if their sizes sum to the size of the set, since each CPU is
/// already covered by at least one mask.
fn sibling_groups(cpus: &CpuList, masks: &SiblingMasks) -> Option<u32> {
    let mut groups = BTreeSet::new();
    for cpu in cpus.iter() {
        let siblings = masks.get(&cpu)?.as_ref()?;
        if !siblings.contains(cpu) {
            return None;
        }
        groups.insert(siblings.intersection(cpus)?);
    }
    if groups.iter().map(CpuList::count).sum::<u64>() != cpus.count() {
        return None;
    }
    u32::try_from(groups.len()).ok()
}

fn default_libtest_count(
    cpu_root: &Path,
    cpus: &CpuList,
    masks: &SiblingMasks,
    affinity_cores: Option<u32>,
) -> Option<CoreCount> {
    // CPU ID order keeps the default deterministic on hosts with differently
    // sized domains. Keep only the count so the lane inherits CPU placement.
    cpus.iter()
        .find_map(|cpu| l3_cores_at(cpu_root, cpu, cpus, masks))
        .map(CoreCount::CacheDomain)
        .or_else(|| {
            affinity_cores
                .or_else(|| default_libtest_cores_at(cpu_root, cpus, masks))
                .map(CoreCount::Affinity)
        })
}

/// Keep the unset budget's package/core fallback when sibling masks are
/// unusable. Dropping it would change the in-flight count on those hosts.
/// Reused IDs can merge cores, so inventory and `budget = "cores"` use
/// sibling groups for their physical counts.
fn default_libtest_cores_at(cpu_root: &Path, cpus: &CpuList, masks: &SiblingMasks) -> Option<u32> {
    if let Some(count) = sibling_groups(cpus, masks) {
        return Some(count);
    }
    let mut cores = BTreeSet::new();
    for cpu in cpus.iter() {
        let topo = cpu_root.join(format!("cpu{cpu}/topology"));
        let Some(core) = read_text(&topo.join("core_id")) else {
            continue;
        };
        let package = read_text(&topo.join("physical_package_id")).unwrap_or_else(|| "0".into());
        cores.insert((package.trim().to_owned(), core.trim().to_owned()));
    }
    u32::try_from(cores.len()).ok().filter(|&count| count > 0)
}

fn l3_cores_at(cpu_root: &Path, cpu: u32, allowed: &CpuList, masks: &SiblingMasks) -> Option<u32> {
    let cache = cpu_root.join(format!("cpu{cpu}/cache"));
    let mut entries: Vec<_> = std::fs::read_dir(cache)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let index: u32 = name.to_str()?.strip_prefix("index")?.parse().ok()?;
            Some((index != 3, index, entry.path()))
        })
        .collect();
    // Keep index3's precedence when it describes a usable L3 domain.
    entries.sort_unstable();
    entries.into_iter().find_map(|(_, _, path)| {
        if read_text(&path.join("level"))?.trim() != "3" {
            return None;
        }
        let shared = read_list(&path.join("shared_cpu_list"))?;
        if !shared.contains(cpu) {
            return None;
        }
        default_libtest_cores_at(cpu_root, &allowed.intersection(&shared)?, masks)
    })
}

/// Label a detected domain using the vendor name when it is known.
pub(crate) fn domain_label(cpu_model: &str) -> &'static str {
    let m = cpu_model.to_ascii_lowercase();
    if m.contains("amd") || m.contains("ryzen") || m.contains("epyc") || m.contains("threadripper")
    {
        "CCX/CCD"
    } else if m.contains("intel") || m.contains("xeon") || m.contains("core i") {
        "die"
    } else {
        "L3 domain"
    }
}

#[cfg(test)]
mod tests;
