//! The resolved requests of the `results` and `sidecar` commands
//! ([`ResultsQuery`], [`SidecarQuery`]), built from the parsed CLI.

use crate::bench::results::BenchFilter;
use crate::cli::SidecarCmd;
use crate::error::DevError;
use crate::sidecar_fmt::{TimelineFilters, sample_field};

/// Refuse an empty (or all-whitespace) prefix: as a `LIKE` pattern it would
/// match every run. `what` names the thing ("uuid") in the error.
pub(crate) fn require_prefix(prefix: &str, what: &str) -> Result<(), DevError> {
    if prefix.trim().is_empty() {
        return Err(DevError::Config(format!(
            "empty {what} prefix would match every row - give at least one character"
        )));
    }
    Ok(())
}

/// One selected result view after the CLI's mutually-exclusive selectors and
/// fixed-width compare operands have been resolved.
pub(crate) enum ResultsView {
    Table,
    Uuid {
        prefix: String,
    },
    Compare {
        commits: (String, String),
    },
    /// `--invocation ID`: one `--rounds` invocation's summary.
    Invocation {
        prefix: String,
        metric: Option<String>,
    },
}

/// The complete request for the `results` command.
pub(crate) struct ResultsQuery {
    pub(crate) view: ResultsView,
    pub(crate) filter: BenchFilter,
    pub(crate) top: usize,
    /// The detected project's name, which selects its runs in the bench
    /// store.
    pub(crate) project: String,
}

/// One selected sidecar view. Selectors are resolved before the command
/// handler receives the request, and compare operands are always a pair.
pub(crate) enum SidecarView {
    Summary {
        uuid: String,
    },
    Samples {
        uuid: String,
    },
    Markers {
        uuid: String,
    },
    Durations {
        uuid: String,
    },
    Counters {
        uuid: String,
    },
    Stalls {
        uuid: String,
    },
    Stat {
        uuid: String,
        field: &'static str,
    },
    Compare {
        operands: (CompareOperand, CompareOperand),
    },
}

/// A `--compare` operand with a validated prefix and optional bench selection.
pub(crate) struct CompareOperand {
    pub(crate) value: String,
    pub(crate) prefix: String,
    pub(crate) iteration: Option<usize>,
    pub(crate) child: Option<usize>,
}

impl CompareOperand {
    fn parse(value: String) -> Result<Self, DevError> {
        let mut parts = value.split('/');
        let prefix = parts.next().unwrap_or_default();
        require_prefix(prefix, "uuid")?;
        let mut number = |what: &str| -> Result<Option<usize>, DevError> {
            parts
                .next()
                .map(|n| {
                    n.parse::<usize>().map_err(|_| {
                        DevError::Usage(format!(
                            "--compare: '{value}': {what} '{n}' is not a number (UUID, UUID/ITER or \
                             UUID/ITER/CHILD)"
                        ))
                    })
                })
                .transpose()
        };
        let iteration = number("iteration")?;
        let child = number("child")?;
        if parts.next().is_some() {
            return Err(DevError::Usage(format!(
                "--compare: '{value}' has more than UUID/ITER/CHILD"
            )));
        }
        Ok(Self {
            prefix: prefix.to_owned(),
            value,
            iteration,
            child,
        })
    }
}

/// The validated request for the `sidecar` command.
pub(crate) struct SidecarQuery {
    pub(crate) view: SidecarView,
    pub(crate) human: bool,
    pub(crate) run: Option<String>,
    /// `--child`: the child of each selected iteration of a script-bench run.
    pub(crate) child: Option<usize>,
    pub(crate) phase: Option<String>,
    /// `--occurrence`: one occurrence of the phase, 1-based; `None` is all.
    pub(crate) occurrence: Option<std::num::NonZeroUsize>,
    /// Substring filter on counter names, for the `--counters` view.
    pub(crate) grep: Option<String>,
    /// One call stream; `None` is the process stream plus, where the view
    /// shows them, every call stream.
    pub(crate) call: Option<String>,
    pub(crate) filters: TimelineFilters,
    pub(crate) fields: Vec<String>,
}

impl TryFrom<SidecarCmd> for SidecarQuery {
    type Error = DevError;

    fn try_from(args: SidecarCmd) -> Result<Self, Self::Error> {
        // Validate timeline options before accessing history, including when
        // neither store contains the requested run.
        let filters = TimelineFilters::parse(&args)?;
        for field in &args.fields {
            sample_field("--fields", field)?;
        }
        let stat = args
            .stat
            .as_deref()
            .map(|field| sample_field("--stat", field))
            .transpose()?;
        let view = if let Some(values) = args.compare {
            let (a, b) = compare_pair(values, "--compare")?;
            // Validate both sides even when neither store can supply a timeline.
            SidecarView::Compare {
                operands: (CompareOperand::parse(a)?, CompareOperand::parse(b)?),
            }
        } else {
            let uuid = args.query.ok_or_else(|| {
                DevError::Usage("sidecar requires a UUID unless --compare is used".into())
            })?;
            require_prefix(&uuid, "uuid")?;
            if args.samples {
                SidecarView::Samples { uuid }
            } else if args.markers {
                SidecarView::Markers { uuid }
            } else if args.durations {
                SidecarView::Durations { uuid }
            } else if args.counters {
                SidecarView::Counters { uuid }
            } else if args.stalls {
                SidecarView::Stalls { uuid }
            } else if let Some(field) = stat {
                SidecarView::Stat { uuid, field }
            } else {
                SidecarView::Summary { uuid }
            }
        };
        Ok(Self {
            view,
            human: args.human,
            run: args.run,
            child: args.child,
            phase: args.phase,
            occurrence: args.occurrence,
            grep: args.grep,
            call: args.call,
            filters,
            fields: args.fields,
        })
    }
}

/// Fixed-width comparison operands while argv is still at the CLI boundary.
pub(crate) fn compare_pair<T>(values: Vec<T>, option: &str) -> Result<(T, T), DevError> {
    let [first, second]: [T; 2] = values
        .try_into()
        .map_err(|_| DevError::Usage(format!("{option} requires exactly two values")))?;
    Ok((first, second))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_prefix_is_refused() {
        assert!(require_prefix("", "uuid").is_err());
        assert!(require_prefix("  ", "uuid").is_err());
        assert!(require_prefix("a", "uuid").is_ok());
    }
}
