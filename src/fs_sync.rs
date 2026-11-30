//! File and directory durability for atomic writes and install transactions.

use std::{fs::File, io};

pub(crate) fn sync_all(file: &File) -> io::Result<()> {
    #[cfg(test)]
    if SIMULATE_SUCCESS.get() {
        return Ok(());
    }
    file.sync_all()
}

#[cfg(test)]
thread_local! {
    static SIMULATE_SUCCESS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Let a fault sweep test transaction recovery using real filesystem state
/// without waiting for the disk at every successful durability boundary.
#[cfg(test)]
pub(crate) fn with_simulated_syncs(run: impl FnOnce()) {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            SIMULATE_SUCCESS.set(self.0);
        }
    }

    let _restore = Restore(SIMULATE_SUCCESS.replace(true));
    run();
}
