//! Where a script's `print` goes: the console, or a capture.

use super::errors::Lines;
use crate::bench::script_lines::LineMap;
use crate::output::ConsoleSession;
use std::sync::Arc;

/// `print`, routed through brokkr's console channel rather than straight to
/// brokkr's stdout as dellingr's default callbacks would - or, inside
/// [`capture_prints`], into that capture.
pub(super) struct Console {
    pub(super) console: ConsoleSession,
    pub(super) program: ::dellingr::Program,
    pub(super) lines: Option<Arc<LineMap>>,
}

impl ::dellingr::HostCallbacks for Console {
    fn on_print(&mut self, source: Option<&[u8]>, line: u32, message: &[u8]) {
        let console = &self.console;
        let message = String::from_utf8_lossy(message);
        let captured = CAPTURED.with_borrow_mut(|captured| match captured {
            Some(lines) => {
                lines.push(message.to_string());
                true
            }
            None => false,
        });
        if !captured {
            let lines = Lines {
                map: self.lines.as_deref(),
                chunk: self.program.source_name(),
            };
            console.bench_msg(&lines.with_location(source, line, &message));
        }
    }
}

thread_local! {
    /// The prints of the capture this thread is inside, if any.
    static CAPTURED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Run `work` with every `print` from a State on this thread collected rather
/// than sent to the console, one entry per call, in order. Every hook and
/// sample runs its script on the calling thread, so a contract run's prints
/// are all here. A capture inside a capture hands its prints to the inner one
/// and restores the outer on return or unwind.
pub(crate) fn capture_prints<T>(work: impl FnOnce() -> T) -> (T, Vec<String>) {
    struct RestoreCapture<'a> {
        slot: &'a std::cell::RefCell<Option<Vec<String>>>,
        outer: Option<Vec<String>>,
    }

    impl Drop for RestoreCapture<'_> {
        fn drop(&mut self) {
            self.slot.replace(self.outer.take());
        }
    }

    CAPTURED.with(|slot| {
        let _restore = RestoreCapture {
            slot,
            outer: slot.replace(Some(Vec::new())),
        };
        let result = work();
        (result, slot.take().unwrap_or_default())
    })
}
