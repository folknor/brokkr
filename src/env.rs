//! `brokkr env`: collects project config, host facts, tools, datasets and brokkr's
//! own store sizes into one report and formats it. The host probes are
//! `host`'s, the store observations `health`'s. `env --policies` renders the
//! built-in policy index. `--effective` adds the values resolved from the
//! project config and host topology without collecting the full host report.

use crate::output::ConsoleSession;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::ResolvedPaths;
use crate::datasets::status::DatasetStatus;
use crate::disk_gate::{MIN_FREE_PERCENT, below, percent};
use crate::error::{ChildFailureKind, DevError, ProcessEnding};
use crate::git::{self, ReadDeadline};
use crate::host::storage::{MountId, Space, StorageInfo, StorageProbe};
use crate::output;
use crate::output::child::{CaptureCap, ProbeFailure, run_probe};
use crate::preflight::digest::CacheMiss;
use crate::project::{Detection, Project};

/// Environment information for `brokkr env`.
pub struct EnvInfo {
    project_config: Option<(PathBuf, String, String)>,
    pub hostname: String,
    pub kernel: crate::host::kernel::KernelInfo,
    pub cpu: crate::host::cpu::CpuInfo,
    default_parallel: crate::cpu_topology::CoreProbe,
    pub memory: crate::host::memory::MemoryInfo,
    pub drives: Vec<(String, String)>,
    /// One row per configured tree (data, scratch, target), in that order;
    /// `None` when the target directory could not be resolved. Probe errors
    /// retain the cause. `crate::health` covers brokkr's own state, and no
    /// part of `env` walks these configured trees.
    pub storage: Vec<(&'static str, Option<StorageProbe>)>,
    pub tools: Vec<(String, String)>,
    pub datasets: Vec<(String, DatasetStatus)>,
    /// Where cargo builds, when that could be resolved.
    target: Option<PathBuf>,
    workspace: Option<PathBuf>,
    /// The user-wide `brokkr.toml` layer: where it is looked for, and what it
    /// contributed. `None` when the layer is switched off (`BROKKR_USER_CONFIG=`)
    /// or no config directory can be determined. Reported because a rule that
    /// comes from outside the tree is otherwise invisible from inside it.
    pub user_config: Option<UserConfigStatus>,
}

/// Where the user-wide config lives and what it added to this project.
pub struct UserConfigStatus {
    pub path: PathBuf,
    pub present: bool,
    pub textlint: usize,
    pub script_checks: usize,
    /// The results server it names, shown as configured.
    pub results_server: Option<String>,
}

fn collect_host(
    console: &ConsoleSession,
    hostname: String,
    project: Option<&Project>,
    invocation_dir: &Path,
) -> EnvInfo {
    EnvInfo {
        project_config: None,
        hostname,
        kernel: crate::host::kernel::collect(),
        cpu: crate::host::cpu::collect(),
        default_parallel: crate::cpu_topology::current().cache_domain,
        memory: crate::host::memory::collect(),
        drives: Vec::new(),
        storage: Vec::new(),
        tools: collect_tools(console, project, invocation_dir),
        datasets: Vec::new(),
        target: None,
        workspace: None,
        user_config: None,
    }
}

fn collect_storage(
    paths: &ResolvedPaths,
    target_dir: Option<&Path>,
) -> Vec<(&'static str, Option<StorageProbe>)> {
    let storage_paths = [
        ("data", Some(paths.data_dir.as_path())),
        ("scratch", Some(paths.scratch_dir.as_path())),
        ("target", target_dir),
    ];
    let paths_to_probe: Vec<_> = storage_paths.iter().filter_map(|&(_, path)| path).collect();
    let mut probed = crate::host::storage::probe_paths(&paths_to_probe).into_iter();
    storage_paths
        .into_iter()
        .map(|(label, path)| (label, path.and_then(|_| probed.next())))
        .collect()
}

/// Print the built-in policy index and, when requested, its resolved companions.
fn cmd_policies(
    console: &ConsoleSession,
    effective: bool,
    detection: Option<&Detection>,
) -> Result<(), DevError> {
    let mut report = Vec::new();
    crate::policy::write_index(&mut report)?;
    if effective {
        write_effective_policies(&mut report, &crate::config::hostname()?, detection)?;
    }
    console.write_stdout_bytes(&report)?;
    Ok(())
}

fn write_effective_policies(
    out: &mut impl Write,
    hostname: &str,
    detection: Option<&Detection>,
) -> io::Result<()> {
    use crate::config::project_config::ProjectConfig;
    use crate::profile::LaneBudget;

    let topology = crate::cpu_topology::current();
    let (parallel, source) = LaneBudget::CacheDomain.resolve();
    writeln!(out, "\n## Effective values for {hostname:?}")?;
    if let Some(detection) = detection {
        writeln!(
            out,
            "\n- Retained worktrees: {}",
            detection.config.worktree_keep(hostname)
        )?;
    } else {
        writeln!(out, "\n- project cfg: none found")?;
    }
    writeln!(out, "- Default parallel test budget: {parallel}{source}")?;
    writeln!(
        out,
        "- Default nextest threads: {}",
        topology.os_logical_parallelism()
    )?;
    writeln!(
        out,
        "- Artifact hash worker limit: {}",
        crate::test_runner::hash_reader_count()
    )?;
    let Some(detection) = detection else {
        return Ok(());
    };
    let config = &detection.config;
    for sweep in &config.check {
        if let Some(policy) = sweep.parallel {
            let (budget, source) = policy.lane_budget().resolve();
            writeln!(
                out,
                "- Parallel test budget for sweep {:?}: {budget}{source}",
                sweep.name
            )?;
        }
    }
    for (name, bench) in &config.benches {
        writeln!(
            out,
            "- Script bench iterations for {name:?}: {}",
            bench.iterations
        )?;
    }
    if let ProjectConfig::Litehtml(litehtml) = &detection.project_config {
        let ratio = brokkr_policy::Value::Ratio(litehtml.effective_fallback_aspect_ratio());
        writeln!(out, "- Litehtml placeholder fallback aspect ratio: {ratio}")?;
        writeln!(
            out,
            "- Litehtml default viewport width: {} px",
            litehtml.viewport_width
        )?;
        for fixture in &litehtml.fixtures {
            if fixture.viewport_width.is_some() {
                let width = fixture.resolved_viewport_width(litehtml);
                writeln!(
                    out,
                    "- Litehtml viewport width for fixture {:?}: {width} px",
                    fixture.id
                )?;
            }
        }
    }
    Ok(())
}

/// Collect and print the environment report for `brokkr env`.
pub(crate) fn cmd_env(
    console: &ConsoleSession,
    args: &crate::cli::EnvCmd,
    detection: Option<&Detection>,
) -> Result<(), DevError> {
    if args.policies {
        return cmd_policies(console, args.effective, detection);
    }
    let interrupts = crate::shutdown::SigtermGuard::install(console);
    let hostname = crate::config::hostname()?;
    let mut warnings = Vec::new();
    let (info, state_root) = if let Some(detection) = detection {
        let on_miss = if args.hash {
            CacheMiss::Hash
        } else {
            CacheMiss::Skip
        };
        let info = collect_project(console, hostname, detection, on_miss, &mut warnings)?;
        (info, detection.project_root.as_path())
    } else {
        let cwd = crate::startup::cwd()?;
        (collect_host(console, hostname, None, cwd), cwd)
    };
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }
    let mut report = Vec::new();
    write_report(&mut report, &info)?;
    writeln!(
        report,
        "{:<12} {}",
        "fstrim:",
        crate::fstrim::env_status(console)
    )?;
    if let Some(target) = &info.target
        && let Err(error) = crate::build_store::write_env(
            &mut report,
            target,
            info.workspace.as_deref(),
            args.builds,
        )
    {
        warnings.push(format!("the build store could not be read ({error})"));
    }
    let pressure = crate::health::write_env(&mut report, state_root)?;
    console.write_stdout_bytes(&report)?;
    for warning in warnings.into_iter().chain(pressure) {
        console.warn(&warning);
    }
    if interrupts.leave() {
        return Err(DevError::Interrupted);
    }
    Ok(())
}

fn collect_project(
    console: &ConsoleSession,
    hostname: String,
    detection: &Detection,
    on_miss: CacheMiss,
    warnings: &mut Vec<String>,
) -> Result<EnvInfo, DevError> {
    let dev_config = &detection.config;
    let project_root = &detection.project_root;
    let build_root = &detection.build_root;
    let host = crate::config::select_host(dev_config, &hostname);
    let paths = host.resolve_paths(&hostname, project_root.as_path());
    // A worktree slot's verified destination, or its refusal, outranks a
    // host target, which a build in the slot never uses either.
    // The origin's target root comes from the same bounded probe.
    let slot = crate::worktree::isolated_target_dir_with(build_root.as_path(), |origin| {
        let toolchain = crate::worktree::origin_toolchain(console, origin)?;
        cargo_directories(console, origin, toolchain.as_deref())
            .map(|(target, _)| target)
            .map_err(DevError::Config)
    });
    let mut workspace = None;
    let mut probe = || {
        let (target, root) = cargo_directories(console, build_root.as_path(), None)?;
        workspace = Some(root);
        Ok(target)
    };
    let mut ordinary =
        || resolve_target_dir(dev_config, &hostname, project_root.as_path(), &mut probe);
    // Without a worktree container the tree may be a slot; the row then
    // shows ordinary placement and says so, rather than passing for it.
    let mut slot_unknown = None;
    let ordinary_target = !matches!(slot, Ok(crate::worktree::SlotTarget::Pinned(_)));
    let target_dir = match slot {
        Ok(crate::worktree::SlotTarget::Pinned(dir)) => Ok(dir),
        Err(error) => Err(error.to_string()),
        Ok(crate::worktree::SlotTarget::Ordinary) => ordinary(),
        Ok(crate::worktree::SlotTarget::Undetermined(reason)) => {
            slot_unknown = Some(reason);
            ordinary()
        }
    };
    if crate::shutdown::should_unwind() {
        return Err(DevError::Interrupted);
    }

    let mut info = collect_host(
        console,
        hostname,
        Some(&detection.project),
        build_root.as_path(),
    );
    info.project_config = Some((
        project_root.as_path().join("brokkr.toml"),
        detection.project.name().to_owned(),
        read_git_rev(console, build_root.as_path()),
    ));
    info.drives = collect_drives(&paths);
    info.storage = collect_storage(&paths, target_dir.as_deref().ok());
    info.datasets = paths.dataset_status(console, project_root.as_path(), on_miss);
    info.user_config = collect_user_config(&detection.config_sources);
    // Builds go where cargo says. The host's `target` only names the row above.
    let aliased = ordinary_target
        && dev_config
            .hosts
            .get(&info.hostname)
            .is_some_and(|host| host.target.is_some());
    info.target = if aliased {
        probe().ok()
    } else {
        target_dir.as_ref().ok().cloned()
    };
    info.workspace = workspace.or_else(|| Some(build_root.as_path().to_owned()));
    match target_dir {
        Ok(_) => {}
        Err(reason) => {
            warnings.push(format!("target storage is unavailable ({reason})"));
        }
    }
    if let Some(reason) = slot_unknown {
        warnings.push(format!(
            "worktree slot check unavailable ({reason}); the target row assumes this is not a brokkr worktree"
        ));
    }
    if let Some(note) = host.unmatched_note(&info.hostname) {
        warnings.push(format!(
            "{note}. Host-specific settings are ignored and defaults apply."
        ));
    }
    Ok(info)
}

fn resolve_target_dir(
    config: &crate::config::DevConfig,
    hostname: &str,
    project_root: &Path,
    cargo_target: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    // An empty fallback lets the shared resolver report whether the host
    // configured a path. Only the target row needs a Cargo query.
    let configured = crate::config::host_target_dir(config, hostname, project_root, Path::new(""));
    if configured.as_os_str().is_empty() {
        cargo_target()
    } else {
        Ok(configured)
    }
}

fn cargo_directories(
    console: &ConsoleSession,
    build_root: &Path,
    toolchain: Option<&str>,
) -> Result<(PathBuf, PathBuf), String> {
    use crate::cargo::metadata::Query;

    if !build_root
        .ancestors()
        .any(|dir| dir.join("Cargo.toml").exists())
    {
        return Err(format!(
            "no Cargo.toml in {} or its parents",
            output::path(build_root)
        ));
    }
    let args = Query::workspace().cargo_args();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    // Keep the shared query, Cargo policy and decoder. The workspace loader
    // has no wall limit, and this diagnostic only needs the two paths.
    let env = toolchain.map(|name| (crate::toolchain::TOOLCHAIN_ENV, name));
    let result = run_probe(
        console,
        "cargo",
        &args,
        build_root,
        env.as_slice(),
        output::SpawnProfile::Cargo { phase: None },
        Duration::from_secs(5),
        CaptureCap::CARGO,
    )
    .map_err(|error| format!("cargo metadata {error}"))?;
    directories_from_metadata(&result.stdout)
}

fn directories_from_metadata(stdout: &[u8]) -> Result<(PathBuf, PathBuf), String> {
    let metadata: crate::cargo::metadata::CargoMetadata = serde_json::from_slice(stdout)
        .map_err(|error| format!("cargo metadata returned invalid JSON ({error})"))?;
    if metadata.target_directory.is_empty() {
        return Err("cargo metadata did not report a target directory".to_owned());
    }
    Ok((
        PathBuf::from(metadata.target_directory),
        PathBuf::from(metadata.workspace_root),
    ))
}

/// Report the user layer recorded by startup detection. Reading its entries in
/// isolation would reject valid references to project presets and recomposing
/// here could report a different file state from the config brokkr loaded.
fn collect_user_config(sources: &crate::config::ConfigSources) -> Option<UserConfigStatus> {
    match sources.user_layer() {
        Some(user) => Some(UserConfigStatus {
            path: user.path.clone(),
            present: true,
            textlint: user.textlint,
            script_checks: user.script_checks,
            results_server: user.results_server.as_ref().map(|s| s.shown.clone()),
        }),
        None => Some(UserConfigStatus {
            path: sources.user_config_absence()?.missing_path()?.to_path_buf(),
            present: false,
            textlint: 0,
            script_checks: 0,
            results_server: None,
        }),
    }
}

/// Format the host report as stdout data.
fn write_report(out: &mut impl Write, info: &EnvInfo) -> io::Result<()> {
    write_header(out, info)?;
    if !info.drives.is_empty() {
        write_drives(out, info)?;
    }
    write_storage(out, info)?;
    write_tools(out, info)?;
    write_datasets(out, info)
}

fn write_header(out: &mut impl Write, info: &EnvInfo) -> io::Result<()> {
    writeln!(out, "{:<12} {}", "hostname:", info.hostname)?;
    writeln!(
        out,
        "{:<12} {}",
        "kernel:",
        info.kernel.version.as_deref().unwrap_or("unknown")
    )?;
    writeln!(out, "{:<12} {}", "cpu:", info.cpu.summary())?;
    let probe = info.default_parallel;
    writeln!(
        out,
        "{:<12} {}",
        "l3 domain:",
        l3_domain(probe, info.cpu.model.as_deref().unwrap_or("unknown")),
    )?;
    writeln!(
        out,
        "{:<12} {}",
        "parallel:",
        default_parallel_budget(probe)
    )?;
    writeln!(
        out,
        "{:<12} {}",
        "governor:",
        info.cpu.governor.as_deref().unwrap_or("unknown")
    )?;
    writeln!(
        out,
        "{:<12} {} ({} available)",
        "memory:",
        format_optional_gib(info.memory.total_mb),
        format_optional_gib(info.memory.available_mb),
    )?;
    writeln!(
        out,
        "{:<12} {} ({} free)",
        "swap:",
        format_optional_gib(info.memory.swap_total_mb),
        format_optional_gib(info.memory.swap_free_mb),
    )?;
    writeln!(out, "{:<12} {}", "io_uring:", info.kernel.io_uring.status())?;
    if let Some((path, name, revision)) = &info.project_config {
        writeln!(
            out,
            "{:<12} {} (project = {name:?})",
            "project cfg:",
            output::path(path)
        )?;
        writeln!(out, "{:<12} {name} HEAD {revision}", "checkout:")?;
    } else {
        writeln!(out, "project cfg: none found")?;
    }
    if let Some(uc) = &info.user_config {
        let summary = if uc.present {
            format!(
                "{} ({} textlint, {} script_check)",
                crate::output::path(&uc.path),
                uc.textlint,
                uc.script_checks
            )
        } else {
            format!("{} (absent)", crate::output::path(&uc.path))
        };
        writeln!(out, "{:<12} {}", "user cfg:", summary)?;
        if let Some(server) = &uc.results_server {
            writeln!(
                out,
                "{:<12} {server} (results server; bench.db unused)",
                "bench runs:"
            )?;
        }
    }
    Ok(())
}

fn l3_domain(probe: crate::cpu_topology::CoreProbe, cpu_model: &str) -> String {
    if probe.cache_domain_detected {
        let label = crate::cpu_topology::domain_label(cpu_model);
        format!("{} cores per {label}", probe.counted)
    } else {
        "not detected".to_owned()
    }
}

fn default_parallel_budget(probe: crate::cpu_topology::CoreProbe) -> String {
    let fallback = if probe.topology_fallback {
        ", topology fallback"
    } else if !probe.cache_domain_detected {
        ", affinity-wide physical cores"
    } else {
        ""
    };
    let quota = if probe.budget < probe.counted {
        ", CPU quota cap"
    } else {
        ""
    };
    format!("{} (default budget{fallback}{quota})", probe.budget)
}

/// Format a MiB count as GiB with one decimal, e.g. 30968 -> "30.2 GiB".
fn format_gib(mib: u64) -> String {
    format!("{:.1} GiB", mib as f64 / 1024.0)
}

fn format_optional_gib(mib: Option<u64>) -> String {
    mib.map_or_else(|| "unknown".to_owned(), format_gib)
}

fn write_drives(out: &mut impl Write, info: &EnvInfo) -> io::Result<()> {
    let parts: Vec<String> = info
        .drives
        .iter()
        .map(|(label, dtype)| format!("{label}={dtype}"))
        .collect();
    writeln!(out, "{:<12} {}", "drives:", parts.join("  "))
}

fn write_storage(out: &mut impl Write, info: &EnvInfo) -> io::Result<()> {
    for line in storage_lines(&info.storage) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// The `storage:` rows. A row repeating the previous row's mount folds to
/// `(same mount)`, but only after a row that showed that mount's figures and
/// where its own agree and fall on the same side of the build floor. An
/// unreadable row, a mount not identified or a `statvfs` that failed, never
/// folds and resets the fold, so the next readable row prints in full.
fn storage_lines(storage: &[(&str, Option<StorageProbe>)]) -> Vec<String> {
    let label_width = storage
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0);
    let mut previous: Option<(MountId, Space)> = None;
    let mut lines = Vec::with_capacity(storage.len());
    for (i, (label, info)) in storage.iter().enumerate() {
        let header = if i == 0 { "storage:" } else { "" };
        let mut shown = None;
        let body = match info {
            None => "filesystem could not be read".to_owned(),
            Some(Err(error)) => format!("filesystem could not be read ({error})"),
            Some(Ok(s)) => match &s.space {
                Err(error) => format!(
                    "{}  {}  free space could not be read ({error})",
                    s.mount_point.display(), // display-contract: filesystem report data
                    s.device
                ),
                Ok(space) => {
                    let same = previous.filter(|(id, seen)| {
                        *id == s.mount_id
                            && seen.agrees_with(*space)
                            && below(*seen, MIN_FREE_PERCENT) == below(*space, MIN_FREE_PERCENT)
                    });
                    // Compare later rows with the figures that were printed.
                    shown = same.or(Some((s.mount_id, *space)));
                    if same.is_some() {
                        "(same mount)".to_owned()
                    } else {
                        format_storage_row(s, *space)
                    }
                }
            },
        };
        previous = shown;
        lines.push(format!(
            "{:<12} {:<width$}  {}",
            header,
            format!("{label}:"),
            body,
            width = label_width + 1,
        ));
    }
    lines
}

fn format_storage_row(s: &StorageInfo, space: Space) -> String {
    let model = match (s.model.as_deref(), s.rotational) {
        (Some(m), Some(false)) => format!("{m} (SSD)"),
        (Some(m), Some(true)) => format!("{m} (HDD)"),
        (Some(m), None) => m.to_owned(),
        (None, Some(false)) => "SSD".to_owned(),
        (None, Some(true)) => "HDD".to_owned(),
        (None, None) => "unknown device".to_owned(),
    };
    format!(
        "{}  {}  {} {}  {}  {} free / {}{}",
        s.mount_point.display(), // display-contract: filesystem report data
        s.device,
        s.fstype,
        s.options,
        model,
        output::format_bytes(space.available),
        output::format_bytes(space.total.get()),
        free_share(space),
    )
}

/// The free share and how it compares to the admission floor. Data and
/// scratch rows are informational, as is a host-configured target alias.
fn free_share(space: Space) -> String {
    let pct = percent(space);
    if below(space, MIN_FREE_PERCENT) {
        format!(" ({pct}, below the {MIN_FREE_PERCENT}% build admission floor)")
    } else {
        format!(" ({pct})")
    }
}

fn write_tools(out: &mut impl Write, info: &EnvInfo) -> io::Result<()> {
    let parts: Vec<String> = info
        .tools
        .iter()
        .map(|(name, ver)| format!("{name} {ver}"))
        .collect();
    writeln!(out, "{:<12} {}", "tools:", parts.join("  "))
}

fn write_datasets(out: &mut impl Write, info: &EnvInfo) -> io::Result<()> {
    for (i, (name, status)) in info.datasets.iter().enumerate() {
        let label = if i == 0 { "datasets:" } else { "" };
        writeln!(out, "{:<12} {}", label, format_dataset(name, status))?;
    }
    if info
        .datasets
        .iter()
        .any(|(_, status)| matches!(status, DatasetStatus::NotHashed))
    {
        writeln!(
            out,
            "{:<12} run `brokkr env --hash` to hash the inputs marked not hashed",
            ""
        )?;
    }
    Ok(())
}

fn format_dataset(name: &str, status: &DatasetStatus) -> String {
    match status {
        DatasetStatus::Verified => format!("{name} \u{2713}"),
        DatasetStatus::Present(hash) => {
            format!("{name} \u{2713} (no hash configured, actual: {hash})")
        }
        DatasetStatus::HashMismatch(hash) => {
            format!("{name} \u{2717} (hash mismatch, actual: {hash})")
        }
        DatasetStatus::NotHashed => format!("{name} (present, not hashed)"),
        DatasetStatus::Missing => format!("{name} \u{2717} (missing)"),
        DatasetStatus::InspectError(why) => format!("{name} \u{2717} (cannot inspect: {why})"),
        DatasetStatus::NotRegularFile => format!("{name} \u{2717} (not a regular file)"),
        DatasetStatus::HashError(why) => format!("{name} \u{2717} (cannot hash: {why})"),
        DatasetStatus::NoFiles => format!("{name} (no files configured)"),
    }
}

// ---------------------------------------------------------------------------
// Drives
// ---------------------------------------------------------------------------

fn collect_drives(paths: &ResolvedPaths) -> Vec<(String, String)> {
    match &paths.drives {
        Some(d) => {
            let mut out = Vec::with_capacity(4);
            push_drive(&mut out, "source", d.source.as_deref());
            push_drive(&mut out, "data", d.data.as_deref());
            push_drive(&mut out, "scratch", d.scratch.as_deref());
            push_drive(&mut out, "target", d.target.as_deref());
            out
        }
        None => vec![("all".to_owned(), "unknown".to_owned())],
    }
}

fn push_drive(out: &mut Vec<(String, String)>, label: &str, value: Option<&str>) {
    let dtype = value.unwrap_or("unknown");
    out.push((label.to_owned(), dtype.to_owned()));
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

const TOOL_PROBE_LIMIT: Duration = Duration::from_secs(3);

/// One version row per tool the project's applicable commands use (their
/// command specs name them, `crate::cli::tools_in`), then the running binary.
fn collect_tools(
    console: &ConsoleSession,
    project: Option<&Project>,
    invocation_dir: &Path,
) -> Vec<(String, String)> {
    let mut tools: Vec<(String, String)> = crate::cli::tools_in(project)
        .into_iter()
        .map(|name| {
            let probe = run_version_probe(console, name, invocation_dir);
            (name.to_owned(), format_tool_version(probe))
        })
        .collect();
    tools.push(("brokkr".to_owned(), crate::cli::LONG_VERSION.to_owned()));
    tools
}

fn run_version_probe(
    console: &ConsoleSession,
    name: &str,
    cwd: &Path,
) -> Result<output::CapturedOutput, ProbeFailure> {
    run_probe(
        console,
        name,
        &["--version"],
        cwd,
        &[],
        output::SpawnProfile::Plain,
        TOOL_PROBE_LIMIT,
        CaptureCap {
            stdout: 16 * 1024,
            stderr: 16 * 1024,
        },
    )
}

fn format_tool_version(probe: Result<output::CapturedOutput, ProbeFailure>) -> String {
    let output = match probe {
        Ok(output) => output,
        Err(error) => return error.to_string(),
    };
    let bytes = if output.stdout.iter().all(u8::is_ascii_whitespace) {
        &output.stderr
    } else {
        &output.stdout
    };
    extract_version(bytes).unwrap_or_else(|| "unrecognised version output".to_owned())
}

fn extract_version(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    // A version starts with a numeric major and minor, optionally with v.
    // Read the first nonblank line so later build metadata cannot win.
    line.split_whitespace()
        .find(|word| {
            let number = word.strip_prefix('v').unwrap_or(word);
            number.split_once('.').is_some_and(|(major, rest)| {
                !major.is_empty()
                    && major.bytes().all(|byte| byte.is_ascii_digit())
                    && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && rest.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-' | b'_')
                    })
            })
        })
        .map(str::to_owned)
}

/// Get the current fixed-width git short rev for the project.
fn read_git_rev(console: &ConsoleSession, build_root: &Path) -> String {
    match git::head(console, build_root, ReadDeadline::after(TOOL_PROBE_LIMIT)) {
        Ok(commit) => commit.short().to_string(),
        Err(DevError::Config(_)) => "no commit".to_owned(),
        Err(DevError::ContractViolation(_)) => "unrecognised revision output".to_owned(),
        Err(DevError::Spawn { error, .. }) if error.kind() == std::io::ErrorKind::NotFound => {
            ProbeFailure::Missing.to_string()
        }
        Err(DevError::Subprocess {
            ending: ProcessEnding::Code(code),
            ..
        }) => ProbeFailure::Exit(code).to_string(),
        Err(DevError::Subprocess {
            ending: ProcessEnding::Signal(signal),
            ..
        }) => ProbeFailure::Signal(signal).to_string(),
        Err(DevError::ChildFailure {
            failure: ChildFailureKind::Deadline(_),
            ..
        }) => ProbeFailure::TimedOut.to_string(),
        Err(DevError::ChildFailure { .. } | DevError::Io(_)) => {
            ProbeFailure::IncompleteCapture.to_string()
        }
        Err(DevError::Interrupted) => ProbeFailure::Interrupted.to_string(),
        Err(error) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        clippy::approx_constant,
        clippy::needless_pass_by_value,
        clippy::let_underscore_must_use,
        clippy::useless_vec
    )]
    use super::*;
    use crate::host::cpu::{format_ghz, parse_cpuinfo};
    use crate::host::kernel::extract_kernel_version;

    #[test]
    fn report_names_the_parent_config_and_the_checkout_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        let console = &ConsoleSession::new();
        let parent = crate::test_scratch::SCRATCH.dir("env", "nested-revision");
        let child = parent.join("child");
        std::fs::create_dir(&child)?;
        std::fs::write(parent.join("brokkr.toml"), "project = \"brokkr\"\n")?;
        for (dir, message) in [(&parent, "parent"), (&child, "child")] {
            for args in [
                &["init", "--quiet", "--template="][..],
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "commit",
                    "--allow-empty",
                    "--no-gpg-sign",
                    "-m",
                    message,
                ],
            ] {
                let result = crate::output::child::command_output(
                    console,
                    crate::git::git_command().args(args).current_dir(dir),
                )?;
                assert!(result.status.success(), "{result:?}");
            }
        }
        let detection = Detection::load(console, parent.clone(), child.clone())?;
        let info = collect_project(
            console,
            "fixture".into(),
            &detection,
            CacheMiss::Skip,
            &mut Vec::new(),
        )?;
        let mut report = Vec::new();
        write_header(&mut report, &info)?;
        write_tools(&mut report, &info)?;
        let report = String::from_utf8(report)?;
        let expected = format!(
            r#"project cfg: {} (project = "brokkr")"#,
            output::path(&parent.join("brokkr.toml"))
        );
        assert!(report.lines().any(|line| line == expected));
        let revision = read_git_rev(console, &child);
        assert_ne!(revision, read_git_rev(console, &parent));
        assert!(report.contains(&format!("checkout:    brokkr HEAD {revision}")));
        assert!(report.contains(&format!("  brokkr {}", crate::cli::LONG_VERSION)));
        Ok(())
    }

    #[test]
    fn effective_policies_use_the_named_hosts_and_composed_project_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("env", "effective_policies");
        std::fs::write(
            root.join("brokkr.toml"),
            r#"
project = "litehtml-rs"
include = ["local.toml"]

[host.policy-test]
worktree_keep = 13

[[check]]
name = "wide"
resolve = "workspace"
parallel = { budget = 21 }

[litehtml]
viewport_width = 900
mode = "default"
pixel_diff_threshold = 1.0
element_match_threshold = 90.0
fallback_aspect_ratio = 1.25

[[litehtml.fixture]]
id = "narrow"
path = "narrow.html"
viewport_width = 640
expected = "pass"
"#,
        )?;
        std::fs::write(
            root.join("local.toml"),
            "[bench.parse]\nscript = 'x = 1'\niterations = 7\n",
        )?;
        let detection = Detection::load(console, root.clone(), root)?;
        let mut report = Vec::new();
        write_effective_policies(&mut report, "policy-test", Some(&detection))?;
        let report = String::from_utf8(report)?;
        for expected in [
            "Retained worktrees: 13",
            "Parallel test budget for sweep \"wide\": 21",
            "Script bench iterations for \"parse\": 7",
            "Litehtml placeholder fallback aspect ratio: 1.25:1",
            "Litehtml default viewport width: 900 px",
            "Litehtml viewport width for fixture \"narrow\": 640 px",
        ] {
            assert!(
                report.contains(expected),
                "missing {expected:?} in {report}"
            );
        }
        Ok(())
    }

    fn space(available: u64, total: u64) -> Space {
        Space {
            available,
            total: std::num::NonZeroU64::new(total).unwrap(),
        }
    }

    #[test]
    fn free_share_shows_percent_and_flags_the_gate_floor() {
        assert_eq!(free_share(space(43, 100)), " (43.0%)");
        assert_eq!(
            free_share(space(3, 100)),
            " (3.0%, below the 5% build admission floor)"
        );
    }

    fn mounted(label: &'static str, id: u64, total: u64) -> (&'static str, Option<StorageProbe>) {
        mounted_with_free(label, id, total / 2, total)
    }

    fn mounted_with_free(
        label: &'static str,
        id: u64,
        available: u64,
        total: u64,
    ) -> (&'static str, Option<StorageProbe>) {
        let info = StorageInfo {
            mount_id: MountId(id),
            mount_point: "/m".into(),
            device: "/dev/x".to_owned(),
            fstype: "ext4".to_owned(),
            options: "rw".to_owned(),
            model: None,
            rotational: None,
            available_inodes: None,
            space: if total == 0 {
                Err(io::Error::other("zero capacity").into())
            } else {
                Ok(space(available, total))
            },
        };
        (label, Some(Ok(info)))
    }

    /// Every configured tree gets a row, an unreadable one says so, and only
    /// a row after one that showed the mount's figures folds.
    #[test]
    fn storage_rows_name_unreadable_trees_and_fold_only_after_figures() {
        let lines = storage_lines(&[
            mounted("data", 1, 0),
            mounted("scratch", 1, 100),
            mounted("target", 1, 100),
        ]);
        assert!(
            lines[0]
                .ends_with("data:     /m  /dev/x  free space could not be read (zero capacity)"),
            "{lines:?}"
        );
        assert!(lines[1].contains("50B free / 100B"), "{lines:?}");
        assert!(lines[2].ends_with("(same mount)"), "{lines:?}");

        let lines = storage_lines(&[
            mounted("data", 1, 100),
            ("scratch", None),
            mounted("target", 1, 100),
        ]);
        assert!(lines[0].starts_with("storage:"), "{lines:?}");
        assert!(
            lines[1].ends_with("scratch:  filesystem could not be read"),
            "{lines:?}"
        );
        assert!(lines[2].contains("50B free / 100B"), "{lines:?}");
    }

    #[test]
    fn storage_rows_keep_distinct_mounts_with_the_same_path_and_source() {
        let lines = storage_lines(&[mounted("data", 1, 100), mounted("scratch", 2, 100)]);
        assert!(lines[1].contains("50B free / 100B"), "{lines:?}");
    }

    #[test]
    fn mount_drift_across_the_build_floor_keeps_both_rows() {
        let row = |label, available| mounted_with_free(label, 1, available, 1000);
        let lines = storage_lines(&[row("data", 52), row("scratch", 48), row("target", 50)]);
        assert!(
            lines[1].ends_with("(4.8%, below the 5% build admission floor)"),
            "{lines:?}"
        );
        assert!(lines[2].ends_with("(5.0%)"), "{lines:?}");
    }

    #[test]
    fn storage_rows_show_a_differing_quota_on_the_same_mount() {
        let lines = storage_lines(&[mounted("data", 1, 1000), mounted("scratch", 1, 100)]);
        assert!(lines[1].contains("50B free / 100B"), "{lines:?}");
    }

    // -----------------------------------------------------------------------
    // Version and target probes
    // -----------------------------------------------------------------------

    #[test]
    fn version_from_cargo_output() {
        let stdout = b"cargo 1.95.0-nightly (abc123 2025-01-01)";
        assert_eq!(extract_version(stdout).as_deref(), Some("1.95.0-nightly"));
    }

    #[test]
    fn version_from_osmium_output() {
        let stdout = b"osmium version 1.19.0\n";
        assert_eq!(extract_version(stdout).as_deref(), Some("1.19.0"));
    }

    #[test]
    fn version_from_samply_output() {
        let stdout = b"samply 0.12.0";
        assert_eq!(extract_version(stdout).as_deref(), Some("0.12.0"));
    }

    #[test]
    fn version_from_empty_output() {
        assert_eq!(extract_version(b""), None);
    }

    #[test]
    fn version_from_no_digit_word() {
        let stdout = b"some tool running fine";
        assert_eq!(extract_version(stdout), None);
    }

    #[test]
    fn version_picks_the_first_version_word_past_a_build_number() {
        let stdout = b"tool build 42 version 2.0.0 with lib 3.1.4";
        assert_eq!(extract_version(stdout).as_deref(), Some("2.0.0"));
    }

    #[test]
    fn version_only_uses_first_line() {
        // Second line has a version, first line does not.
        let stdout = b"Welcome to tool\n1.2.3 is the version";
        assert_eq!(extract_version(stdout), None);
    }

    #[test]
    fn version_from_single_version_word() {
        let stdout = b"3.14.159";
        assert_eq!(extract_version(stdout).as_deref(), Some("3.14.159"));
    }

    #[test]
    fn version_accepts_a_v_prefix_after_blank_lines() {
        assert_eq!(
            extract_version(b"\r\n \n v24.1.0\n").as_deref(),
            Some("v24.1.0")
        );
    }

    #[test]
    fn version_falls_back_to_stderr_for_blank_stdout() {
        let format = |stdout: &[u8]| {
            format_tool_version(Ok(output::CapturedOutput {
                ending: output::Ending::Exited(0),
                stdout: stdout.to_vec(),
                stderr: b"tool 2.0.0\n".to_vec(),
                elapsed: Duration::ZERO,
            }))
        };
        assert_eq!(format(b" \n"), "2.0.0");
        assert_eq!(format(b"tool 1.0.0\n"), "1.0.0");
        assert_eq!(
            format(b"wrapper said hello\n"),
            "unrecognised version output"
        );
        assert_eq!(format_tool_version(Err(ProbeFailure::Missing)), "not found");
    }

    #[test]
    fn a_host_target_skips_cargo_and_an_unset_target_uses_it() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("env", "host-target-dir");
        std::fs::write(
            root.join("brokkr.toml"),
            "project = \"brokkr\"\n[buildhost]\ntarget = \"fast/target\"\n",
        )
        .unwrap();
        let (_, config, _, _) = crate::config::load_with_sources(console, &root).unwrap();
        let target = resolve_target_dir(&config, "buildhost", &root, || {
            panic!("host target should have skipped Cargo")
        });
        assert_eq!(target.unwrap(), root.join("fast/target"));
        let cargo = root.join("cargo-target");
        let target = resolve_target_dir(&config, "anotherhost", &root, || Ok(cargo.clone()));
        assert_eq!(target.unwrap(), cargo);
        let target =
            resolve_target_dir(&config, "anotherhost", &root, || Err("no metadata".into()));
        assert_eq!(target, Err("no metadata".to_owned()));
    }

    #[test]
    fn metadata_requires_a_target_directory() {
        let stdout =
            br#"{"packages":[],"workspace_members":[],"target_directory":"/cargo-target","workspace_root":"/workspace"}"#;
        assert_eq!(
            directories_from_metadata(stdout).unwrap(),
            (PathBuf::from("/cargo-target"), PathBuf::from("/workspace"))
        );
        let stdout = br#"{"packages":[],"workspace_members":[]}"#;
        assert_eq!(
            directories_from_metadata(stdout),
            Err("cargo metadata did not report a target directory".to_owned())
        );
        assert!(directories_from_metadata(b"wrapper message only").is_err());
    }

    // -----------------------------------------------------------------------
    // parse_cpuinfo / format_ghz
    // -----------------------------------------------------------------------

    #[test]
    fn cpuinfo_typical() {
        let content = "processor\t: 0\n\
                       model name\t: AMD Ryzen 9 5900X 12-Core Processor\n\
                       cpu cores\t: 12\n\
                       processor\t: 1\n\
                       model name\t: AMD Ryzen 9 5900X 12-Core Processor\n\
                       cpu cores\t: 12\n";
        let (model, threads) = parse_cpuinfo(content);
        assert_eq!(
            model.as_deref(),
            Some("AMD Ryzen 9 5900X 12-Core Processor")
        );
        assert_eq!(threads, Some(2));
    }

    #[test]
    fn cpuinfo_empty() {
        let (model, threads) = parse_cpuinfo("");
        assert_eq!(model, None);
        assert_eq!(threads, None);
    }

    #[test]
    fn cpuinfo_missing_model() {
        // ARM cpuinfo often lacks "model name".
        let content = "processor\t: 0\nBogoMIPS\t: 48.00\nprocessor\t: 1\n";
        let (model, threads) = parse_cpuinfo(content);
        assert_eq!(model, None);
        assert_eq!(threads, Some(2));
    }

    #[test]
    fn parallel_budget_reports_the_effective_count_and_its_limits() {
        use crate::cpu_topology::CoreProbe;

        let probe = CoreProbe {
            budget: 2,
            counted: 8,
            cache_domain_detected: true,
            quota: Some(2),
            topology_fallback: false,
        };
        assert_eq!(l3_domain(probe, "AMD Ryzen"), "8 cores per CCX/CCD");
        assert_eq!(
            default_parallel_budget(probe),
            "2 (default budget, CPU quota cap)"
        );

        let probe = CoreProbe {
            cache_domain_detected: false,
            ..probe
        };
        assert_eq!(l3_domain(probe, "AMD Ryzen"), "not detected");
        assert_eq!(
            default_parallel_budget(probe),
            "2 (default budget, affinity-wide physical cores, CPU quota cap)"
        );

        let probe = CoreProbe {
            budget: 4,
            counted: 4,
            cache_domain_detected: false,
            quota: None,
            topology_fallback: true,
        };
        assert_eq!(l3_domain(probe, "AMD Ryzen"), "not detected");
        assert_eq!(
            default_parallel_budget(probe),
            "4 (default budget, topology fallback)"
        );
    }

    #[test]
    fn ghz_from_khz() {
        assert_eq!(format_ghz(4_954_565), "5.0");
        assert_eq!(format_ghz(567_089), "0.6");
        assert_eq!(format_ghz(3_600_000), "3.6");
    }

    // -----------------------------------------------------------------------
    // format_gib
    // -----------------------------------------------------------------------

    #[test]
    fn gib_from_typical_meminfo_total() {
        // MemTotal: 31711476 kB -> 30968 MiB -> 30.2 GiB
        assert_eq!(format_gib(30968), "30.2 GiB");
    }

    #[test]
    fn gib_exact() {
        assert_eq!(format_gib(16384), "16.0 GiB");
    }

    #[test]
    fn gib_zero() {
        assert_eq!(format_gib(0), "0.0 GiB");
    }

    // -----------------------------------------------------------------------
    // extract_kernel_version
    // -----------------------------------------------------------------------

    #[test]
    fn kernel_version_typical() {
        let content = "Linux version 6.18.0-9-generic (builder@host) (gcc 14.2.0)";
        assert_eq!(
            extract_kernel_version(content).as_deref(),
            Some("6.18.0-9-generic")
        );
    }

    #[test]
    fn kernel_version_empty() {
        assert_eq!(extract_kernel_version(""), None);
    }

    #[test]
    fn kernel_version_only_two_words() {
        assert_eq!(extract_kernel_version("Linux version"), None);
    }

    #[test]
    fn kernel_version_exactly_three_words() {
        assert_eq!(
            extract_kernel_version("Linux version 5.4.0").as_deref(),
            Some("5.4.0")
        );
    }

    #[test]
    fn kernel_version_extra_whitespace() {
        // split_whitespace handles multiple spaces/tabs.
        let content = "Linux   version\t6.1.0-rc1  rest";
        assert_eq!(
            extract_kernel_version(content).as_deref(),
            Some("6.1.0-rc1")
        );
    }

    #[test]
    fn kernel_version_single_word() {
        assert_eq!(extract_kernel_version("Linux"), None);
    }
}
