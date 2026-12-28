//! The short form of a run or invocation id, as every bench message and view
//! prints it.
//!
//! A run is printed short only when it is known to be stored: runs are never
//! deleted, so a prefix that names a stored run can turn ambiguous after a
//! later publication, which every lookup refuses, but it never names another
//! run. An id not known to be stored could, so it is printed whole.

use crate::uuid::SHORT_LEN;

/// The runs of one project known to be stored: what its store held at one
/// read, and what this process has published since. The default knows none,
/// so it prints every id whole.
#[derive(Debug, Default)]
pub(crate) struct RunIds {
    project: String,
    sorted: Vec<String>,
}

impl RunIds {
    pub(crate) fn new(project: &str, uuids: &[String]) -> Self {
        let mut sorted = uuids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        Self {
            project: project.to_owned(),
            sorted,
        }
    }

    /// Add a run once the store acknowledged it.
    pub(crate) fn stored(&mut self, uuid: &str) {
        if let Err(at) = self.find(uuid) {
            self.sorted.insert(at, uuid.to_owned());
        }
    }

    fn find(&self, uuid: &str) -> Result<usize, usize> {
        self.sorted
            .binary_search_by(|known| known.as_str().cmp(uuid))
    }

    /// The shortest prefix, of at least [`SHORT_LEN`] characters, that no
    /// other known run starts with, or the whole id of an unknown run.
    pub(crate) fn short<'u>(&self, uuid: &'u str) -> &'u str {
        let Ok(at) = self.find(uuid) else {
            return uuid;
        };
        // Whatever shares the longest prefix with an id sorts beside it.
        let before = at.checked_sub(1).and_then(|i| self.sorted.get(i));
        let shared = before
            .into_iter()
            .chain(self.sorted.get(at + 1))
            .map(|other| {
                uuid.bytes()
                    .zip(other.bytes())
                    .take_while(|(a, b)| a == b)
                    .count()
            })
            .max()
            .unwrap_or(0);
        uuid.get(..SHORT_LEN.max(shared + 1)).unwrap_or(uuid)
    }

    /// [`Self::short`] for a run recorded as `project`'s, whole when that is
    /// another project than the one these runs are of.
    pub(crate) fn short_in<'u>(&self, project: &str, uuid: &'u str) -> &'u str {
        if project == self.project {
            self.short(uuid)
        } else {
            uuid
        }
    }
}

/// The shortest prefix of invocation `id`, of at least [`SHORT_LEN`]
/// characters, that names no other invocation. `runs` are the runs stored
/// under `id`, and `matching` the runs under every invocation a prefix
/// names, in the same order. `None` when `matching` cannot answer.
pub(crate) fn short_invocation(
    id: &str,
    runs: &[String],
    mut matching: impl FnMut(&str) -> Option<Vec<String>>,
) -> Option<String> {
    for len in SHORT_LEN..id.len() {
        let prefix = id.get(..len)?;
        if matching(prefix)? == runs {
            return Some(prefix.to_owned());
        }
    }
    Some(id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(head: &str, fill: &str) -> String {
        format!("{head}{}", fill.repeat(32 - head.len()))
    }

    #[test]
    fn a_known_run_gets_the_shortest_prefix_no_other_known_run_has() {
        let ids = [
            id("", "1"),
            id("abcdef12", "3"),
            id("abcdef12", "4"),
            id("abcdef125555", "6"),
            id("abcdef125555", "7"),
            id("", "e"),
            format!("{}0", "e".repeat(31)),
        ];
        let known = RunIds::new("p", &ids);
        let shown: Vec<usize> = ids.iter().map(|uuid| known.short(uuid).len()).collect();
        assert_eq!(shown, [8, 9, 9, 13, 13, 32, 32]);
        for uuid in &ids {
            let short = known.short(uuid);
            assert_eq!(
                ids.iter().filter(|other| other.starts_with(short)).count(),
                1
            );
        }
    }

    #[test]
    fn a_run_not_known_to_be_stored_is_whole_until_it_is() {
        let mut known = RunIds::new("p", &[id("abcdef12", "3")]);
        let new = id("abcdef12", "4");
        assert_eq!(known.short(&new), new);
        known.stored(&new);
        known.stored(&new);
        assert_eq!(known.short(&new), "abcdef124");
        assert_eq!(known.short_in("p", &new), "abcdef124");
        assert_eq!(known.short_in("q", &new), new);
        assert_eq!(RunIds::default().short(&new), new);
    }

    #[test]
    fn an_invocation_is_lengthened_past_every_other_and_not_by_its_own_runs() {
        let one = id("abcdef12", "3");
        let two = id("abcdef123", "4");
        let stored = [("r1", &one), ("r2", &one), ("r3", &two)];
        let matching = |prefix: &str| {
            let runs = stored.iter().filter(|(_, id)| id.starts_with(prefix));
            Some(runs.map(|(run, _)| (*run).to_owned()).collect::<Vec<_>>())
        };
        let runs = matching(&one).unwrap_or_default();
        assert_eq!(
            short_invocation(&one, &runs, matching).as_deref(),
            Some("abcdef1233")
        );
        // One about to start has no run, so any match is another's.
        assert_eq!(
            short_invocation(&id("abcdef12", "9"), &[], matching).as_deref(),
            Some("abcdef129")
        );
        assert_eq!(
            short_invocation(&id("", "7"), &[], matching).as_deref(),
            Some("77777777")
        );
        assert_eq!(short_invocation(&one, &runs, |_| None), None);
    }
}
