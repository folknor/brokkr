//! The bench store: every attempted script-bench run, with its iterations,
//! their children and each child's full sidecar evidence, in one SQLite file.
//!
//! This crate depends only on rusqlite, serde, serde_json, toml, xxhash-rust
//! and the brokkr-policy, brokkr-sqlite and brokkr-cargo-flags crates, so
//! brokkr and the results server share the same document, validation,
//! migration chain and transaction. Path resolution, directory creation and credential
//! redaction stay with the caller.
//!
//! Two write kinds, each in one `BEGIN IMMEDIATE` transaction whose request
//! id is a client uuid: a uuid already stored is answered from what was
//! stored when the requests are equal and refused when they differ, and the
//! lookup, comparison and insert share the transaction. [`Store::publish`]
//! takes a whole [`RunDocument`], its run uuid the request id;
//! [`Store::mark`] appends a [`MarkRequest`] (a retirement, invalidation or
//! rename, or an undo of one) beside the runs, never editing one. Readers open the store
//! without creating it ([`Store::open_read_only`]) and list runs through
//! [`RunFilter`]. A results server answers the same calls over HTTP through
//! [`wire`]. `reference/bench-store.md` is the contract.

mod document;
pub use document::{CaptureStatus, DOCUMENT_POLICIES, REPORT_BYTES, RUN_REPORT_BYTES, report_len};
mod error;
mod list;
mod marks;
#[cfg(test)]
mod marks_tests;
mod pairing;
pub use pairing::without_stop_procedure;
mod read;
mod schedule;
pub use schedule::SCHEDULE_POLICIES;
/// The schema written by the complete migration chain.
pub const SCHEMA_VERSION: usize = schema::MIGRATIONS.len();
mod schema;
mod sql_codec;
#[cfg(test)]
mod store_tests;
mod summary;
pub mod wire;
#[cfg(test)]
mod wire_tests;
mod write;

#[cfg(test)]
brokkr_test_scratch::declare!(SCRATCH, root = "../..");

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

pub use document::{
    BoundParam, Build, CACHE_PROCEDURE, CacheFile, CacheMode, CachePreparation, CaptureOutcome,
    Cell, Child, ChildBootInterval, ChildEnding, Clock, ClockCalibration, ClockKind, Conditions,
    Cursor, DOCUMENT_FORMAT, Delivery, Device, DeviceCounters, DeviceLayer, Evidence, Executable,
    ExecutableIdentity, HostTrace, HotpathCapture, Iteration, IterationOutcome, LfsPointer,
    LockSource, Lockfile, Loss, Measurement, PRODUCER_CLOCKS_MAX, PairingClass, ParamValue,
    Placement, PreviousCommand, ProducerClock, ProducerReport, RESET_TRIM_V1, Reading, Record,
    ReportUnknown, Reset, ResetStage, ResolvedBuild, RunDocument, RunOutcome, Rustflags,
    STDERR_RUN_BYTES, STDERR_TAIL_BYTES, STOP_MARKER_V1, Sample, SidecarCounts, SinkEnd,
    StderrCapture, StderrTail, StopWall, imported,
};
pub use error::StoreError;
pub use list::{ParamMatch, RunFilter, Selection, StoredRun};
pub use marks::{Mark, MarkOrigin, MarkRequest, MarkView, Marked, Revision};
pub use schedule::{Axis, MAX_ROUNDS, MAX_SLOTS, Phase, Plan, Schedule, Slot, position};
pub use summary::{Metric, RunResult, RunSummary, SUMMARY_RUNS, Scheduled};

brokkr_policy::declare! {
    pub STORE_POLICIES in "crates/bench-store/src/lib.rs" {
        /// The depth allowed for records and hotpath reports. This leaves room for
        /// document nesting within the reader's JSON parser depth limit of 128.
        pub const MAX_RECORD_DEPTH: Count(usize) = 64;
        "Stored bench record depth cap";
    }
}

/// Test a full lowercase run/request UUID before using it as an identifier.
pub fn valid_uuid(uuid: &str) -> bool {
    document::is_lower_hex(uuid, &[32])
}

/// What a publication did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Published {
    /// The run is new and now stored.
    Stored,
    /// The run was already stored with this exact content: a retry of a
    /// write that landed.
    AlreadyStored,
}

/// An open bench store.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open or create the store at `path`; its directory must exist. An older
    /// schema is migrated; a newer one, a foreign file or a filesystem
    /// without WAL is refused.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Ok(Self {
            conn: schema::open(path)?,
        })
    }

    /// Open an existing store for writing without creating it: `None` when
    /// there is no file at `path`. Migrated and refused as by [`Store::open`].
    pub fn open_existing(path: &Path) -> Result<Option<Self>, StoreError> {
        Ok(schema::open_existing(path)?.map(|conn| Self { conn }))
    }

    /// Publish one attempted run, whole or not at all.
    pub fn publish(&mut self, doc: &RunDocument) -> Result<Published, StoreError> {
        // Validation follows the lookup: a stored run is answered by
        // equality, so an exact replay stays `AlreadyStored` after a
        // publication-only check tightens. The transaction keeps a new
        // document's validation and insert one step.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<i64> = tx
            .query_row("SELECT id FROM runs WHERE uuid = ?1", [&doc.uuid], |row| {
                row.get(0)
            })
            .optional()?;
        if existing.is_some() {
            let stored = read::load(&tx, &doc.uuid)?
                .ok_or_else(|| StoreError::Failed("a stored run vanished mid-read".to_owned()))?;
            // Dropping the transaction rolls back a read-only transaction.
            return if &stored == doc {
                Ok(Published::AlreadyStored)
            } else {
                Err(StoreError::Conflict {
                    uuid: doc.uuid.clone(),
                })
            };
        }
        doc.validate()?;
        write::insert(&tx, doc)?;
        tx.commit()
            .map_err(|e| StoreError::CommitUncertain(e.to_string()))?;
        Ok(Published::Stored)
    }

    /// Open an existing store for reading without creating it: `None` when
    /// there is no file at `path`. An older schema is migrated first; a
    /// newer one or a foreign file is refused, as by [`Store::open`].
    pub fn open_read_only(path: &Path) -> Result<Option<Self>, StoreError> {
        Ok(schema::open_read_only(path)?.map(|conn| Self { conn }))
    }

    /// The run stored under `uuid` whole, with what the store derived from
    /// it.
    pub fn run(&self, uuid: &str) -> Result<Option<StoredRun>, StoreError> {
        read::load_run(&self.conn, uuid)
    }

    /// The summaries of a leading part of `uuids`, in that order, each with
    /// its result's `record.kv` entry `metric` when one is asked for. The
    /// read stops at a bound on runs and one on size, and at a uuid the store
    /// does not hold; it answers none only when that is the first.
    pub fn summaries(
        &self,
        uuids: &[String],
        metric: Option<&str>,
    ) -> Result<Vec<RunSummary>, StoreError> {
        summary::summaries(&self.conn, uuids, metric)
    }

    /// The plan a [`Scheduled`] run refers to.
    pub fn plan(&self, id: i64) -> Result<Option<Plan>, StoreError> {
        read::load_plan(&self.conn, id)
    }

    /// The uuids `filter` selects, newest first by start time, then uuid, at
    /// revision `at` (the current one when `None`), with the revision and the
    /// project's marks in effect at it.
    pub fn select(
        &self,
        filter: &RunFilter,
        at: Option<Revision>,
    ) -> Result<Selection, StoreError> {
        list::select(&self.conn, filter, at)
    }

    /// Append one mark request, or answer its replay.
    pub fn mark(&mut self, request: &MarkRequest) -> Result<Marked, StoreError> {
        marks::append(&mut self.conn, request)
    }

    /// Every mark request of `project`, in the order they applied.
    pub fn marks(&self, project: &str) -> Result<Vec<MarkRequest>, StoreError> {
        marks::log(&self.conn, project, i64::MAX)
    }

    /// Whether `project` has any stored run, whatever its outcome.
    pub fn has_runs(&self, project: &str) -> Result<bool, StoreError> {
        list::has_runs(&self.conn, project)
    }

    /// Runs of other projects whose uuid starts with `prefix`, as
    /// `(uuid, project)`.
    pub fn elsewhere(
        &self,
        project: &str,
        prefix: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        list::elsewhere(&self.conn, project, prefix)
    }

    /// Whether the connection is inside a transaction. A long-lived owner
    /// checks this after every operation: one left open by a failed
    /// rollback would poison every later request.
    pub fn in_transaction(&self) -> bool {
        !self.conn.is_autocommit()
    }
}

/// Each shipped migration step's xxh3-128, in chain order. A step's text
/// never changes once shipped: a schema change is a new step, and its hash
/// is appended here.
#[cfg(test)]
const SHIPPED_STEPS: &[&str] = &[
    "b9c408fb4eb3abd989cb949079736110",
    "b55bb417cdff92577ede441700a98333",
    "03cc48a74e55e5047728ea5f3bf15e06",
    "ec1a827868cc9bd5b45b3e34d43f397d",
    "bddf3dd75a32b844ae1d0325e4e864fd",
    "7b89417927c1c50bf88fd689361526d5",
    "daddc35349945664a22f0326bfbdecf2",
    "005a3850e0bf5c516cd15163877bd529",
    "eecc78b71fb2120a1b8426973e4bffc3",
    "e0ba0dde66f541a52d4d43f90c8e1b72",
    "f9d7fcd7d7602a41fdb62258218ba5f3",
    "b0acbce9c93771d0585279e262af7e74",
    "4f9b7d11765333857749524fad239886",
    "467eec9e51c35c71d56adf56d732aa97",
    "fc9de35ad223c3a7f68578f09b9d62e3",
    "e11af4a924d7d0f41078d09ec1d86cd5",
    "40092c04ebfea96475b332656b3a5676",
    "b83e5499a8d326189eb9fbec43e9b72c",
    "9a2d8058a5435f41f75a6942df0da443",
];

#[cfg(test)]
mod frozen {
    #[test]
    fn shipped_migration_steps_never_change() {
        let actual: Vec<String> = super::schema::MIGRATIONS
            .iter()
            .map(|step| format!("{:032x}", xxhash_rust::xxh3::xxh3_128(step.as_bytes())))
            .collect();
        assert_eq!(
            actual,
            super::SHIPPED_STEPS,
            "a shipped step changed or a new one was not recorded: change the schema by appending a step"
        );
    }
}
