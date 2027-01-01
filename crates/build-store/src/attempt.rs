//! Attempts: one run of the front end, from before it can leave anything
//! behind until nothing uses what it made.
//!
//! An attempt is a row, and a directory with the request, plan and outcome.
//! Its owner keeps a lock on a file there, so an attempt whose lock is free
//! lost its owner. The front end locks the directory until it exits.
//! Its children do not inherit the lock. Only then may [`Store::recover`] settle it.

use std::collections::HashSet;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use brokkr_build_plan::{Action, Outcome, Plan, Request, timing::OUTCOME};
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::closures::{self, Settle};
use crate::records::write;
use crate::{ATTEMPTS, Collected, Error, Store, files, mint};

const REQUEST: &str = "request.json";
const PLAN: &str = "plan.json";
const MEMBERS: &str = "members";
const OWNER: &str = "owner";

const BUILD_WAIT: Duration = Duration::from_secs(3);
const BUILD_POLL: Duration = Duration::from_millis(20);

/// Identify a request for the target reap. Unlike recovery, this probe
/// must never create an owner file or accept a missing store marker.
pub fn orphan_request(dir: &Path) -> Option<PathBuf> {
    let token = dir.file_name()?.to_str()?;
    let attempts = dir.parent()?;
    let root = attempts.parent()?;
    if !attempts.ends_with(ATTEMPTS)
        || !root.ends_with(crate::CONTAINER)
        || brokkr_lock::RunToken::parse(token)?.as_str() != token
        || !crate::marked(root).ok()?
    {
        return None;
    }
    let owner = dir.join(OWNER);
    let request = dir.join(REQUEST);
    if !owner.symlink_metadata().ok()?.is_file() || !request.symlink_metadata().ok()?.is_file() {
        return None;
    }
    File::open(owner).ok()?.try_lock().ok()?;
    Some(request)
}

/// The owner is gone. If the front end hasn't even read the request
/// yet, withdraw it under the same lock it must take before reading.
/// Once there's a plan the front end has started and settlement needs
/// the request. Each attempt starts at most one front end.
fn wait_for_build(dir: &Path, deadline: Instant) -> Result<(), Error> {
    let file = File::open(dir).map_err(|e| Error::io("open", dir, e))?;
    loop {
        match file.try_lock() {
            Ok(()) => {
                if !files::exists(&dir.join(PLAN))? {
                    files::remove_file(&dir.join(REQUEST))?;
                }
                return Ok(());
            }
            Err(TryLockError::Error(e)) => return Err(Error::io("lock", dir, e)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(BUILD_POLL);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(Error::Refused(format!(
                    "an earlier build front end still holds {} after {BUILD_WAIT:?}, possibly in another PID namespace. \
                     Retry outside the sandbox so brokkr can reap leftover processes",
                    brokkr_paths::path(dir)
                )));
            }
        }
    }
}

/// Whose builds an attempt makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub checkout: PathBuf,
    /// Directory of the governing brokkr.toml, empty without one.
    pub config: String,
    pub sweep: Sweep,
    /// The member of a family of domains, such as the package of a sweep that
    /// resolves each package alone.
    pub part: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sweep {
    /// Something the config defines. Its closures live until
    /// [`Store::reconcile`] no longer finds it there.
    Configured(String),
    /// A command-line combination. A later invocation replaces only the
    /// same sweep, part and package in this checkout. Unused roots expire.
    AdHoc { command: String, name: String },
}

impl Work {
    pub(crate) fn scope(&self) -> &str {
        match self.sweep {
            Sweep::Configured(_) => &self.config,
            Sweep::AdHoc { .. } => "",
        }
    }
}

impl Sweep {
    /// The command of an ad hoc sweep, or nothing, and the name.
    pub(crate) fn columns(&self) -> (&str, &str) {
        match self {
            Self::Configured(name) => ("", name),
            Self::AdHoc { command, name } => (command, name),
        }
    }
}

/// What a build left to read.
#[derive(Debug)]
pub struct Built {
    /// `None` if cargo refused the request, or was killed before it had
    /// resolved it.
    pub plan: Option<Plan>,
    /// `None` if the front end was killed.
    pub outcome: Option<Outcome>,
}

/// A live attempt. The directories in its plan aren't collected while it
/// lives. Dropping it lets go of them; [`release`](Self::release) also
/// collects.
#[derive(Debug)]
pub struct Attempt<'s> {
    store: &'s Store,
    token: String,
    dir: PathBuf,
    settled: bool,
    /// Locked for as long as the attempt lives.
    _owner: File,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("root", &self.root).finish()
    }
}

impl Store {
    /// Collect once after a batch of releases, if any closure changed.
    pub fn collect_if_stale(&self) -> Result<Collected, Error> {
        if self.stale.load(Ordering::SeqCst) {
            self.collect()
        } else {
            Ok(Collected::default())
        }
    }

    /// Begin the build `request` describes. This fills in where it builds and
    /// where its plan and outcome go, and writes it to
    /// [`Attempt::request`] for the front end.
    pub fn begin(
        &self,
        work: &Work,
        members: &crate::Members,
        request: &mut Request,
    ) -> Result<Attempt<'_>, Error> {
        let checkout = work.checkout.to_str().ok_or_else(|| {
            Error::Refused(format!(
                "{} is not UTF-8, which a build's records need",
                brokkr_paths::path(&work.checkout)
            ))
        })?;
        let token = mint()?;
        let dir = self.root.join(ATTEMPTS).join(&token);
        request.plan = dir.join(PLAN);
        request.outcome = dir.join(OUTCOME);
        let (adhoc, sweep) = work.sweep.columns();
        let db = self.db();
        // The transaction keeps `recover` in another process from seeing the
        // directory before its lock is taken.
        let owner = write(&db, |conn| {
            self.check_writers(conn, Instant::now() + BUILD_WAIT)?;
            request.target_dir = self.reserve(conn, checkout, members)?;
            files::create_dir_all(&dir)?;
            let owner = own(&dir)?
                .ok_or_else(|| Error::Refused(format!("{} is in use", brokkr_paths::path(&dir))))?;
            // Recovery must judge Workspace against the packages at
            // admission, even after the manifests have changed.
            let names = members.names();
            if !names.is_empty() {
                let path = dir.join(MEMBERS);
                std::fs::write(&path, names.join("\n"))
                    .map_err(|e| Error::io("write", &path, e))?;
            }
            brokkr_build_plan::write(&dir.join(REQUEST), request)?;
            conn.execute(
                "INSERT INTO attempts (token, checkout, adhoc, sweep, part, environment, session, config)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    token,
                    checkout,
                    adhoc,
                    sweep,
                    work.part.as_deref().unwrap_or_default(),
                    "", // Unused NOT NULL column in schema 5.
                    self.session,
                    work.scope(),
                ],
            )?;
            Ok(owner)
        })?;
        Ok(Attempt {
            store: self,
            token,
            dir,
            settled: false,
            _owner: owner,
        })
    }

    /// A store can remain open across attempts. A sibling may have lost
    /// its owner since admission, leaving a front end running.
    /// Only committed rows are visible, so begin already took its lock.
    fn check_writers(&self, conn: &Connection, deadline: Instant) -> Result<(), Error> {
        let mut statement = conn.prepare_cached("SELECT token FROM attempts WHERE settled = 0")?;
        for token in statement.query_map([], |row| row.get::<_, String>(0))? {
            let dir = self.root.join(ATTEMPTS).join(token?);
            if let Some(_owner) = own(&dir)? {
                wait_for_build(&dir, deadline)?;
            }
        }
        Ok(())
    }

    /// Settle and forget every attempt whose owner is gone. Each is settled and
    /// committed before its files go, so a brokkr that is killed here leaves
    /// either the files or their result.
    pub(crate) fn recover(&self) -> Result<(), Error> {
        let db = self.db();
        let attempts = self.root.join(ATTEMPTS);
        let deadline = Instant::now() + BUILD_WAIT;
        // Check all recorded writers before settling even the first plan.
        // Check again under each owner lock for lost records and owners
        // that exited during the scan. Both passes share one deadline.
        write(&db, |conn| self.check_writers(conn, deadline))?;
        for token in files::directories(&attempts)? {
            let dir = attempts.join(&token);
            let owner = write(&db, |conn| {
                let Some(owner) = own(&dir)? else {
                    return Ok(None);
                };
                wait_for_build(&dir, deadline)?;
                if let Some(row) = Row::read(conn, &token)?
                    && !row.settled
                {
                    match self.settle(conn, &row, &dir, &read_killed(&dir)) {
                        // A plan that isn't about this store any more.
                        Err(Error::Refused(_)) => {}
                        settled => settled?,
                    }
                    mark_settled(conn, &token)?;
                }
                Ok(Some(owner))
            })?;
            if owner.is_some() {
                files::remove_tree(&dir)?;
                forget(&db, &token)?;
            }
        }
        // Rows whose directory is gone have nothing left to settle.
        write(&db, |conn| {
            for token in tokens(conn)? {
                if !files::exists(&attempts.join(&token))? {
                    forget(conn, &token)?;
                }
            }
            if conn.table_exists(None, "reset_pending")? {
                // Lost rows cannot tell us whether an owner is still live.
                // Recovery above drains writers and removes idle directories.
                if !files::directories(&attempts)?.is_empty() {
                    return Err(Error::Refused(
                        "cannot reset build records while a build is live".into(),
                    ));
                }
                let target = self.target();
                if !files::list(&target)?.is_empty() {
                    let mut batch = crate::collect::Batch::new(self)?;
                    batch.bytes = files::measure(&target).map_or(0, |size| size.total);
                    batch.take(&target)?;
                    files::create_dir_all(&target)?;
                    batch.close()?;
                }
                conn.execute_batch("DROP TABLE reset_pending")?;
            }
            crate::checkouts::recover_claims(conn)
        })
    }

    fn settle(&self, conn: &Connection, row: &Row, dir: &Path, built: &Built) -> Result<(), Error> {
        let Some(plan) = &built.plan else {
            return Ok(());
        };
        let request: Request = brokkr_build_plan::read(&dir.join(REQUEST))?;
        let path = dir.join(MEMBERS);
        let workspace = if files::exists(&path)? {
            Some(std::fs::read_to_string(&path).map_err(|e| Error::io("read", &path, e))?)
        } else {
            None
        };
        crate::validate::plan(
            conn,
            &self.target(),
            row,
            workspace.as_deref(),
            &request,
            plan,
            built.outcome.as_ref(),
        )?;
        if request.action == Action::Plan {
            return Ok(());
        }
        let changed = Settle {
            target: &self.target(),
            row,
            request: &request,
            plan,
            outcome: built.outcome.as_ref(),
        }
        .apply(conn)?;
        if changed {
            self.mark_stale();
        }
        Ok(())
    }

    /// What the live attempts hold, or `None` while one of them may still come
    /// up with more.
    pub(crate) fn attempted(&self, conn: &Connection) -> Result<Option<Attempted>, Error> {
        self.check_writers(conn, Instant::now() + BUILD_WAIT)?;
        let target = self.target();
        let mut out = Attempted::default();
        for token in tokens(conn)? {
            let dir = self.root.join(ATTEMPTS).join(&token);
            let settled = Row::read(conn, &token)?.is_some_and(|row| row.settled);
            let path = dir.join(PLAN);
            if !files::exists(&path)? {
                if settled {
                    continue;
                }
                return Ok(None);
            }
            let plan: Plan = brokkr_build_plan::read(&path)?;
            for unit in &plan.units {
                for dir in unit.directories() {
                    out.directories.insert(closures::relative(&target, dir)?);
                }
                for (path, _) in closures::outside(&target, unit)? {
                    out.outside.insert(path);
                }
            }
        }
        Ok(Some(out))
    }
}

/// Paths that live attempts use, relative to the cargo target.
#[derive(Default)]
pub struct Attempted {
    pub directories: HashSet<String>,
    /// Names outside the units' directories that they may be writing.
    pub outside: HashSet<String>,
}

fn mark_settled(conn: &Connection, token: &str) -> Result<(), Error> {
    conn.execute("UPDATE attempts SET settled = 1 WHERE token = ?1", [token])?;
    Ok(())
}

/// What a killed attempt left. A file that can't be read, such as one in the
/// format of an older brokkr, counts as missing: what it described is then
/// collected and built again.
fn read_killed(dir: &Path) -> Built {
    let readable = brokkr_build_plan::read::<Request>(&dir.join(REQUEST)).is_ok();
    Built {
        plan: brokkr_build_plan::read(&dir.join(PLAN))
            .ok()
            .filter(|_| readable),
        outcome: brokkr_build_plan::read(&dir.join(OUTCOME))
            .ok()
            .or_else(|| brokkr_build_plan::read(&dir.join("outcome.json")).ok()),
    }
}

fn read_if_there<T: brokkr_build_plan::Document>(path: &Path) -> Result<Option<T>, Error> {
    if files::exists(path)? {
        Ok(Some(brokkr_build_plan::read(path)?))
    } else {
        Ok(None)
    }
}

/// Take the lock of the attempt in `dir`. `None` if its owner is alive, or the
/// directory is gone.
fn own(dir: &Path) -> Result<Option<File>, Error> {
    let path = dir.join(OWNER);
    let opened = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("open", &path, e)),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(Error::io("lock", &path, e)),
    }
}

fn tokens(conn: &Connection) -> Result<Vec<String>, Error> {
    let mut statement = conn.prepare_cached("SELECT token FROM attempts ORDER BY rowid")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn forget(conn: &Connection, token: &str) -> Result<(), Error> {
    conn.execute("DELETE FROM attempts WHERE token = ?1", [token])?;
    Ok(())
}

/// An attempt as recorded.
pub struct Row {
    pub checkout: String,
    pub config: String,
    pub adhoc: String,
    pub sweep: String,
    pub part: String,
    pub session: String,
    settled: bool,
}

impl Row {
    fn read(conn: &Connection, token: &str) -> Result<Option<Self>, Error> {
        Ok(conn
            .prepare_cached(
                "SELECT checkout, adhoc, sweep, part, session, settled, config
                 FROM attempts WHERE token = ?1",
            )?
            .query_row([token], |row| {
                Ok(Self {
                    checkout: row.get(0)?,
                    adhoc: row.get(1)?,
                    sweep: row.get(2)?,
                    part: row.get(3)?,
                    session: row.get(4)?,
                    settled: row.get(5)?,
                    config: row.get(6)?,
                })
            })
            .optional()?)
    }
}

impl Attempt<'_> {
    /// The request file, the front end's one argument.
    pub fn request(&self) -> PathBuf {
        self.dir.join(REQUEST)
    }

    /// Record what the build made, once the front end has ended in whatever
    /// way. The attempt goes on holding what it built.
    pub fn finish(&mut self) -> Result<Built, Error> {
        let built = Built {
            plan: read_if_there(&self.dir.join(PLAN))?,
            outcome: read_if_there(&self.dir.join(OUTCOME))?,
        };
        if self.settled {
            return Ok(built);
        }
        let db = self.store.db();
        write(&db, |conn| {
            let row = Row::read(conn, &self.token)?.ok_or_else(|| {
                Error::Refused("the build's record is gone from the build store".to_owned())
            })?;
            self.store.settle(conn, &row, &self.dir, &built)?;
            mark_settled(conn, &self.token)
        })?;
        self.settled = true;
        Ok(built)
    }

    /// Let go of what was built and move aside what nothing holds now.
    pub fn release(self) -> Result<Collected, Error> {
        let store = self.store;
        self.release_deferred()?;
        store.collect_if_stale()
    }

    /// For a batch, release every attempt before calling Store::collect_if_stale.
    pub fn release_deferred(mut self) -> Result<(), Error> {
        if !self.settled {
            self.finish()?;
        }
        self.let_go()?;
        self.settled = false;
        Ok(())
    }

    fn let_go(&self) -> Result<(), Error> {
        forget(&self.store.db(), &self.token)?;
        files::remove_tree(&self.dir)
    }
}

impl Drop for Attempt<'_> {
    /// An attempt that wasn't finished is left for `recover`, which settles
    /// it once this process has let go of its lock.
    fn drop(&mut self) {
        if self.settled {
            self.let_go().ok();
        }
    }
}
