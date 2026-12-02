//! Inputs and artifact identities carried by a prepared test plan, and the
//! barrier a cargo-launched run's harnesses wait on while its build is held
//! to that plan. Every plan hash goes through `hash_file_at`, named by its
//! `HashSite`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::budget::Budget;
use crate::preflight::digest::hash_stream;

brokkr_policy::declare! {
    pub(crate) PLAN_POLICIES in "src/test_runner/plan.rs" {
        const MAX_HASH_READERS: Count(u32) = 8;
        "Artifact hash worker cap";
        /// How long a connection waits for the build stream to be drained. Cargo
        /// writes all of it before spawning any runner, so the wait only covers the
        /// stdout drain catching up; once it has, the comparison is waited for
        /// however long it takes (the phase watchdog bounds that).
        pub(crate) const GATE_PENDING_BOUND: Seconds = 30;
        "Test gate pending budget";
        const GATE_POLL: Milliseconds = 50;
        "Test gate pending poll";
    }
}

pub(crate) fn hash_reader_count() -> u32 {
    let logical = crate::cpu_topology::current().os_logical_parallelism();
    u32::try_from(logical)
        .unwrap_or(u32::MAX)
        .min(MAX_HASH_READERS)
}

/// xxh3-64 of a file's contents, hex, streamed: the identity a plan records
/// for an executable, and checks again before it runs. Counted under
/// [`HashSite::Other`]; production callers name their site through
/// [`hash_file_at`].
pub(crate) fn hash_file(path: &Path) -> std::io::Result<String> {
    hash_file_at(HashSite::Other, path)
}

/// [`hash_file`], its read counted under `site` for [`hash_report`].
///
/// Every call reads the whole file. A digest is never served from a stamp
/// (inode, size, mtime, ctime): a settled stamp is evidence that an ordinary
/// write would have been noticed, not that the bytes are the same - a store
/// through a live writable shared mapping changes them with no timestamp
/// update - and every check a plan makes is a content check by contract.
/// What is cut instead is rereading within one observation: a caller that
/// already holds a digest the same check covers forwards it.
pub(crate) fn hash_file_at(site: HashSite, path: &Path) -> std::io::Result<String> {
    hash_file_until(site, path, || false)
}

pub(crate) fn hash_file_until(
    site: HashSite,
    path: &Path,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<String> {
    FileHash::read(path, cancelled).record(site)
}

/// The read and its cost, held together so a cancelled admission read can
/// finish without changing the counters after the lane reports them.
pub(super) struct FileHash {
    result: std::io::Result<String>,
    bytes: u64,
    elapsed: Duration,
}

impl FileHash {
    pub(super) fn read(path: &Path, cancelled: impl Fn() -> bool) -> Self {
        let check = || -> std::io::Result<()> {
            if cancelled() {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            Ok(())
        };
        // One pool covers batches, individual reads and shim admission.
        // Check the caller's stop while waiting and between read chunks.
        static READERS: OnceLock<Budget> = OnceLock::new();
        let budget = READERS.get_or_init(|| Budget::new(hash_reader_count()));
        let Ok(_permit) =
            budget.acquire_until(1, || crate::shutdown::should_unwind() || cancelled())
        else {
            return Self {
                result: Err(std::io::ErrorKind::Interrupted.into()),
                bytes: 0,
                elapsed: Duration::ZERO,
            };
        };
        let started = Instant::now();
        let mut bytes = 0_u64;
        let result = (|| {
            check()?;
            // Never wait on a FIFO, and hash exactly the length observed at
            // open: a file that grows or shrinks meanwhile has no digest, so
            // an endless append cannot hold the read open.
            let changed = || {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "file changed while hashing",
                )
            };
            let (file, meta) =
                crate::fs_probe::open_regular(path, crate::fs_probe::LeafSymlinks::Follow)?
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "expected a regular file",
                        )
                    })?;
            let len = meta.len();
            let mut file = file.take(len.saturating_add(1));
            let hasher = hash_stream(1 << 20, |buf| {
                check()?;
                file.read(buf).inspect(|&n| bytes += n as u64)
            })?;
            if bytes != len {
                return Err(changed());
            }
            Ok(format!("{:016x}", hasher.digest()))
        })();
        Self {
            result,
            bytes,
            elapsed: started.elapsed(),
        }
    }

    pub(super) fn record(self, site: HashSite) -> std::io::Result<String> {
        HASH_STATS[site as usize].add(self.bytes, self.elapsed);
        self.result
    }
}

macro_rules! hash_sites {
    ($($(#[$doc:meta])* $site:ident => $label:literal),+ $(,)?) => {
        /// Where a plan's content hash was taken, for the run log's per-site
        /// account of what preparing and verifying read.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum HashSite {
            $($(#[$doc])* $site),+
        }

        impl HashSite {
            const ALL: &'static [Self] = &[$(Self::$site),+];

            fn label(self) -> &'static str {
                match self {
                    $(Self::$site => $label),+
                }
            }
        }
    };
}

hash_sites! {
    /// A lane's (or universe's) snapshot, straight after its build.
    Snapshot => "snapshot",
    /// A snapshot checked again: before listing, after listing, at lane entry.
    Recheck => "recheck",
    /// A test executable's identity read where no snapshot covers it.
    Listing => "listing",
    /// The runtime index's `CARGO_BIN_EXE_*` bins, where no snapshot covers them.
    RuntimeIndex => "runtime index",
    /// The support executables' fingerprint.
    Support => "support",
    /// A lane's build compared with its plan (rebuild at lane entry, serial gate).
    Compare => "compare",
    /// The nextest lane's binaries.
    Nextest => "nextest",
    /// A strict harness shim's handshake.
    Handshake => "handshake",
    /// Anything else (`brokkr test`'s plan, tests).
    Other => "other",
}

/// One site's running totals: files, bytes read, nanoseconds spent reading
/// (summed over threads, so it can exceed wall time when reads overlap).
struct SiteStats {
    files: std::sync::atomic::AtomicU64,
    bytes: std::sync::atomic::AtomicU64,
    nanos: std::sync::atomic::AtomicU64,
}

impl SiteStats {
    const fn new() -> Self {
        use std::sync::atomic::AtomicU64;
        Self {
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
        }
    }

    fn add(&self, bytes: u64, took: Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.files.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
        self.nanos
            .fetch_add(u64::try_from(took.as_nanos()).unwrap_or(u64::MAX), Relaxed);
    }

    fn take(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.files.swap(0, Relaxed),
            self.bytes.swap(0, Relaxed),
            self.nanos.swap(0, Relaxed),
        )
    }
}

static HASH_STATS: [SiteStats; HashSite::ALL.len()] =
    [const { SiteStats::new() }; HashSite::ALL.len()];

/// What every site hashed since the last report, one line per site that read
/// anything, and the counters reset. `phase` names the span in each line.
/// The time is read time summed over threads, not wall.
pub(crate) fn hash_report(phase: &str) -> Vec<String> {
    HashSite::ALL
        .iter()
        .filter_map(|&site| {
            let (files, bytes, nanos) = HASH_STATS[site as usize].take();
            (files > 0).then(|| {
                format!(
                    "{phase}: hashed {} at {}, {} read in {}",
                    crate::output::count(usize::try_from(files).unwrap_or(usize::MAX), "file"),
                    site.label(),
                    crate::output::format_bytes(bytes),
                    crate::output::format_duration(Duration::from_nanos(nanos))
                )
            })
        })
        .collect()
}

/// What a strict session admits.
#[derive(Clone, Default, Debug)]
pub(crate) struct StrictPlan {
    /// Executable path -> content hash: the harnesses this run may attribute.
    /// A harness is admitted only when its path is here AND the file at that
    /// path still hashes to the planned value at its handshake - the last
    /// moment before it runs.
    pub(crate) known: HashMap<String, String>,
    /// Whether this run is a planned doctest carrier: only then may a rustdoc
    /// stream connect.
    pub(crate) rustdoc: bool,
    /// Set only on a carrier brokkr derived for a complete claim: every
    /// rustdoc must name its package directory, which must be here. A
    /// library whose manifest sets `doctest = false` is declined - its rustdoc
    /// exits successfully without running, and the decline is recorded -
    /// since an explicit `cargo test --doc` would test it regardless; one not
    /// here at all is refused. A configured `doc_only` lane holds `None`: its
    /// author asked for `--doc` and gets cargo's meaning of it.
    pub(crate) rustdoc_admission: Option<BTreeMap<PathBuf, LibraryDoctest>>,
}

/// One member library rustdoc can test, as a derived carrier admits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LibraryDoctest {
    pub(crate) package: String,
    /// The manifest leaves `doctest` on.
    pub(crate) doctested: bool,
}

/// Where the build a cargo-launched run is about to execute stands against
/// the plan it runs under. The runner knows no plan: the caller compares the
/// run's own artifact stream and settles the gate; the harness shim holds
/// every connection until it is settled, so nothing executes - and nothing a
/// test does can touch the files being compared - before the comparison is
/// made. The stream is complete once a shim has [arrived](BuildGate::arrive)
/// and the stdout pipe is drained: cargo spawns a runner only after its
/// build, and a `build-finished` copy a proc macro printed earlier on the
/// shared stream cannot end it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GateState {
    /// The build stream is not known complete yet.
    Pending,
    /// The build stream is complete; the comparison is running.
    Received,
    /// The build is the planned one.
    Clean,
    /// The build is not the planned one: one line per difference.
    Drift(Vec<String>),
    /// Cargo's build failed, so nothing was compared.
    BuildFailed,
    /// The comparison could not be made (a file could not be hashed).
    Failed(String),
    /// A connection waited past the bound with no build stream seen.
    Expired,
}

impl GateState {
    fn is_terminal(&self) -> bool {
        !matches!(self, Self::Pending | Self::Received)
    }

    /// Why a strict session refuses a connection on this state.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Pending | Self::Received => "the build has not been verified".into(),
            Self::Clean => "the build is the planned one".into(),
            Self::Drift(lines) => format!(
                "the build cargo is about to run is not the planned one - {}",
                lines.join("; ")
            ),
            Self::BuildFailed => "cargo's build failed".into(),
            Self::Failed(detail) => format!("the build could not be verified: {detail}"),
            Self::Expired => {
                "the run's build stream was not seen before its first harness connected".into()
            }
        }
    }
}

/// What runs the moment a wait expires the gate.
type ExpiryHook = Box<dyn FnOnce() + Send>;

/// What the gate's mutex guards. `expiring` is the window between a waiter
/// claiming expiry and its hook returning: the claim is made under the lock,
/// so `receive` and `settle` lose to it at once, but the hook runs outside
/// the lock (it writes the journal, which must not stall the stdout drain's
/// `receive`), and `Expired` is published only once it has returned - so no
/// waiter and no `state` reader sees expiry before the hook's record lands.
struct Slot {
    state: GateState,
    expiring: bool,
}

/// The verification barrier one cargo run's connections wait on. The rule
/// that expiry is published only after its hook ran lives here, once, so any
/// number of connections may wait on the gate directly.
pub(crate) struct BuildGate {
    slot: Mutex<Slot>,
    changed: Condvar,
    on_expiry: Mutex<Option<ExpiryHook>>,
    arrived: std::sync::atomic::AtomicBool,
}

impl Default for BuildGate {
    fn default() -> Self {
        Self {
            slot: Mutex::new(Slot {
                state: GateState::Pending,
                expiring: false,
            }),
            changed: Condvar::new(),
            on_expiry: Mutex::new(None),
            arrived: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// Publishes `Expired` when the expiring waiter is done with the hook, on
/// unwind too, so a panicking hook cannot leave the other waiters parked on
/// a claim nobody will finish.
struct PublishExpiry<'a>(&'a BuildGate);

impl Drop for PublishExpiry<'_> {
    fn drop(&mut self) {
        let mut slot = self.0.lock_slot();
        slot.state = GateState::Expired;
        slot.expiring = false;
        self.0.changed.notify_all();
    }
}

impl BuildGate {
    fn lock_slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `hook` when a wait expires the gate - in the waiting thread,
    /// before any connection is answered on the expiry, so whatever the
    /// caller records about an unverified build lands before anything it
    /// built runs.
    pub(crate) fn on_expiry(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .on_expiry
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// An authenticated shim, cargo's direct child, connected as a test
    /// runner or a doctest rustdoc: cargo spawns either only once its build
    /// is over, so every build record is already in the stdout pipe. A build
    /// script or wrapper that execs the shim itself breaks that, which the
    /// serial lane entry in `reference/check-internals.md` states.
    pub(crate) fn arrive(&self) {
        self.arrived
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether [`Self::arrive`] has been called. Acquire, so a pipe checked
    /// after it sees every write that preceded the arrival.
    pub(crate) fn arrived(&self) -> bool {
        self.arrived.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The build stream is complete; the comparison starts. Returns whether the
    /// comparison is the caller's to make: `false` once a waiter has claimed
    /// expiry, whose verdict nothing may then amend.
    pub(crate) fn receive(&self) -> bool {
        let mut slot = self.lock_slot();
        if slot.expiring || slot.state != GateState::Pending {
            return false;
        }
        slot.state = GateState::Received;
        self.changed.notify_all();
        true
    }

    /// Settle the gate with the comparison's verdict, unless it already is
    /// settled or expiring: a terminal state is never overwritten, so a
    /// comparison finishing after a waiter gave up does not turn an expiry
    /// into a pass. Only a verification verdict is taken - expiry belongs to
    /// [`Self::wait`], which runs its hook first. Returns whether `to` took.
    pub(crate) fn settle(&self, to: GateState) -> bool {
        if !to.is_terminal() || to == GateState::Expired {
            debug_assert!(false, "settle takes a verification verdict, not {to:?}");
            return false;
        }
        let mut slot = self.lock_slot();
        if slot.expiring || slot.state.is_terminal() {
            return false;
        }
        slot.state = to;
        self.changed.notify_all();
        true
    }

    /// The published state. While a waiter's expiry hook is still running
    /// this is still `Pending`: nothing has been published yet.
    pub(crate) fn state(&self) -> GateState {
        self.lock_slot().state.clone()
    }

    /// Block until the gate is settled. While nothing has been received the
    /// wait is bounded by `pending_bound`, after which the first waiter to
    /// reach it runs the expiry hook and then settles the gate as
    /// [`GateState::Expired`]; every other waiter returns only once that is
    /// published. `closed` is checked first and throughout, a settled gate
    /// included; `None` when it says the wait is over (the session is
    /// closing, a stop was requested).
    pub(crate) fn wait(
        &self,
        pending_bound: Duration,
        closed: impl Fn() -> bool,
    ) -> Option<GateState> {
        let started = Instant::now();
        let mut slot = self.lock_slot();
        loop {
            if closed() {
                return None;
            }
            if slot.state.is_terminal() {
                return Some(slot.state.clone());
            }
            if !slot.expiring
                && slot.state == GateState::Pending
                && started.elapsed() >= pending_bound
            {
                slot.expiring = true;
                drop(slot);
                let publish = PublishExpiry(self);
                let hook = self
                    .on_expiry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(hook) = hook {
                    hook();
                }
                drop(publish);
                return Some(GateState::Expired);
            }
            slot = self
                .changed
                .wait_timeout(slot, GATE_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A package directory as the admission table keys it: canonical where the
/// path resolves, as given otherwise - cargo's `CARGO_MANIFEST_DIR` and the
/// metadata's manifest path must meet on one spelling.
pub(crate) fn canonical_package_dir(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

#[cfg(test)]
mod gate_tests {
    use super::{BuildGate, GateState};
    use std::sync::Arc;
    use std::time::Duration;

    /// A waiter is released by the comparison's verdict, whichever it is.
    #[test]
    fn a_waiter_is_released_by_the_verdict() {
        let gate = Arc::new(BuildGate::default());
        let settler = Arc::clone(&gate);
        let handle = std::thread::spawn(move || {
            settler.receive();
            std::thread::sleep(Duration::from_millis(20));
            settler.settle(GateState::Drift(vec!["x was rebuilt".into()]))
        });
        let seen = gate.wait(Duration::from_secs(5), || false);
        assert!(handle.join().expect("settler"));
        assert_eq!(seen, Some(GateState::Drift(vec!["x was rebuilt".into()])));
    }

    /// With no build stream received the wait is bounded, and the expiry is
    /// final: a comparison finishing late cannot turn it into a pass.
    #[test]
    fn an_expiry_is_never_overwritten() {
        let gate = BuildGate::default();
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = Arc::clone(&fired);
        gate.on_expiry(move || hook.store(true, std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            gate.wait(Duration::ZERO, || false),
            Some(GateState::Expired)
        );
        assert!(
            fired.load(std::sync::atomic::Ordering::Relaxed),
            "the expiry hook runs before the waiter is answered"
        );
        assert!(!gate.settle(GateState::Clean));
        assert_eq!(gate.state(), GateState::Expired);
    }

    /// A stop or a closing session ends the wait even on a settled gate.
    #[test]
    fn a_closed_session_is_not_admitted_on_a_settled_gate() {
        let gate = BuildGate::default();
        assert!(gate.settle(GateState::Clean));
        assert_eq!(gate.wait(Duration::from_secs(5), || true), None);
    }

    /// Once the stream is received the comparison is waited for past the
    /// pending bound; a closing session ends the wait with no verdict.
    #[test]
    fn a_received_gate_outlives_the_pending_bound_until_closed() {
        let gate = BuildGate::default();
        gate.receive();
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let seen = gate.wait(Duration::ZERO, || {
            polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 3
        });
        assert_eq!(seen, None);
        assert_eq!(gate.state(), GateState::Received);
    }

    /// While the expiry hook runs, nothing sees the expiry: a second waiter
    /// stays parked, the published state is still pending, and a late build
    /// stream or verdict loses to the claim. Both waiters see the expiry once
    /// the hook returns, and the hook runs once.
    #[test]
    fn an_expiry_is_published_only_after_its_hook() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        let gate = Arc::new(BuildGate::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let counted = Arc::clone(&runs);
        gate.on_expiry(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            entered_tx.send(()).expect("entered");
            release_rx.recv().expect("release");
        });
        let first = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || gate.wait(Duration::ZERO, || false))
        };
        entered.recv().expect("hook entered");
        let (second_tx, second) = mpsc::channel();
        let waiter = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                second_tx
                    .send(gate.wait(Duration::ZERO, || false))
                    .expect("second");
            })
        };
        assert!(
            second.recv_timeout(Duration::from_millis(200)).is_err(),
            "a second waiter is not answered while the hook runs"
        );
        assert_eq!(gate.state(), GateState::Pending);
        assert!(!gate.receive());
        assert!(!gate.settle(GateState::Clean));
        release.send(()).expect("release");
        assert_eq!(first.join().expect("first"), Some(GateState::Expired));
        assert_eq!(
            second.recv().expect("second answered"),
            Some(GateState::Expired)
        );
        waiter.join().expect("waiter");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(gate.state(), GateState::Expired);
    }

    /// A panicking hook still publishes the expiry, so no waiter is stranded.
    #[test]
    fn a_panicking_hook_does_not_strand_the_gate() {
        let gate = Arc::new(BuildGate::default());
        gate.on_expiry(|| panic!("hook"));
        let owner = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || gate.wait(Duration::ZERO, || false))
        };
        assert!(owner.join().is_err());
        assert_eq!(
            gate.wait(Duration::from_secs(5), || false),
            Some(GateState::Expired)
        );
    }
}
