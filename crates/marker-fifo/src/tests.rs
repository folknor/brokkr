#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::corpus::{Class, DecodeCase, V1_DECODE, V1_ENCODE};

/// Every shipped decode corpus, oldest first, with its frozen fingerprint.
/// An entry never changes; a new version appends one.
const SHIPPED: &[(u32, &[DecodeCase], u64)] = &[(1, V1_DECODE, 2_924_730_332_039_850_327)];

struct Fnv(u64);

impl Fnv {
    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn len_bytes(&mut self, bytes: &[u8]) {
        self.bytes(&(bytes.len() as u64).to_le_bytes());
        self.bytes(bytes);
    }

    fn call(&mut self, call: Option<&str>) {
        match call {
            None => self.bytes(&[0]),
            Some(call) => {
                self.bytes(&[1]);
                self.len_bytes(call.as_bytes());
            }
        }
    }

    fn record(&mut self, record: &Record<'_>) {
        match *record {
            Record::Marker { ts, call, name } => {
                self.bytes(&[1]);
                self.bytes(&ts.to_le_bytes());
                self.call(call);
                self.len_bytes(name.as_bytes());
            }
            Record::Counter {
                ts,
                call,
                name,
                value,
            } => {
                self.bytes(&[2]);
                self.bytes(&ts.to_le_bytes());
                self.call(call);
                self.len_bytes(name.as_bytes());
                self.bytes(&value.to_le_bytes());
            }
            Record::Sealing {
                ts,
                call,
                name,
                value,
            } => {
                self.bytes(&[3]);
                self.bytes(&ts.to_le_bytes());
                self.call(Some(call));
                self.len_bytes(name.as_bytes());
                self.bytes(&value.to_le_bytes());
            }
            Record::Terminal {
                ts,
                call,
                end,
                drops,
            } => {
                self.bytes(&[4]);
                self.bytes(&ts.to_le_bytes());
                self.call(Some(call));
                self.len_bytes(end.name().as_bytes());
                self.bytes(&drops.to_le_bytes());
            }
        }
    }
}

fn fingerprint(corpus: &[DecodeCase]) -> u64 {
    let mut hash = Fnv(0xcbf2_9ce4_8422_2325);
    for case in corpus {
        hash.bytes(&[match case.class {
            Class::Accepted => 1,
            Class::Malformed => 2,
            Class::Extension => 3,
        }]);
        hash.len_bytes(case.body);
        match case.expect {
            Decoded::Blank => hash.bytes(&[1]),
            Decoded::Rejected => hash.bytes(&[2]),
            Decoded::Record(record) => {
                hash.bytes(&[3]);
                hash.record(&record);
            }
        }
    }
    hash.0
}

#[test]
fn shipped_corpora_are_frozen_and_the_versions_are_in_order() {
    for (index, (version, corpus, frozen)) in SHIPPED.iter().enumerate() {
        assert_eq!(*version as usize, index + 1, "versions count up from 1");
        assert_eq!(
            fingerprint(corpus),
            *frozen,
            "the shipped version {version} corpus changed"
        );
    }
    assert_eq!(SHIPPED.last().map(|s| s.0), Some(WIRE_VERSION));
}

/// The extension boundary as the decoder meets it: a UTF-8 body whose
/// trimmed line splits at its first space into a valid stamp and a payload
/// starting `%!`.
fn is_extension(body: &[u8]) -> bool {
    if body.contains(&b'\n') {
        return false;
    }
    std::str::from_utf8(body)
        .ok()
        .and_then(|line| line.trim().split_once(' '))
        .is_some_and(|(ts, payload)| ts.parse::<i64>().is_ok() && payload.starts_with("%!"))
}

/// Every shipped corpus holds under the current decoder: an accepted line
/// reads as it always did and a malformed one stays rejected. An extension
/// line reads as the first later version that assigns it says, and stays
/// rejected until one does. Only extension lines are marked as such.
#[test]
fn every_shipped_corpus_decodes_as_it_promises() {
    for (index, (version, corpus, _)) in SHIPPED.iter().enumerate() {
        for case in *corpus {
            let shown = String::from_utf8_lossy(case.body);
            // An extension line is unassigned (Extension) or assigned by
            // this version (Accepted), never malformed; nothing else is an
            // extension.
            let reserved = is_extension(case.body);
            assert!(
                if reserved {
                    case.class != Class::Malformed
                } else {
                    case.class != Class::Extension
                },
                "v{version}: {shown:?} is classed {:?}",
                case.class
            );
            let expect = match case.class {
                Class::Accepted | Class::Malformed => case.expect,
                Class::Extension => {
                    assert_eq!(case.expect, Decoded::Rejected, "v{version}: {shown:?}");
                    SHIPPED
                        .get(index + 1..)
                        .unwrap_or_default()
                        .iter()
                        .flat_map(|(_, later, _)| later.iter())
                        .find(|c| c.body == case.body && c.class == Class::Accepted)
                        .map_or(Decoded::Rejected, |c| c.expect)
                }
            };
            assert_eq!(decode(case.body), expect, "v{version}: {shown:?}");
        }
    }
}

/// Split an encoded line the way the reader frames it: exactly one newline,
/// at the end.
fn frame(line: &Line) -> &[u8] {
    let bytes = line.as_bytes();
    let (last, body) = bytes.split_last().expect("a line is never empty");
    assert_eq!(*last, b'\n');
    assert!(!body.contains(&b'\n'), "one line, one record");
    assert!(bytes.len() <= LINE_MAX);
    body
}

#[test]
fn the_encoder_writes_the_corpus_bytes_and_each_line_decodes_back() {
    for case in V1_ENCODE {
        let encoded = encode(&case.record);
        match (case.line, encoded) {
            (Some(expected), Ok(line)) => {
                assert_eq!(line.as_bytes(), expected, "{:?}", case.record);
                assert_eq!(decode(frame(&line)), Decoded::Record(case.record));
            }
            (None, Err(_)) => {}
            (expected, got) => panic!("{:?}: wanted {expected:?}, got {got:?}", case.record),
        }
    }
}

/// Every accepted decode case the encoder takes comes back unchanged.
#[test]
fn every_record_the_encoder_takes_round_trips() {
    for case in V1_DECODE {
        if let Decoded::Record(record) = case.expect
            && let Ok(line) = encode(&record)
        {
            assert_eq!(decode(frame(&line)), Decoded::Record(record));
        }
    }
}

#[test]
fn the_line_budget_counts_the_newline() {
    // "1 " + name + "\n"
    let fits = "n".repeat(LINE_MAX - 3);
    let over = "n".repeat(LINE_MAX - 2);
    let line = encode(&Record::Marker {
        ts: 1,
        call: None,
        name: &fits,
    })
    .unwrap();
    assert_eq!(line.as_bytes().len(), LINE_MAX);
    assert_eq!(
        encode(&Record::Marker {
            ts: 1,
            call: None,
            name: &over,
        })
        .unwrap_err(),
        Refused::TooLong
    );
}

#[test]
fn sealing_names_are_bounded_in_bytes_not_chars() {
    let edge = "\u{e9}".repeat(SEALING_NAME_MAX / 2);
    let long = format!("{edge}n");
    for (name, ok) in [(edge.as_str(), true), (long.as_str(), false)] {
        let line = format!("9 %a @@{name}=1");
        assert_eq!(
            matches!(decode(line.as_bytes()), Decoded::Record(_)),
            ok,
            "{name}"
        );
        let record = Record::Sealing {
            ts: 9,
            call: "a",
            name,
            value: 1,
        };
        assert_eq!(encode(&record).is_ok(), ok, "{name}");
    }
}

struct Script(Vec<std::io::Result<usize>>);

impl Write for Script {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        self.0.remove(0)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn emit_makes_one_write_and_names_its_outcome() {
    let line = encode(&Record::Marker {
        ts: 1,
        call: None,
        name: "m",
    })
    .unwrap();
    let whole = line.as_bytes().len();
    let outcome = |result: std::io::Result<usize>| {
        let mut writer = Script(vec![result]);
        let sent = emit(&mut writer, &line);
        assert!(writer.0.is_empty(), "exactly one write");
        sent
    };
    assert!(matches!(outcome(Ok(whole)), Sent::Whole));
    assert!(matches!(outcome(Ok(0)), Sent::Dropped));
    assert!(matches!(outcome(Ok(1)), Sent::Torn));
    assert!(matches!(
        outcome(Err(ErrorKind::WouldBlock.into())),
        Sent::Dropped
    ));
    assert!(matches!(
        outcome(Err(ErrorKind::Interrupted.into())),
        Sent::Dropped
    ));
    assert!(matches!(
        outcome(Err(ErrorKind::BrokenPipe.into())),
        Sent::Failed(_)
    ));
}
