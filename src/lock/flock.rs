//! The descriptor of the global lock file and what one acquisition did with
//! it. It exists from before the queue wait until the lock is released, on
//! every path, so it alone writes the acquisition's journal lines.
//!
//! The acquired and released lines are both written under the exclusive
//! flock, so the holders' lines are in the journal in the order they held
//! the lock.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;

use brokkr_lock::AcqId;

use super::hold_protocol::exclusive_try;
use super::journal::{Entrant, Event, Journal, now_ms};
use super::queue::WaiterRecord;
use crate::output::ConsoleSession;

/// How far the acquisition got, which decides its last line.
enum Stage {
    Opened,
    Queued,
    /// The flock was won at this time. Its line may not be written yet.
    Won(i64),
    Acquired(i64),
}

pub(super) struct GlobalFlock {
    file: File,
    stage: Stage,
    id: AcqId,
    journal: Journal,
    // Dropped after the descriptor: a console that blocks must not keep the
    // lock.
    trouble: Trouble,
}

impl GlobalFlock {
    pub(super) fn new(console: &ConsoleSession, file: File, id: AcqId, journal: Journal) -> Self {
        Self {
            file,
            stage: Stage::Opened,
            id,
            journal,
            trouble: Trouble {
                console: console.clone(),
                error: None,
            },
        }
    }

    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn id(&self) -> &AcqId {
        &self.id
    }

    /// The original process already wrote the queued event before exec.
    pub(super) fn resume(&mut self, id: AcqId) {
        self.id = id;
        self.stage = Stage::Queued;
    }

    /// When the flock was won.
    pub(super) fn acquired_ms(&self) -> Option<i64> {
        match self.stage {
            Stage::Won(at) | Stage::Acquired(at) => Some(at),
            Stage::Opened | Stage::Queued => None,
        }
    }

    /// The acquisition's place in the queue is published.
    pub(super) fn queued(&mut self, waiter: &WaiterRecord) {
        self.stage = Stage::Queued;
        let entrant = Entrant::new(self.id.as_str(), Some(waiter.joined_ms), &waiter.identity);
        self.write(&Event::Queued(entrant));
    }

    /// One exclusive try. It runs inside the queue's admission mutex, so it
    /// only notes a win: the admission can still fail after it, with the
    /// lock held all the same.
    ///
    /// `unwanted` is asked with the lock taken. If it says yes the lock goes
    /// back at once and the try counts as missed.
    pub(super) fn try_take(&mut self, unwanted: impl FnOnce() -> bool) -> io::Result<bool> {
        if !exclusive_try(self.file.as_raw_fd())? {
            return Ok(false);
        }
        let won = Stage::Won(now_ms());
        // SAFETY: this acquisition owns the descriptor.
        if unwanted() && unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) } == 0 {
            return Ok(false);
        }
        // Also where the lock could not be given back: this command then runs.
        self.stage = won;
        Ok(true)
    }

    /// Write the line of a win [`Self::try_take`] noted.
    pub(super) fn record_win(&mut self, waiter: &WaiterRecord) {
        if let Stage::Won(at) = self.stage {
            self.stage = Stage::Acquired(at);
            let entrant = Entrant::new(self.id.as_str(), Some(at), &waiter.identity);
            self.write(&Event::Acquired(entrant));
        }
    }

    fn write(&mut self, event: &Event) {
        if let Err(error) = self.journal.append(event) {
            self.trouble.error.get_or_insert(error);
        }
    }
}

impl Drop for GlobalFlock {
    fn drop(&mut self) {
        let id = self.id.as_str().to_owned();
        let at_unix_ms = now_ms();
        match self.stage {
            Stage::Opened | Stage::Won(_) => {}
            Stage::Queued => self.write(&Event::Left { at_unix_ms, id }),
            Stage::Acquired(_) => self.write(&Event::Released {
                at_unix_ms,
                id: Some(id),
            }),
        }
        // The descriptor closes after this body, and `trouble` speaks last.
    }
}

/// The first thing that went wrong with the journal.
struct Trouble {
    console: ConsoleSession,
    error: Option<io::Error>,
}

impl Drop for Trouble {
    fn drop(&mut self) {
        if let Some(error) = &self.error {
            self.console
                .warn(&format!("the lock event journal: {error}"));
        }
    }
}
