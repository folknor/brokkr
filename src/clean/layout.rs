//! Typed project-state and cleanup layouts.
//!
//! Writers and clean need to agree on these names. A caller that creates a
//! scratch path should use the same layout method that contributes it to the
//! clean plan. Clean matches a name its writer constructed, exactly or by
//! the writer's own construction rule (a retired library `run-N`), and never
//! decodes a filename for meaning.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::config;
use crate::maintenance::ScanErrors;

/// The project-local state directory's name, relative to the project root.
pub(crate) const PROJECT_STATE_DIR: &str = ".brokkr";

const SELF_IGNORE_NAME: &str = ".gitignore";
/// The state directory's own `.gitignore`: everything in it, itself included.
const SELF_IGNORE: &[u8] = b"# Written by brokkr: per-host state.\n*\n";

/// The build ledger's directory, for [`ProjectState::build_ledger_dir`] and
/// for a build handed only the executable store it sits beside.
pub(crate) const BUILD_LEDGER_NAME: &str = "build-ledger";

/// The snapshot writer prunes to this count after a successful capture.
pub(crate) const TEST_HUNG_SNAPSHOTS_KEPT: usize = 16;

/// Where script-bench iterations make their directories under a host's
/// resolved scratch `scratch_dir` (`reference/bench-resources.md`, Placement
/// and cleanup).
pub(crate) fn bench_iterations_container(scratch_dir: &Path) -> PathBuf {
    scratch_dir.join("bench-iterations")
}

/// The project-local `.brokkr` root and its named stores. Constructing this
/// layout does no I/O, so a query can name stores on a fresh checkout.
/// Forced typed invalidation checks these names before opening them writable.
/// The `test-scratch` child is taken: the dev-only `brokkr-test-scratch`
/// allocator, a leaf crate that cannot name this layout, keeps every
/// member's test scratch there, and a sibling project's under its own
/// `.brokkr`, so no store may use that name.
#[derive(Debug, Clone)]
pub(crate) struct ProjectState {
    root: PathBuf,
}

impl ProjectState {
    pub(crate) fn new(project_root: &Path) -> Self {
        Self {
            root: project_root.join(PROJECT_STATE_DIR),
        }
    }

    /// What each build recipe last compiled from (`crate::build_ledger`).
    pub(crate) fn build_ledger_dir(&self) -> PathBuf {
        self.root.join(BUILD_LEDGER_NAME)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn self_ignore_file(&self) -> PathBuf {
        self.root.join(SELF_IGNORE_NAME)
    }

    /// Whether the directory exists and [`Self::ensure_self_ignored`] has yet
    /// to hide it from Git, so a scan made now can see files a scan after it
    /// won't.
    pub(crate) fn owes_self_ignore(&self) -> bool {
        fs::symlink_metadata(&self.root).is_ok()
            && fs::symlink_metadata(self.self_ignore_file()).is_err()
    }

    /// Publish a complete self-ignore marker. This sets up Git ignores only.
    /// Each writer still opens its own store and handles I/O there. A marker
    /// already there may be operator-owned, including an empty file or
    /// symlink, so leave its contents and location alone.
    pub(crate) fn ensure_self_ignored(&self) -> io::Result<()> {
        match fs::create_dir(&self.root) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        // Pin the directory so a change to the path cannot send the marker
        // into the target of a symlink.
        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(&self.root)?;
        let kind = dir.metadata()?.file_type();
        if kind.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "project state directory is a symlink",
            ));
        }
        if !kind.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let marker = pinned.join(SELF_IGNORE_NAME);
        match fs::symlink_metadata(&marker) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let token = brokkr_lock::RunToken::try_mint()?;
        let staging = pinned.join(format!(
            "{SELF_IGNORE_NAME}.tmp-{}-{}",
            std::process::id(),
            token.as_str()
        ));
        publish_self_ignore(&staging, &marker)
    }

    /// The retired typed results store. Nothing reads it; the state
    /// inventory reports it until the user removes it.
    pub(crate) fn results_db(&self) -> PathBuf {
        self.root.join("results.db")
    }

    /// The retired typed sidecar store, reported like [`Self::results_db`].
    pub(crate) fn sidecar_db(&self) -> PathBuf {
        self.root.join("sidecar.db")
    }

    /// `brokkr crit`'s store: criterion's home and the baseline stamps. Named
    /// `bench` because it predates the verb's rename; it keeps the name so the
    /// baselines already recorded there keep reading.
    pub(crate) fn crit_dir(&self) -> PathBuf {
        self.root.join("bench")
    }

    /// The one place inside the state root a script-bench iteration container
    /// may sit, when the host's scratch is the state root itself
    /// (`reference/bench-resources.md`, Placement and cleanup). Removed by
    /// nothing but the leases: `brokkr clean` has no name for it.
    pub(crate) fn bench_iterations_dir(&self) -> PathBuf {
        bench_iterations_container(&self.root)
    }

    pub(crate) fn check_logs_dir(&self) -> PathBuf {
        self.root.join("check-logs")
    }

    pub(crate) fn accounting_dir(&self) -> PathBuf {
        self.root.join("accounting")
    }

    pub(crate) fn check_runtime_db(&self) -> PathBuf {
        self.root.join("check-runtime.db")
    }

    /// The size warnings already given (`check_cmd::advice`).
    pub(crate) fn build_advice_file(&self) -> PathBuf {
        self.root.join("build-advice.toml")
    }

    pub(crate) fn parallel_timings_file(&self) -> PathBuf {
        self.root.join("parallel-timings.toml")
    }

    pub(crate) fn nextest_synth_file(&self) -> PathBuf {
        self.root.join("nextest-synth.toml")
    }

    pub(crate) fn nextest_sweep_env_file(&self) -> PathBuf {
        self.root.join("nextest-sweep-env.toml")
    }

    pub(crate) fn test_hung_dir(&self) -> PathBuf {
        self.root.join("test-hung")
    }

    pub(crate) fn hash_cache_file(&self) -> PathBuf {
        self.root.join("hash_cache")
    }

    /// The flock writers of [`hash_cache_file`](Self::hash_cache_file)
    /// serialise on. Empty; never removed, since a waiter may hold it open.
    pub(crate) fn hash_cache_lock_file(&self) -> PathBuf {
        self.root.join("hash_cache.lock")
    }

    /// litehtml's visual store: mechanical runs, results and approvals.
    pub(crate) fn litehtml_visual_db(&self) -> PathBuf {
        self.root.join("litehtml-visual.db")
    }

    /// sluggrs' visual store: snapshot runs, results and approvals.
    pub(crate) fn sluggrs_visual_db(&self) -> PathBuf {
        self.root.join("sluggrs-visual.db")
    }

    /// The retired verify reference cache. Keep its exact name so clean can
    /// reclaim the data the harness left under the state root.
    pub(crate) fn verify_reference_dir(&self) -> PathBuf {
        self.root.join("verify-reference")
    }

    pub(crate) fn worktrees_file(&self) -> PathBuf {
        self.root.join("worktrees.toml")
    }

    /// `brokkr build`'s immutable executable snapshots, one directory per
    /// content digest (`artifacts/<xxh128>/<name>`). Outside cargo's target
    /// dir on purpose: every name under `<target>/` is a profile name cargo
    /// may own.
    pub(crate) fn artifacts_dir(&self) -> PathBuf {
        self.root.join("artifacts")
    }

    /// `brokkr serve`'s generation directories, `serve/<name>.<token>/`: the
    /// served executables' own links and the generation's log
    /// (`crate::serve`). Kept apart from `artifacts/` so `brokkr clean`
    /// removing the snapshot store never takes a running server's files.
    pub(crate) fn serve_dir(&self) -> PathBuf {
        self.root.join("serve")
    }

    /// Declared stacks' instance pins, `stack/<stack>/<instance>/`: the peer
    /// snapshots a once step may write into config, kept for the instance's
    /// life (`crate::stack::once`). Apart from `artifacts/` for the reason
    /// `serve/` is; `brokkr clean` has no name for it, and a later full
    /// startup of the stack sweeps instances it no longer records.
    pub(crate) fn stack_dir(&self) -> PathBuf {
        self.root.join("stack")
    }

    /// Copies of the libraries of programs a command has built and not
    /// started yet, one directory per command (`crate::serve::libraries`).
    pub(crate) fn captured_libraries_dir(&self) -> PathBuf {
        self.root.join("captured-libraries")
    }

    pub(crate) fn visual_runs(&self, project: VisualProject) -> PathBuf {
        self.root.join(match project {
            VisualProject::Litehtml => "litehtml-runs",
            VisualProject::Sluggrs => "sluggrs-runs",
        })
    }

    pub(crate) fn litehtml_references(&self) -> PathBuf {
        self.root.join("litehtml-references")
    }

    pub(crate) fn litehtml(&self) -> LitehtmlLayout {
        LitehtmlLayout::new(&self.root)
    }

    /// Create `dir` (the root itself or a directory below it) and every
    /// missing directory on the way, refusing a symlink or non-directory
    /// anywhere on the chain, the root included. A checked-out tree can track
    /// `.brokkr` or a store inside it as a link, and following one would send
    /// brokkr's writes and deletions outside the checkout; maintenance and the
    /// ignore marker already refuse a linked root, so writers agree with them.
    /// Path-based: the threat is a link the checkout supplies, which is static
    /// while a command runs. Relocating state takes a bind mount.
    pub(crate) fn store_dir(&self, dir: &Path) -> io::Result<()> {
        let names = self.store_suffix(dir)?;
        let mut current = self.root.clone();
        create_real_dir(&current)?;
        for name in names {
            current.push(name);
            create_real_dir(&current)?;
        }
        Ok(())
    }

    /// Whether `dir` (the root or below it) exists as a real directory chain,
    /// creating nothing: `Ok(false)` when some directory on it is absent, an
    /// error when one is a symlink or not a directory. For callers that only
    /// enumerate or delete inside a store.
    pub(crate) fn existing_store_dir(&self, dir: &Path) -> io::Result<bool> {
        let names = self.store_suffix(dir)?;
        let mut current = self.root.clone();
        if !real_dir(&current)? {
            return Ok(false);
        }
        for name in names {
            current.push(name);
            if !real_dir(&current)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// [`existing_store_dir`](Self::existing_store_dir) for a caller handed
    /// the state root's path rather than the layout.
    pub(crate) fn existing_store_dir_under(state_root: &Path, dir: &Path) -> io::Result<bool> {
        Self {
            root: state_root.to_path_buf(),
        }
        .existing_store_dir(dir)
    }

    fn store_suffix<'p>(&self, dir: &'p Path) -> io::Result<Vec<&'p std::ffi::OsStr>> {
        let outside = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is not a directory below {}",
                    crate::output::path(dir),
                    crate::output::path(&self.root)
                ),
            )
        };
        let rest = dir.strip_prefix(&self.root).map_err(|_| outside())?;
        rest.components()
            .map(|component| match component {
                std::path::Component::Normal(name) => Ok(name),
                _ => Err(outside()),
            })
            .collect()
    }
}

/// [`ProjectState::store_dir`] for a writer handed the state root's path
/// rather than the layout.
pub(crate) fn store_dir_under(state_root: &Path, dir: &Path) -> io::Result<()> {
    ProjectState {
        root: state_root.to_path_buf(),
    }
    .store_dir(dir)
}

fn store_link_error(path: &Path, kind: fs::FileType) -> io::Error {
    let what = if kind.is_symlink() {
        "is a symlink; brokkr state directories must be real directories"
    } else {
        "is not a directory"
    };
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} {what}", crate::output::path(path)),
    )
}

/// `Ok(false)` when absent; an error when present but not a real directory.
fn real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(meta) => Err(store_link_error(path, meta.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn create_real_dir(path: &Path) -> io::Result<()> {
    if real_dir(path)? {
        return Ok(());
    }
    match fs::create_dir(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    if real_dir(path)? {
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::NotFound))
    }
}

/// Linking publishes the complete inode and keeps any marker that appeared
/// during setup. The shared replacement writer overwrites its destination.
fn publish_self_ignore(staging: &Path, marker: &Path) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staging)?;
    let result = file.write_all(SELF_IGNORE).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| match fs::hard_link(staging, marker) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    });
    let cleanup = fs::remove_file(staging);
    result.and(cleanup)
}

/// The two visual commands own independent artifact trees.
#[derive(Clone, Copy)]
pub(crate) enum VisualProject {
    Litehtml,
    Sluggrs,
}

#[derive(Debug, Clone)]
pub(crate) struct LitehtmlLayout {
    prepare_cache: PathBuf,
    capture_staging: PathBuf,
}

impl LitehtmlLayout {
    fn new(state_root: &Path) -> Self {
        Self {
            prepare_cache: state_root.join("prepare-cache"),
            capture_staging: state_root.join("litehtml-capture"),
        }
    }

    pub(crate) fn prepare_cache(&self) -> &Path {
        &self.prepare_cache
    }

    /// Retired capture staging, listed here so clean can reclaim its leftovers.
    pub(crate) fn capture_staging(&self) -> &Path {
        &self.capture_staging
    }
}

/// The per-mode ingest output directories the retired nidhogg `nid-ingest`
/// and `suite nidhogg` left in scratch, a whole ingested store each when a
/// run failed. These exact names let `brokkr clean` reclaim those stores.
pub(crate) struct NidhoggLayout<'a> {
    paths: &'a config::ResolvedPaths,
}

impl<'a> NidhoggLayout<'a> {
    pub(crate) fn new(paths: &'a config::ResolvedPaths) -> Self {
        Self { paths }
    }

    pub(crate) fn ingest_outputs(&self) -> [PathBuf; 3] {
        ["run", "bench", "hotpath"]
            .map(|mode| self.paths.scratch_dir.join(format!("{mode}-ingest-output")))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PbfhoggFileKind {
    Pbf,
    Osc,
    Text,
}

/// The retired pbfhogg commands' known scratch outputs, kept for cleanup;
/// arbitrary `.pbf`/`.osc.gz` files in scratch are not targets.
pub(crate) struct PbfhoggLayout<'a> {
    pub(super) skipped: BTreeSet<String>,
    paths: &'a config::ResolvedPaths,
}

/// Validate the complete spelling before joining. Components alone would
/// discard trailing slashes and dot segments.
#[derive(Debug)]
struct ScratchName(String);

impl ScratchName {
    fn new(name: String) -> Result<Self, String> {
        if crate::reservations::one_component(&name) {
            Ok(Self(name))
        } else {
            Err(name)
        }
    }

    fn under(self, scratch: &Path) -> PathBuf {
        scratch.join(self.0)
    }
}

impl<'a> PbfhoggLayout<'a> {
    pub(crate) fn new(paths: &'a config::ResolvedPaths) -> Self {
        Self {
            paths,
            skipped: BTreeSet::new(),
        }
    }

    /// The retired verify harness's exact output path under Cargo's resolved
    /// target directory. Clean still reclaims it from there.
    pub(crate) fn verify_output(target_dir: &Path) -> PathBuf {
        target_dir.join(crate::target_namespace::VERIFY)
    }

    pub(crate) fn scratch(&self) -> &Path {
        &self.paths.scratch_dir
    }

    pub(crate) fn fixed_scratch_file(scratch_dir: &Path, name: &str) -> PathBuf {
        scratch_dir.join(name)
    }

    pub(crate) fn command_output_file(
        scratch_dir: &Path,
        prefix: &str,
        command: &str,
        kind: PbfhoggFileKind,
    ) -> PathBuf {
        let extension = match kind {
            PbfhoggFileKind::Pbf => "osm.pbf",
            PbfhoggFileKind::Osc => "osc.gz",
            PbfhoggFileKind::Text => "txt",
        };
        scratch_dir.join(format!("{prefix}-{command}-output.{extension}"))
    }

    /// `<scratch>/library`: the run directories the retired `brokkr library`
    /// left, one `<scenario>/run-N/` each. Nothing writes them now;
    /// `brokkr clean` still sweeps them.
    pub(crate) fn library_runs(scratch_dir: &Path) -> PathBuf {
        scratch_dir.join("library")
    }

    /// Scenario directories under the retired library root, in name order:
    /// the names its writer accepted, one UTF-8 component, not dot-led.
    pub(crate) fn library_scenarios(&self, scan: &mut ScanErrors) -> Vec<PathBuf> {
        Self::listed(&Self::library_runs(self.scratch()), scan, |name| {
            name.to_str().is_some_and(is_library_scenario)
        })
    }

    /// Run directories for one scenario, in name order: `run-N` exactly as
    /// the writer formatted a positive run number.
    pub(crate) fn library_dirs(dir: &Path, scan: &mut ScanErrors) -> Vec<PathBuf> {
        Self::listed(dir, scan, |name| name.to_str().is_some_and(is_library_run))
    }

    fn listed(
        dir: &Path,
        scan: &mut ScanErrors,
        matches: impl Fn(&std::ffi::OsStr) -> bool,
    ) -> Vec<PathBuf> {
        let Some(entries) = scan.read_dir(dir, dir) else {
            return Vec::new();
        };
        let mut found = scan.matching_dirs(dir, entries, matches);
        found.sort();
        found
    }

    pub(crate) fn multi_extract_dir(scratch_dir: &Path) -> PathBuf {
        scratch_dir.join("multi-extract")
    }

    fn geocode_dir(dataset: &str) -> Result<ScratchName, String> {
        ScratchName::new(format!("geocode-{dataset}"))
    }

    fn merged_pbf_cache(
        pbf_path: &Path,
        snapshot_key: &str,
        osc_seq: &str,
    ) -> Result<ScratchName, String> {
        let stem = pbf_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("input");
        ScratchName::new(format!(
            "{stem}-snap{snapshot_key}-osc{osc_seq}-bench-merged.osm.pbf"
        ))
    }

    pub(crate) fn scratch_files(&mut self) -> Vec<PathBuf> {
        const PBF_COMMANDS: &[&str] = &[
            "sort",
            "cat",
            "tags-filter",
            "getid",
            "getparents",
            "renumber",
            "apply-changes",
            "add-locations-to-ways",
            "time-filter",
            "repack",
            "degrade",
            "extract",
        ];
        const OSC_COMMANDS: &[&str] = &["tags-filter", "merge-changes", "diff", "diff-snapshots"];
        const TEXT_COMMANDS: &[&str] = &["diff", "diff-snapshots"];

        let scratch_dir = &self.paths.scratch_dir;
        let mut files = BTreeSet::new();
        // The retired typed commands did not create a `.pbfhogg-external-join-*`
        // directory, so clean does not reclaim that unconstructed namespace.
        for name in [
            "bench-merge-output.osm.pbf",
            "bench-blob-filter-output.osm.pbf",
            "bench-osmium-altw-output.osm.pbf",
            "multi-extract-config.json",
        ] {
            files.insert(Self::fixed_scratch_file(scratch_dir, name));
        }
        for prefix in ["bench", "hotpath"] {
            for command in PBF_COMMANDS {
                files.insert(Self::command_output_file(
                    scratch_dir,
                    prefix,
                    command,
                    PbfhoggFileKind::Pbf,
                ));
            }
            for command in OSC_COMMANDS {
                files.insert(Self::command_output_file(
                    scratch_dir,
                    prefix,
                    command,
                    PbfhoggFileKind::Osc,
                ));
            }
            for command in TEXT_COMMANDS {
                files.insert(Self::command_output_file(
                    scratch_dir,
                    prefix,
                    command,
                    PbfhoggFileKind::Text,
                ));
            }
        }

        self.add_merged_pbf_caches(&mut files);
        files.into_iter().collect()
    }

    pub(crate) fn scratch_dirs(&mut self) -> Vec<PathBuf> {
        let scratch_dir = &self.paths.scratch_dir;
        let mut dirs = BTreeSet::new();
        // The fixed-name private directory an older brokkr gave pbfhogg
        // children, beside their outputs: on a host that ran one, a killed
        // child's staging there can be a whole PBF. Today's per-launch ones
        // go with their leases (`crate::reservations`), not from here.
        dirs.insert(scratch_dir.join(".brokkr-pbfhogg"));
        dirs.insert(self.paths.data_dir.join(".brokkr-pbfhogg"));
        dirs.insert(Self::multi_extract_dir(scratch_dir));
        for dataset in self.paths.datasets.keys() {
            Self::add_candidate(
                scratch_dir,
                &mut dirs,
                &mut self.skipped,
                Self::geocode_dir(dataset),
            );
        }
        dirs.into_iter().collect()
    }

    /// The merged-PBF cache names constructed from configured entries. A
    /// name that reaches a configured input is not dropped here: clean holds
    /// every candidate against the inputs by identity before removing it.
    fn add_merged_pbf_caches(&mut self, files: &mut BTreeSet<PathBuf>) {
        let sources = self
            .paths
            .datasets
            .values()
            .flat_map(config::Dataset::legacy_merge_sources);
        for (snapshot, pbf, seq) in sources {
            Self::add_candidate(
                &self.paths.scratch_dir,
                files,
                &mut self.skipped,
                Self::merged_pbf_cache(pbf, snapshot, seq.as_str()),
            );
        }
    }

    fn add_candidate(
        scratch: &Path,
        paths: &mut BTreeSet<PathBuf>,
        skipped: &mut BTreeSet<String>,
        name: Result<ScratchName, String>,
    ) {
        match name {
            Ok(name) => {
                paths.insert(name.under(scratch));
            }
            Err(name) => {
                skipped.insert(name);
            }
        }
    }
}

/// A scenario name the retired library's artefact writer accepted.
fn is_library_scenario(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0'])
}

/// `run-N` as the retired writer formatted it: a positive `i64` in canonical
/// decimal, no sign and no leading zero.
fn is_library_run(name: &str) -> bool {
    name.strip_prefix("run-").is_some_and(|n| {
        !n.starts_with('0')
            && n.bytes().all(|b| b.is_ascii_digit())
            && n.parse::<i64>().is_ok_and(|n| n > 0)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn configured_outputs_are_direct_scratch_children() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "scratch_names");
        let scratch = root.join("scratch");
        std::fs::create_dir_all(scratch.join("geocode-west")).unwrap();
        std::fs::create_dir_all(root.join("archive")).unwrap();
        let cache = |seq: &str| PbfhoggLayout::merged_pbf_cache(Path::new("west.pbf"), "base", seq);
        for key in [
            "west/../../archive",
            "west/tiles",
            "west/",
            "west/.",
            "a\0b",
        ] {
            assert!(PbfhoggLayout::geocode_dir(key).is_err());
            assert!(cache(key).is_err());
        }
        for key in ["west-east", "04705", "older.key", ".."] {
            for name in [PbfhoggLayout::geocode_dir(key), cache(key)] {
                assert_eq!(
                    name.unwrap().under(&scratch).parent(),
                    Some(scratch.as_path())
                );
            }
        }
    }

    #[test]
    fn library_names_match_what_the_retired_writer_made() {
        for run in ["run-1", "run-42", "run-9223372036854775807"] {
            assert!(is_library_run(run), "{run}");
        }
        for other in [
            "run-0",
            "run-01",
            "run-+1",
            "run--1",
            "run-",
            "run-9223372036854775808",
            "run-1x",
            "keep",
        ] {
            assert!(!is_library_run(other), "{other}");
        }
        assert!(is_library_scenario("osm-roundtrip"));
        for other in ["", ".hidden", "a\\b"] {
            assert!(!is_library_scenario(other), "{other:?}");
        }
    }

    /// The state directory ignores itself, and a `.gitignore` already there,
    /// written by brokkr or by hand, is never rewritten.
    #[test]
    fn the_state_directory_ignores_itself_once() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "self_ignore");
        let state = ProjectState::new(&root);
        state.ensure_self_ignored().unwrap();
        let ignore = state.self_ignore_file();
        assert_eq!(fs::read(&ignore).unwrap(), SELF_IGNORE);
        for custom in [b"custom\n".as_slice(), b"".as_slice()] {
            fs::write(&ignore, custom).unwrap();
            state.ensure_self_ignored().unwrap();
            assert_eq!(fs::read(&ignore).unwrap(), custom);
        }
        assert_eq!(fs::read_dir(state.root()).unwrap().count(), 1);
    }

    #[test]
    fn marker_publication_preserves_a_destination_that_appeared_first() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "self_ignore_collision");
        let marker = root.join(SELF_IGNORE_NAME);
        let staging = root.join("staged");
        let missing = root.join("missing");
        std::os::unix::fs::symlink(&missing, &marker).unwrap();
        publish_self_ignore(&staging, &marker).unwrap();
        assert_eq!(fs::read_link(marker).unwrap(), missing);
        assert!(!missing.exists());
        assert!(!staging.exists());
    }

    #[test]
    fn marker_setup_leaves_a_symlinked_state_directory_alone() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "self_ignore_symlink");
        let state = ProjectState::new(&root);
        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.root()).unwrap();
        let err = state.ensure_self_ignored().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_link(state.root()).unwrap(), elsewhere);
        assert_eq!(fs::read_dir(elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_store_directory_chain_is_created_real_and_never_through_a_link() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "store_dir");
        let state = ProjectState::new(&root);
        let stamps = state.crit_dir().join("stamps");
        assert!(!state.existing_store_dir(&stamps).unwrap());
        state.store_dir(&stamps).unwrap();
        assert!(fs::symlink_metadata(&stamps).unwrap().is_dir());
        assert!(state.existing_store_dir(&stamps).unwrap());
        state.store_dir(&stamps).unwrap();

        // A link in the middle of the chain is refused and nothing is made
        // through it.
        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::remove_dir(&stamps).unwrap();
        fs::remove_dir(state.crit_dir()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.crit_dir()).unwrap();
        assert_eq!(
            state.store_dir(&stamps).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(state.existing_store_dir(&stamps).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

        // So is a linked root, for the root itself and below it.
        fs::remove_file(state.crit_dir()).unwrap();
        fs::remove_dir(state.root()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.root()).unwrap();
        assert!(state.store_dir(state.root()).is_err());
        assert!(state.store_dir(&state.check_logs_dir()).is_err());
        assert!(state.existing_store_dir(state.root()).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_store_directory_outside_the_root_or_climbing_out_is_refused() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "store_dir_outside");
        let state = ProjectState::new(&root);
        for dir in [root.join("other"), state.root().join("..").join("other")] {
            assert_eq!(
                state.store_dir(&dir).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(!root.join("other").exists());
    }

    #[test]
    fn failed_marker_publication_removes_its_staging_file() {
        let root = crate::test_scratch::SCRATCH.dir("layout", "self_ignore_publish_failure");
        let staging = root.join("staged");
        let marker = root.join("missing").join(SELF_IGNORE_NAME);
        let err = publish_self_ignore(&staging, &marker).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }
}
