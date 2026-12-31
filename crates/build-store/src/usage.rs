//! What the store's space is spent on.

use std::collections::HashMap;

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
                Ok((
                    RootUsage {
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
                    },
                    row.get(11)?,
                ))
            })?
            .collect::<Result<Vec<(RootUsage, i64)>, _>>()?;
        let mut needed: HashMap<i64, usize> = HashMap::new();
        for id in roots
            .iter()
            .filter_map(|(_, closure)| closures.get(closure))
            .flatten()
        {
            *needed.entry(*id).or_default() += 1;
        }
        for (root, closure) in &mut roots {
            for id in closures.get(closure).into_iter().flatten() {
                let bytes = sizes.get(id).copied().unwrap_or(0);
                root.bytes += bytes;
                if needed.get(id) == Some(&1) {
                    root.own += bytes;
                }
            }
        }
        let mut roots: Vec<RootUsage> = roots.into_iter().map(|(root, _)| root).collect();
        roots.sort_by(|a, b| (b.own, b.bytes, &a.package).cmp(&(a.own, a.bytes, &b.package)));
        Ok(Usage {
            bytes: sizes.values().sum(),
            incremental: directories.iter().map(|dir| dir.incremental).sum(),
            directories: directories.len(),
            roots,
        })
    }
}

fn named(column: String) -> Option<String> {
    (!column.is_empty()).then_some(column)
}
