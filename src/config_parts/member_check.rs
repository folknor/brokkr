//! `[member_check]`: the per-member isolated production compile, and the
//! table `[bin] install` implies when none is written.

use serde::Deserialize;

use super::check::Cadence;
use super::programs::BinConfig;
use crate::error::DevError;

/// `[member_check]`: compile every workspace member's production targets
/// under that member's own package-mode resolve - the `cargo install`
/// boundary - one cargo invocation per member. See
/// `docs/commands/check.test-lanes.md`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberCheckConfig {
    #[serde(default = "Cadence::always")]
    pub when: Cadence,
    /// Which production targets each member compiles. Non-empty; dev
    /// targets are deliberately unspellable (their dev-dependencies donate
    /// features to the production graph, which is the masking this phase
    /// exists to remove).
    #[serde(default = "MemberTarget::production")]
    pub targets: Vec<MemberTarget>,
    #[serde(default)]
    pub profile: MemberProfile,
    /// Members left out, each with the reason. A name that is not a
    /// workspace member fails the phase.
    #[serde(default)]
    pub skip: Vec<MemberSkip>,
    /// Not a key: set when the config is implied by `[bin] install` (no
    /// `[member_check]` table), restricting the members to the install
    /// packages - the `[bin]` contract the phase inherited.
    #[serde(skip)]
    pub only: Option<InstallMembers>,
}

/// The install packages an implied member check is restricted to.
#[derive(Debug, Clone)]
pub enum InstallMembers {
    /// `[bin] install` alone: its names as authored, each only required to
    /// be a workspace member, as the phase always read them.
    Names(Vec<String>),
    /// `install_paths` or `install_except` in use: the selection `brokkr
    /// install` resolves, resolved against the phase's own metadata.
    Selection(Box<BinConfig>),
}

impl Default for MemberCheckConfig {
    fn default() -> Self {
        Self {
            when: Cadence::always(),
            targets: MemberTarget::production(),
            profile: MemberProfile::default(),
            skip: Vec::new(),
            only: None,
        }
    }
}

impl MemberCheckConfig {
    /// What `[bin] install_feature_check` means to `brokkr check`: the install
    /// packages' bins, at the profile `brokkr install` builds, at its cadence.
    ///
    /// The member check runs under dev or release only. An install under a
    /// custom profile checks under release: the phase verifies each member's
    /// feature resolve, which no profile setting changes, though code gated
    /// on `debug_assertions` is then checked as release compiles it. Read
    /// without the profile-over-debug warning, which `install` itself prints.
    pub fn implied_by_install(bin: &BinConfig) -> Self {
        let dev = match bin.install_profile.as_ref().or(bin.profile.as_ref()) {
            Some(profile) => profile.is_dev(),
            None => bin.debug.unwrap_or(false),
        };
        Self {
            when: bin.install_feature_check.unwrap_or_default(),
            targets: vec![MemberTarget::Bins],
            profile: if dev {
                MemberProfile::Dev
            } else {
                MemberProfile::Release
            },
            skip: Vec::new(),
            only: Some(if bin.install_needs_resolution() {
                InstallMembers::Selection(Box::new(bin.clone()))
            } else {
                InstallMembers::Names(bin.install.clone())
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberTarget {
    Lib,
    Bins,
}

impl MemberTarget {
    fn production() -> Vec<Self> {
        vec![Self::Lib, Self::Bins]
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberProfile {
    #[default]
    Dev,
    Release,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberSkip {
    pub package: String,
    pub reason: String,
}

/// Parse the optional `[member_check]` table.
///
/// Without one, every member is checked on every check, in a project whose
/// sweeps are `configured`. `[bin] install_feature_check` asks for the install
/// packages alone instead ([`MemberCheckConfig::implied_by_install`]), so it is
/// a conflict beside a table - two cadences for one phase.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
    bin: Option<&BinConfig>,
    configured: bool,
) -> Result<Option<MemberCheckConfig>, DevError> {
    let Some(value) = table.get("member_check") else {
        return Ok(bin
            .filter(|b| b.selects_install() && b.install_feature_check.is_some())
            .map(MemberCheckConfig::implied_by_install)
            .or_else(|| configured.then(MemberCheckConfig::default)));
    };
    if bin.is_some_and(|b| b.install_feature_check.is_some()) {
        return Err(DevError::Config(
            "[bin] install_feature_check and [member_check] both set when the \
             member check runs - [member_check] supersedes the install gate, so \
             use its `when` and drop install_feature_check."
                .into(),
        ));
    }
    let cfg: MemberCheckConfig = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| DevError::Config(format!("[member_check]: {e}")))?;
    if cfg.targets.is_empty() {
        return Err(DevError::Config(
            "[member_check] targets is empty - name \"lib\", \"bins\" or both.".into(),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for t in &cfg.targets {
        if !seen.insert(*t) {
            return Err(DevError::Config(format!(
                "[member_check] targets lists {t:?} twice."
            )));
        }
    }
    let mut skipped = std::collections::BTreeSet::new();
    for s in &cfg.skip {
        if s.package.trim().is_empty() {
            return Err(DevError::Config(
                "[member_check] skip has a blank package.".into(),
            ));
        }
        if s.reason.trim().is_empty() {
            return Err(DevError::Config(format!(
                "[member_check] skip {}: the reason is blank - say why the member is left out.",
                s.package
            )));
        }
        if !skipped.insert(s.package.as_str()) {
            return Err(DevError::Config(format!(
                "[member_check] skip names {} twice.",
                s.package
            )));
        }
    }
    Ok(Some(cfg))
}
