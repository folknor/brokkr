//! Policy declarations shared by the CLI and standalone binaries.

use std::fmt;

pub(crate) struct Policy {
    pub(crate) owner: &'static str,
    pub(crate) purpose: &'static str,
    pub(crate) default: Value<'static>,
    pub(crate) override_option: Option<&'static str>,
}

#[derive(serde::Deserialize)]
#[serde(tag = "unit", content = "default")]
pub(crate) enum Value<'a> {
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
macro_rules! declare {
    ($catalog:ident in $owner:literal { $(
        $(#[$attr:meta])* $vis:vis const $name:ident: $unit:ident $(($ty:ty))? = $default:expr;
        $purpose:literal $(=> $override_option:literal)?;
    )+ }) => {
        $(
            $(#[$attr])*
            #[doc = $purpose]
            $vis const $name: $crate::policy::declare!(@type $unit $($ty)?) =
                $crate::policy::declare!(@convert $unit ($default) $($ty)?);
        )+

        pub(crate) const $catalog: &[$crate::policy::Policy] = &[
            $(
                $crate::policy::Policy {
                    owner: $owner,
                    purpose: $purpose,
                    default: $crate::policy::declare!(@value $unit $name ($default) $($ty)?),
                    override_option: $crate::policy::declare!(@override $($override_option)?),
                },
            )+
        ];
    };
    (@type Seconds) => { std::time::Duration };
    (@type Milliseconds) => { std::time::Duration };
    (@type Unbounded) => { std::time::Duration };
    (@type Bytes) => { usize };
    (@type $unit:ident $ty:ty) => { $ty };
    (@convert Seconds ($value:expr)) => { std::time::Duration::from_secs($value) };
    (@convert Milliseconds ($value:expr)) => { std::time::Duration::from_millis($value) };
    (@convert $unit:ident ($value:expr) $($ty:ty)?) => { $value };
    (@value Seconds $name:ident ($value:expr)) => { $crate::policy::Value::Seconds($value) };
    (@value Milliseconds $name:ident ($value:expr)) => { $crate::policy::Value::Milliseconds($value) };
    (@value Unbounded $name:ident ($value:expr)) => { $crate::policy::Value::Unbounded };
    (@value Ratio $name:ident ($value:expr) $ty:ty) => { $crate::policy::Value::Ratio($name) };
    (@value Text $name:ident ($value:expr) $ty:ty) => { $crate::policy::Value::Text($name) };
    (@value $unit:ident $name:ident ($value:expr) $($ty:ty)?) => { $crate::policy::Value::$unit($name as u64) };
    (@override $option:literal) => { Some($option) };
    (@override) => { None };
}

pub(crate) use declare;
