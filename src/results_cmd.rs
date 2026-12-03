//! Implementation of the `results` command - query the results DB and render
//! rows as a compact table (or as a detailed block when a UUID prefix
//! resolves to a single row). Script-bench runs are delegated to
//! `bench::results`.
//! Report values go to stdout. Notices such as empty matches and sidecar
//! hints go through the console and use stderr in this command.

use crate::output::ConsoleSession;
use std::path::Path;

use crate::bench::results::{BenchFilter, BenchReader, Lookup};
use crate::config::{self, DevConfig};
use crate::db;
use crate::db::DatasetMatcher;
use crate::db::paths::{results_db_path, sidecar_db_path};
use crate::error::DevError;
use crate::hotpath_fmt;
use crate::output;
use crate::request::{ResultsQuery, ResultsView};

/// Render a detail-style result view. When the result set is exactly
/// one row, use the new labelled-block layout via
/// `db::format_single_result` - no compact table header, multi-line
/// cli_args, brokkr_args surfaced, sidecar hint folded in as a field.
/// When the result set has multiple rows (a UUID prefix that matched
/// many), fall back to `format_table` + per-row `format_details`.
fn render_single_or_multi(
    console: &ConsoleSession,
    rows: &[db::StoredRow],
    sidecar_ids: &std::collections::BTreeSet<String>,
    top: usize,
    matcher: &DatasetMatcher,
    force_table: bool,
) -> Result<(), DevError> {
    let has_sidecar = |uuid: &str| sidecar_ids.contains(uuid);

    if rows.len() == 1 && !force_table {
        let row = &rows[0];
        let block = db::format_single_result(row, has_sidecar(&row.uuid));
        console.try_data_stdout(&block)?;
        if let Some(ref hotpath) = row.hotpath
            && let Some(report) = hotpath_fmt::format_hotpath_report(hotpath, top)
        {
            console.try_data_stdout(&format!("\n{report}"))?;
        }
        return Ok(());
    }

    // One stored group (a retired library measurement's): its rows share one
    // uuid, and each is shown whole, the scenario's first, iterations and
    // provenance included.
    if !force_table && rows.len() > 1 && rows.iter().all(|r| r.uuid == rows[0].uuid) {
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                console.try_data_stdout("")?;
            }
            console.try_data_stdout(&db::format_single_result(row, has_sidecar(&row.uuid)))?;
        }
        if let Some(comparison) = format_library_cli_comparison(rows) {
            console.try_data_stdout(&format!("\n{comparison}"))?;
        }
        return Ok(());
    }

    // Multi-row result set - keep the compact table + per-row details.
    let table = db::format_table(rows, matcher);
    console.try_data_stdout(&table)?;
    for row in rows {
        let details = db::format_details(row);
        if !details.is_empty() {
            console.try_data_stdout(&format!("\n{details}"))?;
        }
        if let Some(ref hotpath) = row.hotpath
            && let Some(report) = hotpath_fmt::format_hotpath_report(hotpath, top)
        {
            console.try_data_stdout(&format!("\n{report}"))?;
        }
    }
    // One hint for the whole set, naming the rows it applies to.
    let with_sidecar: Vec<&str> = rows
        .iter()
        .filter(|r| has_sidecar(&r.uuid))
        .map(|r| r.uuid.as_str())
        .collect();
    if !with_sidecar.is_empty() {
        console.sidecar_msg(&format!(
            "sidecar data for {}: use `brokkr sidecar <id>` ({})",
            with_sidecar.join(", "),
            crate::sidecar_cmd::view_selector_hint(),
        ));
    }
    Ok(())
}

/// Reconstruct the retired library command's comparison from its stored rows.
fn format_library_cli_comparison(rows: &[db::StoredRow]) -> Option<String> {
    let mut cli_rows = rows.iter().filter_map(|row| {
        let command = row.command.strip_suffix("/cli")?;
        let interval = library_metadata(row, "library.cli_interval")?;
        Some((row, command, interval))
    });
    let (cli, command, interval) = cli_rows.next()?;
    let mut call_rows = rows.iter().filter(|row| row.command == command);
    let call = call_rows.next()?;
    if cli_rows.next().is_some() || call_rows.next().is_some() {
        return None;
    }

    let walls_us = |row: &db::StoredRow| {
        row.iterations
            .iter()
            .map(|&(_, w)| w.micros().unwrap_or_else(|| w.ms().saturating_mul(1_000)))
            .collect::<Vec<_>>()
    };
    let library_us = walls_us(call);
    let cli_us = walls_us(cli);
    let call_name = command.rsplit('/').next().unwrap_or(command);
    let meta = |key| library_metadata(cli, key).map(ToString::to_string);
    let prep = meta("library.prep").unwrap_or_else(|| "dataset-page-cache-v1".to_owned());
    let mut lines = vec![
        format!(
            "library vs CLI, call {call_name}: library first, each after {prep} preparation; \
             the CLI interval ({interval}) includes option handling, output and scratch setup, \
             process policy, publication and the printed summary"
        ),
        library_arm("library", &library_us),
        library_arm("CLI", &cli_us),
    ];
    let paired_ratio = if db::iteration_walls_are_contiguous(&cli.iterations)
        && db::iteration_walls_are_contiguous(&call.iterations)
    {
        library_paired_ratio(&library_us, &cli_us)
    } else {
        Err("an arm has incomplete iteration walls".to_owned())
    };
    let ratio = match paired_ratio {
        Ok(ratio) => format!("{ratio:.3}"),
        Err(reason) => format!("unavailable, {reason}"),
    };
    lines.push(format!(
        "  CLI/library, median of the paired ratios: {ratio}"
    ));
    let library_build = meta("library.build").unwrap_or_else(|| "not recorded".to_owned());
    let cli_build =
        meta("library.cli_build").unwrap_or_else(|| "release, default features".to_owned());
    lines.push(format!(
        "  builds   harness {library_build}, CLI {cli_build}"
    ));
    if let Some(policy) = meta("library.policy_differences").filter(|value| !value.is_empty()) {
        lines.push(format!("  declared policy differences: {policy}"));
    }
    Some(lines.join("\n"))
}

fn library_metadata<'a>(row: &'a db::StoredRow, key: &str) -> Option<&'a db::KvValue> {
    row.kv
        .iter()
        .find(|pair| pair.class() == db::KvClass::Metadata && pair.key.name() == key)
        .map(|pair| &pair.value)
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    let upper = *values.get(middle)?;
    Some(if values.len().is_multiple_of(2) {
        f64::midpoint(values[middle - 1], upper)
    } else {
        upper
    })
}

#[allow(clippy::cast_precision_loss)]
fn library_arm(label: &str, values_us: &[i64]) -> String {
    let mut ms: Vec<_> = values_us.iter().map(|&us| us as f64 / 1_000.0).collect();
    match median(&mut ms) {
        Some(middle) => format!(
            "  {label:<8} min {:.3} ms, median {middle:.3} ms over {}",
            ms[0],
            output::count(ms.len(), "process"),
        ),
        None => format!("  {label:<8} no sample"),
    }
}

#[allow(clippy::cast_precision_loss)]
fn library_paired_ratio(library: &[i64], cli: &[i64]) -> Result<f64, String> {
    if library.len() != cli.len() {
        return Err(format!(
            "the arms have {} and {} samples",
            library.len(),
            cli.len(),
        ));
    }
    let ratios = library.iter().zip(cli).enumerate().map(|(i, (&a, &b))| {
        if a <= 0 || b <= 0 {
            Err(format!("pair {i} has a non-positive reading"))
        } else {
            Ok(b as f64 / a as f64)
        }
    });
    median(&mut ratios.collect::<Result<Vec<_>, _>>()?).ok_or_else(|| "no pairs".to_owned())
}

#[allow(
    clippy::too_many_lines,
    reason = "Keep UUID and ordinary query routing together."
)]
pub(crate) fn cmd_results(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    project_root: &Path,
    q: &ResultsQuery,
) -> Result<(), DevError> {
    let db_path = results_db_path(project_root);
    let sidecar_path = sidecar_db_path(project_root);
    let matcher = DatasetMatcher::new(config::all_dataset_keys(dev_config));
    if let ResultsView::Uuid { prefix } = &q.view {
        db::like::require_prefix(prefix, "uuid")?;
    }

    // The per-user bench store holds this project's script-bench runs,
    // locally or on the configured results server. One that exists but cannot
    // be read, or a server that cannot be reached, fails the command like an
    // unreadable results.db would: an unanswerable query is not an empty
    // answer.
    let bench_filter = bench_filter(q);
    let bench = if bench_filter.excluded {
        None
    } else {
        BenchReader::open(&q.project, dev_config.results_server.as_ref())?
    };
    // Only the bench store holds invocations: results.db is never opened.
    if let ResultsView::Invocation { prefix } = &q.view {
        return show_invocation(console, bench.as_ref(), prefix);
    }
    // litehtml's `.brokkr/results.db` is its mechanical database, another
    // schema: it has no typed results, only script-bench runs.
    let store = if q.project == crate::project::Project::Litehtml.name() {
        db::RunStore::absent()
    } else {
        db::RunStore::open_read_only(&db_path, &sidecar_path)?
    };
    // UUID lookups have their own empty answer and also find sidecar-only
    // sessions. Probe for an empty project only when listing result rows.
    if !matches!(&q.view, ResultsView::Uuid { .. })
        && !store.has_results_db()
        && !bench
            .as_ref()
            .map(BenchReader::has_runs)
            .transpose()?
            .unwrap_or(false)
    {
        console.result_msg("no results yet (run a benchmark first)");
        return Ok(());
    }
    // `--param` names script-bench params, which no typed row has.
    let typed = store.has_results_db() && q.params.is_empty();

    match &q.view {
        ResultsView::Uuid { prefix } => {
            let typed_uuid = typed || (q.params.is_empty() && store.has_sidecar_db());
            let lookup = match &bench {
                Some(bench) => Some(bench.lookup(prefix, &bench_filter)?),
                None => None,
            };
            let (bench_candidates, bench_found) = lookup.as_ref().map_or((0, false), |l| {
                (l.candidates, !l.runs.is_empty() || l.omitted > 0)
            });
            let typed_candidates = if typed_uuid {
                show_uuid(
                    console,
                    &store,
                    prefix,
                    &q.filter,
                    q.top,
                    &matcher,
                    // Bench runs the filters excluded leave the typed view
                    // exactly as it was without them.
                    TypedUuid {
                        quiet_empty: bench_found,
                        other_candidates: if bench_found { bench_candidates } else { 0 },
                    },
                )?
            } else {
                0
            };
            if let Some(lookup) = lookup {
                show_bench_uuid(console, &lookup, typed_uuid, typed_candidates, q.top)?;
            } else if !typed_uuid {
                console.result_msg("no matching results");
            }
        }
        ResultsView::Compare {
            commits: (commit_a, commit_b),
        } => {
            let comparison = match &bench {
                Some(bench) => bench.compare_sides(commit_a, commit_b, &bench_filter)?,
                None => crate::bench::results::Comparison::default(),
            };
            let bench_empty = comparison.a.is_empty() && comparison.b.is_empty();
            let typed_shown = typed
                && show_typed_compare(
                    console,
                    &store,
                    commit_a,
                    commit_b,
                    q,
                    &matcher,
                    bench_empty,
                )?;
            if !bench_empty {
                if typed_shown {
                    console.try_data_stdout("")?;
                }
                console.try_data_stdout(&crate::bench::results::format_compare(
                    commit_a,
                    commit_b,
                    &comparison,
                    q.top,
                    q.filter.limit,
                ))?;
            } else if !typed {
                console.try_data_stdout("(no results)")?;
            }
        }
        ResultsView::Invocation { .. } => {}
        ResultsView::Table => {
            let bench_rows = match &bench {
                Some(bench) => bench.table(&bench_filter)?,
                None => crate::bench::results::Listing::default(),
            };
            show_table(console, &store, typed, &q.filter, &matcher, &bench_rows)?;
        }
    }

    Ok(())
}

/// `results UUID --json`: one script-bench run as JSON on stdout. Only the
/// bench store is read; typed rows have no JSON form.
pub(crate) fn cmd_results_json(
    console: &ConsoleSession,
    dev_config: &DevConfig,
    project: &str,
    prefix: &str,
) -> Result<(), DevError> {
    let Some(bench) = BenchReader::open(project, dev_config.results_server.as_ref())? else {
        return Err(DevError::Usage(format!(
            "no script-bench run of this project starts with {prefix}: there is no bench store"
        )));
    };
    console.try_data_stdout(&crate::bench::results::run_json(&bench, prefix)?)?;
    Ok(())
}

/// `--invocation ID`: one `--rounds` invocation's summary. Typed rows have
/// no invocations, so only the bench store is read.
fn show_invocation(
    console: &ConsoleSession,
    bench: Option<&BenchReader>,
    prefix: &str,
) -> Result<(), DevError> {
    match bench {
        Some(bench) => console.try_data_stdout(&crate::bench::results::format_rounds(
            prefix,
            &bench.invocation(prefix)?,
        ))?,
        None => console.try_data_stdout(&format!(
            "no --rounds invocation of this project starts with {prefix}"
        ))?,
    }
    Ok(())
}

/// The table view: the typed table, then the script-bench table, each only
/// when it has rows.
fn show_table(
    console: &ConsoleSession,
    store: &db::RunStore,
    typed: bool,
    filter: &db::QueryFilter,
    matcher: &DatasetMatcher,
    bench: &crate::bench::results::Listing,
) -> Result<(), DevError> {
    // Each store applies its own limit. Typed ids order by insertion and
    // script benches order by start time. Their ranks have no shared clock.
    let bench_rows = &bench.runs;
    let typed_rows = if typed {
        let results_db = store
            .results_db()
            .ok_or_else(|| DevError::Config("results database is not available".into()))?;
        // The listing query joins each listed row's captured env by row id,
        // so rows without a UUID keep theirs and no other child data loads.
        results_db.query(console, filter)?
    } else {
        Vec::new()
    };
    if !typed_rows.is_empty() {
        console.try_data_stdout(&db::format_table(&typed_rows, matcher))?;
    }
    if !bench_rows.is_empty() {
        if !typed_rows.is_empty() {
            console.try_data_stdout("")?;
        }
        console.try_data_stdout(&crate::bench::results::format_table(
            bench_rows,
            &bench.marks,
        ))?;
    }
    if bench.omitted > 0 {
        let more = if bench_rows.is_empty() { "" } else { " more" };
        console.result_msg(&format!(
            "{}{more} matching script-bench run(s) not shown - raise --limit",
            bench.omitted
        ));
    } else if typed_rows.is_empty() && bench_rows.is_empty() {
        console.result_msg("no matching results");
    }
    Ok(())
}

/// `results`' row filters as they apply to script-bench runs: a filter no
/// bench run can answer (`--mode`, `--dataset`, `--meta`) excludes them all,
/// as `--param` excludes every typed row.
fn bench_filter(q: &ResultsQuery) -> BenchFilter {
    let f = &q.filter;
    BenchFilter {
        commit: f.commit.clone(),
        bench: f.command.clone(),
        env: f.env.clone(),
        params: q.params.clone(),
        grep: f.grep.clone(),
        grep_v: f.grep_v.clone(),
        excluded: f.mode.is_some() || f.dataset.is_some() || !f.meta.is_empty(),
        hidden: q.hidden,
        limit: f.limit,
    }
}

/// The script-bench half of a uuid lookup: one run's block when the prefix
/// named exactly one run in either store, the table otherwise.
fn show_bench_uuid(
    console: &ConsoleSession,
    lookup: &Lookup,
    typed: bool,
    typed_candidates: usize,
    top: usize,
) -> Result<(), DevError> {
    if !lookup.runs.is_empty() {
        if typed_candidates > 0 {
            console.try_data_stdout("")?;
        }
        if lookup.runs.len() == 1 && lookup.candidates + typed_candidates == 1 {
            console.try_data_stdout(&crate::bench::results::format_single(
                &lookup.runs[0],
                &lookup.marks,
                top,
            ))?;
        } else {
            console.try_data_stdout(&crate::bench::results::format_table(
                &lookup.runs,
                &lookup.marks,
            ))?;
        }
    }
    if lookup.omitted > 0 {
        let more = if lookup.runs.is_empty() { "" } else { " more" };
        console.result_msg(&format!(
            "{}{more} matching script-bench run(s) not shown - raise --limit",
            lookup.omitted
        ));
    }
    let found = !lookup.runs.is_empty() || lookup.omitted > 0;
    if !found && !typed && lookup.elsewhere.is_empty() {
        console.result_msg("no matching results");
    }
    for (uuid, project) in &lookup.elsewhere {
        console.result_msg(&format!(
            "script-bench run {} belongs to project {project}; `brokkr results` shows the current project's runs",
            db::short_uuid(uuid)
        ));
    }
    Ok(())
}

/// The typed comparison, printed exactly as before script benches existed,
/// except that its empty answer is left out when the bench comparison has
/// pairs to show. Returns whether it printed anything.
fn show_typed_compare(
    console: &ConsoleSession,
    store: &db::RunStore,
    commit_a: &str,
    commit_b: &str,
    q: &ResultsQuery,
    matcher: &DatasetMatcher,
    bench_empty: bool,
) -> Result<bool, DevError> {
    let results_db = store
        .results_db()
        .ok_or_else(|| DevError::Config("results database is not available".into()))?;
    let (rows_a, rows_b) = results_db.query_compare(console, commit_a, commit_b, &q.filter)?;
    if rows_a.is_empty() && rows_b.is_empty() && !bench_empty {
        return Ok(false);
    }
    let table = db::format_compare_with_limit(
        &db::Sides {
            commit_a,
            rows_a: &rows_a,
            commit_b,
            rows_b: &rows_b,
        },
        q.top,
        q.filter.limit,
        matcher,
    );
    console.try_data_stdout(&table)?;
    Ok(true)
}

/// How the typed half of a uuid lookup defers to the script-bench half.
#[derive(Clone, Copy)]
struct TypedUuid {
    /// The bench half has runs to show, so "no matching results" would
    /// contradict it; every other notice still prints.
    quiet_empty: bool,
    /// Bench runs the prefix also named, which make it ambiguous.
    other_candidates: usize,
}

/// Results keeps the historical multi-row display policy, while resolution
/// itself is shared with sidecar and invalidate. Returns how many typed runs
/// the prefix named.
fn show_uuid(
    console: &ConsoleSession,
    store: &db::RunStore,
    prefix: &str,
    filter: &db::QueryFilter,
    top: usize,
    matcher: &DatasetMatcher,
    bench: TypedUuid,
) -> Result<usize, DevError> {
    let ids = match store.resolve(db::RunRef::Uuid(prefix))? {
        db::Resolved::One(id) => vec![id],
        db::Resolved::Ambiguous(ids) => ids,
        db::Resolved::Missing => Vec::new(),
    };
    let unique = ids.len() + bench.other_candidates == 1;
    let (rows, omitted) = store.query_results(console, &ids, filter)?;
    let mut has_result_candidate = false;
    let mut sidecar_ids = std::collections::BTreeSet::new();
    let mut sidecar_only_ids = Vec::new();
    for id in &ids {
        let has_result = store.has_result(id)?;
        has_result_candidate |= has_result;
        if store.has_sidecar_data(id)? {
            sidecar_ids.insert(id.as_str().to_owned());
            if !has_result {
                sidecar_only_ids.push(id.as_str().to_owned());
            }
        }
    }
    if rows.is_empty() {
        if omitted > 0 {
            console.result_msg(&format!(
                "{omitted} matching result row(s) not shown - raise --limit",
            ));
            if !sidecar_only_ids.is_empty() {
                report_sidecar_only(console, prefix, &sidecar_only_ids, unique);
            }
        } else if !sidecar_only_ids.is_empty() {
            if has_result_candidate {
                console.result_msg("no matching results; sidecar-only run(s) also matched");
            } else {
                console.result_msg("sidecar-only run (no results DB entry - dirty tree or failed)");
            }
            report_sidecar_only(console, prefix, &sidecar_only_ids, unique);
        } else if !bench.quiet_empty {
            console.result_msg("no matching results");
        }
    } else {
        render_single_or_multi(console, &rows, &sidecar_ids, top, matcher, !unique)?;
        if omitted > 0 {
            console.result_msg(&format!(
                "{omitted} more matching result row(s) not shown - raise --limit",
            ));
        }
        if !sidecar_only_ids.is_empty() {
            console.sidecar_msg(&format!(
                "sidecar-only run(s) also matched: {}",
                sidecar_only_ids.join(", "),
            ));
            console.sidecar_msg("query one by its full UUID with `brokkr sidecar <uuid>`");
        }
    }
    Ok(ids.len())
}

fn report_sidecar_only(
    console: &ConsoleSession,
    prefix: &str,
    ids: &[String],
    prefix_is_unique: bool,
) {
    if ids.len() == 1 && prefix_is_unique {
        console.result_msg(&format!(
            "use `brokkr sidecar {prefix}` (default phase summary; {})",
            crate::sidecar_cmd::view_selector_hint(),
        ));
    } else {
        console.sidecar_msg(&format!("sidecar-only UUIDs: {}", ids.join(", ")));
        console.sidecar_msg("query one by its full UUID with `brokkr sidecar <uuid>`");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn sidecar_only_uuid_is_reported_without_a_results_database() {
        let console = &crate::output::ConsoleSession::new();
        const CHILD_ROOT: &str = "BROKKR_RESULTS_SIDECAR_TEST_ROOT";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = Path::new(&root);
            let config = config::load_user_only(console).unwrap();
            let q = ResultsQuery {
                view: ResultsView::Uuid {
                    prefix: "dirty".into(),
                },
                filter: db::QueryFilter {
                    mode: Some("bench".into()),
                    limit: 20,
                    ..db::QueryFilter::default()
                },
                params: Vec::new(),
                top: 10,
                hidden: false,
                project: "brokkr".into(),
            };
            cmd_results(console, &config, root, &q).unwrap();
            return;
        }

        let root = crate::test_scratch::SCRATCH.dir("results-cmd", "sidecar-only");
        let path = sidecar_db_path(&root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let sidecar = db::sidecar::SidecarDb::open(&path).unwrap();
        let run = crate::sidecar::SidecarData::for_test(Vec::new());
        sidecar
            .store_session(
                "abcdef0123456789",
                &[&run],
                &db::sidecar::SessionMeta {
                    best_run_idx: 0,
                    total_runs: 1,
                    run_info: None,
                    sidecar_only: true,
                },
            )
            .unwrap();
        sidecar.set_latest("dirty", "abcdef0123456789").unwrap();
        drop(sidecar);

        let captured = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "results_cmd::tests::sidecar_only_uuid_is_reported_without_a_results_database",
                "--nocapture",
            ])
            .env(CHILD_ROOT, &root)
            .output()
            .unwrap();
        assert!(captured.status.success());
        let stdout = String::from_utf8(captured.stdout).unwrap();
        assert!(stdout.contains("sidecar-only run"), "{stdout}");
        assert!(stdout.contains("brokkr sidecar dirty"), "{stdout}");
        assert!(!results_db_path(&root).exists());
    }

    #[test]
    fn archived_library_and_cli_rows_use_the_median_of_paired_ratios() {
        let console = &crate::output::ConsoleSession::new();
        let path = crate::test_scratch::SCRATCH.path("results-cmd", "library.db");
        let results = db::ResultsDb::open(&path).unwrap();
        let store = |command: &str, us: [i64; 3], kv: Vec<db::KvPair>| {
            let row = db::RunRowBuilder::new()
                .update(|row| {
                    row.command = command.to_owned();
                    row.iterations = us.into_iter().map(db::Wall::from_micros).collect();
                    row.kv = kv;
                })
                .build();
            db::RunId::new(results.insert(&row).unwrap().0)
        };
        let call = store("library/scenario/read", [100, 200, 200], Vec::new());
        let cli = store(
            "library/scenario/read/cli",
            [200, 200, 300],
            vec![
                db::KvPair::text("meta.library.cli_interval", "command interval"),
                db::KvPair::text("meta.library.policy_differences", "adjusted NOFILE"),
            ],
        );
        let (mut rows, _) = results
            .query_by_run_ids(
                console,
                &[call, cli],
                &db::QueryFilter {
                    limit: 2,
                    ..db::QueryFilter::default()
                },
            )
            .unwrap();
        let report = format_library_cli_comparison(&rows).unwrap();
        assert!(report.contains("library vs CLI, call read"));
        assert!(report.contains("median of the paired ratios: 1.500"));
        assert!(report.contains("adjusted NOFILE"));
        rows[0].iterations[0].1 = db::Wall::from_micros(0);
        let report = format_library_cli_comparison(&rows).unwrap();
        assert!(report.contains("unavailable, pair 0 has a non-positive reading"));
        rows[0].kv.clear();
        assert!(format_library_cli_comparison(&rows).is_none());
    }
}
