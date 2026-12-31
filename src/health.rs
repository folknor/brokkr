//! What brokkr's own on-disk state costs, observed, and the one evaluator
//! that turns observations into findings.
//!
//! Two readers take different observations through the same evaluator.
//! `brokkr check` probes only free space (`statvfs` on each store's root, or
//! the nearest existing ancestor of a root not made yet) and never walks a
//! store, so it stays cheap on every run; a filesystem under
//! [`PRESSURE_FREE_PERCENT`] free is reported as a warning naming the stores
//! on it and what shrinks each, and never fails the check. `brokkr env` walks
//! every store for its allocated size as well, over the same list, so the two
//! report the same findings. The project's configured trees (cargo target,
//! scratch, data) are not brokkr state and are never in that list: walking a
//! large build dir or dataset tree took minutes, and their free space is
//! `brokkr env`'s `storage:` block, read by `statvfs` alone. A store root that
//! is itself a symlink into one of them is still walked, as [`usage`] follows
//! a root. Nothing here removes anything; leftovers are
//! `crate::maintenance`'s, retention is each store's.

use crate::output::ConsoleSession;
use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::clean::layout::{ProjectState, TEST_HUNG_SNAPSHOTS_KEPT};
use crate::disk_gate::{PRESSURE_FREE_PERCENT, below, percent};
use crate::host::storage::{MountId, Space};
use crate::output;

/// What one walk of a store found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Usage {
    /// Allocated bytes (`st_blocks`), each inode counted once in the walk.
    pub bytes: u64,
    /// The first unreadable path, if `bytes` is a lower bound.
    first_unreadable: Option<PathBuf>,
}

/// What measuring a store's root found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Measured {
    /// Nothing at the path.
    Absent,
    /// The root itself could not be read (a permission, a symlink loop); its
    /// size is unknown, not zero.
    Unreadable(String),
    Found(Usage),
}

/// Allocated bytes under `path`. The root is followed if it is a symlink;
/// nothing below it is, and the walk crosses no device boundary (a bind mount
/// on the same device is walked once, by its directory identity). This is
/// what the store occupies, not what removing it would free: another hard
/// link or open descriptor can keep its blocks.
pub(crate) fn usage(path: &Path) -> Measured {
    let root = match std::fs::metadata(path) {
        Ok(root) => root,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Measured::Absent,
        Err(e) => return Measured::Unreadable(e.to_string()),
    };
    let device = root.dev();
    let mut usage = Usage {
        bytes: root.blocks().saturating_mul(512),
        first_unreadable: None,
    };
    if !root.is_dir() {
        return Measured::Found(usage);
    }
    // Keep inode identities for an exact count of hard links and bind aliases.
    // A fixed entry or time cutoff would truncate healthy stores. Keep one
    // directory reader open and retain paths only for pending directories.
    let mut seen = HashSet::from([root.ino()]);
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            usage.first_unreadable.get_or_insert(path);
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                usage.first_unreadable.get_or_insert_with(|| path.clone());
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                usage.first_unreadable.get_or_insert_with(|| entry.path());
                continue;
            };
            if meta.dev() != device || !seen.insert(meta.ino()) {
                continue;
            }
            usage.bytes = usage
                .bytes
                .saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Measured::Found(usage)
}

/// One place brokkr keeps state, and what shrinks it.
pub(crate) struct Store {
    pub name: &'static str,
    pub path: PathBuf,
    /// The remedy, or a statement that there is none: a durable record is
    /// never offered up to satisfy the format.
    pub remedy: Cow<'static, str>,
}

/// A retention budget as whole MiB, as the stores' owners declare them.
fn mib(bytes: u64) -> String {
    format!("{} MiB", bytes / (1024 * 1024))
}

/// brokkr's own state roots: the project's `.brokkr` stores, `~/.brokkr`, and
/// the XDG data and cache directories. `brokkr check` probes these.
pub(crate) fn state_stores(state_root: &Path) -> Vec<Store> {
    let state = ProjectState::new(state_root);
    let mut stores = vec![
        Store {
            name: "artifacts",
            path: state.artifacts_dir(),
            remedy: "brokkr clean".into(),
        },
        // Retired: nothing reads or writes them. Their history moved to the
        // bench store, and they stay until the user archives or deletes them.
        Store {
            name: "results.db",
            path: state.results_db(),
            remedy: "retired typed history nothing reads; delete by hand once archived".into(),
        },
        Store {
            name: "sidecar.db",
            path: state.sidecar_db(),
            remedy: "retired typed sidecar history nothing reads; delete by hand once archived"
                .into(),
        },
        Store {
            name: "check-logs",
            path: state.check_logs_dir(),
            remedy: format!(
                "retains {} logs per active kind within {} of closed history, best effort. The open log caps at {}. Legacy bench- logs stay.",
                crate::run_log::DEFAULT_RUN_LOG_TUNABLES.retained,
                mib(crate::run_log::DEFAULT_RUN_LOG_TUNABLES.history_bytes),
                mib(crate::run_log::LIVE_RUN_LOG_BYTES as u64),
            )
            .into(),
        },
        Store {
            name: "check-runtime.db",
            path: state.check_runtime_db(),
            remedy: "keeps the check timeline and baseline samples".into(),
        },
        Store {
            name: "accounting",
            path: state.accounting_dir(),
            // The journal owns the count. The opening run also stays when
            // its clock stamp sorts behind the retained runs.
            remedy: format!(
                "new check runs keep {} accounting runs within {}, best effort. Plans cap at {}, journals at {}.",
                crate::check_cmd::ACCOUNTING_RUNS_KEPT,
                mib(crate::check_cmd::ACCOUNTING_BYTES_KEPT),
                mib(crate::check_cmd::PLAN_BYTES as u64),
                mib(crate::check_cmd::JOURNAL_BYTES as u64),
            )
            .into(),
        },
        Store {
            name: "crit",
            path: state.crit_dir(),
            remedy: "no pruning: criterion baselines".into(),
        },
        Store {
            name: "test-hung",
            path: state.test_hung_dir(),
            remedy: format!(
                "retains {TEST_HUNG_SNAPSHOTS_KEPT} snapshots, best effort. brokkr clean removes them."
            )
            .into(),
        },
        Store {
            name: "hash_cache",
            path: state.hash_cache_file(),
            // The lockless env writer does not share maintenance's hold.
            // Its staging suffix has a PID and counter, but no process start
            // identity or lease. A store registry would not establish when
            // removing the staging file is safe.
            remedy: "saves drop records for missing files".into(),
        },
        Store {
            name: "bench-iterations",
            // Report the container only when it lives inside project state.
            // The configured scratch tree has its own free-space report.
            path: state.bench_iterations_dir(),
            remedy: "iteration directories go with their leases. brokkr clean reclaims free leases."
                .into(),
        },
        Store {
            name: "serve",
            path: state.serve_dir(),
            remedy: "brokkr clean reclaims ended generations. A new serve sweeps retired generations of the same name."
                .into(),
        },
        Store {
            name: "litehtml-visual.db",
            path: state.litehtml_visual_db(),
            remedy: "no pruning: visual results and approvals".into(),
        },
        Store {
            name: "sluggrs-visual.db",
            path: state.sluggrs_visual_db(),
            remedy: "no pruning: visual results and approvals".into(),
        },
    ];
    stores.extend(user_stores());
    stores
}

/// The per-user stores under `~/.brokkr` and the XDG directories that
/// exist on this host.
fn user_stores() -> Vec<Store> {
    let user = [
        (
            "repairs",
            crate::user_dirs::repairs_dir(),
            "backups of interrupted gremlin repairs. The next brokkr check in the same checkout recovers them",
        ),
        (
            "worktrees",
            crate::user_dirs::worktrees(),
            "brokkr clean --worktrees, from each checkout",
        ),
        // Retired with sidecar.db; still occupies space env and check report.
        (
            "sidecar-backups",
            crate::user_dirs::sidecar_backups_dir(),
            "retired typed sidecar backups nothing reads; delete by hand",
        ),
        (
            "history.db",
            crate::user_dirs::history_db(),
            "no pruning: the command history",
        ),
        (
            "bench.db",
            crate::user_dirs::bench_db(),
            "no pruning: the script-bench record",
        ),
        (
            "litehtml-prepare",
            crate::user_dirs::litehtml_scripts_dir(),
            "brokkr clean, in a litehtml project",
        ),
    ];
    user.into_iter()
        .filter_map(|(name, path, remedy)| {
            path.map(|path| Store {
                name,
                path,
                remedy: remedy.into(),
            })
        })
        .collect()
}

struct Filesystem<'s> {
    id: MountId,
    mount_point: PathBuf,
    space: Space,
    stores: Vec<&'s Store>,
}

struct Probe<'s> {
    filesystems: Vec<Filesystem<'s>>,
    unavailable: Vec<(&'s Store, std::sync::Arc<io::Error>)>,
}

/// Quotas can differ on one mount, so only agreeing readings share a line.
/// Show the lowest free share so drift across the threshold still warns once
/// and names every store.
fn group<'s>(filesystems: &mut Vec<Filesystem<'s>>, reading: Filesystem<'s>) {
    if let Some(fs) = filesystems
        .iter_mut()
        .find(|fs| fs.id == reading.id && fs.space.agrees_with(reading.space))
    {
        if reading.space.has_lower_free_share(fs.space) {
            fs.space = reading.space;
        }
        fs.stores.extend(reading.stores);
    } else {
        filesystems.push(reading);
    }
}

fn probe(stores: &[Store]) -> Probe<'_> {
    let paths: Vec<_> = stores.iter().map(|s| s.path.as_path()).collect();
    let found = crate::host::storage::probe_paths(&paths);
    let mut filesystems: Vec<Filesystem<'_>> = Vec::new();
    let mut unavailable = Vec::new();
    for (store, result) in stores.iter().zip(found) {
        let (info, space) =
            match result.and_then(|info| info.space.clone().map(|space| (info, space))) {
                Ok(known) => known,
                Err(error) => {
                    unavailable.push((store, error));
                    continue;
                }
            };
        group(
            &mut filesystems,
            Filesystem {
                id: info.mount_id,
                mount_point: info.mount_point,
                space,
                stores: vec![store],
            },
        );
    }
    Probe {
        filesystems,
        unavailable,
    }
}

fn pressure<'a, 's>(probe: &'a Probe<'s>) -> impl Iterator<Item = &'a Filesystem<'s>> {
    probe
        .filesystems
        .iter()
        .filter(|fs| below(fs.space, PRESSURE_FREE_PERCENT))
}

/// The finding's lines include each store with that reading and its remedy.
fn describe(pressure: &Filesystem<'_>) -> Vec<String> {
    let space = pressure.space;
    let mut lines = vec![format!(
        "{} has {} free ({} of {}), under {PRESSURE_FREE_PERCENT}%; brokkr state there:",
        output::path(&pressure.mount_point),
        percent(space),
        output::format_bytes(space.available),
        output::format_bytes(space.total.get()),
    )];
    for store in &pressure.stores {
        lines.push(format!(
            "  {} ({}): {}",
            store.name,
            output::path(&store.path),
            store.remedy
        ));
    }
    lines
}

/// `brokkr env`'s block: every store with its allocated size, each
/// filesystem's free space, the stores whose filesystem could not be read,
/// and the same pressure findings `brokkr check` gives, over the stores it
/// probes and nothing else.
pub(crate) fn write_env(out: &mut impl Write, state_root: &Path) -> io::Result<Vec<String>> {
    let stores = state_stores(state_root);
    let width = stores.iter().map(|s| s.name.len()).max().unwrap_or(0) + 1;
    writeln!(
        out,
        "{:<12} allocated; stores can share files, so the rows do not sum",
        "state:"
    )?;
    let mut absent = Vec::new();
    for store in &stores {
        let size = match usage(&store.path) {
            Measured::Absent => {
                absent.push(store.name);
                continue;
            }
            Measured::Unreadable(e) => format!("unreadable: {e}"),
            Measured::Found(u) => match u.first_unreadable {
                Some(path) => format!(
                    "{} (could not read {})",
                    output::format_at_least_bytes(u.bytes),
                    output::path(&path)
                ),
                None => output::format_bytes(u.bytes),
            },
        };
        writeln!(
            out,
            "{:<12} {:<width$}  {size:>12}  {}",
            "",
            format!("{}:", store.name),
            output::path(&store.path),
        )?;
    }
    if !absent.is_empty() {
        writeln!(out, "{:<12} absent: {}", "", absent.join(", "))?;
    }
    let probe = probe(&stores);
    for fs in &probe.filesystems {
        let names: Vec<&str> = fs.stores.iter().map(|s| s.name).collect();
        writeln!(
            out,
            "{:<12} {}  {} free / {} ({})  {}",
            "",
            output::path(&fs.mount_point),
            output::format_bytes(fs.space.available),
            output::format_bytes(fs.space.total.get()),
            percent(fs.space),
            names.join(", "),
        )?;
    }
    for (store, error) in &probe.unavailable {
        writeln!(
            out,
            "{:<12} {}: free space could not be read ({error})",
            "", store.name
        )?;
    }
    Ok(pressure(&probe)
        .map(|finding| describe(finding).join("\n"))
        .collect())
}

/// `brokkr check`'s report: a warning per filesystem under pressure, and
/// sizes left to `brokkr env`. Never fails the check.
pub(crate) fn warn_pressure(console: &ConsoleSession, state_root: &Path) {
    let stores = state_stores(state_root);
    let probe = probe(&stores);
    for finding in pressure(&probe) {
        let mut lines = describe(finding);
        lines.push("  sizes: brokkr env".to_owned());
        console.warn(&lines.join("\n"));
    }
    if !probe.unavailable.is_empty() {
        let mut lines = vec!["could not read free space for brokkr state at".to_owned()];
        lines.extend(probe.unavailable.iter().map(|(store, error)| {
            format!("  {} ({}): {error}", store.name, output::path(&store.path))
        }));
        console.warn(&lines.join("\n"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn inventory_includes_project_state_paths_and_shared_retention() {
        let root = Path::new("/project");
        let state = ProjectState::new(root);
        let stores = state_stores(root);
        let store = |name| stores.iter().find(|s| s.name == name).unwrap();
        for (name, path) in [
            ("hash_cache", state.hash_cache_file()),
            ("bench-iterations", state.bench_iterations_dir()),
            ("serve", state.serve_dir()),
        ] {
            assert_eq!(store(name).path, path);
        }
        assert!(store("check-logs").remedy.starts_with(&format!(
            "retains {} logs per active kind",
            crate::run_log::DEFAULT_RUN_LOG_TUNABLES.retained
        )));
        assert!(
            store("test-hung")
                .remedy
                .starts_with(&format!("retains {TEST_HUNG_SNAPSHOTS_KEPT} snapshots"))
        );
    }

    /// A hard link is counted once, a missing path is no usage at all, and an
    /// empty directory still occupies its own blocks.
    #[test]
    fn usage_counts_each_inode_once_and_absence_as_none() {
        let root = crate::test_scratch::SCRATCH.dir("health", "usage");
        let data = vec![7u8; 64 * 1024];
        std::fs::write(root.join("a"), &data).unwrap();
        let found = |measured| match measured {
            Measured::Found(usage) => usage,
            other => panic!("{other:?}"),
        };
        let single = found(usage(&root));
        std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
        let linked = found(usage(&root));
        assert!(single.bytes >= 64 * 1024, "{single:?}");
        assert!(single.first_unreadable.is_none());
        // The link adds a directory entry, not a second copy of the blocks.
        assert!(
            linked.bytes < single.bytes + 64 * 1024,
            "{linked:?} {single:?}"
        );
        assert_eq!(usage(&root.join("absent")), Measured::Absent);
    }

    #[test]
    fn mount_drift_keeps_the_lowest_free_share_in_either_order() {
        // The reading with more bytes free is the only one below 10%.
        let readings = [(1000, 10000), (1001, 10100)];
        for pair in [readings, [readings[1], readings[0]]] {
            let mut filesystems = Vec::new();
            for (available, total) in pair {
                group(
                    &mut filesystems,
                    Filesystem {
                        id: MountId(1),
                        mount_point: "/m".into(),
                        space: Space {
                            available,
                            total: std::num::NonZeroU64::new(total).unwrap(),
                        },
                        stores: vec![],
                    },
                );
            }
            assert_eq!(filesystems.len(), 1);
            assert!(below(filesystems[0].space, PRESSURE_FREE_PERCENT));
        }
    }

    /// Only a filesystem under the threshold is a finding, with every store
    /// on it.
    #[test]
    fn pressure_is_a_filesystem_under_the_threshold() {
        let stores = [
            Store {
                name: "a",
                path: "/a".into(),
                remedy: "r".into(),
            },
            Store {
                name: "b",
                path: "/b".into(),
                remedy: "r".into(),
            },
        ];
        let filesystem = |id, mount: &str, available, stores| Filesystem {
            id: MountId(id),
            mount_point: mount.into(),
            space: Space {
                available,
                total: std::num::NonZeroU64::new(100).unwrap(),
            },
            stores,
        };
        let mut filesystems = Vec::new();
        // The figures drift by a hundredth across the threshold, and a
        // directory with a quota of its own keeps its own line.
        group(
            &mut filesystems,
            filesystem(1, "/full", 10, vec![&stores[0]]),
        );
        group(
            &mut filesystems,
            filesystem(1, "/full", 9, vec![&stores[1]]),
        );
        group(&mut filesystems, filesystem(1, "/full", 50, vec![]));
        group(&mut filesystems, filesystem(2, "/roomy", 10, vec![]));
        assert_eq!(filesystems.len(), 3);
        let probe = Probe {
            filesystems,
            unavailable: vec![],
        };
        let found: Vec<_> = pressure(&probe).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].mount_point.as_path(), Path::new("/full"));
        let lines = describe(found[0]);
        assert_eq!(lines.len(), 3, "{lines:?}");
    }
}
