//! Typed failure diagnostics shared by visual runs and their reports.

use std::path::Path;

use crate::error::{DevError, ProcessEnding};
use crate::output::{self, Ending, child};

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Setup,
    Input,
    Reference,
    Capture,
    Pipeline,
    Renderer,
    RendererMetadata,
    RendererOutput,
    PixelComparison,
    ElementComparison,
    Offenders,
}

impl Phase {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Input => "input",
            Self::Reference => "Chrome reference",
            Self::Capture => "Chrome capture",
            Self::Pipeline => "pipeline",
            Self::Renderer => "renderer",
            Self::RendererMetadata => "renderer metadata",
            Self::RendererOutput => "renderer output",
            Self::PixelComparison => "pixel comparison",
            Self::ElementComparison => "element comparison",
            Self::Offenders => "offenders",
        }
    }
}

/// The visual result row keys supply the run and item identities.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct VisualFailure {
    pub(crate) phase: Phase,
    pub(crate) path: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) reason: String,
}

impl VisualFailure {
    pub(crate) fn new(phase: Phase, path: &Path, mut reason: String) -> Self {
        const MAX_REASON_BYTES: usize = 8 * 1024;
        const OMITTED: &str = "\n... [reason truncated]";
        if reason.len() > MAX_REASON_BYTES {
            reason.truncate(reason.floor_char_boundary(MAX_REASON_BYTES - OMITTED.len()));
            reason.push_str(OMITTED);
        }
        Self {
            phase,
            path: path.to_string_lossy().into_owned(),
            exit_code: None,
            signal: None,
            reason,
        }
    }

    /// A session stop belongs to the run. Propagate it before recording an
    /// item failure so a stop still leaves the run incomplete.
    pub(crate) fn from_error(phase: Phase, path: &Path, error: DevError) -> Result<Self, DevError> {
        if matches!(error, DevError::Interrupted) {
            return Err(error);
        }
        let reason = output::with_absolute_paths(|| error.to_string());
        let mut failure = Self::new(phase, path, reason);
        if let DevError::Subprocess { ending, .. } = error {
            match ending {
                ProcessEnding::Code(code) => failure.exit_code = Some(code),
                ProcessEnding::Signal(signal) => failure.signal = Some(signal),
                ProcessEnding::UnexpectedWaitStatus(_) => {}
            }
        }
        Ok(failure)
    }
}

/// Keep the same stream policy for every visual child that fails by exit or
/// signal. Successful stdout can be protocol data, so its caller owns it.
pub(crate) fn check_child(
    ending: &Ending,
    program: &str,
    stderr: &[u8],
    stdout: &[u8],
) -> Result<(), DevError> {
    let mut diagnostics = String::new();
    if matches!(ending, Ending::Exited(code) if *code != 0)
        || matches!(ending, Ending::Signalled(_))
    {
        for (label, bytes) in [("stderr", stderr), ("stdout", stdout)] {
            let tail = diagnostic_tail(bytes);
            if !tail.is_empty() {
                diagnostics.push_str(&format!("\n  {label}:\n{tail}"));
            }
        }
        if diagnostics.is_empty() {
            diagnostics.push_str("no diagnostic output");
        }
    }
    match child::verdict(
        ending,
        program,
        diagnostics.as_bytes(),
        child::Exits::SUCCESS,
    ) {
        child::IterationVerdict::Counted => Ok(()),
        child::IterationVerdict::Failed(error) => Err(error),
        child::IterationVerdict::Interrupted => Err(DevError::Interrupted),
    }
}

/// Trim to the end of a stream, where a child usually reports its failure.
/// The per-stream budget leaves room for both streams and their labels.
pub(crate) fn diagnostic_tail(bytes: &[u8]) -> String {
    const MAX_STREAM_BYTES: usize = 3 * 1024;
    let start = bytes.len().saturating_sub(MAX_STREAM_BYTES);
    let tail = String::from_utf8_lossy(&bytes[start..]);
    let text_start = tail.ceil_char_boundary(tail.len().saturating_sub(MAX_STREAM_BYTES));
    let text = tail[text_start..].trim();
    if (start != 0 || text_start != 0) && !text.is_empty() {
        return format!("... [earlier output omitted]\n{text}");
    }
    text.to_owned()
}
