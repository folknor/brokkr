//! The renderer's account of one snapshot render: the receipt the sluggrs
//! snapshot example writes beside its PNG, read and checked against the
//! request brokkr made.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::output;

use super::inputs::SnapshotFonts;

/// A receipt is a few hundred bytes per font. Anything this large is not one.
const MAX_RECEIPT_BYTES: u64 = 1 << 20;

/// The renderer writes the receipt at its `--output` path plus this suffix.
pub(super) fn receipt_path(output_png: &Path) -> PathBuf {
    let mut path = output_png.as_os_str().to_owned();
    path.push(".receipt.json");
    PathBuf::from(path)
}

#[derive(Debug, serde::Deserialize)]
pub(super) struct Receipt {
    version: u32,
    digest_algorithm: String,
    id: String,
    width: u32,
    height: u32,
    renderer: Option<ReceiptAdapter>,
    pub(super) fonts: Vec<ReceiptFont>,
}

#[derive(Debug, serde::Deserialize)]
struct ReceiptAdapter {
    adapter: String,
    backend: String,
}

#[derive(Debug, serde::Deserialize)]
pub(super) struct ReceiptFont {
    path: String,
    optional: bool,
    pub(super) status: FontStatus,
    /// 64 lowercase hex SHA-256 of the bytes handed to fontdb, or `None`
    /// when the renderer could not read the file.
    pub(super) digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum FontStatus {
    Loaded,
    Skipped,
    Error,
}

/// What a receipt must agree with: the request and the stdout record.
pub(super) struct Expected<'a> {
    pub(super) id: &'a str,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) adapter: &'a str,
    pub(super) backend: &'a str,
    pub(super) fonts: &'a SnapshotFonts,
}

/// Read the receipt, `Ok(None)` when it does not exist. Only a regular file
/// is opened for I/O, and its size is bounded before it is buffered.
pub(super) fn read(path: &Path) -> Result<Option<Receipt>, DevError> {
    let (file, metadata) = match open_regular(path, LeafSymlinks::Reject) {
        Ok(Some(opened)) => opened,
        Ok(None) => {
            return Err(DevError::Verify(format!(
                "expected a regular receipt file at {}",
                output::path(path)
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let too_large = || {
        DevError::Verify(format!(
            "receipt {} exceeds {MAX_RECEIPT_BYTES} bytes",
            output::path(path)
        ))
    };
    if metadata.len() > MAX_RECEIPT_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(too_large());
    }
    parse(&bytes)
        .map(Some)
        .map_err(|error| DevError::Verify(format!("receipt {}: {error}", output::path(path))))
}

fn parse(bytes: &[u8]) -> Result<Receipt, String> {
    serde_json::from_slice(bytes).map_err(|error| format!("invalid receipt JSON: {error}"))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl Receipt {
    /// Check the receipt describes the render brokkr asked for: version 1
    /// SHA-256, the same id and size, the renderer stdout named, and one
    /// entry per font argument in argument order, required first. A required
    /// font must have loaded; a loaded font must carry a digest.
    pub(super) fn validate(&self, expected: &Expected<'_>) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("unsupported receipt version {}", self.version));
        }
        if self.digest_algorithm != "sha256" {
            return Err(format!(
                "unsupported digest algorithm '{}'",
                self.digest_algorithm
            ));
        }
        if self.id != expected.id {
            return Err(format!("receipt is for snapshot '{}'", self.id));
        }
        if (self.width, self.height) != (expected.width, expected.height) {
            return Err(format!("receipt is for {}x{}", self.width, self.height));
        }
        let Some(renderer) = &self.renderer else {
            return Err("receipt names no renderer".into());
        };
        if renderer.adapter != expected.adapter || renderer.backend != expected.backend {
            return Err("receipt renderer differs from the stdout metadata".into());
        }
        let arguments: Vec<(&Path, bool)> = expected
            .fonts
            .required
            .iter()
            .map(|path| (path.as_path(), false))
            .chain(
                expected
                    .fonts
                    .optional
                    .iter()
                    .map(|path| (path.as_path(), true)),
            )
            .collect();
        if arguments.len() != self.fonts.len() {
            return Err(format!(
                "receipt lists {} fonts, {} were passed",
                self.fonts.len(),
                arguments.len()
            ));
        }
        for (font, (path, optional)) in self.fonts.iter().zip(arguments) {
            // A path that is not UTF-8 cannot be named in the receipt.
            // Fail closed for non-UTF-8 paths. Lossy text could attest a different font.
            if path.to_str() != Some(font.path.as_str()) || font.optional != optional {
                return Err(format!("receipt font '{}' is out of order", font.path));
            }
            if font
                .digest
                .as_deref()
                .is_some_and(|digest| !is_sha256(digest))
            {
                return Err(format!(
                    "receipt font '{}' has a malformed digest",
                    font.path
                ));
            }
            match font.status {
                FontStatus::Loaded if font.digest.is_none() => {
                    return Err(format!(
                        "receipt font '{}' loaded without a digest",
                        font.path
                    ));
                }
                FontStatus::Loaded => {}
                FontStatus::Skipped if optional => {}
                FontStatus::Skipped | FontStatus::Error => {
                    return Err(format!("receipt font '{}' did not load", font.path));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn fonts() -> SnapshotFonts {
        SnapshotFonts {
            required: vec![PathBuf::from("/f/a.ttf")],
            optional: vec![PathBuf::from("/f/b.ttf")],
        }
    }

    fn receipt(optional: &str) -> String {
        format!(
            r#"{{"version":1,"digest_algorithm":"sha256","id":"s","width":4,"height":3,
            "renderer":{{"adapter":"GPU","backend":"Vulkan","vendor":1,"device":2,"driver":"d","driver_info":"i"}},
            "available_adapters":[],
            "fonts":[{{"path":"/f/a.ttf","optional":false,"status":"loaded","digest":"{DIGEST}","error":null}},
            {optional}]}}"#
        )
    }

    fn check(json: &str) -> Result<(), String> {
        let fonts = fonts();
        parse(json.as_bytes())?.validate(&Expected {
            id: "s",
            width: 4,
            height: 3,
            adapter: "GPU",
            backend: "Vulkan",
            fonts: &fonts,
        })
    }

    #[test]
    fn a_receipt_must_match_the_request_in_order() {
        let skipped = r#"{"path":"/f/b.ttf","optional":true,"status":"skipped","digest":null,"error":"gone"}"#;
        check(&receipt(skipped)).unwrap();
        let loaded = format!(
            r#"{{"path":"/f/b.ttf","optional":true,"status":"loaded","digest":"{DIGEST}","error":null}}"#
        );
        check(&receipt(&loaded)).unwrap();

        let swapped =
            r#"{"path":"/f/c.ttf","optional":true,"status":"skipped","digest":null,"error":null}"#;
        assert!(check(&receipt(swapped)).is_err());
        let no_digest =
            r#"{"path":"/f/b.ttf","optional":true,"status":"loaded","digest":null,"error":null}"#;
        assert!(check(&receipt(no_digest)).is_err());
        let upper = loaded.replace("e3b0", "E3B0");
        assert!(check(&receipt(&upper)).is_err());
        assert!(check(&receipt(skipped).replace("\"s\"", "\"t\"")).is_err());
        assert!(check(&receipt(skipped).replace("Vulkan", "Gl")).is_err());
        assert!(check(&receipt(skipped).replace("\"version\":1", "\"version\":2")).is_err());
        let truncated = receipt(skipped).replace(&format!(",\n            {skipped}"), "");
        assert!(check(&truncated).is_err());
    }

    #[test]
    fn a_failed_required_font_or_missing_renderer_is_refused() {
        let skipped =
            r#"{"path":"/f/b.ttf","optional":true,"status":"skipped","digest":null,"error":null}"#;
        let failed = receipt(skipped).replace(
            &format!(r#""status":"loaded","digest":"{DIGEST}""#),
            r#""status":"error","digest":null"#,
        );
        assert!(check(&failed).is_err());
        let no_renderer = r#"{"version":1,"digest_algorithm":"sha256","id":"s","width":4,"height":3,"renderer":null,"available_adapters":[],"fonts":[]}"#;
        assert!(check(no_renderer).is_err());
    }
}
