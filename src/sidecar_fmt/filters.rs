//! Validation and application of sidecar sample filters.

use std::num::NonZeroUsize;

use super::PhaseSelection;
use crate::cli::SidecarCmd;
use crate::error::DevError;
use crate::sidecar::{SAMPLE_FIELDS, Sample};

pub(crate) struct TimelineFilters {
    range: Option<TimeRange>,
    predicate: Option<Predicate>,
    every: NonZeroUsize,
    head: Option<usize>,
    tail: Option<usize>,
}

impl TimelineFilters {
    pub(crate) fn parse(args: &SidecarCmd) -> Result<Self, DevError> {
        let predicate = args.r#where.as_deref().map(Predicate::parse).transpose()?;
        let range = args.range.as_deref().map(TimeRange::parse).transpose()?;
        Ok(Self {
            range,
            predicate,
            every: args.every.unwrap_or(NonZeroUsize::MIN),
            head: args.head,
            tail: args.tail,
        })
    }

    /// Keep indices so the caller can carry each sample's iteration alongside it.
    pub(crate) fn indices(&self, samples: &[Sample], phase: Option<&PhaseSelection>) -> Vec<usize> {
        let mut indices: Vec<usize> = samples
            .iter()
            .enumerate()
            .filter(|(_, sample)| {
                let timestamp = sample.timestamp_us;
                phase.is_none_or(|phase| phase.contains(timestamp))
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
        let start = Seconds::parse(start, "--range: start")?;
        let end = Seconds::parse(end, "--range: end")?;
        if start.compare(&end).is_gt() {
            return Err(DevError::Config(format!(
                "--range: start exceeds end in '{range}'"
            )));
        }
        Ok(Self {
            start_us: start.micros,
            end_us: end.micros,
        })
    }

    fn contains(self, timestamp_us: i64) -> bool {
        (self.start_us..self.end_us).contains(&timestamp_us)
    }
}

// Keep normalized digits for ordering even when both bounds truncate to
// the same microsecond. The point counts digits before the microsecond dot.
struct Seconds {
    negative: bool,
    point: i128,
    digits: String,
    micros: i64,
}

impl Seconds {
    fn parse(input: &str, label: &str) -> Result<Self, DevError> {
        let invalid = || {
            DevError::Config(format!(
                "{label} '{input}' must be finite and fit in signed microseconds"
            ))
        };
        let text = input.trim();
        let negative = text.starts_with('-');
        let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
        let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
        let power = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if power.is_empty() || !power.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let exponent = exponent.parse::<i128>().unwrap_or_else(|_| {
            if exponent.starts_with('-') {
                i128::MIN
            } else {
                i128::MAX
            }
        });
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let raw = format!("{whole}{fraction}");
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let significant = raw.trim_start_matches('0');
        let digits = significant.trim_end_matches('0').to_owned();
        if digits.is_empty() {
            return Ok(Self {
                negative: false,
                point: i128::MIN,
                digits,
                micros: 0,
            });
        }
        let leading = raw.len() - significant.len();
        let point = exponent
            .saturating_add(whole.len() as i128 + 6 - leading as i128)
            .max(i128::MIN + 1);
        if point > 19 {
            return Err(invalid());
        }
        let places = usize::try_from(point).unwrap_or_default();
        let mut micros = 0_i64;
        for i in 0..places {
            let digit = i64::from(digits.as_bytes().get(i).copied().unwrap_or(b'0') - b'0');
            let signed = if negative { -digit } else { digit };
            micros = micros
                .checked_mul(10)
                .and_then(|v| v.checked_add(signed))
                .ok_or_else(invalid)?;
        }
        Ok(Self {
            negative,
            point,
            digits,
            micros,
        })
    }

    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        let magnitude = (self.point, &self.digits).cmp(&(other.point, &other.digits));
        other.negative.cmp(&self.negative).then(if self.negative {
            magnitude.reverse()
        } else {
            magnitude
        })
    }
}

pub(crate) fn sample_field(flag: &str, name: &str) -> Result<&'static str, DevError> {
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
                let field = sample_field("--where", field.trim())?;
                let threshold = if field == "t" {
                    Seconds::parse(threshold, "--where: t")?.micros
                } else {
                    threshold.parse().map_err(|_| {
                        DevError::Config(format!("--where: cannot parse '{threshold}' as integer"))
                    })?
                };
                return Ok(Self {
                    field,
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
    use crate::cli::{Cli, Command};
    use crate::sidecar_fmt::timeline_arg_tests::zero_sample;
    use clap::Parser;

    #[test]
    fn exact_seconds_select_samples() {
        let range = TimeRange::parse("1.000001..1.000002").unwrap();
        assert!(!range.contains(1_000_000));
        assert!(range.contains(1_000_001));
        assert!(!range.contains(1_000_002));
        let range = TimeRange::parse("-10000019e-7..-1").unwrap();
        assert!(range.contains(-1_000_001));
        let limits = TimeRange::parse("-9223372036854.775808..9223372036854.775807").unwrap();
        assert_eq!((limits.start_us, limits.end_us), (i64::MIN, i64::MAX));
        assert!(TimeRange::parse("0..9223372036854.775808").is_err());
        assert!(TimeRange::parse("-9223372036854.775809..0").is_err());
        let mut sample = zero_sample();
        sample.timestamp_us = 1_000_001;
        assert!(Predicate::parse("t>1").unwrap().matches(&sample));
        assert!(Predicate::parse("t==1.000001").unwrap().matches(&sample));
        assert_eq!(sample_field("--stat", "t").unwrap(), "t");
    }

    #[test]
    fn pre_store_validation_checks_ranges() {
        let argv = ["brokkr", "sidecar", "abc", "--samples", "--range", "2..1"];
        let cli = Cli::try_parse_from(argv).unwrap();
        let Command::Sidecar(mut args) = cli.command else {
            unreachable!();
        };
        assert!(matches!(
            TimelineFilters::parse(&args),
            Err(DevError::Config(msg)) if msg.contains("--range")
        ));
        args.range = Some("1..2".into());
        assert!(TimelineFilters::parse(&args).is_ok());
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
        for cond in ["majflt", "majflt=>1", "majflt>x", "majflts>0", "t>NaN"] {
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
        let phase = |start, end| {
            crate::sidecar_fmt::phase::tests::selection(&[(start, "a_START"), (end, "a_END")], "a")
        };
        assert_eq!(filters.indices(&samples, Some(&phase(3, 10))), [8]);
        assert!(filters.indices(&samples, Some(&phase(9, 10))).is_empty());
        assert!(filters.indices(&[], None).is_empty());
    }
}
