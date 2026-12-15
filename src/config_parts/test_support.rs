//! Fixtures the config tests share across modules.

#![allow(clippy::unwrap_used, clippy::unwrap_in_result)]

use std::collections::{BTreeMap, HashMap};

use super::hosts::{Dataset, DatasetExpect, HostConfig};
use super::{ConfigSources, DevConfig, ScriptCheck};
use crate::error::DevError;
use crate::preflight::TreeDigestVersion;

pub(super) fn make_config(hosts: HashMap<String, HostConfig>) -> DevConfig {
    DevConfig {
        hosts,
        dependency_rules: Vec::new(),
        check: Vec::new(),
        lint_sweeps: Vec::new(),
        test: None,
        quarantine: Vec::new(),
        capture_env: Vec::new(),
        gremlins: None,
        header: None,
        textlint: Vec::new(),
        script_checks: Vec::new(),
        manifest: None,
        rustdoc: None,
        deps: None,
        lints: None,
        bin: None,
        programs: BTreeMap::new(),
        stacks: BTreeMap::new(),
        install_steps: Vec::new(),
        member_check: None,
        fixture_lints: Vec::new(),
        disable_toolchain: false,
        strip_rustflags: Vec::new(),
        cargo_env: BTreeMap::new(),
        benches: BTreeMap::new(),
        bench_lib: None,
        bench_registry: None,
        bench_tests: None,
        included_config_files: Vec::new(),
        results_server: None,
    }
}

/// The shared sections of a table composed from no files: what a bench's
/// script location needs is absent, so bench tests go through `compose`.
pub(crate) fn parse_dev_config(table: &toml::Table) -> Result<DevConfig, DevError> {
    super::parse_dev_config(&ConfigSources::synthetic(table.clone()))
}

/// A well-formed 32-hex XXH128 pin made of one repeated hex digit.
pub(super) fn hex32(digit: char) -> String {
    digit.to_string().repeat(32)
}

pub(super) fn pin(digit: char) -> crate::preflight::FileDigest {
    hex32(digit).parse().unwrap()
}

pub(super) fn empty_dataset() -> Dataset {
    Dataset {
        origin: None,
        download_date: None,
        bbox: None,
        getid_ids: None,
        getparents_ids: None,
        data_dir: None,
        pbf: HashMap::new(),
        osc: HashMap::new(),
        pmtiles: HashMap::new(),
        polygon: HashMap::new(),
        snapshot: HashMap::new(),
        expect: DatasetExpect::default(),
        path: None,
        xxh128: None,
        tree_digest: TreeDigestVersion::Legacy,
    }
}

pub(super) fn script_checks_of(src: &str) -> Result<Vec<ScriptCheck>, DevError> {
    let table: toml::map::Map<String, toml::Value> = toml::from_str(src).unwrap();
    super::script_check::parse(&table)
}

/// One `[[script_check]]` of each cadence that is not the default.
pub(super) const GATE_AND_OFF_SCRIPTS: &str = r#"
[[script_check]]
name = "fmt"
command = "a"
expect = "ok"

[[script_check]]
name = "miri"
command = "b"
expect = "ok"
when = "gate"

[[script_check]]
name = "slow"
command = "c"
expect = "ok"
when = "off"
"#;

pub(super) fn root_table(text: &str) -> toml::map::Map<String, toml::Value> {
    let v: toml::Value = toml::from_str(text).unwrap();
    v.as_table().unwrap().clone()
}
