//! Plans for graph readers. Cargo can write its layout and probes
//! in scratch. Only a matching checkout's existing fingerprints are evidence.

use super::{Call, metadata, program, request};
use crate::cargo::packages::WorkspaceMembers;
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::removal;
use brokkr_build_plan::{Action, Plan};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

struct Destination {
    scratch: PathBuf,
    existing: Option<PathBuf>,
}

pub(crate) struct Inspection<'a> {
    console: &'a ConsoleSession,
    root: PathBuf,
    directory: File,
    parent: File,
    evidence: bool,
    targets: BTreeMap<PathBuf, Destination>,
}

impl<'a> Inspection<'a> {
    pub(crate) fn new(console: &'a ConsoleSession, evidence: bool) -> Result<Self, DevError> {
        let state = crate::user_dirs::brokkr_state_dir()
            .ok_or_else(|| DevError::Config("no state directory for graph planning".into()))?;
        crate::build_store::check_path(&state)?;
        fs::create_dir_all(&state)?;
        let state = state.canonicalize()?;
        let parent = File::open(&state)?;
        for entry in fs::read_dir(&state)?.flatten() {
            let name = entry.file_name();
            let Some(token) = name
                .to_str()
                .and_then(|s| s.strip_prefix("graph-"))
                .and_then(brokkr_lock::RunToken::parse)
            else {
                continue;
            };
            let Ok(dir) = removal::open_dir(&parent, &name) else {
                continue;
            };
            if let Ok(mark) = marker(&token, &dir)
                && removal::open_dir(&dir, mark.as_ref()).is_ok()
            {
                reclaim(console, &parent, &entry.path(), &dir);
            }
        }
        let token = brokkr_lock::RunToken::try_mint()?;
        let root = state.join(format!("graph-{}", token.as_str()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let directory = File::open(&root)?;
        directory.try_lock_shared().map_err(io::Error::from)?;
        fs::create_dir(root.join(marker(&token, &directory)?))?;
        Ok(Self {
            directory,
            parent,
            console,
            root,
            evidence,
            targets: BTreeMap::new(),
        })
    }

    pub(crate) fn plan(&mut self, call: &Call<'_>) -> Result<Plan, DevError> {
        let workspace = metadata::load(
            self.console,
            call.cwd,
            metadata::Query::workspace(),
            call.env,
            call.phase,
        )?;
        let mut request = request::parse(call.args, call.cwd, &WorkspaceMembers::of(&workspace))?;
        let target = if request.target_dir.as_os_str().is_empty() {
            PathBuf::from(&workspace.target_directory)
        } else {
            call.cwd.join(&request.target_dir)
        };
        let target = target.canonicalize().unwrap_or(target);
        let index = self.targets.len();
        let dest = self.targets.entry(target.clone()).or_insert_with(|| {
            let existing = self
                .evidence
                .then(|| {
                    crate::build_store::listing(&target)
                        .ok()??
                        .recorded_target(&workspace.workspace_root)
                        .ok()?
                })
                .flatten();
            Destination {
                scratch: self.root.join(index.to_string()),
                existing,
            }
        });
        request.target_dir.clone_from(&dest.scratch);
        request.action = Action::Plan;
        // A check can update one lockfile across several targets in phase
        // order. Inspection walks in a different order and must never resolve anew.
        request.locked = true;
        request.plan = self.root.join("plan");
        request.outcome = self.root.join("outcome");
        let file = self.root.join("request");
        brokkr_build_plan::write(&file, &request).map_err(|e| DevError::Build(e.to_string()))?;
        let planning = crate::recording::span("inspection");
        let captured = output::child::run_front_end(
            self.console,
            &program()?,
            &file,
            call,
            output::child::prepare_front_end(self.console, call)?,
            None,
        )?;
        drop(planning);
        if captured.ending.exit_code() != Some(0) {
            let args: Vec<_> = call.args.iter().map(|arg| (*arg).to_owned()).collect();
            let command = output::CommandLine::cargo(call.cwd, &args)
                .with_environment(call.env.iter().map(|(key, _)| *key), &[]);
            return Err(DevError::Build(format!(
                "`{command}` could not be planned (graph inspection requires an up-to-date Cargo.lock): {}",
                String::from_utf8_lossy(&captured.stderr).trim()
            )));
        }
        let plan =
            brokkr_build_plan::read(&request.plan).map_err(|e| DevError::Build(e.to_string()))?;
        let mut built = super::Built {
            checksums: false,
            cargo_dir: request.target_dir.clone(),
            captured,
            plan: Some(plan),
            outcome: None,
        };
        super::keep_selected(&mut built, &request);
        super::refuse_empty_selection(call, &request.targets, &built)?;
        let mut plan = built
            .plan
            .ok_or_else(|| DevError::Internal("missing inspection plan".into()))?;
        if let Some(existing) = &dest.existing {
            for unit in &mut plan.units {
                if let Ok(relative) = unit.dir.strip_prefix(&dest.scratch) {
                    unit.dir = existing.join(relative);
                }
            }
        }
        Ok(plan)
    }
}

// Bind ownership to this allocation. A copy or a lookalike name is insufficient.
fn marker(token: &brokkr_lock::RunToken, dir: &File) -> io::Result<String> {
    let meta = dir.metadata()?;
    Ok(format!(
        ".brokkr-graph-{}-{}-{}",
        token.as_str(),
        meta.dev(),
        meta.ino()
    ))
}

// The front end also holds a shared lock from before reading the request.
// An orphan can still be planning after its caller lost the global lock.
fn reclaim(console: &ConsoleSession, parent: &File, path: &Path, dir: &File) {
    if dir.try_lock().is_err() {
        return;
    }
    let Some(name) = path.file_name() else { return };
    let result = dir.metadata().and_then(|meta| {
        removal::remove_tree(
            console.reclaimed(),
            parent,
            name,
            removal::Accept::Directory,
            Some((meta.dev(), meta.ino())),
            path,
        )
    });
    if let Err(error) = result {
        console.warn(&format!(
            "could not remove graph scratch {}: {error}",
            output::path(path)
        ));
    }
}

impl Drop for Inspection<'_> {
    fn drop(&mut self) {
        reclaim(self.console, &self.parent, &self.root, &self.directory);
    }
}
