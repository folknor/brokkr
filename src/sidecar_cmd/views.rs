//! The single-run views, written once over a [`Source`]: the selected child
//! of each selected iteration of a script-bench run.

use super::source::Source;
use crate::error::DevError;
use crate::output::ConsoleSession;
use crate::request::SidecarQuery;
use crate::sidecar::Sample;
use crate::sidecar_fmt::{
    CallStreams, PhaseQuery, PhaseSelection, print_call_timelines, print_counters,
    print_field_stat, print_marker_durations, print_phase_summary, sidecar_marker_json,
    sidecar_sample_json_projected, stream_markers,
};

/// A view whose answer is one process timeline: concatenated runs would make
/// one timeline, and one wall, out of several processes.
fn one_run(run_filter: Option<usize>, what: &str) -> Result<usize, DevError> {
    run_filter.ok_or_else(|| {
        DevError::Usage(format!(
            "{what} reads one run; pass --run N instead of --run all"
        ))
    })
}

pub(super) fn phase_summary(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let run_filter = src.run_filter(console, q.run.as_deref())?;
    let run = one_run(run_filter, "the per-phase summary")?;
    src.check_call(console, run_filter, q.call.as_deref())?;
    let markers = src.markers(run_filter)?;
    let calls = src.calls(run_filter)?;
    let sink_ends = src.sink_ends(run_filter)?;
    let process = src.process(console, run);
    if let Some(call) = q.call.as_deref() {
        let streams = CallStreams {
            markers: &stream_markers(&markers, Some(call)),
            calls: &calls
                .iter()
                .filter(|s| s.call == call)
                .cloned()
                .collect::<Vec<_>>(),
            sink_ends: &sink_ends
                .iter()
                .filter(|s| s.call == call)
                .cloned()
                .collect::<Vec<_>>(),
        };
        print_call_timelines(&streams, process, q.human);
        return Ok(());
    }
    // Samples gate the process resource table only when the process is
    // known through them alone; a call's marker intervals stand without
    // them. A bench child's interval is known, so its phases stand without
    // samples too.
    let (samples, _) = src.samples(run_filter)?;
    if samples.is_empty() && process.wall_us().is_none() {
        console.result_msg("no sidecar samples for this result");
    } else {
        print_phase_summary(
            &samples,
            &markers,
            process,
            src.host(run),
            src.cpu_tick_hz(run),
            q.human,
        );
    }
    print_call_timelines(
        &CallStreams {
            markers: &markers,
            calls: &calls,
            sink_ends: &sink_ends,
        },
        process,
        q.human,
    );
    Ok(())
}

/// `--phase` for the sample and counter views, in the selected stream of one
/// run, with a notice of what it selected: the rows on stdout cannot say.
/// `--call` without `--phase` cannot select samples: no call window is known.
fn phase_selection(
    console: &ConsoleSession,
    src: &Source,
    run_filter: Option<usize>,
    q: &SidecarQuery,
    samples: &[Sample],
) -> Result<Option<PhaseSelection>, DevError> {
    let Some(ref name) = q.phase else {
        return Ok(None);
    };
    let run = one_run(run_filter, "--phase")?;
    let markers = src.markers(run_filter)?;
    let calls = src.calls(run_filter)?;
    let span = q
        .call
        .as_deref()
        .and_then(|call| calls.iter().find(|s| s.call == call));
    let selection = PhaseSelection::resolve(
        PhaseQuery {
            name,
            occurrence: q.occurrence,
        },
        &markers,
        samples,
        q.call.as_deref(),
        span,
        src.process(console, run),
    )?;
    console.sidecar_msg(&selection.notice());
    Ok(Some(selection))
}

fn sample_call_needs_phase(q: &SidecarQuery) -> Result<(), DevError> {
    if q.call.is_some() && q.phase.is_none() {
        return Err(DevError::Usage(
            "--call with --samples or --stat needs --phase: samples are process-wide and \
             no call window is known"
                .into(),
        ));
    }
    Ok(())
}

struct FilteredSamples {
    samples: Vec<Sample>,
    runs: Vec<Option<usize>>,
    indices: Vec<usize>,
    phase: Option<PhaseSelection>,
}

/// The selected runs' samples, the phase and the filter indices. The phase is
/// resolved before the notice that nothing was sampled.
fn filtered_samples(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<FilteredSamples, DevError> {
    sample_call_needs_phase(q)?;
    let run_filter = src.run_filter(console, q.run.as_deref())?;
    src.check_call(console, run_filter, q.call.as_deref())?;
    let (samples, runs) = src.samples(run_filter)?;
    let phase = phase_selection(console, src, run_filter, q, &samples)?;
    if samples.is_empty() {
        console.result_msg("no sidecar samples for this result");
    }
    let indices = q.filters.indices(&samples, phase.as_ref());
    Ok(FilteredSamples {
        samples,
        runs,
        indices,
        phase,
    })
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
pub(super) fn samples(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let FilteredSamples {
        samples,
        runs,
        indices,
        ..
    } = filtered_samples(console, src, q)?;
    let fields = if q.fields.is_empty() {
        None
    } else {
        Some(&q.fields)
    };
    for i in indices {
        println!(
            "{}",
            sidecar_sample_json_projected(&samples[i], fields, runs[i])
        );
    }
    Ok(())
}

/// The selected runs' markers, narrowed to one call when `--call` is given.
fn call_markers(
    src: &Source,
    run_filter: Option<usize>,
    call: Option<&str>,
) -> Result<Vec<crate::sidecar::Marker>, DevError> {
    let mut markers = src.markers(run_filter)?;
    if let Some(call) = call {
        markers.retain(|m| m.call.as_deref() == Some(call));
    }
    Ok(markers)
}

#[allow(clippy::print_stdout)] // Data output; preserve its bytes and stdout stream.
pub(super) fn markers(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let run_filter = src.run_filter(console, q.run.as_deref())?;
    src.check_call(console, run_filter, q.call.as_deref())?;
    let markers = call_markers(src, run_filter, q.call.as_deref())?;
    if markers.is_empty() {
        console.result_msg("no sidecar markers for this result");
        return Ok(());
    }
    for m in &markers {
        println!("{}", sidecar_marker_json(m));
    }
    Ok(())
}

/// START/END spans per stream. A library call's stored boundaries are not
/// read here, deliberately: a span names its own two ends, so it needs no
/// return to close it, and one that crosses the return is what the harness
/// marked (`docs/commands/measure.md`, Marker and counter rules).
pub(super) fn durations(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let run_filter = src.run_filter(console, q.run.as_deref())?;
    src.check_call(console, run_filter, q.call.as_deref())?;
    let markers = call_markers(src, run_filter, q.call.as_deref())?;
    if markers.is_empty() {
        console.result_msg("no sidecar markers for this result");
        return Ok(());
    }
    // Pairing and collapsing run per (run, call) stream.
    print_marker_durations(&markers, q.human);
    Ok(())
}

pub(super) fn stalls(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let run_filter = src.run_filter(console, q.run.as_deref())?;
    let run = one_run(run_filter, "--stalls")?;
    src.check_call(console, run_filter, q.call.as_deref())?;
    // Stalls roll up cumulative `*_wait_ns` counters (not markers - markers are
    // reserved for phase boundaries). print_stalls handles the empty case.
    let mut counters = src.counters(run_filter)?;
    if let Some(call) = q.call.as_deref() {
        counters.retain(|c| c.call.as_deref() == Some(call));
    }
    let wall_us = if counters
        .iter()
        .any(|c| c.call.is_none() && c.name.ends_with("_wait_ns"))
    {
        src.stall_wall_us(console, run)?
    } else {
        None
    };
    let calls = src.calls(run_filter)?;
    crate::sidecar_fmt::print_stalls(console, &counters, wall_us, &calls, q.human);
    Ok(())
}

pub(super) fn counters(
    console: &ConsoleSession,
    src: &Source,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let run_filter = src.run_filter(console, q.run.as_deref())?;
    src.check_call(console, run_filter, q.call.as_deref())?;
    // The phase is validated before any empty result can return.
    let phase = if q.phase.is_some() {
        let (samples, _) = src.samples(run_filter)?;
        phase_selection(console, src, run_filter, q, &samples)?
    } else {
        None
    };
    let mut counters = src.counters(run_filter)?;
    if let Some(call) = q.call.as_deref() {
        counters.retain(|c| c.call.as_deref() == Some(call));
        if counters.is_empty() {
            console.result_msg(&format!("call '{call}' emitted no counters"));
            return Ok(());
        }
    }
    if counters.is_empty() {
        console.result_msg("no counters for this result");
        return Ok(());
    }
    if let Some(ref needle) = q.grep {
        counters.retain(|c| c.name.contains(needle.as_str()));
        if counters.is_empty() {
            console.result_msg(&format!("no counters matching '{needle}'"));
            return Ok(());
        }
    }
    if let Some(phase) = phase {
        // The phase belongs to the stream it resolved in; another call's
        // counters inside the same intervals are not that phase's.
        let stream = q.call.as_deref();
        counters.retain(|c| c.call.as_deref() == stream && phase.contains(c.timestamp_us));
    }
    print_counters(&counters, q.human);
    Ok(())
}

pub(super) fn stat(
    console: &ConsoleSession,
    src: &Source,
    field: &str,
    q: &SidecarQuery,
) -> Result<(), DevError> {
    let FilteredSamples {
        samples,
        indices,
        phase,
        ..
    } = filtered_samples(console, src, q)?;
    let filtered: Vec<&Sample> = indices.into_iter().map(|i| &samples[i]).collect();
    print_field_stat(&filtered, field, phase.as_ref());
    Ok(())
}
