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
//! Withdrawal removes the queue entry and releases the body and admission.
//! A running job keeps its admission through completion, even after its
//! handler stops waiting.
//!
//! The worker ends the process, through its `Gone` guard, whenever it stops:
//! a panic outside a job, the queue closing, or a job that left the
//! connection inside a transaction, which would poison every later request.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyper::body::Bytes;
use tokio::sync::{OwnedSemaphorePermit, oneshot};
use tokio::time::Instant;

use crate::owner::Owned;
use brokkr_bench_store::Store;
use brokkr_bench_store::wire::{self, Kind, Reply};

pub(crate) struct Admission {
    pub(crate) _slot: OwnedSemaphorePermit,
    pub(crate) _reservation: OwnedSemaphorePermit,
}

struct Payload {
    body: Bytes,
    _admission: Admission,
}

struct Request {
    deadline: Instant,
    // The queue mutex serializes the transition with withdrawal.
    started: AtomicBool,
}

struct Job {
    id: u64,
    request: Arc<Request>,
    payload: Payload,
    reply: oneshot::Sender<Reply>,
}

#[derive(Default)]
struct Pending {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct Jobs {
    pending: Mutex<Pending>,
    ready: Condvar,
}

impl Jobs {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The HTTP side of the bounded FIFO.
pub(crate) struct Queue {
    jobs: Arc<Jobs>,
    capacity: usize,
}

#[derive(Debug)]
pub(crate) enum EnqueueError {
    Full,
    Closed,
}

/// The single worker's end. Dropping it wakes waiters by dropping unsent replies.
pub(crate) struct Receiver {
    jobs: Arc<Jobs>,
}

pub(crate) fn channel(capacity: usize) -> (Queue, Receiver) {
    let jobs = Arc::new(Jobs {
        pending: Mutex::new(Pending::default()),
        ready: Condvar::new(),
    });
    (
        Queue {
            jobs: Arc::clone(&jobs),
            capacity,
        },
        Receiver { jobs },
    )
}

impl Queue {
    pub(crate) fn enqueue(
        &self,
        id: u64,
        body: Bytes,
        admission: Admission,
        wait: Duration,
    ) -> Result<Waiting, EnqueueError> {
        let deadline = Instant::now() + wait;
        let mut pending = self.jobs.lock();
        if pending.closed {
            return Err(EnqueueError::Closed);
        }
        if pending.jobs.len() >= self.capacity {
            return Err(EnqueueError::Full);
        }
        let request = Arc::new(Request {
            deadline,
            started: AtomicBool::new(false),
        });
        let (reply, receiver) = oneshot::channel();
        pending.jobs.push_back(Job {
            id,
            request: Arc::clone(&request),
            payload: Payload {
                body,
                _admission: admission,
            },
            reply,
        });
        drop(pending);
        self.jobs.ready.notify_one();
        Ok(Waiting {
            jobs: Arc::clone(&self.jobs),
            request,
            receiver,
        })
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.jobs.lock().closed = true;
        self.jobs.ready.notify_one();
    }
}

impl Receiver {
    fn claim(&self, wait: bool) -> Option<Claimed> {
        loop {
            let mut pending = self.jobs.lock();
            if wait {
                pending = self
                    .jobs
                    .ready
                    .wait_while(pending, |p| !p.closed && p.jobs.is_empty())
                    .unwrap_or_else(PoisonError::into_inner);
            }
            let job = pending.jobs.pop_front()?;
            // Check the deadline and mark the job started under the same
            // lock as withdrawal. A timeout can only prove it unrun if it
            // removed the job or the worker discarded it before this mark.
            let started = Instant::now() < job.request.deadline;
            if started {
                job.request.started.store(true, Ordering::Relaxed);
            }
            drop(pending);
            if started {
                return Some(Claimed {
                    id: job.id,
                    reply: job.reply,
                    payload: job.payload,
                });
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn try_claim(&self) -> Option<Claimed> {
        self.claim(false)
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        !self.jobs.lock().jobs.is_empty()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut pending = self.jobs.lock();
        pending.closed = true;
        let jobs = std::mem::take(&mut pending.jobs);
        drop(pending);
        drop(jobs);
    }
}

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
    let (queue, jobs) = channel(capacity);
    let (gone, worker_gone) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("store-worker".into())
        .spawn(move || {
            let _gone = Gone(Some(gone));
            let _runtime = runtime.enter();
            // Close admission before announcing that the worker is gone.
            let receiver = jobs;
            run(owned, &receiver);
        })
        .map_err(|e| format!("cannot start the store worker: {e}"))?;
    Ok((queue, worker_gone))
}

fn run(owned: Owned, jobs: &Receiver) {
    // SQLite closes first on return or unwind. Its busy timeout belongs to
    // the shared store opener, where other store connections get it too.
    let _lock = owned.lock;
    let mut store = owned.store;
    while let Some(claimed) = jobs.claim(true) {
        if !claimed.run(&mut store) {
            return;
        }
    }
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
    jobs: Arc<Jobs>,
    request: Arc<Request>,
    receiver: oneshot::Receiver<Reply>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl Waiting {
    fn withdraw(&self) -> bool {
        let mut pending = self.jobs.lock();
        if self.request.started.load(Ordering::Relaxed) {
            return false;
        }
        let job = pending
            .jobs
            .iter()
            .position(|job| Arc::ptr_eq(&job.request, &self.request))
            .and_then(|index| pending.jobs.remove(index));
        drop(pending);
        drop(job);
        true
    }

    pub(crate) async fn answer(mut self) -> Reply {
        let outcome = tokio::time::timeout_at(self.request.deadline, &mut self.receiver).await;
        let expired = match outcome {
            Ok(Ok(answer)) => return answer,
            Ok(Err(_)) => false,
            Err(_) => true,
        };
        if self.withdraw() {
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
