//! The iteration protocol against real children spawned through the choke
//! point (`process::spawn::spawn_reserved_for_test`). Covers borrows,
//! conflicts, crashes, and spools.

#![allow(clippy::unwrap_used)]

use crate::output::ConsoleSession;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use super::LaunchSpec;
use super::iteration::{Call, Iteration};
use super::store::{Access, Scan};

const SH: &str = "/bin/sh";

/// A scan of the process's test store, inside the critical section.
fn scan(console: &ConsoleSession) -> Scan {
    super::store().unwrap().scan(console)
}

/// The reservation whose resources include `dir`, if the scan kept one.
fn kept(scan: &Scan, dir: &Path) -> bool {
    scan.reservations
        .iter()
        .any(|r| r.resources.iter().any(|res| res.lexical == dir))
}

/// Run `script` under `sh` as the call's child, stdout into its spool.
fn spawn(console: &ConsoleSession, call: Call, script: &str, args: &[&Path]) -> (Child, Call) {
    let mut cmd = Command::new(SH);
    cmd.arg("-c").arg(script).arg("sh").args(args);
    cmd.stdout(Stdio::from(call.stdout().unwrap()));
    crate::process::spawn::spawn_reserved_for_test(console, cmd, call)
        .unwrap()
        .into_parts_for_test()
}

fn fixture(name: &str) -> (PathBuf, PathBuf) {
    let root = crate::test_scratch::SCRATCH.dir("reservations", name);
    let input = root.join("in.txt");
    std::fs::write(&input, b"input\n").unwrap();
    (root, input)
}

/// The whole cycle: the child holds only its borrow, writes its output and
/// stdout, and is refused nothing; a third party is refused the output while
/// it runs; the finished call hands back its spool; the owner's release
/// removes the iteration.
#[test]
fn a_call_borrows_from_its_iteration_and_the_owner_release_reclaims_it() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-cycle");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();
    let out = iteration.output("copy.txt").unwrap();
    let scratch = iteration.scratch(console, "tmp").unwrap();
    assert!(scratch.is_dir() && scratch.starts_with(&dir));
    let call = iteration
        .call(
            console,
            &[
                (input.clone(), Access::Read),
                (out.clone(), Access::Write),
                (scratch.clone(), Access::Write),
            ],
            None,
            false,
        )
        .unwrap();
    let (mut child, call) = spawn(
        console,
        call,
        "sleep 0.5; cat \"$1\" > \"$2\"; echo done",
        &[&input, &out],
    );
    let rival = LaunchSpec::new(root.clone(), Vec::new(), vec![out.clone()], None);
    assert!(
        rival.launch(console, &[], &root, &[]).is_err(),
        "the iteration's output is reserved while the call runs"
    );
    assert!(child.wait().unwrap().success());
    let spool = call.finish(console).unwrap();
    assert_eq!(spool.preview(64).unwrap().bytes, b"done\n");
    assert_eq!(std::fs::read(&out).unwrap(), b"input\n");
    iteration.release(console).unwrap();
    assert!(!dir.exists(), "the owner's release removes the iteration");
    assert!(input.exists(), "an input is never removed");
}

/// Admission refuses a third party writing into the iteration, a call writing
/// an input or an earlier spool, a call reaching outside what the iteration
/// holds, and a call conflicting with a sibling borrow still held.
#[test]
fn conflicting_declarations_are_refused_at_the_call() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-conflict");
    let outside = root.join("outside.txt");
    std::fs::write(&outside, b"").unwrap();
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();
    let out = iteration.output("o").unwrap();

    let third = LaunchSpec::new(root.clone(), Vec::new(), vec![dir.join("x")], None);
    assert!(third.launch(console, &[], &root, &[]).is_err());

    let err = iteration
        .call(console, &[(input.clone(), Access::Write)], None, false)
        .unwrap_err();
    assert!(err.to_string().contains("read-only for the run"), "{err}");
    let err = iteration
        .call(console, &[(outside.clone(), Access::Read)], None, false)
        .unwrap_err();
    assert!(err.to_string().contains("not within"), "{err}");

    let first = iteration
        .call(console, &[(out.clone(), Access::Write)], None, false)
        .unwrap();
    let err = iteration
        .call(console, &[(out.clone(), Access::Read)], None, false)
        .unwrap_err();
    assert!(
        err.to_string().contains("overlaps"),
        "a sibling borrow still held: {err}"
    );
    let spool = first.finish(console).unwrap();
    let err = iteration
        .call(
            console,
            &[(spool.path().to_path_buf(), Access::Write)],
            None,
            false,
        )
        .unwrap_err();
    assert!(err.to_string().contains("read-only for the run"), "{err}");
    iteration
        .call(
            console,
            &[
                (out.clone(), Access::Read),
                (spool.path().to_path_buf(), Access::Read),
            ],
            None,
            false,
        )
        .unwrap()
        .finish(console)
        .unwrap();
    iteration.release(console).unwrap();
}

#[test]
fn moved_spool_and_replacement_are_both_read_only() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-moved-spool");
    let mut iteration = Iteration::admit(console, &root, &[input]).unwrap();
    let out = iteration.output("moved").unwrap();
    let alias = iteration.output("alias").unwrap();
    let call = iteration.call(console, &[], None, false).unwrap();
    let spool = call.finish(console).unwrap();
    std::fs::rename(spool.path(), &out).unwrap();
    std::fs::write(spool.path(), b"replacement").unwrap();
    std::fs::hard_link(&out, &alias).unwrap();
    for path in [&out, &alias, &spool.path().to_path_buf()] {
        let err = iteration
            .call(console, &[(path.clone(), Access::Write)], None, false)
            .unwrap_err();
        assert!(err.to_string().contains("read-only for the run"), "{err}");
    }
    iteration.write_file(console, &alias, b"new").unwrap();
    assert!(std::fs::read(out).unwrap().is_empty());
    iteration.release(console).unwrap();
}

/// brokkr's own scratch creation is a write admitted like a call's: a
/// sibling borrow still reserving `scratch/` refuses it.
#[test]
fn scratch_creation_respects_a_sibling_borrow() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-scratch-sibling");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let area = iteration.dir().join("scratch");
    let reader = iteration
        .call(console, &[(area.clone(), Access::Read)], None, false)
        .unwrap();
    let err = iteration.scratch(console, "tmp").unwrap_err();
    assert!(err.to_string().contains("overlaps"), "{err}");
    assert!(!area.join("tmp").exists());
    reader.finish(console).unwrap();
    iteration.scratch(console, "tmp2").unwrap();
    iteration.release(console).unwrap();
}

/// The veto resolves an input as the caller spelled it, at the call: a link
/// in that spelling retargeted since admission still vetoes a write to
/// where the input now resolves.
#[test]
fn the_veto_follows_an_input_spelling_retargeted_since_admission() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let root = crate::test_scratch::SCRATCH.dir("reservations", "iteration-retarget");
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::write(root.join("a/in.txt"), b"x").unwrap();
    let link = root.join("link");
    std::os::unix::fs::symlink(root.join("a/b"), &link).unwrap();
    let input = link.join("..").join("in.txt");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let out = iteration.dir().join("out");
    std::fs::create_dir(out.join("sub")).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(out.join("sub"), &link).unwrap();
    let err = iteration
        .call(console, &[(out.join("in.txt"), Access::Write)], None, false)
        .unwrap_err();
    assert!(err.to_string().contains("read-only for the run"), "{err}");
    iteration.release(console).unwrap();
}

/// Crash mid-borrow: brokkr's own descriptors on the owner and the borrow
/// close unreleased while the child still runs. Every scan keeps the
/// iteration until the child is gone; the next one reclaims it.
#[test]
fn a_crash_mid_borrow_keeps_the_iteration_until_the_child_is_gone() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-crash-mid");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();
    let call = iteration.call(console, &[], None, false).unwrap();
    let (mut child, call) = spawn(console, call, "exec sleep 30", &[]);
    call.abandon_for_test();
    iteration.abandon_for_test();

    let found = scan(console);
    assert!(kept(&found, &dir), "{found:?}");
    assert!(
        dir.exists(),
        "the borrow the child carries pins the iteration"
    );
    assert!(
        dir.exists() && kept(&scan(console), &dir),
        "and keeps pinning it"
    );

    child.kill().unwrap();
    child.wait().unwrap();
    let found = scan(console);
    assert!(!kept(&found, &dir), "{found:?}");
    assert!(!dir.exists(), "reclaimed once the child is gone");
}

/// Crash after the child's exit: nothing was released and nothing holds
/// either lease, so the next scan reclaims the iteration.
#[test]
fn a_crash_after_the_child_exited_is_reclaimed_by_the_next_scan() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-crash-after");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();
    let call = iteration.call(console, &[], None, false).unwrap();
    let (mut child, call) = spawn(console, call, "echo gone", &[]);
    assert!(child.wait().unwrap().success());
    call.abandon_for_test();
    iteration.abandon_for_test();
    let found = scan(console);
    assert!(!kept(&found, &dir), "{found:?}");
    assert!(!dir.exists());
}

/// The owner's release while a descendant still holds a borrow keeps the
/// iteration, and is the error; the scan after the holder is gone reclaims.
#[test]
fn an_owner_release_under_a_surviving_descendant_keeps_the_iteration() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-survivor");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();
    let call = iteration.call(console, &[], None, false).unwrap();
    let (mut child, call) = spawn(console, call, "exec sleep 30", &[]);
    let err = call.finish(console).unwrap_err();
    assert!(err.to_string().contains("still held"), "{err}");
    let err = iteration.release(console).unwrap_err();
    assert!(err.to_string().contains("borrow"), "{err}");
    assert!(dir.exists());
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!kept(&scan(console), &dir));
    assert!(!dir.exists());
}

/// A child that displaced `stdout/` or `scratch/`, by a plain directory or a
/// link, makes the next creation there fail, and nothing is made where the
/// link leads.
#[test]
fn a_displaced_area_fails_the_next_creation() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-displaced");
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();

    std::fs::rename(dir.join("stdout"), dir.join("moved")).unwrap();
    std::fs::create_dir(dir.join("stdout")).unwrap();
    let err = iteration.call(console, &[], None, false).unwrap_err();
    assert!(err.to_string().contains("replaced"), "{err}");
    std::fs::remove_dir(dir.join("stdout")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.join("stdout")).unwrap();
    assert!(iteration.call(console, &[], None, false).is_err());

    std::fs::rename(dir.join("scratch"), dir.join("moved-scratch")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.join("scratch")).unwrap();
    assert!(iteration.scratch(console, "tmp").is_err());
    assert_eq!(
        std::fs::read_dir(&elsewhere).unwrap().count(),
        0,
        "nothing made through a link"
    );
    iteration.release(console).unwrap();
    assert!(!dir.exists());
    assert!(elsewhere.exists(), "a link's target is not the iteration's");
}

/// A call asking for a report gets an empty file under `profile/`, declared
/// written by its borrow while it runs and readable once it is finished; a
/// call that does not ask gets none.
#[test]
fn a_report_is_made_empty_reserved_and_read_back() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-report");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let dir = iteration.dir().to_path_buf();
    let plain = iteration.call(console, &[], None, false).unwrap();
    assert!(plain.report().is_none());
    plain.finish(console).unwrap();
    let call = iteration.call(console, &[], None, true).unwrap();
    let report = call.report().unwrap().to_path_buf();
    assert!(report.starts_with(dir.join("profile")));
    assert_eq!(std::fs::read(&report).unwrap(), b"");
    let err = iteration
        .call(console, &[(report.clone(), Access::Read)], None, false)
        .unwrap_err();
    assert!(err.to_string().contains("overlaps"), "a held report: {err}");
    std::fs::write(&report, b"{}").unwrap();
    call.finish(console).unwrap();
    let mut read = String::new();
    std::io::Read::read_to_string(
        &mut iteration.open_file(console, &report).unwrap(),
        &mut read,
    )
    .unwrap();
    assert_eq!(read, "{}");
    iteration.release(console).unwrap();
    assert!(!dir.exists());
}

/// A spool keeps all of a child's stdout; the preview is bounded and says
/// whether there was more.
#[test]
fn a_spool_keeps_everything_and_previews_a_bounded_start() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-spool");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    let call = iteration.call(console, &[], None, false).unwrap();
    let (mut child, call) = spawn(
        console,
        call,
        "i=0; while [ $i -lt 100 ]; do printf x; i=$((i+1)); done",
        &[],
    );
    assert!(child.wait().unwrap().success());
    let spool = call.finish(console).unwrap();
    let short = spool.preview(10).unwrap();
    assert_eq!((short.bytes.len(), short.truncated), (10, true));
    let whole = spool.preview(1000).unwrap();
    assert_eq!((whole.bytes.len(), whole.truncated), (100, false));
    assert_eq!(std::fs::metadata(spool.path()).unwrap().len(), 100);
    iteration.release(console).unwrap();
}

#[test]
fn output_and_scratch_names_are_single_components_given_once() {
    let console = &ConsoleSession::new();
    let _lock = crate::test_scratch::process_global_lock();
    let (root, input) = fixture("iteration-names");
    let mut iteration = Iteration::admit(console, &root, std::slice::from_ref(&input)).unwrap();
    for bad in ["", ".", "..", "a/b"] {
        assert!(iteration.output(bad).is_err(), "{bad:?}");
        assert!(iteration.scratch(console, bad).is_err(), "{bad:?}");
    }
    iteration.output("x").unwrap();
    assert!(iteration.output("x").is_err());
    iteration.scratch(console, "x").unwrap();
    assert!(iteration.scratch(console, "x").is_err());
    iteration.release(console).unwrap();
}

#[test]
fn trim_sees_a_populated_stage_until_the_next_successful_scan() {
    use std::os::unix::fs::PermissionsExt as _;
    let _lock = crate::test_scratch::process_global_lock();
    let console = &ConsoleSession::new();
    let (root, _) = fixture("trim-stage");
    let container = std::fs::File::open(&root).unwrap().into();
    let first = Iteration::admit(console, &root, &[]).unwrap();
    let id = scan(console)
        .reservations
        .into_iter()
        .find(|r| r.resources.iter().any(|res| res.lexical == first.dir()))
        .unwrap()
        .id;
    let stage = root.join(super::store::private_stage_name(&id));
    let blocked = first.dir().join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("data"), b"allocated").unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let paused = if std::fs::read_dir(&blocked).is_err() {
        assert!(first.release(console).is_err());
        None
    } else {
        // Privileged users can traverse mode 000. Pause at the same
        // post-rename state with the owner still held.
        std::fs::rename(first.dir(), &stage).unwrap();
        Some(first)
    };
    let second = Iteration::admit(console, &root, &[]).unwrap();
    let own = second.dir().file_name().unwrap();
    let retained = super::retained_iteration(&container, own).unwrap();
    assert_eq!(retained.as_deref(), stage.file_name());
    std::fs::set_permissions(
        stage.join("blocked"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    if let Some(first) = paused {
        first.release(console).unwrap();
    }
    assert!(!scan(console).reservations.iter().any(|r| r.id == id));
    assert!(!stage.exists());
    std::fs::create_dir(root.join(super::store::private_stage_name("abandoned"))).unwrap();
    assert_eq!(super::retained_iteration(&container, own).unwrap(), None);
    second.release(console).unwrap();
}

#[test]
fn another_arms_read_hold_protects_the_tree_before_container_creation() {
    use crate::preflight::TreeDigestVersion::V1;
    use crate::preflight::digest::read_only_path_digest;

    let _lock = crate::test_scratch::process_global_lock();
    let console = &ConsoleSession::new();
    let (root, input) = fixture("iteration-container-read");
    let tree = root.join("dataset");
    std::fs::create_dir(&tree).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&tree, &alias).unwrap();
    let held = super::hold_reads(console, &[tree.clone(), input.clone()], &root).unwrap();
    let digest = || read_only_path_digest(console, &tree, &root, V1).unwrap();
    let before = digest();
    for location in [
        tree.join("scratch/bench-iterations"),
        alias.join("scratch/bench-iterations"),
    ] {
        assert!(
            Iteration::admit_with_inputs(
                console,
                &location,
                std::slice::from_ref(&input),
                Some(&held),
            )
            .is_err()
        );
        assert_eq!(std::fs::read_dir(&tree).unwrap().count(), 0);
        assert_eq!(digest(), before);
    }
    drop(held);
    let iteration =
        Iteration::admit(console, &alias.join("scratch/bench-iterations"), &[]).unwrap();
    iteration.release(console).unwrap();
}
