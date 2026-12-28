//! The marker FIFO wire codec, version [`WIRE_VERSION`].
//!
//! brokkr hands a measured child a FIFO path in `BROKKR_MARKER_FIFO`; the
//! child writes one record per line, `<us> <payload>\n`. This crate owns the
//! record grammar on both sides of that pipe:
//!
//! - [`decode`] is the reader's grammar for one line body, as the framer
//!   delivers it (newline stripped). It is the legacy grammar every producer
//!   wrote against before the format had a version, kept verbatim, including
//!   spellings no canonical producer emits (`+01` stamps, a leading space in
//!   a marker name, negative stamps the reader stores and counts as clock
//!   outliers).
//! - [`encode`] is the canonical producer subset: a [`Record`] the decoder
//!   would read back differently, or that does not fit [`LINE_MAX`], is
//!   refused rather than written.
//! - [`emit`] makes one write of an encoded [`Line`] and says what happened.
//!
//! The framing (bounded line reads, drains, budgets), the clock a stamp
//! counts on and how a producer finds and opens the FIFO are not the codec's:
//! the reader frames, and each producer owns its transport and clock. What a
//! producer sent and which clock it stamps with can't be trusted to the FIFO:
//! the `brokkr-marker-report` crate carries both beside it.
//!
//! # Versioning
//!
//! The wire carries no version. [`WIRE_VERSION`] names a frozen grammar,
//! pinned by its corpus in [`corpus`]: every shipped corpus runs against the
//! current decoder, and its fingerprint never changes. A later version may
//! give meaning only to an extension line: a UTF-8 body whose trimmed line
//! splits at its first space into a valid `i64` stamp and a payload starting
//! `%!` (an untagged payload starting `%` is
//! a call tag, and `!` is never a valid call id, so every version-1 reader
//! rejects it). Every other line a version rejects stays malformed for
//! good, and no accepted line is ever read differently. A producer writing
//! a newer extension to an older reader costs one rejected line, which that
//! reader reports as damage.

use std::io::{ErrorKind, Write};

pub mod corpus;

/// The grammar version this crate encodes and decodes.
pub const WIRE_VERSION: u32 = 1;

/// The producer's line budget, newline included: one write of at most this
/// many bytes, so a FIFO write stays within `PIPE_BUF` and is atomic. A
/// reader's own limit is a defence, not this contract.
pub const LINE_MAX: usize = 512;

/// Longest call id.
pub const CALL_ID_MAX: usize = 64;

/// Longest sealing-emission name.
pub const SEALING_NAME_MAX: usize = 400;

/// A call id is 1..=[`CALL_ID_MAX`] bytes of `[A-Za-z0-9_.-]`, so it needs no
/// escaping on the wire, in JSON or on a command line.
#[must_use]
pub fn is_valid_call_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= CALL_ID_MAX
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// How a call sink ended, as its terminal record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SinkEnd {
    Sealed,
    Failed,
}

impl SinkEnd {
    /// The word on the wire, `sealed` or `failed`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Sealed => "sealed",
            Self::Failed => "failed",
        }
    }
}

/// One record. `call` is the `%CALL_ID` tag; `None` is the process-wide
/// stream. Stamps are microseconds; see the clock contract in `brokkr man
/// measure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record<'a> {
    /// `<us> NAME` or `<us> %CALL NAME`.
    Marker {
        ts: i64,
        call: Option<&'a str>,
        name: &'a str,
    },
    /// `<us> @NAME=VALUE` or `<us> %CALL @NAME=VALUE`.
    Counter {
        ts: i64,
        call: Option<&'a str>,
        name: &'a str,
        value: i64,
    },
    /// `<us> %CALL @@NAME=VALUE`: one final counter value a sealing sink
    /// emits.
    Sealing {
        ts: i64,
        call: &'a str,
        name: &'a str,
        value: i64,
    },
    /// `<us> %CALL !sealed drops=N` or `<us> %CALL !failed drops=N`: a
    /// sink's last line.
    Terminal {
        ts: i64,
        call: &'a str,
        end: SinkEnd,
        drops: u64,
    },
}

impl Record<'_> {
    /// The stamp.
    #[must_use]
    pub fn ts(&self) -> i64 {
        match self {
            Self::Marker { ts, .. }
            | Self::Counter { ts, .. }
            | Self::Sealing { ts, .. }
            | Self::Terminal { ts, .. } => *ts,
        }
    }

    /// The call a tagged record names.
    #[must_use]
    pub fn call(&self) -> Option<&str> {
        match self {
            Self::Marker { call, .. } | Self::Counter { call, .. } => *call,
            Self::Sealing { call, .. } | Self::Terminal { call, .. } => Some(call),
        }
    }
}

/// What one line body decodes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoded<'a> {
    /// Nothing but whitespace: carries nothing and is not damage.
    Blank,
    /// Not a record of this version: damage, never read as something else.
    Rejected,
    Record(Record<'a>),
}

/// `N` of a terminal record: a u64 in decimal, without sign or leading zero.
fn parse_drops(text: &str) -> Option<u64> {
    let canonical = !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if canonical { text.parse().ok() } else { None }
}

/// The body of a tagged record that starts `@@` or `!`, which only sealing
/// sinks write; anything else of those shapes is rejected.
fn parse_sink_end<'a>(ts: i64, call: &'a str, body: &'a str) -> Option<Record<'a>> {
    if let Some(sealing) = body.strip_prefix("@@") {
        let (name, value) = sealing.split_once('=')?;
        if name.is_empty() || name.len() > SEALING_NAME_MAX {
            return None;
        }
        return Some(Record::Sealing {
            ts,
            call,
            name,
            value: value.parse().ok()?,
        });
    }
    let terminal = body.strip_prefix('!')?;
    let (end, drops) = match terminal.strip_prefix("sealed drops=") {
        Some(n) => (SinkEnd::Sealed, n),
        None => (SinkEnd::Failed, terminal.strip_prefix("failed drops=")?),
    };
    Some(Record::Terminal {
        ts,
        call,
        end,
        drops: parse_drops(drops)?,
    })
}

/// Decode one line body as the reader's framer delivers it: the bytes before
/// a newline, newline excluded. A body holding a newline is not one line and
/// is rejected, as is one that is not UTF-8.
///
/// The line is trimmed, then split at its first space into a signed decimal
/// stamp and a payload. A payload starting `%` is a call tag: `%CALL BODY`
/// with a valid call id and a non-empty body, else rejected, never read as an
/// untagged marker. In a tagged body, `@@` starts a sealing emission and `!`
/// a terminal record; any other shape of those is rejected. A body starting
/// `@` is a counter `@NAME=VALUE` with a non-empty name and an `i64` value;
/// anything else is a marker whose name is the body verbatim.
#[must_use]
pub fn decode(body: &[u8]) -> Decoded<'_> {
    if body.contains(&b'\n') {
        return Decoded::Rejected;
    }
    let Ok(line) = std::str::from_utf8(body) else {
        return Decoded::Rejected;
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Decoded::Blank;
    }
    match decode_record(trimmed) {
        Some(record) => Decoded::Record(record),
        None => Decoded::Rejected,
    }
}

fn decode_record(trimmed: &str) -> Option<Record<'_>> {
    let (ts_str, payload) = trimmed.split_once(' ')?;
    let ts = ts_str.parse::<i64>().ok()?;
    let (call, body) = if let Some(tagged) = payload.strip_prefix('%') {
        let (call, body) = tagged.split_once(' ')?;
        if !is_valid_call_id(call) || body.is_empty() {
            return None;
        }
        if body.starts_with("@@") || body.starts_with('!') {
            return parse_sink_end(ts, call, body);
        }
        (Some(call), body)
    } else {
        (None, payload)
    };
    if let Some(counter_body) = body.strip_prefix('@') {
        let (name, value) = counter_body.split_once('=')?;
        if name.is_empty() {
            return None;
        }
        return Some(Record::Counter {
            ts,
            call,
            name,
            value: value.parse().ok()?,
        });
    }
    Some(Record::Marker {
        ts,
        call,
        name: body,
    })
}

/// Why [`encode`] refused a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// A negative stamp: the clock counts from the process start.
    Timestamp,
    /// A call id outside 1..=[`CALL_ID_MAX`] bytes of `[A-Za-z0-9_.-]`.
    CallId,
    /// A name outside the canonical subset (see [`encode`]).
    Name,
    /// The line, newline included, exceeds [`LINE_MAX`].
    TooLong,
}

/// One encoded record, newline included, within [`LINE_MAX`].
#[derive(Clone)]
pub struct Line {
    buf: [u8; LINE_MAX],
    len: usize,
}

impl Line {
    /// The bytes to write, newline included.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or_default()
    }
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Line")
            .field(&String::from_utf8_lossy(self.as_bytes()))
            .finish()
    }
}

/// Appends to a [`Line`], failing once the budget is spent.
struct Cursor {
    line: Line,
}

impl Cursor {
    fn push(&mut self, bytes: &[u8]) -> Result<(), Refused> {
        let end = self.line.len + bytes.len();
        let slot = self
            .line
            .buf
            .get_mut(self.line.len..end)
            .ok_or(Refused::TooLong)?;
        slot.copy_from_slice(bytes);
        self.line.len = end;
        Ok(())
    }

    fn push_display(&mut self, value: impl std::fmt::Display) -> Result<(), Refused> {
        // An i64 or u64 in decimal is at most 20 bytes.
        let mut digits = [0u8; 20];
        let mut slice = &mut digits[..];
        write!(slice, "{value}").map_err(|_| Refused::TooLong)?;
        let used = 20 - slice.len();
        self.push(digits.get(..used).unwrap_or_default())
    }
}

/// A name every field shares: non-empty, no ASCII control byte (so no
/// newline or carriage return), and no whitespace at either edge, which the
/// reader would trim off a name that ends the line. Refusing a leading
/// space too is a producer restriction, not a reader need.
fn plain_name(name: &str) -> bool {
    let first = name.chars().next();
    let last = name.chars().next_back();
    match (first, last) {
        (Some(first), Some(last)) => {
            !first.is_whitespace()
                && !last.is_whitespace()
                && !name.bytes().any(|b| b.is_ascii_control())
        }
        _ => false,
    }
}

/// Encode `record` as a canonical line, or refuse it.
///
/// The canonical subset: a stamp of 0 or more; a valid call id where a call
/// is named; every name non-empty, free of ASCII control bytes and of
/// whitespace at either edge. A process-wide marker name may not start `%`
/// or `@`, a call's marker name not `@` or `!`; a counter name may not start
/// `@` (a tagged `@@` is a sealing emission) or hold `=`; a sealing name is
/// at most [`SEALING_NAME_MAX`] bytes and holds no `=`. Every line this
/// returns decodes back to `record`.
///
/// # Errors
///
/// [`Refused`] says which rule the record broke.
pub fn encode(record: &Record<'_>) -> Result<Line, Refused> {
    let ts = record.ts();
    if ts < 0 {
        return Err(Refused::Timestamp);
    }
    if let Some(call) = record.call()
        && !is_valid_call_id(call)
    {
        return Err(Refused::CallId);
    }
    let name_ok = match *record {
        Record::Marker { call, name, .. } => {
            let reserved: &[char] = if call.is_some() {
                &['@', '!']
            } else {
                &['%', '@']
            };
            plain_name(name) && !name.starts_with(reserved)
        }
        Record::Counter { name, .. } => {
            plain_name(name) && !name.starts_with('@') && !name.contains('=')
        }
        Record::Sealing { name, .. } => {
            plain_name(name) && name.len() <= SEALING_NAME_MAX && !name.contains('=')
        }
        Record::Terminal { .. } => true,
    };
    if !name_ok {
        return Err(Refused::Name);
    }
    let mut out = Cursor {
        line: Line {
            buf: [0; LINE_MAX],
            len: 0,
        },
    };
    out.push_display(ts)?;
    out.push(b" ")?;
    if let Some(call) = record.call() {
        out.push(b"%")?;
        out.push(call.as_bytes())?;
        out.push(b" ")?;
    }
    match *record {
        Record::Marker { name, .. } => out.push(name.as_bytes())?,
        Record::Counter { name, value, .. } => {
            out.push(b"@")?;
            out.push(name.as_bytes())?;
            out.push(b"=")?;
            out.push_display(value)?;
        }
        Record::Sealing { name, value, .. } => {
            out.push(b"@@")?;
            out.push(name.as_bytes())?;
            out.push(b"=")?;
            out.push_display(value)?;
        }
        Record::Terminal { end, drops, .. } => {
            out.push(b"!")?;
            out.push(end.name().as_bytes())?;
            out.push(b" drops=")?;
            out.push_display(drops)?;
        }
    }
    out.push(b"\n")?;
    Ok(out.line)
}

/// What one [`emit`] did.
#[derive(Debug)]
pub enum Sent {
    /// The whole line went in one write.
    Whole,
    /// Nothing was written: the pipe was full (`WouldBlock`), the write was
    /// interrupted, or it took zero bytes. The record is lost; the stream is
    /// intact.
    Dropped,
    /// Only part of the line was written. Framing may be lost until the next
    /// newline: the reader may merge the fragment with the next line, and a
    /// merged line can decode as a valid record, so it may not see damage.
    Torn,
    /// Any other write error.
    Failed(std::io::Error),
}

/// Make exactly one write of `line` to `writer`.
///
/// Whole-or-nothing delivery holds only for an unbuffered descriptor on a
/// FIFO opened nonblocking, where a write of at most [`LINE_MAX`] bytes is
/// within `PIPE_BUF` and atomic. Any other writer reports what it reports.
pub fn emit(writer: &mut impl Write, line: &Line) -> Sent {
    let bytes = line.as_bytes();
    match writer.write(bytes) {
        Ok(n) if n == bytes.len() => Sent::Whole,
        Ok(0) => Sent::Dropped,
        Ok(_) => Sent::Torn,
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
            Sent::Dropped
        }
        Err(e) => Sent::Failed(e),
    }
}

#[cfg(test)]
mod tests;
