//! Whether a test binary's owning manifest lets cargo generate a libtest
//! harness for it.
//!
//! `harness = false` targets are identified from the owning package's
//! manifest - cargo's metadata and artifact records carry no harness flag. Such
//! a target's binary is arbitrary code with no libtest listing to read.
//! `harness = true` is not proof of libtest, though: a `custom_test_frameworks`
//! runner keeps it, so a target that is merely *eligible* still has to produce
//! a valid listing.
//!
//! The classification sits beside `TestBinary` because both `check`'s
//! preparation and `brokkr test`'s focused run ask it, each with its own policy:
//! the focused run excludes an ineligible harness and propagates a manifest
//! error, preparation records either as an unlisted binary it never launched.
//! It reads each manifest from disk once per batch, which is why it is not in
//! `artifacts`, whose decoding is in memory.

use std::collections::HashMap;
use std::path::PathBuf;

use super::TestBinary;
use crate::error::DevError;

/// What one package manifest says about harness generation, per target.
#[derive(Debug, Default)]
pub(super) struct ManifestHarness {
    /// `[lib] harness = false`.
    lib_disabled: bool,
    /// `(kind, name)` of every `[[bin]]`/`[[test]]`/`[[bench]]`/`[[example]]`
    /// declaring `harness = false`.
    disabled: Vec<(String, String)>,
}

impl ManifestHarness {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let doc: toml::Table = text.parse().map_err(|e| format!("{e}"))?;
        let off = |t: &toml::Value| t.get("harness").and_then(toml::Value::as_bool) == Some(false);
        let package_name = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut out = Self {
            lib_disabled: doc.get("lib").is_some_and(off),
            disabled: Vec::new(),
        };
        for kind in ["bin", "test", "bench", "example"] {
            let Some(entries) = doc.get(kind).and_then(toml::Value::as_array) else {
                continue;
            };
            for entry in entries.iter().filter(|e| off(e)) {
                // A `[[bin]]` may omit its name; cargo then names it for the
                // package.
                let name = entry
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .map_or_else(|| package_name.clone(), str::to_owned);
                out.disabled.push((kind.to_owned(), name));
            }
        }
        Ok(out)
    }

    fn excludes(&self, binary: &TestBinary) -> bool {
        self.disabled(binary.selector_kind(), &binary.target)
    }

    pub(super) fn disabled(&self, kind: &str, name: &str) -> bool {
        match kind {
            "lib" => self.lib_disabled,
            kind => self.disabled.iter().any(|(k, n)| k == kind && n == name),
        }
    }
}

/// The harnesses libtest discovery may list, and the ones it excludes.
pub(crate) struct Eligibility<'a> {
    pub(crate) eligible: Vec<&'a TestBinary>,
    pub(crate) excluded: Vec<&'a TestBinary>,
}

/// Split `binaries` by the `harness` flag their owning manifests declare.
pub(crate) fn eligibility(binaries: &[TestBinary]) -> Result<Eligibility<'_>, DevError> {
    let mut manifests: HashMap<PathBuf, ManifestHarness> = HashMap::new();
    let mut out = Eligibility {
        eligible: Vec::new(),
        excluded: Vec::new(),
    };
    for b in binaries {
        let path = b.manifest_dir.join("Cargo.toml");
        if !manifests.contains_key(&path) {
            // Read by name like cargo itself reads it: cargo has already
            // loaded this manifest for the same run, so a FIFO or oversized
            // one never reaches here.
            let text = std::fs::read_to_string(&path).map_err(|e| {
                DevError::Config(format!(
                    "cannot read {} to tell whether `{}` is a libtest harness: {e}",
                    crate::output::path(&path),
                    b.label()
                ))
            })?;
            let parsed = ManifestHarness::parse(&text).map_err(|e| {
                DevError::Config(format!("cannot parse {}: {e}", crate::output::path(&path)))
            })?;
            manifests.insert(path.clone(), parsed);
        }
        if manifests.get(&path).is_some_and(|m| m.excludes(b)) {
            out.excluded.push(b);
        } else {
            out.eligible.push(b);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn binary(kind: &str, target: &str) -> TestBinary {
        crate::check_cmd::test_binary_for_tests("pkg", kind, target)
    }

    #[test]
    fn harness_false_targets_are_read_from_the_manifest() {
        let m = ManifestHarness::parse(
            r#"
[package]
name = "pkg"

[lib]
harness = false

[[test]]
name = "ui"
harness = false

[[test]]
name = "integration"

[[bin]]
harness = false
"#,
        )
        .unwrap();
        assert!(m.excludes(&binary("rlib", "pkg")), "[lib] harness = false");
        assert!(m.excludes(&binary("test", "ui")));
        assert!(
            !m.excludes(&binary("test", "integration")),
            "harness defaults to true"
        );
        assert!(
            m.excludes(&binary("bin", "pkg")),
            "an unnamed [[bin]] is named for the package"
        );
        // A same-named target of another kind is a different target.
        assert!(!m.excludes(&binary("example", "ui")));
    }
}
