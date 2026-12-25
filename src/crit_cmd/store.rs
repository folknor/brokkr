//! The baseline store under `.brokkr/bench`, and the one place its layout is
//! spelled.
//!
//! ## One criterion home per label
//!
//! A label's measurements and its stamp live together in
//! `labels/LABEL/`: `stamp.txt` beside `criterion/`, which is that label's
//! `CRITERION_HOME`. Only runs saving that label ever write there, so brokkr
//! never has to pick one label's results out of a tree criterion shares
//! between labels, which it cannot do safely: criterion maps benchmark ids to
//! nested paths, so `G/L` can be both the saved result of benchmark `G` under
//! label `L` and the parent of benchmark `G/L`'s results.
//!
//! A measuring run writes into a staged home at `labels/.stage` (no label
//! starts with a dot), never into the live one, and publishes it with one
//! rename: `RENAME_NOREPLACE` for a new label, `RENAME_EXCHANGE` over an
//! existing one. Stamp and data move together, so every label home a reader
//! finds is one whole generation with the stamp that was true of it. The
//! contract is interruption, not power loss: the staged tree is not synced
//! before the rename.
//!
//! ## The older layout
//!
//! Older brokkr wrote every label into one shared `criterion/` beside a
//! `stamps/LABEL.txt` per label. That layout stays readable for comparison
//! and listing; nothing writes it any more, and a measuring run never
//! extends a label found only there. A label in the current layout owns its
//! name even when its stamp is missing or unreadable, so a replacement is
//! never rolled back to the older data.
//!
//! ## Projection
//!
//! Reading a label's results out of a criterion tree is projection, used only
//! to build disposable trees (a merge's seed, a comparison's scratch home):
//! a result is a real directory named for the label that directly holds
//! regular `estimates.json` and `sample.json`, its benchmark path is its
//! parent's path, and only its direct regular files are copied. A link
//! anywhere in a projected tree refuses, since criterion never makes one.
//!
//! Labels are not keyed by package or bench target. A criterion baseline
//! spans every benchmark saved under its name, and `--compare A B` has
//! criterion load whichever benchmark ids the harness registers and the
//! filter selects, so a per-target stamp would need brokkr to know that
//! selection. Results stay keyed by criterion's benchmark path, which two
//! targets can share, as under plain criterion.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::stamp::{self, Stamp};
use crate::error::DevError;

/// The stamp file inside a label home.
const STAMP_FILE: &str = "stamp.txt";
/// The criterion tree inside a label home, and the shared one of the older
/// layout.
const CRITERION_DIR: &str = "criterion";
/// The directory of label homes.
const LABELS_DIR: &str = "labels";
/// The staged home, inside the labels directory so the publishing rename
/// never crosses a mount.
const STAGE_DIR: &str = ".stage";
/// The older layout's stamp directory and stamp extension.
const LEGACY_STAMPS_DIR: &str = "stamps";
const LEGACY_STAMP_EXT: &str = ".txt";

/// Criterion's per-run scratch directory beside every saved result.
const CRITERION_SCRATCH: &str = "new";
/// The files a projected result must hold to be loadable as either side of a
/// comparison.
const REQUIRED_RESULT_FILES: [&str; 2] = ["estimates.json", "sample.json"];
/// The files a freshly saved result must hold, each equal to the run's own
/// scratch copy. `benchmark.json` is the last file criterion copies.
const SAVED_RESULT_FILES: [&str; 3] = ["estimates.json", "sample.json", "benchmark.json"];

/// The bench home, `.brokkr/bench` under the project root.
pub struct Store {
    home: PathBuf,
}

/// Where a recorded label's data and stamp are.
pub enum Source {
    /// `labels/LABEL/` in the current layout.
    Current(PathBuf),
    /// The older shared layout.
    Legacy { criterion: PathBuf, stamp: PathBuf },
}

impl Source {
    pub fn stamp_path(&self) -> PathBuf {
        match self {
            Self::Current(home) => home.join(STAMP_FILE),
            Self::Legacy { stamp, .. } => stamp.clone(),
        }
    }

    pub fn criterion_root(&self) -> PathBuf {
        match self {
            Self::Current(home) => home.join(CRITERION_DIR),
            Self::Legacy { criterion, .. } => criterion.clone(),
        }
    }

    pub fn read_stamp(&self) -> Result<Option<Stamp>, DevError> {
        stamp::read_file(&self.stamp_path())
    }
}

impl Store {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    fn state_root(&self) -> &Path {
        self.home.parent().unwrap_or(&self.home)
    }

    fn labels(&self) -> PathBuf {
        self.home.join(LABELS_DIR)
    }

    fn label_home(&self, label: &str) -> PathBuf {
        self.labels().join(label)
    }

    /// The staged home: a label home being built.
    pub fn stage(&self) -> PathBuf {
        self.labels().join(STAGE_DIR)
    }

    /// The criterion tree of a home (the stage, or a label home).
    pub fn criterion_of(home: &Path) -> PathBuf {
        home.join(CRITERION_DIR)
    }

    /// The stamp file of a home.
    pub fn stamp_of(home: &Path) -> PathBuf {
        home.join(STAMP_FILE)
    }

    fn legacy_stamp(&self, label: &str) -> PathBuf {
        self.home
            .join(LEGACY_STAMPS_DIR)
            .join(format!("{label}{LEGACY_STAMP_EXT}"))
    }

    /// Where `label` is recorded, if anywhere. A failure to tell is an error,
    /// not an absence, so an unreadable label is never passed over for an
    /// abbreviation or the older layout.
    pub fn lookup(&self, label: &str) -> Result<Option<Source>, DevError> {
        // Every directory on the way is brokkr's own and real: a link there
        // came from a checked-out tree and would hand over another stamp and
        // its data. A linked label home still owns its spelling; it refuses
        // rather than falling back to the older layout.
        refuse_linked(&self.home)?;
        refuse_linked(&self.labels())?;
        let home = self.label_home(label);
        if present(&home)? {
            refuse_linked(&home)?;
            return Ok(Some(Source::Current(home)));
        }
        refuse_linked(&self.home.join(LEGACY_STAMPS_DIR))?;
        let stamp = self.legacy_stamp(label);
        if present(&stamp)? {
            return Ok(Some(Source::Legacy {
                criterion: self.home.join(CRITERION_DIR),
                stamp,
            }));
        }
        Ok(None)
    }

    /// Every recorded label across both layouts, sorted and deduplicated.
    /// Best effort: an unreadable directory lists nothing from it.
    pub fn names(&self) -> Vec<String> {
        let mut names = BTreeSet::new();
        for entry in read_dir_names(&self.labels()) {
            if !entry.starts_with('.') {
                names.insert(entry);
            }
        }
        for entry in read_dir_names(&self.home.join(LEGACY_STAMPS_DIR)) {
            if let Some(name) = entry.strip_suffix(LEGACY_STAMP_EXT) {
                names.insert(name.to_owned());
            }
        }
        names.into_iter().collect()
    }

    /// A fresh, empty staged home with its criterion tree, every directory
    /// from the state root down real. Whatever an interrupted run left there
    /// is removed first; the lock makes the stage this process's alone.
    pub fn fresh_stage(&self, console: &ConsoleSession) -> Result<PathBuf, DevError> {
        let labels = self.labels();
        let stage = self.stage();
        // Remove the stale stage before measuring the headroom available for
        // the new generation. The labels directory is the writer's parent.
        if crate::clean::layout::ProjectState::existing_store_dir_under(self.state_root(), &labels)?
        {
            remove_owned(&stage)?;
        }
        crate::disk_gate::check_paths(console, &[("Criterion staging", &labels)])?;
        crate::clean::layout::store_dir_under(self.state_root(), &Self::criterion_of(&stage))?;
        Ok(stage)
    }

    /// Remove the stage after the commit point or an abandoned run. A failure
    /// is a warning: the next run removes it again.
    pub fn discard_stage(&self, console: &ConsoleSession) {
        if let Err(error) = remove_owned(&self.stage()) {
            console.warn(&format!(
                "crit: could not remove the staged baseline home: {error}"
            ));
        }
    }

    /// Publish the stage as `label`'s home: one rename, the commit point.
    /// `replacing` says a current-layout home is there to exchange with;
    /// otherwise the rename refuses to replace anything. Whatever the
    /// exchange displaced is removed afterwards, a failure there only warned.
    pub fn publish(
        &self,
        console: &ConsoleSession,
        label: &str,
        replacing: bool,
    ) -> Result<(), DevError> {
        let stage = self.stage();
        let home = self.label_home(label);
        let flags = if replacing {
            libc::RENAME_EXCHANGE
        } else {
            libc::RENAME_NOREPLACE
        };
        rename2(&stage, &home, flags).map_err(|error| {
            DevError::io_at(
                format!("could not publish baseline '{label}' at"),
                &home,
                error,
            )
        })?;
        self.discard_stage(console);
        Ok(())
    }
}

/// Whether something is at `path`, not following a final link.
fn present(path: &Path) -> Result<bool, DevError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(DevError::io_at("cannot inspect", path, e)),
    }
}

/// Refuse a link at `path`; anything else, absence included, passes.
fn refuse_linked(path: &Path) -> Result<(), DevError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(link_refusal(path)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Refuse anything at or under `root` that is not a real directory or a
/// regular file, `root` itself a real directory. Checked whole before any
/// file in it is read, so nothing blocks on a FIFO a child left.
fn validate_tree(root: &Path) -> Result<(), DevError> {
    let meta = std::fs::symlink_metadata(root)?;
    if meta.file_type().is_symlink() {
        return Err(link_refusal(root));
    }
    let odd = |path: &Path| {
        DevError::Refused(format!(
            "{} is neither a file nor a directory; not publishing the run",
            crate::output::path(path)
        ))
    };
    if !meta.is_dir() {
        return Err(odd(root));
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(link_refusal(&entry.path()));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if !kind.is_file() {
                return Err(odd(&entry.path()));
            }
        }
    }
    Ok(())
}

fn read_dir_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Remove a brokkr-owned directory tree. A link in its place is removed as a
/// link, never followed.
fn remove_owned(path: &Path) -> Result<(), DevError> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(meta) if meta.is_dir() => Ok(std::fs::remove_dir_all(path)?),
        Ok(_) => Ok(std::fs::remove_file(path)?),
    }
}

fn rename2(from: &Path, to: &Path, flags: libc::c_uint) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let cstr = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in path"))
    };
    let (from, to) = (cstr(from)?, cstr(to)?);
    // SAFETY: two NUL-terminated paths resolved against the cwd.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// One saved result of a label: its benchmark path relative to the criterion
/// root, and the directory holding its files.
pub struct Payload {
    bench: PathBuf,
    dir: PathBuf,
}

impl Payload {
    /// The benchmark path, relative to the criterion root.
    pub fn bench(&self) -> &Path {
        &self.bench
    }
}

fn link_refusal(path: &Path) -> DevError {
    DevError::Refused(format!(
        "{} is a symlink; criterion never makes one, so the baseline store has been \
         tampered with. Remove it and run again",
        crate::output::path(path)
    ))
}

/// Every result of `label` in the criterion tree at `root`; empty when the
/// tree does not exist. A link anywhere in it refuses.
pub fn project(root: &Path, label: &str) -> Result<Vec<Payload>, DevError> {
    let mut out = Vec::new();
    if !present(root)? {
        return Ok(out);
    }
    if std::fs::symlink_metadata(root)?.file_type().is_symlink() {
        return Err(link_refusal(root));
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(link_refusal(&entry.path()));
            }
            if !kind.is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == label {
                // A directory of the label's name holding neither file is a
                // benchmark path component, not a result. One holding only
                // part of a result is a result criterion failed to save, and
                // carrying on would drop it silently from a merge or leave
                // a comparison side short.
                let held: Vec<bool> = REQUIRED_RESULT_FILES
                    .iter()
                    .map(|name| holds_regular(&path, &[name]))
                    .collect::<Result<_, _>>()?;
                let readable = || -> Result<bool, DevError> {
                    for name in REQUIRED_RESULT_FILES {
                        if !is_usable(name, &std::fs::read(path.join(name))?) {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                };
                if held.iter().all(|h| *h) && readable()? {
                    let bench = dir.strip_prefix(root).unwrap_or(&dir).to_path_buf();
                    out.push(Payload {
                        bench,
                        dir: path.clone(),
                    });
                } else if held.iter().any(|h| *h) {
                    return Err(DevError::Refused(format!(
                        "{} holds an incomplete or unreadable result of baseline '{label}' \
                         (it needs readable {}); \
                         pass --replace to measure the baseline afresh",
                        crate::output::path(&path),
                        REQUIRED_RESULT_FILES.join(" and ")
                    )));
                }
            }
            pending.push(path);
        }
    }
    out.sort_by(|a, b| a.bench.cmp(&b.bench));
    Ok(out)
}

/// Whether `bytes` parse as a JSON object, the shape of every file criterion
/// saves for a result. It tells a whole file from a truncated or empty one;
/// the schema is criterion's, checked only by [`is_loadable_sample`].
fn is_json_object(bytes: &[u8]) -> bool {
    matches!(
        serde_json::from_slice::<serde_json::Value>(bytes),
        Ok(serde_json::Value::Object(_))
    )
}

/// Whether `bytes` are a sample criterion can load: `iters` and `times`
/// number arrays of one non-zero length. Criterion logs a sample it cannot
/// load and carries on, so a comparison over a broken one would exit 0
/// without a delta. Only the fields every criterion release since the
/// format began writes are checked; the rest of the schema stays
/// criterion's.
fn is_loadable_sample(bytes: &[u8]) -> bool {
    let Ok(serde_json::Value::Object(sample)) = serde_json::from_slice(bytes) else {
        return false;
    };
    let numbers = |key: &str| -> Option<usize> {
        let values = sample.get(key)?.as_array()?;
        values
            .iter()
            .all(serde_json::Value::is_number)
            .then_some(values.len())
    };
    matches!((numbers("iters"), numbers("times")), (Some(a), Some(b)) if a == b && a > 0)
}

/// Whether a result file's bytes are usable: a whole JSON object, and for
/// the sample a loadable one.
fn is_usable(name: &str, bytes: &[u8]) -> bool {
    if name == "sample.json" {
        is_loadable_sample(bytes)
    } else {
        is_json_object(bytes)
    }
}

/// Whether `dir` directly holds every one of `names` as a regular file.
fn holds_regular(dir: &Path, names: &[&str]) -> Result<bool, DevError> {
    for name in names {
        match std::fs::symlink_metadata(dir.join(name)) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(link_refusal(&dir.join(name))),
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

/// Copy each payload's direct regular files to `BENCH/ALIAS/` under `dest`,
/// a fresh tree. The whole plan is checked first, so a file one side needs
/// where the other needs a directory refuses before anything is copied,
/// whatever the order. Returns how many payloads were placed.
pub fn place(dest: &Path, plan: &[(&Payload, &str)]) -> Result<usize, DevError> {
    let mut files: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for (payload, alias) in plan {
        let at = payload.bench.join(alias);
        for ancestor in at.ancestors() {
            if !ancestor.as_os_str().is_empty() {
                dirs.insert(ancestor.to_path_buf());
            }
        }
        for entry in std::fs::read_dir(&payload.dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(link_refusal(&entry.path()));
            }
            if !kind.is_file() {
                continue;
            }
            let to = at.join(entry.file_name());
            if files.insert(to.clone(), entry.path()).is_some() {
                return Err(collision(&to));
            }
        }
    }
    if let Some(clash) = files.keys().find(|file| dirs.contains(*file)) {
        return Err(collision(clash));
    }
    for dir in &dirs {
        std::fs::create_dir_all(dest.join(dir))?;
    }
    for (to, from) in &files {
        std::fs::copy(from, dest.join(to))?;
    }
    Ok(plan.len())
}

fn collision(path: &Path) -> DevError {
    DevError::Refused(format!(
        "two stored results need {} at once; criterion's benchmark paths collide, so the \
         baselines cannot be laid out side by side",
        crate::output::path(path)
    ))
}

/// After a run: refuse a staged home (`stage`, holding the criterion tree)
/// with anything but real directories and regular files in it, the home
/// itself included, then count the results this run saved under `label`. A
/// direct scratch file signals a measurement. The seed carries no scratch.
/// A path component named new can still hold nested benchmarks.
pub fn saved_results(stage: &Path, label: &str) -> Result<usize, DevError> {
    validate_tree(stage)?;
    let root = Store::criterion_of(stage);
    validate_tree(&root)?;
    let mut saved = 0;
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == CRITERION_SCRATCH {
                let mut measured = false;
                for name in SAVED_RESULT_FILES {
                    if holds_regular(&path, &[name])? {
                        measured = true;
                        break;
                    }
                }
                if !measured {
                    pending.push(path);
                    continue;
                }
                let saved_dir = dir.join(label);
                for name in SAVED_RESULT_FILES {
                    let fresh = std::fs::read(path.join(name));
                    let kept = std::fs::read(saved_dir.join(name));
                    // Equal and readable: criterion logs a failed write and
                    // carries on, so a truncated scratch file can be copied
                    // faithfully into the baseline.
                    if !matches!((&fresh, &kept), (Ok(a), Ok(b)) if a == b && is_usable(name, b)) {
                        return Err(DevError::Refused(format!(
                            "criterion measured {} but did not save its {name} under \
                             baseline '{label}'; nothing published",
                            crate::output::path(dir.strip_prefix(&root).unwrap_or(&dir))
                        )));
                    }
                }
                saved += 1;
            }
            pending.push(path);
        }
    }
    // Last, so a result this run failed to save is named as that. What is
    // left is a partial result without scratch, a seeded one included.
    project(&root, label)?;
    Ok(saved)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn result(root: &Path, bench: &str, label: &str, tag: &str) -> PathBuf {
        let dir = root.join(bench).join(label);
        std::fs::create_dir_all(&dir).unwrap();
        for name in SAVED_RESULT_FILES {
            std::fs::write(
                dir.join(name),
                format!("{{\"{tag}\": \"{name}\", \"iters\": [1.0], \"times\": [2.0]}}"),
            )
            .unwrap();
        }
        dir
    }

    /// A result nested inside another benchmark's result directory is
    /// projected on its own, and only direct files are copied, so the
    /// nested benchmark never arrives under the outer one's alias.
    #[test]
    fn projection_copies_each_result_alone() {
        let base = crate::test_scratch::SCRATCH.dir("crit_store", "nested");
        let root = base.join("src");
        result(&root, "g", "l", "outer");
        result(&root, "g/l", "l", "inner");
        result(&root, "g", "other", "unrelated");
        let found = project(&root, "l").unwrap();
        let benches: Vec<_> = found.iter().map(|p| p.bench.clone()).collect();
        assert_eq!(benches, [PathBuf::from("g"), PathBuf::from("g/l")]);

        let dest = base.join("dest");
        let plan: Vec<_> = found.iter().map(|p| (p, "brokkr-a")).collect();
        assert_eq!(place(&dest, &plan).unwrap(), 2);
        assert!(
            std::fs::read_to_string(dest.join("g/brokkr-a/sample.json"))
                .unwrap()
                .contains("outer")
        );
        assert!(
            std::fs::read_to_string(dest.join("g/l/brokkr-a/sample.json"))
                .unwrap()
                .contains("inner")
        );
        assert!(!dest.join("g/brokkr-a/l").exists());
        assert!(!dest.join("g/other").exists());
    }

    /// A file one side needs where the other needs a directory refuses
    /// before anything is copied.
    #[test]
    fn a_file_against_a_directory_refuses_the_plan() {
        let base = crate::test_scratch::SCRATCH.dir("crit_store", "clash");
        let a = base.join("a");
        let b = base.join("b");
        result(&a, "g", "x", "a");
        result(&b, "g/x/sample.json", "x", "b");
        let pa = project(&a, "x").unwrap();
        let pb = project(&b, "x").unwrap();
        let dest = base.join("dest");
        let plan = [(&pa[0], "x"), (&pb[0], "x")];
        assert!(matches!(place(&dest, &plan), Err(DevError::Refused(_))));
        assert!(!dest.exists());
    }

    #[test]
    fn a_link_in_a_projected_tree_refuses() {
        let base = crate::test_scratch::SCRATCH.dir("crit_store", "link");
        let root = base.join("src");
        result(&root, "g", "l", "x");
        std::os::unix::fs::symlink(&base, root.join("g/away")).unwrap();
        assert!(matches!(project(&root, "l"), Err(DevError::Refused(_))));
    }

    /// Only complete scratch with an identical saved copy counts; a saved
    /// result with no scratch is the seed, and a stale saved sample refuses.
    #[test]
    fn only_results_saved_from_this_runs_scratch_count() {
        let stage = crate::test_scratch::SCRATCH.dir("crit_store", "saved");
        let root = Store::criterion_of(&stage);
        result(&root, "seeded", "l", "old");
        assert_eq!(saved_results(&stage, "l").unwrap(), 0);

        result(&root, "fresh", "new", "run");
        result(&root, "fresh", "l", "run");
        assert_eq!(saved_results(&stage, "l").unwrap(), 1);

        result(&root, "group/new/nested", "l", "old");
        for missing in SAVED_RESULT_FILES {
            let scratch = result(&root, "second", "new", "run");
            result(&root, "second", "l", "run");
            std::fs::remove_file(scratch.join(missing)).unwrap();
            assert!(saved_results(&stage, "l").is_err(), "{missing}");
        }
        std::fs::remove_dir_all(root.join("second")).unwrap();

        result(&root, "stale", "new", "run");
        result(&root, "stale", "l", "run");
        std::fs::write(root.join("stale/l/sample.json"), "{\"old\": 1}").unwrap();
        assert!(matches!(
            saved_results(&stage, "l"),
            Err(DevError::Refused(_))
        ));

        // Equal bytes are not enough when criterion copied a torn file.
        std::fs::write(root.join("stale/new/sample.json"), "{\"tr").unwrap();
        std::fs::write(root.join("stale/l/sample.json"), "{\"tr").unwrap();
        assert!(matches!(
            saved_results(&stage, "l"),
            Err(DevError::Refused(_))
        ));
    }

    #[test]
    fn a_partial_generation_preserves_the_live_home() {
        let console = &crate::output::ConsoleSession::new();
        let state = crate::test_scratch::SCRATCH.dir("crit_store", "partial");
        let store = Store::new(state.join("bench"));
        let home = store.label_home("l");
        let live = Store::criterion_of(&home);
        let old = result(&live, "old", "l", "original").join("sample.json");
        let bytes = std::fs::read(&old).unwrap();
        for merge in [false, true] {
            let stage = store.fresh_stage(console).unwrap();
            let root = Store::criterion_of(&stage);
            if merge {
                let seed = project(&live, "l").unwrap();
                place(&root, &[(&seed[0], "l")]).unwrap();
            }
            result(&root, "good", "new", "run");
            result(&root, "good", "l", "run");
            let partial = result(&root, "other", "l", "run");
            std::fs::remove_file(partial.join("sample.json")).unwrap();
            let publication =
                saved_results(&stage, "l").and_then(|_| store.publish(console, "l", true));
            assert!(publication.is_err());
            assert_eq!(std::fs::read(&old).unwrap(), bytes);
            assert!(!live.join("good").exists());
        }
    }

    /// A criterion tree the child replaced with a link refuses the publish.
    #[test]
    fn a_linked_staged_tree_refuses() {
        let base = crate::test_scratch::SCRATCH.dir("crit_store", "linked_stage");
        let stage = base.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let elsewhere = base.join("elsewhere");
        result(&elsewhere, "b", "new", "x");
        result(&elsewhere, "b", "l", "x");
        std::os::unix::fs::symlink(&elsewhere, Store::criterion_of(&stage)).unwrap();
        assert!(matches!(
            saved_results(&stage, "l"),
            Err(DevError::Refused(_))
        ));
    }

    /// A partial result refuses projection; a bare directory of the label's
    /// name is a benchmark path, not a result.
    #[test]
    fn an_incomplete_result_refuses_projection() {
        let root = crate::test_scratch::SCRATCH.dir("crit_store", "incomplete");
        std::fs::create_dir_all(root.join("g/l/deeper")).unwrap();
        assert!(project(&root, "l").unwrap().is_empty());
        std::fs::write(root.join("g/l/estimates.json"), "{}").unwrap();
        assert!(matches!(project(&root, "l"), Err(DevError::Refused(_))));
        // Both files present, but a sample criterion cannot load.
        std::fs::write(root.join("g/l/sample.json"), "{}").unwrap();
        assert!(matches!(project(&root, "l"), Err(DevError::Refused(_))));
        std::fs::write(
            root.join("g/l/sample.json"),
            "{\"iters\": [1.0, 2.0], \"times\": [3.0]}",
        )
        .unwrap();
        assert!(matches!(project(&root, "l"), Err(DevError::Refused(_))));
    }

    /// A linked label home refuses rather than falling back.
    #[test]
    fn a_linked_label_home_refuses() {
        let state = crate::test_scratch::SCRATCH.dir("crit_store", "linked_home");
        let home = state.join("bench");
        std::fs::create_dir_all(home.join("labels")).unwrap();
        std::fs::create_dir_all(home.join("stamps")).unwrap();
        std::fs::write(home.join("stamps/x.txt"), "k=1\n").unwrap();
        std::os::unix::fs::symlink(&state, home.join("labels/x")).unwrap();
        assert!(Store::new(home).lookup("x").is_err());
    }

    /// The stage publishes whole: a new label by a no-replace rename, an
    /// existing one by exchange, and the displaced home is removed.
    #[test]
    fn publishing_swaps_the_whole_home() {
        let console = &crate::output::ConsoleSession::new();
        let state = crate::test_scratch::SCRATCH.dir("crit_store", "publish");
        let store = Store::new(state.join("bench"));
        let stage = store.fresh_stage(console).unwrap();
        std::fs::write(Store::stamp_of(&stage), "k=1\n").unwrap();
        store.publish(console, "x", false).unwrap();
        let home = store.label_home("x");
        assert_eq!(
            std::fs::read_to_string(home.join(STAMP_FILE)).unwrap(),
            "k=1\n"
        );

        let stage = store.fresh_stage(console).unwrap();
        std::fs::write(Store::stamp_of(&stage), "k=2\n").unwrap();
        assert!(store.publish(console, "x", false).is_err());
        assert_eq!(
            std::fs::read_to_string(home.join(STAMP_FILE)).unwrap(),
            "k=1\n"
        );
        store.publish(console, "x", true).unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join(STAMP_FILE)).unwrap(),
            "k=2\n"
        );
        assert!(!store.stage().exists());
        assert_eq!(store.names(), ["x"]);
    }

    /// A linked `bench` or `labels` refuses the stage, and nothing lands in
    /// the link's target.
    #[test]
    fn a_linked_directory_on_the_chain_refuses_the_stage() {
        let console = &crate::output::ConsoleSession::new();
        for (case, linked) in [("bench", "bench"), ("labels", "bench/labels")] {
            let base = crate::test_scratch::SCRATCH.dir("crit_store", &format!("linked_{case}"));
            let state = base.join("state");
            let elsewhere = base.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            let link = state.join(linked);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
            let store = Store::new(state.join("bench"));
            assert!(store.fresh_stage(console).is_err(), "{case}");
            assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "{case}");
        }
    }

    /// A current-layout label owns its name over the older layout.
    #[test]
    fn the_current_layout_owns_a_name() {
        let state = crate::test_scratch::SCRATCH.dir("crit_store", "precedence");
        let home = state.join("bench");
        std::fs::create_dir_all(home.join("stamps")).unwrap();
        std::fs::write(home.join("stamps/x.txt"), "k=1\n").unwrap();
        let store = Store::new(home.clone());
        assert!(matches!(
            store.lookup("x").unwrap(),
            Some(Source::Legacy { .. })
        ));
        std::fs::create_dir_all(home.join("labels/x")).unwrap();
        assert!(matches!(
            store.lookup("x").unwrap(),
            Some(Source::Current(_))
        ));
        assert_eq!(store.names(), ["x"]);
    }
}
