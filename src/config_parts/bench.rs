//! `[bench.*]`, `[bench_params.*]` and `[data]`: the script-bench schema.
//!
//! A bench is a Lua script plus the build settings and params it runs with.
//! This module reads and validates the tables at load; nothing here reads a
//! script file or compiles Lua (`brokkr check`'s `bench` phase does), so a
//! broken script never blocks an unrelated command.
//!
//! Everything a later refusal would have to add is refused here, so a bench
//! table that loads keeps loading: param declarations are parsed strictly and
//! their reference graph (unknown `{param}` references, cycles, collections
//! named in a `from` path) is judged on each bench's effective params, after
//! `uses` has pulled in the shared sets and the bench's own params have
//! replaced theirs. What needs the resolved config (whether a key exists
//! under a `from` path, digests) is judged when a bench runs.
//!
//! `[data]` is reserved for project data that `from` paths walk; brokkr never
//! interprets it beyond requiring a table.

#[path = "bench/dirs.rs"]
mod dirs;
#[path = "bench/domain.rs"]
mod domain;
#[path = "bench/params.rs"]
mod params;
#[path = "bench/recipe.rs"]
mod recipe;

pub(crate) use dirs::{Registry, parse_registry, parse_tests};
pub use domain::{Domain, number_range};
pub use params::{FromSegment, Param, is_param_name};
pub(crate) use recipe::profiling_feature_findings;
pub use recipe::{Before, BuildRecipe};

use super::ConfigSources;
use crate::build::RustProfile;
use crate::error::DevError;
use dirs::{parse_lib, resolved_beside};
use params::{check_references, effective_params, parse_sets};
use recipe::{RawBefore, check_recipe, parse_before};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

brokkr_policy::declare! {
    pub(crate) BENCH_POLICIES in "src/config_parts/bench.rs" {
        const DEFAULT_ITERATIONS: Count(u32) = 3;
        "Script bench iteration count" => "bench.NAME.iterations or bench --iterations";
    }
}

/// One `[bench.NAME]`, its params already composed with the sets it uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bench {
    pub name: String,
    pub script: BenchScript,
    /// The table's own build recipe: what a commit containing every
    /// `before` boundary builds, the live tree's usually.
    pub recipe: BuildRecipe,
    /// `[[bench.NAME.before]]`: the recipes of older commits, each chosen
    /// for a commit that does not contain its boundary. Unordered as
    /// written; a run orders them by ancestry (`brokkr man bench-config`).
    pub before: Vec<Before>,
    /// Default iteration count when the command line gives none.
    pub iterations: u32,
    /// `deadline = SECONDS`: the most one iteration may take, from its Lua
    /// state's setup through `bench()`'s return. `None` is unbounded;
    /// `--deadline` overrides it.
    pub deadline: Option<std::time::Duration>,
    /// `rustflags = [...]`: rustc flags added to the build at the live cargo
    /// layer, literal tokens and param splices in order. `None` when the key
    /// is absent: the build is the plain one, in cargo's own target dir. Set,
    /// even to an empty list, the build is isolated by its resolved recipe.
    pub rustflags: Option<Vec<FlagPart>>,
    /// The `[bench_params]` sets this bench pulled in, in the order given.
    pub uses: Vec<String>,
    /// The effective params: every used set's, then the bench's own, which
    /// replace a set's param of the same name whole.
    pub params: BTreeMap<String, Param>,
    /// The top-level `bench_lib` directory every bench's `require` loads
    /// modules from, `None` when unset.
    pub library: Option<PathBuf>,
    /// The devs' notes on the bench: description, version, date and
    /// changelog, every one valid when the config loaded.
    pub annotations: super::bench_annotations::Annotations,
}

/// One entry of a bench's `rustflags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagPart {
    /// A token passed as written.
    Literal(String),
    /// `{ from_param = "NAME" }`: the array of strings at the key the scalar
    /// `from` param NAME selected, spliced in place (empty adds nothing).
    Splice(String),
}

/// Where a bench's Lua lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchScript {
    /// `script = "..."`, inline in the config file `declared_in`.
    Inline {
        source: String,
        declared_in: PathBuf,
        /// The map in the text that supplied `source`, or why it is unavailable.
        lines: Result<crate::bench::script_lines::LineMap, String>,
    },
    /// `script_file = "..."`, resolved against the directory of the config
    /// file that set it (`declared_in`) to the absolute `path`.
    File { path: PathBuf, declared_in: PathBuf },
}

/// A bench or set name: the argument `brokkr bench` takes, so it may not
/// start with `-`.
fn is_bench_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBench {
    iterations: Option<std::num::NonZeroU32>,
    deadline: Option<toml::Value>,
    script: Option<String>,
    script_file: Option<String>,
    target: Option<String>,
    profile: Option<RustProfile>,
    #[serde(default)]
    features: Vec<String>,
    default_features: Option<bool>,
    #[serde(default)]
    hotpath_features: Vec<String>,
    #[serde(default)]
    alloc_features: Vec<String>,
    rustflags: Option<Vec<toml::Value>>,
    #[serde(default)]
    before: Vec<RawBefore>,
    #[serde(default)]
    uses: Vec<String>,
    #[serde(default)]
    params: BTreeMap<String, toml::Value>,
}

/// Parse the benches and their shared library from the composed table.
/// Return the library path even when no bench is declared, for contract
/// tests and the registry. `sources` locates the file that set each path.
pub(crate) fn parse(
    table: &toml::Table,
    sources: &ConfigSources,
) -> Result<(BTreeMap<String, Bench>, Option<PathBuf>), DevError> {
    if let Some(data) = table.get("data")
        && !data.is_table()
    {
        return Err(DevError::Config(
            "data must be a table: [data] holds project data that bench params select from".into(),
        ));
    }
    let sets = parse_sets(table)?;
    let library = parse_lib(table, sources)?;
    let Some(value) = table.get("bench") else {
        return Ok((BTreeMap::new(), library));
    };
    let benches = value
        .as_table()
        .ok_or_else(|| DevError::Config("bench must be a table of [bench.NAME] tables".into()))?;
    let mut out = BTreeMap::new();
    for (name, value) in benches {
        let mut bench = parse_bench(name, value, &sets, sources)?;
        bench.library.clone_from(&library);
        out.insert(name.clone(), bench);
    }
    Ok((out, library))
}

fn parse_bench(
    name: &str,
    value: &toml::Value,
    sets: &BTreeMap<String, BTreeMap<String, Param>>,
    sources: &ConfigSources,
) -> Result<Bench, DevError> {
    let at = format!("[bench.{name}]");
    let err = |msg: String| DevError::Config(format!("{at}: {msg}"));
    if !is_bench_name(name) {
        return Err(err(
            "a bench name is letters, digits, '_' and '-', not starting with '-'".into(),
        ));
    }
    let Some(table) = value.as_table() else {
        return Err(DevError::Config(format!("{at} must be a table")));
    };
    let annotations = super::bench_annotations::Annotations::read(table);
    if let Some(problem) = annotations.problems().first() {
        return Err(err(problem.clone()));
    }
    let mut rest = table.clone();
    for key in super::bench_annotations::KEYS {
        rest.remove(key);
    }
    let raw: RawBench = toml::Value::Table(rest)
        .try_into()
        .map_err(|e: toml::de::Error| err(e.to_string()))?;
    let script = bench_script(name, raw.script, raw.script_file, sources).map_err(err)?;
    let recipe = BuildRecipe {
        target: raw.target,
        profile: raw.profile,
        features: raw.features,
        default_features: raw.default_features.unwrap_or(true),
        hotpath_features: raw.hotpath_features,
        alloc_features: raw.alloc_features,
    };
    check_recipe(&recipe).map_err(err)?;
    let before = parse_before(raw.before, &recipe).map_err(err)?;
    let deadline = match &raw.deadline {
        None => None,
        Some(toml::Value::Float(seconds)) => Some(deadline(*seconds)),
        #[allow(clippy::cast_precision_loss)] // A deadline that large is unbounded anyway.
        Some(toml::Value::Integer(seconds)) => Some(deadline(*seconds as f64)),
        Some(other) => Some(Err(format!("{other} is not a number of seconds"))),
    }
    .transpose()
    .map_err(|why| err(format!("deadline {why}")))?;
    let params = effective_params(&raw.uses, raw.params, sets).map_err(err)?;
    check_references(&params).map_err(err)?;
    let rustflags = raw
        .rustflags
        .map(|list| parse_rustflags(&list, &params))
        .transpose()
        .map_err(err)?;
    Ok(Bench {
        name: name.to_owned(),
        script,
        recipe,
        before,
        iterations: raw
            .iterations
            .map_or(DEFAULT_ITERATIONS, std::num::NonZeroU32::get),
        deadline,
        rustflags,
        uses: raw.uses,
        params,
        library: None,
        annotations,
    })
}

/// An iteration deadline of `seconds`: finite and above zero, fractions
/// allowed, as the bench's `deadline` key and `--deadline` both take it.
/// `Err` says why not, in words that follow the value's name.
pub fn deadline(seconds: f64) -> Result<std::time::Duration, String> {
    std::time::Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|limit| !limit.is_zero())
        .ok_or_else(|| format!("{seconds} is not a finite number of seconds above zero"))
}

/// A bench's `rustflags`: each entry a token string or `{ from_param =
/// "NAME" }` naming a scalar `from` param of the bench, whose selected entry
/// is checked to be an array of strings when the bench binds.
fn parse_rustflags(
    list: &[toml::Value],
    params: &BTreeMap<String, Param>,
) -> Result<Vec<FlagPart>, String> {
    list.iter()
        .map(|item| match item {
            toml::Value::String(token) => match brokkr_cargo_flags::token_problem(token) {
                Some(problem) => Err(format!("rustflags token {token:?} {problem}")),
                None => Ok(FlagPart::Literal(token.clone())),
            },
            toml::Value::Table(table) => {
                let name = match (table.len(), table.get("from_param")) {
                    (1, Some(toml::Value::String(name))) => name,
                    _ => {
                        return Err(
                            "a rustflags table is exactly { from_param = \"NAME\" }".to_owned()
                        );
                    }
                };
                let Some(param) = params.get(name) else {
                    return Err(format!(
                        "rustflags splices from_param {name:?}, which is not a param of the bench"
                    ));
                };
                if !matches!(param.domain, Domain::From(_)) || param.many {
                    return Err(format!(
                        "rustflags splices from_param {name:?}: the source is a scalar `from` \
                         param, whose selected entry is an array of flags"
                    ));
                }
                Ok(FlagPart::Splice(name.clone()))
            }
            _ => Err("a rustflags entry is a token string or { from_param = \"NAME\" }".to_owned()),
        })
        .collect()
}

fn bench_script(
    name: &str,
    script: Option<String>,
    script_file: Option<String>,
    sources: &ConfigSources,
) -> Result<BenchScript, String> {
    let declaring = |field: &str| {
        sources
            .value_origin(&["bench", name, field])
            .ok_or_else(|| format!("no config file is recorded as setting {field}"))
    };
    match (script, script_file) {
        (Some(_), Some(_)) => Err(
            "sets both script and script_file - give the Lua inline or name its file, not both"
                .into(),
        ),
        (None, None) => Err("needs script (inline Lua) or script_file (a .lua file)".into()),
        (Some(source), None) => {
            if source.trim().is_empty() {
                return Err("script is blank".into());
            }
            let origin = declaring("script")?;
            Ok(BenchScript::Inline {
                source,
                declared_in: origin.file.to_path_buf(),
                lines: sources.inline_script_lines(origin.file, name),
            })
        }
        (None, Some(file)) => {
            if file.trim().is_empty() {
                return Err("script_file is blank".into());
            }
            let origin = declaring("script_file")?;
            Ok(BenchScript::File {
                path: resolved_beside(&origin.base.join(file)),
                declared_in: origin.file.to_path_buf(),
            })
        }
    }
}

#[cfg(test)]
#[path = "bench/tests.rs"]
mod tests;
