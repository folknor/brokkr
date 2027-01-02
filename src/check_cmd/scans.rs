//! Successful file scans from this invocation's early worker. A hit still
//! runs the phase under the lock, including its reads and normal reporting.
//! Scripts and dependency checks have inputs outside this interface.

use super::{LazyTree, Phase};
use crate::scope::{ScanReads, TreeSnapshot};
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Serialize, Deserialize)]
pub(crate) struct Scans(Vec<Pass>);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pass {
    phase: String,
    reads: ScanReads,
    expected: Option<String>,
    pub(super) files: usize,
    pub(super) warnings: Vec<String>,
}

impl Scans {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn clean_files(&self) -> Option<std::collections::HashSet<&str>> {
        self.0
            .iter()
            .find(|pass| pass.phase == Phase::Gremlins.as_str())
            .map(|pass| pass.reads.clean_files())
    }
}

impl LazyTree<'_> {
    pub(super) fn start_scan(
        &self,
        tree: &TreeSnapshot,
        phase: Phase,
        expected: Option<&str>,
    ) -> Option<&Pass> {
        if self.collect.is_some() {
            tree.begin_scan();
        }
        self.reuse?.0.iter().find(|pass| {
            pass.phase == phase.as_str()
                && pass.expected.as_deref() == expected
                && pass.reads.matches(tree)
        })
    }

    pub(super) fn passed(
        &self,
        tree: &TreeSnapshot,
        phase: Phase,
        files: usize,
        expected: Option<String>,
        warnings: &[String],
    ) {
        if let Some(scans) = self.collect
            && let Some(reads) = tree.end_scan()
        {
            scans.borrow_mut().0.push(Pass {
                phase: phase.as_str().into(),
                reads,
                files,
                expected,
                warnings: warnings.to_vec(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::check_cmd::{repair_gremlins, run_gremlins, run_textlint};
    use crate::output::ConsoleSession;
    use crate::scope::test_git_tree;
    use std::fs;

    #[test]
    fn early_scans_recheck_the_locked_bytes_and_inventory() {
        let console = &ConsoleSession::new();
        let root = test_git_tree(console, "check", "early_scans");
        let path = root.join("page.md");
        fs::write(&path, "good\n").unwrap();
        let rules = crate::config::parse_textlint(
            &toml::from_str(
                r#"
            [[textlint]]
            name = "word"
            paths = ["*.md"]
            pattern = "fail"
            message = "forbidden"
            require_live_paths = true
        "#,
            )
            .unwrap(),
        )
        .unwrap();
        let scans = std::cell::RefCell::default();
        let worker = LazyTree::collecting(&root, &scans);
        run_gremlins(console, &worker, None).unwrap();
        run_textlint(console, &worker, &rules).unwrap();
        let wire = serde_json::to_string(&scans.into_inner()).unwrap();
        let scans: Scans = serde_json::from_str(&wire).unwrap();
        let locked = || {
            let mut tree = LazyTree::new(&root);
            tree.reuse = Some(&scans);
            tree
        };
        let hit = |tree: &LazyTree<'_>| {
            tree.start_scan(tree.get(console).unwrap(), Phase::Textlint, None)
                .is_some()
        };
        let tree = locked();
        assert!(hit(&tree));
        fs::write(&path, "fail\n").unwrap();
        // The locked snapshot must still police a markdown-only verdict.
        assert!(
            tree.get(console)
                .unwrap()
                .change(console)
                .unwrap()
                .is_some()
        );
        assert!(!hit(&locked()));
        assert!(run_textlint(console, &locked(), &rules).is_err());

        fs::write(&path, "good\n").unwrap();
        assert!(hit(&locked()));
        fs::write(root.join("new.md"), "fail\n").unwrap();
        assert!(!hit(&locked()));
        assert!(run_textlint(console, &locked(), &rules).is_err());

        fs::write(&path, "a \u{2014} b\n").unwrap();
        let clean = scans.clean_files().unwrap();
        let (files, result) = repair_gremlins(console, &root, None, Some(&clean));
        result.unwrap();
        assert_eq!(files, 1);
        assert_eq!(fs::read_to_string(path).unwrap(), "a - b\n");
    }

    #[test]
    fn early_scans_follow_ignored_and_absent_sources_and_canonical_names() {
        let console = &ConsoleSession::new();
        let root = test_git_tree(console, "check", "early_sources");
        fs::write(root.join(".gitignore"), "*.rs\n").unwrap();
        let module = root.join("mod.rs");
        let link = root.join("link.rs");
        let missing = root.join("either.rs");
        fs::write(&module, "mod a;").unwrap();
        std::os::unix::fs::symlink(&module, &link).unwrap();
        let tree = || TreeSnapshot::load(console, &root).unwrap();
        let worker = tree();
        worker.begin_scan();
        worker.resolve_source(&link, 100);
        worker.resolve_source(&missing, 100);
        let reads = worker.end_scan().unwrap();
        assert!(reads.matches(&tree()));
        fs::write(&missing, "").unwrap();
        assert!(!reads.matches(&tree()));
        fs::remove_file(&missing).unwrap();
        fs::write(&module, "mod b;").unwrap();
        assert!(!reads.matches(&tree()));
        fs::write(&module, "mod a;").unwrap();
        assert!(reads.matches(&tree()));
        fs::remove_file(&link).unwrap();
        fs::write(&link, "mod a;").unwrap();
        assert!(!reads.matches(&tree()));
    }
}
