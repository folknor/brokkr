//! Lane addressing and lane vocabulary every phase shares: `LaneIdx`, the
//! typed position of a lane in the invocation's sweep list, `Lanes<T>`, the
//! collections built over that list, and `LaneKind`, how a lane executes.
//!
//! A leaf: selection, preparation, the accounting plan and the journal all
//! name these, and none of them owns them. `selection::lane_kind` is the one
//! mapping from a sweep to its `LaneKind`. The serde forms here are the
//! persisted plan record's (`plan.json`), so they do not change.

/// Index of one lane in the invocation's ordered plan.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub(crate) struct LaneIdx(usize);

impl LaneIdx {
    pub(crate) fn new(value: usize) -> Self {
        Self(value)
    }

    pub(crate) fn get(self) -> usize {
        self.0
    }
}

impl From<LaneIdx> for usize {
    fn from(value: LaneIdx) -> Self {
        value.get()
    }
}

/// Values whose identity is their position in the invocation's sweep list.
/// Construction always walks that source list, and callers address entries
/// with `LaneIdx` rather than a raw integer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lanes<T> {
    entries: Vec<T>,
}

impl<T> Lanes<T> {
    pub(crate) fn from_sweeps<S>(sweeps: &[S], mut make: impl FnMut(LaneIdx, &S) -> T) -> Self {
        Self {
            entries: sweeps
                .iter()
                .enumerate()
                .map(|(index, sweep)| make(LaneIdx::new(index), sweep))
                .collect(),
        }
    }

    pub(crate) fn try_from_sweeps<S, E>(
        sweeps: &[S],
        mut make: impl FnMut(LaneIdx, &S) -> Result<T, E>,
    ) -> Result<Self, E> {
        let mut entries = Vec::with_capacity(sweeps.len());
        for (index, sweep) in sweeps.iter().enumerate() {
            entries.push(make(LaneIdx::new(index), sweep)?);
        }
        Ok(Self { entries })
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get(&self, lane: LaneIdx) -> Option<&T> {
        self.entries.get(lane.get())
    }

    pub(crate) fn get_mut(&mut self, lane: LaneIdx) -> Option<&mut T> {
        self.entries.get_mut(lane.get())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter()
    }

    pub(crate) fn iter_with<'a, 'b: 'a, S>(
        &'a self,
        sweeps: &'b [S],
    ) -> impl Iterator<Item = (LaneIdx, &'b S, &'a T)> + 'a {
        assert_eq!(
            self.entries.len(),
            sweeps.len(),
            "lane data must match its sweep list"
        );
        sweeps
            .iter()
            .zip(&self.entries)
            .enumerate()
            .map(|(i, (sweep, entry))| (LaneIdx::new(i), sweep, entry))
    }
}

/// How a lane executes its tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LaneKind {
    /// `cargo test`, every harness isolated by the shim.
    Serial,
    /// Prebuilt binaries executed concurrently.
    Parallel,
    /// One process per test.
    Isolated,
    /// The nextest engine.
    Nextest,
    /// `cargo test --doc`: doctests only, no binary executions.
    DocOnly,
}
