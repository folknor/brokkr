#![allow(clippy::unwrap_used)]

use super::super::{Worktree, checkout_dirs, list, purge_all};
use super::*;
use crate::lockfile::LockGuard;

/// A smudge command that kills the `git reset` running it.
const KILL_RESET: &str = "kill -9 $PPID; cat";
/// One that kills the `git worktree add` above that too, as a killed brokkr's
/// whole tree dies.
const KILL_ADD: &str = "read -r _ _ _ up _ < /proc/$PPID/stat; kill -9 $up $PPID; cat";

struct Fixture {
    console: ConsoleSession,
    origin: PathBuf,
    commit: Commit,
}

impl Fixture {
    /// A repository whose last file goes through the `boom` filter, so a
    /// checkout has written the others when that runs.
    fn new(name: &str) -> Self {
        let console = ConsoleSession::new();
        let origin = crate::test_scratch::cargo_fixture(name).join("live");
        std::fs::create_dir_all(origin.join("src")).unwrap();
        let manifest =
            "[package]\nname = \"live\"\nversion = \"1.0.0\"\nedition = \"2024\"\n[workspace]\n";
        for (file, text) in [
            ("Cargo.toml", manifest),
            (".gitignore", "/target\nCargo.lock\n"),
            ("src/lib.rs", ""),
            (".gitattributes", "z.txt filter=boom\n"),
            ("z.txt", "last\n"),
        ] {
            std::fs::write(origin.join(file), text).unwrap();
        }
        let git = |args: &[&str]| {
            crate::git::run(&console, &origin, "fixture", args.iter().copied()).unwrap();
        };
        git(&["init", "--quiet", "--template="]);
        for (key, value) in [
            ("user.name", "Tester"),
            ("user.email", "test@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", ".githooks"),
        ] {
            git(&["config", key, value]);
        }
        git(&["add", "--force", "--all"]);
        git(&["commit", "--quiet", "-m", "fixture"]);
        let commit = crate::git::resolve_commit(&console, &origin, "HEAD").unwrap();
        Self {
            console,
            origin,
            commit,
        }
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        crate::git::run(&self.console, &self.origin, "fixture", args.iter().copied()).unwrap()
    }

    fn hold(&self) -> LockGuard {
        let (project, build) = crate::project::detect_roots().unwrap();
        crate::lockfile::test_hold(&self.console, &project, &build)
    }

    fn create(&self, lock: &LockGuard) -> Result<Worktree, DevError> {
        Worktree::create(&self.console, lock, &self.origin, "HEAD", |_, _| {})
    }

    fn slot(&self, number: u32) -> PathBuf {
        let [dir, _] = checkout_dirs(&self.origin).unwrap();
        generation_slot(&dir, &self.commit, number)
    }

    fn checkout(&self, number: u32) -> PathBuf {
        checkout_in(&self.origin, &self.slot(number))
    }

    fn assert_lock(&self, checkout: &Path, reason: Option<&[u8]>) {
        let registered = registrations(&self.console, &self.origin).unwrap();
        let found = registered_at(&registered, checkout).unwrap();
        assert_eq!(found.lock.as_deref(), reason);
    }

    /// What a brokkr that let `git worktree add` write the files left when it
    /// was killed.
    fn kill_an_add(&self) {
        std::fs::create_dir_all(self.slot(1)).unwrap();
        std::fs::write(self.slot(1).join(CUTTING_MARK), b"").unwrap();
        self.git(&["config", "filter.boom.smudge", KILL_ADD]);
        let checkout = self.checkout(1);
        let added = crate::git::run(
            &self.console,
            &self.origin,
            "worktree add",
            [
                "worktree",
                "add",
                "--detach",
                checkout.to_str().unwrap(),
                self.commit.as_str(),
            ],
        );
        assert!(matches!(added, Err(DevError::Subprocess { .. })));
        self.git(&["config", "--unset", "filter.boom.smudge"]);
        assert!(checkout.join("Cargo.toml").exists());
        self.assert_lock(&checkout, Some(GIT_ADD_LOCK));
    }

    fn purge(&self, lock: &LockGuard) -> usize {
        let slots = list(&self.console, &self.origin).unwrap();
        let mut removed = 0;
        purge_all(&self.console, lock, &self.origin, &slots, &[], &mut removed).unwrap();
        removed
    }
}

#[test]
fn a_commit_whose_cut_was_killed_is_cut_again_beside_it() {
    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_killed");
    let lock = fixture.hold();
    fixture.kill_an_add();
    let edited = fixture.checkout(1).join("Cargo.toml");
    std::fs::write(&edited, b"[pack").unwrap();
    assert!(!fixture.slot(2).exists());

    let tree = fixture.create(&lock).unwrap();
    assert_eq!(tree.checkout, fixture.checkout(2));
    assert_eq!(std::fs::read(tree.path.join("z.txt")).unwrap(), b"last\n");
    fixture.assert_lock(&tree.checkout, None);
    assert!(Mark::read(&fixture.slot(2)).unwrap().is_none());

    // The interrupted one is as it was, and out of every later choice, also
    // once someone has staged work in it.
    assert_eq!(std::fs::read(&edited).unwrap(), b"[pack");
    fixture.assert_lock(&fixture.checkout(1), Some(GIT_ADD_LOCK));
    assert!(is_abandoned(&fixture.slot(1)).unwrap());
    assert!(!is_abandoned(&fixture.slot(2)).unwrap());
    let common = git_common_dir(&fixture.console, &fixture.origin).unwrap();
    let Link::Live(registration) = link(&common, &fixture.checkout(1)) else {
        panic!("the killed add linked its checkout");
    };
    std::fs::remove_file(registration.join("index.lock")).unwrap();
    crate::git::run(
        &fixture.console,
        &fixture.checkout(1),
        "add",
        ["add", "Cargo.toml"],
    )
    .unwrap();
    assert_eq!(
        fixture.create(&lock).unwrap().checkout,
        fixture.checkout(2),
        "reused"
    );
    let removed = remove_one(&fixture.console, &lock, &fixture.origin, &fixture.slot(2)).unwrap();
    assert!(matches!(removed, Removal::Removed));
    assert_eq!(fixture.create(&lock).unwrap().checkout, fixture.checkout(2));
}

#[test]
fn a_purge_takes_gits_leftover_lock_and_no_one_elses() {
    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_purge");
    let lock = fixture.hold();
    fixture.kill_an_add();
    let checkout = fixture.checkout(1);
    let path = checkout.to_str().unwrap();
    fixture.git(&["worktree", "unlock", path]);
    fixture.git(&["worktree", "lock", "--reason", "mine", path]);
    assert_eq!(fixture.purge(&lock), 0);
    assert!(checkout.join("Cargo.toml").exists());

    // The same reason under a mark that says the add returned is a person's.
    let reason = std::str::from_utf8(GIT_ADD_LOCK).unwrap();
    fixture.git(&["worktree", "unlock", path]);
    fixture.git(&["worktree", "lock", "--reason", reason, path]);
    let marked = |registered| Mark {
        registered,
        abandoned: true,
    };
    marked(true)
        .write(&fixture.console, &fixture.slot(1))
        .unwrap();
    assert_eq!(fixture.purge(&lock), 0);
    marked(false)
        .write(&fixture.console, &fixture.slot(1))
        .unwrap();
    let kept = remove_one(&fixture.console, &lock, &fixture.origin, &fixture.slot(1)).unwrap();
    assert!(
        matches!(kept, Removal::Kept { .. }),
        "only a purge takes it"
    );
    assert_eq!(fixture.purge(&lock), 1);
    assert!(!fixture.slot(1).exists());
    let registered = registrations(&fixture.console, &fixture.origin).unwrap();
    assert_eq!(registered.len(), 1, "only the origin is left");
}

#[test]
fn a_checkout_stopped_under_a_live_brokkr_leaves_nothing() {
    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_stopped");
    let lock = fixture.hold();
    fixture.git(&["config", "filter.boom.smudge", KILL_RESET]);
    assert!(matches!(
        fixture.create(&lock),
        Err(DevError::Subprocess { .. })
    ));
    assert!(!fixture.slot(1).exists());
    assert_eq!(
        registrations(&fixture.console, &fixture.origin)
            .unwrap()
            .len(),
        1
    );
    fixture.git(&["config", "--unset", "filter.boom.smudge"]);
    assert_eq!(fixture.create(&lock).unwrap().checkout, fixture.checkout(1));
}

#[test]
fn a_locked_registration_without_a_directory_does_not_block_the_commit() {
    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_deleted_slot");
    let lock = fixture.hold();
    fixture.kill_an_add();
    std::fs::remove_dir_all(fixture.slot(1)).unwrap();
    assert_eq!(fixture.create(&lock).unwrap().checkout, fixture.checkout(2));
    fixture.assert_lock(&fixture.checkout(1), Some(GIT_ADD_LOCK));
}

/// Git's own cleanup deletes the registration before the files, so a kill
/// between leaves a gitfile naming a name the next worktree gets.
#[test]
fn a_gitfile_without_its_registration_is_taken_out_of_the_checkout() {
    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_stale_gitfile");
    let lock = fixture.hold();
    fixture.kill_an_add();
    let checkout = fixture.checkout(1);
    let common = git_common_dir(&fixture.console, &fixture.origin).unwrap();
    let Link::Live(registration) = link(&common, &checkout) else {
        panic!("the killed add linked its checkout");
    };
    std::fs::remove_dir_all(&registration).unwrap();
    assert_eq!(link(&common, &checkout), Link::Stale);

    // The inert name can be taken, and a directory under no slot name is not
    // brokkr's to settle.
    std::fs::write(fixture.slot(1).join(DETACHED_GITFILE), b"kept").unwrap();
    let saved = fixture.slot(1).with_file_name("saved");
    std::fs::create_dir(&saved).unwrap();
    std::fs::write(saved.join(CUTTING_MARK), b"").unwrap();

    let tree = fixture.create(&lock).unwrap();
    assert!(saved.exists());
    assert_eq!(tree.checkout, fixture.checkout(2));
    assert_eq!(
        link(&common, &tree.checkout),
        Link::Live(registration),
        "Git gave the free name out again"
    );
    assert!(!checkout.join(".git").exists());
    assert!(
        fixture
            .slot(1)
            .join(format!("{DETACHED_GITFILE}.2"))
            .exists()
    );
    assert!(checkout.join("Cargo.toml").exists());
}

#[test]
fn the_origins_hook_runs_in_the_new_checkout_as_git_runs_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_hook");
    let lock = fixture.hold();
    let hooks = fixture.origin.join(".githooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    let seen = fixture.origin.join("seen");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\necho \"$PWD $*\" > '{}'\n", seen.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tree = fixture.create(&lock).unwrap();
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        format!(
            "{} {} {} 1\n",
            tree.checkout.canonicalize().unwrap().display(),
            "0".repeat(40),
            fixture.commit.as_str()
        )
    );
}

/// Git obeys an inherited `GIT_DIR` and the like over the directory it runs in,
/// so a Git hook that runs brokkr could have it judge, reset and remove by
/// another repository.
#[test]
fn a_callers_git_variables_reach_no_question_about_a_worktree() {
    const CHILD: &str = "BROKKR_TEST_CUT_CALLERS_GIT";
    if let Some(origin) = std::env::var_os(CHILD) {
        let console = ConsoleSession::new();
        let origin = PathBuf::from(origin);
        let commit = crate::git::resolve_commit(&console, &origin, "HEAD").unwrap();
        let fixture = Fixture {
            console,
            origin,
            commit,
        };
        let lock = fixture.hold();
        let tree = fixture.create(&lock).unwrap();
        assert_eq!(tree.checkout, fixture.checkout(1));
        assert_eq!(fixture.create(&lock).unwrap().checkout, tree.checkout);

        let edited = tree.checkout.join("z.txt");
        std::fs::write(&edited, b"work\n").unwrap();
        assert!(super::super::is_dirty(&fixture.console, &tree.checkout).unwrap());
        let sampled = crate::git::TreeState::read_for_install(
            &fixture.console,
            &tree.checkout,
            &tree.checkout,
        );
        assert!(sampled.unwrap().for_install(&fixture.console));
        std::fs::write(&edited, b"last\n").unwrap();
        let removed =
            remove_one(&fixture.console, &lock, &fixture.origin, &fixture.slot(1)).unwrap();
        assert!(matches!(removed, Removal::Removed));
        let registered = registrations(&fixture.console, &fixture.origin).unwrap();
        assert_eq!(registered.len(), 1, "only the origin is left");
        return;
    }
    let fixture = Fixture::new("cut_callers_git");
    // The repository the caller is in: another HEAD, and an edit of its own.
    let caller = Fixture::new("cut_callers_repository");
    caller.git(&["commit", "--quiet", "--allow-empty", "-m", "further"]);
    let live = caller.origin.join("z.txt");
    std::fs::write(&live, b"uncommitted\n").unwrap();
    let git_dir = caller.origin.join(".git");
    let ran = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "worktree::cut::tests::a_callers_git_variables_reach_no_question_about_a_worktree",
            "--nocapture",
        ])
        .env(CHILD, &fixture.origin)
        .env("GIT_DIR", &git_dir)
        .env("GIT_WORK_TREE", &caller.origin)
        .env("GIT_INDEX_FILE", git_dir.join("index"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(std::fs::read(&live).unwrap(), b"uncommitted\n");
}

#[test]
fn only_brokkrs_own_generation_names_are_slots() {
    let id = "a".repeat(40);
    assert_eq!(generation(&format!("{id}.2")), Some((id.as_str(), 2)));
    assert!(is_generation_name(&format!("{}.10", "b".repeat(64))));
    for name in [
        id.clone(),
        format!("{id}."),
        format!("{id}.1"),
        format!("{id}.02"),
        format!("{id}.+2"),
        format!("{id}.2.3"),
        "a5cc1f812.2".to_owned(),
        format!("{}.2", "A".repeat(40)),
    ] {
        assert!(!is_generation_name(&name), "{name}");
    }
    // The sibling layout never had generations.
    let prefix = super::super::legacy_prefix(Path::new("/src/foo"));
    assert!(!super::super::is_worktree_name(
        &prefix,
        &format!("{prefix}{id}.2")
    ));
    assert!(super::super::is_record_name("key/", &format!("key/{id}.2")));
}

/// Removing a worktree takes its HEAD and reflog, which can be all that keeps
/// a commit made in it.
#[test]
fn a_commit_made_in_a_worktree_keeps_it_until_a_ref_holds_the_commit() {
    let _process = crate::test_scratch::process_global_lock();
    let fixture = Fixture::new("cut_committed_work");
    let lock = fixture.hold();
    let checkout = fixture.create(&lock).unwrap().checkout;
    let in_checkout = |args: &[&str]| {
        crate::git::run(&fixture.console, &checkout, "fixture", args.iter().copied()).unwrap();
    };
    let unsaved =
        || super::super::unsaved_work(&fixture.console, &fixture.origin, &fixture.slot(1)).unwrap();
    let evict = || {
        let mut store = crate::worktree_record::Store::default();
        let cutting = fixture.slot(1).with_file_name("f".repeat(40));
        crate::worktree_record::enforce(
            &fixture.console,
            &mut store,
            &lock,
            &fixture.origin,
            &fixture.origin,
            1,
            &cutting,
        )
        .unwrap();
        !fixture.slot(1).exists()
    };

    in_checkout(&["commit", "--quiet", "--allow-empty", "-m", "work"]);
    assert!(!super::super::is_dirty(&fixture.console, &checkout).unwrap());
    let work = crate::git::resolve_commit(&fixture.console, &checkout, "HEAD").unwrap();
    assert!(unsaved().unwrap().contains(work.short().as_str()));
    assert!(matches!(
        fixture.create(&lock),
        Err(DevError::Refused(why)) if why.contains("no branch or tag")
    ));
    assert!(!evict());

    // The commit brokkr was asked to cut is not work, whether a ref holds it
    // or not.
    fixture.git(&["commit", "--quiet", "--amend", "-m", "amended"]);
    in_checkout(&["checkout", "--quiet", "--detach", fixture.commit.as_str()]);
    assert_eq!(unsaved(), None);

    in_checkout(&["checkout", "--quiet", "--detach", work.as_str()]);
    assert!(!evict());
    fixture.git(&["branch", "saved", work.as_str()]);
    assert_eq!(unsaved(), None);
    assert!(evict());
}

/// A commit whose lockfile does not fit its manifests has it amended by every
/// build, which must neither spoil the slot nor be undone over other work.
#[test]
fn a_tracked_lockfile_a_build_amended_is_put_back() {
    use std::os::unix::fs::PermissionsExt as _;

    let _process = crate::test_scratch::process_global_lock();
    let mut fixture = Fixture::new("cut_lockfile");
    let committed = b"# committed\n";
    std::fs::write(fixture.origin.join("Cargo.lock"), committed).unwrap();
    std::fs::write(
        fixture.origin.join(".gitattributes"),
        "Cargo.lock text eol=crlf\n",
    )
    .unwrap();
    fixture.git(&["add", "--force", "Cargo.lock", ".gitattributes"]);
    fixture.git(&["commit", "--quiet", "-m", "track the lockfile"]);
    fixture.commit = crate::git::resolve_commit(&fixture.console, &fixture.origin, "HEAD").unwrap();
    let lock = fixture.hold();
    let tree = fixture.create(&lock).unwrap();
    let path = tree.checkout.join("Cargo.lock");
    let cut = std::fs::read(&path).unwrap();
    assert_eq!(cut, b"# committed\r\n", "a checkout converts it");
    let kept = fixture.slot(1).join(super::super::restore::KEPT);
    let copies = || {
        let mut found: Vec<_> = std::fs::read_dir(&kept)
            .unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect();
        found.sort();
        found
    };
    let dirty = || super::super::is_dirty(&fixture.console, &tree.checkout).unwrap();

    // After the run, twice with the same amendment: eviction sees it clean.
    for _ in 0..2 {
        std::fs::write(&path, b"amended\n").unwrap();
        assert!(dirty());
        tree.restore_lockfiles(&fixture.console, &fixture.origin);
        assert_eq!(std::fs::read(&path).unwrap(), cut);
        assert!(!dirty());
        assert_eq!(copies(), [b"amended\n"]);
    }

    // A run that was killed left it: admission mends it.
    std::fs::write(&path, b"left\n").unwrap();
    assert_eq!(fixture.create(&lock).unwrap().checkout, tree.checkout);
    assert_eq!(std::fs::read(&path).unwrap(), cut);
    assert_eq!(copies(), [&b"amended\n"[..], b"left\n"]);

    let refused = |why: &str| {
        let before = std::fs::read(&path).unwrap();
        assert!(
            matches!(fixture.create(&lock), Err(DevError::Refused(_))),
            "{why}"
        );
        tree.restore_lockfiles(&fixture.console, &fixture.origin);
        assert_eq!(std::fs::read(&path).unwrap(), before, "{why}");
    };
    // Beside any other change it is left alone.
    let source = tree.checkout.join("src/lib.rs");
    std::fs::write(&source, b"// edited\n").unwrap();
    std::fs::write(&path, b"mine\n").unwrap();
    refused("another file is edited");
    std::fs::write(&source, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    refused("its mode changed too");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Nothing is replaced that was not kept first.
    std::fs::rename(&kept, fixture.slot(1).join("moved")).unwrap();
    std::os::unix::fs::symlink(&fixture.origin, &kept).unwrap();
    refused("the place for the copy is a link");
    std::fs::remove_file(&kept).unwrap();
    fixture.create(&lock).unwrap();
    assert_eq!(copies(), [b"mine\n"]);
    let copy = std::fs::read_dir(&kept).unwrap().next().unwrap().unwrap();
    std::fs::write(copy.path(), b"").unwrap();
    std::fs::write(&path, b"mine\n").unwrap();
    refused("the copy already there is another file");
}
