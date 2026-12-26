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
//! uuid prefix. A remote run answer must match the requested identity and child
//! loading, with an in-bounds result index. An elsewhere answer must name
//! matching runs of other projects.
//! [`BenchReader::resolve`] is `brokkr sidecar`'s lookup, one run read whole.

mod annotations;
mod compare;
mod config_diff;
pub(crate) use config_diff::CONFIG_DIFF_POLICIES;
mod host;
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

use crate::error::DevError;
use crate::request::require_prefix;
use brokkr_bench_store::{self as store, RunFilter, StoredRun, wire};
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
    pub(crate) runs: Vec<StoredRun>,
    pub(crate) marks: store::MarkView,
    /// Matching runs past `--limit`.
    pub(crate) omitted: usize,
}

/// Both sides of a comparison, the second pinned to the first's revision,
/// and the one set of marks both were selected under.
#[derive(Default)]
pub(crate) struct Comparison {
    pub(crate) a: Vec<StoredRun>,
    pub(crate) b: Vec<StoredRun>,
    pub(crate) marks: store::MarkView,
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
    /// The matching runs within `--limit`, newest first; children loaded.
    pub(crate) runs: Vec<StoredRun>,
    /// Matching runs past `--limit`.
    pub(crate) omitted: usize,
    /// Every matching run before the filters, for the candidate count.
    pub(crate) candidates: usize,
    /// Runs of other projects the prefix names, as `(uuid, project)`.
    pub(crate) elsewhere: Vec<(String, String)>,
    /// The marks the runs were selected under, which say which are hidden.
    pub(crate) marks: store::MarkView,
}

/// What a uuid prefix names among the project's runs ([`BenchReader::resolve`]).
pub(crate) enum Resolved {
    /// Exactly one run, its children loaded.
    One(Box<StoredRun>),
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

fn check_invocation(prefix: &str, runs: &[StoredRun]) -> Result<(), String> {
    let needle = prefix.to_ascii_lowercase();
    for run in runs {
        let invocation = run.doc.schedule.as_ref().map(|s| s.invocation.as_str());
        if !invocation.is_some_and(|id| id.starts_with(needle.as_str())) {
            return Err(format!(
                "run {} has invocation {invocation:?} outside requested prefix {prefix:?}",
                run.doc.uuid
            ));
        }
    }
    Ok(())
}

fn check_run_answer(
    run: &StoredRun,
    uuid: &str,
    project: &str,
    children: bool,
) -> Result<(), String> {
    if run.doc.uuid != uuid {
        return Err(format!("came back with UUID {:?}", run.doc.uuid));
    }
    if run.doc.project != project {
        return Err(format!(
            "came back with project {:?}, asked {project:?}",
            run.doc.project
        ));
    }
    if run.children_loaded != children {
        return Err(format!(
            "came back with children_loaded {}, asked {children}",
            run.children_loaded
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

    /// The uuids `filter` selects now.
    fn select(&self, filter: &RunFilter) -> Result<Vec<String>, DevError> {
        Ok(self.select_at(filter, None)?.uuids)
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

    /// One run, children on request, checked before rendering evidence.
    fn run(&self, uuid: &str, children: bool) -> Result<Option<StoredRun>, DevError> {
        match &self.backend {
            Backend::Local { store, path } => {
                store.run(uuid, children).map_err(|e| named(path, &e))
            }
            Backend::Remote(client) => {
                match client.request(&wire::Request::Run {
                    uuid: uuid.to_owned(),
                    children,
                })? {
                    wire::Answer::Run(run) => {
                        if let Some(run) = &run {
                            check_run_answer(run, uuid, &self.project, children).map_err(
                                |why| {
                                    DevError::Database(format!(
                                        "results server {}: run {uuid} {why}",
                                        client.shown()
                                    ))
                                },
                            )?;
                        }
                        Ok(run.map(|run| *run))
                    }
                    other => Err(mismatched(client, "run", &other)),
                }
            }
        }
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

    fn load_one(&self, uuid: &str, children: bool) -> Result<StoredRun, DevError> {
        self.run(uuid, children)?.ok_or_else(|| {
            DevError::Database(format!(
                "{}: bench run {uuid} vanished while reading",
                self.shown()
            ))
        })
    }

    fn load(&self, uuids: &[String], children: bool) -> Result<Vec<StoredRun>, DevError> {
        uuids
            .iter()
            .map(|uuid| self.load_one(uuid, children))
            .collect()
    }

    /// The newest runs the filter selects, at most `filter.limit`.
    pub(crate) fn table(&self, filter: &BenchFilter) -> Result<Listing, DevError> {
        if let Some(commit) = &filter.commit {
            require_prefix(commit, "commit")?;
        }
        let mut selection = self.select_at(&self.filter(filter), None)?;
        let omitted = selection.uuids.len().saturating_sub(filter.limit);
        selection.uuids.truncate(filter.limit);
        let mut runs = self.load(&selection.uuids, false)?;
        for run in &mut runs {
            // The wire's selection has no wall kind, and its summary has
            // no child wall. Fetching children up front would also read full
            // evidence for block-ranked runs that only need their summary.
            if run.best_iteration.is_some() && !run.pairing_class().is_some_and(|(_, child)| !child)
            {
                *run = self.load_one(&run.doc.uuid, true)?;
            }
        }
        Ok(Listing {
            runs,
            marks: selection.marks,
            omitted,
        })
    }

    /// Every run of the `--rounds` invocations whose id starts with `prefix`,
    /// hidden or not and uncapped, read at one revision: a summary needs
    /// every cell to say which are missing. `results`' filters do not apply,
    /// since a filtered cell would read as absent.
    pub(crate) fn invocation(&self, prefix: &str) -> Result<Listing, DevError> {
        require_prefix(prefix, "invocation")?;
        let selection = self.select_at(
            &RunFilter {
                project: self.project.clone(),
                invocation_prefix: Some(prefix.to_owned()),
                hidden: true,
                ..RunFilter::default()
            },
            None,
        )?;
        // With children: a result's wall and its kind (a measured call's or
        // the block's) are read from them.
        let runs = self.load(&selection.uuids, true)?;
        check_invocation(prefix, &runs)
            .map_err(|why| DevError::Database(format!("{}: {why}", self.shown())))?;
        Ok(Listing {
            runs,
            marks: selection.marks,
            omitted: 0,
        })
    }

    /// The runs whose uuid starts with `prefix`, filtered and capped.
    pub(crate) fn lookup(&self, prefix: &str, filter: &BenchFilter) -> Result<Lookup, DevError> {
        require_prefix(prefix, "uuid")?;
        // A uuid names a run whatever marks hide it.
        let unfiltered = RunFilter {
            project: self.project.clone(),
            uuid_prefix: Some(prefix.to_owned()),
            hidden: true,
            ..RunFilter::default()
        };
        // The filtered selection is pinned to the candidates' revision, so a
        // run published between the two is in neither.
        let unfiltered = self.select_at(&unfiltered, None)?;
        let candidates = unfiltered.uuids.len();
        let mut uuids = self
            .select_at(
                &RunFilter {
                    uuid_prefix: Some(prefix.to_owned()),
                    hidden: true,
                    ..self.filter(filter)
                },
                Some(&unfiltered),
            )?
            .uuids;
        let omitted = uuids.len().saturating_sub(filter.limit);
        uuids.truncate(filter.limit);
        let elsewhere = if candidates == 0 {
            self.elsewhere(prefix)?
        } else {
            Vec::new()
        };
        Ok(Lookup {
            runs: self.load(&uuids, true)?,
            omitted,
            candidates,
            elsewhere,
            marks: unfiltered.marks,
        })
    }

    /// Every run of the project whose uuid starts with `prefix`, hidden or
    /// not, in the store's order: the identity a uuid prefix names, read
    /// from the selection alone, no run loaded.
    pub(crate) fn named_by(&self, prefix: &str) -> Result<Vec<String>, DevError> {
        require_prefix(prefix, "uuid")?;
        self.select(&RunFilter {
            project: self.project.clone(),
            uuid_prefix: Some(prefix.to_owned()),
            hidden: true,
            ..RunFilter::default()
        })
    }

    /// What `prefix` names among the project's runs, for a command that reads
    /// one run's evidence (`brokkr sidecar`): the run with its children when
    /// it names exactly one, the candidates when several, and otherwise the
    /// other projects' runs it names. Only one run is ever read whole.
    pub(crate) fn resolve(&self, prefix: &str) -> Result<Resolved, DevError> {
        let mut uuids = self.named_by(prefix)?;
        match uuids.len() {
            0 => Ok(Resolved::Missing {
                elsewhere: self.elsewhere(prefix)?,
            }),
            1 => Ok(Resolved::One(Box::new(
                self.load_one(&uuids.remove(0), true)?,
            ))),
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
        selection::select(self, first, second.uuids, filter.limit)
    }
}

/// Why `marks` hide a run, each mark with what it came from: `retired` and
/// `invalidated`, in that order, empty for a visible run.
fn hidden_by<'m>(
    marks: &'m store::MarkView,
    run: &StoredRun,
) -> Vec<(&'static str, &'m store::MarkOrigin)> {
    let mut by = Vec::new();
    if let Some(origin) = marks.retired(&run.doc.bench) {
        by.push(("retired", origin));
    }
    if let Some(origin) = marks.invalidated(&run.doc.uuid) {
        by.push(("invalidated", origin));
    }
    by
}

/// The name a run lists, filters, pairs and compares under: the end of its
/// stored bench's rename chain in `marks`.
fn bench_name<'m>(marks: &'m store::MarkView, run: &'m StoredRun) -> &'m str {
    marks.name(&run.doc.bench)
}

/// The run's stored bench name when a rename makes it differ from
/// [`bench_name`]: the stored name is evidence (its config table is
/// `config.bench.STORED`), so every view that shows the resolved name
/// discloses it.
fn stored_as<'r>(marks: &store::MarkView, run: &'r StoredRun) -> Option<&'r str> {
    (bench_name(marks, run) != run.doc.bench).then_some(run.doc.bench.as_str())
}

fn display_bench(marks: &store::MarkView, run: &StoredRun) -> String {
    match stored_as(marks, run) {
        Some(stored) => format!("{} (as {stored})", bench_name(marks, run)),
        None => run.doc.bench.clone(),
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

/// A param's value as the table lists it and the summary prints it: its keys
/// joined by `,` in bound order.
pub(crate) fn param_value(param: &store::BoundParam) -> String {
    param
        .values
        .iter()
        .map(|v| v.key.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

/// Every bound param as `NAME=VALUE`, by name.
fn params_summary(run: &StoredRun) -> String {
    run.doc
        .params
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

/// Whether a run was imported from the retired typed history rather than
/// made by a script bench. Not part of the pairing key: a comparison names it,
/// and an older pair it points at always agrees on it.
fn imported(doc: &store::RunDocument) -> bool {
    matches!(
        doc.brokkr_version.as_str(),
        "legacy-import (results.db)" | "legacy-import (sidecar.db)"
    )
}

/// The one reading of the placeholders stored with the typed history's
/// one-time import, made only at presentation time. The stored identities
/// still participate in selection, pairing and publication replay.
struct BuildEvidence<'a> {
    commit_resolved: bool,
    artifact: Option<&'a str>,
    synthetic: bool,
}

fn build_evidence(doc: &store::RunDocument) -> BuildEvidence<'_> {
    let artifact = doc.build.artifact.as_deref();
    let imported = imported(doc);
    let recorded = || {
        doc.iterations.iter().find_map(|iteration| {
            iteration
                .record
                .as_ref()?
                .get("legacy")?
                .get("commit_resolved")?
                .as_bool()
        })
    };
    // A capture imported without iterations says nothing of its commit, so
    // only the padding itself tells.
    let commit_resolved =
        !imported || recorded().unwrap_or_else(|| !doc.commit.ends_with("00000000"));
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
    let digits = if resolved {
        run.doc.commit.as_str()
    } else {
        // This can also drop a recorded zero. What is left still names a
        // prefix of both the row's commit and the stored key.
        run.doc.commit.trim_end_matches('0')
    };
    let dirty = if run.doc.dirty { "-dirty" } else { "" };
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
