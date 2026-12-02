//! Policy declarations shared by the CLI and standalone binaries: the
//! `declare!` macro, which emits enforcement constants and their catalogue
//! from the same defaults, and the `Policy` and `Value` types a catalogue
//! holds. `Value` also carries the serde shape of the script policy JSON the
//! CLI's index reads (`{"purpose": ..., "unit": ..., "default": ...}`).
//!
//! Callers spell `brokkr_policy::declare!`, so no unit has to provide a
//! policy module at its root. Each catalogue states its own visibility,
//! `pub(crate)` or `pub`, since a catalogue in another crate must be `pub`
//! for the CLI's index to reach it. Omitting it is refused rather than read
//! as private.

use std::fmt;

/// One declared policy, as the index lists it.
pub struct Policy {
    pub owner: &'static str,
    pub purpose: &'static str,
    pub default: Value<'static>,
    pub override_option: Option<&'static str>,
}

/// A policy default with its unit.
#[derive(serde::Deserialize)]
#[serde(tag = "unit", content = "default")]
pub enum Value<'a> {
    Seconds(u64),
    Milliseconds(u64),
    Bytes(u64),
    Count(u64),
    Chars(u64),
    Lines(u64),
    Percent(u64),
    Days(u64),
    Pixels(u64),
    Text(&'a str),
    Ratio(f64),
    Unbounded,
}

impl fmt::Display for Value<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Seconds(secs) => write!(out, "{secs}s"),
            Self::Milliseconds(ms) => write!(out, "{ms} ms"),
            Self::Bytes(bytes) => write!(out, "{bytes} bytes"),
            Self::Count(count) => write!(out, "{count}"),
            Self::Chars(chars) => write!(out, "{chars} chars"),
            Self::Lines(lines) => write!(out, "{lines} lines"),
            Self::Percent(percent) => write!(out, "{percent}%"),
            Self::Days(days) => write!(out, "{days} days"),
            Self::Pixels(pixels) => write!(out, "{pixels} px"),
            Self::Text(value) => write!(out, "{value}"),
            Self::Ratio(value) => write!(out, "{value}:1"),
            Self::Unbounded => out.write_str("Unbounded"),
        }
    }
}

/// Declare enforcement constants and their metadata from the same defaults.
///
/// ```ignore
/// brokkr_policy::declare! {
///     pub(crate) EXAMPLE_POLICIES in "src/example.rs" {
///         pub(crate) const DEADLINE: Seconds = 30;
///         "Example deadline" => "--deadline";
///     }
/// }
/// ```
#[macro_export]
macro_rules! declare {
    (pub(crate) $catalog:ident in $owner:literal { $($body:tt)+ }) => {
        $crate::declare!(@catalog (pub(crate)) $catalog in $owner { $($body)+ });
    };
    (pub $catalog:ident in $owner:literal { $($body:tt)+ }) => {
        $crate::declare!(@catalog (pub) $catalog in $owner { $($body)+ });
    };
    (@catalog ($($catalog_vis:tt)+) $catalog:ident in $owner:literal { $(
        $(#[$attr:meta])* $vis:vis const $name:ident: $unit:ident $(($ty:ty))? = $default:expr;
        $purpose:literal $(=> $override_option:literal)?;
    )+ }) => {
        $(
            $(#[$attr])*
            #[doc = $purpose]
            $vis const $name: $crate::declare!(@type $unit $($ty)?) =
                $crate::declare!(@convert $unit ($default) $($ty)?);
        )+

        $($catalog_vis)+ const $catalog: &[$crate::Policy] = &[
            $(
                $crate::Policy {
                    owner: $owner,
                    purpose: $purpose,
                    default: $crate::declare!(@value $unit $name ($default) $($ty)?),
                    override_option: $crate::declare!(@override $($override_option)?),
                },
            )+
        ];
    };
    (@type Seconds) => { ::std::time::Duration };
    (@type Milliseconds) => { ::std::time::Duration };
    (@type Unbounded) => { ::std::time::Duration };
    (@type Bytes) => { usize };
    (@type $unit:ident $ty:ty) => { $ty };
    (@convert Seconds ($value:expr)) => { ::std::time::Duration::from_secs($value) };
    (@convert Milliseconds ($value:expr)) => { ::std::time::Duration::from_millis($value) };
    (@convert $unit:ident ($value:expr) $($ty:ty)?) => { $value };
    (@value Seconds $name:ident ($value:expr)) => { $crate::Value::Seconds($value) };
    (@value Milliseconds $name:ident ($value:expr)) => { $crate::Value::Milliseconds($value) };
    (@value Unbounded $name:ident ($value:expr)) => { $crate::Value::Unbounded };
    (@value Ratio $name:ident ($value:expr) $ty:ty) => { $crate::Value::Ratio($name) };
    (@value Text $name:ident ($value:expr) $ty:ty) => { $crate::Value::Text($name) };
    (@value $unit:ident $name:ident ($value:expr) $($ty:ty)?) => { $crate::Value::$unit($name as u64) };
    (@override $option:literal) => { Some($option) };
    (@override) => { None };
}

#[cfg(test)]
mod tests {
    use crate::Value;

    crate::declare! {
        pub(crate) TEST_POLICIES in "crates/policy/src/lib.rs" {
            const DEADLINE: Seconds = 30;
            "Test deadline" => "--deadline";
            const RATIO: Ratio(f64) = 1.5;
            "Test ratio";
        }
    }

    #[test]
    fn a_catalogue_mirrors_its_constants() {
        assert_eq!(DEADLINE, std::time::Duration::from_secs(30));
        assert!((RATIO - 1.5).abs() < f64::EPSILON);
        let [deadline, ratio] = TEST_POLICIES else {
            panic!("two entries");
        };
        assert_eq!(deadline.default.to_string(), "30s");
        assert_eq!(deadline.override_option, Some("--deadline"));
        assert!(matches!(ratio.default, Value::Ratio(_)));
        assert_eq!(ratio.override_option, None);
    }
}
