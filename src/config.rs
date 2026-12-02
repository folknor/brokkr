//! Loading, composing and validating `brokkr.toml`.
//!
//! `bench`, `bench_annotations`, `check` and `project_config` are ordinary
//! submodules under `config_parts/`. `schema.rs`, `parser.rs`, `compose.rs`,
//! `user.rs` and `tests.rs` are `include!`d instead, so those five files share
//! this one namespace: the serde schemas, every table's parser, the include
//! and user-layer composition, and their tests.

use crate::output::ConsoleSession;
#[path = "config_parts/bench.rs"]
pub mod bench;
#[path = "config_parts/bench_annotations.rs"]
pub mod bench_annotations;
#[path = "config_parts/check.rs"]
pub mod check;
#[path = "config_parts/project_config/mod.rs"]
pub mod project_config;

include!("config_parts/schema.rs");
include!("config_parts/parser.rs");
include!("config_parts/compose.rs");
include!("config_parts/user.rs");
include!("config_parts/tests.rs");

// Never compiled: rustfmt does not follow `include!`, but it follows module
// declarations whatever their cfg, so these put every file included above in
// the walk of `brokkr fmt` and check's `fmt` phase. A new `include!` here
// needs its declaration too.
#[cfg(false)]
#[path = "config_parts/compose.rs"]
mod compose_source;
#[cfg(false)]
#[path = "config_parts/parser.rs"]
mod parser_source;
#[cfg(false)]
#[path = "config_parts/schema.rs"]
mod schema_source;
#[cfg(false)]
#[path = "config_parts/tests.rs"]
mod tests_source;
#[cfg(false)]
#[path = "config_parts/user.rs"]
mod user_source;

/// Load a project config while retaining the composition provenance for
/// callers that need to report or apply file-level policy without composing
/// the config a second time.
pub fn load_with_sources(
    console: &ConsoleSession,
    project_root: &Path,
) -> Result<
    (
        crate::project::Project,
        DevConfig,
        project_config::ProjectConfig,
        ConfigSources,
    ),
    crate::error::DevError,
> {
    let (root, mut sources) = compose(console, &project_root.join("brokkr.toml"))?;
    let project = parse_project(&root)?;
    let project_config = project_config::ProjectConfig::parse(console, &project, &root)?;
    let mut config = parse_dev_config(&root, &sources)?;
    refuse_gate_scripts_without_gate(&config, sources.user_layer().map(|u| &u.script_check_names))?;
    config.included_config_files = sources.included().to_vec();
    sources.composed = root;
    Ok((project, config, project_config, sources))
}
