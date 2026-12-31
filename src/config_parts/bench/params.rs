//! Param declarations, the `[bench_params]` sets they compose from and the
//! `from` references between them.

use super::domain::{Domain, check_choices, check_default, integer_domain, number_domain};
use super::is_bench_name;
use crate::error::DevError;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// The param name brokkr keeps for itself: every bench's `--help`. A bench's
/// params follow its name on the command line and brokkr's own options precede
/// it, so this is the whole set of names a param cannot take.
pub const RESERVED_PARAM_NAMES: &[&str] = &["help"];

/// One param declaration, from a bench's `params` or a `[bench_params]` set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub help: Option<String>,
    /// What values the param takes: exactly one declaration says so.
    pub domain: Domain,
    /// The value used when the command line gives none, in the syntax the
    /// command line takes.
    pub default: Option<String>,
    /// `default_only = true`: absent from the command line, a `from` param
    /// binds the one key its table holds, and is refused, naming the keys,
    /// when it holds none or several. Never beside `default` or `required`.
    pub default_only: bool,
    /// A collection: one sample binds the whole list of values.
    pub many: bool,
    /// Whether a value is a list split on `,` (the default). `split = false`
    /// takes each occurrence, and the default, as one item, so a value may
    /// hold a `,`; only the comma tokenizing changes, so `all` and a range
    /// keep their meaning per item.
    pub split: bool,
    /// The command line must give it: its absence is refused when the bench
    /// binds, before anything is built. Never beside a `default`.
    pub required: bool,
    /// Where the declaration came from.
    pub origin: ParamOrigin,
}

impl Param {
    /// The config table whose keys are the param's values; `None` for a
    /// plain param.
    pub fn from(&self) -> Option<&FromPath> {
        match &self.domain {
            Domain::From(path) => Some(path),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamOrigin {
    /// The bench's own `params`.
    Bench,
    /// The `[bench_params]` set of this name.
    Set(String),
}

/// A parsed `from` path: dot-separated segments, each a literal key or a
/// whole-segment `{param}` reference to another param's chosen key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromPath {
    pub segments: Vec<FromSegment>,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromSegment {
    Key(String),
    Param(String),
}

impl FromPath {
    /// The path as written.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The params this path references, in path order.
    pub fn references(&self) -> impl Iterator<Item = &str> {
        self.segments.iter().filter_map(|s| match s {
            FromSegment::Param(name) => Some(name.as_str()),
            FromSegment::Key(_) => None,
        })
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut segments = Vec::new();
        for segment in text.split('.') {
            if segment.is_empty() {
                return Err("has an empty segment".into());
            }
            let parsed = match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(name) => {
                    if !is_param_name(name) {
                        return Err(format!("references {{{name}}}, which is not a param name"));
                    }
                    FromSegment::Param(name.to_owned())
                }
                None if segment.contains(['{', '}']) => {
                    return Err(format!(
                        "segment {segment:?} mixes a {{param}} reference with other text; \
                         a reference is a whole segment"
                    ));
                }
                None => FromSegment::Key(segment.to_owned()),
            };
            segments.push(parsed);
        }
        Ok(Self {
            segments,
            text: text.to_owned(),
        })
    }
}

/// A param name: also its `--NAME` flag, so lowercase, starting with a
/// letter, then letters, digits, `_` or `-`. A hotpath stage name follows
/// the same grammar.
pub fn is_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParam {
    help: Option<String>,
    from: Option<String>,
    choices: Option<Vec<String>>,
    #[serde(default)]
    validated: bool,
    #[serde(default)]
    free: bool,
    integer: Option<String>,
    #[serde(default)]
    number: bool,
    #[serde(default)]
    bbox: bool,
    min: Option<toml::Value>,
    max: Option<toml::Value>,
    default: Option<String>,
    #[serde(default)]
    default_only: bool,
    #[serde(default)]
    many: bool,
    split: Option<bool>,
    #[serde(default)]
    required: bool,
}

pub(super) fn parse_sets(
    table: &toml::Table,
) -> Result<BTreeMap<String, BTreeMap<String, Param>>, DevError> {
    let Some(value) = table.get("bench_params") else {
        return Ok(BTreeMap::new());
    };
    let sets = value.as_table().ok_or_else(|| {
        DevError::Config("bench_params must be a table of [bench_params.NAME] sets".into())
    })?;
    let mut out = BTreeMap::new();
    for (set, value) in sets {
        let at = format!("[bench_params.{set}]");
        if !is_bench_name(set) {
            return Err(DevError::Config(format!(
                "{at}: a set name is letters, digits, '_' and '-', not starting with '-'"
            )));
        }
        let params = value.as_table().ok_or_else(|| {
            DevError::Config(format!("{at} must be a table of param declarations"))
        })?;
        let mut parsed = BTreeMap::new();
        for (param, decl) in params {
            let declared = parse_param(
                &format!("{at} {param}"),
                param,
                decl,
                ParamOrigin::Set(set.clone()),
            )
            .map_err(DevError::Config)?;
            parsed.insert(param.clone(), declared);
        }
        out.insert(set.clone(), parsed);
    }
    Ok(out)
}

/// Parse one declaration. `at` names it in errors.
fn parse_param(
    at: &str,
    name: &str,
    value: &toml::Value,
    origin: ParamOrigin,
) -> Result<Param, String> {
    if !is_param_name(name) {
        return Err(format!(
            "{at}: a param name is its --flag: lowercase, starting with a letter, then \
             letters, digits, '_' or '-'"
        ));
    }
    if RESERVED_PARAM_NAMES.contains(&name) {
        return Err(format!(
            "{at}: '{name}' is reserved: every bench takes --{name} from brokkr"
        ));
    }
    let raw: RawParam = value
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| format!("{at}: {e}"))?;
    let declared = [
        raw.from.is_some().then_some("from"),
        raw.choices.is_some().then_some("choices"),
        raw.validated.then_some("validated"),
        raw.free.then_some("free"),
        raw.integer.is_some().then_some("integer"),
        raw.number.then_some("number"),
        raw.bbox.then_some("bbox"),
    ];
    let declared: Vec<&str> = declared.into_iter().flatten().collect();
    match declared.as_slice() {
        [] => {
            return Err(format!(
                "{at}: declares no domain - give from (a config table's keys), choices (a list \
                 of values), integer = \"u32\" (or another width), number = true, bbox = true, \
                 validated = true (the script's validate() checks it) or free = true (any \
                 value, unchecked)"
            ));
        }
        [_] => {}
        several => {
            return Err(format!(
                "{at}: declares {}, which exclude each other - a param has one domain",
                several.join(" and ")
            ));
        }
    }
    let split = typed_shape(at, &raw)?;
    let domain = if let Some(width) = raw.integer.as_deref() {
        Domain::Integer(integer_domain(
            at,
            width,
            raw.min.as_ref(),
            raw.max.as_ref(),
        )?)
    } else if raw.number {
        number_domain(at, raw.min.as_ref(), raw.max.as_ref())?
    } else if raw.bbox {
        Domain::Bbox
    } else if let Some(text) = raw.from.as_deref() {
        Domain::From(FromPath::parse(text).map_err(|e| format!("{at}: from {text:?} {e}"))?)
    } else if let Some(choices) = raw.choices {
        check_choices(at, &choices, raw.many, split)?;
        Domain::Choices(choices)
    } else if raw.validated {
        Domain::Validated
    } else {
        Domain::Free
    };
    if let Some(default) = raw.default.as_deref().filter(|d| !d.trim().is_empty()) {
        check_default(at, &domain, default, split)?;
    }
    if raw.default.as_deref().is_some_and(|d| d.trim().is_empty()) {
        return Err(format!(
            "{at}: default is blank - give a value or remove the key"
        ));
    }
    if raw.required && raw.default.is_some() {
        return Err(format!(
            "{at}: required and default exclude each other - a param with a default is never \
             absent; remove one"
        ));
    }
    if raw.default_only {
        check_default_only(at, &domain, raw.many, raw.default.is_some(), raw.required)?;
    }
    Ok(Param {
        help: raw.help,
        domain,
        default: raw.default,
        default_only: raw.default_only,
        many: raw.many,
        split,
        required: raw.required,
        origin,
    })
}

/// Whether the param splits its values, and the typed keys' placement: a
/// bbox's own commas separate its coordinates, so it takes each occurrence
/// whole and refuses `split = true`; `min` and `max` only on `integer` or
/// `number`, never silently ignored.
fn typed_shape(at: &str, raw: &RawParam) -> Result<bool, String> {
    if raw.bbox && raw.split == Some(true) {
        return Err(format!(
            "{at}: a bbox holds commas, so it is never split; remove split = true"
        ));
    }
    if (raw.min.is_some() || raw.max.is_some()) && raw.integer.is_none() && !raw.number {
        return Err(format!(
            "{at}: min and max bound an integer or number param; this one is neither"
        ));
    }
    Ok(raw.split.unwrap_or(!raw.bbox))
}

/// `default_only` on a scalar `from` param with neither `default` nor
/// `required`, the only shape whose absence it can fill with one key.
fn check_default_only(
    at: &str,
    domain: &Domain,
    many: bool,
    default: bool,
    required: bool,
) -> Result<(), String> {
    let clash = if !matches!(domain, Domain::From(_)) {
        "default_only takes the one key of a `from` table; this param has no from"
    } else if many {
        "default_only binds one key, and a `many` param binds a collection"
    } else if default {
        "default_only and default exclude each other - remove one"
    } else if required {
        "default_only and required exclude each other - a defaulted param is never absent"
    } else {
        return Ok(());
    };
    Err(format!("{at}: {clash}"))
}

/// Compose a bench's params: each used set's in turn, then the bench's own,
/// which replace a set's whole. Two sets declaring one param the bench does
/// not declare itself are refused: neither order is something the config says.
pub(super) fn effective_params(
    uses: &[String],
    own: BTreeMap<String, toml::Value>,
    sets: &BTreeMap<String, BTreeMap<String, Param>>,
) -> Result<BTreeMap<String, Param>, String> {
    let mut out: BTreeMap<String, Param> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for set in uses {
        if !seen.insert(set.as_str()) {
            return Err(format!("uses lists {set:?} twice"));
        }
        let params = sets.get(set).ok_or_else(|| {
            let known: Vec<&str> = sets.keys().map(String::as_str).collect();
            let known = if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            };
            format!("uses {set:?}, which is not a [bench_params] set (defined: {known})")
        })?;
        for (name, param) in params {
            if own.contains_key(name) {
                continue;
            }
            if let Some(previous) = out.get(name)
                && let ParamOrigin::Set(other) = &previous.origin
            {
                return Err(format!(
                    "param {name:?} is declared by both used sets {other:?} and {set:?}; \
                     declare it in the bench to choose"
                ));
            }
            out.insert(name.clone(), param.clone());
        }
    }
    for (name, decl) in own {
        let param = parse_param(&format!("params.{name}"), &name, &decl, ParamOrigin::Bench)?;
        out.insert(name, param);
    }
    Ok(out)
}

/// The static half of the `from` rules, on the effective params: every
/// `{param}` names a param of this bench, none names a collection, and the
/// references form no cycle.
pub(super) fn check_references(params: &BTreeMap<String, Param>) -> Result<(), String> {
    for (name, param) in params {
        let Some(from) = param.from() else { continue };
        for reference in from.references() {
            let Some(target) = params.get(reference) else {
                return Err(format!(
                    "param {name:?}: from {:?} references {{{reference}}}, which is not a param \
                     of this bench",
                    from.as_str()
                ));
            };
            if target.many {
                return Err(format!(
                    "param {name:?}: from {:?} references {{{reference}}}, a collection \
                     (many = true); a path can only take one key",
                    from.as_str()
                ));
            }
        }
    }
    // Hand-authored benches have short dependency chains. Accept stack use
    // proportional to chain length to keep the cycle traversal simple.
    // Depth-first, three colours: a reference back onto the current path is a
    // cycle, reported along that path.
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for start in params.keys() {
        let mut path: Vec<&str> = Vec::new();
        visit(start, params, &mut path, &mut done)?;
    }
    Ok(())
}

fn visit<'a>(
    name: &'a str,
    params: &'a BTreeMap<String, Param>,
    path: &mut Vec<&'a str>,
    done: &mut BTreeSet<&'a str>,
) -> Result<(), String> {
    if done.contains(name) {
        return Ok(());
    }
    if let Some(at) = path.iter().position(|p| *p == name) {
        let mut cycle: Vec<&str> = path[at..].to_vec();
        cycle.push(name);
        return Err(format!(
            "params reference each other in a cycle: {}",
            cycle.join(" -> ")
        ));
    }
    path.push(name);
    if let Some(from) = params.get(name).and_then(Param::from) {
        for reference in from.references() {
            if let Some((key, _)) = params.get_key_value(reference) {
                visit(key, params, path, done)?;
            }
        }
    }
    path.pop();
    done.insert(name);
    Ok(())
}
