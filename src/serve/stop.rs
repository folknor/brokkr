//! Resolve stop selectors and retire a generation after release and carrier cleanup.
//! See the parent module for the limits of carrier scans.

use super::registry::{self, Intent, Status};
use super::{
    Assessment, CLEANUP_WAIT, Deadline, KILL_WAIT, Outstanding, POLL, STATE_WAIT, STOP_MARGIN,
    Standing, UNKNOWN_SCOPE, assess, assess_released, carriers, collect_matching, inspect, io,
    observe, registry_dir,
};
use crate::error::DevError;
use crate::output::{self, ConsoleSession};
use brokkr_child_env::SERVE_ENV;
use brokkr_lock::RunToken;
use std::path::Path;
use std::time::Instant;

/// `brokkr serve --stop [WHICH]`. Bare: the current project's one
/// outstanding generation. WHICH: a name in the current project, or a listed
/// id (any prefix of a token) in any project; a WHICH matching more than one
/// generation refuses. Takes no lock: the generation is resolved once, to a
/// token, and only that token is acted on. With `forget`, see [`forget`].
pub(crate) fn cmd_stop(
    console: &ConsoleSession,
    which: Option<&str>,
    root: Option<&Path>,
    forget: bool,
) -> Result<(), DevError> {
    let started = Instant::now();
    let dir = registry_dir()?;
    if forget {
        return self::forget(console, &dir, which);
    }
    if let Some(which) = which {
        // An exact token takes precedence over a name. The explicit form
        // never consults unrelated entries, even for an expired token.
        let explicit = which.strip_prefix("id:");
        if let Some(token) = RunToken::parse(explicit.unwrap_or(which))
            && let Some(one) = lookup_stop_id(&dir, &token)?
        {
            if explicit.is_none() {
                refuse_stack_member(&one)?;
            }
            return stop_selected(console, &dir, &one, started);
        }
        if explicit.is_some() {
            return Err(DevError::Refused(format!(
                "no live serve matches '{which}'"
            )));
        }
    }
    // A bare token can also be a name. Read the registry for names and
    // prefixes, but only run carrier scans on candidates.
    let chosen = collect_matching(&dir, |entry| {
        let in_project = entry.intent.as_ref().is_some_and(|i| {
            root == Some(i.scope.root.as_path()) && which.is_none_or(|w| i.name == w)
        });
        in_project || which.is_some_and(|w| w.len() >= 4 && entry.token.as_str().starts_with(w))
    })?;
    if let Some(one) = chosen.iter().find(|one| which == Some(one.token.as_str())) {
        refuse_stack_member(one)?;
        return stop_selected(console, &dir, one, started);
    }
    match chosen.as_slice() {
        [one] => {
            refuse_stack_member(one)?;
            stop_selected(console, &dir, one, started)
        }
        [] => {
            let what = which.map_or_else(
                || "no live serve in this project".to_owned(),
                |w| format!("no live serve matches '{w}'"),
            );
            // A name or prefix miss still lists live alternatives. An exact
            // id miss returned above and never needs that census.
            let live = inspect(&dir)?;
            Err(DevError::Refused(with_listing(what, &live)))
        }
        many => {
            let what = format!(
                "{} match; name one by its id",
                output::count(many.len(), "serve")
            );
            Err(DevError::Refused(with_listing(what, many)))
        }
    }
}

/// A stack member is stopped through its stack, which stops what restarts
/// with it. A selector resolved here is never handed to the stack: the stack
/// would resolve the member again under its lock and could stop a
/// replacement this stop never selected. Only `id:TOKEN` stops the one
/// generation directly. The hints name the slot by key, which works
/// wherever the command runs.
fn refuse_stack_member(one: &Outstanding) -> Result<(), DevError> {
    let Some(intent) = &one.intent else {
        return Ok(());
    };
    let Some(tag) = &intent.stack else {
        return Ok(());
    };
    let key = crate::stack::state::Slot {
        root: intent.scope.root.clone(),
        stack: tag.stack.clone(),
        project: None,
    }
    .key();
    Err(DevError::Refused(format!(
        "{} is a member of stack {}: `brokkr stack stop key:{key} {}` stops it and every member \
         restarting with it when the stack records it, `brokkr stack down key:{key}` takes the \
         stack down, and `brokkr serve --stop id:{}` stops this generation alone, which the \
         stack's next up starts again",
        one.name(),
        tag.stack,
        intent.name,
        one.token.as_str()
    )))
}

fn lookup_stop_id(dir: &Path, token: &RunToken) -> Result<Option<Outstanding>, DevError> {
    match registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))? {
        Some(entry) => match assess(entry, None) {
            Assessment::Outstanding(one) => Ok(Some(one)),
            Assessment::Quiescent(_) => Ok(None),
        },
        None => Ok(None),
    }
}

fn stop_selected(
    console: &ConsoleSession,
    dir: &Path,
    one: &Outstanding,
    started: Instant,
) -> Result<(), DevError> {
    stop_from(console, dir, &one.token, started)?;
    console.serve_msg(&format!("stopped {} [{}]", one.name(), one.short_id()));
    Ok(())
}

/// `brokkr serve --stop --forget id:TOKEN`: retire one exact generation on
/// the operator's word that its processes are gone, where nothing here can
/// check. Only the exact token is accepted, since the assertion is about a
/// record the operator looked at, and a name or prefix can come to select
/// another. The decision precedes any signal: an owned generation refuses
/// (its supervisor lives somewhere), and so does one not established to come
/// from another PID namespace, which a plain stop handles. Positive evidence
/// against the assertion vetoes it: this command carrying the token, or a
/// read-only scan here finding a process that does. An empty or unreadable
/// scan leaves the decision to the operator. Retirement releases the
/// generation's worktree pins and removes its files where it can reach them.
fn forget(console: &ConsoleSession, dir: &Path, which: Option<&str>) -> Result<(), DevError> {
    let Some(token) = which
        .and_then(|which| which.strip_prefix("id:"))
        .and_then(RunToken::parse)
    else {
        return Err(DevError::Usage(
            "--forget takes the serve's full id, as `--stop id:TOKEN --forget`".into(),
        ));
    };
    let entry = registry::read_entry(dir, &token)
        .map_err(io("cannot read a serve entry"))?
        .ok_or_else(|| DevError::Refused(format!("no serve entry id:{}", token.as_str())))?;
    let label = entry.intent.as_ref().map_or_else(
        || format!("serve id:{}", token.as_str()),
        |i| format!("{}/{}", i.project(), i.name),
    );
    let intent = match (entry.status, entry.intent) {
        (Status::Corrupt(why), _) => return Err(corrupt_stop(&token, &why)),
        (_, None) => return Err(corrupt_stop(&token, "intent is missing")),
        (Status::Owned(_), Some(_)) => {
            return Err(DevError::Refused(format!(
                "{label}: its supervisor still holds ownership, so it is running somewhere; \
                 --forget retires only a serve whose supervisor is gone"
            )));
        }
        (Status::Released, Some(intent)) => intent,
    };
    if !registry::foreign_pid_namespace(&intent.host) {
        return Err(DevError::Refused(format!(
            "{label}: --forget retires only a serve established to come from another PID \
             namespace of this boot, and this command cannot establish that for this one"
        )));
    }
    if std::env::var_os(SERVE_ENV).is_some_and(|own| own == token.as_str()) {
        return Err(DevError::Refused(format!(
            "{label}: this command carries the serve's own token, so its processes are not gone"
        )));
    }
    if let Some(left) = carriers::find_one(SERVE_ENV, token.as_str()) {
        return Err(DevError::Refused(format!(
            "{label}: a process visible here still carries its token ({}); it stays outstanding",
            carriers::describe_sample(std::slice::from_ref(&left))
        )));
    }
    let deadline = Deadline::new(Instant::now(), CLEANUP_WAIT);
    registry::retire(console, dir, &intent, Some(deadline))
        .map_err(io("cannot retire the serve"))?;
    registry::sync_dir(dir).map_err(|e| DevError::IoContext {
        action: format!(
            "{label}: its entry was removed, but making the removal durable failed while syncing"
        )
        .into(),
        path: Some(dir.to_owned()),
        source: std::sync::Arc::new(e),
    })?;
    console.serve_msg(&format!("forgot {label} [{}]", registry::short_id(&token)));
    Ok(())
}

fn with_listing(mut what: String, live: &[Outstanding]) -> String {
    if live.is_empty() {
        what.push_str("; no serves are live");
        return what;
    }
    what.push_str("; live serves:");
    for one in live {
        what.push_str("\n  ");
        what.push_str(&one.describe());
    }
    what
}

/// Stop one generation and retire it. Success means its supervisor is gone
/// and a carrier scan in its namespace found nothing left - the best-effort
/// limit the module doc states. Anything less is an error that leaves the
/// generation outstanding.
pub(super) fn stop(console: &ConsoleSession, dir: &Path, token: &RunToken) -> Result<(), DevError> {
    stop_from(console, dir, token, Instant::now())
}

fn stop_from(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    started: Instant,
) -> Result<(), DevError> {
    let Some(entry) = registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))?
    else {
        return Ok(());
    };
    let status = entry.status;
    if let Status::Corrupt(why) = &status {
        return Err(corrupt_stop(token, why));
    }
    let intent = entry
        .intent
        .ok_or_else(|| corrupt_stop(token, "intent is missing"))?;
    let supervisor_budget = STATE_WAIT + intent.grace + STOP_MARGIN + KILL_WAIT;
    let deadline = Deadline::new(started, supervisor_budget + CLEANUP_WAIT);
    if matches!(status, Status::Owned(_)) {
        if registry::scope_of(&intent) != registry::Scope::Here {
            return Err(DevError::Refused(format!(
                "{}/{}: {UNKNOWN_SCOPE}; stop it from where it was started",
                intent.project(),
                intent.name
            )));
        }
        stop_supervisor(
            console,
            dir,
            token,
            &intent,
            Deadline::new(started, supervisor_budget),
        )?;
    }
    let label = format!("{}/{}", intent.project(), intent.name);
    let mut failures = crate::process::ReapFailures::default();
    let found = assess_released(intent, |token| {
        let (scanned, reported) =
            carriers::sweep_until(token, carriers::Exempt::Family, Some(deadline));
        failures = reported;
        scanned
    });
    let delivery = if failures.count() == 0 {
        String::new()
    } else {
        format!(
            "; {} ({failures})",
            output::count(failures.count(), "delivery failure")
        )
    };
    match found {
        Assessment::Quiescent(intent) => retire_stopped(console, dir, &intent, deadline),
        Assessment::Outstanding(one) => {
            let reason = match one.standing {
                Standing::Abandoned(left) => {
                    let own = left.iter().any(|c| c.exempt);
                    format!(
                        "its supervisor is gone but {} still carry its token ({}){}; it stays outstanding",
                        output::count(left.len(), "process"),
                        carriers::describe_sample(&left),
                        if own {
                            ", including this command's family"
                        } else {
                            ""
                        }
                    )
                }
                Standing::Unknown(why)
                    if one
                        .intent
                        .as_ref()
                        .is_some_and(|i| registry::foreign_pid_namespace(&i.host)) =>
                {
                    format!(
                        "{why}; it stays outstanding. If its processes are gone (the sandbox \
                         it started in has exited), `brokkr serve --stop id:{} --forget` \
                         retires it",
                        token.as_str()
                    )
                }
                Standing::Unknown(why) => format!("{why}; it stays outstanding"),
                _ => {
                    return Err(DevError::Internal(
                        "unexpected serve state after releasing ownership".into(),
                    ));
                }
            };
            Err(DevError::Refused(format!("{label}: {reason}{delivery}")))
        }
    }
}

fn corrupt_stop(token: &RunToken, why: &str) -> DevError {
    DevError::Refused(format!(
        "serve id:{} has a corrupt registry entry: {why}; inspect the record before retrying",
        token.as_str()
    ))
}

fn retire_stopped(
    console: &ConsoleSession,
    dir: &Path,
    intent: &Intent,
    deadline: Deadline,
) -> Result<(), DevError> {
    registry::retire(console, dir, intent, Some(deadline))
        .map_err(io("cannot retire the stopped serve"))
}

/// Ask the supervisor to stop, then make sure it has: SIGTERM through a
/// verified pidfd, its grace plus the margin for its own cleanup, then
/// SIGKILL (parent-death takes the server with it). Returns once ownership is
/// released; an error if ownership persists.
fn stop_supervisor(
    console: &ConsoleSession,
    dir: &Path,
    token: &RunToken,
    intent: &Intent,
    deadline: Deadline,
) -> Result<(), DevError> {
    let identity_deadline = Deadline::new(deadline.started, STATE_WAIT);
    let state = loop {
        let Some(now) =
            registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))?
        else {
            return Ok(());
        };
        match now.status {
            Status::Released => return Ok(()),
            Status::Owned(Some(state)) => break state,
            Status::Owned(None) => {}
            Status::Corrupt(why) => return Err(corrupt_stop(token, &why)),
        }
        if !identity_deadline.sleep(POLL) {
            return Err(DevError::Refused(format!(
                "{}/{} is still starting and has published no supervisor to signal; try again",
                intent.project(),
                intent.name
            )));
        }
    };
    let boot = intent.host.boot.as_ref();
    let held_error = |reason: &str| {
        DevError::Refused(format!(
            "the supervisor of {}/{} (PID {}) still holds its ownership lock; it stays outstanding{reason}",
            intent.project(),
            intent.name,
            state.supervisor.pid().get()
        ))
    };
    let confirm_release = |until, reason: &str| {
        wait_free(dir, token, until).map_err(|error| {
            if reason.is_empty() {
                error
            } else {
                DevError::Refused(format!("{error}{reason}"))
            }
        })
    };
    let supervisor = match crate::process::VerifiedProcess::open(state.supervisor, boot) {
        Ok(process) => process,
        Err(error) => {
            // A concurrent stop can release ownership while identity is being
            // read. Ownership release confirms cleanup can proceed.
            let budget = deadline.started.elapsed().saturating_add(KILL_WAIT);
            let release = Deadline::new(deadline.started, budget.min(deadline.budget));
            let reason = format!("; {error}");
            if confirm_release(release, &reason)? {
                return Ok(());
            }
            return Err(held_error(&reason));
        }
    };
    let mut reason = supervisor
        .send_signal(libc::SIGTERM)
        .err()
        .map(|error| format!("; SIGTERM failed ({error})"))
        .unwrap_or_default();
    let grace = intent.grace + STOP_MARGIN;
    let term_budget = deadline.started.elapsed().saturating_add(grace);
    let term_deadline = Deadline::new(
        deadline.started,
        term_budget.min(deadline.budget - KILL_WAIT),
    );
    if confirm_release(term_deadline, &reason)? {
        return Ok(());
    }
    console.serve_msg(&format!(
        "the supervisor of {}/{} did not release its ownership lock within {}{reason}; sending SIGKILL",
        intent.project(),
        intent.name,
        output::format_duration(grace),
    ));
    let kill = supervisor.send_signal(libc::SIGKILL);
    let kill_budget = deadline.started.elapsed().saturating_add(KILL_WAIT);
    let kill_deadline = Deadline::new(deadline.started, kill_budget.min(deadline.budget));
    match kill {
        Ok(true) => {}
        Ok(false) => reason.push_str("; SIGKILL found the supervisor already exited"),
        Err(error) => reason.push_str(&format!("; SIGKILL failed ({error})")),
    }
    if confirm_release(kill_deadline, &reason)? {
        return Ok(());
    }
    Err(held_error(&reason))
}

/// Wait for the entry's ownership lock to release within the current stop deadline.
fn wait_free(dir: &Path, token: &RunToken, deadline: Deadline) -> Result<bool, DevError> {
    loop {
        match registry::read_entry(dir, token).map_err(io("cannot read a serve entry"))? {
            None => return Ok(true),
            Some(entry) => match entry.status {
                Status::Released => return Ok(true),
                Status::Owned(_) => {}
                Status::Corrupt(why) => return Err(corrupt_stop(token, &why)),
            },
        }
        if !deadline.sleep(POLL) {
            return Ok(false);
        }
    }
}

/// Stop generation `token` and confirm, durably, that no entry names it.
pub(crate) fn stop_generation(console: &ConsoleSession, token: &RunToken) -> Result<(), DevError> {
    let dir = registry_dir()?;
    stop(console, &dir, token)?;
    match observe(token)? {
        None => Ok(()),
        Some(_) => Err(DevError::Refused(format!(
            "serve id:{} is still registered after its stop",
            token.as_str()
        ))),
    }
}
