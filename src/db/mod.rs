//! The measurement databases: [`ResultsDb`] (`.brokkr/results.db`) and
//! `sidecar::SidecarDb` (`.brokkr/sidecar.db`), linked by result UUID.
//! `store` applies the common SQLite policy and upgrades a private copy of
//! older schemas for reads. `run_store` owns cross-file snapshots, run
//! selection and atomic invalidation. `schema` and `migrate` are results.db's DDL and migration
//! steps; `types`, `write`, `query` and `compare` its rows, inserts and
//! queries; `format` the rendering. `historical_qualifier` recognizes
//! historical typed pbfhogg argv for a results.db migration step.

mod compare;
mod format;
mod hotpath;
pub(crate) mod like;
mod migrate;
mod query;
mod run_store;
mod schema;
pub(crate) mod sidecar;
pub(crate) mod store;
mod types;
mod write;

pub(crate) use format::format_wall;
pub use format::{
    DatasetMatcher, Sides, format_compare_with_limit, format_details, format_single_result,
    format_table,
};
pub use hotpath::hotpath_data_from_json;
pub(crate) use query::iteration_walls_are_contiguous;
pub(crate) use run_store::{Resolved, RunId, RunRef, RunSelector, RunStore, delete_runs, recover};
pub use types::{
    Distribution, HotpathData, HotpathFunction, HotpathThread, KvKey, KvPair, KvValue, Percentile,
    Quantity, QueryFilter, RunInvocation, StoredRow, Wall,
};
pub(crate) use types::{KvClass, generate_uuid, short_uuid};
#[cfg(test)]
pub(crate) use types::{RunRow, RunRowBuilder};

/// Handle to the results database.
pub struct ResultsDb {
    conn: rusqlite::Connection,
}

pub(crate) mod paths;

mod historical_qualifier;
