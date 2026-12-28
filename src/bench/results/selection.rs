//! Comparison selection at one revision. Keep only the newest identifier
//! and multiplicity per context until the displayed keys are known.

use std::collections::BTreeMap;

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

type Id = (i64, String);
type Side = BTreeMap<Context, (Id, usize)>;

#[derive(Default)]
pub(super) struct Row {
    pub a: Option<usize>,
    pub b: Option<usize>,
    pub collapsed: Option<String>,
    pub pointer: Option<(StoredRun, StoredRun)>,
    /// A one-sided run, then the other side's latest whose key differs only
    /// in how a stopped wall was ended, else its latest of the bench.
    pub opposite: Option<(RunSummary, RunSummary)>,
}

fn newest(side: &Side) -> Option<(&Context, &Id)> {
    side.iter()
        .map(|(context, (id, _))| (context, id))
        .max_by_key(|(_, id)| *id)
}

fn others(side: &Side, shown: &Context) -> (usize, Option<String>) {
    let mut count = 0;
    let mut newest = None;
    for (context, (id, n)) in side {
        if context != shown {
            count += n;
            newest = newest.max(Some(id));
        }
    }
    (count, newest.map(|id| id.1.chars().take(8).collect()))
}

// For a fixed context replacing either member by a newer one can only
// increase the older timestamp/uuid. Break ties as in a newest-first
// scan of A, then B.
fn pointer<'a>(a: &'a Side, b: &'a Side) -> Option<(&'a Id, &'a Id)> {
    a.iter()
        .filter_map(|(context, (x, _))| Some((x, &b.get(context)?.0)))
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
            let (head, count) = arms.entry(context).or_insert_with(|| (id.clone(), 0));
            *count += 1;
            if id > *head {
                *head = id;
            }
        })?;
    }
    result.total = groups.len();
    for ((name, key), [a, b]) in groups.into_iter().take(limit) {
        let mut row = Row::default();
        let left = newest(&a);
        let right = newest(&b);
        if let Some((_, id)) = left {
            row.a = Some(result.a.len());
            result.a.push(reader.whole(&id.1)?);
        }
        if let Some((_, id)) = right {
            row.b = Some(result.b.len());
            result.b.push(reader.whole(&id.1)?);
        }
        if let (Some((x, _)), Some((y, _))) = (left, right) {
            row.collapsed = super::compare::collapsed_line(others(&a, x), others(&b, y));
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
                    .summarized(&[own.1.clone(), id.1.clone()], None)?
                    .into_iter();
                row.opposite = pair.next().zip(pair.next());
            }
        }
        result.rows.push(row);
    }
    Ok(result)
}
