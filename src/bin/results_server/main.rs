//! `brokkr-results-server`: the bench store with a network layer in front.
//!
//! `serve`: one process owns one SQLite file (`--db`). It binds `--listen`,
//! takes an exclusive lock beside the file, opens and migrates it through
//! the store's own open, and serves `brokkr_bench_store::wire` over HTTP/1.1. Store
//! requests run on one worker thread that alone holds the
//! connection, so every write is serial under `BEGIN IMMEDIATE`. Nothing
//! deployment-specific is compiled in: the file and the address are always
//! given, and who can reach the address is the network's business (no
//! application auth). `deploy` (`deploy.rs`) restarts the server a host
//! declares and confirms it runs this build, by the executable digest its
//! identity route reports (`identity.rs`).
//!
//! Self-contained: it links none of the brokkr binary's modules, and the
//! brokkr code it shares comes from workspace crates. The store is `brokkr-bench-store`; diagnostics render
//! paths through `brokkr-paths` without a project anchor; the identity route
//! reads the build stamp through `brokkr-build-stamp`; deploy reads its
//! declaration through `brokkr-fs-regular`; and the values it enforces are
//! `brokkr-server-policy`'s catalogues, which the CLI's policy index also
//! renders. `reference/results-server.md` is how it is built;
//! `docs/results-server.md` how to run it.

mod deploy;
mod http;
mod identity;
mod owner;
mod worker;

#[cfg(test)]
mod deploy_tests;
#[cfg(test)]
mod tests;
// The server is a bin of the root package, at the checkout root.
#[cfg(test)]
brokkr_test_scratch::declare!(SCRATCH, root = ".");

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use clap::{Parser, Subcommand};

use brokkr_bench_store::wire;
use brokkr_server_policy::limits;

/// The bench store over HTTP.
#[derive(Debug, Parser)]
// The clap name follows the binary; the wire keeps a fixed server
// identifier deploy compares.
#[command(name = env!("CARGO_BIN_NAME"), version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Serve the bench store over HTTP.
    Serve(ServeArgs),
    /// Restart this host's server, if ~/.config/brokkr-results-server/deploy.toml
    /// declares one, and confirm it answers with this build; nothing, and
    /// success, on a host without that file.
    Deploy,
}

#[derive(Debug, clap::Args)]
struct ServeArgs {
    /// The SQLite file to own: an absolute path, created with its directory
    /// if missing. It must be on a local filesystem and belong to this server
    /// alone.
    #[arg(long, value_name = "PATH")]
    db: PathBuf,
    /// The address to listen on, such as a loopback port a TLS proxy
    /// forwards to.
    // The operator chooses the bind address explicitly. It has to match
    // the host's proxy and deploy declaration.
    #[arg(long, value_name = "ADDR")]
    listen: SocketAddr,
}

/// The HTTP and admission bounds. A client attempt outlasts
/// `connection` (`wire::CONNECTION_DEADLINE`, which brokkr's client
/// reads too) so it sees the server's own answer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Open connections; one past this is closed unanswered.
    pub(crate) connections: usize,
    /// Requests admitted to read their body, queued or running; one past
    /// this is answered `busy` without its body being read.
    pub(crate) in_flight: usize,
    /// Admitted request bytes across every admitted request, by declared
    /// length. Bounds what is admitted, not what decoding allocates.
    pub(crate) budget_bytes: u64,
    /// The largest body one request may declare.
    pub(crate) max_request_bytes: u64,
    /// Jobs waiting for the worker.
    pub(crate) queue: usize,
    /// From accepting a connection to its request head being read.
    pub(crate) head: Duration,
    pub(crate) head_buffer_bytes: usize,
    pub(crate) reservation_unit: u64,
    pub(crate) accept_retry: Duration,
    /// From admission to the whole body being read.
    pub(crate) body: Duration,
    /// How long a request waits for the worker to answer it. Bounds the
    /// wait, not the work: a running job holds the worker until it ends.
    pub(crate) wait: Duration,
    /// Space in the connection budget for writing the answer.
    pub(crate) egress: Duration,
    /// The whole connection, head to the last byte written.
    pub(crate) connection: Duration,
}

impl Limits {
    pub(crate) const DEFAULT: Self = Self {
        connections: limits::DEFAULT_CONNECTIONS,
        in_flight: limits::DEFAULT_IN_FLIGHT,
        budget_bytes: limits::DEFAULT_BUDGET_BYTES,
        max_request_bytes: wire::MAX_REQUEST_BYTES,
        queue: limits::DEFAULT_QUEUE,
        head: limits::DEFAULT_HEAD,
        head_buffer_bytes: limits::DEFAULT_HEAD_BUFFER_BYTES,
        reservation_unit: limits::DEFAULT_RESERVATION_UNIT,
        accept_retry: limits::DEFAULT_ACCEPT_RETRY,
        body: limits::DEFAULT_BODY,
        wait: limits::DEFAULT_WAIT,
        egress: limits::DEFAULT_EGRESS,
        connection: wire::CONNECTION_DEADLINE,
    };

    const fn phases_fit_connection(self) -> bool {
        let phases = self.head.as_nanos() + self.body.as_nanos() + self.wait.as_nanos();
        !self.egress.is_zero() && phases + self.egress.as_nanos() <= self.connection.as_nanos()
    }

    fn validate(self) -> Result<usize, String> {
        if !self.phases_fit_connection() {
            return Err("request phases and egress exceed the connection budget".into());
        }
        // Hyper's HTTP/1 builder requires at least 8 KiB.
        if self.head_buffer_bytes < 8192 || self.accept_retry.is_zero() || self.queue == 0 {
            return Err("invalid request head, accept retry, or queue limit".into());
        }
        let max_permits = tokio::sync::Semaphore::MAX_PERMITS;
        let valid_budget = self
            .budget_bytes
            .checked_div(self.reservation_unit)
            .and_then(|units| usize::try_from(units).ok())
            .filter(|&units| (1..=max_permits).contains(&units));
        let budget = valid_budget.ok_or("invalid byte reservation budget")?;
        let request_units = u32::try_from(
            self.max_request_bytes
                .div_ceil(self.reservation_unit)
                .max(1),
        )
        .ok()
        .and_then(|units| usize::try_from(units).ok());
        if self.connections > max_permits
            || self.in_flight > max_permits
            || usize::try_from(self.max_request_bytes).is_err()
            || request_units.is_none_or(|units| units > budget)
        {
            return Err("admission limit exceeds its capacity".into());
        }
        Ok(budget)
    }
}

const _: () = assert!(Limits::DEFAULT.phases_fit_connection());

const LOG_QUEUE_LINES: usize = 256;
static SERVE_LOG: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();

/// The standalone executable owns diagnostic framing. Reporting is best
/// effort so a stream error cannot change the serve or deploy outcome.
fn report(mut out: impl io::Write, message: &str) {
    if writeln!(out, "brokkr-results-server: {message}").is_ok() {
        out.flush().ok();
    }
}

pub(crate) fn deploy_notice(message: &str) {
    report(io::stdout().lock(), message);
}

fn start_log() -> Result<(), String> {
    let (send, receive) = mpsc::sync_channel::<String>(LOG_QUEUE_LINES);
    std::thread::Builder::new()
        .name("results-server-log".into())
        .spawn(move || {
            for message in receive {
                report(io::stderr().lock(), &message);
            }
        })
        .map_err(|error| format!("cannot start the diagnostic writer: {error}"))?;
    SERVE_LOG
        .set(send)
        .map_err(|_| "the diagnostic writer is already running".into())
}

/// Queue one stderr line without waiting for a blocked journal or full queue.
pub(crate) fn log(message: &str) {
    if let Some(send) = SERVE_LOG.get() {
        send.try_send(message.to_owned()).ok();
    }
}

fn main() -> ExitCode {
    let ran = match Cli::parse().command {
        Cmd::Serve(args) => serve(&args),
        Cmd::Deploy => deploy::run().map_err(|message| format!("deploy: {message}")),
    };
    match ran {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            report(io::stderr().lock(), &message);
            ExitCode::FAILURE
        }
    }
}

fn serve(args: &ServeArgs) -> Result<(), String> {
    let limits = Limits::DEFAULT;
    let budget = limits.validate()?;
    start_log()?;
    let identity = identity::for_serve(brokkr_build_stamp::own_stamp);
    // Tokio sizes its I/O pool. The store runs on one dedicated worker.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the async runtime: {e}"))?;
    let io_workers = runtime.metrics().num_workers();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(args.listen)
            .await
            .map_err(|e| format!("cannot listen on {}: {e}", args.listen))?;
        let bound = listener
            .local_addr()
            .map_err(|e| format!("cannot read the listening address: {e}"))?;
        // A bind failure must leave the database, its directory and lock
        // untouched. Start answering only after the store is ready.
        let owned = owner::own(&args.db)?;
        let path = brokkr_paths::path(&owned.path).to_string();
        let (queue, worker_gone) = worker::start(owned, limits.queue)?;
        log(&format!(
            "serving {path} on {bound}, protocol {}",
            wire::PROTOCOL_VERSION
        ));
        log(&format!(
            "serve limits: {limits:?}; byte reservation permits: {budget}; I/O workers: {io_workers}"
        ));
        let shared = Arc::new(http::Shared::new(limits, budget, queue, identity));
        http::serve(listener, shared, worker_gone, std::future::pending()).await
    })
}
