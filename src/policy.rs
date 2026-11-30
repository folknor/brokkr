//! Typed policy declarations shared by enforcement and the operator index.

use std::fmt;
use std::io::{self, Write};

pub(crate) struct Policy {
    pub(crate) owner: &'static str,
    pub(crate) purpose: &'static str,
    pub(crate) default: Value,
    pub(crate) override_option: Option<&'static str>,
}

pub(crate) enum Value {
    Seconds(u64),
    Milliseconds(u64),
    Bytes(usize),
}

impl fmt::Display for Value {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Seconds(secs) => write!(out, "{secs}s"),
            Self::Milliseconds(ms) => write!(out, "{ms} ms"),
            Self::Bytes(bytes) => write!(out, "{bytes} bytes"),
        }
    }
}

/// Declare enforcement constants and their metadata from the same defaults.
macro_rules! declare {
    ($catalog:ident in $owner:literal { $(
        $vis:vis const $name:ident: $unit:ident = $default:expr;
        $purpose:literal $(=> $override_option:literal)?;
    )+ }) => {
        $(
            #[doc = $purpose]
            $vis const $name: $crate::policy::declare!(@type $unit) =
                $crate::policy::declare!(@convert $unit $default);
        )+

        pub(crate) const $catalog: &[$crate::policy::Policy] = &[
            $(
                $crate::policy::Policy {
                    owner: $owner,
                    purpose: $purpose,
                    default: $crate::policy::Value::$unit($default),
                    override_option: $crate::policy::declare!(@override $($override_option)?),
                },
            )+
        ];
    };
    (@type Seconds) => { std::time::Duration };
    (@type Milliseconds) => { std::time::Duration };
    (@type Bytes) => { usize };
    (@convert Seconds $value:expr) => { std::time::Duration::from_secs($value) };
    (@convert Milliseconds $value:expr) => { std::time::Duration::from_millis($value) };
    (@convert Bytes $value:expr) => { $value };
    (@override $option:literal) => { Some($option) };
    (@override) => { None };
}

pub(crate) use declare;

/// This table also supplies the generated part of the developer index.
pub(crate) fn write_index(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "| Policy | Default | Override | Owner |")?;
    writeln!(out, "| --- | --- | --- | --- |")?;
    for policy in [
        crate::test_runner::ceilings::CEILING_POLICIES,
        crate::check_cmd::WATCHDOG_POLICIES,
        crate::test_runner::LISTING_POLICIES,
        crate::check_cmd::BUILD_VERIFIER_POLICIES,
        crate::cargo_env::EVALUATION_POLICIES,
    ]
    .into_iter()
    .flatten()
    {
        let Policy { owner, purpose, default, override_option } = policy;
        write!(out, "| {purpose} | {default} | ")?;
        if let Some(option) = override_option {
            write!(out, "`{option}`")?;
        } else {
            write!(out, "Fixed")?;
        }
        writeln!(out, " | `{owner}` |")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn reference_index_matches_catalogues() {
        let reference = include_str!("../reference/check-internals.md");
        let (_, generated) = reference
            .split_once("<!-- BEGIN GENERATED POLICY INDEX -->\n")
            .expect("generated index start");
        let (table, _) = generated
            .split_once("<!-- END GENERATED POLICY INDEX -->")
            .expect("generated index end");
        let mut rendered = Vec::new();
        super::write_index(&mut rendered).expect("render policy index");
        assert_eq!(
            table,
            std::str::from_utf8(&rendered).expect("UTF-8 policy index"),
            "refresh the generated table with brokkr env --policies"
        );
    }
}
