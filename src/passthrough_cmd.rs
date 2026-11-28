//! Executable passthrough and timing statistics.
use crate::{
    build, config,
    context::bootstrap_config,
    error::DevError,
    lockfile, output,
    project::{self, Project},
};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

pub(crate) struct RunOptions {
    pub(crate) time: bool,
    pub(crate) json: bool,
    pub(crate) runs: NonZeroUsize,
    pub(crate) no_build: bool,
}

pub(crate) struct RunStats {
    pub(crate) min_ms: u64,
    pub(crate) median_ms: u64,
    pub(crate) p95_ms: u64,
}

pub(crate) fn duration_ms(duration: Duration) -> u64 {
    let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    if ms == 0 && !duration.is_zero() {
        1
    } else {
        ms
    }
}

pub(crate) fn summarize_runs(samples_ms: &[u64]) -> Result<RunStats, DevError> {
    if samples_ms.is_empty() {
        return Err(DevError::Usage("run requires at least one sample".into()));
    }

    let mut sorted = Vec::new();
    sorted
        .try_reserve_exact(samples_ms.len())
        .map_err(|error| {
            DevError::Internal(format!("could not allocate sorted timing samples: {error}"))
        })?;
    sorted.extend_from_slice(samples_ms);
    sorted.sort_unstable();
    let n = sorted.len();
    let min_ms = sorted[0];
    let median_ms = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        let a = sorted[(n / 2) - 1];
        let b = sorted[n / 2];
        a.midpoint(b)
    };
    // ceil(0.95 * n), expressed without multiplying the sample count.
    let p95_index = n - n / 20 - 1;
    let p95_ms = sorted[p95_index];

    Ok(RunStats {
        min_ms,
        median_ms,
        p95_ms,
    })
}

pub(crate) fn print_run_timing(
    opts: &RunOptions,
    build_ms: u64,
    run_ms: u64,
    samples_ms: &[u64],
) -> Result<(), DevError> {
    let runs = opts.runs.get();
    let elapsed_ms = build_ms.saturating_add(run_ms);
    let stats = summarize_runs(samples_ms)?;

    if opts.json {
        if runs == 1 {
            output::try_data_stdout(&format!(
                "{}",
                serde_json::json!({
                    "build_ms": build_ms,
                    "run_ms": run_ms,
                    "elapsed_ms": elapsed_ms,
                })
            ))?;
        } else {
            output::try_data_stdout(&format!(
                "{}",
                serde_json::json!({
                    "build_ms": build_ms,
                    "run_ms": run_ms,
                    "elapsed_ms": elapsed_ms,
                    "runs": runs,
                    "min_ms": stats.min_ms,
                    "median_ms": stats.median_ms,
                    "p95_ms": stats.p95_ms,
                    "run_samples_ms": samples_ms,
                })
            ))?;
        }
        return Ok(());
    }

    if opts.time {
        if runs == 1 {
            output::try_data_stdout(&format!(
                "elapsed_ms={elapsed_ms} build_ms={build_ms} run_ms={run_ms}"
            ))?;
        } else {
            output::try_data_stdout(&format!(
                "elapsed_ms={elapsed_ms} build_ms={build_ms} run_ms={run_ms} runs={} min_ms={} median_ms={} p95_ms={}",
                runs, stats.min_ms, stats.median_ms, stats.p95_ms,
            ))?;
        }
        return Ok(());
    }

    if runs > 1 {
        output::run_msg(&format!(
            "runs={} min={}ms median={}ms p95={}ms total={}ms",
            runs, stats.min_ms, stats.median_ms, stats.p95_ms, run_ms,
        ));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_run(
    dev_config: &config::DevConfig,
    project: &Project,
    project_root: &project::ProjectRoot,
    build_root: &project::BuildRoot,
    features: &[String],
    args: &[String],
    opts: &RunOptions,
    lock: Option<&lockfile::LockGuard>,
) -> Result<(), DevError> {
    let runs = opts.runs.get();

    let package = project.cli_package();
    // Passthrough uses the project's primary package and a fixed release
    // profile for both builds and --no-build lookups. Dispatch supplies features.
    let build_config = build::BuildConfig::release_with_features(package, features);
    let build_start = Instant::now();
    let binary = if opts.no_build {
        // This option also accepts binaries built outside brokkr. Requiring
        // a published build record would refuse those and pre-existing
        // binaries. A path from metadata alone cannot establish which
        // package, features or profile produced the bytes now on disk.
        build::resolve_existing_binary(package, &build_config.profile, build_root.as_path())?
    } else {
        build::cargo_build(&build_config, build_root.as_path())?.path
    };
    let build_ms = if opts.no_build {
        0
    } else {
        duration_ms(build_start.elapsed())
    };

    // Ensure scratch dir exists - binary commands often write output there.
    let paths = bootstrap_config(dev_config, project_root)?;
    std::fs::create_dir_all(&paths.scratch_dir)?;

    let mut run_total = Duration::ZERO;
    // Grow with the runs that actually execute, even if --runs is enormous.
    let mut samples_ms = Vec::new();

    for idx in 0..runs {
        samples_ms.try_reserve(1).map_err(|error| {
            DevError::Internal(format!("could not allocate another timing sample: {error}"))
        })?;
        if runs > 1 {
            output::run_msg(&format!("run {}/{}", idx + 1, runs));
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        output::run_msg(&format!("{} {}", output::path(&binary), args.join(" ")));
        let out = output::run_passthrough_in(
            &binary,
            &arg_refs,
            None,
            &[],
            output::SpawnProfile::Plain,
            lock,
        )?;
        if let Some(code) = out.failed_code(crate::output::child::Exits::SUCCESS) {
            return Err(DevError::ExitCode(code));
        }
        let run_elapsed = out.elapsed;
        run_total += run_elapsed;
        samples_ms.push(duration_ms(run_elapsed));
    }

    print_run_timing(opts, build_ms, duration_ms(run_total), &samples_ms)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_summary_uses_nearest_rank_and_preserves_sample_order() -> Result<(), DevError> {
        let samples: Vec<u64> = (1..=20).rev().collect();
        let stats = summarize_runs(&samples)?;
        assert_eq!((stats.min_ms, stats.median_ms, stats.p95_ms), (1, 10, 19));
        assert!(samples.iter().copied().eq((1..=20).rev()));
        let stats = summarize_runs(&[u64::MAX - 2, u64::MAX])?;
        assert_eq!(stats.median_ms, u64::MAX - 1);
        Ok(())
    }
}
