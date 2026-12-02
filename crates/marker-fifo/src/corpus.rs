//! The frozen corpora: literal line bodies with the outcome each version
//! promises, and literal canonical encodings.
//!
//! A shipped corpus never changes; its fingerprint test says so. Every
//! shipped decode corpus runs against the current [`decode`](crate::decode),
//! so no later version can read an accepted line differently or adopt a
//! malformed one. A producer can run [`V1_ENCODE`] against its own encoder,
//! and [`V1_DECODE`] against its own reader, to stay byte-compatible without
//! depending on this crate.

use crate::{Decoded, Record, SinkEnd};

/// What a corpus case promises across versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Decodes to its expectation in this version and every later one.
    Accepted,
    /// Rejected in this version and every later one.
    Malformed,
    /// An extension line (`%!` payload): rejected in this version; a later
    /// version may assign it a meaning, frozen in that version's corpus.
    Extension,
}

/// One line body, as the reader's framer delivers it, and its outcome.
#[derive(Debug, Clone, Copy)]
pub struct DecodeCase {
    pub class: Class,
    pub body: &'static [u8],
    pub expect: Decoded<'static>,
}

/// One record and the canonical line it encodes to, or `None` for a record
/// the encoder refuses.
#[derive(Debug, Clone, Copy)]
pub struct EncodeCase {
    pub record: Record<'static>,
    pub line: Option<&'static [u8]>,
}

const fn accepted(body: &'static [u8], record: Record<'static>) -> DecodeCase {
    DecodeCase {
        class: Class::Accepted,
        body,
        expect: Decoded::Record(record),
    }
}

const fn blank(body: &'static [u8]) -> DecodeCase {
    DecodeCase {
        class: Class::Accepted,
        body,
        expect: Decoded::Blank,
    }
}

const fn malformed(body: &'static [u8]) -> DecodeCase {
    DecodeCase {
        class: Class::Malformed,
        body,
        expect: Decoded::Rejected,
    }
}

const fn extension(body: &'static [u8]) -> DecodeCase {
    DecodeCase {
        class: Class::Extension,
        body,
        expect: Decoded::Rejected,
    }
}

const fn marker(ts: i64, call: Option<&'static str>, name: &'static str) -> Record<'static> {
    Record::Marker { ts, call, name }
}

const fn counter(
    ts: i64,
    call: Option<&'static str>,
    name: &'static str,
    value: i64,
) -> Record<'static> {
    Record::Counter {
        ts,
        call,
        name,
        value,
    }
}

const fn sealing(ts: i64, call: &'static str, name: &'static str, value: i64) -> Record<'static> {
    Record::Sealing {
        ts,
        call,
        name,
        value,
    }
}

const fn terminal(ts: i64, call: &'static str, end: SinkEnd, drops: u64) -> Record<'static> {
    Record::Terminal {
        ts,
        call,
        end,
        drops,
    }
}

/// `prefix`, then `fill` repeated, then `suffix`, `N` bytes in all: the long
/// boundary cases, spelled out at fixed lengths so no limit constant can move
/// them.
const fn spell<const N: usize>(prefix: &[u8], fill: u8, suffix: &[u8]) -> [u8; N] {
    let mut out = [fill; N];
    let mut i = 0;
    while i < prefix.len() {
        out[i] = prefix[i];
        i += 1;
    }
    let mut j = 0;
    while j < suffix.len() {
        out[N - suffix.len() + j] = suffix[j];
        j += 1;
    }
    out
}

const fn text(bytes: &'static [u8]) -> &'static str {
    match std::str::from_utf8(bytes) {
        Ok(text) => text,
        // Unreachable for the ASCII fills here; an empty name would fail
        // every case that uses it.
        Err(_) => "",
    }
}

const N400: [u8; 400] = spell(b"", b'n', b"");
const N401: [u8; 401] = spell(b"", b'n', b"");
const N509: [u8; 509] = spell(b"", b'n', b"");
const N510: [u8; 510] = spell(b"", b'n', b"");
/// `9 %a @@` + 400 bytes + `=1`.
const SEALING_400: [u8; 409] = spell(b"9 %a @@", b'n', b"=1");
const SEALING_401: [u8; 410] = spell(b"9 %a @@", b'n', b"=1");
/// `1 ` + 510 bytes: a 512-byte body, 513 bytes with its newline, which the
/// legacy grammar reads and the canonical encoder refuses.
const BODY_512: [u8; 512] = spell(b"1 ", b'n', b"");
/// `1 ` + 509 bytes + newline: a canonical line at the 512-byte budget.
const LINE_512: [u8; 512] = spell(b"1 ", b'n', b"\n");

/// Version 1's decode corpus: the grammar as producers wrote it before the
/// format had a version, legacy spellings included.
pub const V1_DECODE: &[DecodeCase] = &[
    // Limits at fixed lengths.
    accepted(&SEALING_400, sealing(9, "a", text(&N400), 1)),
    malformed(&SEALING_401),
    accepted(&BODY_512, marker(1, None, text(&N510))),
    // Process-wide records, pbfhogg's goldens among them.
    accepted(b"42 PASS1_END", marker(42, None, "PASS1_END")),
    accepted(b"42 @nodes=-7", counter(42, None, "nodes", -7)),
    accepted(b"7 PASS1 END", marker(7, None, "PASS1 END")),
    accepted(
        b"0 @min=-9223372036854775808",
        counter(0, None, "min", i64::MIN),
    ),
    // Call streams.
    accepted(
        b"7 %sort-1 PASS1_END",
        marker(7, Some("sort-1"), "PASS1_END"),
    ),
    accepted(b"7 %a.b_c @n=-3", counter(7, Some("a.b_c"), "n", -3)),
    accepted(b"7 %a %x", marker(7, Some("a"), "%x")),
    // Sink ends.
    accepted(
        b"9 %a @@writer_blocks=-3",
        sealing(9, "a", "writer_blocks", -3),
    ),
    accepted(b"9 %a @@@x=1", sealing(9, "a", "@x", 1)),
    accepted(
        b"9 %a !sealed drops=0",
        terminal(9, "a", SinkEnd::Sealed, 0),
    ),
    accepted(
        b"9 %a !failed drops=18446744073709551615",
        terminal(9, "a", SinkEnd::Failed, u64::MAX),
    ),
    // Untagged, the sink-end shapes keep their plain reading.
    accepted(b"9 @@x=1", counter(9, None, "@x", 1)),
    accepted(b"9 !sealed drops=0", marker(9, None, "!sealed drops=0")),
    // Legacy spellings no canonical producer writes.
    accepted(b"+01 m", marker(1, None, "m")),
    accepted(b"-5 m", marker(-5, None, "m")),
    accepted(b"7 @n=+01", counter(7, None, "n", 1)),
    accepted(b"7  x", marker(7, None, " x")),
    accepted(b"7 @ x =1", counter(7, None, " x ", 1)),
    accepted(b"7 x \r", marker(7, None, "x")),
    accepted(b"  7 x", marker(7, None, "x")),
    // Not an extension: the `%!` is not right after the stamp's space.
    accepted(b"7  %!clock boottime", marker(7, None, " %!clock boottime")),
    accepted(
        b"7 %a %!clock boottime",
        marker(7, Some("a"), "%!clock boottime"),
    ),
    blank(b""),
    blank(b"  \t"),
    // Malformed.
    malformed(b"PASS1_END"),
    malformed(b"43 @nodes"),
    malformed(b"x NAME"),
    malformed(b"7 %"),
    malformed(b"7 %sort"),
    malformed(b"7 % NAME"),
    malformed(b"7 %so/rt NAME"),
    malformed(b"7 %sort @n=x"),
    malformed(b"7 @=1"),
    malformed(b"7 @n=9223372036854775808"),
    malformed(b"9223372036854775808 m"),
    malformed(b"7 %aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa NAME"),
    malformed(b"9 %a @@x"),
    malformed(b"9 %a @@=1"),
    malformed(b"9 %a @@x=y"),
    malformed(b"9 %a !sealed"),
    malformed(b"9 %a !sealed drops="),
    malformed(b"9 %a !sealed drops=01"),
    malformed(b"9 %a !sealed drops=+1"),
    malformed(b"9 %a !sealed drops=-1"),
    malformed(b"9 %a !sealed drops=18446744073709551616"),
    malformed(b"9 %a !sealed  drops=0"),
    malformed(b"9 %a !open drops=0"),
    malformed(b"9 %a !done"),
    malformed(b"7 m\n8 n"),
    malformed(b"7 \xff"),
    // Extension lines.
    extension(b"7 %!clock boottime"),
    extension(b"7 %!x"),
    extension(b"7 %!"),
    extension(b"+01 %!x"),
    extension(b"  7 %!x"),
];

/// Version 1's canonical encodings and refusals.
pub const V1_ENCODE: &[EncodeCase] = &[
    // Limits at fixed lengths.
    EncodeCase {
        record: marker(1, None, text(&N509)),
        line: Some(&LINE_512),
    },
    EncodeCase {
        record: marker(1, None, text(&N510)),
        line: None,
    },
    EncodeCase {
        record: sealing(9, "a", text(&N400), 1),
        line: Some(&spell::<410>(b"9 %a @@", b'n', b"=1\n")),
    },
    EncodeCase {
        record: sealing(9, "a", text(&N401), 1),
        line: None,
    },
    EncodeCase {
        record: marker(42, None, "PASS1_END"),
        line: Some(b"42 PASS1_END\n"),
    },
    EncodeCase {
        record: counter(42, None, "nodes", -7),
        line: Some(b"42 @nodes=-7\n"),
    },
    EncodeCase {
        record: counter(0, None, "min", i64::MIN),
        line: Some(b"0 @min=-9223372036854775808\n"),
    },
    EncodeCase {
        record: marker(7, Some("sort-1"), "PASS1 END"),
        line: Some(b"7 %sort-1 PASS1 END\n"),
    },
    EncodeCase {
        record: counter(7, Some("a"), "n", 3),
        line: Some(b"7 %a @n=3\n"),
    },
    EncodeCase {
        record: sealing(9, "a", "writer_blocks", i64::MAX),
        line: Some(b"9 %a @@writer_blocks=9223372036854775807\n"),
    },
    EncodeCase {
        record: terminal(9, "a", SinkEnd::Failed, u64::MAX),
        line: Some(b"9 %a !failed drops=18446744073709551615\n"),
    },
    EncodeCase {
        record: marker(9, None, "!sealed drops=0"),
        line: Some(b"9 !sealed drops=0\n"),
    },
    EncodeCase {
        record: marker(i64::MAX, None, "m"),
        line: Some(b"9223372036854775807 m\n"),
    },
    // Refused.
    EncodeCase {
        record: marker(-1, None, "m"),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, ""),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, " x"),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, "x "),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, "x\n2 y"),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, "x\ry"),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, "%x"),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, "%!clock"),
        line: None,
    },
    EncodeCase {
        record: marker(1, None, "@x"),
        line: None,
    },
    EncodeCase {
        record: marker(1, Some("a"), "!x"),
        line: None,
    },
    EncodeCase {
        record: marker(1, Some("a"), "@x"),
        line: None,
    },
    EncodeCase {
        record: marker(1, Some("a/b"), "x"),
        line: None,
    },
    EncodeCase {
        record: counter(1, None, "@x", 1),
        line: None,
    },
    EncodeCase {
        record: counter(1, Some("a"), "@x", 1),
        line: None,
    },
    EncodeCase {
        record: counter(1, None, "a=b", 1),
        line: None,
    },
    EncodeCase {
        record: counter(1, None, " x ", 1),
        line: None,
    },
    EncodeCase {
        record: sealing(1, "a", "x=y", 1),
        line: None,
    },
    EncodeCase {
        record: sealing(1, "", "x", 1),
        line: None,
    },
];
