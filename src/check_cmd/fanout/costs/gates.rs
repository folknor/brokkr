//! Crate gates and gates on every top-level item, before expansion.
//! Cargo's feature set describes a plan, not all cfgs rustc will see.

use super::{BTreeSet, CargoPackage, Unit};
use crate::check_cmd::harness::ManifestHarness;
use crate::fs_probe::{LeafSymlinks, read_regular};
use crate::test_code::cfg::{Pred, Truth, cfg_pred, conditional_metas, is_named};
use std::path::Path;

pub(super) enum Root {
    Unknown(&'static str),
    Itemless,
    Ordinary,
    Gated {
        predicate: Pred,
        label: String,
        features: BTreeSet<String>,
        uncovered: bool,
    },
}

fn read(path: &str) -> Option<String> {
    let bytes = read_regular(Path::new(path), LeafSymlinks::Follow, 8 * 1024 * 1024).ok()??;
    String::from_utf8(bytes).ok()
}

pub(super) fn manifest(package: &CargoPackage) -> Option<ManifestHarness> {
    ManifestHarness::parse(&read(&package.manifest_path)?).ok()
}

pub(super) fn inspect(
    package: &CargoPackage,
    unit: &Unit,
    manifest: Option<&ManifestHarness>,
) -> Root {
    let Some(manifest) = manifest else {
        return Root::Unknown("unreadable manifest");
    };
    if manifest.disabled("test", &unit.target) {
        return Root::Unknown("custom harness");
    }
    let Some(target) = package
        .targets
        .iter()
        .find(|t| t.name == unit.target && t.kind.iter().any(|k| k == "test"))
    else {
        return Root::Unknown("missing target metadata");
    };
    let Some(file) = read(&target.src_path).and_then(|s| syn::parse_file(&s).ok()) else {
        return Root::Unknown("unreadable or unparsed source");
    };
    if file.items.is_empty() {
        return Root::Itemless;
    }
    let mut reasons = BTreeSet::new();
    let Some(mut gates) = predicates(&file.attrs, &mut reasons) else {
        return Root::Unknown("unparsed cfg");
    };
    // A single ungated item puts item-level exclusion outside this scan.
    let mut items = Vec::new();
    let mut item_reasons = BTreeSet::new();
    for item in &file.items {
        let Some(parts) = predicates(crate::test_code::item_attrs(item), &mut item_reasons) else {
            return Root::Unknown("unparsed item cfg");
        };
        if parts.is_empty() {
            items.clear();
            break;
        }
        items.push(Pred::All(parts));
    }
    if !items.is_empty() {
        reasons.extend(item_reasons);
        reasons.insert("item gates");
        gates.push(if items.len() == 1 {
            items.remove(0)
        } else {
            Pred::Any(items)
        });
    }
    if gates.is_empty() {
        return Root::Ordinary;
    }
    let predicate = Pred::All(gates);
    let mut features = BTreeSet::new();
    describe(&predicate, &mut reasons, &mut features);
    let uncovered = features
        .iter()
        .any(|n| !target.required_features.contains(n) && package.features.contains_key(n));
    if features.iter().any(|n| !package.features.contains_key(n)) {
        reasons.insert("undeclared feature");
    }
    Root::Gated {
        predicate,
        label: reasons.into_iter().collect::<Vec<_>>().join(", "),
        features,
        uncovered,
    }
}

fn predicates(attrs: &[syn::Attribute], reasons: &mut BTreeSet<&'static str>) -> Option<Vec<Pred>> {
    let mut gates = Vec::new();
    for attr in attrs {
        if is_named(attr.path(), "cfg") {
            gates.push(cfg_pred(&attr.meta)?);
        }
    }
    for (meta, guards) in conditional_metas(attrs) {
        if is_named(meta.path(), "cfg") {
            reasons.insert("conditional cfg_attr");
            gates.push(Pred::Any(vec![
                Pred::Not(Box::new(Pred::All(guards))),
                cfg_pred(&meta)?,
            ]));
        }
    }
    Some(gates)
}

// Only name features individually required by the conjunction.
fn describe(pred: &Pred, reasons: &mut BTreeSet<&'static str>, features: &mut BTreeSet<String>) {
    let reason = match pred {
        Pred::All(parts) => {
            for part in parts {
                describe(part, reasons, features);
            }
            return;
        }
        Pred::Any(parts) if parts.is_empty() => "always off",
        Pred::Any(_) => "alternatives",
        Pred::Not(_) => "negative cfg",
        Pred::Bool(_) => "constant cfg",
        Pred::Other => "platform or other cfg",
        Pred::Test => return,
        Pred::Feature(name) => {
            features.insert(name.clone());
            return;
        }
    };
    reasons.insert(reason);
}

impl Root {
    pub(super) fn finding(&self, unit: &Unit) -> Result<bool, &'static str> {
        match self {
            Self::Unknown(reason) => Err(reason),
            Self::Itemless => Ok(true),
            Self::Ordinary => Ok(false),
            Self::Gated { predicate, .. } => match predicate.evaluate(true, &|name| {
                if unit.features.iter().any(|f| f == name) {
                    Truth::True
                } else {
                    Truth::False
                }
            }) {
                Truth::False => Ok(true),
                Truth::True => Ok(false),
                Truth::Unknown => Err("unresolved cfg"),
            },
        }
    }
}
