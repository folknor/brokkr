//! Typed policy declarations shared by enforcement and the operator index.

use std::io::{self, Write};

mod declaration;

// The standalone binaries use these constants for enforcement.
#[allow(dead_code)]
mod rustc_guard;
#[allow(dead_code)]
mod server_deploy;
#[allow(dead_code)]
mod server_limits;
pub(crate) use declaration::{Policy, Value, declare};

/// This table also supplies the generated part of the developer index.
pub(crate) fn write_index(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "| Policy | Default | Override | Owner |")?;
    writeln!(out, "| --- | --- | --- | --- |")?;
    for policy in [
        crate::test_runner::ceilings::CEILING_POLICIES,
        crate::check_cmd::WATCHDOG_POLICIES,
        crate::test_runner::LISTING_POLICIES,
        crate::check_cmd::BUILD_VERIFIER_POLICIES,
        crate::cargo_env::EVALUATION_POLICIES,
        crate::test_runner::PLAN_POLICIES,
        crate::check_cmd::BINARY_TIMINGS_POLICIES,
        crate::check_cmd::PARALLEL_POLICIES,
        crate::check_cmd::PHASE_POLICIES,
        crate::check_cmd::CHECK_VERDICT_POLICIES,
        crate::output::console::CONSOLE_POLICIES,
        crate::check_cmd::JOURNAL_POLICIES,
        crate::test_runner::PROCGROUP_POLICIES,
        crate::output::child::CHILD_POLICIES,
        crate::test_runner::HARNESS_SHIM_POLICIES,
        crate::test_runner::EVIDENCE_POLICIES,
        crate::test_cmd::TEST_SELECTION_POLICIES,
        crate::config::CONFIG_PARSER_POLICIES,
        crate::check_cmd::CONVENTIONS_POLICIES,
        crate::script_check::SCRIPT_CHECK_POLICIES,
        crate::textlint::TEXTLINT_POLICIES,
        crate::target_platform::TARGET_PLATFORM_POLICIES,
        crate::lockfile::HOLD_PROTOCOL_POLICIES,
        crate::lockfile::queue::QUEUE_POLICIES,
        crate::pending_lock::PENDING_LOCK_POLICIES,
        crate::lock_cmd::LOCK_CMD_POLICIES,
        crate::lockfile::collector::COLLECTOR_POLICIES,
        crate::lock_service::SERVICE_POLICIES,
        crate::lockfile::RECORD_POLICIES,
        crate::guard::GUARD_POLICIES,
        crate::lockfile::report::REPORT_POLICIES,
        crate::lockfile::observe::OBSERVE_POLICIES,
        crate::lockfile::cgroup::CGROUP_POLICIES,
        crate::stray::STRAY_POLICIES,
        crate::process::PROCESS_TABLE_POLICIES,
        crate::process::REAP_POLICIES,
        crate::reservations::STORE_POLICIES,
        crate::fstrim::FSTRIM_POLICIES,
        crate::oom::OOM_POLICIES,
        crate::bench::runner::BENCH_RUNNER_POLICIES,
        crate::bench::runner::BENCH_ROUND_POLICIES,
        crate::bench::store::schedule::SCHEDULE_POLICIES,
        crate::bench::LUA_POLICIES,
        crate::bench::host_trace::HOST_TRACE_POLICIES,
        crate::bench::runner::BENCH_HOST_POLICIES,
        crate::bench::store::DOCUMENT_POLICIES,
        crate::bench::JSON_POLICIES,
        crate::bench::store::STORE_POLICIES,
        crate::bench::cache::CACHE_POLICIES,
        crate::bench::store::SQLITE_POLICIES,
        crate::bench::results::RESULT_TABLE_POLICIES,
        crate::bench::results::CONFIG_DIFF_POLICIES,
        crate::bench::evidence::EVIDENCE_POLICIES,
        crate::bench::store::wire::WIRE_POLICIES,
        crate::bench::store::wire::WIRE_SERVER_POLICIES,
        crate::bench::remote::REMOTE_POLICIES,
        crate::sidecar::SIDECAR_POLICIES,
        crate::disk_gate::DISK_GATE_POLICIES,
        crate::worktree_record::WORKTREE_RECORD_POLICIES,
        crate::worktree_lfs::WORKTREE_LFS_POLICIES,
        crate::deps::CCU_POLICIES,
        crate::serve::SERVE_POLICIES,
        crate::serve::REGISTRY_POLICIES,
        crate::serve::SERVE_LOG_POLICIES,
        crate::litehtml::cmd::LITEHTML_CMD_POLICIES,
        crate::litehtml::runtime::LITEHTML_RUNTIME_POLICIES,
        crate::config::project_config::litehtml::LITEHTML_CONFIG_POLICIES,
        crate::cli::CLI_DEFAULT_POLICIES,
        crate::wc::WC_POLICIES,
        crate::man::MAN_POLICIES,
        crate::tree_policy::TREE_POLICY_POLICIES,
        crate::test_runner::BUDGET_POLICIES,
        crate::process::child_wait::CHILD_WAIT_POLICIES,
        crate::process::pipe_capture::PIPE_CAPTURE_POLICIES,
        crate::bench::PUBLICATION_POLICIES,
        crate::config::bench::BENCH_POLICIES,
        crate::check_cmd::NEXTEST_LANE_POLICIES,
        rustc_guard::RUSTC_GUARD_POLICIES,
        server_limits::SERVER_LIMITS_POLICIES,
        server_deploy::SERVER_DEPLOY_POLICIES,
    ]
    .into_iter()
    .flatten()
    {
        let Policy { owner, purpose, default, override_option } = policy;
        write_row(out, purpose, default, *override_option, owner)?;
    }
    write_script_policies(
        out,
        "src/litehtml/capture.js",
        crate::litehtml::runtime::CAPTURE_POLICY,
    )?;
    write_script_policies(
        out,
        "scripts/litehtml-prepare/prepare.js",
        crate::litehtml::runtime::PREPARE_POLICY,
    )
}

fn write_row(
    out: &mut impl Write,
    purpose: &str,
    default: &Value<'_>,
    override_option: Option<&str>,
    owner: &str,
) -> io::Result<()> {
    write!(out, "| {purpose} | {default} | ")?;
    if let Some(option) = override_option {
        write!(out, "`{option}`")?;
    } else {
        write!(out, "Fixed")?;
    }
    writeln!(out, " | `{owner}` |")
}

#[derive(serde::Deserialize)]
struct ScriptPolicy<'a> {
    purpose: &'a str,
    #[serde(flatten, borrow)]
    default: Value<'a>,
}

fn write_script_policies(out: &mut impl Write, owner: &str, json: &'static str) -> io::Result<()> {
    let declarations: std::collections::BTreeMap<&str, ScriptPolicy<'_>> =
        serde_json::from_str(json).map_err(io::Error::other)?;
    for policy in declarations.into_values() {
        write_row(out, policy.purpose, &policy.default, None, owner)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn reference_index_matches_catalogues() {
        let reference = include_str!("../reference/check-internals.md");
        let (_, generated) = reference
            .split_once("<!-- BEGIN GENERATED POLICY INDEX -->\n")
            .expect("generated index start");
        let (table, _) = generated
            .split_once("<!-- END GENERATED POLICY INDEX -->")
            .expect("generated index end");
        let mut rendered = Vec::new();
        super::write_index(&mut rendered).expect("render policy index");
        assert_eq!(
            table,
            std::str::from_utf8(&rendered).expect("UTF-8 policy index"),
            "refresh the generated table with brokkr env --policies"
        );
    }
}
