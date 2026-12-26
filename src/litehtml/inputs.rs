//! Declared render and scoring inputs sampled by brokkr for litehtml approval.

use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use xxhash_rust::xxh3::Xxh3;

use crate::config::project_config::litehtml::{
    ExpectedOutcome, LitehtmlConfig, LitehtmlFixture, PipelineMode,
};

pub(super) fn fingerprint(
    project_root: &Path,
    build_root: &Path,
    config: &LitehtmlConfig,
    fixture: &LitehtmlFixture,
) -> Option<String> {
    let policy = config.comparison_policy();
    let ahem = fixture.resolved_mode(config) == PipelineMode::Ahem;
    let mut hash = Xxh3::new();
    hash.update(b"litehtml-inputs-v1");
    hash.update(&fixture.resolved_viewport_width(config).to_be_bytes());
    hash.update(&[
        u8::from(ahem),
        u8::from(fixture.expected == ExpectedOutcome::Fail),
        u8::from(fixture.waive_element_threshold),
        policy.pixel_fuzz_percent,
    ]);
    for value in [
        fixture.resolved_pixel_threshold(config),
        policy.regression_tolerance,
        config.effective_position_tolerance(),
        config.effective_size_tolerance(),
    ] {
        hash.update(&value.to_bits().to_be_bytes());
    }
    if !fixture.waive_element_threshold {
        let threshold = fixture.resolved_element_threshold(config);
        hash.update(&threshold.to_bits().to_be_bytes());
    }
    hash.update(&(fixture.path.len() as u64).to_be_bytes());
    hash.update(fixture.path.as_bytes());
    let html = file_digest(&project_root.join(&fixture.path))
        .ok()
        .flatten()?;
    hash.update(&html.to_be_bytes());
    if ahem {
        // The renderer loads this from its Cargo manifest directory, which
        // can differ from the fixture config directory. It falls back when
        // the font is absent. System fonts and Chrome subresources would
        // require a receipt from the children to establish what they used.
        match file_digest(&build_root.join("fixtures/Ahem.ttf")).ok()? {
            Some(font) => {
                hash.update(&[1]);
                hash.update(&font.to_be_bytes());
            }
            None => hash.update(&[0]),
        }
    }
    Some(format!("{:032x}", hash.digest128()))
}

// Fingerprinting must leave the child's input semantics intact. Sample only
// regular files and stop at the length observed when the file was opened.
fn file_digest(path: &Path) -> io::Result<Option<u128>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let mut hash = Xxh3::new();
    let mut limited = file.take(info.len().saturating_add(1));
    let mut bytes = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        if crate::shutdown::should_unwind() {
            return Err(io::Error::other("input sampling stopped"));
        }
        match limited.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                hash.update(&buffer[..count]);
                bytes += count as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if bytes != info.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file length changed",
        ));
    }
    Ok(Some(hash.digest128()))
}
