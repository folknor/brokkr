//! A param's value domain: its declaration's rules, and the judgement of a
//! default or a command line's value.

use super::params::FromPath;
use std::collections::BTreeSet;

/// A param's value domain. Every param declares one, so no value reaches a
/// script unchecked by accident: `free` is the deliberate opt-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Domain {
    /// `from = "..."`: the keys of a config table.
    From(FromPath),
    /// `choices = [...]`: one of these strings, checked when the bench binds.
    Choices(Vec<String>),
    /// `validated = true`: a plain string the script's `validate()` checks,
    /// which the script must then declare.
    Validated,
    /// `free = true`: a plain string brokkr deliberately does not check.
    Free,
    /// `integer = "u32"` (a width, `min`, `max`): a canonical decimal within
    /// the bounds, checked when the bench binds and delivered as its text.
    Integer(IntegerDomain),
    /// `number = true` (`min`, `max`): text that parses as a finite f64
    /// within the bounds, delivered as its text.
    Number {
        min: Option<FloatBound>,
        max: Option<FloatBound>,
    },
    /// `bbox = true`: `lon_min,lat_min,lon_max,lat_max` by the dataset bbox
    /// rules, each occurrence taken whole and delivered as given.
    Bbox,
}

/// A `number` bound: always finite (load refuses any other), so equality by
/// bits is equality by value and `Eq` holds.
#[derive(Debug, Clone, Copy)]
pub struct FloatBound(pub f64);

impl PartialEq for FloatBound {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for FloatBound {}

/// An `integer` domain's width and inclusive bounds, the bounds already
/// narrowed to the width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegerDomain {
    /// The width as declared (`u32`, `i64`, ...).
    pub width: String,
    pub signed: bool,
    pub min: i128,
    pub max: i128,
}

/// The widths `integer` names, with their ranges.
const WIDTHS: &[(&str, i128, i128)] = &[
    ("u8", 0, u8::MAX as i128),
    ("u16", 0, u16::MAX as i128),
    ("u32", 0, u32::MAX as i128),
    ("u64", 0, u64::MAX as i128),
    ("i8", i8::MIN as i128, i8::MAX as i128),
    ("i16", i16::MIN as i128, i16::MAX as i128),
    ("i32", i32::MIN as i128, i32::MAX as i128),
    ("i64", i64::MIN as i128, i64::MAX as i128),
];

impl Domain {
    /// Whether this domain checks a plain param's value itself, so binding
    /// judges each item with [`Domain::admit`].
    pub fn typed(&self) -> bool {
        matches!(self, Self::Integer(_) | Self::Number { .. } | Self::Bbox)
    }

    /// Judge one item of a typed domain: `Err` says why it is refused, in
    /// the words a refusal follows the param and value with. Any other
    /// domain admits everything here.
    pub fn admit(&self, item: &str) -> Result<(), String> {
        match self {
            Self::Integer(domain) => {
                // Canonical decimal: one spelling per value, so the stored
                // key pairs; no sign but a `-` on a nonzero signed value.
                let (negative, digits) = match item.strip_prefix('-') {
                    Some(rest) if domain.signed => (true, rest),
                    _ => (false, item),
                };
                let canonical = !digits.is_empty()
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && (digits == "0" || !digits.starts_with('0'))
                    && !(negative && digits == "0");
                if !canonical {
                    return Err(format!(
                        "is not a {} integer: digits only, {}no '+', no leading zero",
                        domain.width,
                        if domain.signed {
                            "a '-' for a negative value, "
                        } else {
                            "no sign, "
                        }
                    ));
                }
                let value = digits
                    .parse::<i128>()
                    .ok()
                    .map(|v| if negative { -v } else { v });
                match value {
                    Some(v) if (domain.min..=domain.max).contains(&v) => Ok(()),
                    _ => Err(format!(
                        "is outside {}..{} ({})",
                        domain.min, domain.max, domain.width
                    )),
                }
            }
            Self::Number { min, max } => {
                let value = item
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| "is not a finite number".to_owned())?;
                if min.is_some_and(|m| value < m.0) || max.is_some_and(|m| value > m.0) {
                    return Err(format!("is outside {}", number_range(*min, *max)));
                }
                Ok(())
            }
            Self::Bbox => item
                .parse::<crate::datasets::Bbox>()
                .map(|_| ())
                .map_err(|e| format!("is not a bbox lon_min,lat_min,lon_max,lat_max: {e}")),
            Self::From(_) | Self::Choices(_) | Self::Validated | Self::Free => Ok(()),
        }
    }
}

/// A `choices` or typed default judged here as binding would judge it, so
/// one that loads binds: every item in the domain, none twice. An unsplit
/// default is one item. Free and `from` defaults are judged when selected.
/// Their bind-time grammar is part of the load contract: rejecting unused
/// defaults here would also refuse configs that load and override them.
pub(super) fn check_default(
    at: &str,
    domain: &Domain,
    default: &str,
    split: bool,
) -> Result<(), String> {
    if !matches!(domain, Domain::Choices(_)) && !domain.typed() {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    let items: Vec<&str> = if split {
        default.split(',').collect()
    } else {
        vec![default]
    };
    for item in items {
        let why = match domain {
            Domain::Choices(choices) if !choices.iter().any(|c| c == item) => {
                Some(format!("is not among its choices ({})", choices.join(", ")))
            }
            Domain::Choices(_) => None,
            typed => typed.admit(item).err(),
        };
        if let Some(why) = why {
            return Err(format!(
                "{at}: default {default:?} holds {item:?}, which {why}"
            ));
        }
        if !seen.insert(item) {
            return Err(format!("{at}: default {default:?} gives {item:?} twice"));
        }
    }
    Ok(())
}

/// A `number = true` domain, its `min` and `max` finite and in order. An
/// integer bound is refused past 2^53, where an f64 would silently move it.
pub(super) fn number_domain(
    at: &str,
    min: Option<&toml::Value>,
    max: Option<&toml::Value>,
) -> Result<Domain, String> {
    let bound = |key: &str, value: Option<&toml::Value>| match value {
        None => Ok(None),
        Some(toml::Value::Float(f)) if f.is_finite() => Ok(Some(FloatBound(*f))),
        Some(toml::Value::Integer(i)) if i.unsigned_abs() <= crate::bench::json::EXACT_INTEGER => {
            Ok(Some(FloatBound(*i as f64)))
        }
        Some(other) => Err(format!(
            "{at}: {key} {other} is not a finite number an f64 holds exactly"
        )),
    };
    let (min, max) = (bound("min", min)?, bound("max", max)?);
    if let (Some(lo), Some(hi)) = (min, max)
        && lo.0 > hi.0
    {
        return Err(format!("{at}: min {} is above max {}", lo.0, hi.0));
    }
    Ok(Domain::Number { min, max })
}

/// A `number` domain's bounds as `MIN..MAX`, an absent end left empty.
pub fn number_range(min: Option<FloatBound>, max: Option<FloatBound>) -> String {
    let end = |b: Option<FloatBound>| b.map_or_else(String::new, |b| b.0.to_string());
    format!("{}..{}", end(min), end(max))
}

/// An `integer = WIDTH` domain, its `min` and `max` TOML integers within the
/// width and in order. A bound is a TOML integer, so a u64 bound above
/// `i64::MAX` cannot be written; the width's own maximum needs none.
pub(super) fn integer_domain(
    at: &str,
    width: &str,
    min: Option<&toml::Value>,
    max: Option<&toml::Value>,
) -> Result<IntegerDomain, String> {
    let Some(&(_, lo, hi)) = WIDTHS.iter().find(|(name, _, _)| *name == width) else {
        return Err(format!(
            "{at}: integer {width:?} is not a width - give one of {}",
            WIDTHS
                .iter()
                .map(|(n, _, _)| *n)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    let bound = |key: &str, value: Option<&toml::Value>, or: i128| match value {
        None => Ok(or),
        Some(toml::Value::Integer(i)) if (lo..=hi).contains(&i128::from(*i)) => Ok(i128::from(*i)),
        Some(other) => Err(format!(
            "{at}: {key} {other} is not an integer within {width} ({lo}..{hi})"
        )),
    };
    let (min, max) = (bound("min", min, lo)?, bound("max", max, hi)?);
    if min > max {
        return Err(format!("{at}: min {min} is above max {max}"));
    }
    Ok(IntegerDomain {
        width: width.to_owned(),
        signed: lo < 0,
        min,
        max,
    })
}

/// A `choices` list every value of which the command line can give: not
/// empty, no value blank, repeated or, unless the param is unsplit, holding
/// the `,` the command line splits values on, and for a collection (`many`)
/// none holding the `..` that binding reads there as a range.
pub(super) fn check_choices(
    at: &str,
    choices: &[String],
    many: bool,
    split: bool,
) -> Result<(), String> {
    if choices.is_empty() {
        return Err(format!("{at}: choices is empty - list the values it takes"));
    }
    let mut seen = BTreeSet::new();
    for choice in choices {
        if choice.trim().is_empty() {
            return Err(format!("{at}: choices has a blank value"));
        }
        if split && choice.contains(',') {
            return Err(format!(
                "{at}: choice {choice:?} holds a ',', which the command line splits values on, \
                 so it could never be given; split = false takes each value whole"
            ));
        }
        if many && choice.contains("..") {
            // Reject the choice before checking default membership, since a
            // default goes through the same range parser as a CLI value.
            return Err(format!(
                "{at}: choice {choice:?} holds '..', which a collection reads as a range, so it \
                 could never be given"
            ));
        }
        if !seen.insert(choice.as_str()) {
            return Err(format!("{at}: choices lists {choice:?} twice"));
        }
    }
    Ok(())
}
