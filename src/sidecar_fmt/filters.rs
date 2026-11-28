//! Validation and application of sidecar sample filters.

use std::num::NonZeroUsize;

use crate::error::DevError;
use crate::request::SidecarQuery;
use crate::sidecar::{SAMPLE_FIELDS, Sample};

/// Store selection receives a raw request. Validate it before store access,
/// then reconstruct the typed filters from that request in the sample view.
pub(crate) fn validate_timeline_args(q: &SidecarQuery) -> Result<(), DevError> {
    TimelineFilters::parse(q)?;
    for field in &q.fields {
        if field != "t" {
            sample_field("--fields", field)?;
        }
    }
    if let Some(field) = &q.stat {
        sample_field("--stat", field)?;
    }
    Ok(())
}

pub(crate) struct TimelineFilters {
    range: Option<TimeRange>,
    predicate: Option<Predicate>,
    every: NonZeroUsize,
    head: Option<usize>,
    tail: Option<usize>,
}

impl TimelineFilters {
    pub(crate) fn parse(q: &SidecarQuery) -> Result<Self, DevError> {
        let predicate = q.where_cond.as_deref().map(Predicate::parse).transpose()?;
        let range = q.range.as_deref().map(TimeRange::parse).transpose()?;
        let every = NonZeroUsize::new(q.every.unwrap_or(1))
            .ok_or_else(|| DevError::Usage("--every requires a number greater than zero".into()))?;
        Ok(Self {
            range,
            predicate,
            every,
            head: q.head,
            tail: q.tail,
        })
    }

    /// Keep indices so the caller can carry each sample's iteration alongside it.
    pub(crate) fn indices(&self, samples: &[Sample], phase: Option<(i64, i64)>) -> Vec<usize> {
        let mut indices: Vec<usize> = samples
            .iter()
            .enumerate()
            .filter(|(_, sample)| {
                let timestamp = sample.timestamp_us;
                phase.is_none_or(|(start, end)| (start..end).contains(&timestamp))
                    && self.range.is_none_or(|range| range.contains(timestamp))
                    && self
                        .predicate
                        .is_none_or(|predicate| predicate.matches(sample))
            })
            .map(|(index, _)| index)
            .step_by(self.every.get())
            .collect();
        // Tail precedes head, so both can select a window near the end.
        if let Some(tail) = self.tail
            && tail < indices.len()
        {
            indices = indices.split_off(indices.len() - tail);
        }
        if let Some(head) = self.head {
            indices.truncate(head);
        }
        indices
    }
}

#[derive(Clone, Copy)]
struct TimeRange {
    start_us: i64,
    end_us: i64,
}

impl TimeRange {
    fn parse(range: &str) -> Result<Self, DevError> {
        let (start, end) = range.split_once("..").ok_or_else(|| {
            DevError::Config(format!(
                "--range: expected 'start..end' in seconds, got '{range}'"
            ))
        })?;
        let (start_sec, start_us) = Self::endpoint(start, "start")?;
        let (end_sec, end_us) = Self::endpoint(end, "end")?;
        if start_sec > end_sec {
            return Err(DevError::Config(format!(
                "--range: start exceeds end in '{range}'"
            )));
        }
        // Each endpoint fits i64. Keep the existing sub-microsecond truncation.
        #[allow(clippy::cast_possible_truncation)]
        Ok(Self {
            start_us: start_us as i64,
            end_us: end_us as i64,
        })
    }

    fn endpoint(value: &str, name: &str) -> Result<(f64, f64), DevError> {
        let seconds: f64 = value.trim().parse().map_err(|_| {
            DevError::Config(format!("--range: cannot parse {name} '{value}' as number"))
        })?;
        let micros = seconds * 1_000_000.0;
        // The first f64 at or above i64::MAX is 2^63.
        const MAX_EXCLUSIVE: f64 = 9_223_372_036_854_775_808.0;
        if !(-MAX_EXCLUSIVE..MAX_EXCLUSIVE).contains(&micros) {
            return Err(DevError::Config(format!(
                "--range: {name} '{value}' must be finite and fit in signed microseconds"
            )));
        }
        Ok((seconds, micros))
    }

    fn contains(self, timestamp_us: i64) -> bool {
        (self.start_us..self.end_us).contains(&timestamp_us)
    }
}

fn sample_field(flag: &str, name: &str) -> Result<&'static str, DevError> {
    SAMPLE_FIELDS
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.name)
        .ok_or_else(|| {
            let known: Vec<_> = SAMPLE_FIELDS.iter().map(|field| field.name).collect();
            DevError::Config(format!(
                "{flag}: unknown sample field '{name}' (known: {})",
                known.join(", ")
            ))
        })
}

#[derive(Clone, Copy)]
enum Operator {
    GreaterOrEqual,
    LessOrEqual,
    Equal,
    NotEqual,
    Greater,
    Less,
}

#[derive(Clone, Copy)]
struct Predicate {
    field: &'static str,
    operator: Operator,
    threshold: i64,
}

impl Predicate {
    fn parse(cond: &str) -> Result<Self, DevError> {
        // Match two-character operators before their prefixes.
        for (token, operator) in [
            (">=", Operator::GreaterOrEqual),
            ("<=", Operator::LessOrEqual),
            ("==", Operator::Equal),
            ("!=", Operator::NotEqual),
            (">", Operator::Greater),
            ("<", Operator::Less),
        ] {
            if let Some((field, threshold)) = cond.split_once(token) {
                let threshold = threshold.trim();
                let threshold = threshold.parse().map_err(|_| {
                    DevError::Config(format!("--where: cannot parse '{threshold}' as integer"))
                })?;
                return Ok(Self {
                    field: sample_field("--where", field.trim())?,
                    operator,
                    threshold,
                });
            }
        }
        Err(DevError::Config(format!(
            "--where: invalid condition '{cond}' (expected e.g. 'majflt>0')"
        )))
    }

    fn matches(self, sample: &Sample) -> bool {
        sample
            .field_value(self.field)
            .is_some_and(|value| match self.operator {
                Operator::GreaterOrEqual => value >= self.threshold,
                Operator::LessOrEqual => value <= self.threshold,
                Operator::Equal => value == self.threshold,
                Operator::NotEqual => value != self.threshold,
                Operator::Greater => value > self.threshold,
                Operator::Less => value < self.threshold,
            })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::request::SidecarView;
    use crate::sidecar_fmt::timeline_arg_tests::zero_sample;

    #[test]
    fn pre_store_validation_checks_ranges_and_stride() {
        let mut query = SidecarQuery {
            view: SidecarView::Samples { uuid: "abc".into() },
            stat: None,
            human: false,
            run: None,
            child: None,
            phase: None,
            grep: None,
            call: None,
            range: Some("2..1".into()),
            where_cond: None,
            fields: Vec::new(),
            every: None,
            head: None,
            tail: None,
        };
        assert!(matches!(
            validate_timeline_args(&query),
            Err(DevError::Config(msg)) if msg.contains("--range")
        ));
        query.range = Some("1..2".into());
        assert!(validate_timeline_args(&query).is_ok());
        query.every = Some(0);
        assert!(matches!(
            validate_timeline_args(&query),
            Err(DevError::Usage(msg)) if msg.contains("--every")
        ));
    }

    #[test]
    fn time_ranges_require_finite_ordered_and_representable_endpoints() {
        for invalid in [
            "",
            "0",
            "0..0..1",
            "..1",
            "NaN..1",
            "0..inf",
            "-inf..1",
            "0..1e308",
            "-1e308..0",
            "1..0",
            "0.0000009..0.0000001",
        ] {
            assert!(TimeRange::parse(invalid).is_err(), "{invalid}");
        }
        let range = TimeRange::parse(" -0.000001 .. 0.000002 ").unwrap();
        assert!(!range.contains(-2));
        assert!(range.contains(-1));
        assert!(range.contains(1));
        assert!(!range.contains(2));
        assert!(!TimeRange::parse("0..0").unwrap().contains(0));
    }

    #[test]
    fn predicates_apply_each_operator_and_reject_malformed_conditions() {
        let sample = Sample {
            majflt: 1,
            ..zero_sample()
        };
        for (cond, matches) in [
            ("majflt >= 1", true),
            ("majflt <= 1", true),
            ("majflt == 1", true),
            ("majflt != 1", false),
            ("majflt > 1", false),
            ("majflt < 1", false),
        ] {
            assert_eq!(Predicate::parse(cond).unwrap().matches(&sample), matches);
        }
        for cond in ["majflt", "majflt=>1", "majflt>x", "majflts>0", "t>0"] {
            assert!(Predicate::parse(cond).is_err(), "{cond}");
        }
    }

    #[test]
    fn filters_keep_original_indices_and_apply_tail_before_head() {
        let samples: Vec<_> = (0..10)
            .map(|i| Sample {
                timestamp_us: i,
                majflt: i % 2,
                ..zero_sample()
            })
            .collect();
        let filters = TimelineFilters {
            range: Some(TimeRange::parse("0.000001..0.000009").unwrap()),
            predicate: Some(Predicate::parse("majflt==0").unwrap()),
            every: NonZeroUsize::new(2).unwrap(),
            head: Some(1),
            tail: Some(1),
        };
        assert_eq!(filters.indices(&samples, Some((3, 10))), [8]);
        assert!(filters.indices(&samples, Some((9, 10))).is_empty());
        assert!(filters.indices(&[], None).is_empty());
    }
}
