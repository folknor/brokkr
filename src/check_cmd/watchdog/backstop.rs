//! The direct exit of a run that did not unwind in time.

use std::time::Duration;

use super::timing::WatchdogTiming;
use super::{BACKSTOP_CLEANUP_BUDGET, UNWIND_GRACE, WATCHDOG_EXIT_CODE, spawn_watchdog_worker};
use crate::output::ConsoleSession;

/// A timer panic must end the run even if the foreground never joins it.
/// Arm a kernel deadline before touching procfs or the usual panic output.
/// Neither the deadline nor the sweeps depend on starting another thread.
pub(super) fn install_panic_hook() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !matches!(
                std::thread::current().name(),
                Some(super::TIMER_THREAD | super::BACKSTOP_THREAD)
            ) {
                return report(info);
            }
            // SAFETY: restore the terminating disposition and unblock the
            // alarm here even if the caller ignored or masked it. This
            // process is exiting, so no prior alarm needs restoring.
            unsafe {
                libc::signal(libc::SIGALRM, libc::SIG_DFL);
                let mut set = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGALRM);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                libc::alarm(5);
            }
            crate::shutdown::request_shutdown();
            // Catch a fork missed by the first census, as on expiry.
            crate::shutdown::kill_descendants(std::process::id());
            crate::shutdown::kill_descendants(std::process::id());
            report(info);
            // SAFETY: skip exit hooks and flushing on this fatal path.
            unsafe { libc::_exit(101) }
        }));
    });
}

/// Exit directly after a best-effort cleanup. The kernel releases the flock,
/// and lockfile readers fail closed on the stale record.
pub(super) fn backstop_exit(console: &ConsoleSession, timing: &impl WatchdogTiming) -> ! {
    let ended_at = std::time::SystemTime::now();
    let ending = timing.now();
    let cleanup_timing = timing.clone();
    let notice_console = console.clone();
    let cleanup_console = console.clone();
    run_backstop_cleanup(
        console,
        BACKSTOP_CLEANUP_BUDGET,
        timing,
        move || {
            notice_console.error_forced(&format!(
                "watchdog shutdown did not finish within {}s; exiting {WATCHDOG_EXIT_CODE} directly",
                UNWIND_GRACE.as_secs(),
            ));
        },
        move || {
            crate::tree_policy::restore_active_hold(&cleanup_console);
            // History timing can block in procfs. Restore the hold first and
            // leave these reads inside the bounded cleanup worker.
            let delay = cleanup_timing.now().saturating_duration_since(ending);
            let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            // The command history requires a numeric elapsed time.
            let elapsed_ms = process_age_ms()
                .unwrap_or_default()
                .saturating_sub(delay_ms);
            let raw_args = crate::startup::cli_argv()
                .and_then(|argv| argv.get(1..))
                .unwrap_or_default();
            crate::history_cmd::record_history(
                &cleanup_console,
                raw_args,
                ended_at,
                elapsed_ms,
                WATCHDOG_EXIT_CODE,
                None,
            );
        },
    );
    // SAFETY: _exit takes only the status code. It bypasses exit hooks and
    // stdio flushing, which could wait behind the same blocked writes.
    unsafe { libc::_exit(WATCHDOG_EXIT_CODE) }
}

fn run_backstop_cleanup(
    console: &ConsoleSession,
    budget: Duration,
    timing: &impl WatchdogTiming,
    notice: impl FnOnce() + Send + 'static,
    cleanup: impl FnOnce() + Send + 'static,
) {
    let started = timing.now();
    drop(spawn_watchdog_worker("check-watchdog-exit-notice", notice));
    let (done, finished) = std::sync::mpsc::channel();
    drop(spawn_watchdog_worker("check-watchdog-cleanup", move || {
        cleanup();
        done.send(()).ok();
    }));
    // Tree restoration and history may also block in filesystem I/O or
    // logging. Never join the worker on the timed exit path. A worker that
    // could not start, or did not finish, is said on a worker of its own, best
    // effort: the exit follows at once, and stderr may be what is blocked.
    if timing
        .receive(&finished, timing.remaining(started, budget))
        .is_err()
    {
        let console = console.clone();
        drop(spawn_watchdog_worker(
            "check-watchdog-cleanup-notice",
            move || {
                console.error_forced(
                    "watchdog cleanup did not finish; the next locked command in the tree \
                 recovers any tree edit left in place",
                );
            },
        ));
    }
}

/// How long this process has been running, from `/proc/self/stat`'s starttime
/// against `/proc/uptime` - the backstop's stand-in for `main`'s own clock,
/// which lives on the thread that did not unwind.
fn process_age_ms() -> Option<u64> {
    use crate::process;
    let ticks = process::ProcStat::read_self().ok()?.start();
    let start = process::ticks_duration(ticks.get(), process::clock_ticks_per_second()?);
    let age = process::uptime()?.saturating_sub(start);
    Some(u64::try_from(age.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::super::test_support::{TEST_WAIT, blocked_watchdog_task};
    use super::super::timing::manual::ManualTiming;
    use super::*;

    #[test]
    #[allow(clippy::panic)]
    fn timer_panic_stops_the_process() {
        const CHILD: &str = "BROKKR_TEST_TIMER_PANIC";
        if std::env::var_os(CHILD).is_some() {
            install_panic_hook();
            let timer = std::thread::Builder::new()
                .name(super::super::TIMER_THREAD.into())
                .spawn(|| panic!("timer failure"))
                .expect("start timer");
            // A lost timer alone would let this test process pass.
            drop(timer.join());
            return;
        }
        let root = crate::test_scratch::SCRATCH.dir("watchdog", "timer_panic");
        let ran = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "check_cmd::watchdog::backstop::tests::timer_panic_stops_the_process",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", &root)
            .env("XDG_DATA_HOME", &root)
            .output()
            .expect("run panicking timer");
        assert_eq!(ran.status.code(), Some(101), "{ran:?}");
        assert!(
            String::from_utf8_lossy(&ran.stderr).contains("timer failure"),
            "{ran:?}"
        );
    }

    #[test]
    #[allow(clippy::panic)]
    fn stuck_panic_report_cannot_disable_the_ceiling() {
        use std::os::unix::process::ExitStatusExt as _;

        const CHILD: &str = "BROKKR_TEST_STUCK_PANIC";
        if std::env::var_os(CHILD).is_some() {
            std::panic::set_hook(Box::new(|_| std::thread::sleep(Duration::from_secs(15))));
            install_panic_hook();
            let timer = std::thread::Builder::new()
                .name(super::super::BACKSTOP_THREAD.into())
                .spawn(|| panic!("backstop failure"))
                .expect("start backstop");
            drop(timer.join());
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "check_cmd::watchdog::backstop::tests::stuck_panic_report_cannot_disable_the_ceiling",
            ])
            .env(CHILD, "1")
            .status()
            .expect("run panicking backstop");
        assert_eq!(status.signal(), Some(libc::SIGALRM));
    }

    #[test]
    fn blocked_backstop_notice_and_cleanup_leave_exit_runnable() {
        let console = &crate::output::ConsoleSession::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_notice, notice) = blocked_watchdog_task(started_tx.clone(), "notice");
        let (release_cleanup, cleanup) = blocked_watchdog_task(started_tx, "cleanup");
        let (waited, waits) = std::sync::mpsc::channel();
        let setup = BACKSTOP_CLEANUP_BUDGET / 2;
        let (exiting, exit) = std::sync::mpsc::channel();
        let console = console.clone();
        let timer = std::thread::spawn(move || {
            let timing = ManualTiming {
                now: std::cell::Cell::new(Instant::now()),
                read_step: setup,
                waited,
            };
            run_backstop_cleanup(&console, BACKSTOP_CLEANUP_BUDGET, &timing, notice, cleanup);
            exiting.send(()).expect("exiting");
        });
        let mut started =
            [(); 2].map(|()| started_rx.recv_timeout(TEST_WAIT).expect("sink started"));
        started.sort_unstable();
        assert_eq!(started, ["cleanup", "notice"]);
        assert_eq!(
            waits.recv_timeout(TEST_WAIT).expect("cleanup wait"),
            BACKSTOP_CLEANUP_BUDGET - setup
        );
        exit.recv_timeout(TEST_WAIT).expect("ready to exit");
        drop((release_notice, release_cleanup));
        timer.join().expect("timer exits");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_age_is_plausible() {
        // This test binary has been running for less than a day; a wrong
        // field or unit (ticks read as seconds, say) overshoots that by
        // orders of magnitude.
        let age = process_age_ms();
        assert!(
            age.is_some_and(|age| age < 24 * 3600 * 1000),
            "age {age:?}ms"
        );
    }
}
