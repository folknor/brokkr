//! `--phase`: which occurrences of a name a view selected, and the time they
//! cover. The occurrences are the selection; the merged coverage is derived
//! from them and only answers whether a stamp is inside, so overlapping
//! same-name spans count a reading once and still count as several.

use std::num::NonZeroUsize;

use super::{Process, split_call, stream_markers};
use crate::error::DevError;
use crate::sidecar::{self, PhaseKind, PhaseLookup, PhaseMatch};

/// `--phase NAME [--occurrence N]` as typed.
#[derive(Clone, Copy)]
pub(crate) struct PhaseQuery<'a> {
    pub(crate) name: &'a str,
    /// 1-based among the occurrences of the resolved name.
    pub(crate) occurrence: Option<NonZeroUsize>,
}

/// The occurrences `--phase` selected in one stream of one run.
#[derive(Debug)]
pub(crate) struct PhaseSelection {
    /// The marker or span name the query resolved to, escaped for display.
    name: String,
    kind: PhaseKind,
    /// How many occurrences the name has, whichever were chosen.
    matched: usize,
    occurrence: Option<NonZeroUsize>,
    /// The chosen occurrences, half-open, in start order, zero-length ones
    /// included.
    windows: Vec<(i64, i64)>,
    /// `windows` as disjoint ascending intervals.
    coverage: Vec<(i64, i64)>,
    unpaired_starts: usize,
    unpaired_ends: usize,
}

impl PhaseSelection {
    /// Resolve inside one stream of one run: the process stream, or `call`'s.
    /// The name rules are [`sidecar::Timeline::resolve_phase`]'s.
    ///
    /// A call with known boundaries (`span`, from a library harness's call
    /// document) resolves in its phases, the markers up to its return, and
    /// its last phase ends there; a marker after the return is the call's
    /// tail, not timed work, and is refused as a phase. Without boundaries a
    /// call's final marker has no known end. A selection that includes it is
    /// an error, never an interval borrowed from the process end and never an
    /// aggregate that silently leaves the occurrence out.
    pub(crate) fn resolve(
        query: PhaseQuery<'_>,
        markers: &[sidecar::Marker],
        samples: &[sidecar::Sample],
        call: Option<&str>,
        span: Option<&sidecar::CallSpan>,
        process: Process,
    ) -> Result<Self, DevError> {
        let phase = query.name;
        let stream = stream_markers(markers, call);
        let (phases, tail) = split_call(&stream, span);
        let timeline = match (call, span) {
            (None, _) => process.timeline(&stream, samples),
            (Some(_), Some(span)) => sidecar::Timeline::closed(&phases, span.return_us),
            (Some(_), None) => sidecar::Timeline::open(&stream),
        };
        let refuse = |why: String| Err(DevError::Config(format!("--phase: {why}")));
        match timeline.resolve_phase(phase) {
            PhaseLookup::Found(found) => Self::choose(query, &found, call),
            PhaseLookup::Ambiguous(names) => refuse(format!(
                "'{phase}' is part of several marker names, pass one of them: {names:?}"
            )),
            PhaseLookup::OnlyEnds => refuse(format!(
                "'{phase}' has {phase}_END markers and no {phase}_START; pass {phase}_END for \
                 what follows them"
            )),
            PhaseLookup::Missing
                if !matches!(
                    sidecar::Timeline::open(&tail).resolve_phase(phase),
                    PhaseLookup::Missing
                ) =>
            {
                refuse(format!(
                    "'{phase}' matches only markers call '{}' emitted after it returned, its \
                     tail, which is not timed call work",
                    call.unwrap_or_default()
                ))
            }
            PhaseLookup::Missing => refuse(format!(
                "no marker matching '{phase}'. Available: markers {:?}, spans {:?}",
                timeline.marker_names(),
                timeline.span_names()
            )),
        }
    }

    fn choose(
        query: PhaseQuery<'_>,
        found: &PhaseMatch,
        call: Option<&str>,
    ) -> Result<Self, DevError> {
        let name = shown(&found.name);
        let matched = found.occurrences.len();
        let chosen = match query.occurrence {
            None => &found.occurrences[..],
            Some(n) => match found.occurrences.get(n.get() - 1) {
                Some(one) => std::slice::from_ref(one),
                None => {
                    return Err(DevError::Config(format!(
                        "--occurrence: no occurrence {n} of '{name}', which has {matched}"
                    )));
                }
            },
        };
        let Some(windows) = chosen
            .iter()
            .map(|&(start, end)| Some((start, end?)))
            .collect::<Option<Vec<_>>>()
        else {
            // Only a stream's last marker is open, so every other is bounded.
            let others = if matched > 1 {
                format!(
                    ": it is occurrence {matched} of {matched}, pass --occurrence for an \
                     earlier one"
                )
            } else {
                String::new()
            };
            return Err(DevError::Config(format!(
                "--phase: '{name}' resolves to the last marker of call '{}', which has no known \
                 end{others}",
                call.unwrap_or_default()
            )));
        };
        Ok(Self {
            name,
            kind: found.kind,
            matched,
            occurrence: query.occurrence,
            coverage: merge(&windows),
            windows,
            unpaired_starts: found.unpaired_starts,
            unpaired_ends: found.unpaired_ends,
        })
    }

    /// Whether any chosen occurrence contains the stamp.
    pub(crate) fn contains(&self, timestamp_us: i64) -> bool {
        let after = self
            .coverage
            .partition_point(|&(start, _)| start <= timestamp_us);
        after > 0 && timestamp_us < self.coverage[after - 1].1
    }

    /// How many chosen occurrences hold at least one of the stamps. One stamp
    /// counts for every overlapping occurrence it falls in, so this can exceed
    /// the number of stamps.
    fn sampled(&self, stamps: impl Iterator<Item = i64>) -> usize {
        let mut stamps: Vec<i64> = stamps.collect();
        stamps.sort_unstable();
        self.windows
            .iter()
            .filter(|&&(start, end)| {
                stamps
                    .get(stamps.partition_point(|&t| t < start))
                    .is_some_and(|&t| t < end)
            })
            .count()
    }

    fn noun(&self) -> &'static str {
        match self.kind {
            PhaseKind::Span => "span",
            PhaseKind::Segment => "segment",
        }
    }

    /// What the query selected, for the notice every `--phase` view prints.
    pub(crate) fn notice(&self) -> String {
        let covered_us = self.coverage.iter().fold(0_i128, |sum, &(start, end)| {
            sum + i128::from(end) - i128::from(start)
        });
        let plural = if self.matched == 1 { "" } else { "s" };
        let which = self
            .occurrence
            .map_or_else(String::new, |n| format!("occurrence {n} of "));
        let mut notice = format!(
            "--phase: {which}{} '{}' {}{plural}, covering {}.{:03}ms",
            self.matched,
            self.name,
            self.noun(),
            covered_us / 1_000,
            covered_us % 1_000
        );
        if self.unpaired_starts > 0 || self.unpaired_ends > 0 {
            notice.push_str(&format!(
                "; left out {} unpaired {name}_START and {} unpaired {name}_END",
                self.unpaired_starts,
                self.unpaired_ends,
                name = self.name
            ));
        }
        notice
    }

    /// The `--stat` lines that say what the statistic describes.
    pub(super) fn stat_lines(&self, stamps: impl Iterator<Item = i64>) -> Vec<String> {
        let mut lines = vec![
            format!("phase    {}", self.name),
            format!(
                "{}s{}{}",
                self.noun(),
                " ".repeat(8 - self.noun().len()),
                self.matched
            ),
        ];
        if let Some(n) = self.occurrence {
            lines.push(format!("occurrence {n}"));
        }
        lines.push(format!("sampled  {}", self.sampled(stamps)));
        lines
    }
}

/// A marker name is untrusted FIFO text, so its control characters are escaped
/// before it goes into a line of text.
fn shown(name: &str) -> String {
    let mut shown = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_control() {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// Windows in start order as disjoint ones, empty ones dropped.
fn merge(windows: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for &(start, end) in windows.iter().filter(|(start, end)| start < end) {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn stream(call: Option<&str>, markers: &[(i64, &str)]) -> Vec<sidecar::Marker> {
        (0..)
            .zip(markers)
            .map(|(marker_idx, &(timestamp_us, name))| sidecar::Marker {
                marker_idx,
                timestamp_us,
                name: name.to_owned(),
                run_idx: 0,
                call: call.map(str::to_owned),
            })
            .collect()
    }

    const CHILD: Process = Process::Child {
        wall_us: 1_000,
        end: sidecar::ChildEnd::Wall(1_000),
    };

    fn select(
        markers: &[(i64, &str)],
        name: &str,
        occurrence: usize,
    ) -> Result<PhaseSelection, DevError> {
        PhaseSelection::resolve(
            PhaseQuery {
                name,
                occurrence: NonZeroUsize::new(occurrence),
            },
            &stream(None, markers),
            &[],
            None,
            None,
            CHILD,
        )
    }

    pub(in crate::sidecar_fmt) fn selection(markers: &[(i64, &str)], name: &str) -> PhaseSelection {
        select(markers, name, 0).unwrap()
    }

    fn refusal(markers: &[(i64, &str)], name: &str, occurrence: usize) -> String {
        select(markers, name, occurrence).unwrap_err().to_string()
    }

    #[test]
    fn a_repeated_span_name_selects_every_completed_span() {
        let markers = [
            (0, "WARM_START"),
            (10, "WARM_END"),
            (20, "WARM_START"),
            (30, "WARM_END"),
            (40, "WARM_START"),
        ];
        let all = selection(&markers, "WARM");
        assert_eq!(all.windows, [(0, 10), (20, 30)]);
        for (stamp, inside) in [(0, true), (9, true), (10, false), (15, false), (20, true)] {
            assert_eq!(all.contains(stamp), inside, "{stamp}");
        }
        assert!(!all.contains(-1) && !all.contains(45));
        let notice = all.notice();
        assert!(
            notice.contains("2 'WARM' spans, covering 0.020ms"),
            "{notice}"
        );
        assert!(notice.contains("1 unpaired WARM_START"), "{notice}");

        let second = select(&markers, "WARM", 2).unwrap();
        assert_eq!((second.matched, &second.windows[..]), (2, &[(20, 30)][..]));
        assert!(second.notice().contains("occurrence 2 of 2 'WARM' spans"));
        let past = refusal(&markers, "WARM", 3);
        assert!(
            past.contains("no occurrence 3 of 'WARM', which has 2"),
            "{past}"
        );

        // An exact marker name takes all its segments, the last to the end.
        let starts = selection(&markers, "WARM_START");
        assert_eq!(starts.windows, [(0, 10), (20, 30), (40, 1_000)]);
    }

    #[test]
    fn overlapping_spans_cover_once_and_are_each_counted() {
        let markers = [
            (0, "W_START"),
            (10, "W_START"),
            (20, "W_END"),
            (30, "W_END"),
            (30, "W_START"),
            (30, "W_END"),
        ];
        let all = selection(&markers, "W");
        assert_eq!(all.windows, [(0, 20), (10, 30), (30, 30)]);
        assert_eq!(all.coverage, [(0, 30)]);
        // One reading is evidence for both spans; the empty span never has any.
        assert_eq!(all.sampled([15].into_iter()), 2);
        assert_eq!(all.sampled([30].into_iter()), 0);
        assert_eq!(
            all.stat_lines([15].into_iter()),
            ["phase    W", "spans    3", "sampled  2"]
        );
        assert_eq!(
            select(&markers, "W", 2).unwrap().stat_lines([].into_iter()),
            ["phase    W", "spans    3", "occurrence 2", "sampled  0"]
        );
    }

    #[test]
    fn untrusted_names_and_stamps_are_reported_whole() {
        let odd = selection(&[(i64::MIN, "A\rB"), (0, "C")], "A");
        let notice = odd.notice();
        assert!(notice.contains(r"'A\rB' segment"), "{notice}");
        assert!(
            notice.contains("covering 9223372036854775.808ms"),
            "{notice}"
        );
        assert_eq!(odd.stat_lines([].into_iter())[0], r"phase    A\rB");
    }

    #[test]
    fn a_partial_name_must_pick_out_one_marker_name() {
        let killed = [(0, "READ"), (10, "STAGE2_START")];
        let stage = selection(&killed, "STAGE2");
        assert_eq!(stage.windows, [(10, 1_000)]);
        assert!(stage.notice().contains("1 'STAGE2_START' segment,"));

        let several = [
            (0, "PREWARM_START"),
            (10, "WARMUP_START"),
            (20, "WARMUP_START"),
        ];
        let ambiguous = refusal(&several, "WARM", 0);
        assert!(
            ambiguous.contains(r#"["PREWARM_START", "WARMUP_START"]"#),
            "{ambiguous}"
        );
        // What follows an END is not the span it ended.
        let ends = [(0, "WARM_END"), (10, "CHECK"), (20, "WARM_END")];
        assert!(refusal(&ends, "WARM", 0).contains("no WARM_START"));
        assert_eq!(selection(&ends, "WARM_END").windows, [(0, 10), (20, 1_000)]);

        let pairs = [(0, "A_START"), (1, "A_END"), (2, "A_START"), (3, "A_END")];
        let missing = refusal(&pairs, "nope", 0);
        assert!(
            missing.contains(r#"markers ["A_START", "A_END"], spans ["A"]"#),
            "{missing}"
        );
    }

    #[test]
    fn a_call_with_boundaries_closes_its_last_phase_at_return_and_refuses_its_tail() {
        let markers = stream(Some("a"), &[(10, "READ"), (40, "WRITE"), (90, "CLEANUP")]);
        let span = sidecar::CallSpan {
            call: "a".to_owned(),
            entry_us: 5,
            return_us: 60,
            seal_us: 100,
            stream_state: "sealed".to_owned(),
            stream_drops: 0,
            run_idx: 0,
        };
        let resolve = |name, span| {
            let query = PhaseQuery {
                name,
                occurrence: None,
            };
            PhaseSelection::resolve(query, &markers, &[], Some("a"), span, CHILD)
                .map(|selected| selected.windows)
        };
        assert_eq!(resolve("WRITE", Some(&span)).unwrap(), [(40, 60)]);
        let tail = resolve("CLEANUP", Some(&span)).unwrap_err().to_string();
        assert!(tail.contains("after it returned"), "{tail}");
        assert_eq!(resolve("WRITE", None).unwrap(), [(40, 90)]);
        // Without boundaries the last marker has no known end, and a known
        // child wall bounds no call stream.
        assert!(resolve("CLEANUP", None).is_err());
    }

    #[test]
    fn an_occurrence_with_no_known_end_is_refused_rather_than_left_out() {
        let markers = stream(Some("a"), &[(0, "WORK"), (10, "WORK"), (20, "WORK")]);
        let resolve = |occurrence| {
            let query = PhaseQuery {
                name: "WORK",
                occurrence: NonZeroUsize::new(occurrence),
            };
            PhaseSelection::resolve(query, &markers, &[], Some("a"), None, CHILD)
        };
        for open in [0, 3] {
            let error = resolve(open).unwrap_err().to_string();
            assert!(error.contains("occurrence 3 of 3"), "{error}");
        }
        assert_eq!(resolve(2).unwrap().windows, [(10, 20)]);
    }
}
