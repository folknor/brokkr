//! The top-level key grammar: which keys are brokkr's sections, which it
//! claims only as non-table values, and which are hostname sections. Every
//! reader that classifies a top-level key (the section decoders, the bench
//! resolved view) asks here, so the classification has one definition.

use super::project_config;

/// Top-level keys owned by brokkr rather than hostnames. Composition consumes
/// `include` before this parser sees the merged table; it stays here so the
/// parser and the config reference share one key universe. Project-owned
/// sections are reserved too; their names live with their acceptance rule in
/// `project_config::PROJECT_SECTIONS`.
pub(super) const SECTIONS: &[&str] = &[
    "project",
    "include",
    "host",
    "dependency_rule",
    "check",
    "test",
    "quarantine",
    "capture_env",
    "gremlins",
    "header",
    "textlint",
    "textlint_preset",
    "script_check",
    "manifest",
    "rustdoc",
    "deps",
    "clippy",
    "lints",
    "bin",
    "stack",
    "member_check",
    "fixture_lint",
    "disable_toolchain",
    "cargo_env",
    "bench",
    "bench_params",
    "data",
];

/// Top-level keys brokkr claims only when their value is not a table. A
/// non-table top-level value has never loaded, so claiming one breaks no
/// config, while a table under the same name stays the hostname section it
/// always was - the kernel accepts any bytes as a hostname. An array of tables
/// is not a table, so `[[lint_sweep]]` is claimed while a `[lint_sweep]`
/// hostname section keeps loading.
pub(super) const VALUE_KEYS: &[&str] = &[
    "strip_rustflags",
    "lint_sweep",
    "install",
    "bench_lib",
    "bench_scripts",
    "bench_scripts_exempt",
    "bench_tests",
];

/// Whether the top-level `key`, holding `value`, is a `[<hostname>]` section
/// (or, not being a table, a misplaced one): neither a reserved section, nor
/// a value key brokkr claims. The explicit `[host]` namespace is a reserved
/// section. A script bench's resolved view (`crate::bench::view`) drops
/// exactly these.
pub(crate) fn is_host_key(key: &str, value: &toml::Value) -> bool {
    // A legacy host called `program` can use any of the accepted host fields,
    // including opaque tilegen tables. Give that existing shape precedence.
    if key == "program" {
        return super::hosts::is_host_section(key, value);
    }
    if SECTIONS.contains(&key)
        || project_config::PROJECT_SECTIONS
            .iter()
            .any(|section| section.key == key)
    {
        return false;
    }
    value.is_table() || !VALUE_KEYS.contains(&key)
}
