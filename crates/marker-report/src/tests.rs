#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;

brokkr_test_scratch::declare!(SCRATCH, root = "../..");

fn fifo(test: &str) -> PathBuf {
    SCRATCH.dir("marker_report", test).join("x.fifo")
}

fn stamp() -> Option<i64> {
    Some(7)
}

fn refused(path: &Path) -> String {
    match Reporter::open(path, Clock::Boot, stamp) {
        Ok(_) => panic!("attached to {}", path.display()),
        Err(error) => error.to_string(),
    }
}

#[test]
fn every_attempt_is_counted_before_its_outcome() {
    let path = fifo("outcomes");
    let offer = Offer::beside(&path).unwrap();
    let empty = offer.snapshot();
    assert_eq!((empty.declarations, empty.attempted), (0, 0));

    let reporter = Reporter::open(&path, Clock::Monotonic, stamp).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..100 {
                    reporter.attempt().whole();
                }
            });
        }
    });
    let open = reporter.attempt();
    assert_eq!(
        offer.snapshot().unresolved(),
        Some(1),
        "counted before its write"
    );
    open.failed();
    reporter.attempt().record(&Sent::Whole);
    reporter.attempt().record(&Sent::Torn);
    reporter.attempt().record(&Sent::Dropped);
    // Dropped on a path that never learnt the outcome.
    drop(reporter.attempt());
    // The page outlives the producer's mapping of it.
    drop(reporter);
    let seen = offer.snapshot();
    assert_eq!((seen.attempted, seen.whole, seen.failed), (405, 401, 3));
    assert_eq!(seen.unresolved(), Some(1));
}

#[test]
fn outcomes_past_the_attempts_contradict() {
    let snapshot = |attempted, whole, failed| Snapshot {
        declarations: 1,
        attempted,
        whole,
        failed,
        clocks: Vec::new(),
    };
    assert_eq!(snapshot(3, 1, 1).unresolved(), Some(1));
    assert_eq!(snapshot(1, 1, 1).unresolved(), None);
    assert_eq!(snapshot(1, u64::MAX, u64::MAX).unresolved(), None);
}

#[test]
fn a_declaration_brackets_its_stamp_and_the_table_is_bounded() {
    let path = fifo("clocks");
    let offer = Offer::beside(&path).unwrap();
    let mut inside = 0;
    let reporter = Reporter::open(&path, Clock::Boot, || {
        inside = boot_us().unwrap();
        // Longer than the clock's step, so a reading on the wrong side shows.
        std::thread::sleep(std::time::Duration::from_millis(2));
        stamp()
    })
    .unwrap();
    reporter.declare(Clock::Monotonic, || None);

    let seen = offer.snapshot();
    assert_eq!(seen.declarations, 2);
    let [first, second] = seen.clocks.as_slice() else {
        panic!("{:?}", seen.clocks);
    };
    assert_eq!(first.clock, Clock::Boot);
    let c = first.calibration.unwrap();
    assert_eq!(c.stamp_us, 7);
    assert!(
        c.boot_from_us <= inside && inside + 2_000 <= c.boot_to_us,
        "{inside}: {c:?}"
    );
    // The clock is known without a stamp to place.
    assert_eq!(
        *second,
        Declaration {
            clock: Clock::Monotonic,
            calibration: None
        }
    );

    for _ in 0..CLOCKS_MAX {
        reporter.declare(Clock::Boot, stamp);
    }
    let full = offer.snapshot();
    assert_eq!(full.declarations, CLOCKS_MAX as u64 + 2);
    assert_eq!(full.clocks.len(), CLOCKS_MAX);
}

/// A declaration that never finished keeps its place and is not read, and a
/// later one is unharmed.
#[test]
fn an_unfinished_declaration_is_counted_and_not_read() {
    let path = fifo("unfinished");
    let offer = Offer::beside(&path).unwrap();
    let interrupted = std::panic::catch_unwind(|| {
        drop(Reporter::open(&path, Clock::Boot, || {
            panic!("mid declaration")
        }));
    });
    assert!(interrupted.is_err());
    let reporter = Reporter::open(&path, Clock::Monotonic, stamp).unwrap();
    for _ in 0..CLOCKS_MAX {
        reporter.declare(Clock::Monotonic, stamp);
    }
    let seen = offer.snapshot();
    assert_eq!(seen.declarations, CLOCKS_MAX as u64 + 2);
    assert_eq!(seen.clocks.len(), CLOCKS_MAX - 1);
    assert!(seen.clocks.iter().all(|c| c.clock == Clock::Monotonic));
}

#[test]
fn a_stamp_from_another_time_namespace_is_not_placed() {
    let path = fifo("time_namespace");
    let offer = Offer::beside(&path).unwrap();
    let time_ns = &offer.mapping.page().time_ns;
    let other = time_ns.load(Ordering::SeqCst) + 1;
    // Another namespace, and one brokkr could not name.
    for held in [other, 0] {
        time_ns.store(held, Ordering::SeqCst);
        drop(Reporter::open(&path, Clock::Boot, stamp).unwrap());
    }
    let unplaced = Declaration {
        clock: Clock::Boot,
        calibration: None,
    };
    assert_eq!(offer.snapshot().clocks, [unplaced; 2]);
}

#[test]
fn only_the_fifos_own_live_report_is_attached() {
    let path = fifo("identity");
    assert_eq!(
        Reporter::open(&path, Clock::Boot, stamp)
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::NotFound)
    );
    let offer = Offer::beside(&path).unwrap();
    assert!(Offer::beside(&path).is_err(), "a locator is never replaced");

    // A copied locator names a live report, and another FIFO's.
    let other = path.with_file_name("y.fifo");
    std::fs::copy(locator_path(&path), locator_path(&other)).unwrap();
    assert!(refused(&other).contains("another FIFO"));

    // The descriptor went to something else since.
    let plain = File::open(locator_path(&path)).unwrap();
    let naming = |fd: i32| format!("{LOCATOR_MAGIC}\n{} {fd}\n", std::process::id());
    std::fs::write(locator_path(&other), naming(plain.as_raw_fd())).unwrap();
    assert!(refused(&other).contains("is gone"));

    for text in ["", "other 1\n1 2\n", "brokkr-marker-report-1\n1\n"] {
        std::fs::write(locator_path(&other), text).unwrap();
        assert!(refused(&other).contains("locator"), "{text:?}");
    }
    assert_eq!(offer.snapshot().declarations, 0, "nothing was touched");
}

const CHILD_FIFO: &str = "MARKER_REPORT_TEST_FIFO";

/// The other process of the test below; does nothing in an ordinary run.
#[test]
fn a_producer_that_dies_mid_line() {
    let Some(path) = std::env::var_os(CHILD_FIFO) else {
        return;
    };
    let reporter = Reporter::open(Path::new(&path), Clock::Boot, stamp).unwrap();
    reporter.attempt().whole();
    reporter.attempt().failed();
    let _open = reporter.attempt();
    // SAFETY: signals this process alone.
    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
}

#[test]
fn a_killed_producers_counts_survive_it() {
    let path = fifo("killed");
    let offer = Offer::beside(&path).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::a_producer_that_dies_mid_line"])
        .env(CHILD_FIFO, &path)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(libc::SIGKILL)
    );
    let seen = offer.snapshot();
    assert_eq!((seen.attempted, seen.whole, seen.failed), (3, 1, 1));
    assert_eq!(seen.unresolved(), Some(1));
    assert_eq!(seen.clocks.len(), 1);
}
