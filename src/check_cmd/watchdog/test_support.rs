//! Fixtures the watchdog's test modules share.

pub(super) const TEST_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

pub(super) fn blocked_watchdog_task(
    started: std::sync::mpsc::Sender<&'static str>,
    name: &'static str,
) -> (std::sync::mpsc::Sender<()>, impl Fn() + Send + 'static) {
    let (release, blocked) = std::sync::mpsc::channel();
    (release, move || {
        started.send(name).ok();
        blocked.recv().ok();
    })
}
