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

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::clean::layout::{ProjectState, TEST_HUNG_SNAPSHOTS_KEPT};
use crate::host::storage::StorageInfo;
use crate::output;

/// A filesystem holding brokkr state is under pressure below this share free.
pub(crate) const PRESSURE_FREE_PERCENT: u64 = 10;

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
        Store {
            name: "results.db",
            path: state.results_db(),
            remedy: "no pruning: the benchmark record".into(),
        },
        Store {
            name: "sidecar.db",
            path: state.sidecar_db(),
            remedy: "no pruning: the profiler record".into(),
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
            "harness",
            crate::user_dirs::harness_dir(),
            "a killed test session's goes when dispatch next takes a fresh hold",
        ),
        (
            "worktrees",
            crate::user_dirs::worktrees(),
            "brokkr clean --worktrees, from each checkout",
        ),
        // Retained backups still occupy space that env and check report.
        (
            "sidecar-backups",
            crate::user_dirs::sidecar_backups_dir(),
            "no pruning: retained typed sidecar backups; delete by hand",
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

/// A filesystem under pressure and the stores on it.
pub(crate) struct Pressure<'s> {
    pub storage: StorageInfo,
    pub stores: Vec<&'s Store>,
}

/// The probe of every store: its filesystem when one was found, grouped by
/// mount; and the stores whose filesystem could not be identified, reported
/// as unavailable evidence rather than as free.
pub(crate) struct Probe<'s> {
    pub filesystems: Vec<(StorageInfo, Vec<&'s Store>)>,
    pub unavailable: Vec<&'s Store>,
}

/// Probe each store's filesystem: no walk, one `statvfs` per store.
pub(crate) fn probe(stores: &[Store]) -> Probe<'_> {
    let labelled: Vec<(&str, &Path)> = stores.iter().map(|s| (s.name, s.path.as_path())).collect();
    let found = crate::host::storage::probe_paths(&labelled);
    let mut filesystems: Vec<(StorageInfo, Vec<&Store>)> = Vec::new();
    let mut unavailable = Vec::new();
    for store in stores {
        let Some(info) = found.iter().find(|info| info.label == store.name) else {
            unavailable.push(store);
            continue;
        };
        if info.total_bytes == 0 {
            unavailable.push(store);
            continue;
        }
        let key = (&info.mount_point, &info.device);
        match filesystems
            .iter_mut()
            .find(|(fs, _)| (&fs.mount_point, &fs.device) == key)
        {
            Some((_, on)) => on.push(store),
            None => filesystems.push((info.clone(), vec![store])),
        }
    }
    Probe {
        filesystems,
        unavailable,
    }
}

/// The evaluator: every probed filesystem under [`PRESSURE_FREE_PERCENT`]
/// free.
pub(crate) fn pressure<'s>(probe: &Probe<'s>) -> Vec<Pressure<'s>> {
    probe
        .filesystems
        .iter()
        .filter(|(fs, _)| {
            u128::from(fs.free_bytes) * 100
                < u128::from(fs.total_bytes) * u128::from(PRESSURE_FREE_PERCENT)
        })
        .map(|(fs, stores)| Pressure {
            storage: fs.clone(),
            stores: stores.clone(),
        })
        .collect()
}

/// The finding's lines: the filesystem, then each store on it with its
/// remedy.
pub(crate) fn describe(pressure: &Pressure<'_>) -> Vec<String> {
    let fs = &pressure.storage;
    let mut lines = vec![format!(
        "{} has {:.1}% free ({} of {}), under {PRESSURE_FREE_PERCENT}%; brokkr state there:",
        fs.mount_point.display(),
        crate::host::storage::percent(fs.free_bytes, fs.total_bytes),
        output::format_bytes(fs.free_bytes),
        output::format_bytes(fs.total_bytes),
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
                    "at least {} (could not read {})",
                    output::format_bytes(u.bytes),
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
    for (fs, on) in &probe.filesystems {
        let names: Vec<&str> = on.iter().map(|s| s.name).collect();
        writeln!(
            out,
            "{:<12} {}  {} free / {} ({:.1}%)  {}",
            "",
            fs.mount_point.display(),
            output::format_bytes(fs.free_bytes),
            output::format_bytes(fs.total_bytes),
            crate::host::storage::percent(fs.free_bytes, fs.total_bytes),
            names.join(", "),
        )?;
    }
    for store in &probe.unavailable {
        writeln!(out, "{:<12} {}: filesystem could not be read", "", store.name)?;
    }
    Ok(pressure(&probe)
        .iter()
        .map(|finding| describe(finding).join("\n"))
        .collect())
}

/// `brokkr check`'s report: a warning per filesystem under pressure, and
/// sizes left to `brokkr env`. Never fails the check.
pub(crate) fn warn_pressure(state_root: &Path) {
    let stores = state_stores(state_root);
    let probe = probe(&stores);
    for finding in pressure(&probe) {
        let mut lines = describe(&finding);
        lines.push("  sizes: brokkr env".to_owned());
        output::warn(&lines.join("\n"));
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
        let root = crate::test_scratch::scratch("health", "usage");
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

    fn info(mount: &str, free: u64, total: u64) -> StorageInfo {
        StorageInfo {
            label: String::new(),
            mount_point: mount.into(),
            device: "/dev/x".into(),
            fstype: "ext4".into(),
            options: String::new(),
            model: None,
            rotational: None,
            free_bytes: free,
            total_bytes: total,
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
        let probe = Probe {
            filesystems: vec![
                (info("/full", 9, 100), vec![&stores[0], &stores[1]]),
                (info("/roomy", 10, 100), vec![]),
            ],
            unavailable: vec![],
        };
        let found = pressure(&probe);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].storage.mount_point.as_path(), Path::new("/full"));
        let lines = describe(&found[0]);
        assert_eq!(lines.len(), 3, "{lines:?}");
    }
}
