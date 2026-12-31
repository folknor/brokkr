//! `requires` and `without` on a sweep: features that must, or must not, be on
//! in what it builds. `features` is what a sweep asks for, and these are what
//! has to come of it. `crate::check_cmd` judges them against the build plan.

use serde::{Deserialize, Deserializer, de};

use crate::deps::DependencyKind;

/// One entry: `"PACKAGE/FEATURE"`, or a table that also names the kinds of
/// dependency it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureClaim {
    pub package: String,
    pub feature: String,
    /// What the claim is about: the production build unless the entry names
    /// others. Never empty.
    pub kinds: Vec<DependencyKind>,
}

impl std::fmt::Display for FeatureClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.package, self.feature)
    }
}

impl<'de> Deserialize<'de> for FeatureClaim {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "\"PACKAGE/FEATURE\", or a table with `feature` and `kinds`"
        )]
        enum Spelling {
            Plain(String),
            Table(Table),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            feature: String,
            kinds: Vec<String>,
        }

        let (name, kinds) = match Spelling::deserialize(deserializer)? {
            Spelling::Plain(name) => (name, Vec::new()),
            Spelling::Table(table) if table.kinds.is_empty() => {
                return Err(de::Error::custom(format!(
                    "`kinds` of `{}` is empty; name \"normal\", \"dev\" or \"build\", or leave the \
                     key out for the production build",
                    table.feature
                )));
            }
            Spelling::Table(table) => (table.feature, table.kinds),
        };
        let Some((package, feature)) = name
            .split_once('/')
            .filter(|(package, feature)| !package.is_empty() && !feature.is_empty())
            .filter(|(package, feature)| !package.contains(':') && !feature.contains('/'))
        else {
            return Err(de::Error::custom(format!(
                "`{name}` is not PACKAGE/FEATURE; a feature here always names its package"
            )));
        };
        let mut kinds = kinds
            .iter()
            .map(|kind| {
                DependencyKind::parse_config(kind).ok_or_else(|| {
                    de::Error::custom(format!(
                        "unknown kind {kind:?} of `{name}`; expected \"normal\", \"dev\" or \"build\""
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if kinds.is_empty() {
            kinds.push(DependencyKind::Normal);
        }
        Ok(Self {
            package: package.to_owned(),
            feature: feature.to_owned(),
            kinds,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::unwrap_in_result)]
    use super::*;

    fn claims(list: &str) -> Result<Vec<FeatureClaim>, String> {
        let table: toml::Table = toml::from_str(&format!("list = {list}")).unwrap();
        table["list"]
            .clone()
            .try_into()
            .map_err(|error: toml::de::Error| error.to_string())
    }

    #[test]
    fn a_claim_is_about_production_unless_it_says_otherwise() {
        let parsed =
            claims("[\"serde/rc\", { feature = \"syn/full\", kinds = [\"build\", \"dev\"] }]")
                .unwrap();
        assert_eq!(parsed[0].kinds, [DependencyKind::Normal]);
        assert_eq!(parsed[0].to_string(), "serde/rc");
        assert_eq!(
            parsed[1].kinds,
            [DependencyKind::Build, DependencyKind::Dev]
        );
        for (list, why) in [
            ("[\"rc\"]", "PACKAGE/FEATURE"),
            ("[\"dep:serde/rc\"]", "PACKAGE/FEATURE"),
            ("[{ feature = \"a/b\", kinds = [] }]", "empty"),
            (
                "[{ feature = \"a/b\", kinds = [\"prod\"] }]",
                "unknown kind",
            ),
        ] {
            let error = claims(list).unwrap_err();
            assert!(error.contains(why), "{list}: {error}");
        }
    }
}
