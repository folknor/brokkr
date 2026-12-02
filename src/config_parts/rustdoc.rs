//! `[rustdoc]`: the opt-in for `brokkr check`'s rustdoc phase.

use serde::Deserialize;

use crate::error::DevError;

/// `[rustdoc]` section: opt into the `rustdoc` phase of `brokkr check`, which
/// runs `cargo doc --no-deps --message-format=json` per build shape and fails on
/// any diagnostic, rendered like clippy's. Rustdoc is the one compiler pass
/// clippy and the tests never run, so without it a project's rustdoc lints are
/// declared and never evaluated. An empty table is the whole opt-in.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RustdocConfig {
    /// Pass `--document-private-items`, so private items get pages and links to
    /// them resolve. It does not silence `rustdoc::private_intra_doc_links`,
    /// which fires either way; allow that lint in `Cargo.toml` instead. Off by
    /// default.
    #[serde(default)]
    pub document_private_items: bool,
}

/// Parse the optional `[rustdoc]` section. Absent -> `None`.
pub(super) fn parse(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<RustdocConfig>, DevError> {
    let Some(value) = table.get("rustdoc") else {
        return Ok(None);
    };
    value
        .clone()
        .try_into()
        .map(Some)
        .map_err(|e: toml::de::Error| DevError::Config(format!("[rustdoc]: {e}")))
}
