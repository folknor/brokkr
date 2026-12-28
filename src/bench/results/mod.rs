//! `brokkr results` over the bench store: the current project's script-bench
//! runs, listed, looked up by uuid and compared between two commits
//! (`docs/commands/results.md`). The store answers the queries (`store::RunFilter`), locally or
//! on the results server the user-wide config names (`super::remote`); this
//! module maps `results`' filters onto them and renders what comes back.
//!
//! Each view reads runs against the marks they were selected under, held
//! in a `Listing`, `Lookup` or `Comparison`. A hidden run is shown with what
//! hid it, and every run under the name its rename chain resolves to, a
//! differing stored name disclosed. A remote selection must honor a requested
//! uuid prefix. A remote run answer must match the requested identity, with
//! an in-bounds result index. An elsewhere answer must name matching runs of
//! other projects.
//!
//! A run is read whole (`StoredRun`) only where a view shows its evidence.
//! Every view of many runs reads them as `RunSummary`, several per request.
//! [`BenchReader::resolve`] is `brokkr sidecar`'s lookup, one run read whole.

mod annotations;
mod changes;
mod compare;
mod config_diff;
pub(crate) use config_diff::CONFIG_DIFF_POLICIES;
mod host;
mod imported_record;
mod json;
mod rounds;
mod selection;
mod single;
mod table;
pub(crate) use table::RESULT_TABLE_POLICIES;

pub(crate) use compare::format_compare;
pub(crate) use json::run_json;
pub(crate) use rounds::format_rounds;
pub(crate) use single::{ending as child_ending, format_single};
pub(crate) use table::format_table;

use std::collections::{BTreeMap, BTreeSet};

use super::run_ids::{RunIds, short_invocation};
use crate::error::DevError;
use crate::request::require_prefix;
use brokkr_bench_store::{self as store, RunFilter, RunSummary, StoredRun, wire};
use brokkr_provenance::SHORT_HASH_LEN;

/// `results`' row filters as they apply to bench runs.
#[derive(Debug, Clone, Default)]
pub(crate) struct BenchFilter {
    pub(crate) commit: Option<String>,
    /// `--command`: a substring of the bench name.
    pub(crate) bench: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    /// `--param NAME=VALUE`.
    pub(crate) params: Vec<(String, store::ParamMatch)>,
    pub(crate) grep: Vec<String>,
    pub(crate) grep_v: Vec<String>,
    /// `--hidden`: retired and invalidated runs are listed and compared too.
    pub(crate) hidden: bool,
    pub(crate) limit: usize,
}

/// Runs selected together, with the marks they were selected under: every
/// run shown is rendered against those marks, never a later read's. The
/// default is no runs and no marks.
#[derive(Default)]
pub(crate) struct Listing {
    pub(crate) runs: Vec<RunSummary>,
    pub(crate) marks: store::MarkView,
    pub(crate) ids: RunIds,
    /// Matching runs past `--limit`.
    pub(crate) omitted: usize,
}

/// The `--rounds` invocations an id prefix matched, with the metric their
/// runs were read for: a summary cannot show a number under another name.
pub(crate) struct Invocations {
    runs: Vec<RunSummary>,
    marks: store::MarkView,
    ids: RunIds,
    /// The short form of the one invocation matched.
    shown: Option<String>,
    metric: Option<String>,
    /// Read only when one invocation matched, since several are only listed.
    plans: Option<Plans>,
}

/// What the runs of one invocation say it planned.
struct Plans {
    /// The first run's.
    shown: store::Plan,
    /// The first plan met that isn't equal to it.
    other: Option<i64>,
}

/// Both sides of a comparison, the second pinned to the first's revision,
/// and the one set of marks both were selected under.
#[derive(Default)]
pub(crate) struct Comparison {
    pub(crate) a: Vec<StoredRun>,
    pub(crate) b: Vec<StoredRun>,
    pub(crate) marks: store::MarkView,
    ids: RunIds,
    rows: Vec<selection::Row>,
    total: usize,
}

/// The per-user bench store, opened for reading on behalf of one project:
/// the local file, or the results server the user-wide config names.
pub(crate) struct BenchReader {
    backend: Backend,
    project: String,
}

enum Backend {
    Local {
        store: store::Store,
        /// The store's file, named by every error.
        path: std::path::PathBuf,
    },
    Remote(super::remote::Client),
}

/// What a uuid prefix found among the project's bench runs.
pub(crate) struct Lookup {
    pub(crate) found: Found,
    /// Matching runs past `--limit`.
    pub(crate) omitted: usize,
    /// Every matching run before the filters, for the candidate count.
    pub(crate) candidates: usize,
    /// Runs of other projects the prefix names, as `(uuid, project)`.
    pub(crate) elsewhere: Vec<(String, String)>,
    /// The marks the runs were selected under, which say which are hidden.
    pub(crate) marks: store::MarkView,
    pub(crate) ids: RunIds,
}

pub(crate) enum Found {
    /// The one run the prefix names, whole, when the filters keep it.
    One(Box<StoredRun>),
    /// The matching runs within `--limit`, newest first: possibly one or
    /// none left of several the prefix names.
    Listed(Vec<RunSummary>),
}

/// The runs a uuid prefix names, newest first, among all of the project's.
pub(crate) struct Named {
    pub(crate) uuids: Vec<String>,
    pub(crate) ids: RunIds,
}

/// What a uuid prefix names among the project's runs ([`BenchReader::resolve`]).
pub(crate) enum Resolved {
    /// Exactly one run, whole, and the project's runs its id is shortened
    /// among.
    One(Box<StoredRun>, RunIds),
    /// Several runs' uuids, in the store's order.
    Ambiguous(Vec<String>),
    /// None of this project's; other projects' runs it names, as
    /// `(uuid, project)`.
    Missing { elsewhere: Vec<(String, String)> },
}

fn named(path: &std::path::Path, error: &store::StoreError) -> DevError {
    DevError::Database(format!("{}: {error}", crate::output::path(path)))
}

/// A remote answer of another kind than the request asked for.
fn mismatched(client: &super::remote::Client, asked: &str, answer: &wire::Answer) -> DevError {
    let kind = serde_json::to_value(answer)
        .ok()
        .and_then(|v| v.as_object().and_then(|o| o.keys().next().cloned()))
        .unwrap_or_else(|| "something else".into());
    DevError::Database(format!(
        "results server {}: a {asked} request was answered {kind}",
        client.shown()
    ))
}

fn check_snapshot(first: &store::Selection, next: &store::Selection) -> Result<(), String> {
    if next.revision != first.revision {
        return Err(format!(
            "select returned revision {:?}, requested {:?}",
            next.revision, first.revision
        ));
    }
    if next.marks != first.marks {
        return Err(format!(
            "select returned different marks at {:?}",
            first.revision
        ));
    }
    Ok(())
}

fn check_invocation(prefix: &str, runs: &[RunSummary]) -> Result<(), String> {
    let needle = prefix.to_ascii_lowercase();
    for run in runs {
        let invocation = run.scheduled.as_ref().map(|s| s.invocation.as_str());
        if !invocation.is_some_and(|id| id.starts_with(needle.as_str())) {
            return Err(format!(
                "run {} has invocation {invocation:?} outside requested prefix {prefix:?}",
                run.uuid
            ));
        }
    }
    Ok(())
}

/// Summaries answer a leading part of the runs asked for, in that order. A
/// completed run has a result and no other does, or a cell would read as
/// having none, and a result has a metric exactly when one was asked for.
fn check_summaries(
    runs: &[RunSummary],
    asked: &[String],
    project: &str,
    metric: bool,
) -> Result<(), String> {
    if runs.len() > asked.len() {
        return Err(format!(
            "{} summaries came back, asked {}",
            runs.len(),
            asked.len()
        ));
    }
    for (run, uuid) in runs.iter().zip(asked) {
        if run.uuid != *uuid {
            return Err(format!(
                "the summary of run {uuid} came back with UUID {:?}",
                run.uuid
            ));
        }
        if run.project != project {
            return Err(format!(
                "the summary of run {uuid} came back with project {:?}, asked {project:?}",
                run.project
            ));
        }
        if run.result.is_some() != (run.outcome == store::RunOutcome::Completed) {
            return Err(format!(
                "the summary of run {uuid} came back with a result its outcome denies, or without \
                 one it has"
            ));
        }
        if run
            .result
            .as_ref()
            .is_some_and(|result| result.metric.is_some() != metric)
        {
            return Err(format!(
                "the summary of run {uuid} came back {} a metric, asked {} one",
                if metric { "without" } else { "with" },
                if metric { "for" } else { "without" }
            ));
        }
    }
    Ok(())
}

fn check_run_answer(run: &StoredRun, uuid: &str, project: &str) -> Result<(), String> {
    if run.doc.uuid != uuid {
        return Err(format!("came back with UUID {:?}", run.doc.uuid));
    }
    if run.doc.project != project {
        return Err(format!(
            "came back with project {:?}, asked {project:?}",
            run.doc.project
        ));
    }
    let count = run.doc.iterations.len();
    if let Some(best) = run.best_iteration
        && best >= count
    {
        return Err(format!(
            "came back with best iteration {best} for {count} iterations"
        ));
    }
    Ok(())
}

fn check_elsewhere_answer(
    runs: &[(String, String)],
    prefix: &str,
    project: &str,
) -> Result<(), &'static str> {
    let prefix = prefix.to_ascii_lowercase();
    for (uuid, owner) in runs {
        if !store::valid_uuid(uuid) {
            return Err("returned an invalid run UUID");
        }
        if !uuid.starts_with(prefix.as_str()) {
            return Err("returned a run outside the requested UUID prefix");
        }
        if owner.is_empty() || owner.as_str() == project {
            return Err("returned a run without a different project name");
        }
    }
    Ok(())
}

impl BenchReader {
    /// Open the bench store for `project`: the results server `server`
    /// names when there is one, which is never probed here (a first query
    /// that cannot be answered fails the command), else the local file.
    /// `None` when there is no local store: no file, or no data home to name
    /// one in. A store that exists but cannot be read (a newer schema, a
    /// foreign file) is an error.
    pub(crate) fn open(
        project: &str,
        server: Option<&crate::config::ResultsServer>,
    ) -> Result<Option<Self>, DevError> {
        if let Some(server) = server {
            return Ok(Some(Self::remote(
                super::remote::Client::new(server)?,
                project,
            )));
        }
        let Ok(path) = super::evidence::store_path() else {
            return Ok(None);
        };
        Self::at(&path, project)
    }

    /// [`Self::open`] on the local store at `path`.
    pub(crate) fn at(path: &std::path::Path, project: &str) -> Result<Option<Self>, DevError> {
        let store = store::Store::open_read_only(path).map_err(|e| named(path, &e))?;
        Ok(store.map(|store| Self {
            backend: Backend::Local {
                store,
                path: path.to_owned(),
            },
            project: project.to_owned(),
        }))
    }

    /// [`Self::open`] through `client`.
    pub(crate) fn remote(client: super::remote::Client, project: &str) -> Self {
        Self {
            backend: Backend::Remote(client),
            project: project.to_owned(),
        }
    }

    /// Whether the project has any bench run, whatever its outcome.
    pub(crate) fn has_runs(&self) -> Result<bool, DevError> {
        match &self.backend {
            Backend::Local { store, path } => {
                store.has_runs(&self.project).map_err(|e| named(path, &e))
            }
            Backend::Remote(client) => {
                match client.request(&wire::Request::HasRuns {
                    project: self.project.clone(),
                })? {
                    wire::Answer::HasRuns(has) => Ok(has),
                    other => Err(mismatched(client, "has_runs", &other)),
                }
            }
        }
    }

    /// Select at the first answer's revision and verify its marks, or
    /// start a new read at the current revision.
    fn select_at(
        &self,
        filter: &RunFilter,
        pin: Option<&store::Selection>,
    ) -> Result<store::Selection, DevError> {
        let at = pin.map(|first| first.revision);
        match &self.backend {
            Backend::Local { store, path } => store.select(filter, at).map_err(|e| named(path, &e)),
            Backend::Remote(client) => {
                match client.request(&wire::Request::Select {
                    filter: filter.clone(),
                    at,
                })? {
                    wire::Answer::Selected(selection) => {
                        if let Some(prefix) = &filter.uuid_prefix {
                            let needle = prefix.to_ascii_lowercase();
                            if let Some(uuid) = selection
                                .uuids
                                .iter()
                                .find(|uuid| !uuid.starts_with(needle.as_str()))
                            {
                                return Err(DevError::Database(format!(
                                    "results server {}: select returned UUID {uuid:?} outside requested prefix {prefix:?}",
                                    client.shown()
                                )));
                            }
                        }
                        if let Some(first) = pin {
                            check_snapshot(first, &selection).map_err(|why| {
                                DevError::Database(format!(
                                    "results server {}: {why}",
                                    client.shown()
                                ))
                            })?;
                        }
                        Ok(selection)
                    }
                    other => Err(mismatched(client, "select", &other)),
                }
            }
        }
    }

    /// Every run of the project, hidden or not, newest first.
    fn every(&self, pin: Option<&store::Selection>) -> Result<store::Selection, DevError> {
        let all = RunFilter {
            project: self.project.clone(),
            hidden: true,
            ..RunFilter::default()
        };
        let every = self.select_at(&all, pin)?;
        if matches!(self.backend, Backend::Remote(_))
            && let Some(uuid) = every.uuids.iter().find(|uuid| !store::valid_uuid(uuid))
        {
            return Err(DevError::Database(format!(
                "{}: select returned an invalid run UUID {uuid:?}",
                self.shown()
            )));
        }
        Ok(every)
    }

    /// What a view at `pin` shortens its runs' ids among. The view has its
    /// answer already, so a read that fails here only leaves its ids whole.
    fn ids_at(&self, pin: &store::Selection) -> RunIds {
        self.every(Some(pin))
            .map(|every| RunIds::new(&self.project, &every.uuids))
            .unwrap_or_default()
    }

    /// The runs at `pin` of the invocations whose id starts with `prefix`.
    fn invocation_runs(
        &self,
        prefix: &str,
        pin: Option<&store::Selection>,
    ) -> Result<store::Selection, DevError> {
        self.select_at(
            &RunFilter {
                project: self.project.clone(),
                invocation_prefix: Some(prefix.to_owned()),
                hidden: true,
                ..RunFilter::default()
            },
            pin,
        )
    }

    /// The short form at `pin` of invocation `id`, whose runs are `runs`.
    /// `None` when a read fails.
    fn short_invocation(
        &self,
        id: &str,
        runs: &[String],
        pin: &store::Selection,
    ) -> Option<String> {
        short_invocation(id, runs, |prefix| {
            Some(self.invocation_runs(prefix, Some(pin)).ok()?.uuids)
        })
    }

    /// One run whole, checked before rendering evidence.
    fn run(&self, uuid: &str) -> Result<Option<StoredRun>, DevError> {
        match &self.backend {
            Backend::Local { store, path } => store.run(uuid).map_err(|e| named(path, &e)),
            Backend::Remote(client) => {
                match client.request(&wire::Request::Run {
                    uuid: uuid.to_owned(),
                })? {
                    wire::Answer::Run(run) => {
                        if let Some(run) = &run {
                            check_run_answer(run, uuid, &self.project).map_err(|why| {
                                DevError::Database(format!(
                                    "results server {}: run {uuid} {why}",
                                    client.shown()
                                ))
                            })?;
                        }
                        Ok(run.map(|run| *run))
                    }
                    other => Err(mismatched(client, "run", &other)),
                }
            }
        }
    }

    /// The summary of every run in `uuids`, handed to `each` in that order as
    /// the answers arrive. A stored run never changes, so nothing pins one
    /// answer to the next.
    fn summaries(
        &self,
        uuids: &[String],
        metric: Option<&str>,
        mut each: impl FnMut(RunSummary),
    ) -> Result<(), DevError> {
        let mut rest = uuids;
        while let Some(next) = rest.first() {
            let asked = &rest[..rest.len().min(store::SUMMARY_RUNS)];
            let runs = match &self.backend {
                Backend::Local { store, path } => store
                    .summaries(asked, metric)
                    .map_err(|e| named(path, &e))?,
                Backend::Remote(client) => {
                    match client.request(&wire::Request::Summaries {
                        uuids: asked.to_vec(),
                        metric: metric.map(str::to_owned),
                    })? {
                        wire::Answer::Summaries(runs) => runs,
                        other => return Err(mismatched(client, "summaries", &other)),
                    }
                }
            };
            check_summaries(&runs, asked, &self.project, metric.is_some())
                .map_err(|why| DevError::Database(format!("{}: {why}", self.shown())))?;
            if runs.is_empty() {
                return Err(self.vanished(next));
            }
            rest = &rest[runs.len()..];
            runs.into_iter().for_each(&mut each);
        }
        Ok(())
    }

    /// The plan a scheduled summary refers to, held to what publication held
    /// it to.
    fn plan(&self, id: i64) -> Result<store::Plan, DevError> {
        let plan = match &self.backend {
            Backend::Local { store, path } => store.plan(id).map_err(|e| named(path, &e))?,
            Backend::Remote(client) => match client.request(&wire::Request::Plan { id })? {
                wire::Answer::Plan(plan) => plan,
                other => return Err(mismatched(client, "plan", &other)),
            },
        };
        plan.ok_or_else(|| "not stored".to_owned())
            .and_then(|plan| plan.validate().map(|()| plan))
            .map_err(|why| DevError::Database(format!("{}: plan {id}: {why}", self.shown())))
    }

    /// The plan `runs`, one invocation's, were made on, and the first that
    /// disagrees with it. One plan is read for each reference met, and none
    /// after a disagreement.
    fn plans(&self, runs: &[RunSummary]) -> Result<Option<Plans>, DevError> {
        let mut ids = runs.iter().filter_map(|r| Some(r.scheduled.as_ref()?.plan));
        let Some(first) = ids.next() else {
            return Ok(None);
        };
        let shown = self.plan(first)?;
        let mut equal = BTreeSet::from([first]);
        for id in ids {
            // Two references can still name one plan, so the plans decide.
            if equal.insert(id) && self.plan(id)? != shown {
                return Ok(Some(Plans {
                    shown,
                    other: Some(id),
                }));
            }
        }
        Ok(Some(Plans { shown, other: None }))
    }

    /// Other projects' runs `prefix` names, as `(uuid, project)`.
    pub(crate) fn elsewhere(&self, prefix: &str) -> Result<Vec<(String, String)>, DevError> {
        match &self.backend {
            Backend::Local { store, path } => store
                .elsewhere(&self.project, prefix)
                .map_err(|e| named(path, &e)),
            Backend::Remote(client) => {
                match client.request(&wire::Request::Elsewhere {
                    project: self.project.clone(),
                    prefix: prefix.to_owned(),
                })? {
                    wire::Answer::Elsewhere(runs) => {
                        check_elsewhere_answer(&runs, prefix, &self.project).map_err(|why| {
                            DevError::Database(format!(
                                "results server {}: elsewhere {why}",
                                client.shown()
                            ))
                        })?;
                        Ok(runs)
                    }
                    other => Err(mismatched(client, "elsewhere", &other)),
                }
            }
        }
    }

    /// Where the store is, as an error names it.
    fn shown(&self) -> String {
        match &self.backend {
            Backend::Local { path, .. } => crate::output::path(path).to_string(),
            Backend::Remote(client) => format!("results server {}", client.shown()),
        }
    }

    fn filter(&self, filter: &BenchFilter) -> RunFilter {
        RunFilter {
            project: self.project.clone(),
            commit_prefix: filter.commit.clone(),
            bench: filter.bench.clone(),
            env: filter.env.clone(),
            params: filter.params.clone(),
            grep: filter.grep.clone(),
            grep_v: filter.grep_v.clone(),
            hidden: filter.hidden,
            ..RunFilter::default()
        }
    }

    fn vanished(&self, uuid: &str) -> DevError {
        DevError::Database(format!(
            "{}: bench run {uuid} vanished while reading",
            self.shown()
        ))
    }

    fn whole(&self, uuid: &str) -> Result<StoredRun, DevError> {
        self.run(uuid)?.ok_or_else(|| self.vanished(uuid))
    }

    fn summarized(
        &self,
        uuids: &[String],
        metric: Option<&str>,
    ) -> Result<Vec<RunSummary>, DevError> {
        let mut runs = Vec::with_capacity(uuids.len());
        self.summaries(uuids, metric, |run| runs.push(run))?;
        Ok(runs)
    }

    /// The newest runs the filter selects, at most `filter.limit`.
    pub(crate) fn table(&self, filter: &BenchFilter) -> Result<Listing, DevError> {
        if let Some(commit) = &filter.commit {
            require_prefix(commit, "commit")?;
        }
        let mut selection = self.select_at(&self.filter(filter), None)?;
        let omitted = selection.uuids.len().saturating_sub(filter.limit);
        selection.uuids.truncate(filter.limit);
        let runs = self.summarized(&selection.uuids, None)?;
        Ok(Listing {
            ids: if runs.is_empty() {
                RunIds::default()
            } else {
                self.ids_at(&selection)
            },
            runs,
            marks: selection.marks,
            omitted,
        })
    }

    /// Every run of the `--rounds` invocations whose id starts with `prefix`,
    /// hidden or not and uncapped, read at one revision: a summary needs
    /// every cell to say which are missing. `results`' filters do not apply,
    /// since a filtered cell would read as absent. With `metric`, each
    /// result comes with that `record.kv` entry.
    ///
    /// Each run comes as a summary, which refers to the plan it carries, so
    /// what is read and held grows with the cells and not with the cells
    /// times the plan. The plan itself is read apart.
    pub(crate) fn invocation(
        &self,
        prefix: &str,
        metric: Option<&str>,
    ) -> Result<Invocations, DevError> {
        require_prefix(prefix, "invocation")?;
        let selection = self.invocation_runs(prefix, None)?;
        let runs = self.summarized(&selection.uuids, metric)?;
        check_invocation(prefix, &runs)
            .map_err(|why| DevError::Database(format!("{}: {why}", self.shown())))?;
        let id = |run: &RunSummary| run.scheduled.as_ref().map(|s| s.invocation.clone());
        let one = runs.windows(2).all(|pair| id(&pair[0]) == id(&pair[1]));
        let plans = if one { self.plans(&runs)? } else { None };
        let (mut ids, mut shown) = (RunIds::default(), None);
        if one && let Some(id) = runs.first().and_then(id) {
            ids = self.ids_at(&selection);
            shown = self.short_invocation(&id, &selection.uuids, &selection);
        }
        Ok(Invocations {
            plans,
            runs,
            ids,
            shown,
            marks: selection.marks,
            metric: metric.map(str::to_owned),
        })
    }

    /// The runs whose uuid starts with `prefix`, filtered and capped.
    pub(crate) fn lookup(&self, prefix: &str, filter: &BenchFilter) -> Result<Lookup, DevError> {
        require_prefix(prefix, "uuid")?;
        // A uuid names a run whatever marks hide it. The filtered selection
        // is pinned to the candidates' revision, so a run published between
        // the two is in neither.
        let every = self.every(None)?;
        let candidates = starting(&every.uuids, prefix).count();
        let mut uuids = self
            .select_at(
                &RunFilter {
                    uuid_prefix: Some(prefix.to_owned()),
                    hidden: true,
                    ..self.filter(filter)
                },
                Some(&every),
            )?
            .uuids;
        let omitted = uuids.len().saturating_sub(filter.limit);
        uuids.truncate(filter.limit);
        let elsewhere = if candidates == 0 {
            self.elsewhere(prefix)?
        } else {
            Vec::new()
        };
        let found = match uuids.as_slice() {
            [uuid] if candidates == 1 => Found::One(Box::new(self.whole(uuid)?)),
            _ => Found::Listed(self.summarized(&uuids, None)?),
        };
        Ok(Lookup {
            found,
            omitted,
            candidates,
            elsewhere,
            ids: RunIds::new(&self.project, &every.uuids),
            marks: every.marks,
        })
    }

    /// Every run of the project whose uuid starts with `prefix`, hidden or
    /// not, in the store's order: the identity a uuid prefix names, read
    /// from the selection alone, no run loaded.
    pub(crate) fn named_by(&self, prefix: &str) -> Result<Named, DevError> {
        require_prefix(prefix, "uuid")?;
        let every = self.every(None)?.uuids;
        Ok(Named {
            uuids: starting(&every, prefix).cloned().collect(),
            ids: RunIds::new(&self.project, &every),
        })
    }

    /// What `prefix` names among the project's runs, for a command that reads
    /// one run's evidence (`brokkr sidecar`): the run with its children when
    /// it names exactly one, the candidates when several, and otherwise the
    /// other projects' runs it names. Only one run is ever read whole.
    pub(crate) fn resolve(&self, prefix: &str) -> Result<Resolved, DevError> {
        let Named { mut uuids, ids } = self.named_by(prefix)?;
        match uuids.len() {
            0 => Ok(Resolved::Missing {
                elsewhere: self.elsewhere(prefix)?,
            }),
            1 => Ok(Resolved::One(Box::new(self.whole(&uuids.remove(0))?), ids)),
            _ => Ok(Resolved::Ambiguous(uuids)),
        }
    }

    /// Each side of a comparison: the completed runs of a clean tree whose
    /// commit starts with that side's prefix and pass the filters, newest
    /// first per key. Only displayed keys load comparison evidence.
    pub(crate) fn compare_sides(
        &self,
        commit_a: &str,
        commit_b: &str,
        filter: &BenchFilter,
    ) -> Result<Comparison, DevError> {
        require_prefix(commit_a, "commit")?;
        require_prefix(commit_b, "commit")?;
        // The second side is pinned to the first's revision, so both see one
        // history of runs and marks.
        let side = |commit: &str, pin: Option<&store::Selection>| {
            self.select_at(
                &RunFilter {
                    commit_prefix: Some(commit.to_owned()),
                    with_result: true,
                    clean: true,
                    ..self.filter(filter)
                },
                pin,
            )
        };
        let first = side(commit_a, None)?;
        let second = side(commit_b, Some(&first))?;
        let pin = store::Selection {
            uuids: Vec::new(),
            revision: first.revision,
            marks: first.marks.clone(),
        };
        let mut comparison = selection::select(self, first, second.uuids, filter.limit)?;
        if !comparison.rows.is_empty() {
            comparison.ids = self.ids_at(&pin);
            selection::shorten_invocations(self, &pin, &mut comparison.rows);
        }
        Ok(comparison)
    }
}

/// The uuids that start with `prefix`, ASCII case ignored, as the store's own
/// prefix filter matches them.
fn starting<'u>(uuids: &'u [String], prefix: &str) -> impl Iterator<Item = &'u String> {
    let needle = prefix.to_ascii_lowercase();
    uuids
        .iter()
        .filter(move |uuid| uuid.starts_with(needle.as_str()))
}

/// Why `marks` hide a run, each mark with what it came from: `retired` and
/// `invalidated`, in that order, empty for a visible run.
fn hidden_by<'m>(
    marks: &'m store::MarkView,
    uuid: &str,
    bench: &str,
) -> Vec<(&'static str, &'m store::MarkOrigin)> {
    let mut by = Vec::new();
    if let Some(origin) = marks.retired(bench) {
        by.push(("retired", origin));
    }
    if let Some(origin) = marks.invalidated(uuid) {
        by.push(("invalidated", origin));
    }
    by
}

/// A run's stored bench name when a rename makes it differ from the name the
/// run lists, filters, pairs and compares under, the end of its rename chain
/// (`MarkView::name`). The stored name is evidence (its config table is
/// `config.bench.STORED`), so every view that shows the resolved name
/// discloses it.
fn stored_as<'r>(marks: &store::MarkView, bench: &'r str) -> Option<&'r str> {
    (marks.name(bench) != bench).then_some(bench)
}

fn display_bench(marks: &store::MarkView, bench: &str) -> String {
    match stored_as(marks, bench) {
        Some(stored) => format!("{} (as {stored})", marks.name(bench)),
        None => bench.to_owned(),
    }
}

/// A hiding mark as the single view and `--compare` word it: `retired at
/// TIME on HOST: REASON (mark 8HEX)`.
fn hidden_detail(kind: &str, origin: &store::MarkOrigin) -> String {
    format!(
        "{kind} at {} on {}: {} (mark {})",
        timestamp(origin.at_unix_ms),
        origin.hostname,
        origin.reason,
        crate::uuid::short_uuid(&origin.uuid)
    )
}

/// Keep param keys and captured environment names and values on one line.
/// Escape backslashes too so a literal escape stays distinct.
fn one_line(text: &str) -> String {
    let mut shown = String::new();
    for ch in text.chars() {
        if ch.is_control() || ch == '\\' {
            shown.extend(ch.escape_debug());
        } else {
            shown.push(ch);
        }
    }
    shown
}

/// A param's value as the table lists it and the summary prints it: its keys
/// joined by `,` in bound order.
pub(crate) fn param_value(param: &store::BoundParam) -> String {
    param
        .values
        .iter()
        .map(|v| one_line(&v.key))
        .collect::<Vec<_>>()
        .join(",")
}

/// Every bound param as `NAME=VALUE`, by name.
fn params_summary(params: &BTreeMap<String, store::BoundParam>) -> String {
    params
        .iter()
        .map(|(name, param)| format!("{name}={}", param_value(param)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A verdict as every view shows it: nil, or the string quoted, so `""`
/// stays visible and distinct from nil.
fn verdict(verdict: Option<&String>) -> String {
    verdict.map_or_else(|| "nil".to_owned(), |v| format!("{v:?}"))
}

/// The result's verdict: `None` for a run without a result, `Some(None)` for
/// a nil one.
fn result_verdict(run: &StoredRun) -> Option<Option<&String>> {
    let best = run.doc.iterations.get(run.best_iteration?)?;
    match &best.outcome {
        store::IterationOutcome::Completed { verdict } => Some(verdict.as_ref()),
        _ => None,
    }
}

fn result_record(run: &StoredRun) -> Option<&serde_json::Map<String, serde_json::Value>> {
    run.doc.iterations.get(run.best_iteration?)?.record.as_ref()
}

/// The result's wall in microseconds: the measured child's when the run
/// marked one, else the block's.
fn result_wall(run: &StoredRun) -> Option<i64> {
    run.doc
        .iterations
        .get(run.best_iteration?)?
        .result_wall_us()
}

/// Microseconds as milliseconds with three decimals, the precision every
/// `results` view prints a measured wall at.
fn ms(us: i64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let ms = us as f64 / 1000.0;
    format!("{ms:.3} ms")
}

/// The one reading of the placeholders stored with the typed history's
/// one-time import, made only at presentation time. The stored identities
/// still participate in selection, pairing and publication replay.
struct BuildEvidence<'a> {
    commit_resolved: bool,
    artifact: Option<&'a str>,
    synthetic: bool,
}

/// Whether a run's commit is one a repository resolved, from what its first
/// iteration to say so `recorded`.
fn commit_resolved(brokkr_version: &str, commit: &str, recorded: Option<bool>) -> bool {
    // A capture imported without iterations says nothing of its commit, so
    // only the padding itself tells.
    !store::imported(brokkr_version) || recorded.unwrap_or_else(|| !commit.ends_with("00000000"))
}

fn build_evidence(doc: &store::RunDocument) -> BuildEvidence<'_> {
    let artifact = doc.build.artifact.as_deref();
    let imported = store::imported(&doc.brokkr_version);
    let recorded = doc.iterations.iter().find_map(|iteration| {
        iteration
            .record
            .as_ref()?
            .get("legacy")?
            .get("commit_resolved")?
            .as_bool()
    });
    let commit_resolved = commit_resolved(&doc.brokkr_version, &doc.commit, recorded);
    let synthetic = imported
        && artifact.is_some_and(|digest| {
            let hash = xxhash_rust::xxh3::xxh3_128(format!("legacy:{}", doc.uuid).as_bytes());
            digest == format!("{hash:032x}")
        });
    BuildEvidence {
        commit_resolved,
        artifact: artifact.filter(|_| !synthetic),
        synthetic,
    }
}

/// A commit as the views show it: nine hex digits, `-dirty` for a run of a
/// dirty tree. An imported run whose commit never resolved shows the digits
/// its row had, without the stored zero padding, and says so: a prefix that
/// selects the run is then visible in it.
pub(crate) fn short_commit(run: &StoredRun) -> String {
    let resolved = build_evidence(&run.doc).commit_resolved;
    commit_text(&run.doc.commit, run.doc.dirty, resolved)
}

/// [`short_commit`] of a summary.
fn summary_commit(run: &RunSummary) -> String {
    let resolved = commit_resolved(&run.brokkr_version, &run.commit, run.commit_resolved);
    commit_text(&run.commit, run.dirty, resolved)
}

fn commit_text(commit: &str, dirty: bool, resolved: bool) -> String {
    let digits = if resolved {
        commit
    } else {
        // This can also drop a recorded zero. What is left still names a
        // prefix of both the row's commit and the stored key.
        commit.trim_end_matches('0')
    };
    let dirty = if dirty { "-dirty" } else { "" };
    if digits.is_empty() {
        return format!("unresolved{dirty}");
    }
    // Stored rows and remote replies can reach the renderer without ID validation.
    let short: String = digits.chars().take(SHORT_HASH_LEN).collect();
    let mark = if resolved { "" } else { " (unresolved)" };
    format!("{short}{dirty}{mark}")
}

/// A run's start as `YYYY-MM-DD HH:MM:SS` UTC.
pub(crate) fn timestamp(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1000);
    let rem = secs.rem_euclid(86_400);
    match crate::civil_date::CivilDate::from_unix_timestamp(secs) {
        Some(date) => format!(
            "{} {:02}:{:02}:{:02}",
            date.iso(),
            rem / 3600,
            rem % 3600 / 60,
            rem % 60
        ),
        None => format!("{unix_ms} ms since the epoch"),
    }
}

const MAX_HOTPATH_FALLBACK_BYTES: usize = 2048;

/// Render `record.hotpath` with the hotpath printer. When it holds no
/// recognizable report, return the compact JSON if it fits the display limit.
fn hotpath_report(
    record: &serde_json::Map<String, serde_json::Value>,
    top: usize,
) -> Option<Result<String, String>> {
    let value = record.get("hotpath")?;
    Some(
        crate::hotpath::hotpath_data_from_json(value)
            .and_then(|data| crate::hotpath_fmt::format_hotpath_report(&data, top))
            .ok_or_else(|| {
                let mut json = [0; MAX_HOTPATH_FALLBACK_BYTES];
                let mut remaining = json.as_mut_slice();
                // A slice writer makes serialization stop at the limit.
                if serde_json::to_writer(&mut remaining, value).is_err() {
                    return format!("<JSON exceeds {MAX_HOTPATH_FALLBACK_BYTES} bytes>");
                }
                let len = MAX_HOTPATH_FALLBACK_BYTES - remaining.len();
                String::from_utf8_lossy(&json[..len]).into_owned()
            }),
    )
}

// Visible to the rest of the crate: the remote client tests and `brokkr
// sidecar`'s read runs built by its fixtures.
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[test]
fn elsewhere_answer_checks_run_identity_and_project() {
    let uuid = "ab".repeat(16);
    let check = |uuid: &str, project: &str| {
        check_elsewhere_answer(&[(uuid.to_owned(), project.to_owned())], "AB", "local")
    };

    assert!(check(&uuid, "other project").is_ok());
    assert!(check_elsewhere_answer(&[], "AB", "local").is_ok());
    assert_eq!(
        check("ab-invalid", "other"),
        Err("returned an invalid run UUID"),
    );
    assert_eq!(
        check(&"cd".repeat(16), "other"),
        Err("returned a run outside the requested UUID prefix"),
    );
    for project in ["local", ""] {
        assert_eq!(
            check(&uuid, project),
            Err("returned a run without a different project name"),
        );
    }
}
