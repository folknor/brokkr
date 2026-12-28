//! `brokkr lock --live`: one JSON line for each change of who holds the
//! global lock and who waits for it.
//!
//! The lines come from the journal the commands write (`super::journal`).
//! Once a second the follower also looks at who is alive, since a killed
//! command writes nothing. Both go through one model, which knows each
//! command by its acquisition ID, so whichever comes second says nothing.
//!
//! A look is only as good as the moment it was made. The journal is drained
//! after it, and what those lines touched is not judged by the look. The
//! starting state is the same step from an empty model with nothing printed.
//!
//! The follower creates no state and takes no exclusive flock. A shared
//! probe of a free lock can make an acquirer miss one try, so it probes the
//! lock itself only at startup and when a holder's record has died.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use brokkr_lock::{LockLayout, PrivateDir};

use super::journal::{Entrant, Event, Journal, STREAM_VERSION, Tail, now_ms};
use super::record::RecordPaths;
use crate::error::{DevError, LockError};
use crate::output::ConsoleSession;

brokkr_policy::declare! {
    pub(crate) LIVE_POLICIES in "src/lock/live.rs" {
        const POLL: Milliseconds = 250;
        "Lock event stream journal poll";
        const LOOK_EVERY: Seconds = 1;
        "Lock event stream liveness check interval";
        /// A holder publishes its record a moment after it takes the lock.
        const HOLDER_RETRIES: Count(usize) = 3;
        "Lock event stream unreadable holder retries";
        const HOLDER_RETRY_GAP: Milliseconds = 100;
        "Lock event stream unreadable holder retry interval";
    }
}

/// Print the stream until the reader goes away, which is its normal end.
pub(crate) fn follow(console: &ConsoleSession) -> Result<(), DevError> {
    match run(console) {
        Err(DevError::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        ended => ended,
    }
}

fn run(console: &ConsoleSession) -> Result<(), DevError> {
    let print = |events: Vec<Event>| -> Result<(), DevError> {
        for event in events {
            let line = serde_json::to_string(&event).map_err(io::Error::from)?;
            console.try_data_stdout(&line)?;
        }
        Ok(())
    };
    let mut binary = Binary::running();
    print(vec![Event::Version {
        version: STREAM_VERSION,
    }])?;
    let mut follower = Follower::start(super::layout()?)?;
    print(follower.model.state())?;
    print(vec![Event::Ready])?;
    let mut next_look = Instant::now() + LOOK_EVERY;
    while !reader_left(POLL)? {
        if Instant::now() < next_look {
            print(follower.drain()?.0)?;
            continue;
        }
        print(follower.step(false)?.events)?;
        if binary.as_mut().is_some_and(Binary::replaced) {
            print(vec![Event::BinaryReplaced {
                at_unix_ms: now_ms(),
            }])?;
        }
        next_look = Instant::now() + LOOK_EVERY;
    }
    Ok(())
}

/// Sleep for `timeout`, or until whoever reads stdout has gone.
fn reader_left(timeout: Duration) -> io::Result<bool> {
    // No event is asked for: a writable pipe is not news. Hangups and errors
    // are always reported.
    let mut stdout = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: 0,
        revents: 0,
    };
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: one initialized pollfd for the call's duration.
    if unsafe { libc::poll(&mut stdout, 1, millis) } < 0 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::Interrupted => Ok(false),
            _ => Err(error),
        };
    }
    Ok(stdout.revents != 0)
}

/// The journal and the records of a lock whose state directory exists.
struct Source {
    tail: Tail,
    records: RecordPaths,
    queue: PathBuf,
}

impl Source {
    fn open(layout: &LockLayout, whole: bool) -> io::Result<Option<Self>> {
        let directory = match layout.directory(false) {
            Ok(directory) => Arc::new(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            tail: Tail::new(Journal::new(layout, Arc::clone(&directory)), whole)?,
            records: RecordPaths::new(layout, Arc::clone(&directory)),
            queue: directory.fd_path().join(layout.queue_name()),
        }))
    }

    /// The queue directory, held open for as long as its path is used.
    fn queue(&self) -> io::Result<Option<PrivateDir>> {
        match PrivateDir::open(&self.queue) {
            Ok(queue) => Ok(Some(queue)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The live queue records' IDs, in queue order.
    fn tickets(&self) -> io::Result<Vec<String>> {
        let Some(queue) = self.queue()? else {
            return Ok(Vec::new());
        };
        let tokens = super::queue::live(&queue.fd_path())?;
        Ok(tokens
            .iter()
            .map(|token| token.as_str().to_owned())
            .collect())
    }

    /// The owner record is read whole only for a holder that is not `known`.
    fn holder(&self, known: Option<&str>) -> Option<Holder> {
        let id = self.records.read_owner_id()?;
        if Some(id.as_str()) == known {
            return Some(Holder::Known(id.as_str().to_owned()));
        }
        let owner = self.records.read_owner()?;
        Some(Holder::New(Entrant::new(
            owner.acq(),
            owner.acquired_ms,
            &owner.identity,
        )))
    }

    fn look(&self, layout: &LockLayout, known: Option<&str>, probe: bool) -> io::Result<Look> {
        // The queue first: an owner record is published before its waiter's
        // record goes, so a command between the two is seen as one of them.
        let tickets = self.tickets()?;
        let holder = match self.holder(known) {
            Some(holder) => holder,
            None if probe && !held(layout)? => Holder::Free,
            None => Holder::Unknown,
        };
        Ok(Look { tickets, holder })
    }

    /// The waiters `wanted` names that are still there.
    fn waiters(&self, wanted: &[String]) -> io::Result<Vec<Entrant>> {
        let Some(queue) = self.queue()? else {
            return Ok(Vec::new());
        };
        let entries = super::queue::list(&queue.fd_path())?;
        let waiter = |entry: super::queue::Entry| {
            let id = entry.token.as_str();
            wanted.iter().any(|one| one == id).then(|| {
                entry.record.map_or_else(
                    |_| Entrant::unreadable(Some(id.to_owned())),
                    |record| Entrant::new(id, Some(record.joined_ms), &record.identity),
                )
            })
        };
        Ok(entries.into_iter().filter_map(waiter).collect())
    }
}

/// One shared probe of the lock itself.
fn held(layout: &LockLayout) -> io::Result<bool> {
    let opened = layout
        .directory(false)
        .and_then(|directory| layout.lock(&directory, false));
    match opened {
        Ok(file) => {
            brokkr_lock::probe::try_shared(std::os::fd::AsFd::as_fd(&file)).map(|free| !free)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

enum Holder {
    /// Alive, and the holder the model has.
    Known(String),
    New(Entrant),
    Free,
    /// Held without a readable record, or not probed.
    Unknown,
}

/// What was alive at one moment, by acquisition ID.
struct Look {
    tickets: Vec<String>,
    holder: Holder,
}

impl Look {
    /// The holder keeps its queue record for a moment after it wins.
    fn holder_id(&self) -> Option<&str> {
        match &self.holder {
            Holder::Known(id) => Some(id),
            Holder::New(owner) => owner.id.as_deref(),
            Holder::Free | Holder::Unknown => None,
        }
    }

    fn shows(&self, id: &str) -> bool {
        self.holder_id() == Some(id) || self.tickets.iter().any(|ticket| ticket == id)
    }
}

/// What the journal lines after a look changed.
#[derive(Default)]
struct Touched {
    ids: HashSet<String>,
    holder: bool,
}

/// The holder and the waiters, as the lines printed so far say.
#[derive(Default)]
struct Model {
    /// A holder without an ID holds a lock whose record could not be read.
    holder: Option<Entrant>,
    waiting: Vec<Entrant>,
    /// Commands that are done while their records may still be seen.
    ended: HashSet<String>,
}

impl Model {
    fn state(&self) -> Vec<Event> {
        let holder = self.holder.iter().cloned().map(Event::Acquired);
        let waiting = self.waiting.iter().cloned().map(Event::Queued);
        holder.chain(waiting).collect()
    }

    fn holds(&self, id: &str) -> bool {
        self.holder
            .as_ref()
            .is_some_and(|holder| holder.id.as_deref() == Some(id))
    }

    fn waits(&self, id: &str) -> bool {
        self.waiting
            .iter()
            .any(|waiter| waiter.id.as_deref() == Some(id))
    }

    /// Take `id` out of the queue, and say whether it was in it.
    fn stop_waiting(&mut self, id: &str) -> bool {
        let before = self.waiting.len();
        self.waiting
            .retain(|waiter| waiter.id.as_deref() != Some(id));
        self.waiting.len() != before
    }

    /// Take one event in, and pass it on with what it implies unless the
    /// model has it already.
    fn apply(&mut self, event: Event, touched: &mut Touched, out: &mut Vec<Event>) {
        match event {
            Event::Queued(waiter) => {
                let Some(id) = waiter.id.clone() else { return };
                let known = self.holds(&id) || self.waits(&id) || self.ended.contains(&id);
                touched.ids.insert(id);
                if !known {
                    self.waiting.push(waiter.clone());
                    out.push(Event::Queued(waiter));
                }
            }
            Event::Acquired(holder) => {
                touched.holder = true;
                if let Some(id) = &holder.id {
                    touched.ids.insert(id.clone());
                    if self.holds(id) {
                        return;
                    }
                    self.stop_waiting(id);
                }
                // One without an ID may be this very hold.
                if let Some(id) = self.holder.take().and_then(|previous| previous.id) {
                    out.push(Event::Released {
                        at_unix_ms: holder.at_unix_ms.unwrap_or_else(now_ms),
                        id: Some(id.clone()),
                    });
                    touched.ids.insert(id.clone());
                    self.ended.insert(id);
                }
                self.holder = Some(holder.clone());
                out.push(Event::Acquired(holder));
            }
            Event::Released { at_unix_ms, id } => {
                touched.holder = true;
                let nameless = self
                    .holder
                    .as_ref()
                    .is_some_and(|holder| holder.id.is_none());
                let mut ends = nameless;
                if let Some(id) = &id {
                    ends |= self.holds(id);
                    touched.ids.insert(id.clone());
                    self.ended.insert(id.clone());
                }
                if ends {
                    self.holder = None;
                }
                let waited = id.as_deref().is_some_and(|id| self.stop_waiting(id));
                if ends || waited {
                    out.push(Event::Released { at_unix_ms, id });
                }
            }
            Event::Left { at_unix_ms, id } => {
                touched.ids.insert(id.clone());
                self.ended.insert(id.clone());
                if self.stop_waiting(&id) {
                    out.push(Event::Left { at_unix_ms, id });
                }
            }
            Event::Gap { .. } => out.push(event),
            Event::Version { .. } | Event::Ready | Event::BinaryReplaced { .. } => {}
        }
    }

    /// Bring the model to what `look` saw, except where later lines already
    /// spoke. Returns the waiters it does not know, whose records are unread.
    fn reconcile(&mut self, look: &Look, touched: &Touched, out: &mut Vec<Event>) -> Vec<String> {
        // Changes made here are not later lines.
        let mut ignored = Touched::default();
        if !touched.holder {
            match &look.holder {
                Holder::New(owner)
                    if !owner.id.as_ref().is_some_and(|id| self.ended.contains(id)) =>
                {
                    self.apply(Event::Acquired(owner.clone()), &mut ignored, out);
                }
                Holder::Free => {
                    if let Some(id) = self.holder.as_ref().map(|holder| holder.id.clone()) {
                        let at_unix_ms = now_ms();
                        self.apply(Event::Released { at_unix_ms, id }, &mut ignored, out);
                    }
                }
                Holder::New(_) | Holder::Known(_) | Holder::Unknown => {}
            }
        }
        let gone: Vec<String> = self
            .waiting
            .iter()
            .filter_map(|waiter| waiter.id.clone())
            .filter(|id| !look.shows(id) && !touched.ids.contains(id))
            .collect();
        for id in gone {
            let at_unix_ms = now_ms();
            self.apply(Event::Left { at_unix_ms, id }, &mut ignored, out);
        }
        self.ended
            .retain(|id| look.shows(id) || touched.ids.contains(id));
        let unseen = |id: &&String| {
            look.holder_id() != Some(id.as_str())
                && !touched.ids.contains(*id)
                && !self.ended.contains(*id)
                && !self.holds(id)
                && !self.waits(id)
        };
        look.tickets.iter().filter(unseen).cloned().collect()
    }
}

/// What one look and the lines after it said.
struct Step {
    events: Vec<Event>,
    /// The lock may be held by a command nothing names.
    unresolved: bool,
}

struct Follower {
    layout: LockLayout,
    source: Option<Source>,
    model: Model,
}

impl Follower {
    /// The model as it stands, with nothing printed yet.
    fn start(layout: LockLayout) -> Result<Self, DevError> {
        let source = Source::open(&layout, false).map_err(|error| unreadable(&error))?;
        let mut follower = Self {
            layout,
            source,
            model: Model::default(),
        };
        let mut unresolved = follower.step(true)?.unresolved;
        for _ in 0..HOLDER_RETRIES {
            if !unresolved {
                break;
            }
            std::thread::sleep(HOLDER_RETRY_GAP);
            unresolved = follower.step(true)?.unresolved;
        }
        if unresolved {
            follower.model.holder = Some(Entrant::unreadable(None));
        }
        follower
            .sort_waiting()
            .map_err(|error| unreadable(&error))?;
        Ok(follower)
    }

    /// Put the waiters in queue order. One that just left goes last.
    fn sort_waiting(&mut self) -> io::Result<()> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let order = source.tickets()?;
        self.model.waiting.sort_by_key(|waiter| {
            order
                .iter()
                .position(|id| Some(id) == waiter.id.as_ref())
                .unwrap_or(usize::MAX)
        });
        Ok(())
    }

    fn drain(&mut self) -> Result<(Vec<Event>, Touched), DevError> {
        if self.source.is_none() {
            // Everything in a journal that was not there before is new.
            self.source = Source::open(&self.layout, true).map_err(|error| unreadable(&error))?;
        }
        let mut events = Vec::new();
        let mut touched = Touched::default();
        if let Some(source) = &mut self.source {
            for event in source.tail.drain().map_err(|error| unreadable(&error))? {
                self.model.apply(event, &mut touched, &mut events);
            }
        }
        Ok((events, touched))
    }

    /// Look, drain the journal, and settle the two. While starting, a look
    /// that fails is an error. Later it says nothing.
    fn step(&mut self, starting: bool) -> Result<Step, DevError> {
        let holder = self.model.holder.as_ref();
        let probe = starting || holder.is_some();
        let known = holder.and_then(|holder| holder.id.as_deref());
        let look = match &self.source {
            None => None,
            Some(source) => match source.look(&self.layout, known, probe) {
                Err(error) if starting => return Err(unreadable(&error)),
                look => look.ok(),
            },
        };
        let (mut events, touched) = self.drain()?;
        let mut unresolved = false;
        if let Some(look) = look {
            unresolved = self.model.holder.is_none()
                && !touched.holder
                && matches!(look.holder, Holder::Unknown);
            let unseen = self.model.reconcile(&look, &touched, &mut events);
            if !unseen.is_empty()
                && let Some(source) = &self.source
            {
                let waiters = match source.waiters(&unseen) {
                    Err(error) if starting => return Err(unreadable(&error)),
                    waiters => waiters.unwrap_or_default(),
                };
                for waiter in waiters {
                    let mut ignored = Touched::default();
                    self.model
                        .apply(Event::Queued(waiter), &mut ignored, &mut events);
                }
            }
        }
        Ok(Step { events, unresolved })
    }
}

fn unreadable(error: &io::Error) -> DevError {
    DevError::Lock(LockError::from(format!(
        "cannot follow the brokkr lock: {error}"
    )))
}

/// The file this brokkr was started from, watched for a replacement.
struct Binary {
    path: PathBuf,
    /// The file last known there: the running one, then each announced one.
    known: (u64, u64),
    seen: Option<(u64, u64)>,
}

impl Binary {
    fn running() -> Option<Self> {
        let running = Path::new(brokkr_build_stamp::RUNNING_EXE);
        let known = file_id(running)?;
        let path = fs::read_link(running).ok()?;
        // Procfs marks a file that lost its name before this look.
        let path = match path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
            Some(named) if !path.exists() => named.into(),
            _ => path,
        };
        Some(Self {
            path,
            known,
            seen: None,
        })
    }

    /// Whether a new file has now been there for two checks in a row: an
    /// install writes the file twice.
    fn replaced(&mut self) -> bool {
        let now = file_id(&self.path).filter(|id| *id != self.known);
        let settled = now.is_some() && now == self.seen;
        self.seen = now;
        if let Some(id) = now.filter(|_| settled) {
            self.known = id;
            self.seen = None;
        }
        settled
    }
}

fn file_id(path: &Path) -> Option<(u64, u64)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::lockfile::schema::{Identity, Scope};

    const A: &str = "0000000000000000000000000000000a";
    const B: &str = "0000000000000000000000000000000b";
    const C: &str = "0000000000000000000000000000000c";

    fn entrant(id: &str) -> Entrant {
        Entrant::new(id, Some(1), &identity())
    }

    fn identity() -> Identity {
        Identity {
            scope: Scope::new(Some("p"), Path::new("/p")),
            ..Identity::default()
        }
    }

    fn queued(id: &str) -> Event {
        Event::Queued(entrant(id))
    }

    fn acquired(id: &str) -> Event {
        Event::Acquired(entrant(id))
    }

    fn released(id: &str) -> Event {
        Event::Released {
            at_unix_ms: 1,
            id: Some(id.into()),
        }
    }

    fn left(id: &str) -> Event {
        Event::Left {
            at_unix_ms: 1,
            id: id.into(),
        }
    }

    fn live(id: &str) -> Holder {
        Holder::New(entrant(id))
    }

    fn look(holder: Holder, tickets: &[&str]) -> Look {
        Look {
            tickets: tickets.iter().map(|id| (*id).to_owned()).collect(),
            holder,
        }
    }

    /// Event names with the last digit of their IDs.
    fn brief(events: &[Event]) -> Vec<String> {
        let line = |event: &Event| {
            let json = serde_json::to_value(event).unwrap();
            let id = json["id"].as_str().map_or("-", |id| &id[31..]);
            format!("{} {id}", json["event"].as_str().unwrap())
        };
        events.iter().map(line).collect()
    }

    impl Model {
        fn take(&mut self, events: &[Event]) -> (Vec<String>, Touched) {
            let (mut touched, mut out) = (Touched::default(), Vec::new());
            for event in events {
                self.apply(event.clone(), &mut touched, &mut out);
            }
            (brief(&out), touched)
        }

        /// One step whose journal drain brought `lines`.
        fn settle(&mut self, look: &Look, lines: &[Event]) -> Vec<String> {
            let (mut said, touched) = self.take(lines);
            let mut out = Vec::new();
            for id in self.reconcile(look, &touched, &mut out) {
                self.apply(queued(&id), &mut Touched::default(), &mut out);
            }
            said.extend(brief(&out));
            said
        }
    }

    #[test]
    fn lines_already_known_are_not_repeated() {
        let mut model = Model::default();
        let lines = [queued(A), acquired(A), queued(B), released(A), left(B)];
        assert_eq!(
            model.take(&lines).0,
            ["queued a", "acquired a", "queued b", "released a", "left b"]
        );
        assert!(model.take(&[released(A), left(B), queued(B)]).0.is_empty());
        assert!(model.state().is_empty());
    }

    #[test]
    fn a_new_holder_ends_the_one_that_was_killed() {
        let mut model = Model::default();
        model.take(&[acquired(A), queued(B)]);
        assert_eq!(model.take(&[acquired(B)]).0, ["released a", "acquired b"]);
        assert_eq!(brief(&model.state()), ["acquired b"]);
    }

    #[test]
    fn a_look_reports_the_commands_that_wrote_nothing() {
        let mut model = Model::default();
        model.take(&[acquired(A), queued(B)]);
        // The lock may still be held, by a helper of the dead holder.
        assert!(model.settle(&look(Holder::Unknown, &[B]), &[]).is_empty());
        assert_eq!(
            model.settle(&look(Holder::Free, &[]), &[]),
            ["released a", "left b"]
        );
        assert_eq!(
            model.settle(&look(live(C), &[A]), &[]),
            ["acquired c", "queued a"]
        );
    }

    #[test]
    fn a_look_does_not_undo_what_the_journal_said() {
        let mut model = Model::default();
        model.take(&[acquired(A), queued(B)]);
        // The records outlive the lines by a moment.
        let old = look(live(A), &[A, B]);
        assert_eq!(
            model.settle(&old, &[released(A), left(B)]),
            ["released a", "left b"]
        );
        assert!(model.settle(&old, &[]).is_empty());
        assert!(model.settle(&look(Holder::Unknown, &[]), &[]).is_empty());
        assert!(model.ended.is_empty());
        assert!(model.state().is_empty());
    }

    #[test]
    fn a_dead_holder_seen_with_its_queue_record_never_waits() {
        let mut model = Model::default();
        model.settle(&look(live(A), &[A]), &[queued(B), acquired(B)]);
        assert_eq!(brief(&model.state()), ["acquired b"]);
    }

    #[test]
    fn the_starting_state_is_the_end_of_what_happened_meanwhile() {
        let mut model = Model::default();
        let meanwhile = [
            queued(A),
            acquired(A),
            released(A),
            queued(B),
            acquired(B),
            queued(C),
        ];
        model.settle(&look(live(B), &[]), &meanwhile);
        assert_eq!(brief(&model.state()), ["acquired b", "queued c"]);
    }

    #[test]
    fn a_holder_without_a_record_is_named_or_ended_by_the_next_line() {
        let nameless = || {
            let mut model = Model::default();
            model.take(&[queued(A)]);
            model.holder = Some(Entrant::unreadable(None));
            model
        };
        let mut named = nameless();
        assert_eq!(named.settle(&look(live(A), &[A]), &[]), ["acquired a"]);
        assert_eq!(brief(&named.state()), ["acquired a"]);
        let mut ended = nameless();
        assert_eq!(ended.take(&[released(A)]).0, ["released a"]);
        assert!(ended.state().is_empty());
        assert_eq!(
            nameless().settle(&look(Holder::Free, &[A]), &[]),
            ["released -"]
        );
    }

    #[test]
    fn a_replaced_binary_is_reported_once_it_stays() {
        let dir = crate::test_scratch::SCRATCH.dir("lock_live", "binary");
        let path = dir.join("brokkr");
        let install = |name: &str| {
            fs::write(dir.join(name), name).unwrap();
            fs::rename(dir.join(name), &path).unwrap();
        };
        install("first");
        // Keep every inode in use, so none is given out twice.
        let _first = fs::File::open(&path).unwrap();
        let mut binary = Binary {
            path: path.clone(),
            known: file_id(&path).unwrap(),
            seen: None,
        };
        assert!(!binary.replaced());
        install("second");
        let _second = fs::File::open(&path).unwrap();
        assert!(!binary.replaced());
        install("third");
        assert!(!binary.replaced());
        assert!(binary.replaced());
        assert!(!binary.replaced());
    }
}
