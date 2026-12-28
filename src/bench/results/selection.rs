//! Comparison selection at one revision. Keep only the newest identifier,
//! the multiplicity and the `--rounds` cells' places per context until the
//! displayed keys are known.

use std::collections::{BTreeMap, BTreeSet};

use super::{BenchReader, Comparison, StoredRun};
use crate::error::DevError;
use brokkr_bench_store::{RunSummary, Selection, without_stop_procedure};

/// What makes two runs under one key like for like. The brokkr version is
/// not part of it, or a version bump would make every older run another
/// arm; whether the run was imported is, since the typed commands measured
/// their walls differently from a script bench.
#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Context {
    imported: bool,
    env: BTreeMap<String, String>,
    target: Option<String>,
    profile: String,
    features: Vec<String>,
    defaults: bool,
    additions: Vec<String>,
}

/// The `--rounds` invocations named under a row before the rest are counted.
const INVOCATIONS_SHOWN: usize = 6;

type Id = (i64, String);
type Side = BTreeMap<Context, Arm>;

/// One side's runs of one context under a key.
struct Arm {
    newest: Id,
    runs: usize,
    cells: Cells,
}

/// By invocation and workload: the newest cell, and the commits the cells
/// ran.
type Cells = BTreeMap<(String, u32), (Id, BTreeSet<String>)>;

/// The runs one side selected under a key, of which its newest is shown.
#[derive(Default)]
pub(super) struct Runs {
    /// Zero for a side the key has no run on.
    pub total: usize,
    /// Those whose context differs from the shown run's.
    pub other: usize,
    /// The newest of `other`.
    pub newest_other: Option<String>,
}

#[derive(Default)]
pub(super) struct Row {
    pub a: Option<usize>,
    pub b: Option<usize>,
    pub runs: [Runs; 2],
    /// The newest `--rounds` invocations with results on both sides, newest
    /// first and in their short form, for a row that names them.
    pub invocations: Vec<String>,
    /// Those past `INVOCATIONS_SHOWN`.
    pub more_invocations: usize,
    pub pointer: Option<(StoredRun, StoredRun)>,
    /// A one-sided run, then the other side's latest whose key differs only
    /// in how a stopped wall was ended, else its latest of the bench.
    pub opposite: Option<(RunSummary, RunSummary)>,
}

impl Row {
    fn name_invocations(&mut self, a: &Cells, b: &Cells) {
        // With one run a side, the walls shown are all there is to look at.
        if self.runs.iter().any(|side| side.total > 1) {
            self.invocations = invocations(a, b);
            self.more_invocations = self.invocations.len().saturating_sub(INVOCATIONS_SHOWN);
            self.invocations.truncate(INVOCATIONS_SHOWN);
        }
    }
}

fn newest(side: &Side) -> Option<(&Context, &Arm)> {
    side.iter().max_by_key(|(_, arm)| &arm.newest)
}

fn runs(side: &Side, shown: Option<&Context>) -> Runs {
    let mut runs = Runs::default();
    let mut newest = None;
    for (context, arm) in side {
        runs.total += arm.runs;
        if Some(context) != shown {
            runs.other += arm.runs;
            newest = newest.max(Some(&arm.newest));
        }
    }
    runs.newest_other = newest.map(|id| id.1.clone());
    runs
}

/// The invocations that measured one commit's cells for `a` and another's
/// for `b` in one workload. Two sides whose prefixes meet in one commit can
/// share an invocation that compares no commits. Whether an invocation's runs
/// make a summary is for `--invocation` to judge: only selected runs are seen
/// here.
fn invocations(a: &Cells, b: &Cells) -> Vec<String> {
    let mut found: BTreeMap<&str, &Id> = BTreeMap::new();
    for (place, (x, ran_a)) in a {
        let Some((y, ran_b)) = b.get(place) else {
            continue;
        };
        if ran_a.union(ran_b).nth(1).is_some() {
            let newest = found.entry(&place.0).or_insert(x);
            *newest = (*newest).max(x).max(y);
        }
    }
    let mut found: Vec<_> = found.into_iter().map(|(id, at)| (at, id)).collect();
    found.sort_unstable_by(|x, y| y.cmp(x));
    found.into_iter().map(|(_, id)| id.to_owned()).collect()
}

/// Replace each invocation the rows name by its short form at `pin`. After a
/// read that fails, the rest stay whole.
pub(super) fn shorten_invocations(reader: &BenchReader, pin: &Selection, rows: &mut [Row]) {
    let named: BTreeSet<String> = rows
        .iter()
        .flat_map(|row| row.invocations.iter().cloned())
        .collect();
    let mut short = BTreeMap::new();
    for id in named {
        let Some(shown) = reader
            .invocation_runs(&id, Some(pin))
            .ok()
            .and_then(|runs| reader.short_invocation(&id, &runs.uuids, pin))
        else {
            break;
        };
        short.insert(id, shown);
    }
    for id in rows.iter_mut().flat_map(|row| &mut row.invocations) {
        if let Some(shown) = short.get(id) {
            id.clone_from(shown);
        }
    }
}

// For a fixed context replacing either member by a newer one can only
// increase the older timestamp/uuid. Break ties as in a newest-first
// scan of A, then B.
fn pointer<'a>(a: &'a Side, b: &'a Side) -> Option<(&'a Id, &'a Id)> {
    a.iter()
        .filter_map(|(context, arm)| Some((&arm.newest, &b.get(context)?.newest)))
        .max_by_key(|&(x, y)| (x.min(y), x, y))
}

pub(super) fn select(
    reader: &BenchReader,
    first: Selection,
    second: Vec<String>,
    limit: usize,
) -> Result<Comparison, DevError> {
    let mut result = Comparison {
        marks: first.marks,
        ..Comparison::default()
    };
    let mut groups: BTreeMap<(String, String), [Side; 2]> = BTreeMap::new();
    let mut latest: [BTreeMap<String, Id>; 2] = Default::default();
    // By name and the key without its stop procedure.
    let mut alike: [BTreeMap<(String, String), Id>; 2] = Default::default();
    for (side, ids) in [first.uuids, second].into_iter().enumerate() {
        reader.summaries(&ids, None, |run| {
            let name = result.marks.name(&run.bench).to_owned();
            let key = result.marks.comparison_key(&run.pairing_key);
            let id = (run.started_unix_ms, run.uuid);
            let best = latest[side]
                .entry(name.clone())
                .or_insert_with(|| id.clone());
            if id > *best {
                *best = id.clone();
            }
            let best = alike[side]
                .entry((name.clone(), without_stop_procedure(&key)))
                .or_insert_with(|| id.clone());
            if id > *best {
                *best = id.clone();
            }
            let build = run.build;
            let context = Context {
                imported: brokkr_bench_store::imported(&run.brokkr_version),
                env: run.captured_env,
                target: build.target,
                profile: build.profile,
                features: build.features,
                defaults: build.default_features,
                additions: build
                    .rustflags
                    .map(|flags| flags.additions)
                    .unwrap_or_default(),
            };
            let arms = &mut groups.entry((name, key)).or_default()[side];
            let arm = arms.entry(context).or_insert_with(|| Arm {
                newest: id.clone(),
                runs: 0,
                cells: Cells::new(),
            });
            arm.runs += 1;
            if let Some(cell) = run.scheduled {
                let (newest, commits) = arm
                    .cells
                    .entry((cell.invocation, cell.slot.workload))
                    .or_insert_with(|| (id.clone(), BTreeSet::new()));
                if id > *newest {
                    *newest = id.clone();
                }
                commits.insert(run.commit);
            }
            if id > arm.newest {
                arm.newest = id;
            }
        })?;
    }
    result.total = groups.len();
    for ((name, key), [a, b]) in groups.into_iter().take(limit) {
        let mut row = Row::default();
        let left = newest(&a);
        let right = newest(&b);
        row.runs = [
            runs(&a, left.map(|(context, _)| context)),
            runs(&b, right.map(|(context, _)| context)),
        ];
        if let Some((_, arm)) = left {
            row.a = Some(result.a.len());
            result.a.push(reader.whole(&arm.newest.1)?);
        }
        if let Some((_, arm)) = right {
            row.b = Some(result.b.len());
            result.b.push(reader.whole(&arm.newest.1)?);
        }
        if let (Some((x, own)), Some((y, others))) = (left, right) {
            row.name_invocations(&own.cells, &others.cells);
            if x != y
                && let Some((u, v)) = pointer(&a, &b)
            {
                row.pointer = Some((reader.whole(&u.1)?, reader.whole(&v.1)?));
            }
        } else if let Some((_, own)) = left.or(right) {
            let other = usize::from(left.is_some());
            let bare = without_stop_procedure(&key);
            let nearest = alike[other]
                .get(&(name.clone(), bare))
                .or_else(|| latest[other].get(&name));
            if let Some(id) = nearest {
                let mut pair = reader
                    .summarized(&[own.newest.1.clone(), id.1.clone()], None)?
                    .into_iter();
                row.opposite = pair.next().zip(pair.next());
            }
        }
        result.rows.push(row);
    }
    Ok(result)
}
