//! The build plans of one configured sweep, made without building. What judges a
//! resolved graph reads these: the resolved dependency rules, and a sweep's
//! `requires` and `without`. Planning every sweep before the first build is
//! also what refuses a feature cargo doesn't accept ([`Planner::plan_all`]).
//!
//! THE SWEEP IS THE DECLARATION, NOT THIS INVOCATION'S LANE. It is planned on
//! its own with no invocation overrides: its packages, projected features, how
//! it resolves, profile, target, env and rustflags, through the same planner
//! and selection renderer every compiling phase uses. Only the operation and
//! the target selection are the caller's. A sweep that resolves each package
//! alone has one plan per package.

use std::path::Path;

use brokkr_build_plan::Plan;

use super::lanes::LaneIdx;
use super::selection::{
    CargoSelectionPurpose, ForwardedArgs, PhaseSelection, SelectionPhase, cargo_selection_args,
    resolve_invocation_sweeps,
};
use super::{Phase, cargo_line};
use crate::build_purpose::environment::{merged_env, sweep_cargo_env};
use crate::build_purpose::features::FeatureOracle;
use crate::config::{Cadence, CheckEntry, LintSweep};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use crate::profile::{PlannedSweep, SweepDecl};

/// What planning needs beside the sweep.
#[derive(Clone, Copy)]
pub(super) struct Planner<'a> {
    pub(super) project_root: &'a Path,
    pub(super) checks: &'a [CheckEntry],
    pub(super) lint_sweeps: &'a [LintSweep],
    pub(super) commands: bool,
    /// The phase in flight, which a `[cargo_env]` failure is attributed to.
    pub(super) phase: Phase,
}

pub(super) struct SweepPlans {
    pub(super) sweep: PlannedSweep,
    pub(super) plans: Vec<Plan>,
}

/// A configured sweep and all it resolves to: the plans of
/// `cargo check --all-targets`, one per package if it resolves each alone.
pub(super) struct EntryPlans {
    /// `[[check]]` or `[[lint_sweep]]`.
    pub(super) section: &'static str,
    /// The entry, a lint sweep in its `[[check]]` form.
    pub(super) entry: CheckEntry,
    pub(super) plans: Vec<Plan>,
}

impl Planner<'_> {
    /// Every sweep of the config that isn't switched off.
    fn entries(&self) -> impl Iterator<Item = (&'static str, CheckEntry)> {
        let checks = self.checks.iter().cloned();
        let lints = self.lint_sweeps.iter();
        let lints = lints.filter(|entry| entry.when != Cadence::Off);
        checks
            .map(|entry| ("[[check]]", entry))
            .chain(lints.map(|entry| ("[[lint_sweep]]", entry.as_check_entry())))
    }

    pub(super) fn count(&self) -> usize {
        self.entries().count()
    }

    /// Plan every configured sweep, whichever of them this run builds, and say
    /// which ones cargo refuses.
    pub(super) fn plan_all(
        &self,
        console: &ConsoleSession,
        oracle: &FeatureOracle<'_>,
    ) -> Result<(Vec<EntryPlans>, Vec<String>), DevError> {
        let mut planned = Vec::new();
        let mut refused = Vec::new();
        for (section, entry) in self.entries() {
            let leading = ["check", "--all-targets"];
            match self.plan(console, &entry.name, &leading, "sweeps", oracle) {
                Ok(SweepPlans { plans, .. }) => planned.push(EntryPlans {
                    section,
                    entry,
                    plans,
                }),
                Err(DevError::Build(why) | DevError::Config(why)) => {
                    refused.push(format!("{section} '{}': {why}", entry.name));
                }
                Err(error) => return Err(error),
            }
        }
        Ok((planned, refused))
    }

    /// Plan `cargo LEADING` for the sweep named `sweep`. `why` says what the
    /// plan is for, beside the command in the log.
    pub(super) fn plan(
        &self,
        console: &ConsoleSession,
        sweep: &str,
        leading: &[&str],
        why: &str,
        oracle: &FeatureOracle<'_>,
    ) -> Result<SweepPlans, DevError> {
        let root = self.project_root;
        let planned = resolve_invocation_sweeps(
            console,
            vec![self.declaration(sweep)?],
            root,
            &ForwardedArgs::parse(&[]),
        )?
        .pop()
        .ok_or_else(|| DevError::Config(format!("sweep {sweep:?} did not plan")))?;
        // Clippy's selection: the sweep's build shape, test exclusions aside.
        let selection = PhaseSelection::for_check(
            console,
            SelectionPhase::Clippy,
            std::slice::from_ref(&planned),
            &[],
            oracle,
        )?;
        let attempt = selection.attempt(LaneIdx::new(0)).ok_or_else(|| {
            DevError::Config(format!("sweep {sweep:?} selects nothing to compile"))
        })?;
        // A `--cfg` in the sweep's rustflags decides which target-specific
        // dependencies exist.
        let env = merged_env(&planned.env, &sweep_cargo_env(console, root, &planned)?);
        let mut plans = Vec::new();
        for run in attempt.runs() {
            let mut args: Vec<String> = leading.iter().map(|arg| (*arg).to_owned()).collect();
            args.extend(cargo_selection_args(
                &planned,
                run,
                planned.cargo_profile(),
                CargoSelectionPurpose::Shape,
            ));
            let command = output::CommandLine::cargo(root, &args)
                .with_environment(env.iter().map(|(key, _)| key.as_str()), &[]);
            cargo_line(
                console,
                self.commands,
                &format!("{command} # {why}: sweep {sweep}"),
            );
            let owner = planned.owner(why, run.resolution.as_deref());
            plans.push(plan_args(console, root, &args, &env, owner, self.phase)?);
        }
        Ok(SweepPlans {
            sweep: planned,
            plans,
        })
    }

    /// The sweep's declaration by name: a `[[check]]` or a `[[lint_sweep]]`.
    fn declaration(&self, sweep: &str) -> Result<SweepDecl, DevError> {
        if let Some(entry) = self.checks.iter().find(|c| c.name == sweep) {
            return crate::profile::sweep_from_check_entry(entry);
        }
        if let Some(entry) = self.lint_sweeps.iter().find(|l| l.name == sweep) {
            return crate::profile::sweep_from_check_entry(&entry.as_check_entry());
        }
        Err(DevError::Config(format!(
            "no [[check]] or [[lint_sweep]] is named {sweep:?}"
        )))
    }
}

/// The plan of the build `args` describe. Cargo's refusal of it is an error with
/// cargo's own words.
pub(crate) fn plan_args(
    console: &ConsoleSession,
    root: &Path,
    args: &[String],
    env: &[(String, String)],
    owner: crate::front::Owner,
    phase: Phase,
) -> Result<Plan, DevError> {
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let built = crate::front::plan(
        console,
        &crate::front::Call {
            phase: Some(phase),
            ..crate::front::Call::new(&arg_refs, root, &env_refs, owner)
        },
    )?;
    built.plan.ok_or_else(|| {
        let command = output::CommandLine::cargo(root, args)
            .with_environment(env.iter().map(|(key, _)| key.as_str()), &[]);
        DevError::Build(format!(
            "`{command}` could not be planned: {}",
            String::from_utf8_lossy(&built.captured.stderr).trim()
        ))
    })
}
