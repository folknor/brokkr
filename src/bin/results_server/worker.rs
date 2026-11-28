//! The single worker that owns the store. Every request, reads included,
//! becomes a job on one bounded queue; the worker decodes its body, runs it
//! and encodes the answer, so no async thread runs unbounded synchronous
//! work and every write is serial.
//!
//! A job is `Queued`, then `Running` or `Withdrawn`. The worker claims a
//! job before touching it. A handler that stops waiting withdraws it.
//! Winning the withdrawal proves the job
//! never ran; losing it to `Running` leaves its outcome unknown. A job whose
//! deadline passed before the worker reached it is withdrawn by the worker.
//! Withdrawal releases the body and its admission. A running job keeps
//! both through completion, even after its handler stops waiting.
//!
//! The worker ends the process, through its `Gone` guard, whenever it stops:
//! a panic outside a job, the queue closing, or a job that left the
//! connection inside a transaction, which would poison every later request.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper::body::Bytes;
use tokio::sync::{OwnedSemaphorePermit, oneshot};
use tokio::time::Instant;

use crate::owner::Owned;
use crate::store::Store;
use crate::store::wire::{self, Kind, Reply};

pub(crate) struct Admission {
    pub(crate) _slot: OwnedSemaphorePermit,
    pub(crate) _reservation: OwnedSemaphorePermit,
}

struct Payload {
    body: Bytes,
    _admission: Admission,
}

enum State {
    Queued(Payload),
    Running,
    Withdrawn,
}

struct Request {
    deadline: Instant,
    state: Mutex<State>,
}

impl Request {
    fn withdraw(&self) -> bool {
        let saved = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*state, State::Running) {
                return false;
            }
            std::mem::replace(&mut *state, State::Withdrawn)
        };
        drop(saved);
        true
    }
}

/// One request handed to the worker.
pub(crate) struct Job {
    id: u64,
    request: Arc<Request>,
    reply: oneshot::Sender<Reply>,
}

impl Job {
    pub(crate) fn new(
        id: u64,
        body: Bytes,
        admission: Admission,
        wait: Duration,
    ) -> (Self, Waiting) {
        let request = Arc::new(Request {
            deadline: Instant::now() + wait,
            state: Mutex::new(State::Queued(Payload {
                body,
                _admission: admission,
            })),
        });
        let (reply, receiver) = oneshot::channel();
        (
            Self {
                id,
                request: Arc::clone(&request),
                reply,
            },
            Waiting { request, receiver },
        )
    }

    pub(crate) fn claim(self) -> Option<Claimed> {
        let previous = {
            let mut state = self
                .request
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !matches!(*state, State::Queued(_)) {
                return None;
            }
            // Read the clock while holding the same lock as withdrawal.
            let running = Instant::now() < self.request.deadline;
            let next = if running {
                State::Running
            } else {
                State::Withdrawn
            };
            (std::mem::replace(&mut *state, next), running)
        };
        match previous {
            (State::Queued(payload), true) => Some(Claimed {
                id: self.id,
                reply: self.reply,
                payload,
            }),
            _ => None,
        }
    }
}

// A withdrawn job still occupies a queue entry until the receiver reads it.
// The bounded channel keeps enqueue nonblocking and bounds cancellation churn.
pub(crate) type Queue = SyncSender<Job>;

/// Fires when the worker stops, however it stops.
struct Gone(Option<oneshot::Sender<()>>);

impl Drop for Gone {
    fn drop(&mut self) {
        if let Some(gone) = self.0.take()
            && gone.send(()).is_err()
        {
            crate::log("the store worker stopped after the server did");
        }
    }
}

/// Start the worker on the owned store. The receiver fires after it stops.
/// A thread that cannot be spawned fails startup before anything is served.
pub(crate) fn start(
    owned: Owned,
    capacity: usize,
) -> Result<(Queue, oneshot::Receiver<()>), String> {
    let (queue, jobs) = sync_channel(capacity);
    let (gone, worker_gone) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("store-worker".into())
        .spawn(move || {
            let _gone = Gone(Some(gone));
            let _runtime = runtime.enter();
            run(owned, &jobs);
        })
        .map_err(|e| format!("cannot start the store worker: {e}"))?;
    Ok((queue, worker_gone))
}

fn run(owned: Owned, jobs: &Receiver<Job>) {
    // SQLite closes first on return or unwind. Its busy timeout belongs to
    // the shared store opener, where other store connections get it too.
    let _lock = owned.lock;
    let mut store = owned.store;
    while let Ok(job) = jobs.recv() {
        if !process(&mut store, job) {
            return;
        }
    }
}

/// Run one job. False when it left the connection inside a transaction:
/// its answer is not delivered, and the worker must stop.
pub(crate) fn process(store: &mut Store, job: Job) -> bool {
    job.claim().is_none_or(|claimed| claimed.run(store))
}

pub(crate) struct Claimed {
    id: u64,
    reply: oneshot::Sender<Reply>,
    payload: Payload,
}

impl Claimed {
    /// Deliver the answer and release admission. False when the connection
    /// was left inside a transaction and the worker must stop.
    pub(crate) fn run(self, store: &mut Store) -> bool {
        let id = self.id;
        let reply = catch_unwind(AssertUnwindSafe(|| wire::serve(store, &self.payload.body)))
            .unwrap_or_else(|_| {
                // A panic has the same uncertain outcome for every client.
                crate::log(&format!("request {id}: panicked in the store"));
                Reply::failure(Kind::Internal, "the request panicked in the store")
            });
        if store.in_transaction() {
            crate::log(&format!(
                "request {id}: left the store connection inside a transaction; stopping"
            ));
            return false;
        }
        if self.reply.send(reply).is_err() {
            crate::log(&format!("request {id}: store reply abandoned"));
        }
        true
    }
}

pub(crate) struct Waiting {
    request: Arc<Request>,
    receiver: oneshot::Receiver<Reply>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.request.withdraw();
    }
}

impl Waiting {
    pub(crate) async fn answer(mut self) -> Reply {
        let outcome = tokio::time::timeout_at(self.request.deadline, &mut self.receiver).await;
        let expired = match outcome {
            Ok(Ok(answer)) => return answer,
            Ok(Err(_)) => false,
            Err(_) => true,
        };
        if self.request.withdraw() {
            Reply::failure(
                Kind::WaitExpired { withdrawn: true },
                "the store did not reach the request in time; it was withdrawn unrun",
            )
        } else if expired {
            Reply::failure(
                Kind::WaitExpired { withdrawn: false },
                "the store did not answer in time; the request had started and may still apply",
            )
        } else {
            Reply::failure(
                Kind::Internal,
                "the store worker stopped while running the request; it may have applied",
            )
        }
    }
}
