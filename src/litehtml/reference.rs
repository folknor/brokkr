//! A fixture's published Chrome reference: `chrome.png`, `chrome.json` and the
//! `chrome.meta.json` sidecar in `fixtures/<id>/`.
//!
//! Capture fills, validates and hashes private staging files through their
//! descriptors. Under the command lock, publication removes the old marker
//! before replacing either artifact and commits the new marker last. The fixed
//! filenames require separate renames, so an interrupted publication fails
//! closed if it stops after marker removal. Unlocked readers can see that
//! interval as an unusable reference.
//!
//! The marker records the capture viewport, a brokkr-assigned id and the
//! artifact digests. Approvals compare ids and check that the current files
//! still match their digests. Legacy markers can lack digests or an id.

use crate::output::ConsoleSession;
use std::fs::{File, Metadata};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use crate::atomic_write::{Leaf, Staged};
use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular, read_regular};
use crate::visual::compare::{MAX_ENCODED_PNG_BYTES, decode_png_reader};

use super::compare::MAX_LAYOUT_BYTES;

const PNG: &str = "chrome.png";
const JSON: &str = "chrome.json";
const META: &str = "chrome.meta.json";
const PNG_DIGEST: &str = "png_xxh128";
const JSON_DIGEST: &str = "json_xxh128";
/// The sidecar holds a few generated fields; this bounds what a read buffers.
const MAX_META_BYTES: u64 = 1 << 20;

/// The three files of one reference generation in `dir`.
pub(crate) struct ReferenceFiles {
    pub(crate) png: PathBuf,
    pub(crate) json: PathBuf,
    pub(crate) meta: PathBuf,
}

impl ReferenceFiles {
    pub(crate) fn in_dir(dir: &Path) -> Self {
        Self {
            png: dir.join(PNG),
            json: dir.join(JSON),
            meta: dir.join(META),
        }
    }
}

/// What [`inspect`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Inspection {
    /// Complete, at the requested width, identified.
    Usable { reference_id: String },
    /// Complete and at the requested width, but its sidecar predates
    /// reference ids. [`adopt`] gives it one.
    Unidentified,
    /// Not a reference at the requested width; the reason says why.
    Unusable(String),
}

/// Check the reference at `width`. Missing files, invalid metadata and
/// artifact mismatches are unusable. Legacy artifacts are decoded and parsed
/// to establish whether they can be scored.
pub(crate) fn inspect(dir: &Path, width: u32) -> Result<Inspection, DevError> {
    let files = ReferenceFiles::in_dir(dir);
    let meta = match read_meta(&files.meta)? {
        Ok(meta) => meta,
        Err(reason) => return Ok(Inspection::Unusable(reason)),
    };
    let inspection = judge_meta(&meta, width);
    if matches!(&inspection, Inspection::Unusable(_)) {
        return Ok(inspection);
    }
    if let Err(reason) = check_artifacts(&files, &meta)? {
        return Ok(Inspection::Unusable(reason));
    }
    Ok(inspection)
}

/// Give an unidentified published reference an id, rewriting its sidecar
/// atomically, and return the id. Only for a reference [`inspect`] found
/// [`Inspection::Unidentified`] at `width`.
pub(crate) fn adopt(console: &ConsoleSession, dir: &Path, width: u32) -> Result<String, DevError> {
    let files = ReferenceFiles::in_dir(dir);
    let mut meta = match read_meta(&files.meta)? {
        Ok(meta) => meta,
        Err(reason) => return Err(DevError::Verify(reason)),
    };
    if judge_meta(&meta, width) != Inspection::Unidentified {
        return Err(DevError::Internal(format!(
            "{} is not an unidentified reference at {width}px",
            crate::output::path(&files.meta)
        )));
    }
    let id = crate::db::generate_uuid()?;
    stamp_artifacts(&mut meta, &files.png, &files.json)?;
    stamp_id(&mut meta, &id);
    write_meta(console, &files.meta, &meta)?;
    Ok(id)
}

/// Publish the capture staged in `staging` as the reference in `dir`, after
/// checking it is complete and taken at `width`, and return its new id.
///
/// Nothing published is touched until the staged capture has passed and been
/// given its id. Then the published sidecar goes first, and a failure to
/// remove it stops before either artifact is replaced; the artifacts follow,
/// and the sidecar last.
pub(crate) fn publish(
    console: &ConsoleSession,
    staging: &Path,
    dir: &Path,
    width: u32,
) -> Result<String, DevError> {
    let staged = ReferenceFiles::in_dir(staging);
    let mut meta = read_meta(&staged.meta)?.map_err(DevError::Verify)?;
    match judge_meta(&meta, width) {
        Inspection::Unidentified => {}
        Inspection::Usable { .. } => {
            return Err(DevError::Verify(
                "capture wrote a reference_id; brokkr assigns it".into(),
            ));
        }
        Inspection::Unusable(reason) => return Err(DevError::Verify(reason)),
    }

    let published = ReferenceFiles::in_dir(dir);
    for path in [&published.png, &published.json, &published.meta] {
        match std::fs::symlink_metadata(path) {
            Ok(info) if info.is_file() => {}
            Ok(_) => {
                return Err(DevError::Verify(format!(
                    "cannot replace {}: expected a regular file",
                    crate::output::path(path)
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }

    // Copy before retiring the marker. Each partial file is beside its
    // destination, so the capture cache can live on another filesystem.
    let mut png = Staged::stable(console, &published.png, Leaf::Replace)?;
    let mut json = png.stable_sibling(JSON.as_ref())?;
    let mut marker = png.stable_sibling(META.as_ref())?;
    copy_artifact(&staged.png, png.file(), MAX_ENCODED_PNG_BYTES)?;
    copy_artifact(&staged.json, json.file(), MAX_LAYOUT_BYTES)?;
    let id = crate::db::generate_uuid()?;
    stamp_id(&mut meta, &id);
    stamp_open_artifacts(
        &mut meta,
        (png.file(), &published.png),
        (json.file(), &published.json),
    )?;
    marker.file().write_all(&meta_bytes(&meta)?)?;

    // Digests let readers reject a partial replacement under an old marker.
    // Retire the marker before either rename so legacy markers without digests
    // cannot validate a partial replacement left on disk. Generation directories
    // would require a migration to remove this already fail-closed window.
    marker.retire_target().map_err(|e| {
        DevError::Verify(format!(
            "cannot retire the published {}: {e}. The old reference is left as it was",
            crate::output::path(&published.meta)
        ))
    })?;
    png.commit()?;
    json.commit()?;
    marker.commit()?;
    Ok(id)
}

fn copy_artifact(source: &Path, destination: &mut File, limit: u64) -> Result<(), DevError> {
    let (input, info) = open_artifact(source)?;
    check_artifact_size(source, info.len(), limit)?;
    let len = io::copy(&mut input.take(limit + 1), destination)?;
    check_artifact_size(source, len, limit)
}

fn check_artifacts(
    files: &ReferenceFiles,
    meta: &serde_json::Map<String, serde_json::Value>,
) -> Result<Result<(), String>, DevError> {
    let check = |name, path: &Path, key: &str, limit| {
        let (file, info) = match open_regular(path, LeafSymlinks::Follow) {
            Ok(Some(opened)) => opened,
            Ok(None) => return Ok(Err(format!("{name} is not a regular file"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Err(format!("{name} is missing")));
            }
            Err(e) => return Err(DevError::from(e)),
        };
        if let Err(error) = check_artifact_size(path, info.len(), limit) {
            return Ok(Err(error.to_string()));
        }
        if let Some(expected) = meta.get(key) {
            let digest = artifact_digest(&file, path, limit)?;
            if expected.as_str() != Some(digest.as_str()) {
                return Ok(Err(format!("{name} does not match {META}")));
            }
        }
        Ok(Ok((file, info)))
    };
    let (png, _) = match check(PNG, &files.png, PNG_DIGEST, MAX_ENCODED_PNG_BYTES)? {
        Ok(opened) => opened,
        Err(reason) => return Ok(Err(reason)),
    };
    let json = match check(JSON, &files.json, JSON_DIGEST, MAX_LAYOUT_BYTES)? {
        Ok(opened) => opened,
        Err(reason) => return Ok(Err(reason)),
    };
    match (
        meta.contains_key(PNG_DIGEST),
        meta.contains_key(JSON_DIGEST),
    ) {
        (true, true) => Ok(Ok(())),
        // Validate legacy contents on the same descriptors as the size checks.
        (false, false) => {
            let (layout, info) = json;
            let validated = decode_png_reader(png, &files.png).and_then(|_| {
                super::compare::validate_reference_layout(&layout, info.len(), &files.json)
            });
            Ok(validated.map_err(|error| error.to_string()))
        }
        _ => Ok(Err(format!("{META} has incomplete artifact digests"))),
    }
}

fn stamp_artifacts(
    meta: &mut serde_json::Map<String, serde_json::Value>,
    png: &Path,
    json: &Path,
) -> Result<(), DevError> {
    let (mut image, _) = open_artifact(png)?;
    let (mut layout, _) = open_artifact(json)?;
    stamp_open_artifacts(meta, (&mut image, png), (&mut layout, json))
}

fn stamp_open_artifacts(
    meta: &mut serde_json::Map<String, serde_json::Value>,
    (image, png): (&mut File, &Path),
    (layout, json): (&mut File, &Path),
) -> Result<(), DevError> {
    // Validate and hash through the same open descriptors used for copying.
    image.rewind()?;
    decode_png_reader(&mut *image, png)?;
    image.rewind()?;
    layout.rewind()?;
    super::compare::validate_reference_layout(layout, layout.metadata()?.len(), json)?;
    layout.rewind()?;
    meta.insert(
        PNG_DIGEST.into(),
        artifact_digest(image, png, MAX_ENCODED_PNG_BYTES)?.into(),
    );
    meta.insert(
        JSON_DIGEST.into(),
        artifact_digest(layout, json, MAX_LAYOUT_BYTES)?.into(),
    );
    Ok(())
}

fn check_artifact_size(path: &Path, bytes: u64, limit: u64) -> Result<(), DevError> {
    if bytes > limit {
        return Err(DevError::Verify(format!(
            "{} exceeds the {limit}-byte file limit",
            crate::output::path(path)
        )));
    }
    Ok(())
}

fn open_artifact(path: &Path) -> Result<(File, Metadata), DevError> {
    open_regular(path, LeafSymlinks::Follow)?.ok_or_else(|| {
        DevError::Verify(format!(
            "expected a regular file at {}",
            crate::output::path(path)
        ))
    })
}

fn artifact_digest(file: impl io::Read, path: &Path, limit: u64) -> Result<String, DevError> {
    let mut file = file.take(limit + 1);
    let mut digest = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = [0; 8192];
    loop {
        let len = file.read(&mut buf)?;
        check_artifact_size(path, limit + 1 - file.limit(), limit)?;
        if len == 0 {
            return Ok(format!("{:032x}", digest.digest128()));
        }
        digest.update(&buf[..len]);
    }
}

/// The sidecar as a JSON object, or the reason it is not one. Kept as a
/// generic object so adopting an id leaves the fields capture.js wrote as
/// they were.
fn read_meta(
    path: &Path,
) -> Result<Result<serde_json::Map<String, serde_json::Value>, String>, DevError> {
    let bytes = match read_regular(path, LeafSymlinks::Follow, MAX_META_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(Err(format!("{META} is not a regular file"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Err(format!("{META} is missing")));
        }
        Err(e) if crate::fs_probe::is_over_limit(&e) => {
            return Ok(Err(format!("{META} {e}")));
        }
        Err(e) => return Err(e.into()),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(Err(format!("{META} is not UTF-8")));
    };
    Ok(match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("{META} is not a JSON object")),
        Err(e) => Err(format!("{META} is not valid JSON: {e}")),
    })
}

fn judge_meta(meta: &serde_json::Map<String, serde_json::Value>, width: u32) -> Inspection {
    // Browser and Puppeteer versions and the timestamp are provenance.
    // Recapture changes the reference id; a tool upgrade by itself should
    // leave an existing reference usable.
    let captured = meta
        .get("viewport")
        .and_then(|viewport| viewport.get("width"))
        .and_then(serde_json::Value::as_u64);
    match captured {
        None => return Inspection::Unusable(format!("{META} records no viewport width")),
        Some(captured) if captured != u64::from(width) => {
            return Inspection::Unusable(format!(
                "captured at {captured}px, the fixture renders at {width}px"
            ));
        }
        Some(_) => {}
    }
    match meta.get("reference_id") {
        None => Inspection::Unidentified,
        Some(serde_json::Value::String(id)) if !id.is_empty() => Inspection::Usable {
            reference_id: id.clone(),
        },
        Some(_) => Inspection::Unusable(format!("{META} has a malformed reference_id")),
    }
}

fn stamp_id(meta: &mut serde_json::Map<String, serde_json::Value>, id: &str) {
    meta.insert("reference_id".into(), serde_json::Value::String(id.into()));
}

fn write_meta(
    console: &ConsoleSession,
    path: &Path,
    meta: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), DevError> {
    crate::atomic_write::replace(console, path, &meta_bytes(meta)?)?;
    Ok(())
}

fn meta_bytes(meta: &serde_json::Map<String, serde_json::Value>) -> Result<Vec<u8>, DevError> {
    let mut bytes = serde_json::to_vec_pretty(meta)
        .map_err(|e| DevError::Internal(format!("cannot serialize {META}: {e}")))?;
    bytes.push(b'\n');
    // Both writers serialize here, before the published marker is retired,
    // so brokkr never writes a sidecar its own reader rejects.
    if bytes.len() as u64 > MAX_META_BYTES {
        return Err(DevError::Verify(format!(
            "{META} would be {} bytes, over the {MAX_META_BYTES}-byte limit",
            bytes.len()
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    fn write_reference(dir: &Path, meta: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let mut encoder = png::Encoder::new(std::fs::File::create(dir.join(PNG)).unwrap(), 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0, 0, 0]).unwrap();
        writer.finish().unwrap();
        std::fs::write(
            dir.join(JSON),
            br#"[{"path":"html","x":0,"y":0,"w":1,"h":1}]"#,
        )
        .unwrap();
        std::fs::write(dir.join(META), meta).unwrap();
    }

    const META_800: &str = r#"{"browser":"Chrome","viewport":{"width":800,"height":600}}"#;

    #[test]
    fn a_reference_is_usable_only_complete_at_the_requested_width() {
        let dir = crate::test_scratch::scratch("litehtml_reference", "inspect");
        write_reference(&dir, META_800);
        assert_eq!(inspect(&dir, 800).unwrap(), Inspection::Unidentified);
        match inspect(&dir, 720).unwrap() {
            Inspection::Unusable(reason) => assert!(reason.contains("captured at 800px")),
            other => panic!("{other:?}"),
        }

        std::fs::write(dir.join(META), "{").unwrap();
        assert!(matches!(
            inspect(&dir, 800).unwrap(),
            Inspection::Unusable(_)
        ));
        std::fs::write(dir.join(META), r#"{"viewport":{}}"#).unwrap();
        assert!(matches!(
            inspect(&dir, 800).unwrap(),
            Inspection::Unusable(_)
        ));
        std::fs::write(
            dir.join(META),
            r#"{"viewport":{"width":800},"reference_id":7}"#,
        )
        .unwrap();
        assert!(matches!(
            inspect(&dir, 800).unwrap(),
            Inspection::Unusable(_)
        ));

        std::fs::write(dir.join(META), META_800).unwrap();
        std::fs::remove_file(dir.join(PNG)).unwrap();
        assert_eq!(
            inspect(&dir, 800).unwrap(),
            Inspection::Unusable("chrome.png is missing".into())
        );
    }

    #[test]
    fn adopting_assigns_an_id_and_keeps_the_capture_fields() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("litehtml_reference", "adopt");
        write_reference(&dir, META_800);
        let id = adopt(console, &dir, 800).unwrap();
        assert_eq!(
            inspect(&dir, 800).unwrap(),
            Inspection::Usable {
                reference_id: id.clone()
            }
        );
        let text = std::fs::read_to_string(dir.join(META)).unwrap();
        assert!(text.contains("\"browser\": \"Chrome\""));
        assert!(
            adopt(console, &dir, 800).is_err(),
            "an identified reference is not re-adopted"
        );
    }

    #[test]
    fn publishing_replaces_the_reference_with_a_new_identity() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("litehtml_reference", "publish");
        let dir = root.join("fixture");
        let staging = root.join("staging");
        write_reference(&dir, META_800);
        let old = adopt(console, &dir, 800).unwrap();

        write_reference(&staging, r#"{"viewport":{"width":720,"height":600}}"#);
        let new = publish(console, &staging, &dir, 720).unwrap();
        assert_ne!(old, new);
        assert_eq!(
            inspect(&dir, 720).unwrap(),
            Inspection::Usable { reference_id: new }
        );
        assert_eq!(
            std::fs::read(dir.join(PNG)).unwrap(),
            std::fs::read(staging.join(PNG)).unwrap()
        );
    }

    #[test]
    fn an_incomplete_or_wrong_width_capture_leaves_the_published_reference_alone() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("litehtml_reference", "refuse");
        let dir = root.join("fixture");
        let staging = root.join("staging");
        write_reference(&dir, META_800);
        let old = adopt(console, &dir, 800).unwrap();

        write_reference(&staging, r#"{"viewport":{"width":720}}"#);
        assert!(publish(console, &staging, &dir, 800).is_err());
        std::fs::remove_file(staging.join(JSON)).unwrap();
        assert!(publish(console, &staging, &dir, 720).is_err());
        assert_eq!(
            inspect(&dir, 800).unwrap(),
            Inspection::Usable { reference_id: old }
        );
    }

    #[test]
    fn corrupt_staged_artifacts_leave_the_published_reference_usable() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::scratch("litehtml_reference", "corrupt");
        let dir = root.join("fixture");
        let staging = root.join("staging");
        write_reference(&dir, META_800);
        let id = adopt(console, &dir, 800).unwrap();
        for (name, bytes) in [(PNG, b"invalid PNG".as_slice()), (JSON, b"[]".as_slice())] {
            write_reference(&staging, META_800);
            std::fs::write(staging.join(name), bytes).unwrap();
            assert!(publish(console, &staging, &dir, 800).is_err());
            assert_eq!(
                inspect(&dir, 800).unwrap(),
                Inspection::Usable {
                    reference_id: id.clone()
                }
            );
        }
    }

    #[test]
    fn an_artifact_edit_invalidates_the_same_reference_id() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("litehtml_reference", "edit");
        write_reference(&dir, META_800);
        adopt(console, &dir, 800).unwrap();
        std::fs::write(
            dir.join(JSON),
            br#"[{"path":"html","x":0,"y":0,"w":2,"h":1}]"#,
        )
        .unwrap();
        assert_eq!(
            inspect(&dir, 800).unwrap(),
            Inspection::Unusable("chrome.json does not match chrome.meta.json".into())
        );
    }

    #[test]
    fn an_interrupted_publish_leaves_no_usable_reference() {
        let console = &crate::output::ConsoleSession::new();
        let dir = crate::test_scratch::scratch("litehtml_reference", "interrupted");
        write_reference(&dir, META_800);
        adopt(console, &dir, 800).unwrap();
        // The state publish leaves between retiring the sidecar and moving the
        // new one in: artifacts of either generation, no marker.
        std::fs::remove_file(dir.join(META)).unwrap();
        assert!(matches!(
            inspect(&dir, 800).unwrap(),
            Inspection::Unusable(_)
        ));
    }
}
