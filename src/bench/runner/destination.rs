//! Publish each run to the selected store and report its result and lookup ID.

use crate::bench::document_budget;
use crate::error::DevError;
use crate::output;
use crate::output::ConsoleSession;
use crate::project::Detection;
use brokkr_bench_store as store;
use std::path::PathBuf;
use std::time::Duration;

/// Publish one arm's run and report it. An error stops the invocation: a
/// publish that failed, or an interrupted arm. An arm that failed, its build
/// or worktree included, is reported and does not stop the rest.
pub(super) fn publish_arm(
    console: &ConsoleSession,
    destination: &mut Destination,
    document: &store::RunDocument,
    shown: &str,
    took: Duration,
) -> Result<(), DevError> {
    // Report the cause once, even if publishing later fails or has to wait.
    // The run is not stored yet, so its id is whole.
    if let store::RunOutcome::Failed { reason } = &document.outcome {
        console.error(&format!(
            "bench {shown} failed: {reason} (run {})",
            document.uuid
        ));
    }
    destination.target.publish(console, document)?;
    // Even an interrupted or over-budget run can now be retrieved.
    destination.published = true;
    destination.ids.stored(&document.uuid);
    report(
        console,
        document,
        destination.ids.short(&document.uuid),
        shown,
        &destination.target.shown(),
        took,
    );
    if matches!(document.outcome, store::RunOutcome::Interrupted) {
        return Err(DevError::Interrupted);
    }
    if matches!(&document.outcome, store::RunOutcome::Failed { reason } if reason == document_budget::REASON)
    {
        return Err(DevError::Refused(format!(
            "bench {shown}: {}",
            document_budget::REASON
        )));
    }
    Ok(())
}

/// Where a run is published: the local bench store, or the results server
/// the user-wide config names.
pub(super) struct Destination {
    target: StoreTarget,
    pub(super) published: bool,
    /// The project's runs before this invocation, and those it published. A
    /// run another client published meanwhile is not among them, so a short
    /// id can already be ambiguous when it is printed, but names no other
    /// run. Asking again after each run would put that exchange between
    /// measured cells.
    ids: crate::bench::run_ids::RunIds,
}

impl Destination {
    pub(super) fn open(console: &ConsoleSession, detection: &Detection) -> Result<Self, DevError> {
        let target = StoreTarget::open(console, &detection.config)?;
        let project = detection.project.name();
        // Only how ids print rests on this read, so its failure stops nothing.
        let ids = target
            .select(store::RunFilter {
                project: project.to_owned(),
                hidden: true,
                ..store::RunFilter::default()
            })
            .map(|uuids| crate::bench::run_ids::RunIds::new(project, &uuids))
            .unwrap_or_default();
        Ok(Self {
            target,
            published: false,
            ids,
        })
    }

    /// The short form of a new invocation's id, read before it has any run.
    pub(super) fn short_invocation(&self, project: &str, id: &str) -> String {
        crate::bench::run_ids::short_invocation(id, &[], |prefix| {
            self.target.select(store::RunFilter {
                project: project.to_owned(),
                hidden: true,
                invocation_prefix: Some(prefix.to_owned()),
                ..store::RunFilter::default()
            })
        })
        .unwrap_or_else(|| id.to_owned())
    }
}

enum StoreTarget {
    Local {
        store: store::Store,
        path: PathBuf,
    },
    Remote {
        client: crate::bench::remote::Client,
        outbox: crate::bench::outbox::Outbox,
    },
}

impl StoreTarget {
    // Dry runs skip this: SQLite can create or migrate the store, and a
    // server identity response can't establish that it will accept a write.
    fn open(console: &ConsoleSession, config: &crate::config::DevConfig) -> Result<Self, DevError> {
        if let Some(server) = &config.results_server {
            let client = crate::bench::remote::Client::new(server)?;
            client.probe(console)?;
            return Ok(Self::Remote {
                client,
                outbox: crate::bench::outbox::Outbox::open()?,
            });
        }
        let path = crate::bench::evidence::store_path()?;
        Ok(Self::Local {
            store: crate::bench::evidence::open_store(&path)?,
            path,
        })
    }

    /// The runs `filter` selects now, `None` when the store cannot say.
    fn select(&self, filter: store::RunFilter) -> Option<Vec<String>> {
        match self {
            Self::Local { store, .. } => Some(store.select(&filter, None).ok()?.uuids),
            Self::Remote { client, .. } => {
                let request = store::wire::Request::Select { filter, at: None };
                match client.request(&request).ok()? {
                    store::wire::Answer::Selected(selection) => Some(selection.uuids),
                    _ => None,
                }
            }
        }
    }

    fn shown(&self) -> String {
        match self {
            Self::Local { path, .. } => output::path(path).to_string(),
            Self::Remote { client, .. } => format!("results server {}", client.shown()),
        }
    }

    /// Publish `document`, latching uncertainty: once an attempt's outcome
    /// is unknown, only a success settles it (`crate::bench::publication`).
    fn publish(
        &mut self,
        console: &ConsoleSession,
        document: &store::RunDocument,
    ) -> Result<(), DevError> {
        document.validate_sidecar_budget().map_err(|error| {
            DevError::Internal(format!(
                "bench run {} was not stored: {error}",
                document.uuid
            ))
        })?;
        match self {
            Self::Local { store, path } => {
                let place = output::path(path).to_string();
                crate::bench::publication::publish(
                    console,
                    &document.uuid,
                    &place,
                    crate::bench::publication::Policy::LOCAL,
                    |_| {
                        let published = store.publish(document);
                        crate::bench::publication::local_attempt(published.as_ref().map(drop))
                    },
                )
            }
            Self::Remote { client, outbox } => outbox.publish(console, client, document),
        }
    }
}

/// The run's one result line, never quiet-suppressed: its uuid is the only
/// handle `brokkr results` finds it by.
fn report(
    console: &ConsoleSession,
    document: &store::RunDocument,
    id: &str,
    shown: &str,
    place: &str,
    took: Duration,
) {
    let outcome = match &document.outcome {
        store::RunOutcome::Completed => {
            let best = document.result_wall_us().map_or_else(String::new, |us| {
                format!(
                    ", best {} of {}{}",
                    output::format_duration(std::time::Duration::from_micros(
                        u64::try_from(us).unwrap_or(0)
                    )),
                    document.iterations.len(),
                    if document.child_measured() {
                        " (measured call)"
                    } else {
                        ""
                    }
                )
            });
            format!("completed{best}")
        }
        store::RunOutcome::Failed { .. } => "failed".to_owned(),
        store::RunOutcome::Interrupted => "interrupted".to_owned(),
    };
    console.result_msg(&format!(
        "bench {shown}: run {id} {outcome}{} in {} ({}); `brokkr results {id}` shows it",
        if document.dirty { ", dirty tree" } else { "" },
        output::format_duration(took),
        place,
    ));
}
