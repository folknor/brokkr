//! Working-tree scope for check planning and diagnostic ordering.

use crate::output::ConsoleSession;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::error::DevError;

mod tree;
pub(crate) use tree::ScanReads;
#[cfg(test)]
pub(crate) use tree::leave_unfinished;
pub(crate) use tree::{TreeSnapshot, check_script_inputs, read_repairable_text, recover_repair};

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
pub(crate) fn test_git_tree(console: &ConsoleSession, module: &str, name: &str) -> PathBuf {
    let root = crate::test_scratch::SCRATCH.dir(module, name);
    let status = crate::output::child::command_status(
        console,
        crate::git::git_command()
            .args(["init", "--quiet", "--template="])
            .current_dir(&root),
    )
    .expect("git is available");
    assert!(status.success(), "git init failed in {}", root.display());
    root
}

/// Files with unstaged changes: modified in the working tree relative to the
/// index, plus untracked files git does not ignore (a new file is unstaged
/// too). Paths are relative to `project_root`, the directory cargo and the
/// scanners report paths against.
///
/// Staged and committed changes do not count: the priority is the edit in
/// progress, and a file staged for commit is one the author has already
/// signed off on.
///
/// `None` when git cannot be asked (not a repository); callers then treat
/// every error as a candidate.
pub fn unstaged_files(console: &ConsoleSession, project_root: &Path) -> Option<HashSet<PathBuf>> {
    let status = crate::tree_policy::View::current()
        .and_then(|view| crate::git::TreeState::read_for_check(console, project_root, &view));
    match status.and_then(|s| s.unstaged) {
        Ok(paths) => Some(paths),
        Err(error) => {
            log_status_failure(
                console,
                "cannot prioritize working tree diagnostics for",
                project_root,
                &error,
            );
            None
        }
    }
}

fn log_status_failure(console: &ConsoleSession, action: &str, root: &Path, error: &DevError) {
    if !matches!(error, DevError::Interrupted) {
        console.detail(&format!("{action} {}: {error}", crate::output::path(root)));
    }
}

/// What kind of work is uncommitted in the working tree.
///
/// The markdown shortcut is an edit-loop policy. Markdown can be compiled
/// into help or doctests. Cargo depfiles would cover only previously run
/// builds, and searching Rust for include calls misses generated and macro
/// inputs. Keep the explicit policy and let `--force-rust` ask for a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dirt {
    /// Not a git repo, or git could not be asked. Never shortens a run: the
    /// shortcut is an inference from evidence, and there is none here.
    Unknown,
    /// Nothing uncommitted. A full run - a clean tree is exactly the state a
    /// complete check is *for*, and shortening it would make the common
    /// pre-commit invocation prove nothing.
    Clean,
    /// Every uncommitted path is markdown.
    ProseOnly,
    /// At least one uncommitted path is not markdown.
    Code,
}

/// Classify the bytes of `git status --porcelain=v1 -z`. Split out so the
/// record format - including the second path a rename record carries - is
/// testable without a repository.
#[cfg(test)]
fn classify_status(stdout: &[u8]) -> Dirt {
    parse_status(stdout).0
}

#[cfg(test)]
fn parse_status(stdout: &[u8]) -> (Dirt, Option<HashSet<PathBuf>>) {
    crate::git::TreeState::check_status(stdout)
}

/// Order a diagnostic list for display.
///
/// Items whose path is in `unstaged` come first - an error in the file being
/// edited is the one to fix first - then every other item; each group keeps
/// its input order. `unstaged = None` (no git) leaves the order unchanged.
/// Nothing is ever dropped.
pub fn prioritize<T, F>(items: Vec<T>, get_path: F, unstaged: Option<&HashSet<PathBuf>>) -> Vec<T>
where
    F: Fn(&T) -> &Path,
{
    let (in_unstaged, elsewhere): (Vec<T>, Vec<T>) = match unstaged {
        Some(set) => items
            .into_iter()
            .partition(|item| set.contains(get_path(item))),
        None => (Vec::new(), items),
    };
    in_unstaged.into_iter().chain(elsewhere).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    use std::sync::Arc;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn item(path: &str) -> (PathBuf, &str) {
        (p(path), path)
    }

    fn shown<'a>(ordered: &[(PathBuf, &'a str)]) -> Vec<&'a str> {
        ordered.iter().map(|t| t.1).collect()
    }

    /// The rule: an error in the file being edited comes first, the rest
    /// follow, and none of them is dropped.
    #[test]
    fn unstaged_errors_come_first() {
        let unstaged: HashSet<PathBuf> = ["b", "d"].iter().map(|s| p(s)).collect();
        let items = vec![item("a"), item("b"), item("c"), item("d"), item("e")];
        let ordered = prioritize(items, |t| t.0.as_path(), Some(&unstaged));
        assert_eq!(shown(&ordered), vec!["b", "d", "a", "c", "e"]);
    }

    /// An unstaged set that matches nothing leaves the input order alone.
    #[test]
    fn no_unstaged_match_keeps_the_input_order() {
        let unstaged: HashSet<PathBuf> = [p("z")].into_iter().collect();
        let items = vec![item("a"), item("b"), item("c"), item("d")];
        let ordered = prioritize(items, |t| t.0.as_path(), Some(&unstaged));
        assert_eq!(shown(&ordered), vec!["a", "b", "c", "d"]);
    }

    /// No git means no scope information, so the order is left untouched.
    #[test]
    fn no_git_keeps_the_input_order() {
        let items = vec![item("a"), item("b"), item("c")];
        let ordered = prioritize(items, |t| t.0.as_path(), None);
        assert_eq!(shown(&ordered), vec!["a", "b", "c"]);
    }

    #[test]
    fn empty_status_is_a_clean_tree() {
        assert_eq!(classify_status(b""), Dirt::Clean);
    }

    #[test]
    fn markdown_only_changes_are_prose() {
        let status = b" M docs/guide.md\0?? notes/todo.MARKDOWN\0A  README.MD\0";
        assert_eq!(classify_status(status), Dirt::ProseOnly);
    }

    #[test]
    fn status_snapshot_prioritizes_worktree_and_untracked_paths_only() {
        let status = b" M src/edit.rs\0M  src/staged.rs\0?? notes/new.md\0";
        let (dirt, unstaged) = parse_status(status);
        assert_eq!(dirt, Dirt::Code);
        assert_eq!(
            unstaged.unwrap(),
            [p("src/edit.rs"), p("notes/new.md")].into_iter().collect()
        );
    }

    #[test]
    fn inventory_and_priority_use_native_paths_relative_to_the_scan_root() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::ffi::OsStrExt as _;

        let root = test_git_tree(console, "scope", "nested_native_inventory");
        crate::git::run(
            console,
            &root,
            "config",
            ["config", "core.excludesFile", "/dev/null"],
        )
        .expect("isolate git ignores");
        let code = root.join("outside.rs");
        std::fs::write(&code, b"outside the scan root").unwrap();
        let nested = root.join("scan\nroot");
        std::fs::create_dir(&nested).unwrap();
        let raw = Path::new(std::ffi::OsStr::from_bytes(b"guide-\xff.MARKDOWN"));
        std::fs::write(nested.join(raw), b"native name").unwrap();
        std::fs::write(nested.join("ordinary.md"), b"ordinary name").unwrap();

        let tree = TreeSnapshot::load(console, &nested).unwrap();
        let expected: HashSet<PathBuf> = [raw.to_owned(), p("ordinary.md")].into_iter().collect();
        assert_eq!(
            tree.files().iter().cloned().collect::<HashSet<_>>(),
            expected
        );
        assert_eq!(tree.unstaged_files(), Some(&expected));
        assert_eq!(
            tree.read_file(raw).unwrap().unwrap().as_ref(),
            b"native name"
        );
        assert_eq!(tree.dirt(), Dirt::Code);
        std::fs::remove_file(code).unwrap();
        assert_eq!(
            TreeSnapshot::load(console, &nested).unwrap().dirt(),
            Dirt::ProseOnly
        );
    }

    #[test]
    fn snapshot_reuses_file_bytes_and_updates_them_after_a_write() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "tree_snapshot");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "before").unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();

        let first = tree.read_file(Path::new("src/lib.rs")).unwrap().unwrap();
        std::fs::write(root.join("src/lib.rs"), "external change").unwrap();
        let repeated = tree.read_file(Path::new("src/lib.rs")).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &repeated));
        assert_eq!(repeated.as_ref(), b"before");

        let rel = Path::new("src/lib.rs");
        assert!(tree.read_for_edit(rel).is_err());

        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(rel).unwrap().unwrap();
        tree.write_edit(rel, source, b"fixed".to_vec()).unwrap();
        let fixed = tree.read_file(Path::new("src/lib.rs")).unwrap().unwrap();
        assert_eq!(fixed.as_ref(), b"fixed");
    }

    #[test]
    fn presence_and_rust_graph_use_the_same_symlink_target_as_the_scanner() {
        use crate::test_code::Source;

        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "pinned_symlink");
        let selected = Path::new("selected.rs");
        std::fs::write(root.join("original"), b"original").unwrap();
        std::fs::write(root.join("replacement"), b"replacement").unwrap();
        std::os::unix::fs::symlink("original", root.join(selected)).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        assert!(tree.presence(selected).unwrap());
        assert!(!tree.presence(Path::new("late.md")).unwrap());

        std::fs::remove_file(root.join(selected)).unwrap();
        std::os::unix::fs::symlink("replacement", root.join(selected)).unwrap();
        std::fs::write(root.join("late.md"), b"late").unwrap();

        let Source::Present { bytes, .. } = tree.resolve_source(&tree.root().join(selected), 1024)
        else {
            panic!("the graph must use the previously observed target");
        };
        let scanned = tree.read_file(selected).unwrap().unwrap();
        assert!(Arc::ptr_eq(&bytes, &scanned));
        assert_eq!(scanned.as_ref(), b"original");
        assert!(tree.read_file(Path::new("late.md")).unwrap().is_none());
    }

    #[test]
    fn shortened_check_rejects_new_dirt_and_replaced_observations() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "verify_prose_inventory");
        let nested = root.join("member");
        std::fs::create_dir(&nested).unwrap();
        let rel = Path::new("guide.md");
        std::fs::write(nested.join(rel), b"start").unwrap();
        let tree = TreeSnapshot::load(console, &nested).unwrap();
        assert_eq!(tree.dirt(), Dirt::ProseOnly);
        let source = tree.read_for_edit(rel).unwrap().unwrap();
        tree.write_edit(rel, source, b"fixed".to_vec()).unwrap();
        tree.verify_prose(console).unwrap();

        std::fs::write(root.join("outside.rs"), b"new code").unwrap();
        let error = tree.verify_prose(console).unwrap_err();
        assert!(error.to_string().contains("non-markdown"));
        std::fs::remove_file(root.join("outside.rs")).unwrap();

        std::fs::write(nested.join("other.md"), b"other").unwrap();
        let error = tree.verify_prose(console).unwrap_err();
        assert!(error.to_string().contains("inventory changed"));
        std::fs::remove_file(nested.join("other.md")).unwrap();

        std::fs::write(nested.join(rel), b"editor changed it").unwrap();
        let error = tree.verify_prose(console).unwrap_err();
        assert!(error.to_string().contains("guide.md"));
    }

    #[test]
    fn repair_follows_a_stable_link_and_preserves_hard_links() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "stable_repair_link");
        let outside = crate::test_scratch::SCRATCH.dir("scope", "stable_repair_target");
        let target = outside.join("target");
        let alias = outside.join("alias");
        let selected = Path::new("selected.md");
        std::fs::write(&target, b"before").unwrap();
        std::fs::hard_link(&target, &alias).unwrap();
        std::os::unix::fs::symlink(&target, root.join(selected)).unwrap();

        let tree = TreeSnapshot::load(console, &root).unwrap();
        let alias_name = Path::new("alias.md");
        std::os::unix::fs::symlink(&alias, root.join(alias_name)).unwrap();
        let before = tree.read_file(alias_name).unwrap().unwrap();
        let source = tree.read_for_edit(selected).unwrap().unwrap();
        assert!(Arc::ptr_eq(&before, &source.bytes));
        tree.write_edit(selected, source, b"fixed".to_vec())
            .unwrap();
        assert_eq!(std::fs::read_link(root.join(selected)).unwrap(), target);
        assert_eq!(std::fs::read(&alias).unwrap(), b"fixed");
        let fixed = tree.read_file(selected).unwrap().unwrap();
        assert_eq!(fixed.as_ref(), b"fixed");
        assert!(Arc::ptr_eq(
            &fixed,
            &tree.read_file(alias_name).unwrap().unwrap()
        ));
    }

    #[test]
    fn repair_refuses_to_write_through_a_retargeted_link() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "retargeted_repair_link");
        let selected = Path::new("selected.md");
        std::fs::write(root.join("original"), b"before").unwrap();
        std::fs::write(root.join("other"), b"other").unwrap();
        std::os::unix::fs::symlink("original", root.join(selected)).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(selected).unwrap().unwrap();

        std::fs::remove_file(root.join(selected)).unwrap();
        std::os::unix::fs::symlink("other", root.join(selected)).unwrap();
        assert!(
            tree.write_edit(selected, source, b"fixed".to_vec())
                .is_err()
        );
        assert_eq!(std::fs::read(root.join("original")).unwrap(), b"before");
        assert_eq!(std::fs::read(root.join("other")).unwrap(), b"other");
    }

    #[test]
    fn repair_refuses_a_replacement_at_the_same_canonical_path() {
        let console = &crate::output::ConsoleSession::new();
        let root = test_git_tree(console, "scope", "replaced_repair_target");
        let selected = Path::new("selected.md");
        std::fs::write(root.join(selected), b"before").unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(selected).unwrap().unwrap();

        std::fs::rename(root.join(selected), root.join("original")).unwrap();
        std::fs::write(root.join(selected), b"replacement").unwrap();
        assert!(
            tree.write_edit(selected, source, b"fixed".to_vec())
                .is_err()
        );
        assert_eq!(std::fs::read(root.join("original")).unwrap(), b"before");
        assert_eq!(std::fs::read(root.join(selected)).unwrap(), b"replacement");
    }

    #[test]
    fn one_code_file_is_enough_to_make_it_code() {
        let status = b" M docs/guide.md\0 M src/lib.rs\0";
        assert_eq!(classify_status(status), Dirt::Code);
    }

    /// A path with no extension (`Makefile`, `justfile`) is not prose.
    #[test]
    fn extensionless_paths_are_code() {
        assert_eq!(classify_status(b" M Makefile\0"), Dirt::Code);
    }

    /// A rename record carries a second path, and it counts: moving a note on
    /// top of a source file is not a documentation edit.
    #[test]
    fn a_rename_weighs_both_of_its_paths() {
        let renamed = b"R  docs/b.md\0docs/a.md\0";
        assert_eq!(classify_status(renamed), Dirt::ProseOnly);

        let out_of_prose = b"R  src/lib.rs\0notes.md\0";
        assert_eq!(classify_status(out_of_prose), Dirt::Code);

        let into_prose = b"R  docs/a.md\0src/lib.rs\0";
        assert_eq!(classify_status(into_prose), Dirt::Code);
    }

    /// An origin path that happens to look like a status record must be read
    /// as a path, not re-parsed - otherwise its first three bytes vanish.
    #[test]
    fn an_origin_path_is_not_reparsed_as_a_record() {
        // Re-parsing would strip "xy." and leave an extensionless "md".
        let status = b"R  docs/b.md\0xy.md\0";
        assert_eq!(classify_status(status), Dirt::ProseOnly);
    }
}
