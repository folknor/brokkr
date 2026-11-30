//! Best-effort CPU bandwidth cap for host-relative parallel libtest budgets.
//!
//! Walk every visible ancestor: an unlimited leaf can still be limited by
//! its parent. Mount roots can hide further ancestors, which we cannot probe.

use std::path::Path;

use crate::host::storage::mountinfo;

pub(super) fn cpu_budget() -> Option<u32> {
    let membership = std::fs::read("/proc/thread-self/cgroup").ok()?;
    let mounts = std::fs::read("/proc/thread-self/mountinfo").ok()?;
    budget_at(&membership, &mounts, |path| {
        std::fs::read_to_string(path).ok()
    })
}

fn parse_max(text: &str) -> Option<u32> {
    let mut fields = text.split_whitespace();
    let quota = fields.next()?.parse::<u64>().ok()?;
    let period = fields.next()?.parse::<u64>().ok()?;
    if fields.next().is_some() || quota == 0 || period == 0 {
        return None;
    }
    Some(u32::try_from((quota / period).max(1)).unwrap_or(u32::MAX))
}

fn budget_at(
    membership: &[u8],
    mounts: &[u8],
    mut read: impl FnMut(&Path) -> Option<String>,
) -> Option<u32> {
    let group = mountinfo::cgroup2_path(membership)?;
    let mut budget: Option<u32> = None;
    for mount in mountinfo::entries(mounts) {
        let Some(mut current) = mount.cgroup_dir(group) else {
            continue;
        };
        loop {
            if let Some(cap) = read(&current.join("cpu.max"))
                .as_deref()
                .and_then(parse_max)
            {
                budget = Some(budget.map_or(cap, |old| old.min(cap)));
            }
            if current == mount.point || !current.pop() {
                break;
            }
        }
    }
    budget
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_rounds_down_saturates_and_rejects_unusable_values() {
        for (text, expected) in [
            ("250000 100000", Some(2)),
            ("50000 100000", Some(1)),
            ("18446744073709551615 1", Some(u32::MAX)),
            ("max 100000", None),
            ("100 0", None),
            ("0 100", None),
            ("bad", None),
            ("100 10 extra", None),
        ] {
            assert_eq!(parse_max(text), expected, "{text}");
        }
    }

    #[test]
    fn inherited_caps_use_the_mount_root_and_stop_at_the_mount() {
        let mounts = b"1 0 0:1 /tenant\\040dir /cg\\040space\xff ro - cgroup2 cgroup rw\n";
        let mut reads = Vec::new();
        let cap = budget_at(b"0::/tenant dir/parent/leaf\xff\n", mounts, |path| {
            let path = path.as_os_str().as_encoded_bytes();
            reads.push(path.to_vec());
            match path {
                b"/cg space\xff/parent/leaf\xff/cpu.max" => Some("max 100000".into()),
                b"/cg space\xff/parent/cpu.max" => Some("390000 100000".into()),
                b"/cg space\xff/cpu.max" => Some("200000 100000".into()),
                _ => None,
            }
        });
        assert_eq!(cap, Some(2));
        assert_eq!(
            reads,
            [
                b"/cg space\xff/parent/leaf\xff/cpu.max".to_vec(),
                b"/cg space\xff/parent/cpu.max".to_vec(),
                b"/cg space\xff/cpu.max".to_vec(),
            ]
        );
    }

    #[test]
    fn missing_malformed_or_unrelated_inputs_add_no_cap() {
        let mounts = b"1 0 0:1 / /cg rw - cgroup2 cgroup rw\n";
        assert_eq!(budget_at(b"0::/leaf", mounts, |_| None), None);
        assert_eq!(budget_at(b"0::/leaf", mounts, |_| Some("bad".into())), None);
        let mut reads = 0;
        let mut read = |_: &Path| {
            reads += 1;
            None
        };
        for membership in ["1:cpu:/leaf", "0::/../outside"] {
            assert_eq!(budget_at(membership.as_bytes(), mounts, &mut read), None);
        }
        assert_eq!(
            budget_at(
                b"0::/other",
                b"1 0 0:1 /tenant /cg rw - cgroup2 cgroup rw",
                read
            ),
            None
        );
        assert_eq!(reads, 0);
    }
}
