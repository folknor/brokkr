//! Per-test costs carried between runs, so one pure allocator can hand out
//! threads to the binaries expected to hold up this run.
//!
//! WHY COUNT IS THE WRONG WEIGHT. The allocation's derivation - minimise
//! `max(c_i / k_i)` by holding `c_i / k_i` equal - is right, but `c` has to be
//! the binary's COST. Using its test count silently assumes every test costs
//! the same, and a suite where that is false pays for the assumption in the
//! worst possible place: the binary that is the critical path.
//!
//! Measured on the tree this was built for. 2224 tests over 35 binaries at
//! budget 24, and the sweep's slowest binary held about ten latency-bound
//! integration tests - so its count-share computed to `24 * 10 / 2224`, floored
//! to ONE slot. Its eight slowest tests then ran end to end for 22.3s of a
//! 24.5s sweep, where overlapping them would have cost 10.1s. Meanwhile a fat
//! unit-test binary with hundreds of millisecond tests drew seven slots it had
//! no use for.
//!
//! WHY SERIAL COST AND NOT WALL TIME. The first version of this stored each
//! binary's measured WALL time, and that oscillated - because wall time is a
//! function of the slots the allocator granted. Grant a binary a generous
//! share, it finishes fast, it is weighted cheap, next run it is starved, and
//! it becomes the pole again. Measured as a clean two-cycle at a fixed budget
//! on a warm machine: the pole alternated between the same two binaries and the
//! sweep swung between 13.8s and 19.5s, while the claim spread collapsed run
//! over run instead of converging, and left running reached `1-1` and lost to
//! not fanning out at all. Serial cost - the sum of the tests' own durations -
//! has no direct dependence on the grant. (Contention between tests under a
//! wider grant can still move a test's own duration; that is a second-order
//! effect, and the store does not pretend to remove it.)
//!
//! WHY PER TEST AND NOT PER BINARY. A binary's cost depends on WHICH of its
//! tests a run executes. One store per binary was overwritten by whatever
//! selection ran last: a plain check that leaves a binary's `#[ignore]`d socket
//! tests out recorded it as cheap, and the next gate, which includes them,
//! scheduled its real pole from that figure and starved it (brokkr#224). The
//! same happened under any skip or only filter. So each test's duration is
//! recorded under its own name and merged, and a binary's cost for a run is the
//! sum over the names that run will execute. A run never overwrites a test it
//! did not execute, so no selection can corrupt another's estimate.
//!
//! NO USEFUL-SLOT CAP. An earlier allocator capped a claim at
//! `ceil(serial / slowest)`, read off `wall = max(serial / k, slowest)`. That
//! identity is a LOWER BOUND on the makespan, not its value, so the cap could
//! withhold a slot that would have helped (tests of 10, 6, 6, 6 seconds: the
//! cap says three, three take 12s, four take 10s). Listing order is an
//! estimate for comparing plans. Shuffle or a custom runner may change it.
//! Never take away a proportional grant on the strength of that estimate.
//!
//! WHAT "ADVISORY" MEANS HERE. History never decides which tests are selected
//! or how a test's result is judged. Missing, unreadable and invalid history
//! all fall back to empty, with the reason in the run log. Recording is
//! stricter: it replaces invalid history but never a file whose read failed,
//! which may hold good history. A bad allocation can
//! lengthen the test phase, and the phase ceiling judges the lengthened phase,
//! so a stale estimate is a performance input that can still reach a timeout.
//!
//! The file is brokkr-owned state under `state_root/.brokkr/`. Each record
//! carries when it was last observed; a name unobserved for
//! `RETENTION_SECS` is dropped on the next write, so renamed and deleted tests
//! do not accumulate. A store over `TIMING_FILE_BYTES` drops its least recently
//! observed names as well. That is retention only: an old sample is still a
//! better prior than the plan mean, so lookups do not age records out.

mod schedule;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use crate::output::{self, ConsoleSession};

/// One test's last observed duration, and when it was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct TestCost {
    /// Integer microseconds, so the file is independent of serde's `Duration`
    /// representation. Not milliseconds: a suite of sub-millisecond tests
    /// would record every one as zero and lose its binaries' relative costs.
    pub(crate) us: u64,
    /// Unix seconds of the run that observed it, for retention.
    pub(crate) seen: u64,
}

brokkr_policy::declare! {
    pub(crate) BINARY_TIMINGS_POLICIES in "src/check_cmd/binary_timings.rs" {
        const MIN_THREAD_GAIN: Percent(u64) = 1;
        "Minimum estimated binary speedup for another test thread";
        /// How long a test name may go unobserved before a write drops it. Wall
        /// clock, not a run count: a binary's ignored tests go unobserved through
        /// every plain check between two gates, however many there are.
        const RETENTION_SECS: Seconds(u64) = 30 * 24 * 60 * 60;
        "Per-name test timing retention";
        const TIMING_FILE_BYTES: Bytes(u64) = 16 * 1024 * 1024;
        "Test timing file size cap";
        /// Wider than the write cap, so a store written before that cap
        /// applied is read and trimmed rather than lost.
        const TIMING_READ_BYTES: Bytes(u64) = 64 * 1024 * 1024;
        "Test timing file read limit";
    }
}

/// One binary's recorded tests: name -> cost.
pub(crate) type BinaryHistory = BTreeMap<String, TestCost>;

/// `[[check]] entry name -> binary measurement key -> test name -> cost`.
/// The entry name, not the lane-qualified sweep label: `default` and
/// `tier1/default` run the same binaries, and keying by label made every
/// profile re-pay the warm-up.
type Store = BTreeMap<String, BTreeMap<String, BinaryHistory>>;

fn store_path(state_root: &Path) -> std::path::PathBuf {
    crate::clean::layout::ProjectState::new(state_root).parallel_timings_file()
}

enum TimingHistory {
    Loaded(Store),
    Missing,
    /// The read failed, so the file may hold good history.
    Unreadable(std::io::Error),
    /// The file was read and holds no history this brokkr can use, or it is
    /// over the read limit. Another read would say the same.
    Invalid(String),
}

impl TimingHistory {
    /// The file sits under the checkout's `.brokkr`, which a checked-out tree
    /// can supply, so the read is type-checked and bounded. Past the bound
    /// the allocator falls back to test counts, as for any unreadable file.
    fn read(path: &Path) -> Self {
        let read = crate::fs_probe::read_regular(
            path,
            crate::fs_probe::LeafSymlinks::Follow,
            TIMING_READ_BYTES,
        );
        match read {
            Ok(Some(bytes)) => std::str::from_utf8(&bytes)
                .map_err(|error| error.to_string())
                .and_then(|text| toml::from_str(text).map_err(|error| error.to_string()))
                .map_or_else(Self::Invalid, Self::Loaded),
            Ok(None) => Self::Unreadable(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not a regular file",
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(error) if crate::fs_probe::is_over_limit(&error) => {
                Self::Invalid(error.to_string())
            }
            Err(error) => Self::Unreadable(error),
        }
    }

    /// The history a new observation merges into, or `None` when the file
    /// may still hold good history and must stay as it is.
    fn for_merge(self, console: &ConsoleSession, path: &Path, scope: &str) -> Option<Store> {
        let (reason, base) = match self {
            Self::Loaded(store) => return Some(store),
            Self::Missing => ("file is missing".to_owned(), Some(Store::new())),
            Self::Unreadable(error) => (
                format!("could not read: {error}\n  nothing is recorded over it"),
                None,
            ),
            Self::Invalid(error) => (
                format!("invalid timing data: {error}\n  the next record replaces it"),
                Some(Store::new()),
            ),
        };
        console.detail(&format!(
            "test timings for {scope} at {}: {reason}",
            output::path(path)
        ));
        base
    }
}

/// Read the recorded times, logging any fallback the allocator has to use.
pub(crate) fn timings_load(console: &ConsoleSession, state_root: &Path, lane: &str) -> Store {
    let path = store_path(state_root);
    TimingHistory::read(&path)
        .for_merge(console, &path, lane)
        .unwrap_or_default()
}

/// One binary of a plan as the allocator sees it: its measurement key and the
/// names this run will execute.
pub(crate) struct AllocInput<'a> {
    pub(crate) entry: &'a str,
    pub(crate) key: String,
    pub(crate) names: Vec<&'a str>,
}

pub(crate) struct Allocation {
    /// Input index and grant in the original proportional reporting order.
    pub(crate) claims: Vec<(usize, u32)>,
    pub(crate) ranks: Vec<usize>,
}

/// Start with proportional shares and try widening the longest runs.
///
/// A binary's weight is the sum of its executed names' recorded durations.
/// An unrecorded name is priced at the mean over every recorded name in this
/// plan's inventories (not the binary's own mean: one cheap sample would price
/// its unseen siblings cheap). With nothing recorded anywhere the weights are
/// the test counts. Claims are clamped to `[1, min(budget, count)]`. Pure, so a
/// whole allocation shape can be checked without launching a test process.
pub(crate) fn allocate(
    inputs: &[AllocInput<'_>],
    history: Option<&Store>,
    budget: u32,
) -> Allocation {
    let budget = budget.max(1);
    let lookup = |input: &AllocInput<'_>, name: &str| -> Option<u128> {
        history?
            .get(input.entry)?
            .get(&input.key)?
            .get(name)
            .map(|cost| u128::from(cost.us))
    };
    let (known_us, known_names) = inputs
        .iter()
        .flat_map(|input| {
            input
                .names
                .iter()
                .filter_map(move |name| lookup(input, name))
        })
        .fold((0_u128, 0_u128), |(us, n), cost| {
            (us.saturating_add(cost), n + 1)
        });

    let mut costs = Vec::with_capacity(inputs.len());
    let weights: Vec<u128> = inputs
        .iter()
        .map(|input| {
            let mut unseen = 0_u128;
            let mut weight = 0_u128;
            let tests = input
                .names
                .iter()
                .map(|name| {
                    let us = if known_names == 0 {
                        1
                    } else if let Some(us) = lookup(input, name) {
                        us
                    } else {
                        // Round the cumulative estimate, not every missing name.
                        let prior = unseen.saturating_mul(known_us) / known_names;
                        unseen += 1;
                        unseen.saturating_mul(known_us) / known_names - prior
                    };
                    weight = weight.saturating_add(us);
                    us
                })
                .collect();
            costs.push(tests);
            weight.max(1)
        })
        .collect();
    allocate_costs(inputs, &costs, &weights, budget)
}

/// Replay the allocator with the measured costs in listing order. Include
/// time outside the harness tests once per launch, regardless of the grant.
pub(super) fn replay(
    inputs: &[AllocInput<'_>],
    costs: &[Vec<u128>],
    overhead: &[u128],
    budget: u32,
) -> u128 {
    let weights: Vec<_> = costs
        .iter()
        .map(|v| v.iter().sum::<u128>().max(1))
        .collect();
    let allocation = allocate_costs(inputs, costs, &weights, budget);
    let mut jobs: Vec<_> = allocation
        .ranks
        .into_iter()
        .zip(allocation.claims)
        .collect();
    jobs.sort_unstable_by_key(|job| job.0);
    schedule::finish(
        budget,
        jobs.into_iter().map(|(_, (i, slots))| {
            (
                slots,
                test_wall(&costs[i], slots).saturating_add(overhead[i]),
            )
        }),
    )
}

pub(super) fn test_wall(costs: &[u128], slots: u32) -> u128 {
    schedule::finish(slots, costs.iter().map(|&cost| (1, cost)))
}

fn allocate_costs(
    inputs: &[AllocInput<'_>],
    costs: &[Vec<u128>],
    weights: &[u128],
    budget: u32,
) -> Allocation {
    let total_weight = weights.iter().copied().fold(0_u128, u128::saturating_add);

    let mut result: Vec<(usize, u32)> = inputs
        .iter()
        .zip(weights)
        .enumerate()
        .map(|(index, (input, weight))| {
            let share = u128::from(budget)
                .saturating_mul(*weight)
                .checked_div(total_weight)
                .unwrap_or(1);
            let count = u32::try_from(input.names.len()).unwrap_or(u32::MAX).max(1);
            let slots = u32::try_from(share)
                .unwrap_or(budget)
                .clamp(1, budget)
                .min(count);
            (index, slots)
        })
        .collect();
    result.sort_by(|(a, slots_a), (b, slots_b)| {
        slots_b
            .cmp(slots_a)
            .then_with(|| inputs[*a].key.cmp(&inputs[*b].key))
            .then_with(|| inputs[*a].entry.cmp(inputs[*b].entry))
            .then_with(|| a.cmp(b))
    });
    let ranks = schedule::schedule(
        &mut result,
        costs,
        budget,
        total_weight / u128::from(budget),
    );
    Allocation {
        claims: result,
        ranks,
    }
}

/// What one binary of a finished sweep observed: its measurement key and each
/// completed test's duration.
pub(crate) struct Observed {
    pub(crate) key: String,
    pub(crate) completed: Vec<(String, Duration)>,
}

/// The timing store needs a usable wall stamp for both observations and
/// expiry. Preserve its previous state while the clock is before the epoch.
pub(crate) fn timings_record_now(
    console: &ConsoleSession,
    state_root: &Path,
    entry: &str,
    observed: &[Observed],
) {
    let Ok(now) = crate::wall_clock::since_unix_epoch(std::time::SystemTime::now()) else {
        console.detail(&format!(
            "could not record test timings for {entry}: the system clock is before the Unix epoch"
        ));
        return;
    };
    timings_record(console, state_root, entry, observed, now.as_secs());
}

/// Merge this sweep's observations into the store and write it back.
///
/// Per test name: a completed observation replaces that name's record (the
/// last sample of a name within the run wins), and every name the run did not
/// complete - unselected, ignored, unstarted, hung - keeps its record. Names
/// unobserved for [`RETENTION_SECS`] are then dropped store-wide.
fn timings_record(
    console: &ConsoleSession,
    state_root: &Path,
    entry: &str,
    observed: &[Observed],
    now: u64,
) {
    let path = store_path(state_root);
    let Some(mut store) = TimingHistory::read(&path).for_merge(console, &path, entry) else {
        return;
    };
    let entries = store.entry(entry.to_owned()).or_default();
    for binary in observed {
        if binary.completed.is_empty() {
            continue;
        }
        let tests = entries.entry(binary.key.clone()).or_default();
        for (name, duration) in &binary.completed {
            let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
            tests.insert(name.clone(), TestCost { us, seen: now });
        }
    }
    expire(&mut store, now);

    if let Err(reason) = write_timings(console, &path, &mut store) {
        console.detail(&format!(
            "could not record test timings for {entry} in {}: {reason}",
            output::path(&path)
        ));
    }
}

fn write_timings(console: &ConsoleSession, path: &Path, store: &mut Store) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "timing store has no parent directory".to_owned())?;
    // The store sits in the state root, which must be a real directory.
    crate::clean::layout::store_dir_under(parent, parent)
        .map_err(|error| format!("could not create the directory: {error}"))?;
    let render = |store: &Store| {
        toml::to_string(store).map_err(|error| format!("could not serialize: {error}"))
    };
    let mut text = render(store)?;
    let excess = (text.len() as u64).saturating_sub(TIMING_FILE_BYTES);
    if excess > 0 {
        let dropped = trim(store, excess);
        console.detail(&format!(
            "test timings at {}: dropped the {dropped} least recently observed to fit {}",
            output::path(path),
            output::format_bytes(TIMING_FILE_BYTES)
        ));
        text = render(store)?;
        if store.is_empty() || text.len() as u64 > TIMING_FILE_BYTES {
            return Err(format!("merged history exceeds {TIMING_FILE_BYTES} bytes"));
        }
    }
    // Atomic publication stages each write at its own name. The brokkr lock
    // protects the read/merge/write transaction across sweeps and invocations.
    crate::atomic_write::replace_no_follow_logged(console, path, text.as_bytes())
        .map_err(|error| format!("could not replace the store: {error}"))
}

/// Drop names unobserved for [`RETENTION_SECS`], then any binary or entry
/// left empty.
fn expire(store: &mut Store, now: u64) {
    let cutoff = now.saturating_sub(RETENTION_SECS);
    for binaries in store.values_mut() {
        for tests in binaries.values_mut() {
            tests.retain(|_, cost| cost.seen >= cutoff);
        }
    }
    drop_empty(store);
}

fn drop_empty(store: &mut Store) {
    for binaries in store.values_mut() {
        binaries.retain(|_, tests| !tests.is_empty());
    }
    store.retain(|_, binaries| !binaries.is_empty());
}

/// Remove at least `excess` serialized bytes, least recently observed first,
/// and among equals the cheapest, which move an allocation least. Returns how
/// many records went. A record's three names are a floor on what it takes in
/// the file, where each has a table header of its own.
fn trim(store: &mut Store, excess: u64) -> usize {
    let mut records: Vec<_> = store
        .iter()
        .flat_map(|(entry, binaries)| {
            binaries.iter().flat_map(move |(binary, tests)| {
                tests
                    .iter()
                    .map(move |(name, cost)| ((cost.seen, cost.us), entry, binary, name))
            })
        })
        .collect();
    records.sort_unstable();
    let mut freed = 0_u64;
    let doomed: Vec<(String, String, String)> = records
        .into_iter()
        .take_while(|(_, entry, binary, name)| {
            let short = freed < excess;
            freed = freed.saturating_add((entry.len() + binary.len() + name.len()) as u64);
            short
        })
        .map(|(_, entry, binary, name)| (entry.clone(), binary.clone(), name.clone()))
        .collect();
    for (entry, binary, name) in &doomed {
        if let Some(tests) = store.get_mut(entry).and_then(|b| b.get_mut(binary)) {
            tests.remove(name);
        }
    }
    drop_empty(store);
    doomed.len()
}

#[cfg(test)]
mod binary_timings_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn launches(
        inputs: &[AllocInput<'_>],
        history: Option<&Store>,
        budget: u32,
    ) -> Vec<(usize, u32)> {
        let plan = allocate(inputs, history, budget);
        let mut launched: Vec<_> = plan.ranks.into_iter().zip(plan.claims).collect();
        launched.sort_unstable();
        launched.into_iter().map(|(_, claim)| claim).collect()
    }

    fn input<'a>(key: &str, names: &[&'a str]) -> AllocInput<'a> {
        AllocInput {
            entry: "default",
            key: key.into(),
            names: names.to_vec(),
        }
    }

    fn history(rows: &[(&str, &[(&str, u64)])]) -> Store {
        let binaries = rows
            .iter()
            .map(|(key, tests)| {
                let tests = tests
                    .iter()
                    .map(|(name, ms)| {
                        (
                            (*name).to_owned(),
                            TestCost {
                                us: *ms * 1_000,
                                seen: 0,
                            },
                        )
                    })
                    .collect();
                ((*key).to_owned(), tests)
            })
            .collect();
        Store::from([("default".into(), binaries)])
    }

    #[test]
    fn same_binary_uses_each_entrys_own_costs() {
        let mut h = history(&[("a", &[("x", 1000), ("y", 1000), ("z", 1000)])]);
        h.insert(
            "fast".into(),
            history(&[("a", &[("x", 1), ("y", 1), ("z", 1)])])
                .remove("default")
                .unwrap(),
        );
        let slow = input("a", &["x", "y", "z"]);
        let fast = AllocInput {
            entry: "fast",
            ..input("a", &["x", "y", "z"])
        };
        assert_eq!(launches(&[fast, slow], Some(&h), 4), [(1, 3), (0, 1)]);
    }

    #[test]
    fn shared_binary_ties_use_entry_name_before_config_position() {
        let entry = |entry| AllocInput {
            entry,
            ..input("shared", &["test"])
        };
        for order in [["a", "b"], ["b", "a"]] {
            let inputs = order.map(entry);
            let queue = launches(&inputs, None, 1);
            assert_eq!(order[queue[0].0], "a");
            assert_eq!(order[queue[1].0], "b");
        }
    }

    fn names(prefix: &str, n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{prefix}{i}")).collect()
    }

    // With nothing recorded the weights ARE the test counts.
    #[test]
    fn no_history_falls_back_to_counts() {
        let n = names("t", 10);
        let refs: Vec<&str> = n.iter().map(String::as_str).collect();
        assert_eq!(launches(&[input("one", &refs)], None, 8), vec![(0, 8)]);
    }

    #[test]
    fn a_late_fractional_share_can_start_on_two_threads() {
        // Four slots, 36s of work. Name order takes 18s, longest first
        // takes 12s, and widening the 1.33-slot binary takes 9s.
        let mut inputs: Vec<_> = (0..8).map(|_| input("a", &["short"])).collect();
        inputs.push(input("z", &["one", "two"]));
        let h = history(&[
            ("a", &[("short", 3000)]),
            ("z", &[("one", 6000), ("two", 6000)]),
        ]);
        let plan = allocate(&inputs, Some(&h), 4);
        assert_eq!(
            plan.claims,
            (0..9)
                .map(|i| (i, if i == 8 { 2 } else { 1 }))
                .collect::<Vec<_>>()
        );
        assert_eq!(plan.ranks, [1, 2, 3, 4, 5, 6, 7, 8, 0]);
    }

    #[test]
    fn an_indivisible_long_test_starts_before_shorter_singletons() {
        let mut inputs: Vec<_> = (0..8).map(|_| input("a", &["short"])).collect();
        inputs.push(input("z", &["long"]));
        let h = history(&[("a", &[("short", 3)]), ("z", &[("long", 12)])]);
        assert_eq!(launches(&inputs, Some(&h), 4)[0], (8, 1));
    }

    #[test]
    fn a_marginal_gain_does_not_take_a_slot_from_the_queue() {
        // A third thread starts the long test 1ms earlier. That is
        // smaller than the uncertainty in the 1s prediction.
        let h = history(&[
            ("wide", &[("a", 1), ("b", 1), ("c", 1000)]),
            ("other", &[("test", 350)]),
        ]);
        let inputs = [
            input("wide", &["a", "b", "c"]),
            input("other", &["test"]),
            input("other", &["test"]),
        ];
        assert_eq!(launches(&inputs, Some(&h), 4)[0], (0, 2));
    }

    #[test]
    fn widening_must_pay_for_delaying_other_binaries() {
        // The two 5s tests would finish in 5s, but the fourth 9s
        // singleton would then start at 5s instead of 0s.
        let mut inputs: Vec<_> = (0..4).map(|_| input("a", &["single"])).collect();
        inputs.push(input("z", &["one", "two"]));
        let h = history(&[
            ("a", &[("single", 9000)]),
            ("z", &[("one", 5000), ("two", 5000)]),
        ]);
        assert_eq!(launches(&inputs, Some(&h), 5)[0], (4, 1));
    }

    // A plain run records a binary's cheap tests only; the gate,
    // which also executes its slow ignored tests, must price those from their
    // own records, which the plain run never touched.
    #[test]
    fn a_narrower_run_cannot_cheapen_a_wider_selection() {
        let slow: Vec<String> = names("socket", 30);
        let mut all: Vec<&str> = slow.iter().map(String::as_str).collect();
        all.push("unit");
        let mut cli_tests: Vec<(&str, u64)> = slow.iter().map(|n| (n.as_str(), 1_600)).collect();
        cli_tests.push(("unit", 1));
        let rest = names("r", 200);
        let rest_refs: Vec<&str> = rest.iter().map(String::as_str).collect();
        let rest_tests: Vec<(&str, u64)> = rest.iter().map(|n| (n.as_str(), 50)).collect();
        let h = history(&[("cli", &cli_tests), ("rest", &rest_tests)]);

        // Gate: the ignored socket tests are executed, so `cli` is the pole.
        let gate = launches(
            &[input("cli", &all), input("rest", &rest_refs)],
            Some(&h),
            24,
        );
        assert_eq!(gate[0], (0, 19), "{gate:?}");
        // Plain: only `unit` executes, and `cli` is cheap for THIS run only.
        let plain = launches(
            &[input("cli", &["unit"]), input("rest", &rest_refs)],
            Some(&h),
            24,
        );
        assert_eq!(plain, vec![(1, 23), (0, 1)]);
    }

    // The old cap's failure: four tests of 10, 6, 6, 6 seconds need four
    // slots to reach their 10s floor, and a lone binary must get them all.
    #[test]
    fn a_lone_binary_is_not_capped_below_its_test_count() {
        let h = history(&[(
            "b",
            &[("a", 10_000), ("b", 6_000), ("c", 6_000), ("d", 6_000)],
        )]);
        assert_eq!(
            launches(&[input("b", &["a", "b", "c", "d"])], Some(&h), 8),
            vec![(0, 4)]
        );
    }

    // An unrecorded name is priced at the plan-wide mean, not its binary's:
    // `fresh`'s one cheap sample must not price its forty unseen tests cheap.
    #[test]
    fn unseen_names_are_priced_at_the_plan_mean() {
        let unseen = names("new", 40);
        let mut fresh: Vec<&str> = unseen.iter().map(String::as_str).collect();
        fresh.push("cheap");
        let h = history(&[
            ("old", &[("x", 1_000), ("y", 1_000)]),
            ("fresh", &[("cheap", 1)]),
        ]);
        let got = launches(
            &[input("old", &["x", "y"]), input("fresh", &fresh)],
            Some(&h),
            24,
        );
        // fresh: 1 + 40 * 667 against old's 2000, so fresh starts at 22.
        // The two old tests can then overlap on the remaining slots.
        assert_eq!(got, vec![(1, 22), (0, 2)]);
    }

    // Every claim remains satisfiable, even if the budget is smaller than the
    // binary count or a caller passes zero.
    #[test]
    fn allocation_claims_are_clamped_to_a_usable_budget() {
        let pool = names("t", 100);
        let inputs: Vec<AllocInput<'_>> = [1_usize, 3, 4, 9, 100]
            .into_iter()
            .enumerate()
            .map(|(i, n)| AllocInput {
                entry: "default",
                key: i.to_string(),
                names: pool[..n].iter().map(String::as_str).collect(),
            })
            .collect();
        for (_, slots) in launches(&inputs, None, 4) {
            assert!((1..=4).contains(&slots));
        }
        assert_eq!(launches(&[input("empty", &[])], None, 0), vec![(0, 1)]);
    }

    // The parallel lane admits strictly in this order. That strands no slot
    // only while the claims above one slot fit in the budget together, so
    // nothing smaller could have run in place of a waiting head.
    #[test]
    fn claims_above_one_slot_always_fit_together() {
        let pool = names("t", 400);
        for counts in [&[9, 1, 1, 1][..], &[400, 399, 3, 2, 2, 1], &[5, 5, 5, 5, 5]] {
            let inputs: Vec<AllocInput<'_>> = counts
                .iter()
                .enumerate()
                .map(|(i, n)| AllocInput {
                    entry: "default",
                    key: i.to_string(),
                    names: pool[..*n].iter().map(String::as_str).collect(),
                })
                .collect();
            for budget in 1..=48 {
                let claims = launches(&inputs, None, budget);
                let wide: u32 = claims.iter().map(|(_, n)| *n).filter(|n| *n > 1).sum();
                assert!(
                    claims
                        .iter()
                        .map(|(_, n)| *n > 1)
                        .is_sorted_by(|a, b| a >= b)
                );
                assert!(wide <= budget, "{counts:?} at {budget}: {claims:?}");
            }
        }
    }

    // Fat binaries keep room for each other.
    #[test]
    fn allocation_leaves_room_for_multiple_large_binaries() {
        let pool = names("t", 300);
        let refs: Vec<&str> = pool.iter().map(String::as_str).collect();
        let inputs: Vec<AllocInput<'_>> = (0..8).map(|i| input(&i.to_string(), &refs)).collect();
        let allocated = launches(&inputs, None, 24);
        assert!(allocated.iter().all(|(_, slots)| *slots == 3));
    }

    // Two prepared runs sharing a key are still two runs: the result is by
    // index, so neither disappears from the plan.
    #[test]
    fn same_keyed_inputs_both_get_a_claim() {
        let got = launches(&[input("k", &["a"]), input("k", &["a"])], None, 4);
        assert_eq!(got.len(), 2);
    }

    fn state(scratch: &str) -> std::path::PathBuf {
        crate::test_scratch::SCRATCH.dir("binary_timings", scratch)
    }

    #[test]
    fn a_store_at_the_cap_drops_its_oldest_records_and_keeps_recording() {
        let console = &crate::output::ConsoleSession::new();
        let root = state("timings-limit");
        let path = store_path(&root);
        let record = |name: &str, now| {
            let sample = Observed {
                key: "binary".into(),
                completed: vec![(name.to_owned(), Duration::from_secs(1))],
            };
            timings_record(console, &root, "lane", &[sample], now);
        };
        let names = || -> Vec<String> {
            timings_load(console, &root, "lane")["lane"]["binary"]
                .keys()
                .cloned()
                .collect()
        };
        let limit = usize::try_from(TIMING_FILE_BYTES).unwrap();
        // Two of these fit under the cap and three do not.
        let long = |letter: &str| letter.repeat(limit * 2 / 5);
        record(&long("a"), 100);
        record(&long("b"), 200);
        record("small", 300);
        assert_eq!(names().len(), 3);
        record(&long("c"), 400);
        assert_eq!(names(), [long("b"), long("c"), "small".to_owned()]);
        assert!(std::fs::metadata(&path).unwrap().len() <= TIMING_FILE_BYTES);

        // One record that cannot fit alone leaves the file as it was.
        let old = std::fs::read(&path).unwrap();
        record(&"x".repeat(limit), 500);
        assert_eq!(std::fs::read(&path).unwrap(), old);

        // A store over the write cap is still read and merged into.
        let mut large = old;
        large.resize(limit + 1, b' ');
        std::fs::write(&path, &large).unwrap();
        record("new", 600);
        assert_eq!(names().len(), 4);
        assert!(std::fs::metadata(&path).unwrap().len() <= TIMING_FILE_BYTES);
    }

    #[test]
    fn a_corrupt_store_is_replaced_and_an_unreadable_one_is_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        let console = &crate::output::ConsoleSession::new();
        let root = state("timings-corrupt");
        let path = store_path(&root);
        let record = |name: &str| {
            let sample = Observed {
                key: "binary".into(),
                completed: vec![(name.to_owned(), Duration::from_secs(1))],
            };
            timings_record(console, &root, "lane", &[sample], 100);
        };
        record("first");
        let old_format: &[u8] = b"[default.\"pkg/test:t\"]\nserial = 22300\nslowest = 10100\n";
        for corrupt in [&b"["[..], b"\xff", old_format] {
            std::fs::write(&path, corrupt).unwrap();
            record("next");
            let store = timings_load(console, &root, "lane");
            assert!(store["lane"]["binary"].contains_key("next"));
        }

        let kept = std::fs::read(&path).unwrap();
        let mode = |bits| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(bits));
        mode(0o000).unwrap();
        // Permission bits do not stop root.
        if std::fs::File::open(&path).is_err() {
            record("lost");
        }
        mode(0o600).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), kept);
    }

    // A run merges per name: what it did not complete keeps its record, what
    // it did is replaced, and the last sample of a repeated name wins.
    #[test]
    fn recording_merges_per_name() {
        let console = &crate::output::ConsoleSession::new();
        let root = state("timings-merge");
        let ms = Duration::from_millis;
        let gate = Observed {
            key: "k".into(),
            completed: vec![("slow".into(), ms(9_000)), ("unit".into(), ms(5))],
        };
        timings_record(console, &root, "e", &[gate], 100);
        let plain = Observed {
            key: "k".into(),
            completed: vec![("unit".into(), ms(7)), ("unit".into(), ms(8))],
        };
        timings_record(console, &root, "e", &[plain], 200);
        let got = &timings_load(console, &root, "e")["e"]["k"];
        assert_eq!(
            got["slow"],
            TestCost {
                us: 9_000_000,
                seen: 100
            }
        );
        assert_eq!(
            got["unit"],
            TestCost {
                us: 8_000,
                seen: 200
            }
        );
    }

    #[test]
    fn recording_leaves_a_link_at_the_old_partial_name_alone() {
        let console = &crate::output::ConsoleSession::new();
        let root = state("timings-publication");
        let path = store_path(&root);
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let old = "[e.k.slow]\nus = 9000\nseen = 100\n";
        std::fs::write(&path, old).unwrap();
        let sentinel = dir.join("sentinel");
        std::fs::write(&sentinel, b"keep").unwrap();
        let partial = path.with_extension("toml.partial");
        std::os::unix::fs::symlink(&sentinel, &partial).unwrap();

        let sample = Observed {
            key: "k".into(),
            completed: vec![("unit".into(), Duration::from_millis(8))],
        };
        timings_record(console, &root, "e", &[sample], 200);

        let got = &timings_load(console, &root, "e")["e"]["k"];
        assert_eq!(
            got["slow"],
            TestCost {
                us: 9_000,
                seen: 100
            }
        );
        assert_eq!(
            got["unit"],
            TestCost {
                us: 8_000,
                seen: 200
            }
        );
        assert_eq!(std::fs::read_link(&partial).unwrap(), sentinel);
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
    }

    // Retention: a name unobserved past the window is dropped on the next
    // write, and a binary left empty goes with it.
    #[test]
    fn unobserved_names_expire_on_write() {
        let console = &crate::output::ConsoleSession::new();
        let root = state("timings-expire");
        let ms = Duration::from_millis;
        timings_record(
            console,
            &root,
            "e",
            &[Observed {
                key: "gone".into(),
                completed: vec![("t".into(), ms(1))],
            }],
            0,
        );
        let later = RETENTION_SECS + 1;
        timings_record(
            console,
            &root,
            "e",
            &[Observed {
                key: "live".into(),
                completed: vec![("t".into(), ms(1))],
            }],
            later,
        );
        let store = timings_load(console, &root, "e");
        assert!(!store["e"].contains_key("gone"));
        assert!(store["e"].contains_key("live"));
    }

    #[test]
    fn a_store_round_trips_through_toml() {
        let mut store: Store = Store::new();
        store
            .entry("default".into())
            .or_default()
            .entry("pkg test:t".into())
            .or_default()
            .insert(
                "mod::case".into(),
                TestCost {
                    us: 22_300,
                    seen: 7,
                },
            );
        let text = toml::to_string(&store).unwrap();
        let back: Store = toml::from_str(&text).unwrap();
        assert_eq!(
            back["default"]["pkg test:t"]["mod::case"],
            TestCost {
                us: 22_300,
                seen: 7
            }
        );
    }

    // Sub-millisecond tests keep their relative costs: a thousand 0.9ms tests
    // outweigh one.
    #[test]
    fn sub_millisecond_costs_keep_their_weight() {
        let many = names("m", 1_000);
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let mut h = BTreeMap::new();
        h.insert(
            "many".to_owned(),
            many.iter()
                .map(|n| (n.clone(), TestCost { us: 900, seen: 0 }))
                .collect(),
        );
        h.insert(
            "one".to_owned(),
            BTreeMap::from([("x".to_owned(), TestCost { us: 900, seen: 0 })]),
        );
        let h = Store::from([("default".into(), h)]);
        let got = launches(&[input("many", &refs), input("one", &["x"])], Some(&h), 8);
        assert_eq!(got, vec![(0, 7), (1, 1)]);
    }

    // The per-binary format an older brokkr wrote no longer parses, which
    // must read as no history rather than fail the check.
    #[test]
    fn the_per_binary_format_no_longer_parses() {
        let old = "[default.\"pkg/test:t\"]\nserial = 22300\nslowest = 10100\n";
        assert!(toml::from_str::<Store>(old).is_err());
    }
}
