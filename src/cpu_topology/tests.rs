//! Synthetic procfs and sysfs inputs for the topology snapshot.

#![allow(clippy::unwrap_used)]

use super::*;

fn write(root: &Path, relative: &str, value: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value).unwrap();
}

#[test]
fn multisocket_sparse_affinity_and_reused_core_ids_under_a_quota() {
    let root = crate::test_scratch::SCRATCH.dir("cpu_topology", "multisocket");
    write(&root, "online", "0-1,4-5,100-101,104-105\n");
    write(
        &root,
        "status",
        "Name:\tbrokkr\nCpus_allowed_list:\t1,4-5,100,104,999\n",
    );
    for (siblings, cpus, package) in [
        ("0-1", [0, 1], "0"),
        ("4-5", [4, 5], "0"),
        ("100-101", [100, 101], "1"),
        ("104-105", [104, 105], "1"),
    ] {
        for cpu in cpus {
            let topo = format!("cpu{cpu}/topology");
            write(&root, &format!("{topo}/core_cpus_list"), siblings);
            write(&root, &format!("{topo}/core_id"), "0");
            write(&root, &format!("{topo}/physical_package_id"), package);
        }
    }
    write(&root, "cpu1/cache/index3/level", "2");
    write(&root, "cpu1/cache/index5/level", "3");
    write(&root, "cpu1/cache/index5/shared_cpu_list", "0-1,4-5");
    write(&root, "cpu100/cache/index7/level", "3");
    write(&root, "cpu100/cache/index7/shared_cpu_list", "100-101");

    let snapshot = CpuTopology::read(&root.join("status"), &root, NonZeroUsize::new(5), Some(1));
    assert_eq!(snapshot.online_threads, Some(8));
    assert_eq!(snapshot.online_cores, Some(4));
    assert_eq!(
        snapshot.frequency_cpus().collect::<Vec<_>>(),
        [1, 4, 5, 100, 104]
    );
    assert_eq!(
        snapshot.cache_domain,
        CoreProbe::new(CoreCount::CacheDomain(2), Some(1))
    );
    assert_eq!(
        snapshot.all_cores,
        CoreProbe::new(CoreCount::Affinity(4), Some(1))
    );
    assert_eq!(snapshot.cache_domain.budget, 1);
    assert_eq!(snapshot.all_cores.budget, 1);
    assert_eq!(snapshot.os_logical_parallelism(), 5);
}

#[test]
fn missing_and_conflicting_masks_preserve_the_two_libtest_fallbacks() {
    let root = crate::test_scratch::SCRATCH.dir("cpu_topology", "fallbacks");
    let status = root.join("status");
    write(&root, "online", "0-2");
    write(&root, "status", "Cpus_allowed_list:\t0-2\n");
    write(&root, "cpu0/topology/core_cpus_list", "0-1");
    write(&root, "cpu1/topology/core_cpus_list", "0-1");
    write(&root, "cpu2/topology/core_cpus_list", "1-2");
    let read = || CpuTopology::read(&status, &root, NonZeroUsize::new(3), Some(2));
    let snapshot = read();
    assert_eq!(snapshot.online_cores, None);
    assert_eq!(
        snapshot.all_cores,
        CoreProbe::new(CoreCount::LogicalFallback(3), Some(2))
    );
    assert_eq!(snapshot.cache_domain, snapshot.all_cores);

    write(&root, "cpu0/topology/core_id", "0");
    write(&root, "cpu1/topology/core_id", "0");
    write(&root, "cpu2/topology/core_id", "1");
    let snapshot = read();
    assert_eq!(
        snapshot.cache_domain,
        CoreProbe::new(CoreCount::Affinity(2), Some(2))
    );
    assert_eq!(
        snapshot.all_cores,
        CoreProbe::new(CoreCount::LogicalFallback(3), Some(2))
    );

    // Missing masks in the first usable L3 domain allow the unset budget to
    // count IDs, even if they collapse cores from different dies.
    write(&root, "cpu2/topology/core_cpus_list", "");
    write(&root, "cpu2/topology/core_id", "0");
    write(&root, "cpu0/cache/index3/level", "3");
    write(&root, "cpu0/cache/index3/shared_cpu_list", "0-2");
    let snapshot = read();
    assert_eq!(
        snapshot.cache_domain,
        CoreProbe::new(CoreCount::CacheDomain(1), Some(2))
    );
    assert_eq!(
        snapshot.all_cores,
        CoreProbe::new(CoreCount::LogicalFallback(3), Some(2))
    );

    write(&root, "status", "Cpus_allowed_list:\t0,broken\n");
    let snapshot = CpuTopology::read(&status, &root, None, None);
    assert_eq!(
        snapshot.cache_domain,
        CoreProbe::new(CoreCount::LogicalFallback(4), None)
    );
    assert_eq!(snapshot.all_cores, snapshot.cache_domain);
    assert_eq!(snapshot.os_logical_parallelism(), 1);
}

#[test]
fn sibling_masks_only_need_to_agree_on_allowed_cpus() {
    let cpus = CpuList::parse("0-1").unwrap();
    let mut masks = BTreeMap::from([(0, CpuList::parse("0-2")), (1, CpuList::parse("0-1"))]);
    assert_eq!(sibling_groups(&cpus, &masks), Some(1));
    masks.insert(1, CpuList::parse("0"));
    assert_eq!(sibling_groups(&cpus, &masks), None);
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
