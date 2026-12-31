//! Obligations and the closures they hold: what a plan replaces, and what the
//! config no longer asks for.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use brokkr_build_plan::{
    Mode, Names, Operation, Outcome, Plan, Request, TargetKind, Targets, Unit,
};
use rusqlite::{Connection, params};

use crate::attempt::Row;
use crate::records::{self, Ids, write};
use crate::{Error, Store, files};

/// What a checkout's config and workspace have now.
#[derive(Debug, Clone, Default)]
pub struct Census {
    /// The names of the configured sweeps, as in [`Sweep::Configured`].
    ///
    /// [`Sweep::Configured`]: crate::Sweep::Configured
    pub sweeps: BTreeSet<String>,
    /// Every cargo target of the workspace's members, or `None` if they aren't
    /// known.
    pub targets: Option<BTreeSet<CensusTarget>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CensusTarget {
    pub package: String,
    pub kind: &'static str,
    pub name: String,
}

impl CensusTarget {
    pub fn new(package: impl Into<String>, kind: TargetKind, name: impl Into<String>) -> Self {
        Self {
            package: package.into(),
            kind: kind_name(kind),
            name: name.into(),
        }
    }
}

impl Store {
    /// Drop the obligations whose sweep, package or target is gone from
    /// `checkout`, and those of checkouts that no longer exist. Returns how
    /// many went. The next collection takes what only they held.
    pub fn reconcile(&self, checkout: &Path, census: &Census) -> Result<usize, Error> {
        let db = self.db();
        let gone = write(&db, |conn| {
            let mut gone = Vec::new();
            let mut missing: HashMap<String, bool> = HashMap::new();
            let mut statement = conn.prepare_cached(
                "SELECT rowid, checkout, adhoc, sweep, package, kind, target FROM obligations",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let owner: String = row.get(1)?;
                if Path::new(&owner) != checkout {
                    let missing = match missing.get(&owner) {
                        Some(&missing) => missing,
                        None => {
                            let is = !files::exists(Path::new(&owner))?;
                            missing.insert(owner, is);
                            is
                        }
                    };
                    if missing {
                        gone.push(id);
                    }
                    continue;
                }
                let configured = row.get::<_, String>(2)?.is_empty();
                let retired = configured && !census.sweeps.contains(&row.get::<_, String>(3)?);
                let (package, kind, target): (String, String, String) =
                    (row.get(4)?, row.get(5)?, row.get(6)?);
                let absent = census.targets.as_ref().is_some_and(|targets| {
                    !targets
                        .iter()
                        .any(|t| t.package == package && t.kind == kind && t.name == target)
                });
                if retired || absent {
                    gone.push(id);
                }
            }
            drop(rows);
            for id in &gone {
                conn.prepare_cached("DELETE FROM obligations WHERE rowid = ?1")?
                    .execute([id])?;
            }
            Ok(gone.len())
        })?;
        if gone > 0 {
            self.mark_stale();
        }
        Ok(gone)
    }
}

/// One planned build, ready to be recorded.
pub struct Settle<'a> {
    pub target: &'a Path,
    pub row: &'a Row,
    pub request: &'a Request,
    pub plan: &'a Plan,
    /// `None` if the build was killed.
    pub outcome: Option<&'a Outcome>,
}

/// A root as an obligation names it: package, kind, target, mode, platform.
type RootKey = [String; 5];

impl Settle<'_> {
    /// Record the plan's directories and give its roots their closures.
    /// Whether any obligation let go of a closure it had, or the build may
    /// have left something no closure has.
    pub fn apply(&self, conn: &Connection) -> Result<bool, Error> {
        let paths = self
            .plan
            .units
            .iter()
            .map(|unit| relative(self.target, &unit.dir))
            .collect::<Result<Vec<_>, _>>()?;
        if self.outcome.is_none() {
            self.clear_unfinished()?;
        }
        let ids = self.record(conn, &paths)?;
        let before = self.held(conn)?;
        let definition = self.definition()?;
        self.retire(conn, &definition)?;
        let targets = digest(&self.request.targets)?;
        let now = now();
        for (key, root) in self.roots(&ids) {
            let closure = records::closure(conn, &root)?;
            let obligation = self.oblige(conn, &key, &definition, closure, now)?;
            conn.prepare_cached(
                "INSERT OR IGNORE INTO selections (obligation, targets) VALUES (?1, ?2)",
            )?
            .execute(params![obligation, targets])?;
        }
        conn.execute(
            "DELETE FROM obligations WHERE id NOT IN (SELECT obligation FROM selections)",
            [],
        )?;
        Ok(before != self.held(conn)?)
    }

    /// The closures held for this checkout.
    fn held(&self, conn: &Connection) -> Result<BTreeSet<i64>, Error> {
        let mut statement =
            conn.prepare_cached("SELECT closure FROM obligations WHERE checkout = ?1")?;
        let rows = statement.query_map([&self.row.checkout], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Give each unit's directory an ID, in the order of the plan's units, and
    /// measure those that changed.
    fn record(&self, conn: &Connection, paths: &[String]) -> Result<Vec<i64>, Error> {
        let mut known: HashMap<String, (i64, bool)> = records::directories(conn)?
            .into_iter()
            .map(|dir| (dir.path, (dir.id, dir.bytes.is_some())))
            .collect();
        let compiled: Option<HashSet<u64>> = self
            .outcome
            .map(|outcome| outcome.compiled.iter().map(|done| done.unit).collect());
        let mut ids = Vec::with_capacity(paths.len());
        for (unit, path) in self.plan.units.iter().zip(paths) {
            let (id, measured) = match known.get(path) {
                Some(&known) => known,
                None => (insert(conn, unit, path)?, false),
            };
            // Units that share a directory find it measured.
            known.insert(path.clone(), (id, true));
            ids.push(id);
            self.record_outside(conn, unit, id)?;
            // The outcome lists what rustc and Clippy did. A build script's
            // run or documentation is taken to be new when anything is.
            let fresh = compiled.as_ref().is_some_and(|compiled| {
                !compiled.contains(&unit.index) && (listed(unit.mode) || compiled.is_empty())
            });
            if !(measured && fresh) {
                records::measured(conn, id, files::measure(&self.target.join(path)))?;
            }
        }
        Ok(ids)
    }

    fn record_outside(&self, conn: &Connection, unit: &Unit, id: i64) -> Result<(), Error> {
        let mut insert = conn.prepare_cached(
            "INSERT OR IGNORE INTO outside (directory, path, source) VALUES (?1, ?2, ?3)",
        )?;
        for output in &unit.outputs {
            if let Some(uplifted) = &output.uplifted {
                insert.execute(params![
                    id,
                    relative(self.target, uplifted)?,
                    relative(self.target, &output.path)?
                ])?;
            } else if !output.path.starts_with(&unit.dir)
                && matches!(unit.mode, Mode::Doc)
                && let Some(parent) = output.path.parent()
            {
                insert.execute(params![id, relative(self.target, parent)?, None::<String>])?;
            }
        }
        Ok(())
    }

    /// Drop the obligations of an old definition, and take back what this
    /// selection of targets asked for before in the packages it was built for.
    /// The plan asks again for the roots that still exist.
    fn retire(&self, conn: &Connection, definition: &str) -> Result<(), Error> {
        let row = self.row;
        let operation = operation(&self.request.operation);
        if !row.adhoc.is_empty() {
            conn.execute(
                "DELETE FROM obligations WHERE checkout = ?1 AND adhoc = ?2 AND session <> ?3",
                params![row.checkout, row.adhoc, row.session],
            )?;
        }
        conn.execute(
            "DELETE FROM obligations WHERE checkout = ?1 AND adhoc = ?2 AND sweep = ?3
             AND part = ?4 AND operation = ?5 AND definition <> ?6",
            params![
                row.checkout,
                row.adhoc,
                row.sweep,
                row.part,
                operation,
                definition
            ],
        )?;
        let mut take_back = conn.prepare_cached(
            "DELETE FROM selections WHERE targets = ?6 AND obligation IN (
                 SELECT id FROM obligations WHERE checkout = ?1 AND adhoc = ?2 AND sweep = ?3
                 AND part = ?4 AND operation = ?5 AND (?7 IS NULL OR package = ?7))",
        )?;
        let targets = digest(&self.request.targets)?;
        // `None` is every package. The plan has all of the domain's roots then.
        let whole = self.request.select.is_empty() || self.plan.widened;
        let packages: Vec<Option<&str>> = if whole {
            vec![None]
        } else {
            self.request
                .select
                .iter()
                .filter(|select| select.target.is_none())
                .map(|select| Some(select.package.as_str()))
                .collect()
        };
        for package in packages {
            take_back.execute(params![
                row.checkout,
                row.adhoc,
                row.sweep,
                row.part,
                operation,
                targets,
                package
            ])?;
        }
        Ok(())
    }

    /// The plan's roots with the directories each needs. Roots that an
    /// obligation can't tell apart share one closure.
    fn roots(&self, ids: &[i64]) -> BTreeMap<RootKey, Ids> {
        let units = &self.plan.units;
        let at: HashMap<u64, usize> = units
            .iter()
            .enumerate()
            .map(|(position, unit)| (unit.index, position))
            .collect();
        let mut out: BTreeMap<RootKey, Ids> = BTreeMap::new();
        for root in &self.plan.roots {
            let Some(&root) = at.get(root) else { continue };
            let mut seen = vec![false; units.len()];
            seen[root] = true;
            let mut todo = vec![root];
            let closure = out.entry(root_key(&units[root])).or_default();
            while let Some(position) = todo.pop() {
                closure.insert(ids[position]);
                for dep in &units[position].deps {
                    if let Some(&dep) = at.get(&dep.unit)
                        && !std::mem::replace(&mut seen[dep], true)
                    {
                        todo.push(dep);
                    }
                }
            }
        }
        out
    }

    /// Give a root its closure, whichever selections have asked for it: they
    /// all build the same units.
    fn oblige(
        &self,
        conn: &Connection,
        [package, kind, target, mode, platform]: &RootKey,
        definition: &str,
        closure: i64,
        now: i64,
    ) -> Result<i64, Error> {
        let row = self.row;
        Ok(conn
            .prepare_cached(
                "INSERT INTO obligations (checkout, adhoc, sweep, part, operation, dev,
             package, kind, target, mode, platform, definition, session, closure, used)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT DO UPDATE SET definition = excluded.definition,
             session = excluded.session, closure = excluded.closure, used = excluded.used
             RETURNING id",
            )?
            .query_row(
                params![
                    row.checkout,
                    row.adhoc,
                    row.sweep,
                    row.part,
                    operation(&self.request.operation),
                    dev_dependencies(self.request),
                    package,
                    kind,
                    target,
                    mode,
                    platform,
                    definition,
                    row.session,
                    closure,
                    now,
                ],
                |row| row.get(0),
            )?)
    }

    /// Everything that decides what the build's units are, the compiler too.
    /// The targets aren't in it. They pick roots, and otherwise only decide
    /// what [`dev_dependencies`] says, which obligations are told apart by.
    fn definition(&self) -> Result<String, Error> {
        let request = self.request;
        let mut features = request.domain.features.clone();
        features.sort_unstable();
        features.dedup();
        let mut domain = request.domain.clone();
        domain.features = features;
        if let brokkr_build_plan::Members::Only(names) = &mut domain.members {
            names.sort_unstable();
            names.dedup();
        }
        digest(&(
            domain,
            &request.operation,
            &request.config,
            &request.unstable,
            &self.row.environment,
            &self.plan.cargo,
            &self.plan.rustc,
        ))
    }

    /// Clear the directories of units a killed build didn't finish. A killed
    /// compiler leaves files under names no later one uses again. Incremental
    /// state stays, since rustc cleans that up itself.
    fn clear_unfinished(&self) -> Result<(), Error> {
        for unit in &self.plan.units {
            if unit.shared_dir || finished(&unit.dir)? {
                continue;
            }
            for entry in files::list(&unit.dir)? {
                if entry.file_name() == files::INCREMENTAL {
                    continue;
                }
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    files::remove_tree(&path)?;
                } else {
                    files::remove_file(&path)?;
                }
            }
        }
        Ok(())
    }
}

/// Whether cargo finished the unit in `dir`. It empties the unit's
/// fingerprint before the work and writes it after, beside a `.json` of the
/// same name.
fn finished(dir: &Path) -> Result<bool, Error> {
    let fingerprints = dir.join("fingerprint");
    for entry in files::list(&fingerprints)? {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
            && std::fs::metadata(path.with_extension("")).is_ok_and(|meta| meta.len() > 0)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn insert(conn: &Connection, unit: &Unit, path: &str) -> Result<i64, Error> {
    conn.prepare_cached("INSERT INTO directories (path, package_id) VALUES (?1, ?2)")?
        .execute([path, &unit.package_id])?;
    Ok(conn.last_insert_rowid())
}

/// Whether an outcome lists the unit when it was built.
fn listed(mode: Mode) -> bool {
    matches!(
        mode,
        Mode::Build | Mode::Test | Mode::Check | Mode::CheckTest
    )
}

fn root_key(unit: &Unit) -> RootKey {
    [
        unit.package.clone(),
        kind_name(unit.kind).to_owned(),
        unit.target.clone(),
        mode_name(unit.mode).to_owned(),
        unit.platform.clone(),
    ]
}

/// `path` below the store's cargo target directory.
pub fn relative(target: &Path, path: &Path) -> Result<String, Error> {
    path.strip_prefix(target)
        .ok()
        .filter(|path| {
            path.components()
                .all(|part| matches!(part, Component::Normal(_)))
        })
        .and_then(Path::to_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::Refused(format!(
                "the build plan has {}, which is not in {}",
                brokkr_paths::path(path),
                brokkr_paths::path(target)
            ))
        })
}

pub fn environment(variables: &[(String, String)]) -> Result<String, Error> {
    let sorted: BTreeSet<_> = variables.iter().collect();
    digest(&sorted)
}

fn digest(value: &impl serde::Serialize) -> Result<String, Error> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| Error::Refused(format!("cannot encode a build's definition: {e}")))?;
    Ok(format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes)))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Whether cargo lets dev-dependencies take part in resolving features, as its
/// `CompileFilter::need_dev_deps` has it. A sweep may need builds of both kinds.
fn dev_dependencies(request: &Request) -> bool {
    let any = |names: &Names| *names != Names::Only(Vec::new());
    match &request.operation {
        Operation::Test | Operation::Doctest => true,
        Operation::Build | Operation::Check | Operation::Clippy { .. } | Operation::Doc { .. } => {
            match &request.targets {
                Targets::Default => false,
                Targets::All => true,
                Targets::Only {
                    examples,
                    tests,
                    benches,
                    ..
                } => any(examples) || any(tests) || any(benches),
            }
        }
    }
}

fn operation(operation: &Operation) -> &'static str {
    match operation {
        Operation::Build => "build",
        Operation::Test => "test",
        Operation::Check => "check",
        Operation::Clippy { .. } => "clippy",
        Operation::Doc { .. } => "doc",
        Operation::Doctest => "doctest",
    }
}

fn kind_name(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Lib => "lib",
        TargetKind::Bin => "bin",
        TargetKind::Example => "example",
        TargetKind::Test => "test",
        TargetKind::Bench => "bench",
        TargetKind::BuildScript => "build-script",
    }
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Build => "build",
        Mode::Test => "test",
        Mode::Check => "check",
        Mode::CheckTest => "check-test",
        Mode::Doc => "doc",
        Mode::Doctest => "doctest",
        Mode::DocScrape => "doc-scrape",
        Mode::RunBuildScript => "run-build-script",
    }
}
