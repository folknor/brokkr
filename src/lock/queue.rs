//! The lock queue: one record per brokkr waiting for the global lock, so
//! `brokkr kill` can find and cancel a queued command and `brokkr lock` can
//! list the queue.
//!
//! A waiter prepares a flocked record before publishing its token and
//! sequence together in the order file. That atomic replacement is arrival.
//! The token is the ID of one acquisition. A restart releases that
//! acquisition and joins with a new ID. Its retired record stays cancellable
//! until the new join commits, with no place or share in another run.
//! The record's flock proves liveness across PID namespaces. Its name stays
//! stable through forfeiture and rejoin, so cancellation can always rename
//! it to `TOKEN.cancel`. Claim unlinks the same name once the holder can
//! answer a stop. A cancel and a claim cannot both win.
//!
//! Admission reads the bounded order and checks waiters outside the mutex.
//! It then takes `admit.lock` without waiting, checks the order inode, tries
//! the global flock and commits one replacement retiring the passed places.
//! A waiter whose heartbeat stops changing for a second can be passed. Each
//! observer measures this interval on its own monotonic clock, so clock
//! offsets across time namespaces and wall-clock changes cannot affect it.
//! A missed or failed flock try retires no place.
//!
//! A first waiter (`super::queue_first`) goes ahead of the ordinary ones, and
//! each kind keeps its own arrival order. First come, first served among the
//! first ones too: any command can be one, and a newcomer that passed them
//! could keep an earlier one waiting without bound. Ordinary waiters have no
//! such bound against a steady supply of first ones, which is what going
//! first means.
//!
//! A waiter can be enlisted in the run of an identical command (`super::share`).
//! It keeps its record and its place, and takes a result with the same claim.
//!
//! The mutex covers a fixed number of filesystem operations, which can
//! still stall in the kernel or while their caller is stopped. Cancellation
//! uses only the record name and does not need the mutex. A coordinator
//! with its own lifetime would add a service dependency to every hold.

use crate::output::ConsoleSession;
use brokkr_lock::PrivateDir;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::pending_lock::{
    self, LockAccess, PENDING_EXT, PublishError, open_lock, try_exclusive, try_shared,
};

use super::schema::{Fields, Identity, write_version};
use super::share::OUT_EXT;
use brokkr_lock::{AcqId, RunToken};

/// A published waiter.
const QUEUED_EXT: &str = "queued";
/// A waiter whose cancel committed and that has not yet let go of its record.
const CANCEL_EXT: &str = "cancel";

const ORDER: &str = "order";
/// Ends the order line of a first place. An ordinary line has no third word.
const FIRST_MARK: &str = "first";
const MAX_TICKETS: usize = 1024;
const MAX_SWEEP_ENTRIES: usize = 4096;
const MAX_ORDER_BYTES: u64 = 64 * 1024;
// A retired record kept only for cancellation must never solicit a run
// on behalf of a process that is about to change its sharing key.
const RESTARTING: [u8; 8] = u64::MAX.to_le_bytes();
const HEARTBEAT_BYTES: usize = std::mem::size_of::<u64>();
/// The admission mutex, under the queue directory. Never unlinked.
const ADMIT_LOCK: &str = "admit.lock";

brokkr_policy::declare! {
    pub(crate) QUEUE_POLICIES in "src/lock/queue.rs" {
        /// How long a waiter's heartbeat may go unrefreshed before a waiter behind it
        /// may take the lock past it. Waiters refresh it every poll round.
        pub(super) const HEARTBEAT_GRACE: Seconds = 1;
        "Lock queue heartbeat grace";
        /// Join attempts before a waiter gives up and refuses.
        const JOIN_ATTEMPTS: Count(usize) = 3;
        "Lock queue join attempts";
        /// Linux argv plus environment can reach 6 MiB, and quoting/escaping can
        /// expand argv up to fourfold. Leave room for paths and configured scope too.
        /// An oversized record is unreadable but its flock still identifies a waiter.
        /// Publishers write complete records for sibling queue readers.
        const MAX_RECORD_BYTES: Bytes(u64) = 32 * 1024 * 1024;
        "Lock waiter record byte cap";
        const CANCEL_POLL: Milliseconds = 50;
        "Waiter cancellation confirmation poll";
    }
}

const JOINED_MS: &str = "joined_ms";

/// The common invocation identity, and when it began to wait in Unix
/// milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaiterRecord {
    pub identity: Identity,
    pub joined_ms: i64,
    /// What it can share a run by. A command that can't has none.
    pub share: Option<super::share::Share>,
}

impl WaiterRecord {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        write_version(&mut bytes)?;
        self.identity.write_process(&mut bytes)?;
        writeln!(bytes, "{JOINED_MS}={}", self.joined_ms)?;
        if let Some(share) = &self.share {
            share.write(&mut bytes)?;
        }
        self.identity.write_invocation(&mut bytes)?;
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let fields = Fields::new(std::str::from_utf8(bytes).ok()?)?;
        let identity = Identity::read(&fields)?;
        identity.process?;
        Some(Self {
            identity,
            joined_ms: fields.raw(JOINED_MS)?.parse().ok()?,
            share: super::share::Share::read(&fields),
        })
    }
}

fn entry_path(dir: &Path, token: &RunToken, ext: &str) -> PathBuf {
    dir.join(format!("{}.{ext}", token.as_str()))
}

/// Owns the waiter record until admission is claimed or the wait ends.
pub(crate) struct Ticket {
    dir: PathBuf,
    directory: PrivateDir,
    console: ConsoleSession,
    token: RunToken,
    file: File,
    /// Joins and rejoins as a first place, never ahead of the holder.
    first: bool,
    pulse: u64,
    observations: Observations,
}

impl Ticket {
    pub(super) fn retire_for_restart(&self) -> io::Result<()> {
        self.file.write_all_at(&RESTARTING, 0)
    }

    /// Admission retired the place. Keep only its cancellation endpoint
    /// live until a fresh join is visible, including across exec.
    pub(crate) fn cancellation(&self) -> io::Result<(OwnedFd, &str)> {
        let fd = brokkr_exec_fd::duplicate_for_child(self.file.as_fd())?;
        brokkr_exec_fd::clear_close_on_exec(fd.as_raw_fd())?;
        Ok((fd, self.token.as_str()))
    }

    pub(crate) fn retired(console: &ConsoleSession, fd: RawFd, token: RunToken) -> Option<Self> {
        if fd < 10 {
            return None;
        }
        let directory = super::queue_dir().ok()??;
        let dir = directory.fd_path();
        let meta = fs::metadata(format!("/proc/self/fd/{fd}")).ok()?;
        // A concurrent kill can rename queued to cancel, never back.
        if ![QUEUED_EXT, CANCEL_EXT].iter().any(|ext| {
            fs::symlink_metadata(entry_path(&dir, &token, ext))
                .is_ok_and(|m| m.is_file() && m.dev() == meta.dev() && m.ino() == meta.ino())
        }) {
            return None;
        }
        // SAFETY: before any threads or children, the descriptor must
        // have survived exec and still name the advertised record.
        unsafe {
            if libc::fcntl(fd, libc::F_GETFD) != 0
                || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) != 0
            {
                return None;
            }
            Some(Self {
                dir,
                directory,
                console: console.clone(),
                token,
                file: File::from_raw_fd(fd),
                first: false,
                pulse: 0,
                observations: Observations::default(),
            })
        }
    }

    pub(super) fn join(
        console: &ConsoleSession,
        dir: &Path,
        id: &AcqId,
        record: &WaiterRecord,
        first: bool,
    ) -> io::Result<Self> {
        let token = RunToken::from(id);
        let directory = PrivateDir::create(dir)?;
        let dir = directory.fd_path();
        if let Err(error) = sweep(&dir) {
            console.warn(&format!("cannot sweep lock queue records: {error}"));
        }
        let bytes = record.encode()?;
        for _ in 0..JOIN_ATTEMPTS {
            match Self::prepare(&dir, &token, &bytes) {
                Ok(file) => {
                    let ticket = Self {
                        dir,
                        directory,
                        console: console.clone(),
                        token,
                        file,
                        first,
                        pulse: 0,
                        observations: Observations::default(),
                    };
                    loop {
                        let mut order = Order::load(&ticket.dir)?;
                        order.prune(&ticket.dir);
                        order.enter(&ticket.token, first)?;
                        if order.commit(&ticket.dir, ticket.open_mutex()?, &mut || Ok(true))?
                            == Commit::Taken
                        {
                            return Ok(ticket);
                        }
                        if crate::shutdown::should_unwind() {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "stopped while joining the lock queue",
                            ));
                        }
                        std::thread::sleep(super::hold_protocol::LOCK_POLL);
                    }
                }
                Err(PublishError::Raced(_)) => {}
                Err(PublishError::Failed(e)) => return Err(e),
            }
        }
        Err(io::Error::other(format!(
            "a sweep took the record on each of {JOIN_ATTEMPTS} attempts"
        )))
    }

    fn prepare(dir: &Path, token: &RunToken, bytes: &[u8]) -> Result<File, PublishError> {
        // A fresh stage each time: a sweep may still own the last one's name.
        let stage = mint_token().map_err(PublishError::Failed)?;
        pending_lock::publish_with(
            &entry_path(dir, &stage, PENDING_EXT),
            &entry_path(dir, token, QUEUED_EXT),
            |file| {
                file.write_all(&0u64.to_le_bytes())?;
                file.write_all(bytes)
            },
            |from, to| fs::rename(from, to),
        )
    }

    fn open_mutex(&self) -> io::Result<File> {
        self.directory.file(ADMIT_LOCK.as_ref(), true)
    }

    pub(super) fn cancelled(&self) -> io::Result<bool> {
        present(&entry_path(&self.dir, &self.token, QUEUED_EXT)).map(|present| !present)
    }

    /// Where a result of an identical command's run reaches this waiter.
    pub(super) fn inbox(&self, share: super::share::Share) -> super::share::Inbox {
        super::share::Inbox::new(&self.dir, &self.token, share)
    }

    /// The queue directory, for as long as this ticket lives.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn claim(&self) -> io::Result<bool> {
        match fs::remove_file(entry_path(&self.dir, &self.token, QUEUED_EXT)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(super) fn heartbeat(&mut self) -> io::Result<()> {
        self.pulse = self
            .pulse
            .checked_add(1)
            .ok_or_else(|| io::Error::other("queue heartbeat counter exhausted"))?;
        self.file.write_all_at(&self.pulse.to_le_bytes(), 0)
    }

    pub(super) fn admit(
        &mut self,
        try_lock: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let mut order = Order::load(&self.dir)?;
        let mine = order
            .tickets
            .iter()
            .enumerate()
            .find(|(_, ticket)| ticket.token == self.token)
            .map(|(at, ticket)| (at, ticket.seq));
        let Some((at, mine)) = mine.filter(|(_, seq)| *seq > order.retired) else {
            if !self.cancelled()? {
                order.prune(&self.dir);
                order.enter(&self.token, self.first)?;
                order.commit(&self.dir, self.open_mutex()?, &mut || Ok(true))?;
            }
            return Ok(false);
        };
        let tested = Instant::now();
        if order.has_predecessor(&self.dir, at, &mut self.observations)? {
            return Ok(false);
        }
        order.retired = mine;
        let mut try_if_current = || {
            if tested.elapsed() >= super::hold_protocol::LOCK_POLL {
                return Ok(false);
            }
            try_lock()
        };
        Ok(order.commit(&self.dir, self.open_mutex()?, &mut try_if_current)? == Commit::Taken)
    }
}

#[cfg(test)]
pub(super) fn admit_nonblocking(
    dir: &Path,
    try_lock: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<Option<bool>> {
    let directory = PrivateDir::create(dir)?;
    let dir = directory.fd_path();
    let mut order = Order::load(&dir)?;
    let mut observations = Observations::default();
    if order.has_predecessor(&dir, order.entry_index(false), &mut observations)? {
        return Ok(None);
    }
    order.retired = order.last;
    let mutex = directory.file(ADMIT_LOCK.as_ref(), true)?;
    Ok(match order.commit(&dir, mutex, try_lock)? {
        Commit::Taken => Some(true),
        Commit::Busy => Some(false),
        Commit::Retry => None,
    })
}

fn mint_token() -> io::Result<RunToken> {
    RunToken::mint().ok_or_else(|| io::Error::other("no entropy for a queue token"))
}

struct Place {
    seq: u64,
    token: RunToken,
    first: bool,
}

impl Place {
    fn parse(line: &str) -> Option<Self> {
        let (seq, rest) = line.split_once(' ')?;
        let (token, first) = match rest.split_once(' ') {
            Some((token, FIRST_MARK)) => (token, true),
            Some(_) => return None,
            None => (rest, false),
        };
        Some(Self {
            seq: seq.parse().ok()?,
            token: RunToken::parse(token)?,
            first,
        })
    }

    fn write(&self, mut out: impl io::Write) -> io::Result<()> {
        write!(out, "{} {}", self.seq, self.token.as_str())?;
        if self.first {
            write!(out, " {FIRST_MARK}")?;
        }
        writeln!(out)
    }
}

#[derive(Default)]
struct Order {
    /// The open file pins the snapshot's inode through the commit comparison.
    source: Option<(File, (u64, u64))>,
    last: u64,
    retired: u64,
    tickets: Vec<Place>,
}

#[derive(PartialEq, Eq)]
enum Commit {
    Taken,
    Busy,
    Retry,
}

impl Order {
    fn load(dir: &Path) -> io::Result<Self> {
        let file = match open_lock(&dir.join(ORDER), LockAccess::ReadOnly) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        let mut text = String::new();
        (&file)
            .take(MAX_ORDER_BYTES + 1)
            .read_to_string(&mut text)?;
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid lock queue order");
        if text.len() as u64 > MAX_ORDER_BYTES || !text.ends_with('\n') {
            return Err(invalid());
        }
        let mut lines = text.lines();
        let (last, retired) = lines
            .next()
            .and_then(|line| line.split_once(' '))
            .and_then(|(last, retired)| Some((last.parse().ok()?, retired.parse().ok()?)))
            .filter(|(last, retired)| retired <= last)
            .ok_or_else(invalid)?;
        let mut tickets: Vec<Place> = Vec::new();
        let mut seen = HashSet::new();
        for line in lines {
            let place = Place::parse(line)
                .filter(|place| {
                    place.seq > tickets.last().map_or(0, |ticket| ticket.seq) && place.seq <= last
                })
                .ok_or_else(invalid)?;
            if tickets.len() == MAX_TICKETS || !seen.insert(place.token.clone()) {
                return Err(invalid());
            }
            tickets.push(place);
        }
        Ok(Self {
            source: Some((file, (meta.dev(), meta.ino()))),
            last,
            retired,
            tickets,
        })
    }

    /// Where a place entered now goes: last, or with `first` behind the first
    /// places not yet retired and ahead of the ordinary ones. An order that
    /// somehow mixes the two still answers. Refusing it would stop every
    /// waiter over which of them goes sooner.
    fn entry_index(&self, first: bool) -> usize {
        if !first {
            return self.tickets.len();
        }
        self.tickets
            .iter()
            .rposition(|ticket| ticket.seq <= self.retired || ticket.first)
            .map_or(0, |at| at + 1)
    }

    /// Give `token` a place at [`Order::entry_index`]. The places it moves
    /// back keep their relative order under sequences never used before, and
    /// each waiter finds its own again by token.
    fn enter(&mut self, token: &RunToken, first: bool) -> io::Result<()> {
        self.tickets.retain(|ticket| &ticket.token != token);
        if self.tickets.len() >= MAX_TICKETS {
            return Err(io::Error::other("the lock queue is full"));
        }
        let at = self.entry_index(first);
        let entering = Place {
            seq: 0,
            token: token.clone(),
            first,
        };
        self.tickets.insert(at, entering);
        for ticket in self.tickets.iter_mut().skip(at) {
            self.last = self
                .last
                .checked_add(1)
                .ok_or_else(|| io::Error::other("the queue ticket sequence is exhausted"))?;
            ticket.seq = self.last;
        }
        Ok(())
    }

    /// Every place in admission order, the retired ones last: a record there
    /// is live until its waiter claims it.
    fn listed(&self) -> impl Iterator<Item = &Place> {
        let waiting = |ticket: &&Place| ticket.seq > self.retired;
        let retired = |ticket: &&Place| ticket.seq <= self.retired;
        (self.tickets.iter().filter(waiting)).chain(self.tickets.iter().filter(retired))
    }

    fn prune(&mut self, dir: &Path) {
        // Cancellation never takes the order mutex. Keep its bounded
        // entry until a later transaction observes that the record is gone.
        // An unreadable record still belongs in the listing.
        self.tickets
            .retain(|ticket| !matches!(live_record(dir, &ticket.token), Ok(None)));
    }

    /// Whether a live waiter is ahead of the place at index `at`.
    fn has_predecessor(
        &self,
        dir: &Path,
        at: usize,
        observations: &mut Observations,
    ) -> io::Result<bool> {
        let predecessors = || {
            self.tickets
                .iter()
                .take(at)
                .filter(|ticket| ticket.seq > self.retired)
        };
        let tokens: HashSet<&RunToken> = predecessors().map(|ticket| &ticket.token).collect();
        observations.0.retain(|token, _| tokens.contains(token));
        for ticket in predecessors() {
            let Some(file) = live_file(&entry_path(dir, &ticket.token, QUEUED_EXT))? else {
                continue;
            };
            let mut pulse = [0; HEARTBEAT_BYTES];
            file.read_exact_at(&mut pulse, 0)?;
            if observations.fresh(&ticket.token, u64::from_le_bytes(pulse), Instant::now()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn commit(
        &self,
        dir: &Path,
        mutex: File,
        try_lock: &mut dyn FnMut() -> io::Result<bool>,
    ) -> io::Result<Commit> {
        let stage = entry_path(dir, &mint_token()?, PENDING_EXT);
        let path = dir.join(ORDER);
        let expected = self.source.as_ref().map(|(_, id)| *id);
        let mut outcome = Commit::Retry;
        let mut entered = false;
        let rejected = || io::Error::from(io::ErrorKind::WouldBlock);
        let result = pending_lock::publish_with(
            &stage,
            &path,
            |file| {
                writeln!(file, "{} {}", self.last, self.retired)?;
                for ticket in &self.tickets {
                    ticket.write(&*file)?;
                }
                Ok(())
            },
            |from, to| {
                let mutex = mutex;
                if !try_exclusive(&mutex)? || order_id(to)? != expected {
                    return Err(rejected());
                }
                // Only constant-size work under this descriptor's flock.
                if !try_lock()? {
                    outcome = Commit::Busy;
                    return Err(rejected());
                }
                entered = true;
                fs::rename(from, to)?;
                outcome = Commit::Taken;
                Ok(())
            },
        );
        match result {
            Ok(_) => Ok(outcome),
            Err(PublishError::Raced(_)) if !entered => Ok(Commit::Retry),
            Err(PublishError::Failed(error))
                if !entered
                    && error.kind() == io::ErrorKind::WouldBlock
                    && error.get_ref().is_none()
                    && error.raw_os_error().is_none() =>
            {
                Ok(outcome)
            }
            Err(PublishError::Failed(error) | PublishError::Raced(error)) => Err(error),
        }
    }
}

fn order_id(path: &Path) -> io::Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Err(io::Error::other("lock queue order is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Keyed by token, so a waiter's quiet interval survives a change of sequence.
#[derive(Default)]
struct Observations(HashMap<RunToken, (u64, Instant)>);

impl Observations {
    fn fresh(&mut self, token: &RunToken, pulse: u64, now: Instant) -> bool {
        let sample = self.0.entry(token.clone()).or_insert((pulse, now));
        if sample.0 != pulse {
            *sample = (pulse, now);
        }
        now.duration_since(sample.1) < HEARTBEAT_GRACE
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        for ext in [QUEUED_EXT, CANCEL_EXT, OUT_EXT] {
            if let Err(error) = remove_if_present(&entry_path(&self.dir, &self.token, ext)) {
                self.console
                    .warn(&format!("cannot remove lock queue record: {error}"));
            }
        }
    }
}

fn live_file(path: &Path) -> io::Result<Option<File>> {
    match open_lock(path, LockAccess::ReadOnly) {
        Ok(file) => Ok((!try_shared(&file)?).then_some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn live_record(dir: &Path, token: &RunToken) -> io::Result<Option<(File, Standing)>> {
    if let Some(file) = live_file(&entry_path(dir, token, QUEUED_EXT))? {
        return Ok(Some((file, Standing::Waiting)));
    }
    Ok(live_file(&entry_path(dir, token, CANCEL_EXT))?.map(|file| (file, Standing::Cancelling)))
}

fn sweep(dir: &Path) -> io::Result<()> {
    let mut result = Ok(());
    for entry in fs::read_dir(dir)?.take(MAX_SWEEP_ENTRIES) {
        let entry = entry?;
        let name = entry.file_name();
        let Some((stem, ext)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        if RunToken::parse(stem).is_none() {
            // Empty ticket files from the former index are reclaimable.
            if ext == "ticket"
                && let Some((seq, token)) = stem.split_once('-')
                && seq.parse::<u64>().is_ok()
                && RunToken::parse(token).is_some()
            {
                result = result.and(remove_if_present(&entry.path()));
            }
            continue;
        }
        let path = entry.path();
        let swept = match ext {
            QUEUED_EXT | CANCEL_EXT | PENDING_EXT => sweep_record(&path, ext == PENDING_EXT),
            OUT_EXT => sweep_out(dir, stem, &path),
            _ => Ok(()),
        };
        result = result.and(swept);
    }
    result
}

/// A transcript link goes with its waiter. A record only ever moves from
/// queued to cancelled, the order [`live_record`] looks in, so a live waiter is
/// never missed.
fn sweep_out(dir: &Path, stem: &str, path: &Path) -> io::Result<()> {
    match RunToken::parse(stem) {
        Some(token) if live_record(dir, &token)?.is_none() => remove_if_present(path),
        _ => Ok(()),
    }
}

/// Hold this probe through the inode check and unlink.
fn probe_abandoned(file: &File, pending: bool) -> io::Result<bool> {
    // Only pending files can still acquire a publisher. On published
    // records an exclusive probe would look like a waiter to live_file.
    if pending {
        try_exclusive(file)
    } else {
        try_shared(file)
    }
}

fn sweep_record(path: &Path, pending: bool) -> io::Result<()> {
    let file = match open_lock(path, LockAccess::ReadOnly) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if pending && !pending_lock::pending_aged(&meta, SystemTime::now)? {
        return Ok(());
    }
    if probe_abandoned(&file, pending)? && order_id(path)? == Some((meta.dev(), meta.ino())) {
        remove_if_present(path)?;
    }
    Ok(())
}

pub(super) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Where a live entry stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Waiting for the lock.
    Waiting,
    /// Its cancel committed; the waiter has not let go of its record yet.
    Cancelling,
}

/// One live entry of the queue.
#[derive(Debug)]
pub struct Entry {
    pub token: RunToken,
    pub standing: Standing,
    /// An identical command is running for it.
    pub shares: bool,
    /// The record, or why it could not be read. A live entry whose record
    /// cannot be read is still a waiter; it cannot be placed in any scope.
    pub record: Result<WaiterRecord, String>,
}

/// Whether a live waiter would be ahead of a command that joined now, with
/// `first` as it would join, by the rules admission uses. One look: it creates
/// nothing, joins nothing and does not wait out a heartbeat, so a waiter that
/// has stopped still counts.
pub(super) fn would_follow(dir: &Path, first: bool) -> io::Result<bool> {
    let order = Order::load(dir)?;
    order.has_predecessor(dir, order.entry_index(first), &mut Observations::default())
}

/// The live entries in [`list`]'s order, without reading their records. One
/// that cannot be inspected counts as live.
pub(super) fn live(dir: &Path) -> io::Result<Vec<RunToken>> {
    let order = Order::load(dir)?;
    let live = |ticket: &&Place| !matches!(live_record(dir, &ticket.token), Ok(None));
    let tokens = order
        .listed()
        .filter(live)
        .map(|ticket| ticket.token.clone());
    Ok(tokens.collect())
}

/// Read the committed order, then the live records it references.
pub fn list(dir: &Path) -> io::Result<Vec<Entry>> {
    let order = Order::load(dir)?;
    let mut out = Vec::new();
    let mut bytes_left = MAX_RECORD_BYTES * 2;
    for ticket in order.listed() {
        let (standing, record) = match live_record(dir, &ticket.token) {
            Ok(Some((file, standing))) => (
                standing,
                read_record(file, &mut bytes_left)
                    .map_err(|e| format!("cannot read its record: {e}"))
                    .and_then(|(pulse, bytes)| {
                        let mut record = WaiterRecord::decode(&bytes)
                            .ok_or_else(|| "its record does not decode".to_owned())?;
                        if pulse == RESTARTING {
                            record.share = None;
                        }
                        Ok(record)
                    }),
            ),
            Ok(None) => continue,
            Err(e) => (
                Standing::Waiting,
                Err(format!("cannot inspect its record: {e}")),
            ),
        };
        out.push(Entry {
            token: ticket.token.clone(),
            standing,
            shares: standing == Standing::Waiting && super::share::enlisted(dir, &ticket.token),
            record,
        });
    }
    Ok(out)
}

fn read_record(
    mut file: File,
    bytes_left: &mut u64,
) -> io::Result<([u8; HEARTBEAT_BYTES], Vec<u8>)> {
    let size = file
        .metadata()?
        .len()
        .saturating_sub(HEARTBEAT_BYTES as u64);
    let limit = (*bytes_left).min(MAX_RECORD_BYTES);
    let oversized = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "waiter record exceeds the remaining queue read budget",
        )
    };
    if size > limit {
        return Err(oversized());
    }
    let mut pulse = [0; HEARTBEAT_BYTES];
    file.read_exact(&mut pulse)?;
    let mut bytes = Vec::new();
    let result = file.take(limit + 1).read_to_end(&mut bytes);
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    *bytes_left = bytes_left.saturating_sub(read);
    result?;
    if read > limit {
        return Err(oversized());
    }
    Ok((pulse, bytes))
}

/// Whether `path` exists; only "no such file" is absence.
fn present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `token` waits, by its name alone.
pub(super) fn waits(dir: &Path, token: &RunToken) -> io::Result<bool> {
    present(&entry_path(dir, token, QUEUED_EXT))
}

/// What a cancel request found.
pub enum Cancel {
    /// The cancel committed: the waiter can no longer take the lock. The
    /// handle confirms it let go ([`confirm`]).
    Committed(Committed),
    /// Another kill had already committed its cancel.
    AlreadyCancelled,
    /// It left the queue first: it took the lock, or exited.
    Left,
}

/// A committed cancel, holding the cancelled record open so its waiter's
/// flock can be watched.
pub struct Committed {
    file: File,
}

/// Cancel the waiter `token` under `dir` (see the module doc).
pub fn cancel(dir: &Path, token: &RunToken) -> io::Result<Cancel> {
    let queued = entry_path(dir, token, QUEUED_EXT);
    let cancelled = entry_path(dir, token, CANCEL_EXT);
    let gone = || {
        Ok(if present(&cancelled)? {
            Cancel::AlreadyCancelled
        } else {
            Cancel::Left
        })
    };
    let file = match open_lock(&queued, LockAccess::ReadOnly) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return gone(),
        Err(e) => return Err(e),
    };
    match std::fs::rename(&queued, &cancelled) {
        Ok(()) => Ok(Cancel::Committed(Committed { file })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => gone(),
        Err(e) => Err(e),
    }
}

/// Wait up to `budget`, shared by all, for each cancelled waiter to let go of
/// its record: `Ok(true)` where it did, `Ok(false)` where it still holds it,
/// and the error where its flock could not be probed. A cancel stays
/// committed whatever this finds.
pub fn confirm(committed: &[&Committed], budget: Duration) -> Vec<io::Result<bool>> {
    let deadline = Instant::now() + budget;
    let mut released: Vec<io::Result<bool>> = committed.iter().map(|_| Ok(false)).collect();
    loop {
        for (state, one) in released.iter_mut().zip(committed) {
            if matches!(state, Ok(false)) {
                *state = try_shared(&one.file);
            }
        }
        let settled = released.iter().all(|s| !matches!(s, Ok(false)));
        if settled || Instant::now() >= deadline {
            return released;
        }
        std::thread::sleep(CANCEL_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn record(project: &str) -> WaiterRecord {
        WaiterRecord {
            identity: Identity::capture(
                super::super::schema::Scope::new(Some(project), Path::new("/root")),
                "check".into(),
                "check % \n".into(),
            ),
            joined_ms: 100,
            share: Some(super::super::share::Share::for_tests("k %\n", "c")),
        }
    }

    fn id() -> AcqId {
        AcqId::mint().unwrap()
    }

    #[test]
    fn a_record_round_trips_and_escapes_its_values() {
        // A key is compared as written, padding included.
        let r = record(" p ");
        assert_eq!(WaiterRecord::decode(&r.encode().unwrap()), Some(r));
        assert!(WaiterRecord::decode(b"pid=1\nproject=p\n").is_none());
    }

    #[test]
    fn a_joined_waiter_is_listed_and_leaves_on_drop() {
        let dir = crate::test_scratch::SCRATCH.dir("lock_queue", "join");
        let ticket = join(&dir, "p");
        let listed = list(&dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].standing, Standing::Waiting);
        assert_eq!(
            listed[0]
                .record
                .as_ref()
                .unwrap()
                .identity
                .scope
                .project
                .as_deref(),
            Some("p")
        );
        let token = ticket.token.clone();
        drop(ticket);
        assert!(list(&dir).unwrap().is_empty());
        assert!(!entry_path(&dir, &token, QUEUED_EXT).exists());
    }

    /// The handshake: a committed cancel is seen by the waiter, makes its
    /// claim fail, and is confirmed once the waiter lets go.
    #[test]
    fn a_committed_cancel_wins_over_the_claim() {
        let dir = crate::test_scratch::SCRATCH.dir("lock_queue", "cancel");
        let ticket = join(&dir, "p");
        let token = list(&dir).unwrap().remove(0).token;
        let Cancel::Committed(committed) = cancel(&dir, &token).unwrap() else {
            panic!("the cancel must commit");
        };
        assert!(ticket.cancelled().unwrap());
        assert!(!ticket.claim().unwrap(), "a cancelled waiter cannot claim");
        assert_eq!(list(&dir).unwrap()[0].standing, Standing::Cancelling);
        assert!(matches!(
            cancel(&dir, &token).unwrap(),
            Cancel::AlreadyCancelled
        ));
        assert!(matches!(
            confirm(&[&committed], Duration::ZERO).as_slice(),
            [Ok(false)]
        ));
        drop(ticket);
        assert!(matches!(
            confirm(&[&committed], Duration::from_secs(1)).as_slice(),
            [Ok(true)]
        ));
    }

    /// The other order: a claim that won leaves nothing to cancel.
    #[test]
    fn a_claim_wins_over_a_later_cancel() {
        let dir = crate::test_scratch::SCRATCH.dir("lock_queue", "claim");
        let ticket = join(&dir, "p");
        let token = list(&dir).unwrap().remove(0).token;
        assert!(ticket.claim().unwrap());
        assert!(
            list(&dir).unwrap().is_empty(),
            "a claimed waiter is no longer queued"
        );
        assert!(matches!(cancel(&dir, &token).unwrap(), Cancel::Left));
    }

    /// A `try_lock` that records whether it was called and answers `answer`.
    fn try_lock(calls: &std::cell::Cell<usize>, answer: bool) -> impl FnMut() -> io::Result<bool> {
        move || {
            calls.set(calls.get() + 1);
            Ok(answer)
        }
    }

    fn join(dir: &Path, scope: &str) -> Ticket {
        Ticket::join(&ConsoleSession::new(), dir, &id(), &record(scope), false).unwrap()
    }

    fn join_first(dir: &Path, scope: &str) -> Ticket {
        Ticket::join(&ConsoleSession::new(), dir, &id(), &record(scope), true).unwrap()
    }

    fn listed(dir: &Path) -> Vec<RunToken> {
        list(dir)
            .unwrap()
            .into_iter()
            .map(|entry| entry.token)
            .collect()
    }

    #[test]
    fn a_first_place_goes_ahead_of_the_waiters_and_keeps_their_order() {
        let dir = scratch("first");
        let calls = std::cell::Cell::new(0);
        let mut holder = join(&dir, "holder");
        // Retired and not yet claimed, so its record is still live.
        assert!(holder.admit(&mut try_lock(&calls, true)).unwrap());
        let mut a = join(&dir, "a");
        let mut b = join(&dir, "b");
        let mut first = join_first(&dir, "first");
        assert_eq!(
            listed(&dir),
            [&first, &a, &b, &holder].map(|ticket| ticket.token.clone())
        );
        assert!(holder.claim().unwrap());

        assert!(!a.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(!b.admit(&mut try_lock(&calls, true)).unwrap());
        assert_eq!(calls.get(), 1, "nobody tried the lock ahead of the first");
        assert!(
            !first.admit(&mut try_lock(&calls, false)).unwrap(),
            "a held lock still makes it wait"
        );
        assert!(first.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(first.claim().unwrap());

        assert!(!b.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(a.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(a.claim().unwrap());
        assert!(b.admit(&mut try_lock(&calls, true)).unwrap());
    }

    #[test]
    fn first_waiters_keep_their_arrival_order_ahead_of_the_others() {
        let dir = scratch("first_order");
        let a = join(&dir, "a");
        let f1 = join_first(&dir, "f1");
        let b = join(&dir, "b");
        let f2 = join_first(&dir, "f2");
        let c = join(&dir, "c");
        let f3 = join_first(&dir, "f3");
        let mut waiting = vec![f1, f2, f3, a, b, c];
        let calls = std::cell::Cell::new(0);
        while !waiting.is_empty() {
            for later in waiting.iter_mut().skip(1) {
                assert!(!later.admit(&mut try_lock(&calls, true)).unwrap());
            }
            assert_eq!(calls.get(), 0, "only the head tries the lock");
            let mut head = waiting.remove(0);
            assert!(head.admit(&mut || Ok(true)).unwrap());
            assert!(head.claim().unwrap());
        }
    }

    #[test]
    fn a_command_follows_only_the_waiters_it_would_join_behind() {
        let dir = scratch("follow");
        let follows = |first| would_follow(&dir, first).unwrap();
        assert!(!follows(false) && !follows(true));
        let ordinary = join(&dir, "ordinary");
        assert!(follows(false) && !follows(true));
        let first = join_first(&dir, "first");
        assert!(follows(true));
        drop(first);
        assert!(follows(false) && !follows(true));
        drop(ordinary);
        assert!(!follows(false));
    }

    #[test]
    fn an_order_line_ends_at_the_token_or_the_first_mark() {
        let token = "0123456789abcdef0123456789abcdef";
        for line in [format!("7 {token}"), format!("7 {token} first")] {
            let place = Place::parse(&line).unwrap();
            assert_eq!(place.first, line.ends_with(FIRST_MARK));
            let mut written = Vec::new();
            place.write(&mut written).unwrap();
            assert_eq!(written, format!("{line}\n").into_bytes());
        }
        for rest in [" ", " last", " first ", "  first", " first first"] {
            assert!(Place::parse(&format!("7 {token}{rest}")).is_none());
        }
    }

    #[test]
    fn a_full_queue_of_first_places_fits_the_order_file() {
        let mut order = Vec::new();
        writeln!(order, "{0} {0}", u64::MAX).unwrap();
        for _ in 0..MAX_TICKETS {
            let place = Place {
                seq: u64::MAX,
                token: mint_token().unwrap(),
                first: true,
            };
            place.write(&mut order).unwrap();
        }
        assert!(order.len() as u64 <= MAX_ORDER_BYTES);
    }

    #[test]
    fn a_passed_first_waiter_rejoins_behind_the_other_first_ones() {
        let dir = scratch("first_rejoin");
        let calls = std::cell::Cell::new(0);
        let mut first = join_first(&dir, "first");
        let mut passer = join_first(&dir, "passer");
        let peer = join_first(&dir, "peer");
        let waiting = join(&dir, "waiting");
        let old = Instant::now().checked_sub(HEARTBEAT_GRACE).unwrap();
        passer
            .observations
            .0
            .insert(first.token.clone(), (first.pulse, old));
        assert!(passer.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(passer.claim().unwrap());
        assert!(!first.admit(&mut try_lock(&calls, true)).unwrap());
        assert_eq!(
            listed(&dir),
            [&peer, &first, &waiting].map(|ticket| ticket.token.clone())
        );
    }

    /// Moving a stalled waiter back must not restart its quiet interval.
    #[test]
    fn a_quiet_interval_survives_a_move() {
        let dir = scratch("first_observations");
        let calls = std::cell::Cell::new(0);
        let stalled = join(&dir, "stalled");
        let mut me = join(&dir, "me");
        let old = Instant::now().checked_sub(HEARTBEAT_GRACE).unwrap();
        me.observations
            .0
            .insert(stalled.token.clone(), (stalled.pulse, old));
        drop(join_first(&dir, "first"));
        assert!(me.admit(&mut try_lock(&calls, true)).unwrap());
    }

    #[test]
    fn an_exhausted_sequence_refuses_a_new_ticket() {
        let dir = scratch("sequence_exhausted");
        fs::write(dir.join(ORDER), format!("{} 0\n", u64::MAX)).unwrap();
        let error = Ticket::join(&ConsoleSession::new(), &dir, &id(), &record("p"), false)
            .err()
            .expect("sequence is exhausted");
        assert!(error.to_string().contains("sequence is exhausted"));
        assert!(list(&dir).unwrap().is_empty());
    }

    #[test]
    fn a_prepared_waiter_becomes_visible_with_its_place() {
        let dir = scratch("join_visibility");
        let staged = mint_token().unwrap();
        let _file = Ticket::prepare(&dir, &staged, &record("staged").encode().unwrap())
            .unwrap_or_else(|_| panic!("prepare failed"));
        let later = join(&dir, "later");
        let seen = list(&dir).unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].token, later.token);

        let mut order = Order::load(&dir).unwrap();
        order.enter(&staged, false).unwrap();
        assert!(
            order
                .commit(&dir, later.open_mutex().unwrap(), &mut || Ok(true))
                .unwrap()
                == Commit::Taken
        );
        let seen: Vec<_> = list(&dir)
            .unwrap()
            .into_iter()
            .map(|entry| entry.token)
            .collect();
        assert_eq!(seen, [later.token.clone(), staged]);
    }

    #[test]
    fn committing_against_an_obsolete_snapshot_cannot_try_the_lock() {
        let dir = scratch("stale_order");
        let snapshot = Order::load(&dir).unwrap();
        let newer = join(&dir, "newer");
        let calls = std::cell::Cell::new(0);
        let tried = snapshot
            .commit(
                &dir,
                newer.open_mutex().unwrap(),
                &mut try_lock(&calls, true),
            )
            .unwrap();
        assert!(tried == Commit::Retry);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn waiters_are_admitted_in_committed_arrival_order() {
        let dir = scratch("fifo");
        let calls = std::cell::Cell::new(0);
        let mut older = join(&dir, "older");
        let mut younger = join(&dir, "younger");
        assert!(!younger.admit(&mut try_lock(&calls, true)).unwrap());
        assert_eq!(
            admit_nonblocking(&dir, &mut try_lock(&calls, true)).unwrap(),
            None
        );
        assert_eq!(
            calls.get(),
            0,
            "both attempts ran before the older waiter's first try"
        );
        assert!(older.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(older.claim().unwrap());
        assert!(younger.admit(&mut try_lock(&calls, true)).unwrap());
    }

    #[test]
    fn a_stale_head_is_passed_only_by_a_taken_lock_and_rejoins_at_the_tail() {
        let dir = scratch("stale-head");
        let mut head = join(&dir, "head");
        let mut passer = join(&dir, "passer");
        let calls = std::cell::Cell::new(0);
        let token = head.token.clone();
        let old = Instant::now().checked_sub(HEARTBEAT_GRACE).unwrap();
        passer
            .observations
            .0
            .insert(token.clone(), (head.pulse, old));
        // A new heartbeat wins over a full quiet interval.
        head.heartbeat().unwrap();
        assert!(!passer.admit(&mut try_lock(&calls, false)).unwrap());
        assert_eq!(calls.get(), 0);
        head.file
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        passer.observations.0.insert(token, (head.pulse, old));
        assert!(!passer.admit(&mut try_lock(&calls, false)).unwrap());
        assert_eq!(Order::load(&dir).unwrap().retired, 0);

        assert!(passer.admit(&mut try_lock(&calls, true)).unwrap());
        assert!(passer.claim().unwrap());
        let second = join(&dir, "second");
        assert!(!head.admit(&mut try_lock(&calls, true)).unwrap());
        let order = Order::load(&dir).unwrap();
        assert_eq!(order.tickets[0].token, second.token);
        assert_eq!(order.tickets[1].token, head.token);
        assert!(matches!(
            cancel(&dir, &head.token).unwrap(),
            Cancel::Committed(_)
        ));
        assert!(!head.claim().unwrap());
    }

    #[test]
    fn a_gone_waiters_place_does_not_block() {
        let dir = scratch("gone");
        let dead = join(&dir, "dead");
        let cancelled = join(&dir, "cancelled");
        let mut me = join(&dir, "me");
        drop(dead);
        assert!(matches!(
            cancel(&dir, &cancelled.token).unwrap(),
            Cancel::Committed(_)
        ));
        assert!(me.admit(&mut || Ok(true)).unwrap());
    }

    #[test]
    fn cancellation_remains_available_while_the_admission_mutex_is_held() {
        let dir = scratch("cancel_while_admitting");
        let waiter = join(&dir, "waiter");
        let mutex = waiter.open_mutex().unwrap();
        assert!(try_exclusive(&mutex).unwrap());
        let token = list(&dir).unwrap().remove(0).token;
        assert!(matches!(
            cancel(&dir, &token).unwrap(),
            Cancel::Committed(_)
        ));
        assert!(!waiter.claim().unwrap());
    }

    #[test]
    fn an_unreadable_order_is_an_error() {
        let dir = scratch("bad_order");
        fs::write(dir.join(ORDER), "invalid").unwrap();
        assert!(list(&dir).is_err());
        assert!(admit_nonblocking(&dir, &mut || panic!("must not try the lock")).is_err());
    }

    fn scratch(name: &str) -> PathBuf {
        crate::test_scratch::SCRATCH.dir("lock_queue", name)
    }

    /// A dead waiter's record (its flock gone) is not listed and is swept by
    /// the next join; a live one is never swept.
    #[test]
    fn a_dead_waiters_record_is_ignored_and_swept() {
        let dir = crate::test_scratch::SCRATCH.dir("lock_queue", "sweep");
        let mut ticket = join(&dir, "gone");
        let dead = entry_path(&dir, &ticket.token, QUEUED_EXT);
        // Close the publishing descriptor without dropping the ticket,
        // leaving its order entry and pathname as a crash would.
        ticket.file = open_lock(&dead, LockAccess::ReadOnly).unwrap();
        assert!(probe_abandoned(&ticket.file, false).unwrap());
        assert!(list(&dir).unwrap().is_empty());
        let live = join(&dir, "p");
        assert!(!dead.exists(), "the join swept the dead record");
        sweep(&dir).unwrap();
        assert_eq!(
            list(&dir).unwrap().len(),
            1,
            "a live record survives a sweep"
        );
        drop(live);
    }
}
