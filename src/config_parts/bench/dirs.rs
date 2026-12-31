//! The top-level bench directories: `bench_lib`, `bench_tests` and the
//! `bench_scripts` registry, each resolved beside the file that set it.

use crate::config::ConfigSources;
use crate::error::DevError;
use std::path::PathBuf;

/// Parse the optional top-level `bench_lib = "dir"`: the directory a bench
/// script's `require(name)` loads modules from, resolved against the
/// directory of the config file that set it, as `script_file` is. Claimed
/// only as a string: a `[bench_lib]` table is a hostname section, as it
/// always was (`parser::VALUE_KEYS`).
pub(super) fn parse_lib(
    table: &toml::Table,
    sources: &ConfigSources,
) -> Result<Option<PathBuf>, DevError> {
    let Some(value) = table.get("bench_lib").filter(|value| !value.is_table()) else {
        return Ok(None);
    };
    let dir = value.as_str().ok_or_else(|| {
        DevError::Config(
            "bench_lib must be a string: the directory bench scripts require modules from".into(),
        )
    })?;
    if dir.trim().is_empty() {
        return Err(DevError::Config("bench_lib is blank".into()));
    }
    let origin = sources.value_origin(&["bench_lib"]).ok_or_else(|| {
        DevError::Config("bench_lib: no config file is recorded as setting it".into())
    })?;
    Ok(Some(resolved_beside(&origin.base.join(dir))))
}

/// Parse the optional top-level `bench_tests = "dir"`: the directory of
/// contract-test files (`brokkr man bench`, Contract tests), resolved
/// beside the config file that set it. Claimed only as a string, like
/// `bench_lib`.
pub(crate) fn parse_tests(
    table: &toml::Table,
    sources: &ConfigSources,
) -> Result<Option<PathBuf>, DevError> {
    let Some(value) = table.get("bench_tests").filter(|value| !value.is_table()) else {
        return Ok(None);
    };
    let dir = value.as_str().ok_or_else(|| {
        DevError::Config(
            "bench_tests must be a string: the directory of bench contract-test files".into(),
        )
    })?;
    if dir.trim().is_empty() {
        return Err(DevError::Config("bench_tests is blank".into()));
    }
    let origin = sources.value_origin(&["bench_tests"]).ok_or_else(|| {
        DevError::Config("bench_tests: no config file is recorded as setting it".into())
    })?;
    Ok(Some(resolved_beside(&origin.base.join(dir))))
}

/// The optional bench-script registry: `bench_scripts = "dir"` and
/// `bench_scripts_exempt = ["path", ...]`. With it set, `brokkr check`'s
/// `bench` phase refuses every bench whose script is inline or whose
/// `script_file` lies outside `dir`, and every `.lua` entry under `dir` that
/// no bench's `script_file` names, that is not a module `bench_lib` loads,
/// and that no exemption covers (`crate::bench::check_registry`). The load
/// refuses neither: a misplaced script fails the check, not every command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registry {
    /// The scripts directory, resolved beside the file that set it.
    pub(crate) dir: PathBuf,
    /// Each a file or a directory covering everything below it, resolved
    /// beside the file that set the list. Matched by the location of the
    /// entry, never what a link names.
    pub(crate) exempt: Vec<PathBuf>,
    /// `bench_lib`, whose modules the registry excuses.
    pub(crate) library: Option<PathBuf>,
}

/// Parse `bench_scripts` and `bench_scripts_exempt`. Both are claimed only
/// as non-table values, like `bench_lib` (`parser::VALUE_KEYS`).
pub(crate) fn parse_registry(
    table: &toml::Table,
    sources: &ConfigSources,
    library: Option<&std::path::Path>,
) -> Result<Option<Registry>, DevError> {
    let value_of = |key: &str| table.get(key).filter(|value| !value.is_table());
    let base_of = |key: &str| {
        sources
            .value_origin(&[key])
            .map(|origin| origin.base.to_path_buf())
            .ok_or_else(|| {
                DevError::Config(format!("{key}: no config file is recorded as setting it"))
            })
    };
    let exempt = match value_of("bench_scripts_exempt") {
        None => None,
        Some(value) => {
            let shape = || {
                DevError::Config(
                    "bench_scripts_exempt must be a list of strings: the files and directories \
                     under bench_scripts no bench need name"
                        .into(),
                )
            };
            let items = value.as_array().ok_or_else(shape)?;
            let base = base_of("bench_scripts_exempt")?;
            let mut out = Vec::new();
            for item in items {
                let path = item.as_str().ok_or_else(shape)?;
                if path.trim().is_empty() {
                    return Err(DevError::Config(
                        "bench_scripts_exempt holds a blank path".into(),
                    ));
                }
                let joined = base.join(path);
                // A path ending in `..` has no name to keep as spelled: it
                // is a directory, resolved whole, so it can contain the
                // walk's canonical paths.
                out.push(if joined.file_name().is_none() {
                    std::fs::canonicalize(&joined).unwrap_or(joined)
                } else {
                    resolved_beside(&joined)
                });
            }
            Some(out)
        }
    };
    let Some(value) = value_of("bench_scripts") else {
        if exempt.is_some() {
            return Err(DevError::Config(
                "bench_scripts_exempt is set without bench_scripts, the directory it exempts from"
                    .into(),
            ));
        }
        return Ok(None);
    };
    let dir = value.as_str().ok_or_else(|| {
        DevError::Config(
            "bench_scripts must be a string: the directory every bench script lives under".into(),
        )
    })?;
    if dir.trim().is_empty() {
        return Err(DevError::Config("bench_scripts is blank".into()));
    }
    Ok(Some(Registry {
        dir: resolved_beside(&base_of("bench_scripts")?.join(dir)),
        exempt: exempt.unwrap_or_default(),
        library: library.map(std::path::Path::to_path_buf),
    }))
}

/// `path` with its directory resolved on disk, so a `script_file` or
/// `bench_lib` spelled through `..` (`brokkr.d/../benches/x.lua`) records as
/// the one file it names. `..` is resolved by the filesystem, never dropped
/// textually: through a linked directory it need not undo the component
/// before it. The last component is kept as spelled, so a linked script is
/// named as itself. A directory that cannot be resolved leaves the path as
/// joined, for the read to report.
pub(super) fn resolved_beside(path: &std::path::Path) -> PathBuf {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return path.to_path_buf();
    };
    match std::fs::canonicalize(dir) {
        Ok(dir) => dir.join(name),
        Err(_) => path.to_path_buf(),
    }
}
