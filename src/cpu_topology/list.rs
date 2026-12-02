//! Bounded, normalized Linux CPU lists. Sparse IDs don't allocate holes.

use std::ops::RangeInclusive;

/// Reject implausibly large masks before iterating their members.
const MAX_CPUS: u32 = 65_536;
pub(super) const MAX_BYTES: usize = 1 << 20;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct CpuList(Vec<(u32, u32)>);

impl CpuList {
    pub(super) fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_BYTES {
            return None;
        }
        let mut spans = Vec::new();
        for part in text.trim().split(',') {
            let (lo, hi) = part.split_once('-').unwrap_or((part, part));
            let lo = parse_id(lo)?;
            let hi = parse_id(hi)?;
            if lo > hi {
                return None;
            }
            spans.push((lo, hi));
        }

        spans.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for (lo, hi) in spans {
            if let Some((_, end)) = merged.last_mut()
                && lo <= end.saturating_add(1)
            {
                *end = (*end).max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        let cpus = Self(merged);
        (cpus.count() <= u64::from(MAX_CPUS)).then_some(cpus)
    }

    pub(super) fn count(&self) -> u64 {
        self.0.iter().map(|&(lo, hi)| u64::from(hi - lo) + 1).sum()
    }

    pub(super) fn contains(&self, cpu: u32) -> bool {
        let end = self.0.partition_point(|&(_, hi)| hi < cpu);
        self.0.get(end).is_some_and(|&(lo, _)| lo <= cpu)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0
            .iter()
            .flat_map(|&(lo, hi)| RangeInclusive::new(lo, hi))
    }

    pub(super) fn intersection(&self, other: &Self) -> Option<Self> {
        let mut spans = Vec::new();
        let mut rest = &other.0[..];
        for &(lo, hi) in &self.0 {
            rest = &rest[rest.partition_point(|&(_, end)| end < lo)..];
            for &(start, end) in rest.iter().take_while(|&&(start, _)| start <= hi) {
                spans.push((lo.max(start), hi.min(end)));
            }
        }
        (!spans.is_empty()).then_some(Self(spans))
    }
}

fn parse_id(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_strict_bounded_and_sparse() {
        let list = CpuList::parse(" 6-7,0-3,1,5-6,4294967295\n");
        assert_eq!(
            list,
            Some(CpuList(vec![(0, 3), (5, 7), (u32::MAX, u32::MAX)]))
        );
        for invalid in [
            "",
            "1,",
            "garbage",
            "0-2,junk,8",
            "3-1",
            "0-4294967295",
            "0-65536",
        ] {
            assert_eq!(CpuList::parse(invalid), None, "{invalid}");
        }
        assert_eq!(
            CpuList::parse("0-65535").map(|cpus| cpus.count()),
            Some(65_536)
        );
    }

    #[test]
    fn intersections_clip_both_inputs() {
        let a = CpuList(vec![(0, 3), (7, 10), (u32::MAX, u32::MAX)]);
        let b = CpuList(vec![(2, 7), (9, 11), (u32::MAX, u32::MAX)]);
        assert_eq!(
            a.intersection(&b),
            Some(CpuList(vec![(2, 3), (7, 7), (9, 10), (u32::MAX, u32::MAX)]))
        );
        assert_eq!(a.intersection(&CpuList(vec![(4, 6)])), None);
    }
}
