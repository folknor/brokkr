//! Serve lifecycle, selection and registry reconciliation tests.

#![allow(clippy::unwrap_used)]
use super::log::contains;
use super::report::pinning_in;
use super::start::local_scope;
use super::stop::stop;
use super::*;
use crate::lockfile::schema::Scope;

/// Every reason a stack splices after "is" is a state, not a clause:
/// "member runner is its supervisor is gone" was brokkr 272.
#[test]
fn health_reasons_read_after_is() {
    for down in [
        Down::Starting,
        Down::Stopping,
        Down::NotRunning,
        Down::Unsupervised,
    ] {
        let why = Health::Unhealthy(down).reason().unwrap();
        assert!(!why.contains(" is "), "{why}");
    }
    assert_eq!(Health::Unready.reason().as_deref(), Some(UNREADY));
    assert_eq!(
        Health::Unhealthy(Down::Unsupervised).reason().as_deref(),
        Some("without its supervisor")
    );
    assert!(Health::Healthy.reason().is_none());
}

#[test]
fn listed_ids_keep_stop_selectors_distinct() {
    let generation = |token| Outstanding {
        token: RunToken::parse(token).unwrap(),
        intent: None,
        standing: Standing::Starting,
    };
    let live = [
        generation("12345678000000000000000000000000"),
        generation("12345678000000000000000000000001"),
        generation("87654321000000000000000000000000"),
    ];
    assert_eq!(
        live[0].listed_id(&live),
        "id:12345678000000000000000000000000"
    );
    assert_eq!(
        live[1].listed_id(&live),
        "id:12345678000000000000000000000001"
    );
    assert_eq!(live[2].listed_id(&live), "87654321");
}

#[test]
fn names_are_target_shaped_words() {
    assert!(valid_name("nidhogg-serve"));
    assert!(valid_name("a_b1"));
    assert!(!valid_name(""));
    assert!(!valid_name("../x"));
    assert!(!valid_name("a.b"));
    assert!(!valid_name(&"x".repeat(65)));
}

#[test]
fn ready_text_is_a_byte_substring() {
    assert!(contains(b"x\nListening on 0.0.0.0:3033\n", b"Listening on"));
    assert!(!contains(b"Listen", b"Listening"));
    assert!(!contains(b"Listening", b""));
}

/// A measurement under a hold refuses while a generation's flock is held
/// and proceeds once it is retired; without a hold it is an internal
/// error, never a silent pass.
#[test]
fn a_measurement_refuses_exactly_while_a_generation_is_outstanding() {
    let console = &crate::output::ConsoleSession::new();
    // Serialised with the script-bench tests, which measure under a hold
    // against the same scratch registry.
    let _serial = crate::test_scratch::process_global_lock();
    assert!(matches!(
        refuse_measurement(console, "a test"),
        Err(DevError::Internal(_))
    ));
    let roots = crate::project::detect_roots().unwrap();
    let _hold = crate::lockfile::test_hold(console, &roots.0, &roots.1);
    refuse_measurement(console, "a test").unwrap();
    let dir = registry::dir().unwrap();
    let intent = fixture(&dir);
    let held = registry::publish(console, &dir, &intent, None).unwrap();
    let refused = refuse_measurement(console, "a test")
        .unwrap_err()
        .to_string();
    assert!(refused.contains("demo/srv"), "{refused}");
    drop(held);
    refuse_measurement(console, "a test").unwrap();
}

/// An intent recorded here, now, with this process's scope.
fn fixture(dir: &Path) -> Intent {
    let host = local_scope().unwrap();
    Intent {
        token: RunToken::mint().unwrap(),
        scope: Scope::new(Some("demo"), dir),
        name: "srv".into(),
        target: "srv".into(),
        exec: None,
        args: Vec::new(),
        worktrees: Vec::new(),
        cwd: "/r".into(),
        grace: DEFAULT_GRACE,
        kill_mode: KillMode::Group,
        host: host.into(),
        launched: Some(1),
        awaits_ready: false,
        stack: None,
    }
}

#[test]
fn publication_dates_the_generation_after_setup() {
    let mut intent = fixture(Path::new("/project"));
    intent.launched = None;
    intent.encode().unwrap();
    assert_eq!(intent.launched, None);
    intent.mark_launch(Some(1200));
    assert_eq!(intent.launched, Some(1200));
}

#[test]
fn successive_replacements_sweep_only_the_selected_ended_generations() {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::test_scratch::SCRATCH.dir("serve", "natural_exits");
    let dir = root.join("registry");
    let other = Intent {
        name: "other".into(),
        ..fixture(&root)
    };
    drop(registry::publish(console, &dir, &other, None).unwrap());
    for _ in 0..2 {
        let old = fixture(&root);
        std::fs::create_dir_all(old.generation()).unwrap();
        drop(registry::publish(console, &dir, &old, None).unwrap());
        let kept = retire_ended(console, &dir, &root, "srv").unwrap();
        assert!(
            registry::read_entry(&dir, &old.token).unwrap().is_none(),
            "ended generation still registered, outstanding at retirement: {kept:?}"
        );
        assert!(registry::read_entry(&dir, &other.token).unwrap().is_some());
    }
}

/// A held entry is starting; a free one from an earlier boot retires
/// unscanned; a free one here with no carrier left retires; a free one
/// whose scope has a gap stays outstanding, never judged gone.
#[test]
fn reconcile_retires_only_what_it_can_judge_gone() {
    let console = &crate::output::ConsoleSession::new();
    let dir = crate::test_scratch::SCRATCH.dir("serve", "reconcile");
    let earlier = Intent {
        host: crate::lockfile::schema::ProcessScope {
            boot: crate::process::BootId::new("00000000-0000-0000-0000-000000000000"),
            ..local_scope().unwrap().into()
        },
        ..fixture(&dir)
    };
    let held = registry::publish(console, &dir, &earlier, None).unwrap();
    let live = outstanding(console, &dir).unwrap();
    assert_eq!(live.len(), 1);
    assert!(matches!(live[0].standing, Standing::Starting));
    drop(held);
    assert!(inspect(&dir).unwrap().is_empty());
    assert!(
        registry::read_entry(&dir, &earlier.token)
            .unwrap()
            .is_some()
    );
    assert!(
        outstanding(console, &dir).unwrap().is_empty(),
        "an earlier boot's entry retires"
    );
    assert!(
        registry::read_entry(&dir, &earlier.token)
            .unwrap()
            .is_none()
    );

    drop(registry::publish(console, &dir, &fixture(&dir), None).unwrap());
    assert!(
        outstanding(console, &dir).unwrap().is_empty(),
        "no carrier of a fresh token is visible, so it retires"
    );

    let gap = Intent {
        host: crate::lockfile::schema::ProcessScope {
            pid: None,
            ..local_scope().unwrap().into()
        },
        ..fixture(&dir)
    };
    drop(registry::publish(console, &dir, &gap, None).unwrap());
    let live = outstanding(console, &dir).unwrap();
    assert_eq!(live.len(), 1);
    assert!(matches!(live[0].standing, Standing::Unknown(_)));
    assert!(
        stop(console, &dir, &gap.token).is_err(),
        "nor does a stop retire it"
    );
}

#[test]
fn committed_corruption_stays_outstanding_and_keeps_its_files() {
    let console = &crate::output::ConsoleSession::new();
    let dir = crate::test_scratch::SCRATCH.dir("serve", "corrupt");
    let intent = fixture(&dir);
    std::fs::write(registry::lock_path(&dir, &intent.token), b"{\"token\":").unwrap();
    let generation = intent.generation();
    std::fs::create_dir_all(&generation).unwrap();
    let file = generation.join(LAUNCH_ENV_FILE);
    std::fs::write(&file, b"payload").unwrap();

    for found in [inspect(&dir).unwrap(), outstanding(console, &dir).unwrap()] {
        assert!(matches!(found[0].standing, Standing::Corrupt(_)));
        assert_eq!(found[0].listed_id(&found), found[0].selector());
    }
    assert!(stop(console, &dir, &intent.token).is_err());
    assert!(file.exists());
    assert!(registry::lock_path(&dir, &intent.token).exists());
}

/// A slot stays pinned while the generation that recorded it is
/// outstanding, by any spelling of the same directory, and is released
/// once the generation is judged gone, without retiring the entry.
#[test]
fn a_recorded_worktree_is_pinned_while_its_generation_is_outstanding() {
    let console = &crate::output::ConsoleSession::new();
    let dir = crate::test_scratch::SCRATCH.dir("serve", "pinning");
    let slot = dir.join("slot");
    let other = dir.join("other");
    std::fs::create_dir_all(&slot).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let intent = Intent {
        worktrees: vec![slot.clone()],
        ..fixture(&dir)
    };
    let held = registry::publish(console, &dir, &intent, None).unwrap();
    let why = pinning_in(&dir, &slot).unwrap().unwrap();
    assert!(why.contains(intent.token.as_str()), "{why}");
    assert!(pinning_in(&dir, &other.join("../slot")).unwrap().is_some());
    assert!(pinning_in(&dir, &other).unwrap().is_none());
    drop(held);
    assert!(pinning_in(&dir, &slot).unwrap().is_none());
    assert!(
        registry::read_entry(&dir, &intent.token).unwrap().is_some(),
        "a pin check only looks"
    );
}
