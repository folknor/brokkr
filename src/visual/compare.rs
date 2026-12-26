//! Pixel comparison and artifact identity shared by visual subjects.

use crate::output::ConsoleSession;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::DevError;
use crate::fs_probe::{LeafSymlinks, open_regular};
use crate::output;

pub(crate) struct PixelDiffResult {
    pub(crate) diff_pct: f64,
}

/// IDs become one filesystem component under the project's artifact root.
/// Keep the existing spelling and case: the same ID keys history and names
/// published baselines. A stricter grammar or new storage key needs migration.
pub(crate) fn validate_artifact_id(id: &str, kind: &str) -> Result<(), DevError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.chars().any(|ch| matches!(ch, '/' | '\\' | ':'))
    {
        return Err(DevError::Config(format!(
            "{kind} ID {id:?} must be a single path-safe component"
        )));
    }
    Ok(())
}

/// The largest per-channel difference still counted as a match: `percent`
/// of 255, rounded to the nearest whole step (5% gives 13).
fn fuzz_threshold(percent: u8) -> u8 {
    let step = (255 * u32::from(percent.min(100)) + 50) / 100;
    u8::try_from(step).unwrap_or(u8::MAX)
}

const MAX_PNG_EDGE: u32 = 65_536;
const MAX_PNG_PIXELS: u64 = 16_777_216;
const MAX_RGBA_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_ENCODED_PNG_BYTES: u64 = 128 * 1024 * 1024;

fn rgba_size(width: u32, height: u32) -> Result<usize, String> {
    let pixels = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 {
        return Err("PNG dimensions must be nonzero".into());
    }
    if width > MAX_PNG_EDGE || height > MAX_PNG_EDGE || pixels > MAX_PNG_PIXELS {
        return Err(format!(
            "PNG dimensions {width}x{height} exceed {MAX_PNG_EDGE} per edge or {MAX_PNG_PIXELS} pixels"
        ));
    }
    usize::try_from(pixels)
        .ok()
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&bytes| bytes <= MAX_RGBA_BYTES)
        .ok_or_else(|| format!("PNG dimensions {width}x{height} exceed the RGBA byte limit"))
}

/// A renderer asked to produce a fixed-size PNG must fit the decoder budget.
pub(crate) fn validate_fixed_png_request(width: u32, height: u32) -> Result<(), DevError> {
    rgba_size(width, height)
        .map(|_| ())
        .map_err(DevError::Verify)
}

fn zeroed_bytes(len: usize, path: &Path) -> Result<Vec<u8>, DevError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|error| {
        DevError::Verify(format!(
            "cannot allocate {len} bytes for {}: {error}",
            output::path(path)
        ))
    })?;
    buf.resize(len, 0);
    Ok(buf)
}

pub(crate) struct DecodedPng {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
    pub(crate) text: Vec<png::text_metadata::TEXtChunk>,
}

fn decode_png(path: &Path) -> Result<DecodedPng, DevError> {
    let (file, _) = open_regular(path, LeafSymlinks::Follow)
        .map_err(|e| DevError::Verify(format!("cannot open {}: {e}", output::path(path))))?
        .ok_or_else(|| {
            DevError::Verify(format!(
                "expected a regular PNG file at {}",
                output::path(path)
            ))
        })?;
    decode_png_reader(file, path)
}

/// Decode the PNG from `input`'s position to its end, which may hold at most
/// [`MAX_ENCODED_PNG_BYTES`]. The size is checked before decoding and again
/// after, whether or not decoding succeeded, and the decoder is never handed
/// a byte past the limit, so a file growing in place stays bounded.
pub(crate) fn decode_png_reader(
    mut input: impl Read + Seek,
    path: &Path,
) -> Result<DecodedPng, DevError> {
    let seek_error = |e| DevError::Verify(format!("cannot seek PNG {}: {e}", output::path(path)));
    let start = input.stream_position().map_err(seek_error)?;
    let check_size = |input: &mut dyn SeekRead| -> Result<(), DevError> {
        let end = input.seek(SeekFrom::End(0)).map_err(seek_error)?;
        if end.saturating_sub(start) > MAX_ENCODED_PNG_BYTES {
            return Err(DevError::Verify(format!(
                "PNG {} exceeds the {MAX_ENCODED_PNG_BYTES}-byte file limit",
                output::path(path)
            )));
        }
        Ok(())
    };
    check_size(&mut input)?;
    input.seek(SeekFrom::Start(start)).map_err(seek_error)?;
    let decoded = decode_png_window(
        BufReader::new(Window {
            inner: &mut input,
            remaining: MAX_ENCODED_PNG_BYTES,
            position: 0,
        }),
        path,
    );
    // A tail past IEND, or one the window cut a chunk short at, shows here.
    check_size(&mut input)?;
    decoded
}

trait SeekRead: Read + Seek {}
impl<T: Read + Seek> SeekRead for T {}

/// The decoder's view of its input: at most `remaining` more bytes, then EOF,
/// so buffering cannot fetch past the limit. Only position queries seek.
struct Window<R> {
    inner: R,
    remaining: u64,
    position: u64,
}

impl<R: Read> Read for Window<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cap = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n as u64;
        self.position += n as u64;
        Ok(n)
    }
}

impl<R> Seek for Window<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Current(0) => Ok(self.position),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the PNG window only reports its position",
            )),
        }
    }
}

fn decode_png_window(input: impl BufRead + Seek, path: &Path) -> Result<DecodedPng, DevError> {
    let decode_error = |e| DevError::Verify(format!("invalid PNG {}: {e}", output::path(path)));

    let mut decoder = png::Decoder::new(input);
    let header = decoder.read_header_info().map_err(decode_error)?;
    let (width, height) = header.size();
    let rgba_len = rgba_size(width, height)
        .map_err(|e| DevError::Verify(format!("{}: {e}", output::path(path))))?;

    // Preserve the RGBA bytes used by existing approvals. Eight-bit direct
    // color has always ignored tRNS and kept explicit alpha as encoded.
    // Set the identity explicitly rather than relying on the crate default.
    let transformations = if header.bit_depth != png::BitDepth::Eight
        || header.color_type == png::ColorType::Indexed
    {
        png::Transformations::normalize_to_color8()
    } else {
        png::Transformations::IDENTITY
    };
    decoder.set_transformations(transformations);

    let mut reader = decoder.read_info().map_err(decode_error)?;
    let mut rgba = zeroed_bytes(rgba_len, path)?;
    let frame = reader.next_frame(&mut rgba).map_err(decode_error)?;
    if frame.width != width || frame.height != height {
        return Err(DevError::Verify(format!(
            "default PNG frame does not cover the canvas in {}",
            output::path(path)
        )));
    }
    reader.finish().map_err(decode_error)?;
    expand_rgba(&mut rgba, frame.color_type)?;

    Ok(DecodedPng {
        width,
        height,
        rgba,
        text: reader.info().uncompressed_latin1_text.clone(),
    })
}

/// The decoder wrote packed 8-bit samples at the start of a full RGBA buffer.
/// Expand from the end so writes cannot overwrite samples still to be read.
fn expand_rgba(buf: &mut [u8], color: png::ColorType) -> Result<(), DevError> {
    if color == png::ColorType::Rgba {
        return Ok(());
    }
    let samples = color.samples();
    for pixel in (0..buf.len() / 4).rev() {
        if pixel.is_multiple_of(16384) {
            crate::shutdown::check_stop()?;
        }
        let start = pixel * samples;
        let rgba = match color {
            png::ColorType::Rgb => [buf[start], buf[start + 1], buf[start + 2], 255],
            png::ColorType::Grayscale => [buf[start], buf[start], buf[start], 255],
            png::ColorType::GrayscaleAlpha => [buf[start], buf[start], buf[start], buf[start + 1]],
            png::ColorType::Rgba | png::ColorType::Indexed => unreachable!("normalized PNG color"),
        };
        buf[pixel * 4..][..4].copy_from_slice(&rgba);
    }
    Ok(())
}

fn padded_row(image: &DecodedPng, y: usize) -> impl Iterator<Item = [u8; 4]> + '_ {
    image
        .rgba
        .chunks_exact(image.width as usize * 4)
        .nth(y)
        .unwrap_or_default()
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .chain(std::iter::repeat([255; 4]))
}

// Litehtml compares a layout-sized pipeline PNG and a full-page screenshot.
// Their dimensions cannot attest to the viewport the producers used.
pub(crate) fn compare_pixels(
    console: &ConsoleSession,
    pipeline_png: &Path,
    reference_png: &[u8],
    diff_output: &Path,
    fuzz_percent: u8,
) -> Result<PixelDiffResult, DevError> {
    compare_decoded(
        console,
        &decode_png(pipeline_png)?,
        &decode_png_reader(std::io::Cursor::new(reference_png), Path::new("chrome.png"))?,
        diff_output,
        fuzz_percent,
    )
}

pub(crate) fn compare_decoded(
    console: &ConsoleSession,
    pipeline: &DecodedPng,
    reference: &DecodedPng,
    diff_output: &Path,
    fuzz_percent: u8,
) -> Result<PixelDiffResult, DevError> {
    let width = pipeline.width.max(reference.width);
    let height = pipeline.height.max(reference.height);
    rgba_size(width, height).map_err(|e| {
        DevError::Verify(format!(
            "diff canvas for {}: {e}",
            output::path(diff_output)
        ))
    })?;
    let file = File::create_new(diff_output).map_err(|error| {
        DevError::Verify(format!(
            "cannot create diff image {}: {error}",
            output::path(diff_output)
        ))
    })?;
    let result = write_diff_png(
        file,
        diff_output,
        (width, height),
        pipeline,
        reference,
        fuzz_percent,
    );
    if result.is_err()
        && let Err(error) = std::fs::remove_file(diff_output)
        && error.kind() != io::ErrorKind::NotFound
    {
        console.warn(&format!(
            "cannot remove incomplete diff image {}: {error}",
            output::path(diff_output)
        ));
    }
    let diff_pixels = result?;
    let total_pixels = width * height;
    let diff_pct = f64::from(diff_pixels) * 100.0 / f64::from(total_pixels);
    Ok(PixelDiffResult { diff_pct })
}

fn write_diff_png(
    file: File,
    path: &Path,
    (width, height): (u32, u32),
    pipeline: &DecodedPng,
    reference: &DecodedPng,
    fuzz_percent: u8,
) -> Result<u32, DevError> {
    let write_error = |e: io::Error| {
        DevError::Verify(format!(
            "cannot write diff image {}: {e}",
            output::path(path)
        ))
    };
    let encode_error =
        |e| DevError::Verify(format!("PNG encode error {}: {e}", output::path(path)));
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(encode_error)?;
    let mut stream = writer.stream_writer().map_err(encode_error)?;

    let fuzz = fuzz_threshold(fuzz_percent);
    let mut row = zeroed_bytes(width as usize * 4, path)?;
    let mut diff_pixels = 0;
    for y in 0..height as usize {
        crate::shutdown::check_stop()?;
        let pairs = padded_row(pipeline, y).zip(padded_row(reference, y));
        for (out, (pipe, reference)) in row.as_chunks_mut::<4>().0.iter_mut().zip(pairs) {
            let [r, g, b, _] = reference;
            if pipe[0].abs_diff(r) > fuzz
                || pipe[1].abs_diff(g) > fuzz
                || pipe[2].abs_diff(b) > fuzz
            {
                diff_pixels += 1;
                *out = [255, 0, 0, 255];
            } else {
                *out = [r / 3, g / 3, b / 3, 255];
            }
        }
        stream.write_all(&row).map_err(write_error)?;
    }

    stream.finish().map_err(encode_error)?;
    writer.finish().map_err(encode_error)?;
    Ok(diff_pixels)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::panic)]

    use std::io::Cursor;

    use super::*;
    use crate::visual::policy::DEFAULT_PIXEL_FUZZ_PERCENT;

    #[test]
    fn fuzz_threshold_default_matches_the_former_constant() {
        assert_eq!(fuzz_threshold(DEFAULT_PIXEL_FUZZ_PERCENT), 13);
        assert_eq!(fuzz_threshold(0), 0);
        assert_eq!(fuzz_threshold(100), 255);
    }

    #[test]
    fn rgba_expansion_preserves_rgb_and_grayscale_alpha() {
        let mut rgb = [255, 0, 0, 0, 255, 0, 0, 0];
        expand_rgba(&mut rgb, png::ColorType::Rgb).expect("RGB");
        assert_eq!(rgb, [255, 0, 0, 255, 0, 255, 0, 255]);

        let mut gray = [128, 64, 32, 16, 0, 0, 0, 0];
        expand_rgba(&mut gray, png::ColorType::GrayscaleAlpha).expect("gray");
        assert_eq!(gray, [128, 128, 128, 64, 32, 32, 32, 16]);
    }

    #[test]
    fn decoder_normalizes_indexed_and_sixteen_bit_pngs() {
        let mut palette_png = Vec::new();
        let mut encoder = png::Encoder::new(&mut palette_png, 2, 1);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::One);
        encoder.set_palette(vec![7, 8, 9, 20, 30, 40]);
        encoder.set_trns(vec![255, 128]);
        let mut writer = encoder.write_header().expect("write indexed header");
        writer
            .write_image_data(&[0b0100_0000])
            .expect("write indexed pixels");
        writer.finish().expect("finish indexed PNG");

        let mut gray_png = Vec::new();
        let mut encoder = png::Encoder::new(&mut gray_png, 1, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Sixteen);
        let mut writer = encoder.write_header().expect("write grayscale header");
        writer
            .write_image_data(&[0x42, 0xff])
            .expect("write grayscale pixel");
        writer.finish().expect("finish grayscale PNG");

        let path = Path::new("normalized.png");
        let palette = decode_png_reader(Cursor::new(palette_png), path).expect("read indexed PNG");
        assert_eq!(palette.rgba, [7, 8, 9, 255, 20, 30, 40, 128]);
        let gray = decode_png_reader(Cursor::new(gray_png), path).expect("read grayscale PNG");
        assert_eq!(gray.rgba, [0x42, 0x42, 0x42, 255]);
    }

    #[test]
    fn existing_rgb_png_keeps_its_opaque_normalized_pixels() {
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_trns(vec![0, 7, 0, 8, 0, 9]);
        let mut writer = encoder.write_header().expect("write RGB header");
        writer
            .write_image_data(&[7, 8, 9])
            .expect("write RGB pixel");
        writer.finish().expect("finish RGB PNG");

        let image = decode_png_reader(Cursor::new(encoded), Path::new("legacy.png"))
            .expect("read legacy RGB PNG");
        assert_eq!(image.rgba, [7, 8, 9, 255]);
    }

    #[test]
    fn the_decoder_window_ends_at_its_budget() {
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().expect("write header");
        writer.write_image_data(&[1, 2, 3]).expect("write pixel");
        writer.finish().expect("finish PNG");
        let window = |remaining| {
            BufReader::new(Window {
                inner: Cursor::new(&encoded),
                remaining,
                position: 0,
            })
        };
        let path = Path::new("window.png");
        assert!(decode_png_window(window(encoded.len() as u64), path).is_ok());
        assert!(decode_png_window(window(encoded.len() as u64 - 1), path).is_err());
    }

    #[test]
    fn oversized_ihdr_is_rejected_before_reading_image_data() {
        let mut encoded = Vec::new();
        let encoder = png::Encoder::new(&mut encoded, MAX_PNG_EDGE + 1, 1);
        drop(encoder.write_header().expect("write IHDR"));
        encoded.truncate(33);

        let path = Path::new("oversized.png");
        let result = decode_png_reader(Cursor::new(encoded), path);
        let Err(error) = result else {
            panic!("accepted an oversized IHDR");
        };
        assert!(error.to_string().contains("per edge"));
    }

    #[test]
    fn image_and_canvas_limits_cover_edges_and_crossed_aspects() {
        let console = &crate::output::ConsoleSession::new();
        assert_eq!(rgba_size(4096, 4096).expect("at the limit"), MAX_RGBA_BYTES);
        assert!(rgba_size(4096, 4097).is_err());
        assert!(rgba_size(MAX_PNG_EDGE + 1, 1).is_err());
        assert!(rgba_size(u32::MAX, u32::MAX).is_err());
        assert!(rgba_size(0, 1).is_err());

        let image = |width, height| DecodedPng {
            width,
            height,
            rgba: vec![0; rgba_size(width, height).expect("individual image fits")],
            text: Vec::new(),
        };
        let path = crate::test_scratch::SCRATCH.path("visual_compare", "crossed_diff.png");
        let result = compare_decoded(console, &image(8192, 1), &image(1, 8192), &path, 5);
        let Err(error) = result else {
            panic!("crossed dimensions exceeded the canvas limit");
        };
        assert!(error.to_string().contains("diff canvas"));
        assert!(!path.exists());
    }

    #[test]
    fn seven_differences_in_a_thousand_meet_the_decimal_limit() -> Result<(), DevError> {
        let image = |rgba| DecodedPng {
            width: 1000,
            height: 1,
            rgba,
            text: Vec::new(),
        };
        let reference = image(vec![0; 4000]);
        let mut pipeline = image(vec![0; 4000]);
        pipeline.rgba[..28].fill(255);
        let dir = crate::test_scratch::SCRATCH.dir("visual_compare", "percentage");
        let diff = compare_decoded(
            &crate::output::ConsoleSession::new(),
            &pipeline,
            &reference,
            &dir.join("diff.png"),
            0,
        )?;
        assert_eq!(diff.diff_pct.to_bits(), 0.7_f64.to_bits());
        Ok(())
    }

    #[test]
    fn diff_stream_preserves_padding_fuzz_and_alpha_rules() {
        let console = &crate::output::ConsoleSession::new();
        let pipeline = DecodedPng {
            width: 2,
            height: 1,
            rgba: vec![13, 0, 0, 0, 254, 255, 255, 0],
            text: Vec::new(),
        };
        let reference = DecodedPng {
            width: 1,
            height: 2,
            rgba: vec![0, 0, 0, 255, 241, 255, 255, 255],
            text: Vec::new(),
        };
        let dir = crate::test_scratch::SCRATCH.dir("visual_compare", "stream");
        let path = dir.join("diff.png");
        let diff =
            compare_decoded(console, &pipeline, &reference, &path, 5).expect("compare pixels");
        assert!((diff.diff_pct - 25.0).abs() < f64::EPSILON);
        let decoded = decode_png(&path).expect("read finished diff PNG");
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(
            decoded.rgba,
            [
                0, 0, 0, 255, 85, 85, 85, 255, 255, 0, 0, 255, 85, 85, 85, 255
            ]
        );
    }
}
