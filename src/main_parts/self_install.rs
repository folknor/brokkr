//! One locked Cargo install when this brokkr cannot decode its own checkout.
//! The replacement takes over the same process for normal dispatch and stamping.

use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::process::spawn::ChildPolicy;
use crate::project::{self, Project};
use crate::{config, context, manifest, startup};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};

// Private argv[0] survives exec without leaking a retry flag to child commands.
pub(super) const RETRY: &str = "brokkr-self-install";

pub(crate) fn own_manifests(dir: &Path) -> bool {
    let package = |path: &str, name: &str| {
        manifest::read_manifest(&dir.join(path))
            .is_ok_and(|doc| manifest::package_name(&doc) == Some(name))
    };
    package("Cargo.toml", Project::Brokkr.name())
        && package("cargo-front/Cargo.toml", brokkr_build_plan::FRONT_END)
        && dir.join("Cargo.lock").is_file()
}

// Composition retains the inputs for the ordinary post-queue install check.
// Inspect only identity and the install veto, leaving new keys to the replacement.
fn own_checkout(console: &ConsoleSession, dir: &Path) -> Option<config::ConfigSources> {
    if !own_manifests(dir) {
        return None;
    }
    let sources = config::compose(console, &dir.join("brokkr.toml")).ok()?;
    let doc = sources.composed();
    if doc.get("project")?.as_str()? != Project::Brokkr.name()
        || doc
            .get("bin")
            .and_then(|bin| bin.get("install_enabled"))
            .is_some_and(|value| value.as_bool() != Some(true))
    {
        return None;
    }
    Some(sources)
}

pub(super) fn recover(
    console: &ConsoleSession,
    error: DevError,
    args: &[String],
) -> Result<(), DevError> {
    // Recovery has its own exec and must never replay its bootstrap.
    crate::restart::disable();
    if crate::restart::resumed()
        || startup::raw_argv()
            .first()
            .is_some_and(|name| name == RETRY)
    {
        return Err(error);
    }
    let Some(sources) = own_checkout(console, startup::cwd()?) else {
        return Err(error);
    };
    console.warn(&format!("{error}\ntrying a locked brokkr self-install"));
    let replacement = install(console, &sources)?;
    // The hold and tree edit must both be gone before the new install queues.
    // -C has already changed our working directory.
    let failure = ChildPolicy::plain_command(&replacement)
        .arg0(RETRY)
        .args(args)
        .exec();
    Err(DevError::Refused(format!(
        "cannot restart brokkr install with {}: {failure}",
        crate::output::path(&replacement)
    )))
}

fn install(console: &ConsoleSession, sources: &config::ConfigSources) -> Result<PathBuf, DevError> {
    let (state, build) = project::unconfigured_roots()?;
    let lock = context::acquire_cmd_lock(console, Some(&Project::Brokkr), &state, &build, None)?;
    let dir = build.as_path();
    project::verify_install_config(dir, Some((dir, sources)))?;
    if !own_manifests(dir) {
        return Err(DevError::Refused(
            "brokkr checkout changed while self-install waited for the lock".into(),
        ));
    }
    let _edit = lock.edit_tree(console, dir, &crate::tree_policy::TreePolicy::default())?;
    crate::runnables::install_self(console, &lock, dir)
}
