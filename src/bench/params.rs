//! A bench's params: read from the tokens after NAME, bound against the
//! resolved view (`super::view`) in dependency order, their files digested
//! in preflight, and handed on as the document's `params`, the iteration's
//! inputs and `bench(params, keys)`'s arguments (`docs/brokkr.toml.bench.md`,
//! Binding params).
//!
//! Every refusal here needs the command line or the resolved config, so it
//! happens when a bench runs, never at load: what a declaration alone can
//! refuse was refused when the config loaded.
//!
//! A param's values are every occurrence on the command line (else its
//! `default`), each split on `,` unless the param sets `split = false`. A `many` param binds them all as one
//! collection; any other param given several fans out, one arm per value,
//! and [`bind`] returns every arm, dependents resolved per parent binding.
//! Every refusal across every arm is collected before any is returned, so
//! one invocation is refused whole or not at all. Only passing the arm limit
//! an invocation sets ([`Given::limit_arms`]) ends the binding early.

use crate::output::ConsoleSession;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::lua;
use super::view::{self, FileNode, Segments, View};
use crate::config::ConfigSources;
use crate::config::bench::{Bench, Domain, FromSegment, Param};
use crate::error::DevError;
use crate::preflight::{self, PathDigest, TreeDigestVersion, Xxh128};
use brokkr_bench_store as store;

/// What the command line gave after NAME.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Given {
    /// `--help` or `-h` stood where a param's name could.
    pub(crate) help: bool,
    /// Each param's occurrences, in command-line order.
    values: BTreeMap<String, Vec<String>>,
    /// The most arms these may fan out to.
    arm_limit: Option<ArmLimit>,
}

/// The most arms an invocation can take, and why, worded to end a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArmLimit {
    most: usize,
    why: String,
}

impl ArmLimit {
    fn refusal(&self, bench: &str, name: &str) -> Refusal {
        Refusal {
            message: format!(
                "bench {bench}: its params fan out to more than {} at --{name}: {}",
                crate::output::count(self.most, "arm"),
                self.why
            ),
            source: Source::Given,
        }
    }
}

impl Given {
    /// Refuse more than `most` arms while they are being bound, before the
    /// rest of a fan-out that multiplies is laid out in memory.
    pub(crate) fn limit_arms(&mut self, most: usize, why: String) {
        self.arm_limit = Some(ArmLimit { most, why });
    }

    /// Whether the command line gave `name`.
    pub(crate) fn gives(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    /// Every param the command line gave, by name.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }
}

/// Read the tokens after NAME: `--NAME VALUE` or `--NAME=VALUE`, a param as
/// often as it is given; `--help` or `-h` wherever a param's name could
/// stand. A token taken as a value is data, whatever it looks like.
pub(crate) fn parse(bench: &Bench, tokens: &[String]) -> Result<Given, DevError> {
    let usage = |why: String| DevError::Usage(format!("bench {}: {why}", bench.name));
    let mut given = Given::default();
    let mut tokens = tokens.iter();
    while let Some(token) = tokens.next() {
        if token == "--help" || token == "-h" {
            given.help = true;
            continue;
        }
        let Some(flag) = token.strip_prefix("--").filter(|f| !f.is_empty()) else {
            return Err(usage(format!(
                "{token:?} is not a param: a param is --NAME VALUE, and brokkr's own options go \
                 before the bench's name"
            )));
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (flag, None),
        };
        if !bench.params.contains_key(name) {
            return Err(usage(format!(
                "no param --{name}; {}",
                if bench.params.is_empty() {
                    "it declares none".to_owned()
                } else {
                    format!(
                        "its params: {}",
                        bench
                            .params
                            .keys()
                            .map(|p| format!("--{p}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            )));
        }
        let value = match inline {
            Some(value) => value,
            None => tokens
                .next()
                .cloned()
                .ok_or_else(|| usage(format!("--{name} needs a value")))?,
        };
        // A blank value is refused when it binds, beside every other
        // refusal of the invocation.
        given.values.entry(name.to_owned()).or_default().push(value);
    }
    Ok(given)
}

/// One item of a param's values, before it meets its table.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Key(String),
    /// A `from` param's `all`: every key of its table.
    All,
    /// A `from` collection's `LO..HI`, both ends canonical decimals.
    Range {
        lo: u64,
        hi: u64,
    },
}

/// Whether `key` is a canonical decimal: digits only, no sign, no leading
/// zero (`0` itself is one).
pub(crate) fn canonical_decimal(key: &str) -> bool {
    !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_digit())
        && (key == "0" || !key.starts_with('0'))
}

/// A table's keys in key order: numeric when every key is a canonical
/// decimal (by length, then digits, so no key is too long to order), byte
/// order otherwise. `all` expands in this order, and every key list brokkr
/// prints uses it.
pub(crate) fn key_order(table: &toml::Table) -> Vec<String> {
    let mut keys: Vec<String> = table.keys().cloned().collect();
    if keys.iter().all(|k| canonical_decimal(k)) {
        keys.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    } else {
        keys.sort_unstable();
    }
    keys
}

/// Split a param's occurrences into items. What a value means depends on
/// the param: `all` is every key only for a `from` param (a plain param's
/// `all` is the string), and `..` is a range only for a `from` collection (a
/// plain collection has no keys to range over, and any other param's `..` is
/// part of its key).
fn items(param: &Param, raw: &[String]) -> Result<Vec<Item>, String> {
    let mut items = Vec::new();
    for occurrence in raw {
        if occurrence.trim().is_empty() {
            return Err("is blank: give a value".into());
        }
        // An unsplit param takes the occurrence whole, commas and all.
        let pieces: Vec<&str> = if param.split {
            occurrence.split(',').collect()
        } else {
            vec![occurrence.as_str()]
        };
        for item in pieces {
            if item.trim().is_empty() {
                return Err("has a blank item: every value between commas must be given".into());
            }
            if param.from().is_some() && item == "all" {
                items.push(Item::All);
            } else if param.many && item.contains("..") {
                if param.from().is_none() {
                    // The config loader already excludes these strings from
                    // collection choices, including choices used as defaults.
                    return Err(format!(
                        "holds the range {item:?}, which only a collection with a `from` path \
                         takes: a plain collection has no keys to range over"
                    ));
                }
                let (lo, hi) = item.split_once("..").unwrap_or((item, ""));
                if !canonical_decimal(lo) || !canonical_decimal(hi) {
                    return Err(format!(
                        "holds the range {item:?}, whose ends must be decimal keys with no sign \
                         or leading zero (LO..HI)"
                    ));
                }
                let (Ok(lo), Ok(hi)) = (lo.parse::<u64>(), hi.parse::<u64>()) else {
                    return Err(format!(
                        "holds the range {item:?}, whose ends must be at most {}",
                        u64::MAX
                    ));
                };
                if lo > hi {
                    return Err(format!("holds the range {item:?}, which runs backwards"));
                }
                items.push(Item::Range { lo, hi });
            } else {
                items.push(Item::Key(item.to_owned()));
            }
        }
    }
    if items.len() > 1 && items.contains(&Item::All) {
        return Err("gives `all` beside other values; `all` already names every key".into());
    }
    Ok(items)
}

/// The keys `items` select from `table` (at `path`), in item order, ranges
/// ascending in place and `all` in key order; a key that is not there is
/// refused, every missing one named.
fn select(
    table: &toml::Table,
    path: &[String],
    items: &[Item],
    view: &View,
) -> Result<Vec<String>, Why> {
    let mut keys = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for item in items {
        match item {
            Item::Key(key) if table.contains_key(key) => keys.push(key.clone()),
            Item::Key(key) => missing.push(format!("{key:?}")),
            Item::All => keys.extend(key_order(table)),
            Item::Range { lo, hi } => {
                let mut present: Vec<u64> = table
                    .keys()
                    .filter(|k| canonical_decimal(k))
                    .filter_map(|k| k.parse::<u64>().ok())
                    .filter(|k| (lo..=hi).contains(&k))
                    .collect();
                present.sort_unstable();
                let width = u128::from(*hi) - u128::from(*lo) + 1;
                let found = u128::try_from(present.len()).unwrap_or(u128::MAX);
                if found == width {
                    keys.extend(present.iter().map(u64::to_string));
                    continue;
                }
                // The gaps, from the keys that are there: never a walk over
                // the whole range, which may be 2^64 wide.
                const SHOWN: usize = 5;
                let mut gaps = Vec::new();
                let mut next = u128::from(*lo);
                for key in present
                    .iter()
                    .map(|k| u128::from(*k))
                    .chain([u128::from(*hi) + 1])
                {
                    while next < key && gaps.len() < SHOWN {
                        gaps.push(next.to_string());
                        next += 1;
                    }
                    if gaps.len() == SHOWN {
                        break;
                    }
                    next = key + 1;
                }
                let more = width - found - u128::try_from(gaps.len()).unwrap_or(0);
                let mut shown = gaps.join(", ");
                if more > 0 {
                    shown.push_str(&format!(" and {more} more"));
                }
                missing.push(format!("{lo}..{hi} (lacking {shown})"));
            }
        }
    }
    if !missing.is_empty() {
        let one = missing.len() == 1;
        return Err(match view.host_of(path) {
            Some(host) => Why::host(format!(
                "selects {}, but {host} has no such {} under {} ({})",
                missing.join(", "),
                if one { "key" } else { "keys" },
                view::shown(path),
                view.host_keys(&keys_of(table))
            )),
            None => Why::from(format!(
                "selects {}, not {} under {} (valid: {})",
                missing.join(", "),
                if one { "a key" } else { "keys" },
                view::shown(path),
                keys_of(table)
            )),
        });
    }
    refuse_duplicates(&keys)?;
    Ok(keys)
}

/// Why a value was refused, and whether the refusal is that this host's view
/// has no such key or table: then a default's refusal carries no advice, as
/// neither giving the flag nor fixing the default is sure to help where the
/// host's config holds nothing to select (the keys it does hold are named).
struct Why {
    text: String,
    host: bool,
}

impl Why {
    fn host(text: String) -> Self {
        Why { text, host: true }
    }
}

impl From<String> for Why {
    fn from(text: String) -> Self {
        Why { text, host: false }
    }
}

fn refuse_duplicates(keys: &[String]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for key in keys {
        if !seen.insert(key.as_str()) {
            return Err(format!("selects {key:?} twice"));
        }
    }
    Ok(())
}

/// The params in an order where every `{param}` a `from` path references
/// comes before the param naming it. Load refused cycles.
fn order(bench: &Bench) -> Vec<&str> {
    fn visit<'a>(
        name: &'a str,
        params: &'a BTreeMap<String, Param>,
        done: &mut BTreeSet<&'a str>,
        out: &mut Vec<&'a str>,
    ) {
        if !done.insert(name) {
            return;
        }
        if let Some(from) = params.get(name).and_then(Param::from) {
            for reference in from.references() {
                if let Some((key, _)) = params.get_key_value(reference) {
                    visit(key, params, done, out);
                }
            }
        }
        out.push(name);
    }
    let mut done = BTreeSet::new();
    let mut out = Vec::new();
    for name in bench.params.keys() {
        visit(name, &bench.params, &mut done, &mut out);
    }
    out
}

/// One bound param.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Binding {
    many: bool,
    /// The `from` path with every `{param}` substituted; `None` for a plain
    /// param.
    from: Option<Segments>,
    values: Vec<BoundValue>,
}

#[derive(Debug, Clone, PartialEq)]
struct BoundValue {
    key: String,
    /// What the script receives, before any handle replaces a file's path.
    entry: lua::Value,
    /// The entry as the TOML holds it, when it is an array of strings and
    /// nothing else: what a `rustflags` splice may take. Read from the TOML,
    /// not `entry`, whose conversion turns datetimes and wide integers into
    /// text.
    flags: Option<Vec<String>>,
    /// The entry, when it is a file entry: the run's input.
    file: Option<BoundFile>,
    /// The file's digest, once preflight computed it.
    digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundFile {
    field: &'static str,
    path: PathBuf,
    pin: Option<Xxh128>,
    pin_at: Segments,
    tree: Option<TreeDigestVersion>,
}

impl BoundFile {
    fn bind(file: &FileNode) -> Result<Self, Why> {
        if file.path.to_str().is_none() {
            return Err(format!(
                "names {}, which is not UTF-8 and a script cannot pass on",
                crate::output::path(&file.path)
            )
            .into());
        }
        let pin = file
            .pin
            .as_ref()
            .map(|pin| {
                pin.parse().map_err(|error| {
                    let at = view::shown(&file.pin_at);
                    format!("the pin {at} = {pin:?} is not a digest: {error}")
                })
            })
            .transpose()?;
        Ok(Self {
            field: file.field,
            path: file.path.clone(),
            pin,
            pin_at: file.pin_at.clone(),
            tree: file.tree,
        })
    }
}

/// Every bound param, by name. An unbound param is absent.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Bound {
    params: BTreeMap<String, Binding>,
    /// Resolved before hooks, then used for planning, building and storage.
    pub(super) resolved_flags: Option<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Given,
    Default,
}

/// A param's occurrences as the command line would spell them: an unsplit
/// param's commas are its own, so its occurrences stay separate flags.
fn spelled(name: &str, param: &Param, raw: &[String]) -> String {
    if param.split {
        raw.join(",")
    } else {
        raw.join(&format!(" --{name} "))
    }
}

/// A refusal, with whether it came from the command line or a default.
struct Refusal {
    message: String,
    source: Source,
}

/// One refusal as itself; several as one preflight list, so a whole
/// invocation names everything wrong with it at once.
fn refused(refusals: Vec<Refusal>) -> DevError {
    let mut seen = BTreeSet::new();
    let mut distinct: Vec<Refusal> = refusals
        .into_iter()
        .filter(|r| seen.insert(r.message.clone()))
        .collect();
    if distinct.len() == 1 {
        let only = distinct.remove(0);
        return match only.source {
            Source::Given => DevError::Usage(only.message),
            Source::Default => DevError::Config(only.message),
        };
    }
    DevError::Preflight(distinct.into_iter().map(|r| r.message).collect())
}

/// An arm being expanded: what is bound so far, and the params that were
/// refused in it, whose dependents are then not judged.
#[derive(Clone)]
struct Partial {
    bound: Bound,
    unavailable: BTreeSet<String>,
}

impl Partial {
    /// One arm per value `name` takes in this one.
    fn fanned(
        self,
        name: &str,
        from: Option<&Segments>,
        values: Vec<BoundValue>,
    ) -> impl Iterator<Item = Self> {
        values.into_iter().map(move |value| {
            let mut arm = self.clone();
            arm.bound.params.insert(
                name.to_owned(),
                Binding {
                    many: false,
                    from: from.cloned(),
                    values: vec![value],
                },
            );
            arm
        })
    }
}

/// Bind every param that has a value, from the command line or its
/// `default`, in dependency order, into every arm the values fan out to:
/// parents outer, each param's values in their order; a param with neither
/// is unbound, unless it is `required`, which refuses its absence. Never
/// empty when it succeeds; one arm when nothing fans out.
pub(crate) fn bind(bench: &Bench, given: &Given, view: &View) -> Result<Vec<Bound>, DevError> {
    expand(bench, given, view, |_| true).map_err(refused)
}

/// [`bind`] over the params `include` admits, its refusals unrendered.
fn expand(
    bench: &Bench,
    given: &Given,
    view: &View,
    include: impl Fn(&str) -> bool,
) -> Result<Vec<Bound>, Vec<Refusal>> {
    let mut refusals = Vec::new();
    let mut partials = vec![Partial {
        bound: Bound::default(),
        unavailable: BTreeSet::new(),
    }];
    for name in order(bench) {
        if !include(name) {
            continue;
        }
        let param = &bench.params[name];
        // `default_only`: absent from the command line, the param binds the
        // one key its table holds in each arm, judged there below.
        let sole = param.default_only && !given.values.contains_key(name);
        let (raw, source): (Vec<String>, Source) = match (given.values.get(name), &param.default) {
            (Some(values), _) => (values.clone(), Source::Given),
            (None, Some(default)) => (vec![default.clone()], Source::Default),
            (None, None) if sole => (vec!["all".to_owned()], Source::Default),
            (None, None) if param.required => {
                refusals.push(absent(bench, name, param, &mut partials, view));
                continue;
            }
            (None, None) => continue,
        };
        let value = spelled(name, param, &raw);
        let refuse = |why: Why| refusal(&bench.name, name, &value, source, &why);
        let items = match items(param, &raw) {
            Ok(items) => items,
            Err(why) => {
                refusals.push(refuse(why.into()));
                for partial in &mut partials {
                    partial.unavailable.insert(name.to_owned());
                }
                continue;
            }
        };
        let mut next = Vec::with_capacity(partials.len());
        for mut partial in partials {
            let blocked = param
                .from()
                .is_some_and(|from| from.references().any(|p| partial.unavailable.contains(p)));
            if blocked {
                // Its parent was refused in this arm: judging it there would
                // only invent a refusal.
                partial.unavailable.insert(name.to_owned());
                next.push(partial);
                continue;
            }
            let resolved = resolve(name, param, &items, &partial.bound, view)
                .map_err(refuse)
                .and_then(|(from, values)| {
                    if sole && values.len() != 1 {
                        Err(not_sole(bench, name, from.as_deref(), &values, view))
                    } else {
                        Ok((from, values))
                    }
                });
            match resolved {
                Err(refusal) => {
                    refusals.push(refusal);
                    partial.unavailable.insert(name.to_owned());
                    next.push(partial);
                }
                Ok((from, values)) if param.many => {
                    partial.bound.params.insert(
                        name.to_owned(),
                        Binding {
                            many: true,
                            from,
                            values,
                        },
                    );
                    next.push(partial);
                }
                Ok((from, values)) if values.is_empty() => {
                    refusals.push(refuse(nothing_to_run(
                        view,
                        from.as_deref().unwrap_or_default(),
                    )));
                    partial.unavailable.insert(name.to_owned());
                    next.push(partial);
                }
                Ok((from, values)) => {
                    // No arm is ever dropped, so passing the limit here is
                    // final whatever the params still to bind.
                    if let Some(limit) = &given.arm_limit
                        && next.len().saturating_add(values.len()) > limit.most
                    {
                        refusals.push(limit.refusal(&bench.name, name));
                        return Err(refusals);
                    }
                    next.extend(partial.fanned(name, from.as_ref(), values));
                }
            }
        }
        partials = next;
    }
    if refusals.is_empty() {
        Ok(partials.into_iter().map(|p| p.bound).collect())
    } else {
        Err(refusals)
    }
}

/// A fanned param whose values select no key: the table at `path` is empty.
fn nothing_to_run(view: &View, path: &[String]) -> Why {
    match view.host_of(path) {
        Some(host) => Why::host(format!(
            "selects no key: {host} has none under {}, so there is nothing to run",
            view::shown(path)
        )),
        None => Why::from(format!(
            "selects no key: {} has none, so there is nothing to run",
            view::shown(path)
        )),
    }
}

/// `--name value` refused for `why`, worded for where the value came from.
fn refusal(bench: &str, name: &str, value: &str, source: Source, why: &Why) -> Refusal {
    let Why { text: why, host } = why;
    Refusal {
        message: match source {
            Source::Given => format!("bench {bench}: --{name} {value} {why}"),
            Source::Default if *host => {
                format!("bench {bench}: --{name}'s default {value:?} {why}")
            }
            Source::Default => format!(
                "bench {bench}: --{name}'s default {value:?} {why}; give --{name} on the command \
                 line or fix the default"
            ),
        },
        source,
    }
}

/// A `default_only` param whose table, in one arm, holds no key or several:
/// the command line must choose, and the keys are named.
/// On a host-scoped path the host is named, and a table holding none gets no
/// advice: no flag selects a key this host's config does not hold.
fn not_sole(
    bench: &Bench,
    name: &str,
    from: Option<&[String]>,
    values: &[BoundValue],
    view: &View,
) -> Refusal {
    let keys: Vec<&str> = values.iter().map(|v| v.key.as_str()).collect();
    let path = from.unwrap_or_default();
    let held = if keys.is_empty() {
        "none".to_owned()
    } else {
        keys.join(", ")
    };
    let host = view.host_of(path);
    let on = host
        .as_ref()
        .map_or_else(String::new, |host| format!(" on {host}"));
    let advice = if keys.is_empty() && host.is_some() {
        String::new()
    } else {
        format!("; give --{name} on the command line")
    };
    Refusal {
        message: format!(
            "bench {}: --{name} defaults to the only key of {}, which holds {} ({held}){on}{advice}",
            bench.name,
            view::shown(path),
            keys.len(),
        ),
        source: Source::Given,
    }
}

/// The one refusal of a `required` param the command line did not give. For
/// a `from` param it lists the keys under each distinct path the arms'
/// parents lead to, in arm order, as detail only: an arm whose parent was
/// refused, or whose path leads nowhere, adds nothing, so neither the number
/// of paths nor a failed lookup changes what is refused or how.
///
/// The param is absent whatever its parents bind, so it is reported even in
/// an arm whose parent was refused; it is made unavailable in every arm, so
/// its dependents are judged in none.
fn absent(
    bench: &Bench,
    name: &str,
    param: &Param,
    partials: &mut [Partial],
    view: &View,
) -> Refusal {
    let message = absence(bench, name, param, partials, view);
    for partial in partials {
        partial.unavailable.insert(name.to_owned());
    }
    Refusal {
        message,
        source: Source::Given,
    }
}

fn absence(bench: &Bench, name: &str, param: &Param, partials: &[Partial], view: &View) -> String {
    let mut message = format!(
        "bench {}: --{name} is required: give it on the command line",
        bench.name
    );
    if let Domain::Choices(choices) = &param.domain {
        message.push_str(&format!("\n  choices: {}", choices.join(", ")));
    }
    if let Some(from) = param.from() {
        let mut listed: Vec<String> = Vec::new();
        for partial in partials {
            if from.references().any(|p| partial.unavailable.contains(p)) {
                continue;
            }
            let chosen = |p: &str| {
                partial
                    .bound
                    .params
                    .get(p)
                    .and_then(|b| b.values.first())
                    .map(|v| v.key.clone())
            };
            let Ok(path) = substitute(name, &from.segments, chosen) else {
                continue;
            };
            let shown = view::shown(&path);
            if listed.contains(&shown) {
                continue;
            }
            let table = match walk(view, &path) {
                Ok(table) => table,
                // Where this host's view has no such table, that is said, as
                // the walk words it; elsewhere a failed lookup adds nothing.
                Err(Missing { gap, host: true }) => {
                    message.push_str(&format!("\n  no {shown}: {gap}"));
                    listed.push(shown);
                    continue;
                }
                Err(_) => continue,
            };
            let host = view.host_of(&path);
            message.push_str(&if table.is_empty() {
                match host {
                    Some(host) => format!("\n  no keys under {shown} on {host}"),
                    None => format!("\n  no keys under {shown}"),
                }
            } else {
                format!("\n  valid under {shown}: {}", keys_of(table))
            });
            listed.push(shown);
        }
    }
    message
}

/// The values `items` select for `name` in one arm, and its substituted
/// `from` path.
fn resolve(
    name: &str,
    param: &Param,
    items: &[Item],
    bound: &Bound,
    view: &View,
) -> Result<(Option<Segments>, Vec<BoundValue>), Why> {
    let Some(from) = param.from() else {
        let keys: Vec<String> = items
            .iter()
            .map(|item| match item {
                Item::Key(key) => key.clone(),
                // Neither reaches a plain param: `items` reads its `all` as
                // a key and refuses its ranges.
                Item::All => "all".to_owned(),
                Item::Range { lo, hi } => format!("{lo}..{hi}"),
            })
            .collect();
        refuse_duplicates(&keys)?;
        // A typed domain judges each item; the value still reaches the
        // script as the text given.
        for key in &keys {
            param
                .domain
                .admit(key)
                .map_err(|why| format!("holds {key:?}, which {why}"))?;
        }
        if let Domain::Choices(choices) = &param.domain {
            let wrong: Vec<String> = keys
                .iter()
                .filter(|key| !choices.contains(key))
                .map(|key| format!("{key:?}"))
                .collect();
            if !wrong.is_empty() {
                return Err(format!(
                    "holds {}, not among its choices: {}",
                    wrong.join(", "),
                    choices.join(", ")
                )
                .into());
            }
        }
        return Ok((
            None,
            keys.into_iter()
                .map(|key| BoundValue {
                    entry: lua::Value::Text(key.clone()),
                    flags: None,
                    key,
                    file: None,
                    digest: None,
                })
                .collect(),
        ));
    };
    let path = substitute(name, &from.segments, |p| {
        bound
            .params
            .get(p)
            .and_then(|b| b.values.first())
            .map(|v| v.key.clone())
    })?;
    let table = walk(view, &path).map_err(|missing| missing.under(&path))?;
    let mut values = Vec::new();
    for key in select(table, &path, items, view)? {
        let at: Segments = [path.clone(), vec![key.clone()]].concat();
        let file = view.file(&at).map(BoundFile::bind).transpose()?;
        // `select` returns only keys of this table.
        let Some(entry) = table.get(&key) else {
            return Err(format!("lost the key {key:?} it selected").into());
        };
        values.push(BoundValue {
            entry: view::value(entry),
            flags: entry.as_array().and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect()
            }),
            key,
            file,
            digest: None,
        });
    }
    Ok((Some(path), values))
}

/// `segments` with each `{param}` replaced by that param's chosen key, which
/// `chosen` gives. A substituted key holding a dot is refused: the stored path
/// is its segments joined by dots.
fn substitute(
    name: &str,
    segments: &[FromSegment],
    chosen: impl Fn(&str) -> Option<String>,
) -> Result<Segments, String> {
    let shown_from = segments
        .iter()
        .map(|s| match s {
            FromSegment::Key(key) => key.clone(),
            FromSegment::Param(p) => format!("{{{p}}}"),
        })
        .collect::<Vec<_>>()
        .join(".");
    segments
        .iter()
        .map(|segment| match segment {
            FromSegment::Key(key) => Ok(key.clone()),
            FromSegment::Param(p) => {
                let key = chosen(p).ok_or_else(|| {
                    format!("selects under {shown_from}, which needs --{p}, and --{p} has no value")
                })?;
                if key.contains('.') {
                    return Err(format!(
                        "selects under {shown_from}, and --{p}'s key {key:?} holds a '.', which a \
                         key substituted into a path cannot (--{name} could not be stored \
                         unambiguously)"
                    ));
                }
                Ok(key)
            }
        })
        .collect()
}

/// Why `walk` found no table at a path: what is in the way, worded to follow
/// "but", and whether that is a key this host's view lacks.
struct Missing {
    gap: String,
    host: bool,
}

impl Missing {
    /// The refusal of a value selected under `path`.
    fn under(self, path: &[String]) -> Why {
        Why {
            text: format!("selects under {}, but {}", view::shown(path), self.gap),
            host: self.host,
        }
    }
}

/// The table at `path` in the view. A key missing on the way is the first
/// one missing, and under `datasets` or `host` is said to be missing from
/// this host's view of the config.
fn walk<'a>(view: &'a View, path: &[String]) -> Result<&'a toml::Table, Missing> {
    let mut current = view.table();
    for (i, segment) in path.iter().enumerate() {
        match current.get(segment) {
            Some(toml::Value::Table(inner)) => current = inner,
            Some(other) => {
                return Err(Missing {
                    gap: format!(
                        "{} is a {}, not a table of values",
                        view::shown(&path[..=i]),
                        other.type_str()
                    ),
                    host: false,
                });
            }
            None => {
                // `datasets` and `host` are always in the view, so a
                // host-scoped miss has a parent path to name.
                return Err(match view.host_of(path).filter(|_| i > 0) {
                    Some(host) => Missing {
                        gap: format!(
                            "the config view for {host} has no key {segment:?} under {} ({})",
                            view::shown(&path[..i]),
                            view.host_keys(&keys_of(current))
                        ),
                        host: true,
                    },
                    None => Missing {
                        gap: format!(
                            "{} has no key {segment:?} (keys: {})",
                            if i == 0 {
                                "the config".to_owned()
                            } else {
                                view::shown(&path[..i])
                            },
                            keys_of(current)
                        ),
                        host: false,
                    },
                });
            }
        }
    }
    Ok(current)
}

fn keys_of(table: &toml::Table) -> String {
    let keys = key_order(table);
    if keys.is_empty() {
        return "none".to_owned();
    }
    keys.join(", ")
}

/// Every arm's bound files, each once, in first-seen order: what the run's
/// read hold reserves. Each arm keeps its own ordered [`Bound::inputs`],
/// which its handles index.
pub(crate) fn union_inputs<'a>(arms: impl IntoIterator<Item = &'a Bound>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    arms.into_iter()
        .flat_map(Bound::inputs)
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// Digest every arm's bound files, every refusal across the arms collected.
/// Each binding's shape and pin are judged on their own, since two entries
/// may name one file with different pins; only a file's content hash is
/// computed once.
pub(crate) fn digest_arms<'a>(
    console: &ConsoleSession,
    arms: impl IntoIterator<Item = &'a mut Bound>,
    depth: Depth<'_>,
    project_root: &Path,
    sources: &ConfigSources,
) -> Result<(), DevError> {
    let mut hashed = HashMap::new();
    let mut errors = Vec::new();
    for arm in arms {
        arm.digest_with(
            console,
            depth,
            project_root,
            sources,
            &mut hashed,
            &mut errors,
        );
    }
    digest_refused(errors)
}

/// Refused when any bound file is no longer what [`digest_arms`] recorded,
/// pinned or not: each digested again, through the same hold and the hash
/// cache, and compared with the arm's own record, which is left as it was.
pub(crate) fn unchanged_since_digested<'a>(
    console: &ConsoleSession,
    arms: impl IntoIterator<Item = &'a Bound>,
    held: Option<&crate::reservations::ReadHold>,
    project_root: &Path,
    sources: &ConfigSources,
) -> Result<(), DevError> {
    let mut hashed = HashMap::new();
    let mut errors = Vec::new();
    for arm in arms {
        let mut now = arm.clone();
        // A file refused here keeps the cloned digest, so it is named once.
        now.digest_with(
            console,
            Depth::Every(held),
            project_root,
            sources,
            &mut hashed,
            &mut errors,
        );
        for ((name, was), now) in arm.params.iter().zip(now.params.values()) {
            for (was, now) in was.values.iter().zip(&now.values) {
                let Some(file) = was.file.as_ref().filter(|_| was.digest != now.digest) else {
                    continue;
                };
                errors.push(DevError::Preflight(vec![format!(
                    "--{name} {}: {} changed while the invocation was validated\n  was: {}\n  \
                     now: {}",
                    was.key,
                    crate::output::path(&file.path),
                    was.digest.as_deref().unwrap_or("not hashed"),
                    now.digest.as_deref().unwrap_or("not hashed"),
                )]));
            }
        }
    }
    digest_refused(errors)
}

/// One digest refusal as itself; several, once each, as one preflight list.
fn digest_refused(mut errors: Vec<DevError>) -> Result<(), DevError> {
    if errors.len() <= 1 {
        return errors.pop().map_or(Ok(()), Err);
    }
    let mut seen = BTreeSet::new();
    let messages: Vec<String> = errors
        .iter()
        .flat_map(|error| match error {
            DevError::Preflight(lines) => lines.clone(),
            DevError::Config(message) | DevError::Usage(message) => vec![message.clone()],
            other => vec![other.to_string()],
        })
        .filter(|m| seen.insert(m.clone()))
        .collect();
    if messages.len() == 1 {
        return errors.pop().map_or(Ok(()), Err);
    }
    Err(DevError::Preflight(messages))
}

/// For each arm, the params that fan out, as `name=key`, space separated:
/// the params whose key differs between arms. Empty for a single arm.
pub(crate) fn arm_labels(arms: &[Bound]) -> Vec<String> {
    let Some(first) = arms.first() else {
        return Vec::new();
    };
    let varying: Vec<&String> = first
        .params
        .iter()
        .filter(|(name, binding)| {
            !binding.many
                && arms.iter().any(|arm| {
                    arm.params.get(*name).map(|b| &b.values[..]).map(keys_vec)
                        != Some(keys_vec(&binding.values))
                })
        })
        .map(|(name, _)| name)
        .collect();
    arms.iter()
        .map(|arm| {
            varying
                .iter()
                .filter_map(|name| {
                    let binding = arm.params.get(*name)?;
                    Some(format!("{name}={}", keys_vec(&binding.values).join(",")))
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn keys_vec(values: &[BoundValue]) -> Vec<&str> {
    values.iter().map(|v| v.key.as_str()).collect()
}

impl Bound {
    /// The bound files, in the order their handles are numbered: param name,
    /// then value order. Two values may name one file; it is listed for
    /// each.
    pub(crate) fn inputs(&self) -> Vec<PathBuf> {
        self.files().map(|file| file.path.clone()).collect()
    }

    fn files(&self) -> impl Iterator<Item = &BoundFile> {
        self.params
            .values()
            .flat_map(|binding| binding.values.iter())
            .filter_map(|value| value.file.as_ref())
    }

    /// Digest every bound file: a pinned one must match its pin, an
    /// unpinned one is hashed and recorded. `sources` names where a drifted
    /// pin was set. Runs while the inputs are reserved for reading.
    #[cfg(test)]
    pub(crate) fn digest(
        &mut self,
        console: &ConsoleSession,
        project_root: &Path,
        sources: &ConfigSources,
    ) -> Result<(), DevError> {
        let mut errors = Vec::new();
        self.digest_with(
            console,
            Depth::Every(None),
            project_root,
            sources,
            &mut HashMap::new(),
            &mut errors,
        );
        digest_refused(errors)
    }

    /// Digest every bound file: a pinned one must match its pin, an
    /// unpinned one is hashed and recorded, reusing and filling `hashed`,
    /// each content digest by path and tree codec. Every refusal goes to `errors`,
    /// the remaining files still judged.
    fn digest_with(
        &mut self,
        console: &ConsoleSession,
        depth: Depth<'_>,
        project_root: &Path,
        sources: &ConfigSources,
        hashed: &mut InputDigests,
        errors: &mut Vec<DevError>,
    ) {
        for (name, binding) in &mut self.params {
            for value in &mut binding.values {
                let Some(file) = &value.file else { continue };
                let what = format!("--{name} {}", value.key);
                match digest_one(console, &what, file, depth, project_root, sources, hashed) {
                    Ok(digest) => value.digest = digest,
                    Err(error) => errors.push(error),
                }
            }
        }
    }

    /// The document's `params`.
    pub(crate) fn document(&self) -> BTreeMap<String, store::BoundParam> {
        self.params
            .iter()
            .map(|(name, binding)| {
                (
                    name.clone(),
                    store::BoundParam {
                        many: binding.many,
                        from: binding.from.as_deref().map(view::shown),
                        values: binding
                            .values
                            .iter()
                            .map(|value| store::ParamValue {
                                key: value.key.clone(),
                                digest: value.digest.clone(),
                            })
                            .collect(),
                    },
                )
            })
            .collect()
    }

    /// The bench's `rustflags` resolved under this arm: literal tokens as
    /// written, each splice replaced by the array of strings its param's
    /// selected entry holds. `Ok(None)` for a bench without the key.
    pub(crate) fn rustflags(
        &self,
        parts: Option<&[crate::config::bench::FlagPart]>,
    ) -> Result<Option<Vec<String>>, String> {
        use crate::config::bench::FlagPart;
        let Some(parts) = parts else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for part in parts {
            match part {
                FlagPart::Literal(token) => out.push(token.clone()),
                FlagPart::Splice(name) => {
                    let binding = self.params.get(name).ok_or_else(|| {
                        format!("rustflags splices --{name}, which this arm leaves unbound")
                    })?;
                    let [value] = binding.values.as_slice() else {
                        return Err(format!(
                            "rustflags splices --{name}, which binds {} values here",
                            binding.values.len()
                        ));
                    };
                    let shown = binding
                        .from
                        .as_deref()
                        .map_or_else(|| name.clone(), view::shown);
                    let Some(items) = &value.flags else {
                        return Err(format!(
                            "rustflags splices --{name}: {shown}.{} is not an array of strings",
                            value.key
                        ));
                    };
                    for token in items {
                        if let Some(problem) = brokkr_cargo_flags::token_problem(token) {
                            return Err(format!(
                                "rustflags splices --{name}: token {token:?} in {shown}.{} \
                                 {problem}",
                                value.key
                            ));
                        }
                        out.push(token.clone());
                    }
                }
            }
        }
        Ok(Some(out))
    }

    /// `bench(params, keys)`'s arguments: each file entry's path replaced by
    /// its input handle, numbered as [`Bound::inputs`] lists them.
    pub(crate) fn args(&self) -> lua::Args {
        self.args_with(true)
    }

    /// `preflight(params, keys)`'s arguments: [`Bound::args`]'s shape, each
    /// file entry's field the path string a handle's `path` would hold.
    /// Preflight holds no handle: nothing it does with the path is declared.
    pub(crate) fn preflight_args(&self) -> lua::Args {
        self.args_with(false)
    }

    fn args_with(&self, handles: bool) -> lua::Args {
        let mut next = 0;
        let mut args = lua::Args::default();
        for (name, binding) in &self.params {
            let mut entries = Vec::new();
            let mut keys = Vec::new();
            for value in &binding.values {
                let mut entry = value.entry.clone();
                if let Some(file) = &value.file {
                    let handle = lua::HandleRef {
                        index: next,
                        path: file.path.to_string_lossy().into_owned(),
                    };
                    next += 1;
                    if let lua::Value::Table(fields) = &mut entry {
                        for (key, field) in fields.iter_mut() {
                            if key == file.field {
                                *field = if handles {
                                    lua::Value::Handle(handle.clone())
                                } else {
                                    lua::Value::Text(handle.path.clone())
                                };
                            }
                        }
                    }
                }
                entries.push(entry);
                keys.push(lua::Value::Text(value.key.clone()));
            }
            let (entry, key) = if binding.many {
                (lua::Value::List(entries), lua::Value::List(keys))
            } else {
                match (entries.pop(), keys.pop()) {
                    (Some(entry), Some(key)) => (entry, key),
                    _ => continue,
                }
            };
            args.params.push((name.clone(), entry));
            args.keys.push((name.clone(), key));
        }
        args
    }
}

/// How far [`digest_arms`] reads the bound files.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Depth<'a> {
    /// Every file hashed, its digest recorded: a run.
    Every(Option<&'a crate::reservations::ReadHold>),
    /// Every file's shape checked, only a pinned one hashed against its pin:
    /// a dry run. Inputs can change during the checks because taking a read
    /// hold would write a lease and could refuse the preview.
    PinsOnly,
}

type InputDigests = HashMap<(PathBuf, Option<TreeDigestVersion>), Xxh128>;

/// One bound file's shape checked and, unless `depth` skips it, its content
/// hashed and held to its pin; the digest, when hashed.
fn digest_one(
    console: &ConsoleSession,
    what: &str,
    file: &BoundFile,
    depth: Depth<'_>,
    project_root: &Path,
    sources: &ConfigSources,
    hashed: &mut InputDigests,
) -> Result<Option<String>, DevError> {
    let pin_at = view::shown(&file.pin_at);
    let pins_only = matches!(depth, Depth::PinsOnly);
    let pinned = match depth {
        Depth::Every(Some(held)) => Some(held.digest_path(&file.path)?),
        Depth::Every(None) | Depth::PinsOnly => None,
    };
    let digest_path = pinned.as_deref().unwrap_or(&file.path);
    let meta = std::fs::metadata(digest_path).map_err(|e| {
        DevError::Preflight(vec![format!(
            "{what}: {} cannot be read: {e}",
            crate::output::path(&file.path)
        )])
    })?;
    // A FIFO, a device or a socket is no content a digest describes (and
    // hashing `/dev/zero` never ends).
    if !(meta.is_file() || file.tree.is_some() && meta.is_dir()) {
        return Err(DevError::Preflight(vec![format!(
            "{what}: {} is not a regular file{}",
            crate::output::path(&file.path),
            if file.tree.is_some() {
                " or a directory, which a dataset's `path` names"
            } else {
                ", which a `file` entry names"
            }
        )]));
    }
    // A dry run records nothing, so an unpinned file's digest serves no one:
    // its shape is checked, its content left unread.
    if pins_only && file.pin.is_none() {
        return Ok(None);
    }
    // A tree can be registered more than once with different codecs.
    let tree = file.tree.filter(|_| meta.is_dir());
    let cache_key = (file.path.clone(), tree);
    let digest = match hashed.get(&cache_key) {
        Some(digest) => *digest,
        None => {
            let digest = if pins_only {
                preflight::digest::read_only_path_digest(
                    console,
                    &file.path,
                    project_root,
                    tree.unwrap_or_default(),
                )?
            } else {
                preflight::digest::named_path_digest(
                    console,
                    digest_path,
                    &file.path,
                    project_root,
                    tree.unwrap_or_default(),
                )
                .map_err(|error| {
                    DevError::Preflight(vec![format!(
                        "{what}: cannot digest {}: {error}",
                        crate::output::path(&file.path)
                    )])
                })?
            };
            if matches!(digest, PathDigest::Tree(_)) != tree.is_some() {
                return Err(DevError::Preflight(vec![format!(
                    "{what}: {} changed between file and directory during verification",
                    crate::output::path(&file.path)
                )]));
            }
            let digest = digest.value();
            hashed.insert(cache_key, digest);
            digest
        }
    };
    let Some(expected) = file.pin else {
        return Ok(Some(digest.to_string()));
    };
    if expected != digest {
        let segments: Vec<&str> = file.pin_at.iter().map(String::as_str).collect();
        let set_in = sources
            .value_origin(&segments)
            .map(|origin| format!(" in {}", crate::output::path(origin.file)))
            .unwrap_or_default();
        return Err(DevError::Preflight(vec![format!(
            "{what}: hash mismatch for {}\n  expected: {expected}\n  actual:   {digest}\n  pin: \
             {pin_at}{set_in}",
            crate::output::path(&file.path)
        )]));
    }
    Ok(Some(digest.to_string()))
}

/// One distinct `from` path a param's parents lead to.
#[derive(Debug)]
pub(crate) struct Listed {
    /// The path, shown.
    pub(crate) path: String,
    /// Its keys, in key order.
    pub(crate) keys: Vec<String>,
    /// The host whose section the path lies in ([`View::host_of`]).
    pub(crate) host: Option<String>,
}

pub(crate) type KeysByPath = Vec<Result<Listed, String>>;

/// For `--help`: the keys `name` takes under its `from` path, in key order,
/// per distinct path its parents lead to: the parents bound as a run would
/// bind them, from the command line, else their defaults, fanned out where
/// they list several. `None` for a plain param; an error when a parent is
/// refused or the path leads nowhere, as a sentence to print.
pub(crate) fn values_for(
    bench: &Bench,
    given: &Given,
    view: &View,
    name: &str,
) -> Option<KeysByPath> {
    let from = bench.params.get(name)?.from()?;
    let mut ancestors = BTreeSet::new();
    let mut pending: Vec<&str> = from.references().collect();
    while let Some(p) = pending.pop() {
        if ancestors.insert(p.to_owned())
            && let Some(parent) = bench.params.get(p).and_then(Param::from)
        {
            pending.extend(parent.references());
        }
    }
    let arms = match expand(bench, given, view, |p| ancestors.contains(p)) {
        Ok(arms) => arms,
        Err(refusals) => {
            return Some(vec![Err(refusals
                .into_iter()
                .map(|r| r.message)
                .collect::<Vec<_>>()
                .join("; "))]);
        }
    };
    let mut paths: KeysByPath = Vec::new();
    for arm in &arms {
        let chosen = |p: &str| {
            arm.params
                .get(p)
                .and_then(|b| b.values.first())
                .map(|v| v.key.clone())
        };
        let listed = substitute(name, &from.segments, chosen).and_then(|path| {
            walk(view, &path)
                .map(|table| Listed {
                    path: view::shown(&path),
                    keys: key_order(table),
                    host: view.host_of(&path),
                })
                .map_err(|missing| format!("it {}", missing.under(&path).text))
        });
        let duplicate = paths.iter().any(|previous| match (previous, &listed) {
            (Ok(a), Ok(b)) => a.path == b.path,
            (Err(a), Err(b)) => a == b,
            _ => false,
        });
        if !duplicate {
            paths.push(listed);
        }
    }
    Some(paths)
}

#[cfg(test)]
#[path = "params_tests.rs"]
mod tests;
