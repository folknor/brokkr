//! The stack operations: up, restart, member start, down and member stop.
//!
//! Optional members. A serve declared optional is recorded and reserved by
//! every new instance, its name admitted with the rest, but a startup
//! neither builds nor launches it, a heal skips it whatever its state, and
//! a startup commit refuses one with a generation. Only a member start turns
//! one on, as a member replacement of that member alone; a member restart
//! replaces one only while it is healthy. No edge names an optional member
//! and it has no restart edges, so no restart closure crosses it. Whole
//! restart and down stop it with everything else.
//!
//! up, restart and start run under the dispatch hold and then take the stack lock;
//! down and a member stop take the stack lock only, so a wedged once step or
//! an unrelated check never blocks them, and down cancels the operation it
//! finds holding the slot. Every operation refuses a caller that runs under
//! the same stack: a once step (it carries the operation's mark) or one of
//! its servers (its `BROKKR_SERVE` generation is tagged with the slot).
//!
//! Settling. Every acquirer first accounts for what an interrupted
//! operation left: a recorded token no registry entry names is forgotten
//! once that absence is durable; a recorded token whose intent names another
//! slot, instance or member is refused as a conflict; generations tagged
//! with the slot but recorded nowhere, then planned generations, are stopped,
//! planned ones in reverse recorded order. A planned generation is a
//! replacement that never committed, so settling never leaves one live. It
//! stops no published generation: those are stopped only with their
//! replacement set, after preparation.
//!
//! Replacement, one shape for a full startup, heal, member restart, member
//! start and whole restart:
//! 1. refuse while once steps are unaccounted for, if a new instance starts;
//! 2. check the set's prerequisites outside it, and that this slot may
//!    claim every serve identity in it (`ownership`): no other stack
//!    reserves one and no plain serve holds one;
//! 3. prepare: build and probe every Cargo program and peer the set needs,
//!    once steps included, and prepare every serve generation unpublished,
//!    tagged with the instance id (minted here for a new instance);
//! 4. check for a cancel and recheck those prerequisites;
//! 5. stop the old generations in reverse recorded order, forgetting each;
//! 6. for a new instance, retire the old one with its pins and begin it;
//! 7. forward in plan order, each step after a cancel check and a check of
//!    its prerequisites: run a once step, or plan, publish and await a serve;
//! 8. recheck every launched generation, then commit: one durable update
//!    publishes every planned token and, for a startup, sets `completed`.
//!
//! A failure after step 5 stops what this operation launched, forgets what
//! it could account for and records the failed replacement. Nothing is
//! rolled back: a member left down is healed by the next up. Build and
//! probe waits do not observe a cancel, so a down can wait for them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::PathBuf;

use brokkr_lock::RunToken;

use super::once::{self, Builds, Steps};
use super::state::{Guard, Instance, Kind, OpKind, Slot, StateError, Store};
use super::{Launch, Plan};
use crate::config::MemberKind;
use crate::error::DevError;
use crate::lockfile::LockGuard;
use crate::output::ConsoleSession;
use crate::project::Detection;
use crate::serve::{self, Health, StackTag};

brokkr_policy::declare! {
    pub(crate) OPS_POLICIES in "src/stack/ops.rs" {
        /// How often a down rereads a held slot's lock and operation, and
        /// a key lookup a held slot's record.
        pub(crate) const DOWN_POLL: Milliseconds = 100;
        "Stack down cancel poll";
    }
}

/// What up and restart need from the invocation.
pub(crate) struct Context<'a> {
    pub(crate) console: &'a ConsoleSession,
    pub(crate) lock: &'a LockGuard,
    pub(crate) detection: &'a Detection,
}

/// The slot a project's stack `stack` lives in.
pub(crate) fn slot(detection: &Detection, stack: &str) -> Slot {
    Slot {
        root: detection.project_root.as_path().to_path_buf(),
        stack: stack.to_owned(),
        project: Some(detection.project.name().to_owned()),
    }
}

/// Bring the stack up: start it, heal a complete one, or start an
/// incomplete one afresh. A completed instance of another plan refuses.
pub(crate) fn up(cx: &Context<'_>, stack: &str) -> Result<(), DevError> {
    serve::refuse_nested_start()?;
    let plan = super::resolve(&cx.detection.config, stack)?;
    let slot = slot(cx.detection, stack);
    let store = Store::user().map_err(once::state_error)?;
    refuse_descendant(&store, &slot)?;
    let mut guard = store
        .acquire(cx.console, &slot, OpKind::Up)
        .map_err(once::state_error)?;
    let result = (|| {
        settle(cx.console, &mut guard)?;
        let mut op = Op::new(cx, &plan);
        match guard.instance().cloned() {
            None => op.replace(&mut guard, Scope::Startup),
            Some(instance) if !instance.completed => {
                cx.console.run_msg(&format!(
                    "stack {stack}: the last startup never completed; starting it afresh"
                ));
                op.replace(&mut guard, Scope::Startup)
            }
            Some(instance) if instance.digest != plan.digest => Err(DevError::Refused(format!(
                "stack {stack} is running a different declaration than brokkr.toml now \
                 holds; restart the whole stack to apply it"
            ))),
            Some(instance) => {
                let unhealthy = unhealthy(&instance)?;
                if unhealthy.is_empty() {
                    let defaults = instance
                        .members
                        .values()
                        .filter(|m| m.kind == Kind::Serve && !m.optional)
                        .count();
                    cx.console.run_msg(&format!(
                        "stack {stack}: every default member is up ({defaults} serving)"
                    ));
                    return Ok(());
                }
                for (member, why) in &unhealthy {
                    cx.console
                        .run_msg(&format!("stack {stack}: member {member} is {why}"));
                }
                let seeds = unhealthy.into_keys().collect();
                let set = instance.restart_closure(&seeds);
                op.replace(&mut guard, Scope::Members(set))
            }
        }
    })();
    finish(cx.console, guard, result)
}

/// Restart the whole stack, or `member` and its restart closure.
pub(crate) fn restart(cx: &Context<'_>, stack: &str, member: Option<&str>) -> Result<(), DevError> {
    serve::refuse_nested_start()?;
    let plan = super::resolve(&cx.detection.config, stack)?;
    let slot = slot(cx.detection, stack);
    let store = Store::user().map_err(once::state_error)?;
    refuse_descendant(&store, &slot)?;
    let mut guard = store
        .acquire(cx.console, &slot, OpKind::Restart)
        .map_err(once::state_error)?;
    let result = (|| {
        // A member restart naming no serve member is refused before
        // settling, so it stops nothing.
        if let Some(member) = member {
            let named = guard
                .instance()
                .ok_or_else(|| DevError::Refused(format!("stack {stack} is not up")))?;
            once_or_serve(named, stack, member)?;
        }
        settle(cx.console, &mut guard)?;
        let mut op = Op::new(cx, &plan);
        let Some(member) = member else {
            return op.replace(&mut guard, Scope::Startup);
        };
        let instance = guard
            .instance()
            .cloned()
            .ok_or_else(|| DevError::Refused(format!("stack {stack} is not up")))?;
        compatible(&instance, &plan)?;
        once_or_serve(&instance, stack, member)?;
        if instance.members[member].optional {
            // Only start turns an optional member on: a restart replaces
            // one found running, never one that is off or crashed.
            let found = instance.members[member].published.as_ref();
            match found.map(health).transpose()? {
                Some(Health::Healthy) => {}
                Some(Health::Unknown(why)) => return Err(cannot_judge(member, found, &why)),
                Some(Health::Unready) => return Err(lost_ready(stack, member)),
                Some(Health::Unhealthy(why)) => {
                    return Err(DevError::Refused(format!(
                        "optional member {member} of stack {stack} is {why}; restart replaces \
                         only a running one, `brokkr stack start {stack} {member}` turns it on"
                    )));
                }
                None => {
                    return Err(DevError::Refused(format!(
                        "optional member {member} of stack {stack} is off; `brokkr stack start \
                         {stack} {member}` turns it on"
                    )));
                }
            }
        }
        let set = instance.restart_closure(&BTreeSet::from([member.to_owned()]));
        op.replace(&mut guard, Scope::Members(set))
    })();
    finish(cx.console, guard, result)
}

/// Turn optional member `member` on in a complete instance of this plan.
/// One already serving is left as it is; one that is off, or whose
/// generation has ended, is started through a member replacement, which
/// checks its prerequisites and replays no once step. A generation that
/// serves without its ready mark, or cannot be judged, refuses: it may be
/// a live server a start must not stop.
pub(crate) fn start(cx: &Context<'_>, stack: &str, member: &str) -> Result<(), DevError> {
    serve::refuse_nested_start()?;
    let plan = super::resolve(&cx.detection.config, stack)?;
    let slot = slot(cx.detection, stack);
    let store = Store::user().map_err(once::state_error)?;
    refuse_descendant(&store, &slot)?;
    let mut guard = store
        .acquire(cx.console, &slot, OpKind::Start)
        .map_err(once::state_error)?;
    let result = (|| {
        // Judged on the record before settling, so a refusal stops nothing.
        let named = guard
            .instance()
            .ok_or_else(|| DevError::Refused(format!("stack {stack} is not up")))?;
        once_or_serve(named, stack, member)?;
        if !named.members[member].optional {
            return Err(DevError::Refused(format!(
                "member {member} of stack {stack} is not optional; `brokkr stack up {stack}` \
                 starts every default member that is down"
            )));
        }
        settle(cx.console, &mut guard)?;
        let instance = guard
            .instance()
            .cloned()
            .ok_or_else(|| DevError::Refused(format!("stack {stack} is not up")))?;
        compatible(&instance, &plan)?;
        let found = instance.members[member].published.as_ref();
        match found.map(health).transpose()? {
            Some(Health::Healthy) => {
                cx.console
                    .run_msg(&format!("stack {stack}: member {member} is already up"));
                return Ok(());
            }
            Some(Health::Unknown(why)) => return Err(cannot_judge(member, found, &why)),
            Some(Health::Unready) => return Err(lost_ready(stack, member)),
            Some(Health::Unhealthy(why)) => {
                cx.console.run_msg(&format!(
                    "stack {stack}: member {member} is {why}; replacing it"
                ));
            }
            None => {}
        }
        Op::new(cx, &plan).replace(
            &mut guard,
            Scope::Members(BTreeSet::from([member.to_owned()])),
        )
    })();
    finish(cx.console, guard, result)
}

/// Take the stack down from its recorded state alone, cancelling the
/// operation that holds it.
pub(crate) fn down(console: &ConsoleSession, slot: &Slot) -> Result<(), DevError> {
    let store = Store::user().map_err(once::state_error)?;
    refuse_descendant(&store, slot)?;
    let mut guard = store
        .acquire_cancelling(console, slot, OpKind::Down, DOWN_POLL)
        .map_err(once::state_error)?;
    let result = (|| {
        settle(console, &mut guard)?;
        let Some(instance) = guard.instance().cloned() else {
            console.run_msg(&format!("stack {} is not up", slot.stack));
            return Ok(());
        };
        let serves = instance.reserved().map(str::to_owned).collect();
        stop_published(console, &mut guard, &instance, &serves)?;
        guard.retire_instance().map_err(once::state_error)?;
        once::remove_pins(console, &slot.root, &slot.stack, instance.id.as_str());
        console.run_msg(&format!("stack {} is down", slot.stack));
        Ok(())
    })();
    finish(console, guard, result)
}

/// Stop serve `member` and every member that restarts with it. The
/// instance stays as it was, so a later up starts them again.
pub(crate) fn stop_member(
    console: &ConsoleSession,
    slot: &Slot,
    member: &str,
) -> Result<(), DevError> {
    let store = Store::user().map_err(once::state_error)?;
    refuse_descendant(&store, slot)?;
    let mut guard = store
        .acquire(console, slot, OpKind::Stop)
        .map_err(once::state_error)?;
    let result = (|| {
        // A request naming no serve member is refused before settling, so
        // it stops nothing. Settling never changes membership.
        let named = guard
            .instance()
            .ok_or_else(|| DevError::Refused(format!("stack {} is not up", slot.stack)))?;
        once_or_serve(named, &slot.stack, member)?;
        settle(console, &mut guard)?;
        let instance = guard
            .instance()
            .cloned()
            .ok_or_else(|| DevError::Refused(format!("stack {} is not up", slot.stack)))?;
        let set = instance.restart_closure(&BTreeSet::from([member.to_owned()]));
        stop_published(console, &mut guard, &instance, &set)
    })();
    finish(console, guard, result)
}

/// A named member must be a serve: a once step is replayed only by a whole
/// restart, and has nothing to stop.
fn once_or_serve(instance: &Instance, stack: &str, member: &str) -> Result<(), DevError> {
    match instance.members.get(member).map(|m| m.kind) {
        Some(Kind::Serve) => Ok(()),
        Some(Kind::Once) => Err(DevError::Refused(format!(
            "member {member} of stack {stack} is a once step; restart the whole stack to run it again"
        ))),
        None => Err(DevError::Usage(format!(
            "stack {stack} has no member {member}"
        ))),
    }
}

/// End the operation whatever the result, keeping the result's error.
fn finish(
    console: &ConsoleSession,
    guard: Guard<'_>,
    result: Result<(), DevError>,
) -> Result<(), DevError> {
    match (result, guard.finish()) {
        (Ok(()), finished) => finished.map_err(once::state_error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(finish)) => {
            console.warn(&format!("could not end the stack operation: {finish}"));
            Err(error)
        }
    }
}

fn refuse_descendant(store: &Store, slot: &Slot) -> Result<(), DevError> {
    store.refuse_descendant(slot).map_err(once::state_error)?;
    if let Some((root, tag)) = serve::carried_stack()?
        && names_slot(&root, &tag, slot)
    {
        return Err(DevError::Refused(format!(
            "this process is a server of stack {} (it carries {}), so it cannot change that stack",
            slot.stack,
            brokkr_child_env::SERVE_ENV
        )));
    }
    Ok(())
}

fn names_slot(root: &std::path::Path, tag: &StackTag, slot: &Slot) -> bool {
    tag.stack == slot.stack && root.components().eq(slot.root.components())
}

/// Account for what an interrupted operation left, before deciding
/// anything: see the module doc.
fn settle(console: &ConsoleSession, guard: &mut Guard<'_>) -> Result<(), DevError> {
    let slot = Slot {
        root: guard.record().root.clone(),
        stack: guard.record().stack.clone(),
        project: None,
    };
    if let Some(interrupted) = guard.interrupted() {
        console.run_msg(&format!(
            "stack {}: the last operation, {}, was interrupted; settling what it left",
            slot.stack,
            interrupted.kind.label()
        ));
    }
    let instance = guard.instance().cloned();
    let mut recorded = BTreeSet::new();
    let mut planned = BTreeMap::new();
    if let Some(instance) = &instance {
        for (member, token) in instance.tokens() {
            recorded.insert(token.as_str().to_owned());
            let Some(observed) = serve::observe(token)? else {
                guard.forget(member, token).map_err(once::state_error)?;
                continue;
            };
            let belongs = observed
                .affiliation
                .as_ref()
                .is_some_and(|(root, name, tag)| {
                    name == member
                        && tag.as_ref().is_some_and(|tag| {
                            names_slot(root, tag, &slot) && tag.instance == instance.id
                        })
                });
            if !belongs {
                return Err(DevError::Refused(format!(
                    "stack {}: member {member} records serve id:{}, whose registry entry names \
                     another stack, instance or member, or cannot be read; inspect it before \
                     retrying",
                    slot.stack,
                    token.as_str()
                )));
            }
            if instance.members[member].planned.as_ref() == Some(token) {
                planned.insert(member.to_owned(), token.clone());
            }
        }
    }
    for token in serve::affiliated(&slot.root, &slot.stack)? {
        if recorded.contains(token.as_str()) {
            continue;
        }
        console.run_msg(&format!(
            "stack {}: stopping serve id:{}, which no record accounts for",
            slot.stack,
            token.as_str()
        ));
        serve::stop_generation(console, &token)?;
    }
    if let Some(instance) = &instance {
        for member in instance.order().iter().rev() {
            if let Some(token) = planned.get(member) {
                console.run_msg(&format!(
                    "stack {}: stopping member {member}, which an interrupted operation \
                     started but never committed",
                    slot.stack
                ));
                serve::stop_generation(console, token)?;
                guard.forget(member, token).map_err(once::state_error)?;
            }
        }
    }
    Ok(())
}

/// The default serve members of a complete instance that are not up, and
/// why. An optional member is left as it is, running, stopped or crashed:
/// only `start` turns one on. What cannot be inspected refuses: nothing is
/// launched over it.
fn unhealthy(instance: &Instance) -> Result<BTreeMap<String, String>, DevError> {
    let mut out = BTreeMap::new();
    for (name, member) in &instance.members {
        if member.kind != Kind::Serve || member.optional {
            continue;
        }
        let Some(token) = &member.published else {
            out.insert(name.clone(), serve::Down::NotRunning.to_string());
            continue;
        };
        match health(token)? {
            Health::Healthy => {}
            health @ (Health::Unhealthy(_) | Health::Unready) => {
                out.extend(health.reason().map(|why| (name.clone(), why)));
            }
            Health::Unknown(why) => return Err(cannot_judge(name, Some(token), &why)),
        }
    }
    Ok(out)
}

/// A committed generation serving without the ready mark it had: a live
/// server neither start nor restart stops.
fn lost_ready(stack: &str, member: &str) -> DevError {
    DevError::Refused(format!(
        "member {member} of stack {stack} is {}, though it was ready when it started; \
         inspect it, then stop it with `brokkr stack stop {stack} {member}`",
        serve::UNREADY
    ))
}

fn cannot_judge(member: &str, token: Option<&RunToken>, why: &str) -> DevError {
    DevError::Refused(format!(
        "member {member} (serve id:{}) cannot be judged: {why}",
        token.map_or("?", RunToken::as_str)
    ))
}

fn health(token: &RunToken) -> Result<Health, DevError> {
    Ok(
        serve::observe(token)?.map_or(Health::Unhealthy(serve::Down::NotRunning), |observed| {
            observed.health
        }),
    )
}

/// Stop the published generations of `set` in reverse recorded order,
/// forgetting each once it is durably gone. The first failure stops the
/// teardown with the rest still recorded.
fn stop_published(
    console: &ConsoleSession,
    guard: &mut Guard<'_>,
    instance: &Instance,
    set: &BTreeSet<String>,
) -> Result<(), DevError> {
    for member in instance.order().iter().rev() {
        if !set.contains(member) {
            continue;
        }
        let Some(token) = instance.members[member].published.clone() else {
            continue;
        };
        // A down can cancel between stops; it never cancels another down.
        once::cancelled(guard)?;
        console.run_msg(&format!("stopping member {member}"));
        serve::stop_generation(console, &token)?;
        guard.forget(member, &token).map_err(once::state_error)?;
    }
    Ok(())
}

/// What a replacement starts.
enum Scope {
    /// A fresh instance of the whole plan; the old one, if any, is stopped
    /// and retired.
    Startup,
    /// These serve members of the current, completed instance.
    Members(BTreeSet<String>),
}

struct Op<'a> {
    cx: &'a Context<'a>,
    plan: &'a Plan,
    steps: Steps<'a>,
}

impl<'a> Op<'a> {
    fn new(cx: &'a Context<'a>, plan: &'a Plan) -> Self {
        Self {
            cx,
            plan,
            steps: Steps {
                console: cx.console,
                lock: cx.lock,
                detection: cx.detection,
                builds: Builds::default(),
            },
        }
    }

    fn replace(&mut self, guard: &mut Guard<'_>, scope: Scope) -> Result<(), DevError> {
        let stack = self.plan.stack.clone();
        let old = guard.instance().cloned();
        let (set, fresh) = match scope {
            Scope::Startup => (startup_set(self.plan), Some(RunToken::try_mint()?)),
            Scope::Members(set) => (set, None),
        };
        // 1.
        if fresh.is_some()
            && let Some(why) = guard.record().unresolved()
        {
            return Err(DevError::Refused(format!(
                "stack {stack}: {why}; nothing was stopped"
            )));
        }
        // 2.
        self.check_external(old.as_ref(), &set)?;
        // Before any build: every serve identity the operation claims must
        // be this slot's to claim. Under the global hold the answer holds
        // through `begin_instance`, since only claim-adding starts hold it.
        // `serve::prepare` repeats it decisively for what it launches.
        let root = self.cx.detection.project_root.as_path();
        for member in claimed(self.plan, &set, fresh.is_some()) {
            super::ownership::admit(root, member, Some(&stack))?;
        }
        // 3.
        let mut programs = Vec::new();
        for member in in_order(self.plan, &set) {
            if let Launch::Cargo {
                bin,
                profile,
                peers,
                ..
            } = &self.plan.members[member].launch
            {
                for name in std::iter::once(bin).chain(peers) {
                    programs.push((
                        crate::runnables::TargetName::Named(Some(name.as_str())),
                        profile.clone(),
                    ));
                }
            }
        }
        crate::runnables::protect_programs(
            self.cx.console,
            self.cx.detection.build_root.as_path(),
            self.cx.detection.config.bin.as_ref(),
            programs,
        )?;
        let instance_id = fresh
            .clone()
            .or_else(|| old.as_ref().map(|old| old.id.clone()))
            .ok_or_else(|| DevError::Internal("a member replacement with no instance".into()))?;
        let mut pending = BTreeMap::new();
        for member in in_order(self.plan, &set) {
            if let Some(prepared) = self.prepare(member, &instance_id)? {
                pending.insert(member.to_owned(), prepared);
            }
        }
        // 4.
        once::cancelled(guard)?;
        self.check_external(old.as_ref(), &set)?;
        // Detached supervisors survive a terminal interrupt. Keep the
        // cooperative window open through cleanup of every launch.
        let _interrupts = crate::shutdown::SigtermGuard::install(self.cx.console);
        once::cancelled(guard)?;
        // 5. to 8.
        let mut launched = Vec::new();
        let result = self.disrupt(
            guard,
            old.as_ref(),
            fresh.as_ref(),
            &set,
            pending,
            &mut launched,
        );
        match result {
            Ok(()) => {
                self.cx.console.run_msg(&format!("stack {stack} is up"));
                Ok(())
            }
            Err(error) => Err(self.clean_up(guard, &set, &launched, error)),
        }
    }

    fn disrupt(
        &mut self,
        guard: &mut Guard<'_>,
        old: Option<&Instance>,
        fresh: Option<&RunToken>,
        set: &BTreeSet<String>,
        mut pending: BTreeMap<String, serve::Pending>,
        launched: &mut Vec<(String, RunToken)>,
    ) -> Result<(), DevError> {
        let console = self.cx.console;
        // 5.
        if let Some(old) = old {
            let stopping = if fresh.is_some() {
                old.reserved().map(str::to_owned).collect()
            } else {
                set.clone()
            };
            stop_published(console, guard, old, &stopping)?;
        }
        // 6.
        if let Some(id) = fresh {
            once::cancelled(guard)?;
            if let Some(old) = old {
                guard.retire_instance().map_err(once::state_error)?;
                let root = guard.record().root.clone();
                once::remove_pins(console, &root, &self.plan.stack, old.id.as_str());
            }
            guard
                .begin_instance(self.plan, id.clone())
                .map_err(once::state_error)?;
        }
        // 7.
        let mut finished = BTreeSet::new();
        for member in in_order(self.plan, set) {
            once::cancelled(guard)?;
            self.check_prerequisites(member, set, old, launched, &finished)?;
            match pending.remove(member) {
                None => {
                    self.steps.run(guard, self.plan, member)?;
                    finished.insert(member.to_owned());
                }
                Some(generation) => {
                    let token = generation.token().clone();
                    guard.plan(member, &token).map_err(once::state_error)?;
                    launched.push((member.to_owned(), token));
                    console.run_msg(&format!("stack {}: starting {member}", self.plan.stack));
                    let watched: &Guard<'_> = guard;
                    generation.launch(console, &|| once::cancelled(watched).err())?;
                }
            }
        }
        // 8.
        once::cancelled(guard)?;
        for (member, token) in launched.iter() {
            if let Some(why) = health(token)?.reason() {
                return Err(DevError::Refused(format!(
                    "member {member} failed its health check before commit ({why}); the \
                     replacement is not committed"
                )));
            }
        }
        let committed = launched.iter().map(|(member, _)| member.clone()).collect();
        once::cancelled(guard)?;
        match guard.commit(&committed, fresh.is_some()) {
            Ok(()) => Ok(()),
            // The commit is visible but not confirmed durable. Every
            // launched generation was just found up, so the visible record
            // is true; a crash brings back the planned one, which the next
            // settle stops. Stopping them now could leave survivors the
            // poisoned guard can no longer mark planned.
            Err(error @ StateError::Unconfirmed(_)) => {
                launched.clear();
                Err(once::state_error(error))
            }
            Err(error) => Err(once::state_error(error)),
        }
    }

    /// After a failure that may have disrupted the stack: stop what this
    /// operation launched, forget what is durably gone, record the failure.
    fn clean_up(
        &self,
        guard: &mut Guard<'_>,
        set: &BTreeSet<String>,
        launched: &[(String, RunToken)],
        error: DevError,
    ) -> DevError {
        let console = self.cx.console;
        let mut unsettled = Vec::new();
        for (member, token) in launched.iter().rev() {
            let stopped = serve::stop_generation(console, token)
                .and_then(|()| guard.forget(member, token).map_err(once::state_error));
            if let Err(why) = stopped {
                console.warn(&format!(
                    "could not take member {member} (serve id:{}) down: {why}",
                    token.as_str()
                ));
                unsettled.push(format!("{member} id:{}", token.as_str()));
            }
        }
        if let Err(why) = guard.fail_replacement(set.clone(), error.to_string()) {
            console.warn(&format!("could not record the failed replacement: {why}"));
        }
        if unsettled.is_empty() {
            return error;
        }
        let note = format!(
            "; still running, left for the next operation on the stack: {}",
            unsettled.join(", ")
        );
        match error {
            DevError::Refused(message) => DevError::Refused(format!("{message}{note}")),
            other => {
                console.error(&note[2..]);
                other
            }
        }
    }

    /// Every prerequisite outside `set` of a member in it must be up: a
    /// serve healthy under its recorded generation, a once step certified by
    /// the completed instance (a startup's set holds every member).
    fn check_external(
        &self,
        old: Option<&Instance>,
        set: &BTreeSet<String>,
    ) -> Result<(), DevError> {
        for member in set {
            for prerequisite in &self.plan.members[member].prerequisites {
                if !set.contains(prerequisite) {
                    external_up(old, member, prerequisite)?;
                }
            }
        }
        Ok(())
    }

    /// Before each forward step: what it starts after must be up now.
    fn check_prerequisites(
        &self,
        member: &str,
        set: &BTreeSet<String>,
        old: Option<&Instance>,
        launched: &[(String, RunToken)],
        finished: &BTreeSet<String>,
    ) -> Result<(), DevError> {
        for prerequisite in &self.plan.members[member].prerequisites {
            if !set.contains(prerequisite) {
                external_up(old, member, prerequisite)?;
                continue;
            }
            let up = match &self.plan.members[prerequisite].kind {
                MemberKind::Once => finished.contains(prerequisite),
                MemberKind::Serve { .. } => {
                    match launched.iter().find(|(m, _)| m == prerequisite) {
                        Some((_, token)) => health(token)? == Health::Healthy,
                        None => false,
                    }
                }
            };
            if !up {
                return Err(not_up(member, prerequisite));
            }
        }
        Ok(())
    }

    /// Build what `member` launches; for a serve, its unpublished generation.
    fn prepare(
        &mut self,
        member: &str,
        instance: &RunToken,
    ) -> Result<Option<serve::Pending>, DevError> {
        let cx = self.cx;
        let planned = &self.plan.members[member];
        let built = match &planned.launch {
            Launch::Cargo {
                bin,
                profile,
                peers,
                build,
            } => {
                let program = self.steps.builds.get(
                    cx.console,
                    cx.lock,
                    cx.detection,
                    bin,
                    profile,
                    build,
                )?;
                let with = peers
                    .iter()
                    .map(|peer| {
                        self.steps.builds.get(
                            cx.console,
                            cx.lock,
                            cx.detection,
                            peer,
                            profile,
                            &Default::default(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Some((program, with))
            }
            Launch::Command { .. } => None,
        };
        let MemberKind::Serve {
            ready,
            grace,
            kill_mode,
            ..
        } = &planned.kind
        else {
            // A once step's command is looked up when it runs: an earlier
            // step may create it.
            return Ok(None);
        };
        let detection = cx.detection;
        let member_start = MemberStart {
            detection,
            member,
            ready: ready.as_ref(),
            grace: *grace,
            kill_mode: *kill_mode,
            env_excluded: &planned.env_excluded,
            supervisor_env_removed: self.plan.private_names(),
            tag: StackTag {
                stack: self.plan.stack.clone(),
                instance: instance.clone(),
            },
        };
        match (built, &planned.launch) {
            (Some((program, with)), Launch::Cargo { peers, .. }) => {
                let bind = |paths: &[PathBuf]| {
                    let by_target: BTreeMap<&str, PathBuf> = peers
                        .iter()
                        .zip(paths)
                        .rev()
                        .map(|(name, path)| (name.as_str(), path.clone()))
                        .collect();
                    Ok(serve::Bound {
                        args: utf8_args(member, once::literal_then_expanded(planned, &by_target)?)?,
                        env: once::member_env(planned, &by_target)?,
                    })
                };
                serve::prepare(
                    cx.console,
                    member_start.request(
                        serve::Launch::Built(program),
                        with,
                        detection.build_root.as_path(),
                        serve::Args::Bound(&bind),
                    ),
                )
                .map(Some)
            }
            (_, Launch::Command { argv }) => {
                member_start.command(cx.console, planned, argv).map(Some)
            }
            (None, Launch::Cargo { .. }) => {
                Err(DevError::Internal("a Cargo member was not built".into()))
            }
        }
    }
}

/// What a startup launches: every member but the optional ones, which a
/// new instance records and reserves but leaves off.
fn startup_set(plan: &Plan) -> BTreeSet<String> {
    plan.members
        .iter()
        .filter(|(_, member)| !member.kind.is_optional())
        .map(|(name, _)| name.clone())
        .collect()
}

/// The serve identities an operation must be admitted to: a new instance
/// claims every serve in the plan, optional ones included, since it
/// reserves them without launching them and no prepare would check them;
/// a member replacement claims its set's.
fn claimed<'p>(plan: &'p Plan, set: &'p BTreeSet<String>, fresh: bool) -> Vec<&'p str> {
    let names: Box<dyn Iterator<Item = &String>> = if fresh {
        Box::new(plan.members.keys())
    } else {
        Box::new(set.iter())
    };
    names
        .filter(|name| matches!(plan.members[*name].kind, MemberKind::Serve { .. }))
        .map(String::as_str)
        .collect()
}

/// A member operation needs the instance a complete startup of this very
/// declaration made.
fn compatible(instance: &Instance, plan: &Plan) -> Result<(), DevError> {
    let stack = &plan.stack;
    if instance.digest != plan.digest {
        return Err(DevError::Refused(format!(
            "stack {stack} is running a different declaration than brokkr.toml now \
             holds; restart the whole stack to apply it"
        )));
    }
    if !instance.completed {
        return Err(DevError::Refused(format!(
            "stack {stack} never completed its startup; bring it up or restart it whole"
        )));
    }
    Ok(())
}

/// The members of `set` in the plan's startup order.
fn in_order<'p>(plan: &'p Plan, set: &'p BTreeSet<String>) -> impl Iterator<Item = &'p str> {
    plan.order
        .iter()
        .filter(|member| set.contains(*member))
        .map(String::as_str)
}

/// What every serve member's start request shares.
struct MemberStart<'r> {
    detection: &'r Detection,
    member: &'r str,
    ready: Option<&'r crate::config::Readiness>,
    grace: std::time::Duration,
    kill_mode: serve::KillMode,
    /// Other members' private variables.
    env_excluded: &'r BTreeSet<String>,
    /// Every private variable of the stack.
    supervisor_env_removed: BTreeSet<String>,
    tag: StackTag,
}

impl<'r> MemberStart<'r> {
    /// A command serve: its executable is looked up on the `PATH` of its
    /// final environment, from the project root, and run in place.
    fn command(
        &self,
        console: &ConsoleSession,
        planned: &super::PlannedMember,
        argv: &[String],
    ) -> Result<serve::Pending, DevError> {
        let member = self.member;
        let Some((name, fixed)) = argv.split_first() else {
            return Err(DevError::Internal(
                "configured command has no executable".into(),
            ));
        };
        let additions = once::member_env(planned, &BTreeMap::new())?;
        let mut env = crate::launch::probed::FrozenEnv::inherited();
        // Before the lookup, which reads the final PATH.
        env.remove_all(self.env_excluded);
        let full = env.with_additions(additions.clone());
        let root = self.detection.project_root.as_path();
        let exe = crate::process::spawn::lookup_executable(
            name,
            root,
            full.get(OsStr::new("PATH"))
                .map(std::ffi::OsString::as_os_str),
        )
        .map_err(|why| {
            DevError::Refused(format!("member {member} ({}): {why}", planned.program))
        })?;
        for (key, value) in additions {
            env.set(key, value);
        }
        let mut args: Vec<String> = fixed.to_vec();
        args.extend(utf8_args(
            member,
            once::literal_then_expanded(planned, &BTreeMap::new())?,
        )?);
        serve::prepare(
            console,
            self.request(
                serve::Launch::Command {
                    exe: std::path::absolute(exe)?,
                    env,
                },
                Vec::new(),
                root,
                serve::Args::Literal(&args),
            ),
        )
    }

    fn request(
        &self,
        program: serve::Launch,
        with: Vec<crate::launch::peers::BuiltProgram>,
        cwd: &'r std::path::Path,
        args: serve::Args<'r>,
    ) -> serve::StartRequest<'r> {
        serve::StartRequest {
            project: self.detection.project.name(),
            configured: true,
            root: self.detection.project_root.as_path(),
            cwd,
            name: Some(self.member),
            program,
            with,
            worktrees: Vec::new(),
            args,
            grace: self.grace,
            kill_mode: self.kill_mode,
            env_excluded: self.env_excluded.clone(),
            supervisor_env_removed: self.supervisor_env_removed.clone(),
            ready: self.ready.map(|ready| ready.text.as_str()),
            ready_timeout: self
                .ready
                .map_or(serve::DEFAULT_READY_TIMEOUT, |ready| ready.timeout),
            stack: Some(self.tag.clone()),
        }
    }
}

/// A serve's argv is recorded as UTF-8 in its intent.
fn utf8_args(member: &str, args: Vec<std::ffi::OsString>) -> Result<Vec<String>, DevError> {
    args.into_iter()
        .map(|arg| {
            arg.into_string().map_err(|arg| {
                DevError::Refused(format!(
                    "member {member}: argument {} is not UTF-8, which a serve's recorded \
                     arguments must be",
                    arg.to_string_lossy()
                ))
            })
        })
        .collect()
}

fn external_up(old: Option<&Instance>, member: &str, prerequisite: &str) -> Result<(), DevError> {
    let recorded = old.and_then(|old| old.members.get(prerequisite).map(|m| (old, m)));
    let up = match recorded {
        Some((old, recorded)) if recorded.kind == Kind::Once => old.completed,
        Some((_, recorded)) => match &recorded.published {
            Some(token) => health(token)? == Health::Healthy,
            None => false,
        },
        None => false,
    };
    if up {
        Ok(())
    } else {
        Err(not_up(member, prerequisite))
    }
}

fn not_up(member: &str, prerequisite: &str) -> DevError {
    DevError::Refused(format!(
        "member {member} starts after {prerequisite}, which is not up"
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    // The supervisor re-execs the controller, so this needs a real binary.
    #[test]
    #[ignore = "set STACK_TEST_BIN to an absolute brokkr binary path"]
    fn interrupt_during_second_ready_wait() {
        signal_during_start("interrupt", libc::SIGINT);
    }

    #[test]
    #[ignore = "set STACK_TEST_BIN to an absolute brokkr binary path"]
    fn killed_controller_leaves_generations_for_down() {
        signal_during_start("kill", libc::SIGKILL);
    }

    fn signal_during_start(case: &str, signal: i32) {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let bin = std::env::var_os("STACK_TEST_BIN").unwrap();
        let root = crate::test_scratch::SCRATCH.dir("stack_signal", case);
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            root.join("brokkr.toml"),
            r#"project = "p"
[program.server]
command = ["/bin/sh", "-c"]
[stack.dev.first]
program = "server"
kind = "serve"
args = ["echo online && exec sleep 120"]
ready = "online"
[stack.dev.second]
program = "server"
kind = "serve"
after = ["first"]
args = ["touch waiting && exec sleep 120"]
ready = "never"
ready_timeout = 90
"#,
        )
        .unwrap();
        let stack = || {
            let mut cmd = Command::new(&bin);
            cmd.current_dir(&root).env("HOME", &home).arg("stack");
            cmd
        };
        let mut child = stack().args(["up", "dev"]).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.join("waiting").exists() && Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let waiting = root.join("waiting").exists();
        // Let the supervisor report the second spawn while readiness stalls.
        std::thread::sleep(Duration::from_millis(250));
        if child.try_wait().unwrap().is_none() {
            crate::process::signal_pid(child.id(), signal).unwrap();
        }
        let status = child.wait().unwrap();
        let listing = stack().output().unwrap();
        let down = stack().args(["down", "dev"]).status().unwrap();
        assert!(waiting && down.success() && listing.status.success());
        let shown = format!(
            "{}{}",
            String::from_utf8_lossy(&listing.stdout),
            String::from_utf8_lossy(&listing.stderr)
        );
        if signal == libc::SIGINT {
            assert_eq!(status.code(), Some(130));
            assert!(shown.contains("last failed replacement"), "{shown}");
            assert!(shown.contains("first: down"), "{shown}");
            assert!(shown.contains("second: down"), "{shown}");
            assert!(!shown.contains("id:"), "{shown}");
        } else {
            assert_eq!(status.signal(), Some(libc::SIGKILL));
            assert!(shown.contains("first: uncommitted"), "{shown}");
            assert!(shown.contains("second: uncommitted"), "{shown}");
        }
    }

    #[test]
    fn utf8_args_refuse_bytes_a_recorded_argv_cannot_hold() {
        use std::os::unix::ffi::OsStringExt as _;
        assert_eq!(
            utf8_args("m", vec!["a".into(), "b c".into()]).unwrap(),
            ["a", "b c"]
        );
        let raw = std::ffi::OsString::from_vec(b"/p/\xff".to_vec());
        assert!(utf8_args("m", vec![raw]).is_err());
    }

    const WATCHED: &str = "project = \"p\"\n[program.tool]\ncommand = [\"tool\"]\n\
        [stack.dev.layout]\nprogram = \"tool\"\nkind = \"once\"\n\
        [stack.dev.mock]\nprogram = \"tool\"\nkind = \"serve\"\nafter = [\"layout\"]\n\
        [stack.dev.daemon]\nprogram = \"tool\"\nkind = \"serve\"\nrestarts_with = [\"mock\"]\n\
        [stack.dev.watcher]\nprogram = \"tool\"\nkind = \"serve\"\nafter = [\"daemon\"]\n";

    fn plan(optional: bool) -> Plan {
        let body = if optional {
            format!("{WATCHED}optional = true\n")
        } else {
            WATCHED.to_owned()
        };
        let table: toml::Table = toml::from_str(&body).unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        super::super::resolve(&config, "dev").unwrap()
    }

    /// The instance a startup of `plan` records, every token absent.
    fn recorded(plan: &Plan, completed: bool) -> Instance {
        let members = plan
            .members
            .iter()
            .map(|(name, member)| {
                let restarts_with = match &member.kind {
                    MemberKind::Serve { restarts_with, .. } => restarts_with.clone(),
                    MemberKind::Once => BTreeSet::new(),
                };
                let kind = match member.kind {
                    MemberKind::Once => Kind::Once,
                    MemberKind::Serve { .. } => Kind::Serve,
                };
                let recorded = super::super::state::Member {
                    kind,
                    after: member.prerequisites.clone(),
                    restarts_with,
                    optional: member.kind.is_optional(),
                    planned: None,
                    published: None,
                };
                (name.clone(), recorded)
            })
            .collect();
        Instance {
            id: RunToken::mint().unwrap(),
            digest: plan.digest.clone(),
            completed,
            members,
        }
    }

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|&n| n.to_owned()).collect()
    }

    #[test]
    fn a_startup_launches_the_defaults_and_claims_every_serve_name() {
        let plan = plan(true);
        let startup = startup_set(&plan);
        assert_eq!(startup, names(&["daemon", "layout", "mock"]));
        // The off watcher's name is claimed with the rest, the once step's
        // is no serve identity.
        assert_eq!(
            claimed(&plan, &startup, true),
            ["daemon", "mock", "watcher"]
        );
        // A member replacement claims only its own set.
        let watcher = names(&["watcher"]);
        assert_eq!(claimed(&plan, &watcher, false), ["watcher"]);
        // Without the flag the watcher is a default member.
        assert!(startup_set(&self::plan(false)).contains("watcher"));
    }

    #[test]
    fn no_restart_closure_reaches_an_optional_member() {
        let plan = plan(true);
        let mut instance = recorded(&plan, true);
        for live in [false, true] {
            instance.members.get_mut("watcher").unwrap().published =
                live.then(|| RunToken::mint().unwrap());
            for seed in ["mock", "daemon"] {
                let closure = instance.restart_closure(&names(&[seed]));
                assert!(!closure.contains("watcher"), "{seed} live={live}");
            }
            assert_eq!(
                instance.restart_closure(&names(&["watcher"])),
                names(&["watcher"])
            );
        }
    }

    #[test]
    fn a_member_operation_needs_a_complete_instance_of_this_declaration() {
        let optional = plan(true);
        compatible(&recorded(&optional, true), &optional).unwrap();
        // Turning the flag on or off is a changed declaration.
        let error = compatible(&recorded(&plan(false), true), &optional)
            .unwrap_err()
            .to_string();
        assert!(error.contains("different declaration"), "{error}");
        let error = compatible(&recorded(&optional, false), &optional)
            .unwrap_err()
            .to_string();
        assert!(error.contains("never completed"), "{error}");
    }

    #[test]
    fn a_slot_names_its_tag_by_stack_and_root_components() {
        let slot = Slot {
            root: "/r/p".into(),
            stack: "dev".into(),
            project: None,
        };
        let tag = StackTag {
            stack: "dev".into(),
            instance: RunToken::mint().unwrap(),
        };
        assert!(names_slot(std::path::Path::new("/r//p/"), &tag, &slot));
        assert!(!names_slot(std::path::Path::new("/r/q"), &tag, &slot));
        let other = StackTag {
            stack: "prod".into(),
            ..tag
        };
        assert!(!names_slot(std::path::Path::new("/r/p"), &other, &slot));
    }
}
