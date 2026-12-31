//! Store maintenance: removing what killed brokkr commands left, once per
//! fresh hold, before the acquiring command runs.
//!
//! Each store names its own leftovers. Only locked commands write them, so a
//! fresh exclusive hold proves that their writers have stopped. A reservation
//! claim also excludes bench children that can outlive that hold. Dispatch
//! consumes its [`MaintenancePhase`] here before it creates new entries.
//!
//! `docs/commands/clean.md` lists the swept stores and their boundaries.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::fs::{self, FileType, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::clean::layout::ProjectState;
use crate::error::DevError;
use crate::launch;
use crate::lockfile::MaintenancePhase;
use crate::output;

#[derive(Clone, Copy, Default)]
pub(crate) struct Outcome {
    pub(crate) reported: bool,
    pub(crate) failures: usize,
}

/// Run every store's maintenance, consuming the phase. `state_root` is the
/// project whose `.brokkr` is maintained; the per-user stores are maintained
/// regardless. Explicit clean also reclaims obsolete helper copies. Only explicit
/// clean counts removal errors toward its exit status.
pub(crate) fn run(
    console: &ConsoleSession,
    _phase: MaintenancePhase<'_>,
    state_root: Option<&Path>,
    clean: bool,
) -> Result<Outcome, DevError> {
    crate::shutdown::check_stop()?;
    // Run the explicit lease sweep before a maintenance mutation can reclaim
    // a lease incidentally. Count this output in clean's final summary.
    let leases_reported = clean && crate::reservations::reclaim(console);
    if let Some(root) = state_root {
        crate::snapshots::expire(console, &ProjectState::new(root));
    }
    sweep(
        console,
        clean,
        leases_reported,
        |visit| scan_stores(state_root, clean, visit),
        crate::shutdown::should_unwind,
        |path, kind| {
            let claim = crate::reservations::Mutation::claim(console, &[&path.report], &[])?;
            claim.check_entry_at(&path.report, &path.lookup)?;
            if kind.is_dir() {
                claim.remove_dir_all(&path.report)
            } else {
                claim.remove_file(&path.report)
            }
        },
    )
}

fn sweep(
    console: &ConsoleSession,
    clean: bool,
    leases_reported: bool,
    enumerate: impl FnOnce(VisitCandidate<'_>) -> ScanErrors,
    mut stopping: impl FnMut() -> bool,
    mut remove: impl FnMut(&Location, FileType) -> io::Result<()>,
) -> Result<Outcome, DevError> {
    let mut interrupted = false;
    let mut failures = 0;
    let mut removed = 0;
    let mut obsolete_helpers = 0;
    let mut kept = false;
    let scan = enumerate(&mut |path, kind, candidate| {
        if interrupted || stopping() {
            interrupted = true;
            return;
        }
        // Removing these paths after the hold drops would permit another
        // writer to reuse a name. Moving deletion outside the hold needs a
        // separate disposal namespace. The remover counts what it frees, so
        // no second walk measures it.
        match remove(path, kind) {
            Ok(()) => match candidate {
                Candidate::Leftover => removed += 1,
                Candidate::ObsoleteHelper => obsolete_helpers += 1,
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if crate::reservations::is_refusal(&e) => {
                kept = true;
                let message = format!("kept {}: {e}", output::path(&path.report));
                if clean {
                    console.warn(&message);
                } else {
                    console.detail(&message);
                }
            }
            Err(e) => {
                failures += 1;
                console.warn(&format!(
                    "could not remove {}: {e}",
                    output::path(&path.report),
                ));
            }
        }
    });
    if clean {
        // Explicit clean says so, and the scan's gap stands in for its
        // "nothing to clean" claim.
        scan.report("maintenance scan", |message| console.warn(message));
    } else {
        // Run log only: an unreadable directory would repeat on every hold.
        scan.report("maintenance scan", |message| console.detail(message));
    }
    if removed > 0 {
        console.run_msg(&format!(
            "removed {} a killed brokkr left",
            output::count(removed, "leftover"),
        ));
    }
    if obsolete_helpers > 0 {
        console.run_msg(&format!(
            "removed {}",
            output::count(obsolete_helpers, "obsolete launch helper directory"),
        ));
    }
    if interrupted || stopping() {
        return Err(DevError::Interrupted);
    }
    Ok(Outcome {
        reported: leases_reported
            || removed > 0
            || obsolete_helpers > 0
            || (clean && (kept || scan.incomplete())),
        failures,
    })
}

/// Count entries maintenance would inspect. A fresh hold is what proves the
/// writers have stopped, so a lockless preview cannot call them leftovers.
pub(crate) fn preview(console: &ConsoleSession, state_root: &Path) {
    let mut found = 0;
    let mut obsolete_helpers = 0;
    scan_stores(
        Some(state_root),
        true,
        &mut |_, _, candidate| match candidate {
            Candidate::Leftover => found += 1,
            Candidate::ObsoleteHelper => obsolete_helpers += 1,
        },
    )
    .report("maintenance scan", |message| console.dry_run_msg(message));
    if found > 0 {
        console.dry_run_msg(&format!(
            "found {} matching the maintenance sweep (a fresh hold establishes which are left over)",
            output::count(found, "entry"),
        ));
    }
    if obsolete_helpers > 0 {
        console.dry_run_msg(&format!(
            "found {}",
            output::count(obsolete_helpers, "obsolete launch helper directory"),
        ));
    }
}

/// Recover a writer's staged regular files through the same pinned scanner.
/// The launch helper calls this while holding the helper cache's publication
/// flock, which serializes the helper writers even without a command hold.
pub(crate) fn recover_files(
    console: &ConsoleSession,
    publication: &launch::helper::Publication<'_>,
    identify: impl FnOnce(&mut Scan<'_>, &Location),
) -> ScanErrors {
    let mut remove = |path: &Location, kind: FileType, _: Candidate| {
        if kind.is_file()
            && let Err(e) = fs::remove_file(&path.lookup) // gate: writer's own staging file
            && e.kind() != io::ErrorKind::NotFound
        {
            console.warn(&format!(
                "could not remove {}: {e}",
                output::path(&path.report)
            ));
        }
    };
    let mut scan = Scan {
        candidate: &mut remove,
        errors: ScanErrors::default(),
    };
    identify(&mut scan, &Location::new(publication.root()));
    scan.errors
}

#[derive(Clone, Copy)]
pub(crate) enum Candidate {
    Leftover,
    ObsoleteHelper,
}

type VisitCandidate<'a> = &'a mut dyn FnMut(&Location, FileType, Candidate);

fn scan_stores(
    state_root: Option<&Path>,
    clean: bool,
    candidate: VisitCandidate<'_>,
) -> ScanErrors {
    scan_in(
        crate::user_dirs::brokkr_state_dir()
            .map(|dir| dir.join("harness"))
            .as_deref(),
        crate::user_dirs::launch_dir().as_deref(),
        state_root,
        clean,
        candidate,
    )
}

fn scan_in(
    harness: Option<&Path>,
    launch: Option<&Path>,
    state_root: Option<&Path>,
    clean: bool,
    candidate: VisitCandidate<'_>,
) -> ScanErrors {
    let mut scan = Scan {
        candidate,
        errors: ScanErrors::default(),
    };
    if let Some(harness) = harness {
        scan.matching(
            &Location::new(harness),
            Candidate::Leftover,
            |name, kind| kind.is_dir() && is_session_dir_name(name),
        );
    }
    if let Some(launch) = launch {
        scan.open_dir(&Location::new(launch), |scan, launch| {
            launch::scan_leftovers(scan, launch);
            if clean {
                launch::helper::scan_obsolete(scan, launch);
            }
        });
    }
    if let Some(root) = state_root {
        let state = ProjectState::new(root);
        let synth = state.nextest_synth_file();
        let sweep = state.nextest_sweep_env_file();
        let artifacts = state.artifacts_dir();
        let ledger = state.build_ledger_dir();
        scan.entries(
            &Location::new(state.root()),
            |name, kind| {
                if kind.is_dir() {
                    return [&artifacts, &ledger]
                        .iter()
                        .any(|dir| dir.file_name() == Some(OsStr::new(name)));
                }
                kind.is_file()
                    && [&synth, &sweep]
                        .iter()
                        .any(|base| crate::check_cmd::is_generated_config_name(base, name))
            },
            |scan, path, _, kind| {
                if path.report == ledger {
                    scan.entries(
                        path,
                        |name, kind| kind.is_file() && crate::build_ledger::is_stage(name),
                        |scan, file, _, kind| (scan.candidate)(file, kind, Candidate::Leftover),
                    );
                } else if kind.is_dir() {
                    scan_artifacts(scan, path);
                } else {
                    (scan.candidate)(path, kind, Candidate::Leftover);
                }
            },
        );
    }
    scan.errors
}

fn scan_artifacts(scan: &mut Scan<'_>, artifacts: &Location) {
    scan.entries(
        artifacts,
        |name, kind| {
            (kind.is_file() && crate::runnables::is_staging_copy_name(name))
                || (kind.is_dir() && crate::runnables::is_snapshot_dir_name(name))
        },
        |scan, path, _, kind| {
            if kind.is_file() {
                (scan.candidate)(path, kind, Candidate::Leftover);
            } else {
                // Earlier launchers have no user-wide index. Recover them
                // beside each snapshot when this project takes a hold.
                launch::probed::scan_snapshot_peers(scan, path);
            }
        },
    );
}

/// A path below a pinned directory, with its original spelling for messages.
pub(crate) struct Location {
    lookup: PathBuf,
    report: PathBuf,
}

impl Location {
    fn new(path: &Path) -> Self {
        Self {
            lookup: path.to_path_buf(),
            report: path.to_path_buf(),
        }
    }

    pub(crate) fn join(&self, name: &str) -> Self {
        Self {
            lookup: self.lookup.join(name),
            report: self.report.join(name),
        }
    }
}

pub(crate) struct Scan<'a> {
    candidate: VisitCandidate<'a>,
    errors: ScanErrors,
}

impl Scan<'_> {
    pub(crate) fn matching(
        &mut self,
        dir: &Location,
        candidate: Candidate,
        matches: impl Fn(&str, FileType) -> bool,
    ) {
        self.entries(dir, matches, |scan, path, _, kind| {
            (scan.candidate)(path, kind, candidate);
        });
    }

    pub(crate) fn named_directories(&mut self, parent: &Location, names: &[&str]) {
        self.open_dir(parent, |scan, parent| {
            for name in names {
                let path = parent.join(name);
                match fs::symlink_metadata(&path.lookup) {
                    Ok(meta) if meta.is_dir() => {
                        (scan.candidate)(&path, meta.file_type(), Candidate::Leftover);
                    }
                    Ok(_) => {}
                    Err(e) => scan.errors.entry(&path.report, e),
                }
            }
        });
    }

    fn open_dir(&mut self, dir: &Location, visit: impl FnOnce(&mut Self, &Location)) {
        let handle = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&dir.lookup)
        {
            Ok(handle) => handle,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                self.errors.directory("cannot open", &dir.report, e);
                return;
            }
        };
        let pinned = Location {
            lookup: PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd())),
            report: dir.report.clone(),
        };
        // Every descent opens without following the final component and uses
        // the opened parent for all lookups, including subsequent removal.
        visit(self, &pinned);
    }

    pub(crate) fn entries(
        &mut self,
        dir: &Location,
        matches: impl Fn(&str, FileType) -> bool,
        mut visit: impl FnMut(&mut Self, &Location, &str, FileType),
    ) {
        self.open_dir(dir, |scan, pinned| {
            let entries = match fs::read_dir(&pinned.lookup) {
                Ok(entries) => entries,
                Err(e) => {
                    // The directory is already open. ENOENT here can mean
                    // procfs is unavailable, so it is a failed scan too.
                    scan.errors.directory("cannot list", &dir.report, e);
                    return;
                }
            };
            // Finish the listing before recovery changes the directory. Keep
            // only candidates and descent points. A cutoff could strand a
            // matching entry on every run, depending on directory order.
            let mut found = Vec::new();
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        scan.errors
                            .entry_at("cannot read an entry in", &dir.report, e);
                        continue;
                    }
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                match entry.file_type() {
                    Ok(kind) if matches(name, kind) => found.push((name.to_owned(), kind)),
                    Ok(_) => {}
                    Err(e) => scan.errors.entry(&dir.report.join(name), e),
                }
            }
            for (name, kind) in found {
                visit(scan, &pinned.join(&name), &name, kind);
            }
        });
    }
}

/// Missing directories are skipped. Keep successful observations when a
/// directory cannot be opened or its listing is partial.
#[derive(Default)]
pub(crate) struct ScanErrors {
    directories: usize,
    entries: usize,
    first: Option<DevError>,
}

impl ScanErrors {
    pub(crate) fn read_dir(&mut self, lookup: &Path, report: &Path) -> Option<fs::ReadDir> {
        match fs::read_dir(lookup) {
            Ok(entries) => Some(entries),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                self.directory("cannot list", report, e);
                None
            }
        }
    }

    fn directory(&mut self, action: &'static str, path: &Path, error: io::Error) {
        self.directories += 1;
        self.remember(action, path, error);
    }

    pub(crate) fn entry(&mut self, path: &Path, error: io::Error) {
        if error.kind() != io::ErrorKind::NotFound {
            self.entry_at("cannot inspect", path, error);
        }
    }

    fn entry_at(&mut self, action: &'static str, path: &Path, error: io::Error) {
        self.entries += 1;
        self.remember(action, path, error);
    }

    /// Finish reading a shallow listing before the caller can remove entries.
    /// Retain only directories whose names belong to the caller's namespace.
    pub(crate) fn matching_dirs(
        &mut self,
        dir: &Path,
        entries: fs::ReadDir,
        matches: impl Fn(&OsStr) -> bool,
    ) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.entry_at("cannot read an entry in", dir, e);
                    continue;
                }
            };
            if matches(&entry.file_name()) {
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => found.push(entry.path()),
                    Ok(_) => {}
                    Err(e) => self.entry(&entry.path(), e),
                }
            }
        }
        found
    }

    fn remember(&mut self, action: &'static str, path: &Path, error: io::Error) {
        if self.first.is_none() {
            self.first = Some(DevError::io_at(action, path, error));
        }
    }

    pub(crate) fn incomplete(&self) -> bool {
        self.first.is_some()
    }

    pub(crate) fn report(&self, subject: &str, write: impl FnOnce(&str)) {
        if let Some(error) = &self.first {
            write(&format!(
                "{subject} incomplete ({} and {}), first failure: {error}",
                output::count(self.directories, "directory failure"),
                output::count(self.entries, "entry failure"),
            ));
        }
    }
}

/// The retired test runner left one PID-NANOS-N directory per session.
fn is_session_dir_name(name: &str) -> bool {
    name.split_once('-').is_some_and(|(pid, rest)| {
        !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && is_number_pair(rest)
    })
}

/// `A-B` for two non-empty runs of ASCII digits: the PID and sequence or
/// timestamp tail the stores put in their leftover names.
pub(crate) fn is_number_pair(text: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    text.split_once('-')
        .is_some_and(|(a, b)| digits(a) && digits(b))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_stops_after_one_removal_and_counts_unlink_errors() {
        let root = crate::test_scratch::SCRATCH.dir("maintenance", "removals");
        let state = ProjectState::new(&root);
        fs::create_dir_all(state.root()).unwrap();
        let first = state.root().join("nextest-synth.9-2.toml");
        let second = state.root().join("nextest-synth.9-3.toml");
        for file in [&first, &second] {
            fs::write(file, b"x").unwrap();
        }
        let console = &ConsoleSession::new();
        let stopped = std::cell::Cell::new(false);
        let result = sweep(
            console,
            true,
            false,
            |visit| scan_in(None, None, Some(&root), true, visit),
            || stopped.get(),
            |path, _| {
                fs::remove_file(&path.lookup)?;
                stopped.set(true);
                Ok(())
            },
        );
        assert!(matches!(result, Err(DevError::Interrupted)));
        assert_ne!(first.exists(), second.exists());

        for clean in [true, false] {
            let outcome = sweep(
                console,
                clean,
                false,
                |visit| scan_in(None, None, Some(&root), clean, visit),
                || false,
                |_, _| Err(io::ErrorKind::PermissionDenied.into()),
            )
            .unwrap();
            assert_eq!(outcome.failures, 1);
            assert!(!outcome.reported);
        }
    }

    fn candidates_in(
        harness: Option<&Path>,
        launch: Option<&Path>,
        state_root: Option<&Path>,
    ) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        scan_in(harness, launch, state_root, false, &mut |path, _, _| {
            paths.push(path.report.clone());
        });
        paths
    }

    /// Each store recognises exactly the names it makes.
    #[test]
    fn each_store_recognises_only_its_own_leftover_names() {
        use super::is_session_dir_name as session;
        use crate::check_cmd::is_generated_config_name as config;
        use crate::runnables::is_staging_copy_name as staging;
        let synth = ProjectState::new(Path::new("/s")).nextest_synth_file();
        let synth = synth.as_path();

        assert!(session("4242-1730000000000000000-0"));
        assert!(!session("4242-17300"));
        assert!(!session("lock"));
        assert!(config(synth, "nextest-synth.4242-3.toml"));
        assert!(!config(synth, "nextest-synth.toml"));
        assert!(!config(synth, "nextest-sweep-env.4242-3.toml"));
        assert!(staging(".staging-4242-pbfhogg"));
        assert!(!staging(".staging-x-pbfhogg"));
        assert!(!staging(".staging-4242-"));
        assert!(!staging("0123abcd"));
    }

    /// Only the named leftovers are found; a user's file beside them is not.
    #[test]
    fn leftovers_are_found_by_name_in_their_stores_only() {
        let root = crate::test_scratch::SCRATCH.dir("maintenance", "leftovers");
        let state = ProjectState::new(&root);
        std::fs::create_dir_all(state.artifacts_dir()).unwrap();
        std::fs::write(state.artifacts_dir().join(".staging-9-tool"), b"x").unwrap();
        std::fs::write(state.root().join("nextest-synth.9-2.toml"), b"x").unwrap();
        std::fs::write(state.root().join("notes.toml"), b"x").unwrap();
        let ledger = state.build_ledger_dir();
        fs::create_dir(&ledger).unwrap();
        let key = crate::preflight::bytes_digest(b"recipe");
        let old = ledger.join(format!("{key}.tmp-9"));
        let stage = ledger.join(format!(".{key}.json.tmp-9-0"));
        for file in [
            old.clone(),
            stage.clone(),
            ledger.join(format!("{key}.json")),
            ledger.join(format!(".{key}.json.tmp-9-0.extra")),
            ledger.join("notes.tmp-9"),
        ] {
            fs::write(file, b"x").unwrap();
        }
        let mut found = candidates_in(None, None, Some(&root));
        found.sort();
        let mut expected = vec![
            old,
            stage,
            state.artifacts_dir().join(".staging-9-tool"),
            state.root().join("nextest-synth.9-2.toml"),
        ];
        expected.sort();
        assert_eq!(found, expected);
    }

    #[test]
    fn file_writers_only_nominate_regular_files_for_removal_and_preview() {
        let root = crate::test_scratch::SCRATCH.dir("maintenance", "file_types");
        let state = ProjectState::new(&root);
        let artifacts = state.artifacts_dir();
        fs::create_dir_all(&artifacts).unwrap();
        let config = state.root().join("nextest-synth.9-2.toml");
        let copy = artifacts.join(".staging-9-0");
        for file in [&config, &copy] {
            fs::write(file, b"partial").unwrap();
        }
        for dir in [
            state.root().join("nextest-sweep-env.9-3.toml"),
            artifacts.join(".staging-9-1"),
        ] {
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("mine"), b"data").unwrap();
        }
        std::os::unix::fs::symlink(&config, artifacts.join(".staging-9-2")).unwrap();
        for clean in [false, true] {
            let mut found = Vec::new();
            let errors = scan_in(None, None, Some(&root), clean, &mut |path, kind, _| {
                assert!(kind.is_file());
                found.push(path.report.clone());
            });
            assert!(!errors.incomplete());
            found.sort();
            assert_eq!(found, [copy.clone(), config.clone()]);
        }
    }

    #[test]
    fn the_candidate_scan_leaves_session_and_launch_entries_in_place() {
        let root = crate::test_scratch::SCRATCH.dir("maintenance", "candidate_scan");
        let harness = root.join("harness");
        let session = harness.join("4242-1730000000000000000-0");
        let launch = root.join("launch");
        let plan = launch.join("plans/plan");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(launch.join("plans")).unwrap();
        std::fs::write(&plan, b"plan").unwrap();

        assert_eq!(
            candidates_in(Some(&harness), Some(&launch), None),
            vec![session.clone(), plan.clone()]
        );
        assert!(session.is_dir());
        assert_eq!(std::fs::read(plan).unwrap(), b"plan");
        assert!(!launch.join("probes").exists());
    }

    #[test]
    fn an_unopenable_store_keeps_its_path_and_cause() {
        let root = crate::test_scratch::SCRATCH.dir("maintenance", "unopenable_store");
        let harness = root.join("harness");
        std::fs::write(&harness, b"not a directory").unwrap();

        let scan = scan_in(Some(&harness), None, None, false, &mut |_, _, _| {});
        assert!(matches!(
            scan.first,
            Some(DevError::IoContext { action, path: Some(path), source })
                if action == "cannot open"
                    && path == harness
                    && source.raw_os_error() == Some(libc::ENOTDIR)
        ));
    }
}
