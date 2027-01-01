//! What the integration target's crate attributes say before expansion.
//! Only a conjunction of declared package features has a Cargo equivalent.

use super::{BTreeSet, CargoPackage, Unit};
use crate::cargo::metadata::CargoTarget;
use crate::check_cmd::harness::ManifestHarness;
use crate::fs_probe::{LeafSymlinks, read_regular};
use crate::test_code::cfg::{Pred, Truth, cfg_pred, conditional_metas, is_named};
use std::path::Path;

pub(super) enum Root {
    Unknown,
    Custom,
    Empty,
    Ordinary,
    Gated {
        predicate: Pred,
        advice: String,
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
        return Root::Unknown;
    };
    if manifest.disabled("test", &unit.target) {
        return Root::Custom;
    }
    let Some(target) = package
        .targets
        .iter()
        .find(|t| t.name == unit.target && t.kind.iter().any(|k| k == "test"))
    else {
        return Root::Unknown;
    };
    let Some(file) = read(&target.src_path).and_then(|s| syn::parse_file(&s).ok()) else {
        return Root::Unknown;
    };
    classify(&file, package, target)
}

fn classify(file: &syn::File, package: &CargoPackage, target: &CargoTarget) -> Root {
    let mut gates = Vec::new();
    let mut conditional = false;
    for attr in &file.attrs {
        if is_named(attr.path(), "cfg") {
            let Some(pred) = cfg_pred(&attr.meta) else {
                return Root::Unknown;
            };
            gates.push(pred);
        }
    }
    for (meta, guards) in conditional_metas(&file.attrs) {
        if is_named(meta.path(), "cfg") {
            let Some(pred) = cfg_pred(&meta) else {
                return Root::Unknown;
            };
            conditional = true;
            gates.push(Pred::Any(vec![
                Pred::Not(Box::new(Pred::All(guards))),
                pred,
            ]));
        }
    }
    if file.items.is_empty() {
        return Root::Empty;
    }
    if gates.is_empty() {
        return Root::Ordinary;
    }
    let predicate = Pred::All(gates);
    let mut names = BTreeSet::new();
    let exact = requirements(&predicate, &mut names);
    let uncovered = names
        .iter()
        .any(|n| !target.required_features.contains(n) && package.features.contains_key(n));
    let advice = if exact && !names.is_empty() {
        names.extend(target.required_features.iter().cloned());
        if names.iter().all(|n| package.features.contains_key(n)) {
            format!(
                "required-features = {:?}",
                names.into_iter().collect::<Vec<_>>()
            )
        } else {
            "feature outside package declarations".into()
        }
    } else {
        let mut reasons = BTreeSet::new();
        if conditional {
            reasons.insert("conditional cfg_attr");
        }
        describe(&predicate, &mut reasons);
        let mut label = reasons.into_iter().collect::<Vec<_>>().join(", ");
        if !names.is_empty() {
            label.push_str(&format!(" with {names:?}"));
        }
        label
    };
    Root::Gated {
        predicate,
        advice,
        uncovered,
    }
}

// Visit all conjuncts even when a platform condition already rules out
// equivalence. A positive feature can still prove the target is disabled.
fn requirements(pred: &Pred, names: &mut BTreeSet<String>) -> bool {
    match pred {
        Pred::Feature(name) => {
            names.insert(name.clone());
            true
        }
        Pred::All(parts) => {
            let mut exact = true;
            for part in parts {
                exact &= requirements(part, names);
            }
            exact
        }
        _ => false,
    }
}

fn describe(pred: &Pred, reasons: &mut BTreeSet<&'static str>) {
    let reason = match pred {
        Pred::All(parts) => {
            for part in parts {
                describe(part, reasons);
            }
            return;
        }
        Pred::Any(parts) if parts.is_empty() => "always off",
        Pred::Any(_) => "alternatives",
        Pred::Not(_) => "negative cfg",
        Pred::Bool(_) => "constant cfg",
        Pred::Other | Pred::Test => "platform or other cfg",
        Pred::Feature(_) => return,
    };
    reasons.insert(reason);
}

impl Root {
    pub(super) fn finding(&self, unit: &Unit) -> Result<bool, &'static str> {
        match self {
            Self::Unknown => Err("unreadable or unparsed"),
            Self::Custom => Err("custom harness"),
            Self::Empty => Ok(true),
            Self::Ordinary => Ok(false),
            Self::Gated { predicate, .. } => {
                match predicate.evaluate(true, &|name| {
                    if unit.features.iter().any(|f| f == name) {
                        Truth::True
                    } else {
                        Truth::False
                    }
                }) {
                    Truth::False => Ok(true),
                    Truth::True => Ok(false),
                    Truth::Unknown => Err("platform or other unresolved cfg"),
                }
            }
        }
    }
}
