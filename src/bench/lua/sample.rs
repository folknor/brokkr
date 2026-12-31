//! One iteration of a script bench: its deadline, its timed `bench()` call
//! and how it ended.

use super::errors::{Lines, abort_of, located, rendered};
use super::extract::{Expansion, extract_record};
use super::host::{Abort, Args, Host, Value};
use super::script::Script;
use super::state::{Ctx, Marks, Modules, Phase, ctx, fresh_state};
use super::values::push_value;
use super::watch::watched_until;
use crate::output::ConsoleSession;
use ::dellingr::error::{Error, ErrorKind};
use ::dellingr::{ArgCount, LuaType, RetCount, State};
use std::time::{Duration, Instant};

/// How one sample ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SampleOutcome {
    /// `bench()` returned nil (`None`) or a string, its verdict.
    Completed(Option<String>),
    Failed(String),
    Interrupted,
}

/// One sample: its outcome, the block's wall (absent when `bench()` was
/// never called) and `record` as extracted (absent when it never was).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sample {
    pub(crate) outcome: SampleOutcome,
    pub(crate) wall: Option<Duration>,
    pub(crate) record: Option<serde_json::Map<String, serde_json::Value>>,
    /// Every library module the sample asked `require` for, loaded or not.
    pub(crate) modules: std::collections::BTreeSet<String>,
}

/// Run one sample of `script` in a fresh State: the chunk's top level, then
/// `bench(params, keys)` timed from its call to its return, then `record`
/// extracted. Returns the host for the next sample.
pub(crate) fn run_sample<H: Host>(
    console: &ConsoleSession,
    script: &Script,
    args: &Args,
    host: H,
) -> (Sample, H) {
    run_sample_until(console, script, args, host, None)
}

/// When an iteration must be over: `limit` as declared, expiring `at`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Deadline {
    pub(crate) limit: Duration,
    pub(crate) at: Instant,
}

impl Deadline {
    /// A deadline of `limit` from now.
    pub(crate) fn from_now(limit: Duration) -> Option<Self> {
        // A bound beyond the monotonic clock cannot expire.
        let at = Instant::now().checked_add(limit)?;
        Some(Self { limit, at })
    }

    pub(crate) fn passed(&self) -> bool {
        Instant::now() >= self.at
    }

    /// Why an iteration that ran past it failed.
    pub(crate) fn reason(&self) -> String {
        format!(
            "the iteration passed its deadline of {}: brokkr interrupted its script and \
             killed any child it had running",
            crate::output::format_duration(self.limit)
        )
    }
}

/// [`run_sample`] bounded by `deadline`: at its expiry the State is
/// interrupted, and a sample still running then, or ending after it, fails
/// with the deadline's reason. A pending stop still ends it interrupted.
pub(crate) fn run_sample_until<H: Host>(
    console: &ConsoleSession,
    script: &Script,
    args: &Args,
    host: H,
    deadline: Option<Deadline>,
) -> (Sample, H) {
    let (mut sample, host) = sample_watched(console, script, args, host, deadline);
    // The deadline's own interrupt reads as `Interrupted` too; only a
    // pending stop keeps that outcome.
    if let Some(deadline) = deadline
        && deadline.passed()
        && !H::stop_requested()
    {
        sample.outcome = SampleOutcome::Failed(deadline.reason());
        sample.record = None;
    }
    (sample, host)
}

fn sample_watched<H: Host>(
    console: &ConsoleSession,
    script: &Script,
    args: &Args,
    host: H,
    deadline: Option<Deadline>,
) -> (Sample, H) {
    let interrupt = ::dellingr::Interrupt::new();
    let (mut state, ok, marks) = match fresh_state::<H>(Some((script, interrupt.clone(), console)))
    {
        Ok(fresh) => fresh,
        Err(error) => {
            return (
                failed(format!("cannot set up the Lua state: {error}"), None),
                host,
            );
        }
    };
    state.set_user_data(Some(Ctx {
        host,
        phase: Phase::TopLevel,
        ok,
        marks: marks.clone(),
        modules: Modules::of(script),
    }));
    let mut sample = watched_until::<H, _>(&interrupt, deadline.map(|d| d.at), || {
        sample::<H>(&mut state, script, args, &marks)
    })
    .unwrap_or_else(|error| failed(error.to_string(), None));
    let ctx = state
        .user_data_mut::<Option<Ctx<H>>>()
        .and_then(Option::take);
    match ctx {
        Some(ctx) => {
            sample.modules = ctx.modules.attempted;
            (sample, ctx.host)
        }
        // The context is set above and only taken here.
        None => unreachable!("the sample's host context went missing"),
    }
}

fn failed(reason: String, wall: Option<Duration>) -> Sample {
    Sample {
        outcome: SampleOutcome::Failed(reason),
        wall,
        record: None,
        modules: std::collections::BTreeSet::new(),
    }
}

fn sample<H: Host>(state: &mut State, script: &Script, args: &Args, marks: &Marks) -> Sample {
    let lines = Lines::of(script);
    if let Err(error) = state
        .load(&script.program)
        .and_then(|()| state.call(ArgCount::Fixed(0), RetCount::Fixed(0)))
    {
        return ended(error, lines, None);
    }
    if let Err(error) = state.get_global("bench") {
        return failed(format!("cannot read bench: {error}"), None);
    }
    if state.typ(-1) != LuaType::Function {
        return failed(
            "the script defines no bench() function at its top level".to_owned(),
            None,
        );
    }
    if let Err(error) = push_value(state, &Value::Table(args.params.clone()), marks) {
        return failed(format!("cannot make the params table: {error}"), None);
    }
    if let Err(error) = push_value(state, &Value::Table(args.keys.clone()), marks) {
        return failed(format!("cannot make the keys table: {error}"), None);
    }
    let start = Instant::now();
    let Some(context) = ctx::<H>(state) else {
        return failed("bench() has no host context".to_owned(), None);
    };
    let Some(host) = context.host.iteration_effects() else {
        return failed("bench() has no iteration host".to_owned(), None);
    };
    host.begin_block(start);
    context.phase = Phase::Bench;
    let called = state.call(ArgCount::Fixed(2), RetCount::Fixed(1));
    let wall = start.elapsed();
    if let Some(ctx) = ctx::<H>(state) {
        ctx.phase = Phase::TopLevel;
    }
    if let Err(error) = called {
        return ended(error, lines, Some(wall));
    }
    let verdict = match state.typ(-1) {
        LuaType::Nil => None,
        LuaType::String => match state.to_bytes(-1).map(|b| String::from_utf8(b.to_vec())) {
            Ok(Ok(text)) => Some(text),
            _ => {
                return failed(
                    "bench() returned a verdict that is not UTF-8".to_owned(),
                    Some(wall),
                );
            }
        },
        other => {
            return failed(
                format!(
                    "bench() returned a {}: a verdict is nil or a string",
                    other.as_str()
                ),
                Some(wall),
            );
        }
    };
    let limit = ctx::<H>(state)
        .and_then(|ctx| ctx.host.record_budget())
        .and_then(|budget| budget.as_ref().ok().copied())
        .unwrap_or(usize::MAX);
    let mut budget = Expansion::new(limit);
    let result = extract_record(state, marks, &mut budget);
    if budget.exceeded
        && let Some(slot) = ctx::<H>(state).and_then(|ctx| ctx.host.record_budget())
    {
        *slot = Err(());
    }
    match result {
        Ok(record) => Sample {
            outcome: SampleOutcome::Completed(verdict),
            wall: Some(wall),
            record: Some(record),
            modules: std::collections::BTreeSet::new(),
        },
        Err(why) => failed(format!("record {why}"), Some(wall)),
    }
}

/// A sample ended by an error out of the chunk or `bench()`. A builtin's
/// failure is its reason after the script line that called it; any other
/// error is dellingr's own rendering, its traceback included, with every
/// line of the script's own chunk mapped.
fn ended(error: Error, lines: Lines<'_>, wall: Option<Duration>) -> Sample {
    let outcome = match abort_of(&error) {
        _ if matches!(error.kind(), ErrorKind::Interrupted) => SampleOutcome::Interrupted,
        Some(Abort::Interrupted) => SampleOutcome::Interrupted,
        Some(Abort::Failed(why) | Abort::Fail(why) | Abort::Machinery(why)) => {
            SampleOutcome::Failed(located(&error, lines, why))
        }
        None => {
            let shown = rendered(error, lines);
            SampleOutcome::Failed(if shown.trim().is_empty() {
                "the script failed".to_owned()
            } else {
                shown
            })
        }
    };
    Sample {
        outcome,
        wall,
        record: None,
        modules: std::collections::BTreeSet::new(),
    }
}
