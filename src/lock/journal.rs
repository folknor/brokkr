//! The lock event journal: one JSON line for each command that enters the
//! queue, takes the lock, releases it or leaves without it. The commands
//! write it themselves, since a hold can begin and end between two looks at
//! the lock. `super::live` follows it.
//!
//! A line begins and ends with a newline, so a torn write costs only itself.
//! An append holds a shared flock on the journal's inode and first checks
//! that the path still names it. Rotation holds the exclusive one, so once a
//! journal is renamed no later line can reach it. Nobody waits for either
//! flock, and a reader takes none: a slow one must not decide how much the
//! commands keep.
//!
//! Rotation keeps one predecessor under its own name. A reader whose inode
//! is still linked after it opened the current journal knows that it opened
//! the direct successor. One whose inode is gone may have missed a journal
//! in between, and reports a gap.

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use brokkr_lock::{LockLayout, PrivateDir};
use serde::{Deserialize, Serialize};

use super::schema::Identity;
use crate::pending_lock::{LockAccess, open_lock, try_exclusive, try_shared};

brokkr_policy::declare! {
    pub(crate) EVENT_JOURNAL_POLICIES in "src/lock/journal.rs" {
        const ROTATE_AT: Bytes(u64) = 1024 * 1024;
        "Lock event journal rotation threshold";
        /// Only a rotation can turn an append away, and it is two syscalls.
        const APPEND_TRIES: Count(usize) = 5;
        "Lock event journal append attempts";
        const APPEND_RETRY: Milliseconds = 1;
        "Lock event journal append retry interval";
    }
}

/// The version of the event lines, which the stream prints first.
pub(super) const STREAM_VERSION: u32 = 1;

/// A command that waits for the lock or holds it. Everything but the time is
/// null when its record cannot be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Entrant {
    pub(super) at_unix_ms: Option<i64>,
    pub(super) id: Option<String>,
    pub(super) project: Option<String>,
    pub(super) command: Option<String>,
    pub(super) args: Option<String>,
    pub(super) root: Option<String>,
}

impl Entrant {
    pub(super) fn new(id: &str, at_unix_ms: Option<i64>, identity: &Identity) -> Self {
        Self {
            at_unix_ms,
            id: Some(id.to_owned()),
            project: identity.scope.project.clone(),
            command: Some(identity.command.clone()),
            args: Some(identity.args.clone()),
            root: Some(identity.scope.root.to_string_lossy().into_owned()),
        }
    }

    pub(super) fn unreadable(id: Option<String>) -> Self {
        Self {
            at_unix_ms: None,
            id,
            project: None,
            command: None,
            args: None,
            root: None,
        }
    }
}

/// One line of `brokkr lock --live`. The journal holds the first four.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum Event {
    Queued(Entrant),
    Acquired(Entrant),
    Released { at_unix_ms: i64, id: Option<String> },
    Left { at_unix_ms: i64, id: String },
    Version { version: u32 },
    Ready,
    Gap { at_unix_ms: i64 },
    BinaryReplaced { at_unix_ms: i64 },
}

pub(super) fn now_ms() -> i64 {
    let now = crate::wall_clock::unix_millis(std::time::SystemTime::now());
    i64::try_from(now).unwrap_or(i64::MAX)
}

/// The journal of one lock, pinned to its state directory.
pub(super) struct Journal {
    directory: Arc<PrivateDir>,
    name: std::ffi::OsString,
}

impl Journal {
    pub(super) fn new(layout: &LockLayout, directory: Arc<PrivateDir>) -> Self {
        let mut name = layout
            .lock_path()
            .file_name()
            .unwrap_or_default()
            .to_owned();
        name.push(".events");
        Self { directory, name }
    }

    fn path(&self) -> PathBuf {
        self.directory.fd_path().join(&self.name)
    }

    fn retired_path(&self) -> PathBuf {
        let mut name = self.name.clone();
        name.push(".old");
        self.directory.fd_path().join(name)
    }

    pub(super) fn append(&self, event: &Event) -> io::Result<()> {
        let mut line = vec![b'\n'];
        serde_json::to_writer(&mut line, event)?;
        line.push(b'\n');
        // A journal that cannot be rotated can still take the line.
        let rotated = self
            .rotate_if_full()
            .map_err(|error| told("cannot rotate it", &error));
        self.write_line(&line)
            .map_err(|error| told("`brokkr lock --live` may miss this command", &error))?;
        rotated
    }

    fn write_line(&self, line: &[u8]) -> io::Result<()> {
        for attempt in 0..APPEND_TRIES {
            if attempt > 0 {
                std::thread::sleep(APPEND_RETRY);
            }
            let mut file = open_lock(&self.path(), LockAccess::ReadAppendCreate)?;
            if try_shared(&file)? && self.is_current(&file)? {
                // One write, since another command's line can follow it.
                return if file.write(line)? == line.len() {
                    Ok(())
                } else {
                    Err(io::Error::other("only a part of the line was written"))
                };
            }
        }
        Err(io::Error::other("another command is rotating it"))
    }

    fn rotate_if_full(&self) -> io::Result<()> {
        let path = self.path();
        let file = match open_lock(&path, LockAccess::ReadOnly) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if file.metadata()?.len() < ROTATE_AT
            || !try_exclusive(&file)?
            || !self.is_current(&file)?
        {
            return Ok(());
        }
        fs::rename(path, self.retired_path())
    }

    /// Whether the journal's path names `file`.
    fn is_current(&self, file: &File) -> io::Result<bool> {
        let opened = file.metadata()?;
        match fs::symlink_metadata(self.path()) {
            Ok(named) => Ok((named.dev(), named.ino()) == (opened.dev(), opened.ino())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn told(what: &str, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{what}: {error}"))
}

/// A reader's place in the journal.
pub(super) struct Tail {
    journal: Journal,
    /// `None` until a first journal exists.
    file: Option<File>,
    read: u64,
    /// The start of a line whose end is not written yet.
    partial: Vec<u8>,
}

impl Tail {
    /// Follow `journal` from its present end, or with `whole` from its start.
    pub(super) fn new(journal: Journal, whole: bool) -> io::Result<Self> {
        let mut tail = Self {
            journal,
            file: None,
            read: 0,
            partial: Vec::new(),
        };
        if !whole && let Some(file) = tail.open_current()? {
            tail.read = file.metadata()?.len();
            tail.file = Some(file);
        }
        Ok(tail)
    }

    fn open_current(&self) -> io::Result<Option<File>> {
        match open_lock(&self.journal.path(), LockAccess::ReadOnly) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The events written since the last call, up to the ends the files have
    /// now, so a busy journal cannot keep the reader here.
    pub(super) fn drain(&mut self) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        if let Some(file) = &self.file
            && self.journal.is_current(file)?
        {
            self.read_on(&mut events)?;
            return Ok(events);
        }
        // Open the successor before asking whether the old one is still
        // linked: the answer then covers the journal that was opened.
        let next = self.open_current()?;
        let skipped = match &self.file {
            Some(file) => file.metadata()?.nlink() == 0,
            // There was none, so a retired one came and went meanwhile.
            None => self.journal.retired_path().exists(),
        };
        self.read_on(&mut events)?;
        let Some(next) = next else {
            return Ok(events);
        };
        if skipped {
            events.push(Event::Gap {
                at_unix_ms: now_ms(),
            });
        }
        self.file = Some(next);
        self.read = 0;
        self.partial.clear();
        self.read_on(&mut events)?;
        Ok(events)
    }

    fn read_on(&mut self, events: &mut Vec<Event>) -> io::Result<()> {
        let Some(mut file) = self.file.as_ref() else {
            return Ok(());
        };
        let end = file.metadata()?.len();
        if end <= self.read {
            return Ok(());
        }
        file.seek(io::SeekFrom::Start(self.read))?;
        let got = file
            .take(end.saturating_sub(self.read))
            .read_to_end(&mut self.partial)?;
        self.read = self
            .read
            .saturating_add(u64::try_from(got).unwrap_or(u64::MAX));
        let Some(last) = self.partial.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(());
        };
        let rest = self.partial.split_off(last + 1);
        // A torn line, or an event a newer brokkr added, is passed over.
        events.extend(
            self.partial
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice(line).ok()),
        );
        self.partial = rest;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn journal(name: &str) -> Journal {
        let layout = LockLayout::at(
            &crate::test_scratch::SCRATCH
                .dir("lock_journal", name)
                .join("lock"),
        );
        let directory = Arc::new(layout.directory(true).unwrap());
        Journal::new(&layout, directory)
    }

    fn reader(of: &Journal, whole: bool) -> Tail {
        let journal = Journal {
            directory: Arc::clone(&of.directory),
            name: of.name.clone(),
        };
        Tail::new(journal, whole).unwrap()
    }

    fn left(n: i64) -> Event {
        Event::Left {
            at_unix_ms: n,
            id: n.to_string(),
        }
    }

    fn fill(journal: &Journal) {
        let file = open_lock(&journal.path(), LockAccess::ReadAppendCreate).unwrap();
        file.set_len(ROTATE_AT).unwrap();
    }

    #[test]
    fn a_reader_starts_at_the_end_and_gets_each_line_once() {
        let journal = journal("tail");
        journal.append(&left(1)).unwrap();
        let mut tail = reader(&journal, false);
        assert!(tail.drain().unwrap().is_empty());
        journal.append(&left(2)).unwrap();
        journal.append(&left(3)).unwrap();
        assert_eq!(tail.drain().unwrap(), [left(2), left(3)]);
        assert!(tail.drain().unwrap().is_empty());
        assert_eq!(
            reader(&journal, true).drain().unwrap(),
            [left(1), left(2), left(3)]
        );
    }

    #[test]
    fn a_torn_or_unknown_line_costs_only_itself() {
        let journal = journal("torn");
        let mut tail = reader(&journal, true);
        journal.append(&left(1)).unwrap();
        let mut file = open_lock(&journal.path(), LockAccess::ReadAppendCreate).unwrap();
        file.write_all(b"\n{\"event\":\"later\"}\n\n{\"event\":\"le")
            .unwrap();
        assert_eq!(tail.drain().unwrap(), [left(1)]);
        journal.append(&left(2)).unwrap();
        assert_eq!(tail.drain().unwrap(), [left(2)]);
    }

    #[test]
    fn a_reader_follows_one_rotation_and_reports_a_second() {
        let journal = journal("rotate");
        journal.append(&left(1)).unwrap();
        let mut follows = reader(&journal, true);
        assert_eq!(follows.drain().unwrap(), [left(1)]);
        let mut sleeps = reader(&journal, false);

        journal.append(&left(2)).unwrap();
        fill(&journal);
        journal.append(&left(3)).unwrap();
        assert!(journal.retired_path().exists());
        assert_eq!(follows.drain().unwrap(), [left(2), left(3)]);

        fill(&journal);
        journal.append(&left(4)).unwrap();
        assert_eq!(follows.drain().unwrap(), [left(4)]);
        let seen = sleeps.drain().unwrap();
        assert!(
            matches!(&seen[..], [two, Event::Gap { .. }, four] if *two == left(2) && *four == left(4)),
            "{seen:?}"
        );
    }

    #[test]
    fn a_reader_older_than_the_first_journal_reports_a_rotation() {
        let journal = journal("first");
        let mut tail = reader(&journal, false);
        assert!(tail.drain().unwrap().is_empty());
        journal.append(&left(1)).unwrap();
        fill(&journal);
        journal.append(&left(2)).unwrap();
        let seen = tail.drain().unwrap();
        assert!(
            matches!(&seen[..], [Event::Gap { .. }, two] if *two == left(2)),
            "{seen:?}"
        );
    }

    #[test]
    fn rotation_waits_for_an_append_and_an_append_refuses_a_stopped_rotation() {
        let journal = journal("exclusion");
        journal.append(&left(1)).unwrap();
        fill(&journal);
        let other = open_lock(&journal.path(), LockAccess::ReadOnly).unwrap();
        assert!(try_shared(&other).unwrap());
        journal.append(&left(2)).unwrap();
        assert!(!journal.retired_path().exists());
        assert!(try_exclusive(&other).unwrap());
        assert!(journal.append(&left(3)).is_err());
        drop(other);
        journal.append(&left(4)).unwrap();
        assert!(journal.retired_path().exists());
    }
}
