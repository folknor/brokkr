//! Versioned pairing projections. The tuple layouts preserve the stored
//! bytes, including the JSON string inside a reset wrapper.
//!
//! The key leaves out the run's brokkr version, and with it whether the run
//! was imported from the retired typed history: a `legacy-` bench name is a
//! name like any other. So an imported run, always v1, pairs with a script
//! bench's v1 run when their names (after renames) and params agree, which is
//! what lets a rename continue an old history. A key is computed at insertion
//! and nothing imports any more, so a new tag could only go on future script
//! runs: it would leave the stored pairs and part those runs from the script
//! history too. `brokkr results --compare` names the difference instead.

use serde::{Deserialize, Serialize};

use super::document::{PairingClass, RunDocument};

macro_rules! tag {
    ($name:ident, $text:literal) => {
        #[derive(Serialize, Deserialize)]
        enum $name {
            #[serde(rename = $text)]
            Tag,
        }
        impl $name {
            const NAME: &str = $text;
        }
    };
}

tag!(V1, "bench-pair-v1");
tag!(V2, "bench-pair-v2");
tag!(V3, "bench-pair-v3");
tag!(V4, "bench-pair-v4");
tag!(V5, "bench-pair-v5");
#[derive(Serialize, Deserialize)]
enum Measured {
    #[serde(rename = "measured-child")]
    Tag,
}

type Params = Vec<(String, bool, Vec<(String, Option<String>)>)>;

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Layout {
    Timing(V1, String, String, Params),
    Profile(V2, PairingClass, String, String, Params),
    Child(V3, PairingClass, Measured, String, String, Params),
    Reset(V4, String, String),
    Stop(V5, String, String),
}

/// Unrecognized historical keys retain their exact identity. A reset or a
/// stop can still name its procedure when it wraps an opaque inner key.
pub(super) enum Key<'a> {
    Known(Known),
    Opaque(&'a str),
}

pub(super) struct Known(Layout);

impl<'a> Key<'a> {
    pub(super) fn decode(text: &'a str) -> Self {
        match serde_json::from_str(text) {
            Ok(layout) => Self::Known(Known(layout)),
            Err(_) => Self::Opaque(text),
        }
    }

    pub(super) fn algorithm(&self) -> Option<&'static str> {
        Some(match self {
            Self::Known(Known(Layout::Timing(..))) => V1::NAME,
            Self::Known(Known(Layout::Profile(..))) => V2::NAME,
            Self::Known(Known(Layout::Child(..))) => V3::NAME,
            Self::Known(Known(Layout::Reset(..))) => V4::NAME,
            Self::Known(Known(Layout::Stop(..))) => V5::NAME,
            Self::Opaque(_) => return None,
        })
    }

    /// The procedure of a stop wrapper, which is always the outermost.
    pub(super) fn stop(&self) -> Option<&str> {
        match self {
            Self::Known(Known(Layout::Stop(_, procedure, _))) => Some(procedure),
            _ => None,
        }
    }

    pub(super) fn rename(self, resolve: &impl Fn(&str) -> String) -> String {
        let layout = match self {
            Self::Known(Known(mut layout)) => {
                match &mut layout {
                    Layout::Timing(_, _, bench, _)
                    | Layout::Profile(_, _, _, bench, _)
                    | Layout::Child(_, _, _, _, bench, _) => *bench = resolve(bench),
                    Layout::Reset(_, _, inner) | Layout::Stop(_, _, inner) => {
                        *inner = Key::decode(inner).rename(resolve);
                    }
                }
                layout
            }
            Self::Opaque(text) => return text.to_owned(),
        };
        encode(&layout)
    }

    pub(super) fn class(&self) -> Option<(PairingClass, bool)> {
        Some(match self {
            Self::Known(Known(Layout::Timing(..))) => (PairingClass::Timing, false),
            Self::Known(Known(Layout::Profile(_, class, ..))) => (*class, false),
            Self::Known(Known(Layout::Child(_, class, ..))) => (*class, true),
            Self::Known(Known(Layout::Reset(_, _, inner) | Layout::Stop(_, _, inner))) => {
                // The quoted JSON grows with each wrapper, including the
                // escaped delimiters of all nested keys.
                return Key::decode(inner).class();
            }
            _ => return None,
        })
    }

    pub(super) fn describe(&self) -> String {
        if let Self::Known(Known(Layout::Reset(_, procedure, inner))) = self {
            return format!("{}, reset {procedure}", Key::decode(inner).describe());
        }
        // What was measured, not how a stop was timed: `stop` says that.
        if let Self::Known(Known(Layout::Stop(_, _, inner))) = self {
            return Key::decode(inner).describe();
        }
        match self.class() {
            Some((class, true)) => format!("{} on a measured child", class.name()),
            Some((class, false)) => class.name().to_owned(),
            None => "(opaque historical key)".to_owned(),
        }
    }
}

fn encode(layout: &Layout) -> String {
    // The layouts contain only strings, booleans, tuples, arrays and null.
    serde_json::to_string(layout).unwrap_or_else(|_| unreachable!("pairing tuple cannot fail"))
}

pub(super) fn for_run(run: &RunDocument) -> String {
    let project = run.project.clone();
    let bench = run.bench.clone();
    let params = run
        .params
        .iter()
        .map(|(name, param)| {
            let values = param
                .values
                .iter()
                .map(|v| (v.key.clone(), v.digest.clone()))
                .collect();
            (name.clone(), param.many, values)
        })
        .collect();
    let class = run.pairing_class();
    let layout = if run.child_measured() {
        Layout::Child(V3::Tag, class, Measured::Tag, project, bench, params)
    } else if class == PairingClass::Timing {
        Layout::Timing(V1::Tag, project, bench, params)
    } else {
        Layout::Profile(V2::Tag, class, project, bench, params)
    };
    let mut key = encode(&layout);
    if let Some(procedure) = run.reset_procedure() {
        key = encode(&Layout::Reset(V4::Tag, procedure.to_owned(), key));
    }
    if let Some(procedure) = run.stop_procedure() {
        key = encode(&Layout::Stop(V5::Tag, procedure.to_owned(), key));
    }
    key
}

/// `key` without its stop wrapper: what it would be had its stops recorded
/// no procedure. Two keys equal this way differ in nothing but how their
/// stopped walls were ended.
pub fn without_stop_procedure(key: &str) -> String {
    match Key::decode(key) {
        Key::Known(Known(Layout::Stop(_, _, inner))) => inner,
        Key::Known(_) | Key::Opaque(_) => key.to_owned(),
    }
}
