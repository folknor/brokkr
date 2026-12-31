//! Which phase each builtin may be called in, and the host effects it then
//! reaches.

use super::host::{Host, IterationEffects, LaunchEffects};
use super::state::{Phase, ctx, raise_failed};
use ::dellingr::State;
use ::dellingr::error::Error;

/// The host, for a builtin only `bench()` may call.
pub(super) fn require_bench<H: Host>(state: &mut State, name: &str) -> Result<(), Error> {
    let phase = ctx::<H>(state).map(|c| c.phase);
    if phase != Some(Phase::Bench) {
        let place = phase.map_or("at a chunk's top level", Phase::place);
        return Err(raise_failed(
            state,
            format!("{name}() is only available inside bench(), not {place}"),
        ));
    }
    Ok(())
}

pub(super) fn with_iteration<H: Host, T>(
    state: &mut State,
    name: &str,
    call: impl FnOnce(&mut dyn IterationEffects) -> T,
) -> Result<T, Error> {
    ctx::<H>(state)
        .and_then(|ctx| ctx.host.iteration_effects())
        .map(call)
        .ok_or_else(|| raise_failed(state, format!("{name}(): no iteration host")))
}

/// The host, for a call: inside `bench()` any, inside `preflight()` only an
/// external program's, since the build does not exist yet, and inside
/// `validate_built()` only the build's. `external` is `None` until the
/// call's options say which it is.
pub(super) fn require_launch<H: Host>(
    state: &mut State,
    name: &str,
    external: Option<bool>,
) -> Result<(), Error> {
    let phase = ctx::<H>(state).map(|c| c.phase);
    match (phase, external) {
        (Some(Phase::Bench), _)
        | (Some(Phase::Preflight), None | Some(true))
        | (Some(Phase::ValidateBuilt), None | Some(false)) => {}
        (Some(Phase::ValidateBuilt), Some(true)) => {
            return Err(raise_failed(
                state,
                format!(
                    "{name}(): program is not available inside validate_built(), which runs \
                     only the build: run an external program in preflight()"
                ),
            ));
        }
        (Some(Phase::Preflight), Some(false)) => {
            return Err(raise_failed(
                state,
                format!(
                    "{name}() runs the build, which does not exist yet inside preflight(): run \
                     an external program with binary_with({{program = ...}})"
                ),
            ));
        }
        (other, _) => {
            let place = other.map_or("at a chunk's top level", Phase::place);
            return Err(raise_failed(
                state,
                format!(
                    "{name}() is only available inside bench(), preflight() and \
                     validate_built(), not {place}"
                ),
            ));
        }
    }
    Ok(())
}

/// The host, for `since()`: a git question, asked inside `bench()`,
/// `preflight()` and `validate_built()` only, so a chunk's top level and
/// `validate()` stay pure.
pub(super) fn require_git<H: Host>(state: &mut State, name: &str) -> Result<(), Error> {
    let phase = ctx::<H>(state).map(|c| c.phase);
    if !matches!(
        phase,
        Some(Phase::Bench | Phase::Preflight | Phase::ValidateBuilt)
    ) {
        let place = phase.map_or("at a chunk's top level", Phase::place);
        return Err(raise_failed(
            state,
            format!(
                "{name}() is only available inside bench(), preflight() and validate_built(), \
                 not {place}"
            ),
        ));
    }
    Ok(())
}

pub(super) fn with_launch<H: Host, T>(
    state: &mut State,
    name: &str,
    call: impl FnOnce(&mut dyn LaunchEffects) -> T,
) -> Result<T, Error> {
    let host: Option<&mut dyn LaunchEffects> = ctx::<H>(state).and_then(|ctx| match ctx.phase {
        Phase::Bench => ctx
            .host
            .iteration_effects()
            .map(|host| host as &mut dyn LaunchEffects),
        Phase::Preflight => ctx
            .host
            .preflight_effects()
            .map(|host| host as &mut dyn LaunchEffects),
        Phase::ValidateBuilt => ctx.host.built_effects(),
        Phase::TopLevel | Phase::Validate => None,
    });
    host.map(call)
        .ok_or_else(|| raise_failed(state, format!("{name}(): no launch host")))
}
