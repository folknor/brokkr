//! What moved between two tables of values, as the one line of dotted paths
//! `--compare` prints for a pair's stored configs and for its records.
//!
//! Tables descend by key. A list that fits is one value. A longer one is
//! compared by position once its equal ends are set aside, and no item is
//! matched to another by what it holds, since nothing stored says which
//! field names an item.
//!
//! A shown value is bounded, and so is the number of entries. A cut must not
//! hide the difference the line reports, so two cut values share the place
//! they start from, just before their first difference. Paths are whole.

use std::collections::VecDeque;
use std::fmt::{Display, Write};
use std::ops::Range;

use super::super::config_snapshot::{List, Table, Value, segment};

/// The characters one value may take, its cut marks included.
const VALUE_CHARS: usize = 80;

/// How much of a cut value is shown before the first difference. With the
/// marks and the longest escape it leaves the difference inside
/// [`VALUE_CHARS`].
const CONTEXT_CHARS: usize = 24;

/// What one line shows of the changes it is given.
#[derive(Clone, Copy)]
pub(super) struct Policy {
    /// Entries shown before the rest are counted.
    pub(super) shown: usize,
    /// Whether a table only one side has, too long to show whole, is listed
    /// by its members. Otherwise it is one entry.
    pub(super) members: bool,
    /// A top-level key left out of the comparison.
    pub(super) without: Option<&'static str>,
}

/// A line's text, and whether it leaves out part of what differs.
#[derive(Debug)]
pub(super) struct Summary {
    pub(super) text: String,
    pub(super) partial: bool,
}

/// A value, or a run of a list's items.
enum Part<'a> {
    Value(Value<'a>),
    Items(List<'a>),
}

impl Display for Part<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Value(value) => value.fmt(f),
            Self::Items(list) => list.fmt(f),
        }
    }
}

/// One segment of a path.
#[derive(Clone)]
enum Step<'a> {
    Key(&'a str),
    Item(usize),
    Items(Range<usize>),
}

impl Display for Step<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Key(key) => f.write_str(&segment(key)),
            Self::Item(at) => write!(f, "[{at}]"),
            Self::Items(range) => write!(f, "[{}..{}]", range.start, range.end),
        }
    }
}

enum Edit<'a> {
    Added(Part<'a>),
    Removed(Part<'a>),
    Moved(Part<'a>, Part<'a>),
    /// Unequal numbers of items replaced each other, those of each range.
    /// Both stay lists, or a list for its own items would look unchanged.
    Replaced([(Range<usize>, List<'a>); 2]),
}

struct Change<'a> {
    /// Its place in path order.
    order: usize,
    /// Its path, innermost first.
    steps: Vec<Step<'a>>,
    edit: Edit<'a>,
}

/// Walks both sides, counting every change and keeping only those that can
/// be shown. `room` is how many a caller can still use, and what it gets is
/// at most that head of the fair order [`interleave`] gives. A path is put
/// together on the way out, for the kept changes alone, so what a change
/// costs does not grow with the length of its path.
struct Walk {
    members: bool,
    count: usize,
}

impl Walk {
    fn change<'a>(&mut self, edit: Edit<'a>, room: usize) -> Vec<Change<'a>> {
        self.count += 1;
        if room == 0 {
            return Vec::new();
        }
        vec![Change {
            order: self.count,
            steps: Vec::new(),
            edit,
        }]
    }

    /// The changes of every branch, `(step, a, b)`, sharing `room`.
    fn branches<'a>(
        &mut self,
        branches: impl Iterator<Item = (Step<'a>, Option<Value<'a>>, Option<Value<'a>>)>,
        room: usize,
    ) -> Vec<Change<'a>> {
        let mut kept: Vec<Vec<Change<'a>>> = Vec::new();
        for (step, a, b) in branches {
            // Past `room` branches with a change none of the next gets a turn.
            let room = if kept.len() < room { room } else { 0 };
            let found = self.pair(a, b, room);
            if !found.is_empty() {
                kept.push(under(&step, found));
            }
        }
        interleave(kept, room)
    }

    fn tables<'a>(
        &mut self,
        a: Option<Table<'a>>,
        b: Option<Table<'a>>,
        without: Option<&str>,
        room: usize,
    ) -> Vec<Change<'a>> {
        let mut keys: Vec<&String> = [a, b].into_iter().flatten().flat_map(Table::keys).collect();
        keys.sort();
        keys.dedup();
        keys.retain(|key| Some(key.as_str()) != without);
        let at = |table: Option<Table<'a>>, key: &str| table.and_then(|t| t.get(key));
        self.branches(
            keys.into_iter()
                .map(|key| (Step::Key(key), at(a, key), at(b, key))),
            room,
        )
    }

    fn pair<'a>(
        &mut self,
        a: Option<Value<'a>>,
        b: Option<Value<'a>>,
        room: usize,
    ) -> Vec<Change<'a>> {
        let (x, y) = match (a, b) {
            (Some(x), Some(y)) => (x, y),
            (Some(only), None) | (None, Some(only)) => {
                if self.members && only.table().is_some() && !fits(&only) {
                    let table = |v: Option<Value<'a>>| v.and_then(Value::table);
                    return self.tables(table(a), table(b), None, room);
                }
                let part = Part::Value(only);
                let edit = if a.is_some() {
                    Edit::Removed(part)
                } else {
                    Edit::Added(part)
                };
                return self.change(edit, room);
            }
            (None, None) => return Vec::new(),
        };
        if let (Some(x), Some(y)) = (x.table(), y.table()) {
            return self.tables(Some(x), Some(y), None, room);
        }
        if x.equal(y) {
            return Vec::new();
        }
        if let (Some(p), Some(q)) = (x.list(), y.list())
            && !(fits(&x) && fits(&y))
        {
            return self.lists(p, q, room);
        }
        self.change(Edit::Moved(Part::Value(x), Part::Value(y)), room)
    }

    /// Two unequal lists: what is left between their equal ends, item by
    /// item when as many are left on both sides, else as one entry. An item
    /// equal to its neighbours can be set aside at either end, so an index
    /// says what turns one list into the other, not what an author did.
    fn lists<'a>(&mut self, a: List<'a>, b: List<'a>, room: usize) -> Vec<Change<'a>> {
        let (n, m) = (a.len(), b.len());
        let start = (0..n.min(m))
            .take_while(|&i| a.at(i).equal(b.at(i)))
            .count();
        let end = (0..n.min(m) - start)
            .take_while(|&i| a.at(n - 1 - i).equal(b.at(m - 1 - i)))
            .count();
        let (x, y) = (start..n - end, start..m - end);
        if x.len() == y.len() {
            return self.branches(
                x.map(|i| (Step::Item(i), Some(a.at(i)), Some(b.at(i)))),
                room,
            );
        }
        // One item more or less is judged like any value one side has.
        let one = |list: List<'a>, range: &Range<usize>| Some(list.at(range.start));
        let (step, found) = match (x.len(), y.len()) {
            (0, 1) => (Step::Item(start), self.pair(None, one(b, &y), room)),
            (1, 0) => (Step::Item(start), self.pair(one(a, &x), None, room)),
            (0, _) => {
                let edit = Edit::Added(Part::Items(b.slice(y.clone())));
                (Step::Items(y), self.change(edit, room))
            }
            (_, 0) => {
                let edit = Edit::Removed(Part::Items(a.slice(x.clone())));
                (Step::Items(x), self.change(edit, room))
            }
            _ => {
                let (p, q) = (a.slice(x.clone()), b.slice(y.clone()));
                return self.change(Edit::Replaced([(x, p), (y, q)]), room);
            }
        };
        under(&step, found)
    }
}

/// `found` as changes of the branch `step` names.
fn under<'a>(step: &Step<'a>, mut found: Vec<Change<'a>>) -> Vec<Change<'a>> {
    for change in &mut found {
        change.steps.push(step.clone());
    }
    found
}

/// One change of each branch in turn, at most `room`. Every level is merged
/// so, which shares the room among the branches that changed. No branch can
/// have more than `room` in the result, so none need hold more.
fn interleave<T>(branches: Vec<Vec<T>>, room: usize) -> Vec<T> {
    let mut branches: Vec<_> = branches.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::new();
    while !branches.is_empty() && out.len() < room {
        branches.retain_mut(|branch| match branch.next() {
            Some(item) => {
                out.push(item);
                true
            }
            None => false,
        });
    }
    out.truncate(room);
    out
}

/// Keeps what is written until `room` characters are used up, then refuses.
struct Head {
    text: String,
    room: usize,
}

impl Write for Head {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        for c in text.chars() {
            self.room = self.room.checked_sub(1).ok_or(std::fmt::Error)?;
            self.text.push(c);
        }
        Ok(())
    }
}

/// The first `room` characters of `value`, and whether that is all of it.
fn head(value: &impl Display, room: usize) -> (String, bool) {
    let mut head = Head {
        text: String::new(),
        room,
    };
    let whole = write!(head, "{value}").is_ok();
    (head.text, whole)
}

fn fits(value: &impl Display) -> bool {
    head(value, VALUE_CHARS).1
}

/// The byte length of the first character of `text`, or of the whole escape
/// it starts. Every backslash in a shown value starts one.
fn token_len(text: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if first != '\\' {
        return Some(first.len_utf8());
    }
    Some(match chars.next() {
        Some((_, 'u')) => text.find('}').map_or(text.len(), |end| end + 1),
        Some((at, escaped)) => at + escaped.len_utf8(),
        None => text.len(),
    })
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let (token, after) = rest.split_at(token_len(rest)?);
        rest = after;
        Some(token)
    })
}

/// `text` from byte `start` in at most [`VALUE_CHARS`], and whether it was
/// cut. One that fits is whole wherever it was to start. The marks are
/// outside the quotes of a cut string, so dots inside them are the value's.
fn cut(text: &str, start: usize) -> (String, bool) {
    if text.chars().nth(VALUE_CHARS).is_none() {
        return (text.to_owned(), false);
    }
    let quoted = text.starts_with('"');
    let mut out = match (start, quoted) {
        (0, _) => "",
        (_, true) => "...\"",
        (_, false) => "...",
    }
    .to_owned();
    let close = if quoted { "\"..." } else { "..." };
    let mut used = out.chars().count();
    let rest = &text[start..];
    if rest.chars().nth(VALUE_CHARS - used).is_none() {
        out.push_str(rest);
        return (out, true);
    }
    for token in tokens(rest) {
        used += token.chars().count();
        if used > VALUE_CHARS - close.len() {
            break;
        }
        out.push_str(token);
    }
    out.push_str(close);
    (out, true)
}

/// Where both of two different texts are cut from: [`CONTEXT_CHARS`] before
/// their first different token, or the beginning when that is as short as
/// the mark that would replace it. One place for both, so what differs is in
/// both excerpts at one distance from their start.
fn shared_start(a: &str, b: &str) -> usize {
    let (mut at, mut width) = (0, 0);
    let mut context = VecDeque::new();
    for (token, _) in tokens(a).zip(tokens(b)).take_while(|(x, y)| x == y) {
        at += token.len();
        width += token.chars().count();
        context.push_back(token);
        while width > CONTEXT_CHARS {
            width -= context.pop_front().map_or(width, |t| t.chars().count());
        }
    }
    let start = at - context.iter().map(|t| t.len()).sum::<usize>();
    if start <= 4 { 0 } else { start }
}

fn alone(part: &Part<'_>) -> (String, bool) {
    // One character past the limit tells `cut` that there is more.
    cut(&head(part, VALUE_CHARS + 1).0, 0)
}

fn beside(a: &impl Display, b: &impl Display) -> ([String; 2], bool) {
    let (a, b) = (a.to_string(), b.to_string());
    let start = shared_start(&a, &b);
    let ((a, cut_a), (b, cut_b)) = (cut(&a, start), cut(&b, start));
    ([a, b], cut_a || cut_b)
}

impl Change<'_> {
    fn path(&self) -> String {
        let mut path = String::new();
        for step in self.steps.iter().rev() {
            if matches!(step, Step::Key(_)) && !path.is_empty() {
                path.push('.');
            }
            path.push_str(&step.to_string());
        }
        path
    }

    fn shown(&self) -> (String, bool) {
        let path = self.path();
        match &self.edit {
            Edit::Added(part) => {
                let (value, cut) = alone(part);
                (format!("+{path} = {value}"), cut)
            }
            Edit::Removed(part) => {
                let (value, cut) = alone(part);
                (format!("-{path} = {value}"), cut)
            }
            Edit::Moved(a, b) => {
                let ([a, b], cut) = beside(a, b);
                (format!("{path} {a} -> {b}"), cut)
            }
            Edit::Replaced([(x, a), (y, b)]) => {
                let ([a, b], cut) = beside(a, b);
                let (x, y) = (Step::Items(x.clone()), Step::Items(y.clone()));
                (format!("{path}{x} {a} -> {path}{y} {b}"), cut)
            }
        }
    }
}

/// The paths whose values differ between `a` and `b`, in path order, or
/// `None` when none does. Past `policy.shown` the changed branches share the
/// entries and the rest are counted.
pub(super) fn between(a: Table<'_>, b: Table<'_>, policy: Policy) -> Option<Summary> {
    let mut walk = Walk {
        members: policy.members,
        count: 0,
    };
    let mut changes = walk.tables(Some(a), Some(b), policy.without, policy.shown);
    if walk.count == 0 {
        return None;
    }
    let more = walk.count - changes.len();
    changes.sort_by_key(|change| change.order);
    let mut partial = more > 0;
    let mut entries: Vec<String> = changes
        .iter()
        .map(|change| {
            let (text, cut) = change.shown();
            partial |= cut;
            text
        })
        .collect();
    if more > 0 {
        entries.push(format!("+{more} more"));
    }
    Some(Summary {
        text: entries.join(", "),
        partial,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;

    fn records(a: &serde_json::Value, b: &serde_json::Value, shown: usize) -> Option<Summary> {
        let table = |v| Value::Json(v).table().unwrap();
        between(
            table(a),
            table(b),
            Policy {
                shown,
                members: true,
                without: Some("hotpath"),
            },
        )
    }

    fn text(a: &serde_json::Value, b: &serde_json::Value) -> String {
        records(a, b, 40).unwrap().text
    }

    /// The two sides of a line that moves one value `x`.
    fn sides(a: &serde_json::Value, b: &serde_json::Value) -> (String, String) {
        let line = text(&json!({ "x": a }), &json!({ "x": b }));
        let (a, b) = line.strip_prefix("x ").unwrap().split_once(" -> ").unwrap();
        (a.to_owned(), b.to_owned())
    }

    #[test]
    fn a_late_difference_in_a_long_string_is_what_both_excerpts_show() {
        let source = |n: u32| {
            format!(
                "{}local n = {n}\n{}",
                "-- setup\n".repeat(50),
                "x".repeat(200)
            )
        };
        let (a, b) = sides(&json!(source(100)), &json!(source(900)));
        assert!(a.starts_with("...\"") && a.ends_with("x\"..."), "{a}");
        assert!(a.contains("local n = 100\\nxx"), "{a}");
        assert!(b.contains("local n = 900\\nxx"), "{b}");
        assert_eq!(a.find("100"), b.find("900"));
        assert!(a.chars().count() <= VALUE_CHARS, "{a}");
        assert!(!a.contains('\n'), "{a}");
    }

    #[test]
    fn excerpts_of_different_values_never_read_alike() {
        let run = |n: usize| json!("a".repeat(n));
        for (a, b) in [
            // Only the length differs, inside, at and past the limit.
            (run(200), run(201)),
            (run(78), run(79)),
            (run(77), run(500)),
            // Only what a terminal doesn't show differs.
            (
                json!(format!("{}east west{}", "a".repeat(90), "b".repeat(90))),
                json!(format!(
                    "{}east\u{200b} west{}",
                    "a".repeat(90),
                    "b".repeat(90)
                )),
            ),
            (json!("x\n".repeat(90)), json!("x\r\n".repeat(90))),
            (json!("x\n".repeat(90)), json!("x\n".repeat(90) + "\n")),
            (json!("\u{202e}".repeat(90)), json!("\u{202d}".repeat(90))),
            (json!("\\".repeat(90)), json!("\\".repeat(91))),
        ] {
            let (x, y) = sides(&a, &b);
            assert_ne!(x, y);
            for shown in [&x, &y] {
                assert!(shown.chars().count() <= VALUE_CHARS, "{shown}");
                // Escapes come in pairs of characters, so a split one leaves
                // an odd backslash at the cut.
                let kept = shown.strip_suffix("\"...").unwrap_or("");
                let slashes = kept.chars().rev().take_while(|c| *c == '\\').count();
                assert_eq!(slashes % 2, 0, "an escape was split: {shown}");
            }
        }
        // A side that fits is whole beside one that was cut.
        let (short, long) = sides(&run(78), &run(300));
        assert_eq!(short, format!("\"{}\"", "a".repeat(78)));
        assert!(
            long.starts_with("...\"") && long.ends_with("\"..."),
            "{long}"
        );
    }

    #[test]
    fn a_metric_is_named_by_its_own_path() {
        let a = json!({"kv": {"edges": 5, "nodes": 10}, "nodes": 10});
        let b = json!({"kv": {"edges": 5, "nodes": 9}, "nodes": 10.0});
        assert_eq!(text(&a, &b), "kv.nodes 10 -> 9, nodes 10 -> 10.0");
        assert!(!records(&a, &b, 40).unwrap().partial);
        assert!(records(&a, &a, 40).is_none());
    }

    #[test]
    fn a_long_list_is_compared_between_its_equal_ends() {
        let ids: Vec<i64> = (1000..1100).collect();
        let edited = |edit: &dyn Fn(&mut Vec<i64>)| {
            let mut b = ids.clone();
            edit(&mut b);
            text(&json!({ "ids": ids }), &json!({ "ids": b }))
        };
        assert_eq!(
            edited(&|b| {
                b[3] = 1;
                b[80] = 2;
            }),
            "ids[3] 1003 -> 1, ids[80] 1080 -> 2"
        );
        assert_eq!(edited(&|b| b.insert(3, 42)), "+ids[3] = 42");
        assert_eq!(
            edited(&|b| {
                b.drain(3..5);
            }),
            "-ids[3..5] = [1003,1004]"
        );
        assert_eq!(
            edited(&|b| {
                b.splice(1..3, [9, 8, 7]);
            }),
            "ids[1..3] [1001,1002] -> ids[1..4] [9,8,7]"
        );
        // Items stay in their brackets when their number changed, or a list
        // for its own two items would read as no change.
        let with = |tail: serde_json::Value| {
            let mut items: Vec<_> = ids.iter().map(|i| json!(i)).collect();
            items.extend(tail.as_array().unwrap().iter().cloned());
            json!({ "ids": items })
        };
        assert_eq!(
            text(&with(json!([[1, 2]])), &with(json!([1, 2]))),
            "ids[100..101] [[1,2]] -> ids[100..102] [1,2]"
        );
        // A long table added to a list is listed as it is anywhere else.
        let row = json!({"name": "v".repeat(60), "nodes": 90});
        assert!(text(&with(json!([])), &with(json!([row]))).ends_with("+ids[100].nodes = 90"),);
        // Lists that fit are one value.
        assert_eq!(
            text(&json!({"ids": [1, 2]}), &json!({"ids": [1, 2, 3]})),
            "ids [1,2] -> [1,2,3]"
        );
    }

    #[test]
    fn a_table_only_one_side_has_fits_or_is_listed_or_is_one_entry() {
        let long = "v".repeat(60);
        let a = json!({});
        let b = json!({"kv": {"name": long, "nodes": 90}, "small": {"nodes": 1}, "none": {}});
        assert_eq!(
            text(&a, &b),
            format!("+kv.name = {long:?}, +kv.nodes = 90, +none = {{}}, +small = {{\"nodes\":1}}")
        );
        assert!(text(&b, &a).starts_with(&format!("-kv.name = {long:?}, -kv.nodes = 90")));

        let config = |text: &str| toml::from_str::<toml::Table>(text).unwrap();
        let b = config(&format!(
            "[script]\nname = \"cat\"\nsource = '''\n{long}\n'''\n"
        ));
        let line = between(
            Table::Toml(&config("")),
            Table::Toml(&b),
            Policy {
                shown: 6,
                members: false,
                without: None,
            },
        )
        .unwrap();
        assert!(line.partial);
        assert!(
            line.text
                .starts_with("+script = { name = \"cat\", source = \"vvv"),
            "{}",
            line.text
        );
        assert!(line.text.ends_with("v..."), "{}", line.text);
    }

    #[test]
    fn changed_branches_share_the_entries_and_the_rest_are_counted() {
        let record = |v: i64| {
            let debug: serde_json::Map<_, _> =
                (0..30).map(|i| (format!("c{i:02}"), json!(v))).collect();
            json!({"debug": debug, "kv": {"nodes": v}, "zz": v})
        };
        let line = records(&record(1), &record(2), 4).unwrap();
        assert_eq!(
            line.text,
            "debug.c00 1 -> 2, debug.c01 1 -> 2, kv.nodes 1 -> 2, zz 1 -> 2, +28 more"
        );
        assert!(line.partial);
    }

    /// The entries are shared at every level, not only at the root, and what
    /// was chosen prints in path order.
    #[test]
    fn nested_branches_share_the_entries_too() {
        let record = |v: i64| {
            json!({
                "a": {"x": {"one": v, "two": v}, "y": v},
                "b": {"one": v, "two": v},
                "c": v,
            })
        };
        let shown = |room| records(&record(1), &record(2), room).unwrap();
        assert_eq!(
            shown(4).text,
            "a.x.one 1 -> 2, a.y 1 -> 2, b.one 1 -> 2, c 1 -> 2, +2 more"
        );
        assert_eq!(shown(0).text, "+6 more");
        assert!(shown(0).partial);
        assert!(!shown(6).partial);
    }

    #[test]
    fn an_escaped_quote_at_the_cut_is_whole_or_gone() {
        let value = |pad: usize| {
            let long = "a".repeat(pad) + "\"" + &"b".repeat(80);
            text(&json!({}), &json!({ "x": long }))
        };
        // The opening quote, 75 characters and the closing marks make 80.
        assert_eq!(value(73), format!("+x = \"{}\\\"\"...", "a".repeat(73)));
        assert_eq!(value(74), format!("+x = \"{}\"...", "a".repeat(74)));
    }

    /// Every item of a long list under a long key moves: all are counted,
    /// and only what is shown gets a path.
    #[test]
    fn a_huge_change_costs_no_path_per_item() {
        let record = |v: i64| json!({"k".repeat(100_000): vec![v; 100_000], "z": v});
        let line = records(&record(0), &record(1), 3).unwrap();
        assert!(line.text.ends_with(", z 0 -> 1, +99998 more"));
        for shown in ["[0] 0 -> 1, ", "[1] 0 -> 1, "] {
            assert_eq!(line.text.matches(shown).count(), 1);
        }
    }

    #[test]
    fn a_root_key_can_be_left_out_and_a_nested_one_of_its_name_is_not() {
        let a = json!({"hotpath": 1, "kv": {"hotpath": 1}});
        let b = json!({"hotpath": 2, "kv": {"hotpath": 2}});
        assert_eq!(text(&a, &b), "kv.hotpath 1 -> 2");
    }

    #[test]
    fn a_value_cut_inside_an_escape_drops_the_whole_escape() {
        for pad in 60..80 {
            let long = "a".repeat(pad) + &"\u{202e}".repeat(20);
            let line = text(&json!({}), &json!({ "x": long }));
            let value = line.strip_prefix("+x = ").unwrap();
            assert!(value.chars().count() <= VALUE_CHARS, "{value}");
            assert!(
                value.ends_with("a\"...") || value.ends_with("{202e}\"..."),
                "{value}"
            );
        }
    }

    #[test]
    fn a_nan_and_a_signed_zero_compare_alike_wherever_they_are() {
        let config = |text: &str| toml::from_str::<toml::Table>(text).unwrap();
        let line = |a: &str, b: &str| {
            let (a, b) = (config(a), config(b));
            let policy = Policy {
                shown: 6,
                members: false,
                without: None,
            };
            between(Table::Toml(&a), Table::Toml(&b), policy).map(|s| s.text)
        };
        assert_eq!(line("x = [nan, 0.0]", "x = [nan, 0.0]"), None);
        assert_eq!(line("x = 0.0", "x = -0.0").unwrap(), "x 0.0 -> -0.0");
        assert_eq!(
            line("x = [nan, 0.0]", "x = [nan, -0.0]").unwrap(),
            "x [nan, 0.0] -> [nan, -0.0]"
        );
        // Key order is no difference, in a list as elsewhere.
        assert_eq!(
            line("x = [{ a = nan, b = 1 }]", "x = [{ b = 1, a = nan }]"),
            None
        );
    }
}
