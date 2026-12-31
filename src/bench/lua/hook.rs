//! One call of a function a script declares beside `bench`.

use super::errors::{Lines, abort_of, located, rendered};
use super::host::{Abort, Args, Host, Value};
use super::script::Script;
use super::state::{Ctx, Marks, Modules, Phase, ctx, fresh_state};
use super::values::push_value;
use super::watch::watched;
use crate::output::ConsoleSession;
use ::dellingr::error::{Error, ErrorKind};
use ::dellingr::{ArgCount, LuaType, RetCount, State};

/// A function a script may declare beside `bench`, which the runner calls
/// for every arm before anything is measured: each in a fresh State, the
/// chunk's top level first, passing by returning nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hook {
    /// `validate(params, keys)`: are these params ones the bench can run?
    /// Pure: no child, no handle, no `since()`.
    Validate,
    /// `preflight(params, keys)`: does the host provide what the bench
    /// needs? External programs only.
    Preflight,
    /// `validate_built(params, keys)`: does the build this arm measures take
    /// these params? The build only, once it exists.
    ValidateBuilt,
    /// `fstrim(params, keys)`: does each iteration of this arm start on a
    /// freshly trimmed scratch filesystem? Pure as `validate`, and answers
    /// with exactly one boolean.
    Fstrim,
}

impl Hook {
    /// The global the script declares it as.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Validate => "validate",
            Self::Preflight => "preflight",
            Self::ValidateBuilt => "validate_built",
            Self::Fstrim => "fstrim",
        }
    }

    fn phase(self) -> Phase {
        match self {
            Self::Validate | Self::Fstrim => Phase::Validate,
            Self::Preflight => Phase::Preflight,
            Self::ValidateBuilt => Phase::ValidateBuilt,
        }
    }
}

/// How a hook ended. Every failure's reason follows the script line that
/// raised it, when one did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookOutcome {
    /// The hook returned nothing.
    Passed,
    /// `fstrim()` returned its one boolean.
    Decided(bool),
    /// The script refused: `fail(reason)` or a failed `r:ok()`, what it
    /// checked is not there.
    Refused(String),
    /// The script itself is wrong: a Lua error, a builtin it may not call or
    /// called wrongly, a hook that is not a function or returned a value.
    Broken(String),
    /// brokkr's own machinery failed while the hook ran.
    Failed(String),
    Interrupted,
}

/// What one hook did: how it ended, and every library module it asked
/// `require` for, loaded or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hooked {
    pub(crate) outcome: HookOutcome,
    pub(crate) modules: std::collections::BTreeSet<String>,
}

/// Run a declared hook in a fresh State: the chunk's top level, then
/// `hook(params, keys)`, which passes by returning nothing. Returns the host
/// back.
pub(crate) fn run_hook<H: Host>(
    console: &ConsoleSession,
    hook: Hook,
    script: &Script,
    args: &Args,
    host: H,
) -> (Hooked, H) {
    let interrupt = ::dellingr::Interrupt::new();
    let (mut state, ok, marks) = match fresh_state::<H>(Some((script, interrupt.clone(), console)))
    {
        Ok(fresh) => fresh,
        Err(error) => {
            return (
                Hooked {
                    outcome: HookOutcome::Failed(format!("cannot set up the Lua state: {error}")),
                    modules: std::collections::BTreeSet::new(),
                },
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
    let outcome = watched::<H, _>(&interrupt, || {
        call_hook::<H>(hook, &mut state, script, args, &marks)
    })
    .unwrap_or_else(|error| HookOutcome::Failed(error.to_string()));
    let ctx = state
        .user_data_mut::<Option<Ctx<H>>>()
        .and_then(Option::take);
    match ctx {
        Some(ctx) => (
            Hooked {
                outcome,
                modules: ctx.modules.attempted,
            },
            ctx.host,
        ),
        // The context is set above and only taken here.
        None => unreachable!("the hook's host context went missing"),
    }
}

fn call_hook<H: Host>(
    hook: Hook,
    state: &mut State,
    script: &Script,
    args: &Args,
    marks: &Marks,
) -> HookOutcome {
    let name = hook.name();
    let lines = Lines::of(script);
    let broken = |error: Error| {
        if matches!(error.kind(), ErrorKind::Interrupted) {
            return HookOutcome::Interrupted;
        }
        match abort_of(&error) {
            Some(Abort::Interrupted) => HookOutcome::Interrupted,
            Some(Abort::Fail(why)) => HookOutcome::Refused(located(&error, lines, why)),
            Some(Abort::Failed(why)) => HookOutcome::Broken(located(&error, lines, why)),
            Some(Abort::Machinery(why)) => HookOutcome::Failed(located(&error, lines, why)),
            None => HookOutcome::Broken(rendered(error, lines)),
        }
    };
    if let Err(error) = state
        .load(&script.program)
        .and_then(|()| state.call(ArgCount::Fixed(0), RetCount::Fixed(0)))
    {
        return broken(error);
    }
    if let Err(error) = state.get_global(name) {
        return HookOutcome::Broken(format!("cannot read {name}: {error}"));
    }
    if state.typ(-1) != LuaType::Function {
        return HookOutcome::Broken(format!(
            "the script assigns {name}, but its top level left it a {}: define function \
             {name}(params, keys) unconditionally and branch inside it",
            state.typ(-1).as_str()
        ));
    }
    if let Err(error) = push_value(state, &Value::Table(args.params.clone()), marks) {
        return HookOutcome::Broken(format!("cannot make the params table: {error}"));
    }
    if let Err(error) = push_value(state, &Value::Table(args.keys.clone()), marks) {
        return HookOutcome::Broken(format!("cannot make the keys table: {error}"));
    }
    if let Some(ctx) = ctx::<H>(state) {
        ctx.phase = hook.phase();
    }
    // Every value it returns is counted: the function and its two arguments
    // sit at the top, and what is left above their base after the call is
    // what it returned, a `return nil` among them.
    let base = state.get_top().saturating_sub(3);
    let called = state.call(ArgCount::Fixed(2), RetCount::All);
    if let Some(ctx) = ctx::<H>(state) {
        ctx.phase = Phase::TopLevel;
    }
    if let Err(error) = called {
        return broken(error);
    }
    let returned = state.get_top().saturating_sub(base);
    if hook == Hook::Fstrim {
        return if returned == 1 && state.typ(-1) == LuaType::Boolean {
            HookOutcome::Decided(state.to_boolean(-1))
        } else {
            HookOutcome::Broken(format!(
                "fstrim() returned {returned} value{}{}: it answers with exactly one boolean, \
                 whether each iteration starts on a freshly trimmed scratch",
                if returned == 1 { "" } else { "s" },
                if returned == 1 {
                    format!(", a {}", state.typ(-1).as_str())
                } else {
                    String::new()
                }
            ))
        };
    }
    match returned {
        0 => HookOutcome::Passed,
        n => HookOutcome::Broken(format!(
            "{name}() returned {n} value{} (the first a {}): it passes by returning nothing \
             and refuses with fail()",
            if n == 1 { "" } else { "s" },
            state.typ(-isize::try_from(n).unwrap_or(1)).as_str()
        )),
    }
}
