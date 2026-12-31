//! What the store's space is spent on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use crate::{Error, Store, records};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// All unit directories, each counted once.
    pub bytes: u64,
    /// The part of `bytes` that is incremental state.
    pub incremental: u64,
    pub directories: usize,
    /// By what each has to itself, largest first.
    pub roots: Vec<RootUsage>,
}

/// One root of one sweep and operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootUsage {
    pub checkout: String,
    /// The command of an ad hoc build.
    pub adhoc: Option<String>,
    pub sweep: String,
    pub part: Option<String>,
    pub operation: String,
    /// Dev-dependencies took part in resolving its features.
    pub dev: bool,
    pub package: String,
    pub kind: String,
    pub target: String,
    pub mode: String,
    pub platform: String,
    /// When it was last planned, in milliseconds since the Unix epoch.
    pub used: i64,
    /// Everything it needs.
    pub bytes: u64,
    /// What no other root needs.
    pub own: u64,
    /// Roots with the same closure need exactly the same directories.
    pub closure: i64,
    /// What no root outside that closure needs.
    pub group_own: u64,
}

/// What one checkout's test executables cost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestSpending {
    /// All unit directories the checkout's roots need, each counted once.
    pub bytes: u64,
    /// By package, over all its sweeps. What a package's executables share
    /// with each other isn't counted.
    pub packages: BTreeMap<String, TestSpace>,
    /// By configured sweep: the executables no other sweep needs.
    pub sweeps: BTreeMap<String, TestSpace>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestSpace {
    pub executables: usize,
    pub bytes: u64,
}

/// A target built in one way, whichever sweeps ask for it.
type Built = [String; 4];

/// Who needs a directory.
#[derive(Default)]
struct Needed {
    by: BTreeSet<Built>,
    sweeps: BTreeSet<(String, String)>,
    /// Some root needs it for something other than running tests.
    otherwise: bool,
}

impl Store {
    /// The bytes of every recorded unit directory.
    pub(crate) fn held_bytes(&self) -> Result<u64, Error> {
        Ok(records::directories(&self.db())?
            .iter()
            .filter_map(|dir| dir.bytes)
            .sum())
    }

    pub fn usage(&self) -> Result<Usage, Error> {
        let db = self.db();
        let directories = records::directories(&db)?;
        let sizes: HashMap<i64, u64> = directories
            .iter()
            .map(|dir| (dir.id, dir.bytes.unwrap_or(0)))
            .collect();
        let closures = records::closures(&db)?;
        let mut statement = db.prepare_cached(
            "SELECT checkout, adhoc, sweep, part, operation, package, kind, target, mode,
             platform, used, closure, dev FROM obligations",
        )?;
        let mut roots = statement
            .query_map([], |row| {
                Ok(RootUsage {
                    checkout: row.get(0)?,
                    adhoc: named(row.get(1)?),
                    sweep: row.get(2)?,
                    part: named(row.get(3)?),
                    operation: row.get(4)?,
                    dev: row.get(12)?,
                    package: row.get(5)?,
                    kind: row.get(6)?,
                    target: row.get(7)?,
                    mode: row.get(8)?,
                    platform: row.get(9)?,
                    used: row.get(10)?,
                    bytes: 0,
                    own: 0,
                    closure: row.get(11)?,
                    group_own: 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut copies = HashMap::<i64, usize>::new();
        for root in &roots {
            *copies.entry(root.closure).or_default() += 1;
        }
        // The records intern identical directory sets. Count each set
        // once so two sweeps sharing it can't hide its exclusive bytes.
        let mut needed = HashMap::<i64, usize>::new();
        for id in closures.values().flatten() {
            *needed.entry(*id).or_default() += 1;
        }
        for root in &mut roots {
            for id in closures.get(&root.closure).into_iter().flatten() {
                let bytes = sizes.get(id).copied().unwrap_or(0);
                root.bytes += bytes;
                if needed.get(id) == Some(&1) {
                    root.group_own += bytes;
                }
            }
            if copies.get(&root.closure) == Some(&1) {
                root.own = root.group_own;
            }
        }
        roots.sort_by(|a, b| (b.own, b.bytes, &a.package).cmp(&(a.own, a.bytes, &b.package)));
        Ok(Usage {
            bytes: sizes.values().sum(),
            incremental: directories.iter().map(|dir| dir.incremental).sum(),
            directories: directories.len(),
            roots,
        })
    }
}

impl Store {
    /// What the test executables of `checkout` take.
    pub fn test_spending(&self, checkout: &Path) -> Result<TestSpending, Error> {
        let Some(checkout) = checkout.to_str() else {
            return Ok(TestSpending::default());
        };
        let db = self.db();
        let closures = records::closures(&db)?;
        let mut statement = db.prepare_cached(
            "SELECT adhoc, sweep, operation, mode, package, kind, target, closure
             FROM obligations WHERE checkout = ?1",
        )?;
        let mut rows = statement.query([checkout])?;
        let mut needed: HashMap<i64, Needed> = HashMap::new();
        while let Some(row) = rows.next()? {
            let sweep: (String, String) = (row.get(0)?, row.get(1)?);
            let (operation, mode): (String, String) = (row.get(2)?, row.get(3)?);
            let test = operation == "test" && mode == "test";
            let built: Built = [row.get(4)?, row.get(5)?, row.get(6)?, mode];
            for id in closures.get(&row.get(7)?).into_iter().flatten() {
                let needed = needed.entry(*id).or_default();
                needed.by.insert(built.clone());
                needed.sweeps.insert(sweep.clone());
                needed.otherwise |= !test;
            }
        }
        let mut out = TestSpending::default();
        let mut counted: BTreeSet<(Option<String>, Built)> = BTreeSet::new();
        for dir in records::directories(&db)? {
            let Some(needed) = needed.get(&dir.id) else {
                continue;
            };
            let bytes = dir.bytes.unwrap_or(0);
            out.bytes += bytes;
            if needed.otherwise || needed.by.len() != 1 {
                continue;
            }
            let Some(built) = needed.by.first() else {
                continue;
            };
            let package = out.packages.entry(built[0].clone()).or_default();
            package.bytes += bytes;
            package.executables += usize::from(counted.insert((None, built.clone())));
            if needed.sweeps.len() == 1
                && let Some((adhoc, sweep)) = needed.sweeps.first()
                && adhoc.is_empty()
            {
                let own = out.sweeps.entry(sweep.clone()).or_default();
                own.bytes += bytes;
                own.executables +=
                    usize::from(counted.insert((Some(sweep.clone()), built.clone())));
            }
        }
        Ok(out)
    }
}

fn named(column: String) -> Option<String> {
    (!column.is_empty()).then_some(column)
}
