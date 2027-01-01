//! Obligations and the closures they hold: what a plan replaces, and what the
//! config no longer asks for.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use brokkr_build_plan::{
    Mode, Names, Operation, Outcome, Plan, Request, TargetKind, Targets, Unit,
};
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::attempt::Row;
use crate::records::{self, Ids, write};
use crate::{Error, Store, files};

/// What a checkout's config and workspace have now.
#[derive(Debug, Clone, Default)]
pub struct Census {
    /// The same directory as Work::config.
    pub config: String,
    /// Every build the config asks for, whichever command makes it. A
    /// configured build that isn't here is dropped.
    pub builds: Vec<ConfiguredBuild>,
    /// Every cargo target of the workspace's members, or `None` if they aren't
    /// known.
    pub targets: Option<BTreeSet<CensusTarget>>,
}

/// One build the config asks for. A build with several selections of targets
/// has an entry for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredBuild {
    /// The name in [`Sweep::Configured`].
    ///
    /// [`Sweep::Configured`]: crate::Sweep::Configured
    pub sweep: String,
    /// As in [`Work::part`](crate::Work::part).
    pub part: Option<String>,
    /// Its arguments don't matter here.
    pub operation: Operation,
    /// The targets the config asks for. A request with others is a narrowing,
    /// such as one test by name. What only narrowings asked for is dropped
    /// when a configured selection is planned whole and doesn't have it.
    /// `None` takes every selection for a configured one, which can only be
    /// dropped by itself.
    pub targets: Option<Targets>,
    /// Members selected by the config before command-line narrowing.
    pub packages: Option<BTreeSet<String>>,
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
    /// Drop the obligations for builds the config no longer asks for, for
    /// targets that are gone from `checkout`, and for checkouts that no longer
    /// exist. Returns how many went. The next collection takes what only they
    /// held.
    pub fn reconcile(&self, checkout: &Path, census: &Census) -> Result<usize, Error> {
        let checkout = checkout.to_str().ok_or_else(|| {
            Error::Refused(format!(
                "{} is not UTF-8, which a build's records need",
                brokkr_paths::path(checkout)
            ))
        })?;
        let db = self.db();
        let gone = write(&db, |conn| {
            let mut configured = HashMap::<_, Vec<_>>::new();
            for build in &census.builds {
                configured
                    .entry((
                        build.sweep.as_str(),
                        build.part.as_deref().unwrap_or_default(),
                        operation(&build.operation),
                    ))
                    .or_default()
                    .push(build);
            }
            configure(conn, checkout, &census.config, &configured)?;
            let gone = drop_absent(conn, checkout, census, &configured)?;
            Ok(gone + drop_checkouts(conn, checkout)?)
        })?;
        if gone > 0 {
            self.mark_stale();
        }
        Ok(gone)
    }
}

type Builds<'a> = HashMap<(&'a str, &'a str, &'a str), Vec<&'a ConfiguredBuild>>;

/// Replace what the records say the config of `checkout` asks for.
fn configure(
    conn: &Connection,
    checkout: &str,
    config: &str,
    builds: &Builds<'_>,
) -> Result<(), Error> {
    conn.execute(
        "DELETE FROM configured WHERE checkout = ?1 AND config = ?2",
        params![checkout, config],
    )?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO configured (checkout, sweep, part, operation, targets, config, packages, scope)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (&(sweep, part, operation), group) in builds {
        let mut selections = BTreeSet::new();
        for build in group {
            selections.insert((
                build.targets.as_ref().map(target_digest).transpose()?,
                build.packages.as_ref().map(digest).transpose()?,
            ));
        }
        // A narrowing has no exact row. Its evidence lasts while this
        // operation's set of configured selections stays the same.
        let scope = digest(&selections)?;
        for (targets, packages) in selections {
            insert.execute(params![
                checkout, sweep, part, operation, targets, config, packages, scope
            ])?;
        }
    }
    Ok(())
}

fn drop_absent(
    conn: &Connection,
    checkout: &str,
    census: &Census,
    configured: &Builds<'_>,
) -> Result<usize, Error> {
    let known = census.targets.as_ref().map(|targets| {
        targets
            .iter()
            .map(|t| (t.package.as_str(), t.kind, t.name.as_str()))
            .collect::<HashSet<_>>()
    });
    let mut statement = conn.prepare_cached(
        "SELECT id, package, kind, target, adhoc, sweep, part, operation FROM obligations
         WHERE checkout = ?1 AND (config = ?2 OR adhoc <> '')",
    )?;
    // The front end can build roots outside the requested packages. A
    // selection still in the census proves that it needed those roots.
    let mut planned = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM selections s JOIN configured c
         ON (c.targets = s.targets AND c.packages = s.evidence) OR c.scope = s.evidence
         WHERE s.obligation = ?1 AND c.checkout = ?2 AND c.config = ?3
         AND c.sweep = ?4 AND c.part = ?5 AND c.operation = ?6)",
    )?;
    let mut rows = statement.query(params![checkout, census.config])?;
    let mut stale = Vec::new();
    while let Some(row) = rows.next()? {
        let field = |i: usize| row.get_ref(i)?.as_str().map_err(rusqlite::Error::from);
        let key = (field(5)?, field(6)?, field(7)?);
        let target = (field(1)?, field(2)?, field(3)?);
        let id: i64 = row.get(0)?;
        if known.as_ref().is_some_and(|all| !all.contains(&target))
            || (field(4)?.is_empty()
                && !configured.get(&key).is_some_and(|builds| {
                    builds.iter().any(|build| {
                        build
                            .packages
                            .as_ref()
                            .is_none_or(|names| names.contains(target.0))
                            && build
                                .targets
                                .as_ref()
                                .is_none_or(|t| crate::validate::selected(t, target.1, target.2))
                    })
                })
                && !planned.query_row(
                    params![id, checkout, census.config, key.0, key.1, key.2],
                    |r| r.get::<_, bool>(0),
                )?)
        {
            stale.push(id);
        }
    }
    let mut delete = conn.prepare_cached("DELETE FROM obligations WHERE id = ?1")?;
    for id in &stale {
        delete.execute([id])?;
    }
    Ok(stale.len())
}

/// Forget the checkouts, other than `current`, that aren't there any more.
fn drop_checkouts(conn: &Connection, current: &str) -> Result<usize, Error> {
    let mut statement = conn.prepare_cached("SELECT DISTINCT checkout FROM obligations")?;
    let checkouts = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    let mut gone = 0;
    for checkout in checkouts {
        if checkout != current && !files::exists(Path::new(&checkout))? {
            gone += conn.execute("DELETE FROM obligations WHERE checkout = ?1", [&checkout])?;
            conn.execute("DELETE FROM configured WHERE checkout = ?1", [&checkout])?;
        }
    }
    Ok(gone)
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

struct UnitDirs {
    cargo: i64,
    variant: Option<i64>,
}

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
        let ids = self.record(conn, &paths)?;
        let abandoned = self.outcome.is_none() && self.mark_unfinished(conn, &ids)?;
        let before = self.held(conn)?;
        let roots = self.roots(&ids);
        let targets = target_digest(&self.request.targets)?;
        let evidence = if self.row.adhoc.is_empty() {
            self.retire_configured(conn, &targets)?
        } else {
            self.retire_adhoc(conn, &roots, &targets)?;
            None
        };
        let now = now();
        for (key, root) in roots {
            let closure = records::closure(conn, &root)?;
            let obligation = self.oblige(conn, &key, closure, now)?;
            conn.prepare_cached(
                "INSERT INTO selections (obligation, targets, evidence) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO UPDATE SET evidence = excluded.evidence",
            )?
            .execute(params![obligation, targets, evidence])?;
        }
        conn.execute(
            "DELETE FROM obligations WHERE id NOT IN (SELECT obligation FROM selections)",
            [],
        )?;
        Ok(abandoned || before != self.held(conn)?)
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
    fn record(&self, conn: &Connection, paths: &[String]) -> Result<Vec<UnitDirs>, Error> {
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
            if let Some(dir) = &unit.doc_variant {
                let path = relative(self.target, dir)?;
                let variant = match known.get(&path) {
                    Some(&(id, _)) => id,
                    None => insert(conn, unit, &path)?,
                };
                self.record_outside(conn, unit, variant)?;
                // Transfer only this target's HTML from the shared directory.
                // Older plans charged both trees there.
                conn.prepare_cached(
                    "DELETE FROM outside WHERE directory = ?1 AND source IS NULL
                     AND path IN (SELECT path FROM outside WHERE directory = ?2 AND source IS NULL)",
                )?.execute(params![id, variant])?;
                self.measure(conn, variant, dir, true)?;
                self.measure(conn, id, &unit.dir, true)?;
                ids.push(UnitDirs {
                    cargo: id,
                    variant: Some(variant),
                });
                continue;
            }
            ids.push(UnitDirs {
                cargo: id,
                variant: None,
            });
            self.record_outside(conn, unit, id)?;
            // The outcome lists what rustc and Clippy did. It has no build
            // script's run and no documentation, so those are always measured.
            let fresh = listed(unit.mode)
                && compiled
                    .as_ref()
                    .is_some_and(|compiled| !compiled.contains(&unit.index));
            if !(measured && fresh) {
                self.measure(conn, id, &unit.dir, unit.shared_dir)?;
            }
        }
        Ok(ids)
    }

    /// The size of a unit, with the documentation it wrote elsewhere. What
    /// several variants of a crate write to one place counts for each.
    fn measure(&self, conn: &Connection, id: i64, dir: &Path, docs: bool) -> Result<(), Error> {
        let mut size = files::measure(dir);
        if docs {
            for path in records::documentation(conn, id)? {
                if let Some(size) = &mut size
                    && let Some(written) = files::measure(&self.target.join(path))
                {
                    size.total += written.total;
                }
            }
        }
        records::measured(conn, id, size)
    }

    fn record_outside(&self, conn: &Connection, unit: &Unit, id: i64) -> Result<(), Error> {
        let mut insert = conn.prepare_cached(
            "INSERT OR IGNORE INTO outside (directory, path, source) VALUES (?1, ?2, ?3)",
        )?;
        for (path, source) in outside(self.target, unit)? {
            insert.execute(params![id, path, source])?;
        }
        Ok(())
    }

    /// An ad hoc definition belongs only to the packages in this plan.
    /// Neither the domain nor the selection need name those packages (a
    /// group can be the whole domain, or cargo can widen a selection).
    /// Keep sibling attempts of this invocation, including other operations.
    fn retire_adhoc(
        &self,
        conn: &Connection,
        roots: &BTreeMap<RootKey, Ids>,
        targets: &str,
    ) -> Result<(), Error> {
        let row = self.row;
        let mut retire = conn.prepare_cached(
            "DELETE FROM selections WHERE targets = ?7 AND obligation IN (
             SELECT id FROM obligations WHERE checkout = ?1 AND adhoc = ?2 AND sweep = ?3
             AND part = ?4 AND package = ?5 AND session <> ?6 AND operation = ?8)",
        )?;
        let packages: BTreeSet<_> = roots.keys().map(|[package, ..]| package).collect();
        for package in packages {
            if !self.plan.widened
                && !self.request.select.is_empty()
                && !self
                    .request
                    .select
                    .iter()
                    .any(|s| &s.package == package && s.target.is_none())
            {
                continue;
            }
            retire.execute(params![
                row.checkout,
                row.adhoc,
                row.sweep,
                row.part,
                package,
                row.session,
                targets,
                operation(&self.request.operation)
            ])?;
        }
        Ok(())
    }

    /// Take back this selection only for the packages it was planned for.
    fn retire_configured(&self, conn: &Connection, targets: &str) -> Result<Option<String>, Error> {
        let row = self.row;
        let operation = operation(&self.request.operation);
        // The config's own selection also ends what only narrower ones have.
        let selection = conn
            .prepare_cached(
                "SELECT targets IS ?5, packages, scope FROM configured
                 WHERE checkout = ?1 AND sweep = ?2 AND part = ?3 AND operation = ?4
                 AND config = ?6 ORDER BY targets IS ?5 DESC LIMIT 1",
            )?
            .query_row(
                params![
                    row.checkout,
                    row.sweep,
                    row.part,
                    operation,
                    targets,
                    row.config
                ],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get(2)?,
                    ))
                },
            )
            .optional()?;
        let (configured, members, scope) = selection.unwrap_or_default();
        let mut take_back = conn.prepare_cached(
            "DELETE FROM selections WHERE obligation IN (
                 SELECT id FROM obligations WHERE checkout = ?1 AND adhoc = ?2 AND sweep = ?3
                 AND part = ?4 AND operation = ?5 AND config = ?9 AND (?7 IS NULL OR package = ?7))
             AND (targets = ?6 OR (?8 AND NOT EXISTS (
                 SELECT 1 FROM configured WHERE checkout = ?1 AND sweep = ?3 AND part = ?4
                 AND operation = ?5 AND config = ?9
                 AND (configured.targets IS NULL OR configured.targets = selections.targets))))",
        )?;
        // A repeat of the full configured request can stop widening.
        // A partial request cannot speak for the other packages.
        let selected: BTreeSet<_> = self
            .request
            .select
            .iter()
            .filter(|select| select.target.is_none())
            .map(|select| select.package.as_str())
            .collect();
        let whole = self.request.select.is_empty()
            || self.plan.widened
            || (configured
                && !selected.is_empty()
                && members.as_ref() == Some(&digest(&selected)?));
        let packages: Vec<Option<&str>> = if whole {
            vec![None]
        } else {
            selected.into_iter().map(Some).collect()
        };
        for package in packages {
            take_back.execute(params![
                row.checkout,
                row.adhoc,
                row.sweep,
                row.part,
                operation,
                targets,
                package,
                configured,
                row.config
            ])?;
        }
        Ok(if configured { members } else { scope })
    }

    /// The plan's roots with the directories each needs. Roots that an
    /// obligation can't tell apart share one closure.
    fn roots(&self, ids: &[UnitDirs]) -> BTreeMap<RootKey, Ids> {
        let units = &self.plan.units;
        let at: HashMap<u64, usize> = units
            .iter()
            .enumerate()
            .map(|(position, unit)| (unit.index, position))
            .collect();
        let mut out: BTreeMap<RootKey, Ids> = BTreeMap::new();
        for root in &self.plan.roots {
            let root = at[root];
            let mut seen = vec![false; units.len()];
            seen[root] = true;
            let mut todo = vec![root];
            let closure = out.entry(root_key(&units[root])).or_default();
            while let Some(position) = todo.pop() {
                closure.insert(ids[position].cargo);
                closure.extend(ids[position].variant);
                for dep in &units[position].deps {
                    let dep = at[&dep.unit];
                    if !std::mem::replace(&mut seen[dep], true) {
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
        closure: i64,
        now: i64,
    ) -> Result<i64, Error> {
        let row = self.row;
        Ok(conn
            .prepare_cached(
                "INSERT INTO obligations (checkout, adhoc, sweep, part, operation, dev,
             package, kind, target, mode, platform, definition, session, closure, used, config)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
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
                    "", // Unused NOT NULL column in schema 5.
                    row.session,
                    closure,
                    now,
                    row.config,
                ],
                |row| row.get(0),
            )?)
    }

    /// Note which directories have units a killed build didn't finish. The
    /// next collection clears them. Whether there are any.
    fn mark_unfinished(&self, conn: &Connection, ids: &[UnitDirs]) -> Result<bool, Error> {
        let mut any = false;
        for (unit, id) in self.plan.units.iter().zip(ids) {
            if !unit.shared_dir && files::exists(&unit.dir)? && !finished(&unit.dir)? {
                conn.prepare_cached("UPDATE directories SET unfinished = 1 WHERE id = ?1")?
                    .execute([id.cargo])?;
                any = true;
            }
        }
        Ok(any)
    }
}

/// Whether cargo finished the unit in `dir`. It empties the unit's
/// fingerprint before the work and writes it after, beside a `.json` of the
/// same name.
pub fn finished(dir: &Path) -> Result<bool, Error> {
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

/// What `unit` leaves outside its directory: names cargo links its outputs to,
/// each with the output, and the directories of its documentation.
pub fn outside(target: &Path, unit: &Unit) -> Result<Vec<(String, Option<String>)>, Error> {
    let mut out = Vec::new();
    for output in &unit.outputs {
        if let Some(uplifted) = &output.uplifted {
            out.push((
                relative(target, uplifted)?,
                Some(relative(target, &output.path)?),
            ));
        } else if unit.mode == Mode::Doc
            && !output.path.starts_with(&unit.dir)
            // `doc/CRATE/index.html`; its sources are in `doc/src/CRATE/`.
            && let Some(html) = output.path.parent()
            && let (Some(doc), Some(name)) = (html.parent(), html.file_name())
        {
            out.push((relative(target, html)?, None));
            out.push((relative(target, &doc.join("src").join(name))?, None));
        }
    }
    Ok(out)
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

fn target_digest(targets: &Targets) -> Result<String, Error> {
    let mut value = targets.clone();
    if let Targets::Only {
        bins,
        examples,
        tests,
        benches,
        ..
    } = &mut value
    {
        for names in [bins, examples, tests, benches] {
            if let Names::Only(names) = names {
                names.sort_unstable();
                names.dedup();
            }
        }
    }
    digest(&value)
}

fn digest(value: &impl serde::Serialize) -> Result<String, Error> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| Error::Refused(format!("cannot encode a target selection: {e}")))?;
    Ok(format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes)))
}

/// A config can move or disappear without another successful census.
/// Leave an inaccessible path alone. Only absence proves the scope is gone.
pub(crate) fn drop_missing_configs(conn: &Connection) -> Result<(), Error> {
    let mut statement = conn.prepare_cached(
        "SELECT config FROM configured WHERE config <> ''
         UNION SELECT config FROM obligations WHERE config <> '' AND adhoc = ''",
    )?;
    let configs = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    for config in configs {
        let dir = Path::new(&config);
        if dir.is_absolute() && matches!(files::exists(&dir.join("brokkr.toml")), Ok(false)) {
            conn.execute("DELETE FROM configured WHERE config = ?1", [&config])?;
            conn.execute(
                "DELETE FROM obligations WHERE config = ?1 AND adhoc = ''",
                [&config],
            )?;
        }
    }
    Ok(())
}

/// A package nobody builds again has no successor to retire it. Age each
/// root by its last plan, using the same clock as the budget.
pub(crate) fn expire_adhoc(conn: &Connection) -> Result<(), Error> {
    const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    conn.execute(
        "DELETE FROM obligations WHERE adhoc <> '' AND used <= ?1",
        [now() - WEEK_MS],
    )?;
    Ok(())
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

pub(crate) fn kind_name(kind: TargetKind) -> &'static str {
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
