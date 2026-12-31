//! Last-used bookkeeping for persistent `--commit` worktrees, and the
//! retention rule that keeps them from filling the disk.
//!
//! ## Why a record rather than mtimes
//!
//! Eviction needs to know which worktree was used least recently.
//! `target/`'s mtime is a decent proxy - the only operation that needs a
//! worktree is a measuring run, which is exactly what rebuilds into it - but
//! mtimes are clobbered by rsync, backups, editors and a stray `touch`, and the
//! consequence of a wrong answer here is deleting the wrong 1.3G. brokkr writes
//! the timestamp itself instead.
//!
//! ## Why it lives at the project root
//!
//! In `.brokkr/worktrees.toml`, beside every other brokkr-owned store.
//!
//! Not in a command's own directory: [`crate::worktree::Worktree::create`] is
//! shared machinery, and `--commit` exists on several commands as well as
//! `crit`. A record kept
//! under one command's store would date only that command's worktrees and leave
//! the rest invisible to eviction, so the bound would silently fail to apply to
//! most of its subjects.
//!
//! Not *inside* the worktree either, which is the tempting place to put it. A
//! worktree is a git checkout, an untracked file in it makes `git status
//! --porcelain` non-empty, and `git::collect` runs against the effective build
//! root - which for a `--commit` run is the worktree. A marker file there would
//! trip the dirty-tree refusal, the same way brokkr's own toolchain sidecar
//! did.
//!
//! Records are keyed `<checkout key>/<commit id>`
//! ([`crate::worktree::record_name`]). One project root can govern several
//! checkouts (the config-one-level-up layout), each a separate git root with
//! its own worktrees. They share this one file, so everything that walks it is
//! scoped to the checkout's current and earlier directory keys
//! ([`crate::worktree::checkout_dirs`]). A record is pruned only when its
//! slot is absent on disk. This preserves live records in an earlier
//! directory shared by checkouts whose 32-bit keys collide.
//!
//! ## What the bound is and isn't
//!
//! A per-project count. It is a **growth damper, not a bound**: each project
//! keeps its own N, so the disk-wide total scales with how many projects you
//! have touched. Only a global byte budget could promise "never fills the
//! disk", and count is a proxy for the real constraint, which is bytes. A
//! record stores no size: a size-based rule would have to measure the trees.
//! Records written when a `size_bytes` key existed still load - serde skips
//! the unknown key.

use crate::output::ConsoleSession;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::error::DevError;

brokkr_policy::declare! {
    pub(crate) WORKTREE_RECORD_POLICIES in "src/worktree_record.rs" {
        /// Default number of worktrees kept per project.
        ///
        /// Chosen for the *heaviest* dependency graph rather than the lightest. A cold
        /// worktree build is ~36s on nautilus but minutes on elivagar, and a silent
        /// multi-minute stall is a worse failure than some gigabytes that were not
        /// strictly needed. Six also clears the shape of a real study: a baseline, the
        /// commit under test, the head, a rework, and room to iterate the rework twice
        /// without evicting the baseline you are still comparing against. Raise it per
        /// host with `worktree_keep` in `brokkr.toml`.
        pub const DEFAULT_KEEP: Count(usize) = 6;
        "Retained worktrees" => "worktree_keep";
    }
}

/// One worktree's bookkeeping.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Record {
    /// Unix seconds when a run last created or reused this worktree. Shown
    /// for a reader; it orders only records written before `seq` existed.
    #[serde(default)]
    pub last_used: u64,
    /// The store's use counter at this worktree's last use, one more than
    /// any other record's: the eviction order, so a clock step or two uses
    /// in one second cannot reorder it. 0 on a record from before the key.
    #[serde(default)]
    pub seq: u64,
}

/// The largest `seq` written: TOML integers are signed 64-bit.
const SEQ_LIMIT: u64 = i64::MAX as u64;

/// The whole file: worktree directory name -> record.
#[derive(Debug, Default)]
pub struct Store {
    entries: BTreeMap<String, Record>,
}

fn store_path(project_root: &Path) -> PathBuf {
    crate::clean::layout::ProjectState::new(project_root).worktrees_file()
}

/// The largest store `load` reads and `save` writes.
const STORE_LIMIT: u64 = 16 * 1024 * 1024;

const STORE_HEADER: &str =
    "# brokkr worktree bookkeeping. Written by `--commit` runs; safe to delete.\n";

impl Store {
    /// Read the store. A missing file is an empty store. An unreadable or
    /// unparseable one is an **error**, not an empty store: reading it as
    /// empty would make every worktree look unrecorded, and the next save
    /// would overwrite the file with that loss. The caller reports it and
    /// skips the bookkeeping, and the file stays put until someone looks at
    /// it - it is safe to delete, which is the fix the message names.
    pub fn load(project_root: &Path) -> Result<Self, DevError> {
        let path = store_path(project_root);
        // The file sits under the checkout's `.brokkr`, which a checked-out
        // tree can supply, so the read is type-checked and bounded.
        let read = crate::fs_probe::read_regular(
            &path,
            crate::fs_probe::LeafSymlinks::Follow,
            STORE_LIMIT,
        )
        .and_then(|bytes| {
            let bytes = bytes.ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "not a regular file")
            })?;
            String::from_utf8(bytes)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        });
        let text = match read {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(DevError::Config(format!(
                    "cannot read {}: {e}",
                    crate::output::path(&path)
                )));
            }
        };
        Self::parse(&text).map_err(|e| {
            DevError::Config(format!(
                "{} does not parse ({e}); it is safe to delete",
                crate::output::path(&path)
            ))
        })
    }

    fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let entries: BTreeMap<String, Record> = toml::from_str(text)?;
        Ok(Self { entries })
    }

    /// Serialize through the `toml` crate, so a name carrying a quote, a
    /// backslash or a newline is escaped instead of corrupting the file.
    fn render(&self) -> Result<String, DevError> {
        let body = toml::to_string(&self.entries)
            .map_err(|e| DevError::Config(format!("cannot serialize worktree bookkeeping: {e}")))?;
        Ok(format!("{STORE_HEADER}{body}"))
    }

    fn save(&self, console: &ConsoleSession, project_root: &Path) -> Result<(), DevError> {
        let path = store_path(project_root);
        let state = crate::clean::layout::ProjectState::new(project_root);
        state.store_dir(state.root())?;
        let text = self.render()?;
        // Never publish a file the next `load` would refuse for its size.
        if text.len() as u64 > STORE_LIMIT {
            return Err(DevError::Config(format!(
                "worktree bookkeeping would exceed {STORE_LIMIT} bytes; not saving {}",
                crate::output::path(&path)
            )));
        }
        // Atomic: a torn file now makes `load` refuse, rather than read empty.
        // A final symlink a checked-out tree put here is replaced, never
        // written through; `load` follows one, so its contents seed the file.
        crate::atomic_write::replace_no_follow_logged(console, &path, text.as_bytes())?;
        Ok(())
    }

    /// Load once per worktree use under the command hold. A failed read
    /// skips both retention and the last-use update.
    pub fn load_for_use(
        console: &ConsoleSession,
        _lock: &crate::lockfile::LockGuard,
        project_root: &Path,
    ) -> Option<Self> {
        match Self::load(project_root) {
            Ok(store) => Some(store),
            Err(e) => {
                console.warn(&format!("worktree bookkeeping: {e}"));
                None
            }
        }
    }

    /// Mark a worktree as the most recently used, and persist. The hold is
    /// what makes the read-modify-write safe against another brokkr.
    pub fn touch(
        &mut self,
        console: &ConsoleSession,
        _lock: &crate::lockfile::LockGuard,
        project_root: &Path,
        name: &str,
    ) -> Result<(), DevError> {
        self.mark_used(console, name, SystemTime::now());
        self.save(console, project_root)
    }

    /// Give `name` the next use sequence. The wall time is recorded beside
    /// it for a reader; before the Unix epoch the earlier time is left as it
    /// was. The order comes from the sequence alone, so it advances either way.
    fn mark_used(&mut self, console: &ConsoleSession, name: &str, now: SystemTime) {
        let mut next = self.entries.values().map(|r| r.seq).max().unwrap_or(0) + 1;
        if next > SEQ_LIMIT {
            self.compact_seq();
            next = self.entries.values().map(|r| r.seq).max().unwrap_or(0) + 1;
        }
        let entry = self.entries.entry(name.to_owned()).or_default();
        entry.seq = next;
        match crate::wall_clock::since_unix_epoch(now) {
            Ok(now) => entry.last_used = now.as_secs(),
            Err(_) => console.detail(&format!(
                "worktree bookkeeping for {name}: the system clock is before the Unix epoch; \
                 its last-use time is left as it was"
            )),
        }
    }

    /// Renumber the sequenced records 1..n in their current order, leaving
    /// records from before the key at 0, so the counter has room again.
    fn compact_seq(&mut self) {
        let mut sequenced: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(_, r)| r.seq > 0)
            .map(|(name, r)| (r.seq, name.clone()))
            .collect();
        sequenced.sort();
        for (n, (_, name)) in (1u64..).zip(sequenced) {
            if let Some(record) = self.entries.get_mut(&name) {
                record.seq = n;
            }
        }
    }

    /// Drop records for absent slots under this key. A slot that another
    /// repository owns under the earlier key still has a record to keep.
    fn prune_missing(&mut self, dir: &Path) {
        let Some(key) = dir.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let prefix = format!("{key}/");
        self.entries.retain(|name, _| {
            if !crate::worktree::is_record_name(&prefix, name) {
                return true;
            }
            let slot = dir.join(&name[prefix.len()..]);
            match slot.symlink_metadata() {
                Ok(meta) => meta.is_dir(),
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            }
        });
    }

    /// Worktree names ordered least-recently-used first.
    ///
    /// An existing worktree with no record sorts oldest: it predates the
    /// bookkeeping, so it is the best guess at "least recently wanted".
    /// Records from before the use sequence sort before every sequenced one,
    /// by their wall time; the name breaks any tie, so the order never
    /// depends on directory listing order.
    fn lru_order(&self, existing: &[String]) -> Vec<String> {
        let mut names: Vec<String> = existing.to_vec();
        names.sort_by(|a, b| {
            let key = |n: &String| self.entries.get(n).map_or((0, 0), |r| (r.seq, r.last_used));
            key(a).cmp(&key(b)).then_with(|| a.cmp(b))
        });
        names
    }
}

/// Evict least-recently-used worktrees so that, once `cutting` is created, at
/// most `keep` remain.
///
/// Run from [`crate::worktree::Worktree::create`]'s `before_cut` hook, which
/// fires only when a worktree is about to be cut - never on reuse - so the cost
/// lands next to a build you are already paying for rather than as an
/// unexplained pause, and so a measuring run is never turned into a
/// destructive operation by the mere act of running it. A project that stops
/// growing therefore never shrinks on its own; `brokkr clean --worktrees` is
/// the explicit hammer for that.
///
/// `cutting` is the slot about to be (re)created. It is excluded from the
/// victims and from the count, and room is made for it: the other worktrees are
/// brought down to `keep - 1`, so the steady state is `keep`, not `keep + 1`.
///
/// The hold is a parameter: the removals and the read-modify-write of
/// `worktrees.toml` both race a concurrent brokkr otherwise.
///
/// Keeps worktrees this process has a tree edit on and requires a
/// readable checkout without [unsaved work](crate::worktree::unsaved_work)
/// before eviction; [`crate::worktree::remove_one`]
/// keeps one a serve pins, Git has locked, or brokkr does not own. Other
/// failures skip the affected worktree so the benchmark can proceed. The
/// overage report names the reasons.
///
/// The in-use test is a snapshot of this process's tree edits, taken
/// before the removal, not a claim held through it. That is exact because
/// worktree preparation runs on one thread: the one live edit it can meet is
/// a `--with` peer prepared earlier on the same thread, whose closure is the
/// one running this cut. Preparing worktrees on two threads would need a
/// removal claim the edit side honours, covering the slot's descendants and
/// an absent checkout path, which a tree-edit reservation is not (the
/// watchdog may recover into one).
///
/// Because skips can hold the count above `keep`, this reports the overage
/// on every cut attempt that reaches retention, not once when a removal fails. A damper that has
/// quietly stopped working is the original problem, and you should not learn
/// about it from the volume filling up.
pub fn enforce(
    console: &ConsoleSession,
    store: &mut Store,
    lock: &crate::lockfile::LockGuard,
    project_root: &Path,
    git_root: &Path,
    keep: usize,
    cutting: &Path,
) -> Result<(), DevError> {
    let mut slots = crate::worktree::list(console, git_root)?;
    // An abandoned cut is not a worktree a run can use, and brokkr cannot tell
    // whether it holds work, so it neither takes a place nor can give one up.
    // One whose mark cannot be read stays in, for the checks below to keep.
    slots.retain(|slot| !matches!(crate::worktree::is_abandoned(slot), Ok(true)));
    let listed: Vec<String> = slots
        .iter()
        .filter_map(|p| crate::worktree::record_name(p))
        .collect();
    // Records read through a linked `.brokkr` are another tree's and must not
    // order an eviction here; the save would refuse the link anyway.
    let state = crate::clean::layout::ProjectState::new(project_root);
    state.existing_store_dir(state.root())?;
    for dir in crate::worktree::checkout_dirs(git_root)? {
        store.prune_missing(&dir);
    }

    let cutting_name = crate::worktree::record_name(cutting);
    let existing: Vec<String> = listed
        .into_iter()
        .filter(|n| Some(n) != cutting_name.as_ref())
        .collect();

    // Room for the one about to be cut. `keep` is at least 1 in practice
    // (config rejects 0), and saturating keeps 0 meaning "evict
    // every other one" rather than wrapping.
    let allowed = keep.saturating_sub(1);
    if existing.len() <= allowed {
        return store.save(console, project_root);
    }

    let mut over = existing.len() - allowed;
    let mut skipped: Vec<String> = Vec::new();
    for name in store.lru_order(&existing) {
        if over == 0 {
            break;
        }
        let Some(slot) = slots
            .iter()
            .find(|s| crate::worktree::record_name(s).as_ref() == Some(&name))
        else {
            continue;
        };

        let checkout = crate::worktree::checkout_in(git_root, slot);
        // A checkout this command holds (its tree edit, which with_worktree
        // takes even under an inactive policy) is in use.
        if crate::tree_policy::is_reserved(&checkout) {
            skipped.push(format!("{name} (in use)"));
            continue;
        }
        match crate::worktree::unsaved_work(console, git_root, slot) {
            Ok(None) => {}
            Ok(Some(work)) => {
                skipped.push(format!("{name} ({work})"));
                continue;
            }
            Err(error) => {
                skipped.push(format!("{name} (unreadable checkout: {error})"));
                continue;
            }
        }
        match crate::worktree::remove_one(console, lock, git_root, slot) {
            Ok(crate::worktree::Removal::Removed) => {
                console.run_msg(&format!("evicted least-recently-used worktree {name}"));
                store.entries.remove(&name);
                over -= 1;
            }
            Ok(kept) => skipped.push(format!("{name} ({kept})")),
            Err(e) => skipped.push(format!("{name} ({e})")),
        }
    }

    if over > 0 {
        console.warn(&format!(
            "worktree retention exceeded by {over} (keep = {keep}); skipped: {}",
            skipped.join(", ")
        ));
    }
    store.save(console, project_root)
}

#[cfg(test)]
mod tests {
    use super::{Record, Store};
    use std::collections::BTreeMap;

    fn store_with(pairs: &[(&str, u64)]) -> Store {
        let mut entries = BTreeMap::new();
        for (name, last_used) in pairs {
            entries.insert(
                (*name).to_owned(),
                Record {
                    last_used: *last_used,
                    seq: 0,
                },
            );
        }
        Store { entries }
    }

    #[test]
    fn use_order_follows_the_sequence_not_the_clock() {
        let console = &crate::output::ConsoleSession::new();
        let mut store = store_with(&[("legacy-new", 900), ("legacy-old", 100)]);
        let later = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        let earlier = std::time::UNIX_EPOCH + std::time::Duration::from_secs(10);
        store.mark_used(console, "first", later);
        // The clock stepped back: the second use is still the most recent.
        store.mark_used(console, "second", earlier);
        let existing: Vec<String> = ["second", "first", "legacy-new", "legacy-old", "none"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            store.lru_order(&existing),
            vec!["none", "legacy-old", "legacy-new", "first", "second"]
        );
    }

    #[test]
    fn ties_break_by_name() {
        let store = store_with(&[("b", 5), ("a", 5)]);
        let existing = vec!["b".to_owned(), "a".to_owned()];
        assert_eq!(store.lru_order(&existing), vec!["a", "b"]);
    }

    #[test]
    fn an_exhausted_sequence_is_compacted_in_order() {
        let console = &crate::output::ConsoleSession::new();
        let mut store = store_with(&[("legacy", 1)]);
        store.mark_used(console, "low", std::time::UNIX_EPOCH);
        store.entries.get_mut("low").expect("low").seq = super::SEQ_LIMIT - 1;
        store.mark_used(console, "high", std::time::UNIX_EPOCH);
        assert_eq!(store.entries["high"].seq, super::SEQ_LIMIT);
        store.mark_used(console, "next", std::time::UNIX_EPOCH);
        assert_eq!(store.entries["legacy"].seq, 0);
        assert_eq!(store.entries["low"].seq, 1);
        assert_eq!(store.entries["high"].seq, 2);
        assert_eq!(store.entries["next"].seq, 3);
        assert!(store.render().is_ok());
    }

    #[test]
    fn a_pre_epoch_use_still_advances_the_sequence() {
        let console = &crate::output::ConsoleSession::new();
        let mut store = store_with(&[("a", 42)]);
        let before = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        store.mark_used(console, "a", before);
        assert_eq!(store.entries["a"].last_used, 42);
        assert_eq!(store.entries["a"].seq, 1);
    }

    #[test]
    fn lru_order_is_oldest_first() {
        let store = store_with(&[("a", 300), ("b", 100), ("c", 200)]);
        let existing = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert_eq!(store.lru_order(&existing), vec!["b", "c", "a"]);
    }

    #[test]
    fn a_worktree_with_no_record_sorts_oldest() {
        // Predates the bookkeeping, so it is the best available guess at
        // "least recently wanted" - and must not be treated as freshest.
        let store = store_with(&[("known", 500)]);
        let existing = vec!["known".to_owned(), "unrecorded".to_owned()];
        assert_eq!(store.lru_order(&existing), vec!["unrecorded", "known"]);
    }

    #[test]
    fn pruning_keeps_live_records_under_both_keys_and_ignores_other_keys() {
        let dir = crate::test_scratch::SCRATCH.dir("worktree_record", "prune_both_keys");
        let current = "foo-0000000000000000000000000a1b2c3d";
        let earlier = "foo-0a1b2c3d";
        let current_live = format!("{current}/{}", "b".repeat(40));
        let current_gone = format!("{current}/{}", "c".repeat(64));
        let earlier_live = format!("{earlier}/0001");
        let earlier_gone = format!("{earlier}/0002");
        let other = "foo-bar-4e5f6a7b/0001";
        let sibling = ".brokkr-worktree-foo-0001";
        let mut store = store_with(&[
            (&current_live, 1),
            (&current_gone, 2),
            (&earlier_live, 3),
            (&earlier_gone, 4),
            (other, 5),
            (sibling, 6),
        ]);
        std::fs::create_dir_all(dir.join(&current_live)).expect("current slot");
        std::fs::create_dir_all(dir.join(&earlier_live)).expect("earlier slot");
        for key in [current, earlier] {
            store.prune_missing(&dir.join(key));
        }
        assert_eq!(store.entries.len(), 4);
        for name in [current_live.as_str(), earlier_live.as_str(), other, sibling] {
            assert!(store.entries.contains_key(name));
        }
    }

    #[test]
    fn a_name_needing_escapes_round_trips() {
        let store = store_with(&[("quote\"back\\slash\nnewline", 7), ("plain", 9)]);
        let text = store.render().expect("render");
        let back = Store::parse(&text).expect("parse");
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.entries["quote\"back\\slash\nnewline"].last_used, 7);
        assert_eq!(back.entries["plain"].last_used, 9);
    }

    #[test]
    fn a_record_from_before_size_bytes_was_dropped_still_loads() {
        let back = Store::parse("[plain]\nlast_used = 9\nsize_bytes = 1234\n").expect("parse");
        assert_eq!(back.entries["plain"].last_used, 9);
    }

    #[test]
    fn an_unparseable_store_is_an_error_not_an_empty_store() {
        let dir = crate::test_scratch::SCRATCH.dir("worktree_record", "unparseable");
        let state = crate::clean::layout::ProjectState::new(&dir);
        std::fs::create_dir_all(state.root()).expect("mkdir");
        std::fs::write(state.worktrees_file(), "[\"unterminated\n").expect("write");
        assert!(Store::load(&dir).is_err());
        let after = std::fs::read_to_string(state.worktrees_file()).expect("read");
        assert_eq!(after, "[\"unterminated\n");
    }

    /// A link at `worktrees.toml` is replaced by a regular file. `load`
    /// follows it, so the target's records seed the new file, and the target
    /// itself is left as it was.
    #[test]
    fn a_link_at_the_store_is_replaced_and_its_target_kept() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("worktree_record", "leaf_link");
        let state = crate::clean::layout::ProjectState::new(&dir);
        std::fs::create_dir_all(state.root()).expect("mkdir");
        let target = dir.join("elsewhere.toml");
        let seeded = "[seeded]\nlast_used = 42\n";
        std::fs::write(&target, seeded).expect("target");
        std::os::unix::fs::symlink(&target, state.worktrees_file()).expect("link");

        let mut store = Store::load(&dir).expect("load through the link");
        store.mark_used(console, "touched", std::time::SystemTime::now());
        store.save(console, &dir).expect("save");
        let path = state.worktrees_file();
        assert!(path.symlink_metadata().expect("stat").is_file());
        let back = Store::load(&dir).expect("load");
        assert_eq!(back.entries["seeded"].last_used, 42);
        assert!(back.entries.contains_key("touched"));
        assert_eq!(std::fs::read_to_string(&target).expect("target"), seeded);
    }

    #[test]
    fn a_linked_state_root_refuses_the_save() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::SCRATCH.dir("worktree_record", "linked_root");
        let state = crate::clean::layout::ProjectState::new(&dir);
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir(&elsewhere).expect("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, state.root()).expect("link");
        assert!(matches!(
            store_with(&[("a", 1)]).save(console, &dir),
            Err(crate::error::DevError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert_eq!(std::fs::read_dir(&elsewhere).expect("list").count(), 0);
    }

    #[test]
    fn a_missing_store_is_empty() {
        let dir = crate::test_scratch::SCRATCH.dir("worktree_record", "missing");
        let store = Store::load(&dir).expect("missing file is not an error");
        assert!(store.entries.is_empty());
    }
}
