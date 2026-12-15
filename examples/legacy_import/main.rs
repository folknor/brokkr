//! One-off import of the retired per-project typed stores (results.db and
//! sidecar.db) into the bench store, ahead of their removal.
//!
//! Reads the copies staged under `research/HOST/PROJECT/`, dedupes runs by
//! uuid across every file (the results stores are copies of one history;
//! the sidecar stores overlap and differ per host), and publishes one
//! document per run: into a scratch store with `--dry-run PATH`, or to a
//! results server with `--server URL`. Every imported run is a `legacy-`
//! bench, versioned `legacy-import`, dated by its original timestamp.
//!
//! `brokkr run legacy_import -- RESEARCH (--dry-run PATH | --server URL) [--project NAME]`

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]

/// One line in the import log; a failed write is reported, never fatal.
macro_rules! note {
    ($log:expr, $($arg:tt)*) => {
        if let Err(e) = writeln!($log, $($arg)*) {
            eprintln!("legacy_import: import log: {e}");
        }
    };
}

mod document;
mod source;

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use brokkr_bench_store::{Published, RunDocument, Store, wire};

use source::{Staged, text};

enum Target {
    DryRun(Store),
    Server {
        agent: ureq::Agent,
        endpoint: ureq::http::Uri,
    },
}

#[derive(Default)]
struct Tally {
    stored: u64,
    already: u64,
    refused_locally: u64,
    refused: u64,
    conflict: u64,
    failed: u64,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("legacy_import: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = "usage: legacy_import RESEARCH (--dry-run PATH | --server URL) [--project NAME]";
    let research = PathBuf::from(args.first().ok_or(usage)?);
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let only = flag("--project");
    let mut target = if let Some(path) = flag("--dry-run") {
        Target::DryRun(Store::open(Path::new(&path)).map_err(|e| e.to_string())?)
    } else if let Some(url) = flag("--server") {
        let (_, endpoint) = brokkr_results_client::from_base(&url)?;
        let config = ureq::Agent::config_builder()
            .tls_config(brokkr_results_client::tls_config())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(300)))
            .build();
        Target::Server {
            agent: ureq::Agent::new_with_config(config),
            endpoint,
        }
    } else {
        return Err(usage.to_owned());
    };
    let programs = std::fs::canonicalize(&research)
        .map_err(|e| e.to_string())?
        .parent()
        .and_then(Path::parent)
        .ok_or("research must sit in a checkout under Programs")?
        .to_path_buf();
    let mut git = document::Git::new(programs);
    let mut log =
        std::fs::File::create(research.join("import-log.txt")).map_err(|e| e.to_string())?;

    // Results rows: one per uuid, from the copy in the row's own project
    // directory first, then the newest schema, then this host.
    let mut results_files = Vec::new();
    for (path, host, project) in source::staged_files(&research, "results.db") {
        results_files.push(Staged::open(&path, &host, &project)?);
    }
    let local = results_files
        .first()
        .map(|f| f.host.clone())
        .unwrap_or_default();
    // A legacy uuid can name more than one row (both sides of one compare
    // invocation), so a run is its uuid, timestamp, command and wall: the
    // same in every copy. A legacy uuid naming one run keeps it; one shared
    // by several gives each a uuid derived from its identity, and its
    // capture, belonging to no one run, attaches to none.
    let mut by_identity: HashMap<String, (i64, usize, source::Row, String)> = HashMap::new();
    for (idx, file) in results_files.iter().enumerate() {
        if !file.has_table("runs") {
            continue;
        }
        for row in file.rows("SELECT * FROM runs ORDER BY id", [])? {
            let project = text(&row, "project").unwrap_or_else(|| file.project.clone());
            let legacy = text(&row, "uuid").unwrap_or_default().to_ascii_lowercase();
            let identity = format!(
                "{project}|{legacy}|{}|{}|{}|{}",
                text(&row, "timestamp").unwrap_or_default(),
                text(&row, "command").unwrap_or_default(),
                text(&row, "elapsed_ms").unwrap_or_default(),
                text(&row, "elapsed_us").unwrap_or_default()
            );
            let score = i64::from(project == file.project) * 1_000_000
                + file.version * 10
                + i64::from(file.host == "bygg");
            let replace = by_identity
                .get(&identity)
                .is_none_or(|(best, _, _, _)| score > *best);
            if replace {
                by_identity.insert(identity, (score, idx, row, legacy));
            }
        }
    }
    let mut per_legacy: HashMap<String, usize> = HashMap::new();
    for (_, _, _, legacy) in by_identity.values() {
        *per_legacy.entry(legacy.clone()).or_default() += 1;
    }
    // Run uuid to (file, row, legacy uuid whose capture it owns).
    let mut chosen: HashMap<String, (usize, source::Row, Option<String>)> = HashMap::new();
    let mut ambiguous = 0u64;
    for (identity, (_, idx, row, legacy)) in by_identity {
        let unique = per_legacy.get(&legacy) == Some(&1);
        let uuid = if unique {
            document::run_uuid(Some(&legacy), &identity)
        } else {
            ambiguous += 1;
            document::run_uuid(None, &identity)
        };
        chosen.insert(uuid, (idx, row, unique.then_some(legacy)));
    }
    let owned: std::collections::HashSet<String> = per_legacy.keys().cloned().collect();

    // Captures: one per uuid, from the copy with the most samples.
    let mut sidecar_files = Vec::new();
    for (path, host, project) in source::staged_files(&research, "sidecar.db") {
        sidecar_files.push(Staged::open(&path, &host, &project)?);
    }
    let mut captures: HashMap<String, (i64, usize)> = HashMap::new();
    for (idx, file) in sidecar_files.iter().enumerate() {
        for (uuid, samples) in source::capture_index(file)? {
            let score = samples * 10 + i64::from(file.host == local);
            if captures.get(&uuid).is_none_or(|(best, _)| score > *best) {
                captures.insert(uuid, (score, idx));
            }
        }
    }
    println!(
        "{} distinct results runs, {} distinct captures",
        chosen.len(),
        captures.len()
    );

    let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
    let mut undated = 0u64;
    let mut uuids: Vec<&String> = chosen.keys().collect();
    uuids.sort();
    for uuid in uuids {
        let (file_idx, row, legacy) = &chosen[uuid];
        let file = &results_files[*file_idx];
        let project = text(row, "project").unwrap_or_else(|| file.project.clone());
        if only.as_ref().is_some_and(|p| *p != project) {
            continue;
        }
        let run = source::result_run(file, row.clone())?;
        let capture = match legacy
            .as_ref()
            .and_then(|l| captures.get(l).map(|c| (l, c)))
        {
            Some((legacy, (_, idx))) => Some(source::capture(&sidecar_files[*idx], legacy)?),
            None => None,
        };
        let tally = tallies.entry(project.clone()).or_default();
        match document::from_result(uuid, &run, capture.as_ref(), &mut git, &file.project) {
            Ok(doc) => publish(&mut target, &doc, tally, &mut log),
            Err(e) => {
                tally.refused_locally += 1;
                note!(log, "{uuid} {project}: not built: {e}");
            }
        }
    }

    let mut orphans: Vec<(&String, usize)> = captures
        .iter()
        .filter(|(uuid, _)| !owned.contains(*uuid))
        .map(|(uuid, (_, idx))| (uuid, *idx))
        .collect();
    orphans.sort();
    let mut projects: Vec<String> = sidecar_files
        .iter()
        .chain(&results_files)
        .map(|f| f.project.clone())
        .collect();
    projects.sort();
    projects.dedup();
    for (uuid, idx) in orphans {
        let file = &sidecar_files[idx];
        let capture = source::capture(file, uuid)?;
        match document::from_capture(
            uuid,
            &capture,
            &mut git,
            &file.host,
            &file.project,
            &projects,
        ) {
            Ok(Some(doc)) => {
                if only.as_ref().is_some_and(|p| *p != doc.project) {
                    continue;
                }
                let tally = tallies.entry(doc.project.clone()).or_default();
                publish(&mut target, &doc, tally, &mut log);
            }
            Ok(None) => {
                undated += 1;
                note!(
                    log,
                    "{uuid} {}: capture without a date, skipped",
                    file.label()
                );
            }
            Err(e) => {
                note!(log, "{uuid} {}: not built: {e}", file.label());
            }
        }
    }

    println!("project      stored  already  refused-local  refused  conflict  failed");
    for (project, t) in &tallies {
        println!(
            "{project:<12} {:>6}  {:>7}  {:>13}  {:>7}  {:>8}  {:>6}",
            t.stored, t.already, t.refused_locally, t.refused, t.conflict, t.failed
        );
    }
    println!("undated captures skipped: {undated}");
    println!("runs given a derived uuid (legacy uuid shared by several runs): {ambiguous}");
    println!("details: {}", research.join("import-log.txt").display());
    Ok(())
}

fn publish(target: &mut Target, doc: &RunDocument, tally: &mut Tally, log: &mut std::fs::File) {
    if let Err(e) = doc.validate().and_then(|()| doc.validate_sidecar_budget()) {
        tally.refused_locally += 1;
        note!(
            log,
            "{} {} {}: refused locally: {e}",
            doc.uuid,
            doc.project,
            doc.bench
        );
        return;
    }
    match target {
        Target::DryRun(store) => match store.publish(doc) {
            Ok(Published::Stored) => tally.stored += 1,
            Ok(Published::AlreadyStored) => tally.already += 1,
            Err(e) => {
                tally.refused += 1;
                note!(log, "{} {} {}: {e}", doc.uuid, doc.project, doc.bench);
            }
        },
        Target::Server { agent, endpoint } => {
            let body = match serde_json::to_vec(&wire::publication(doc)) {
                Ok(body) => body,
                Err(e) => {
                    tally.refused_locally += 1;
                    note!(log, "{} {}: encode: {e}", doc.uuid, doc.project);
                    return;
                }
            };
            for attempt in 1..=4 {
                match post(agent, endpoint, &body) {
                    Ok(Published::Stored) => {
                        tally.stored += 1;
                        return;
                    }
                    Ok(Published::AlreadyStored) => {
                        tally.already += 1;
                        return;
                    }
                    Err((kind, message, retry)) => {
                        if retry && attempt < 4 {
                            std::thread::sleep(Duration::from_secs(2 * attempt));
                            continue;
                        }
                        match kind.as_str() {
                            "refused" => tally.refused += 1,
                            "conflict" => tally.conflict += 1,
                            _ => tally.failed += 1,
                        }
                        note!(
                            log,
                            "{} {} {}: {kind}: {message}",
                            doc.uuid,
                            doc.project,
                            doc.bench
                        );
                        return;
                    }
                }
            }
        }
    }
}

fn post(
    agent: &ureq::Agent,
    endpoint: &ureq::http::Uri,
    body: &[u8],
) -> Result<Published, (String, String, bool)> {
    let response = agent
        .post(endpoint.clone())
        .header(wire::PROTOCOL_HEADER, wire::PROTOCOL_VERSION.to_string())
        .header("content-type", "application/json")
        .send(body)
        .map_err(|e| ("transport".to_owned(), e.to_string(), true))?;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .with_config()
        .limit(64 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| ("transport".to_owned(), e.to_string(), true))?;
    if status == 200
        && let Ok(wire::Answer::Published(ack)) = serde_json::from_slice::<wire::Answer>(&bytes)
    {
        return Ok(ack.outcome);
    }
    if let Some(failure) = wire::Failure::decode(&bytes) {
        let retry = failure.classify_attempt().retry;
        return Err((failure.kind.clone(), failure.message.clone(), retry));
    }
    Err((
        format!("http {status}"),
        String::from_utf8_lossy(&bytes).chars().take(300).collect(),
        status >= 500 || status == 408 || status == 429,
    ))
}
