//! Physical cores sharing one last-level cache - the scheduling island.
//!
//! # What this measures, and why not `nproc`
//!
//! `available_parallelism()` counts logical CPUs: on an SMT part that is twice
//! the physical core count, and on a chiplet part it spans dies that do not
//! share a cache. Neither is the number you want for a test budget. Two tests
//! on the two SMT siblings of one core contend for that core's execution
//! resources, and two tests on separate chiplets pay Infinity-Fabric latency
//! on every shared cache line. Both look like parallelism and neither delivers
//! it linearly.
//!
//! So the unit here is **distinct physical cores within the current thread's
//! affinity and one of its L3 domains**, read from procfs and sysfs:
//!
//! - `Cpus_allowed_list` in `/proc/thread-self/status` gives the CPUs this
//!   thread may run on, including cpuset and affinity restrictions.
//! - The first allowed CPU with a usable cache entry whose `level` is 3
//!   identifies an L3 domain. Its `shared_cpu_list` is intersected with the
//!   allowed set.
//! - `topology/core_cpus_list` (or `thread_siblings_list` on older kernels)
//!   collapses SMT siblings onto their physical core. The default probe
//!   uses package and core IDs when the sibling masks are unusable.
//!
//! A detected domain supplies `brokkr env`'s `l3 domain:` line. The
//! `parallel:` line reports the resolved budget, including fallbacks, and
//! `domain_label` picks the vendor's word for a detected domain.
//! `budget = "cores"` takes `all_cores_probe` for every allowed physical
//! core. Both probes return a `CoreProbe` for the plan line. Every visible
//! cgroup v2 `cpu.max` can cap the probe's budget, while the topology count
//! and an explicit numeric budget retain their values.
//!
//! # What it means per vendor
//!
//! The metric is well defined everywhere; what it *names* differs.
//!
//! - **AMD Zen**: an L3 domain is a CCX, commonly a whole CCD - 6 or 8 cores -
//!   and a real boundary, since cross-CCD traffic leaves the die.
//! - **Intel**: there is no CCD. L3 is shared across a ring/mesh, often across
//!   the socket. The returned count is the physical cores in the selected L3
//!   domain that the calling thread may use, so affinity can reduce it on
//!   either vendor.
//! - **Intel hybrid (Alder Lake and later)**: P-cores and E-cores share the
//!   L3, so both are counted when allowed. That is the honest answer for a
//!   cache-sharing question and a slightly optimistic one for a throughput
//!   question, since an E-core is not a P-core. Noted rather than corrected:
//!   sysfs exposes no portable core-class field, and guessing from core counts
//!   would be wrong on the parts that matter.
//!
//! # Fallbacks
//!
//! With no usable L3, the probe counts physical cores in the allowed set.
//! With no usable topology or affinity list, it uses `available_parallelism()`.

mod quota;

use std::collections::BTreeSet;
use std::path::Path;

const CPU_ROOT: &str = "/sys/devices/system/cpu";
const PROC_STATUS: &str = "/proc/thread-self/status";

/// CPU topology inputs that shape the default parallel-test budget.
///
/// The paths are parameters to the discovery helpers below, so callers can
/// supply a synthetic procfs/sysfs tree. The fallback is used only when
/// neither tree provides a usable count and the OS cannot report affinity.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CpuTopologyTunables {
    pub(crate) fallback_parallelism: usize,
}

pub(crate) const DEFAULT_CPU_TOPOLOGY_TUNABLES: CpuTopologyTunables = CpuTopologyTunables {
    fallback_parallelism: 4,
};

/// Parse a sysfs CPU list (`"0-3,8,12-15"`) into its members.
///
/// Kept total: a malformed range contributes nothing rather than poisoning
/// the parse, since a partial list still yields a usable count.
fn parse_cpu_list(s: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for part in s.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((lo, hi)) => {
                if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<u32>(), hi.trim().parse::<u32>())
                    && lo <= hi
                {
                    out.extend(lo..=hi);
                }
            }
            None => {
                if let Ok(n) = part.parse::<u32>() {
                    out.insert(n);
                }
            }
        }
    }
    out
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Collapse a set of logical CPUs onto their distinct physical cores.
///
/// Sibling masks distinguish cores even when two dies reuse IDs. Retain the
/// package/core count when masks are missing or disagree, preserving the
/// existing default in those cases. That fallback can merge reused IDs.
fn physical_cores_at(cpu_root: &Path, logical: &BTreeSet<u32>) -> usize {
    if let Some(count) = sibling_groups(logical, |cpu| read_siblings(cpu_root, cpu)) {
        return count;
    }
    let mut cores: BTreeSet<(String, String)> = BTreeSet::new();
    for cpu in logical {
        let topo = cpu_root.join(format!("cpu{cpu}/topology"));
        let Some(core) = read_trimmed(&topo.join("core_id")) else {
            continue;
        };
        let package =
            read_trimmed(&topo.join("physical_package_id")).unwrap_or_else(|| "0".to_owned());
        cores.insert((package, core));
    }
    cores.len()
}

/// Every logical CPU the kernel reports as online.
fn online_cpus_at(cpu_root: &Path) -> BTreeSet<u32> {
    read_trimmed(&cpu_root.join("online"))
        .map(|s| parse_cpu_list(&s))
        .unwrap_or_default()
}

/// Parse the calling thread's allowed logical CPUs from procfs.
fn parse_allowed_cpus(status: &str) -> Option<BTreeSet<u32>> {
    status.lines().find_map(|line| {
        let list = line.strip_prefix("Cpus_allowed_list:")?;
        let cpus = parse_cpu_list(list);
        (!cpus.is_empty()).then_some(cpus)
    })
}

/// The calling thread's affinity, restricted to CPUs sysfs reports online.
/// If the online list is unavailable, keep the kernel-provided affinity list.
fn allowed_cpus_at(status_path: &Path, cpu_root: &Path) -> Option<BTreeSet<u32>> {
    let status = read_trimmed(status_path)?;
    let allowed = parse_allowed_cpus(&status)?;
    let online = online_cpus_at(cpu_root);
    if online.is_empty() {
        return Some(allowed);
    }
    let online_allowed: BTreeSet<u32> = allowed.intersection(&online).copied().collect();
    Some(if online_allowed.is_empty() {
        allowed
    } else {
        online_allowed
    })
}

/// Restrict one cache's logical CPU set to the CPUs this thread may use.
fn allowed_domain(allowed: &BTreeSet<u32>, cache: &BTreeSet<u32>) -> BTreeSet<u32> {
    allowed.intersection(cache).copied().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoreCount {
    CacheDomain(usize),
    Physical(usize),
}

/// Find the topology input to the default budget from procfs and sysfs.
///
/// This keeps the production probe testable without changing process-global
/// affinity or depending on the host's CPU layout.
fn default_parallel_cores_at(status_path: &Path, cpu_root: &Path) -> Option<CoreCount> {
    let allowed = allowed_cpus_at(status_path, cpu_root)?;
    for cpu in &allowed {
        if let Some(count) = l3_cores_at(cpu_root, *cpu, &allowed) {
            return Some(CoreCount::CacheDomain(count));
        }
    }
    // No L3 (or no sysfs cache tree): erase the cache boundary while retaining
    // the calling thread's affinity restriction.
    let n = physical_cores_at(cpu_root, &allowed);
    (n > 0).then_some(CoreCount::Physical(n))
}

fn l3_cores_at(cpu_root: &Path, cpu: u32, allowed: &BTreeSet<u32>) -> Option<usize> {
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
    // Preserve the conventional index's precedence when it really is L3.
    entries.sort_unstable();
    entries.into_iter().find_map(|(_, _, path)| {
        if read_trimmed(&path.join("level")).as_deref() != Some("3") {
            return None;
        }
        let list = read_trimmed(&path.join("shared_cpu_list"))?;
        let domain = allowed_domain(allowed, &parse_cpu_list(&list));
        let count = physical_cores_at(cpu_root, &domain);
        (count > 0).then_some(count)
    })
}

/// How a host-relative budget was counted, for the lane's plan line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CoreProbe {
    /// The budget: the count below, capped by `quota` when that is lower.
    pub(crate) budget: u32,
    /// The topology count before the quota cap.
    pub(crate) counted: u32,
    /// The count came from one usable cache domain in sysfs.
    pub(crate) cache_domain_detected: bool,
    /// The tightest visible cgroup v2 `cpu.max` cap, when one applies.
    pub(crate) quota: Option<u32>,
    /// True when no usable physical topology was found and `counted` came
    /// from `available_parallelism()` (logical CPUs) or, when that fails
    /// too, the fixed fallback.
    pub(crate) topology_fallback: bool,
}

impl CoreProbe {
    /// A detected physical count, or the logical fallback when there is
    /// none, then the quota cap; never zero.
    fn from_detected(detected: Option<CoreCount>) -> Self {
        let n = match detected {
            Some(CoreCount::CacheDomain(n) | CoreCount::Physical(n)) => n,
            None => available_parallelism_or_default_with(
                DEFAULT_CPU_TOPOLOGY_TUNABLES.fallback_parallelism,
                std::thread::available_parallelism,
            ),
        };
        let counted = u32::try_from(n).unwrap_or(u32::MAX).max(1);
        let quota = quota::cpu_budget();
        Self {
            budget: quota.map_or(counted, |q| counted.min(q)).max(1),
            counted,
            cache_domain_detected: matches!(detected, Some(CoreCount::CacheDomain(_))),
            quota,
            topology_fallback: detected.is_none(),
        }
    }
}

/// The unset `parallel` budget with its provenance: the cache-domain count,
/// capped by visible cgroup v2 quotas, and a usable number regardless.
///
/// The last resort is `available_parallelism()`, which can overcount on an SMT
/// part - accepted because a default that is too high is a slow test run,
/// while a default of zero is no test run at all.
pub(crate) fn cache_domain_probe() -> CoreProbe {
    CoreProbe::from_detected(default_parallel_cores_at(
        Path::new(PROC_STATUS),
        Path::new(CPU_ROOT),
    ))
}

/// `budget = "cores"`: every physical core the calling thread may run on,
/// across all cache domains, capped by visible cgroup v2 quotas.
///
/// Counted as distinct `core_cpus_list` sibling groups (older kernels:
/// `thread_siblings_list`) that hold at least one allowed CPU, not as
/// `(physical_package_id, core_id)` pairs: `core_id` is only unique within a
/// die, so two dies in one package can reuse it, and the kernel supplies
/// default ids on architectures without topology definitions. Fail-closed
/// where the cache-domain probe degrades: if any allowed CPU has no readable
/// sibling list, the count is not trusted at all and the lane falls back to
/// `available_parallelism()`, which counts logical CPUs.
pub(crate) fn all_cores_probe() -> CoreProbe {
    let detected = all_physical_cores_at(Path::new(PROC_STATUS), Path::new(CPU_ROOT));
    CoreProbe::from_detected(detected.map(CoreCount::Physical))
}

/// Physical cores in the calling thread's online affinity set, or `None`
/// when any allowed CPU's sibling group cannot be read.
fn all_physical_cores_at(status_path: &Path, cpu_root: &Path) -> Option<usize> {
    let allowed = allowed_cpus_at(status_path, cpu_root)?;
    // `allowed_cpus_at` keeps the raw affinity when it misses the online
    // list entirely; a physical count over CPUs the online snapshot
    // excluded is not trusted here.
    let online = online_cpus_at(cpu_root);
    if !online.is_empty() && allowed.is_disjoint(&online) {
        return None;
    }
    sibling_groups(&allowed, |cpu| read_siblings(cpu_root, cpu))
}

/// Every online physical core, independent of the calling thread's affinity.
pub(crate) fn online_physical_cores() -> Option<u32> {
    let cpu_root = Path::new(CPU_ROOT);
    let online = online_cpus_at(cpu_root);
    u32::try_from(sibling_groups(&online, |cpu| read_siblings(cpu_root, cpu))?).ok()
}

fn read_siblings(cpu_root: &Path, cpu: u32) -> Option<String> {
    let topo = cpu_root.join(format!("cpu{cpu}/topology"));
    read_trimmed(&topo.join("core_cpus_list"))
        .or_else(|| read_trimmed(&topo.join("thread_siblings_list")))
}

/// Distinct sibling groups holding an allowed CPU; `None` when any allowed
/// CPU's list is unreadable or does not name the CPU itself, or when two
/// groups overlap without matching (masks read mid-hotplug disagree).
///
/// Each mask is restricted to the allowed set before deduplicating, so a
/// sibling outside the affinity going offline between two reads cannot turn
/// one core into two.
fn sibling_groups(
    allowed: &BTreeSet<u32>,
    siblings_of: impl Fn(u32) -> Option<String>,
) -> Option<usize> {
    let mut groups: BTreeSet<BTreeSet<u32>> = BTreeSet::new();
    for cpu in allowed {
        let siblings = allowed_domain(allowed, &parse_cpu_list(&siblings_of(*cpu)?));
        if !siblings.contains(cpu) {
            return None;
        }
        groups.insert(siblings);
    }
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    for group in &groups {
        if group.iter().any(|cpu| !seen.insert(*cpu)) {
            return None;
        }
    }
    (!groups.is_empty()).then_some(groups.len())
}

/// Resolve the fallback with an injectable OS probe and its explicit default.
pub(crate) fn available_parallelism_or_default_with(
    fallback: usize,
    available: impl FnOnce() -> std::io::Result<std::num::NonZeroUsize>,
) -> usize {
    available().map_or(fallback.max(1), std::num::NonZero::get)
}

/// How to describe the domain in a report, given the CPU model string.
///
/// Vendor-sniffed from the model name because sysfs has no field that says
/// "this L3 is a chiplet". Cosmetic only - it labels a number, never derives
/// one - so a miss costs a slightly wrong word and nothing else.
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
mod cpu_topology_tests {
    use super::*;

    #[test]
    fn cpu_lists_parse_in_every_sysfs_shape() {
        assert_eq!(parse_cpu_list("0-3"), (0..=3).collect());
        assert_eq!(parse_cpu_list("5"), [5].into_iter().collect());
        assert_eq!(
            parse_cpu_list("0-1,4,6-7"),
            [0, 1, 4, 6, 7].into_iter().collect()
        );
        assert_eq!(parse_cpu_list(" 0-2 \n"), (0..=2).collect());
    }

    // Total by design: a list this cannot understand yields fewer CPUs, not a
    // panic and not a poisoned parse of the parts it did understand.
    #[test]
    fn a_malformed_list_degrades_rather_than_failing() {
        assert!(parse_cpu_list("").is_empty());
        assert!(parse_cpu_list("garbage").is_empty());
        assert_eq!(parse_cpu_list("3-1"), BTreeSet::new());
        assert_eq!(
            parse_cpu_list("0-1,junk,4"),
            [0, 1, 4].into_iter().collect()
        );
    }

    #[test]
    fn proc_status_affinity_list_is_parsed() {
        let status = "Name:\tbrokkr\nCpus_allowed:\t000000ff\nCpus_allowed_list:\t4-7,12,15\n";
        assert_eq!(
            parse_allowed_cpus(status),
            Some([4, 5, 6, 7, 12, 15].into_iter().collect())
        );
        assert_eq!(parse_allowed_cpus("Name:\tbrokkr\n"), None);
    }

    #[test]
    fn a_cache_domain_is_limited_to_affinity_allowed_cpus() {
        let allowed: BTreeSet<u32> = [4, 5, 12, 13].into_iter().collect();
        let cache: BTreeSet<u32> = [0, 1, 2, 3, 4, 5, 6, 7].into_iter().collect();
        assert_eq!(
            allowed_domain(&allowed, &cache),
            [4, 5].into_iter().collect()
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn default_count_distinguishes_a_cache_domain_from_the_affinity_fallback() {
        let root = crate::test_scratch::scratch("cpu_topology", "cache_domain_provenance");
        let status = root.join("status");
        std::fs::write(&status, "Cpus_allowed_list:\t0,2\n").unwrap();
        std::fs::write(root.join("online"), "0-2\n").unwrap();
        assert_eq!(default_parallel_cores_at(&status, &root), None);

        for cpu in 0..=2 {
            let topology = root.join(format!("cpu{cpu}/topology"));
            std::fs::create_dir_all(&topology).unwrap();
            std::fs::write(topology.join("core_id"), cpu.to_string()).unwrap();
        }
        assert_eq!(
            default_parallel_cores_at(&status, &root),
            Some(CoreCount::Physical(2))
        );

        let cache = root.join("cpu0/cache/index3");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("shared_cpu_list"), "0-1\n").unwrap();
        assert_eq!(
            default_parallel_cores_at(&status, &root),
            Some(CoreCount::Physical(2))
        );
        std::fs::write(cache.join("level"), "2\n").unwrap();
        assert_eq!(
            default_parallel_cores_at(&status, &root),
            Some(CoreCount::Physical(2))
        );

        let l3 = root.join("cpu0/cache/index5");
        std::fs::create_dir_all(&l3).unwrap();
        std::fs::write(l3.join("level"), "3\n").unwrap();
        std::fs::write(l3.join("shared_cpu_list"), "0-1\n").unwrap();
        assert_eq!(
            default_parallel_cores_at(&status, &root),
            Some(CoreCount::CacheDomain(1))
        );

        std::fs::write(cache.join("level"), "3\n").unwrap();
        std::fs::write(cache.join("shared_cpu_list"), "0-2\n").unwrap();
        assert_eq!(
            default_parallel_cores_at(&status, &root),
            Some(CoreCount::CacheDomain(2))
        );
    }

    #[test]
    fn the_label_follows_the_vendor_and_falls_back_neutrally() {
        assert_eq!(
            domain_label("AMD Ryzen 5 5600G with Radeon Graphics"),
            "CCX/CCD"
        );
        assert_eq!(domain_label("AMD EPYC 7763 64-Core Processor"), "CCX/CCD");
        assert_eq!(domain_label("Intel(R) Xeon(R) Gold 6248"), "die");
        assert_eq!(domain_label("Apple M2"), "L3 domain");
    }

    // SMT siblings and an affinity mask exposing only one sibling of a core:
    // each sibling group holding an allowed CPU counts once.
    #[test]
    fn all_cores_count_sibling_groups_within_affinity() {
        let allowed: BTreeSet<u32> = [0, 1, 2, 4].into_iter().collect();
        let lists = |cpu: u32| {
            Some(match cpu {
                0 | 4 => "0,4".to_owned(),
                n => format!("{n},{}", n + 4),
            })
        };
        assert_eq!(sibling_groups(&allowed, lists), Some(3));
    }

    // A trimmed sysfs must not yield a plausible partial count.
    #[test]
    fn all_cores_fail_closed_on_a_missing_or_foreign_sibling_list() {
        let allowed: BTreeSet<u32> = [0, 1].into_iter().collect();
        assert_eq!(
            sibling_groups(&allowed, |cpu| (cpu == 0).then(|| "0".to_owned())),
            None
        );
        assert_eq!(sibling_groups(&allowed, |_| Some("0".to_owned())), None);
        // Overlapping masks that disagree.
        let three: BTreeSet<u32> = [0, 1, 2].into_iter().collect();
        let lists = |cpu: u32| Some(if cpu == 2 { "1-2" } else { "0-1" }.to_owned());
        assert_eq!(sibling_groups(&three, lists), None);
    }

    // A sibling outside the affinity vanishing between reads does not split
    // one allowed core into two.
    #[test]
    fn all_cores_restrict_masks_to_the_allowed_set() {
        let allowed: BTreeSet<u32> = [0, 1].into_iter().collect();
        let lists = |cpu: u32| Some(if cpu == 0 { "0-2" } else { "0-1" }.to_owned());
        assert_eq!(sibling_groups(&allowed, lists), Some(1));
    }

    #[test]
    fn probes_are_always_at_least_one() {
        // Both feed a test budget, so they must be usable on any machine
        // this runs on - never zero, whatever sysfs did or did not say.
        assert!(all_cores_probe().budget >= 1);
        assert!(cache_domain_probe().budget >= 1);
    }
}
