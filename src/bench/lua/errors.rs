//! A dellingr error as its reader sees it: the abort inside it, and its
//! lines mapped to the config file's.

use super::host::Abort;
use super::script::{Script, mapped};
use crate::bench::script_lines::LineMap;
use ::dellingr::error::{Error, ErrorKind, StackFrame};
use std::borrow::Cow;

/// A script's line map and the one chunk it numbers: a module's frames,
/// and any other chunk's, keep their own lines.
#[derive(Clone, Copy)]
pub(super) struct Lines<'a> {
    pub(super) map: Option<&'a LineMap>,
    pub(super) chunk: Option<&'a [u8]>,
}

impl<'a> Lines<'a> {
    pub(super) fn of(script: &'a Script) -> Self {
        Self {
            map: script.lines.as_deref(),
            chunk: script.chunk(),
        }
    }

    /// `line` of `source` as the reader should see it.
    fn at(self, source: Option<&[u8]>, line: u32) -> u32 {
        if source.is_some() && source == self.chunk {
            mapped(self.map, line)
        } else {
            line
        }
    }

    pub(super) fn with_location<'m>(
        self,
        source: Option<&[u8]>,
        line: u32,
        message: &'m str,
    ) -> Cow<'m, str> {
        match (source, line) {
            (Some(source), 1..) => Cow::Owned(format!(
                "{}:{}: {message}",
                String::from_utf8_lossy(source),
                self.at(Some(source), line)
            )),
            _ => Cow::Borrowed(message),
        }
    }
}

/// `why` after `chunk:line:` of the innermost script frame, or alone when no
/// frame knows its line.
pub(super) fn located(error: &Error, lines: Lines<'_>, why: &str) -> String {
    let frame = error
        .stack_trace()
        .iter()
        .find(|f| f.source.is_some() && f.line != 0);
    match frame {
        Some(frame) => lines
            .with_location(frame.source.as_deref(), frame.line, why)
            .into_owned(),
        None => why.to_owned(),
    }
}

/// dellingr's rendering of `error` with every line of the script's own chunk
/// mapped.
pub(super) fn rendered(error: Error, lines: Lines<'_>) -> String {
    if lines.map.is_none() {
        return error.to_string();
    }
    if error.stack_trace().is_empty() {
        // Rendered from the error's own position, which no frame carries.
        let at = lines.at(error.source_name(), error.line_num());
        return match error.source_name() {
            Some(source) if at != 0 => {
                format!("{}:{at}: {}", String::from_utf8_lossy(source), error.kind())
            }
            _ => error.kind().to_string(),
        };
    }
    let frames: Vec<StackFrame> = error
        .stack_trace()
        .iter()
        .map(|frame| StackFrame {
            line: lines.at(frame.source.as_deref(), frame.line),
            defined_line: lines.at(frame.source.as_deref(), frame.defined_line),
            ..frame.clone()
        })
        .collect();
    error.with_stack_trace(frames).to_string()
}

pub(super) fn abort_of(error: &Error) -> Option<&Abort> {
    match error.kind() {
        ErrorKind::HostError(inner) => inner.downcast_ref::<Abort>(),
        _ => None,
    }
}

/// Whether `error` is a stop: the watcher's interrupt or a builtin's.
pub(super) fn interrupted(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::Interrupted)
        || matches!(abort_of(error), Some(Abort::Interrupted))
}

/// A failure as the reader of a test's report sees it: a builtin's reason
/// after its line, any other error as dellingr renders it.
pub(super) fn failure_text(error: Error, lines: Lines<'_>) -> String {
    if let Some(Abort::Failed(why) | Abort::Fail(why) | Abort::Machinery(why)) = abort_of(&error) {
        return located(&error, lines, why);
    }
    rendered(error, lines)
}
