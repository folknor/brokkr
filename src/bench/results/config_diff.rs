//! Naming what changed between two stored resolved configs: the dotted
//! paths whose values differ, so a comparison can say a `bbox` or an id list
//! moved without the change splitting the pair. A table one side adds is one
//! edit, and takes one of the few entries.

use super::super::config_snapshot::Snapshot;
use super::changes::{Policy, Summary, between};

brokkr_policy::declare! {
    pub(crate) CONFIG_DIFF_POLICIES in "src/bench/results/config_diff.rs" {
        /// Paths shown before the rest are counted.
        const SHOWN: Count(usize) = 6;
        "Bench resolved config change preview count";
    }
}

/// The line naming how two configs differ, or `None` when their digests
/// agree.
pub(super) fn describe(
    digest_a: &str,
    a: &Result<Snapshot, &str>,
    digest_b: &str,
    b: &Result<Snapshot, &str>,
) -> Option<Summary> {
    if digest_a == digest_b {
        return None;
    }
    let changes = match (a, b) {
        (Ok(a @ Snapshot::Toml(_)), Ok(b @ Snapshot::Toml(_)))
        | (Ok(a @ Snapshot::LegacyJson(_)), Ok(b @ Snapshot::LegacyJson(_))) => between(
            a.table(),
            b.table(),
            Policy {
                shown: SHOWN,
                members: false,
                without: None,
            },
        ),
        _ => {
            // A remote reply can reach this without a digest's own check.
            let short = |digest: &str| digest.chars().take(8).collect::<String>();
            return Some(Summary {
                text: format!(
                    "  config differs: {} -> {} (not both readable as TOML or as JSON, named by \
                     digest)",
                    short(digest_a),
                    short(digest_b)
                ),
                partial: true,
            });
        }
    };
    Some(match changes {
        Some(Summary { text, partial }) => Summary {
            text: format!("  config differs: {text}"),
            partial,
        },
        None => Summary {
            text: "  config differs in text only, not in value".to_owned(),
            partial: true,
        },
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    fn describe(digest_a: &str, a: &str, digest_b: &str, b: &str) -> Option<String> {
        super::describe(
            digest_a,
            &super::Snapshot::decode(a),
            digest_b,
            &super::Snapshot::decode(b),
        )
        .map(|line| line.text)
    }

    #[test]
    fn changed_added_and_removed_paths_are_named() {
        let a = "[datasets.denmark]\nbbox = \"1,2,3,4\"\nkeep = 1\nold = true\n";
        let b = "[datasets.denmark]\nbbox = \"1,2,3,5\"\nkeep = 1\nnew = [1]\n";
        assert_eq!(
            describe("a", a, "b", b).unwrap(),
            "  config differs: datasets.denmark.bbox \"1,2,3,4\" -> \"1,2,3,5\", +datasets.denmark.new = [1], -datasets.denmark.old = true"
        );
        assert_eq!(describe("a", a, "a", b), None);
    }

    #[test]
    fn json_text_reads_and_unreadable_text_is_named_by_digest() {
        assert_eq!(
            describe("a", r#"{"x": {"y": 1}}"#, "b", r#"{"x": {"y": 2}}"#).unwrap(),
            "  config differs: x.y 1 -> 2"
        );
        assert!(
            describe("aaaaaaaaaa", "= nope", "bbbbbbbbbb", "{}")
                .unwrap()
                .contains("aaaaaaaa -> bbbbbbbb")
        );
        assert_eq!(
            describe("a", "x = 1\n", "b", "x   =   1\n").unwrap(),
            "  config differs in text only, not in value"
        );
    }

    #[test]
    fn values_json_cannot_hold_still_compare_as_themselves() {
        assert_eq!(
            describe("a", "x = inf\ny = nan\n", "b", "x = -inf\ny = nan\n").unwrap(),
            "  config differs: x inf -> -inf"
        );
    }

    #[test]
    fn a_long_change_list_is_counted() {
        let a: String = (0..9).map(|i| format!("k{i} = 0\n")).collect();
        let b: String = (0..9).map(|i| format!("k{i} = 1\n")).collect();
        assert!(describe("a", &a, "b", &b).unwrap().ends_with(", +3 more"));
    }

    /// Edits all over the project's config leave an entry to each other
    /// section, and an edited script shows the edit on one line.
    #[test]
    fn many_config_edits_do_not_hide_an_edited_script() {
        let stored = |v: u32| {
            let keys: String = (0..9).map(|i| format!("k{i} = {v}\n")).collect();
            let body = "-- setup\n".repeat(40);
            format!(
                "[config.bench.other]\n{keys}[script]\nname = \"cat\"\n\
                 source = '''\n{body}local n = {v}\nreturn n\n'''\n"
            )
        };
        let line = describe("a", &stored(1), "b", &stored(2)).unwrap();
        assert!(line.contains("config.bench.other.k0 1 -> 2"), "{line}");
        assert!(
            line.contains("local n = 1\\nreturn n\\n\" -> ...\""),
            "{line}"
        );
        assert!(
            line.contains("local n = 2\\nreturn n\\n\", +4 more"),
            "{line}"
        );
        assert!(!line.contains('\n'), "{line}");
    }
}
