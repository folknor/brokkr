#![allow(clippy::unwrap_used)]

use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

const DATA: usize = 256 * 1024;

fn scratch(name: &str) -> PathBuf {
    crate::test_scratch::SCRATCH.dir("removal", name)
}

fn file(path: &Path) -> u64 {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![7u8; DATA]).unwrap();
    File::open(path).unwrap().sync_all().unwrap();
    allocated(fs::metadata(path).unwrap().blocks())
}

fn remove(tally: &Tally, path: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    remove_tree(
        tally,
        &File::open(parent)?,
        name,
        Accept::DirectoryOrLink,
        None,
        path,
    )
}

fn bytes(tally: &Tally) -> u64 {
    tally.counts().bytes
}

fn dir_bytes(path: &Path) -> u64 {
    allocated(fs::metadata(path).unwrap().blocks())
}

#[test]
fn an_inode_is_credited_at_its_last_link_and_a_kept_one_never() {
    let root = scratch("links");
    let [artifacts, serve, pin] = ["artifacts", "serve", "pin"].map(|name| root.join(name));
    let size = file(&artifacts.join("ended"));
    file(&artifacts.join("pinned"));
    fs::create_dir(&serve).unwrap();
    fs::create_dir(&pin).unwrap();
    fs::hard_link(artifacts.join("ended"), serve.join("ended")).unwrap();
    fs::hard_link(artifacts.join("ended"), artifacts.join("again")).unwrap();
    fs::hard_link(artifacts.join("pinned"), pin.join("pinned")).unwrap();

    let tally = Tally::default();
    let own = dir_bytes(&artifacts);
    remove(&tally, &artifacts).unwrap();
    assert_eq!(bytes(&tally), own);
    assert!(tally.removed_anything());
    let own = own + dir_bytes(&serve);
    remove(&tally, &serve).unwrap();
    assert_eq!(bytes(&tally), own + size);
    assert!(pin.join("pinned").exists());
}

#[test]
fn a_failed_removal_is_credited_for_what_went_and_a_retry_for_the_rest() {
    let root = scratch("partial");
    let tree = root.join("tree");
    let first = file(&tree.join("a"));
    let locked = tree.join("locked");
    let second = file(&locked.join("b"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    // Root ignores the mode, so there is no failure to observe.
    if fs::write(locked.join("probe"), b"").is_ok() {
        return;
    }
    let tally = Tally::default();
    let error = remove(&tally, &tree).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(bytes(&tally), first);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let dirs = dir_bytes(&tree) + dir_bytes(&locked);
    remove(&tally, &tree).unwrap();
    assert_eq!(bytes(&tally), first + second + dirs);
}

#[test]
fn operands_are_links_or_directories_and_only_an_absent_one_is_not_found() {
    let root = scratch("operands");
    let kept = root.join("kept");
    file(&kept.join("data"));
    let tally = Tally::default();
    assert_eq!(
        remove(&tally, &root.join("absent")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(!tally.removed_anything());
    assert_eq!(tally.summary(), None);
    let plain = root.join("plain");
    file(&plain);
    assert_eq!(
        remove(&tally, &plain).unwrap_err().raw_os_error(),
        Some(libc::ENOTDIR)
    );
    for target in [kept.clone(), root.join("dangling-target")] {
        let link = root.join("link");
        symlink(&target, &link).unwrap();
        let parent = File::open(&root).unwrap();
        let name = OsStr::new("link");
        assert!(remove_tree(&tally, &parent, name, Accept::Directory, None, &link).is_err());
        remove(&tally, &link).unwrap();
        assert!(link.symlink_metadata().is_err());
    }
    let parent = File::open(&root).unwrap();
    let other = Some((0, 0));
    let name = OsStr::new("kept");
    assert!(remove_tree(&tally, &parent, name, Accept::Directory, other, &kept).is_err());
    assert!(kept.join("data").exists() && plain.exists());
}

#[test]
fn an_unsearchable_empty_directory_and_links_in_the_tree_go() {
    let root = scratch("modes");
    let outside = root.join("outside");
    file(&outside.join("data"));
    let tree = root.join("tree");
    // Wide enough that a restarted listing or a held descriptor would show.
    for n in 0..300 {
        fs::create_dir_all(tree.join(format!("{n}/deep/er"))).unwrap();
    }
    let empty = tree.join("0/deep/empty");
    fs::create_dir(&empty).unwrap();
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o400)).unwrap();
    symlink(&outside, tree.join("1/out")).unwrap();
    remove(&Tally::default(), &tree).unwrap();
    assert!(!tree.exists());
    assert!(outside.join("data").exists());
}

#[test]
fn clearing_a_directory_keeps_it_and_the_named_entry() {
    let root = scratch("clear");
    file(&root.join("marker"));
    file(&root.join("debug/deps/x"));
    file(&root.join("loose"));
    let dir = File::open(&root).unwrap();
    clear_dir(&Tally::default(), &dir, OsStr::new("marker"), &root).unwrap();
    let left: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["marker"]);
}

#[test]
fn a_mount_is_refused_as_an_operand() {
    let error = open_dir(&File::open("/").unwrap(), OsStr::new("proc")).unwrap_err();
    assert!(error.to_string().contains("across a mount"), "{error}");
}

#[test]
fn a_childs_removal_is_credited_by_what_it_left() {
    let root = scratch("child");
    let tree = root.join("tree");
    let linked = file(&tree.join("a"));
    fs::hard_link(tree.join("a"), tree.join("b")).unwrap();
    let rest = file(&tree.join("sub/c"));
    let tally = Tally::default();
    assert!(tally.inventory(&tree).is_none());
    tally.measure_children();

    let before = tally.inventory(&tree);
    fs::remove_file(tree.join("a")).unwrap();
    fs::remove_file(tree.join("b")).unwrap();
    tally.settle(before, &tree);
    assert_eq!(bytes(&tally), linked);

    let dirs = dir_bytes(&tree) + dir_bytes(&tree.join("sub"));
    let before = tally.inventory(&tree);
    fs::remove_dir_all(&tree).unwrap();
    tally.settle(before, &tree);
    assert_eq!(bytes(&tally), linked + rest + dirs);
    assert!(!tally.counts().unmeasured);
}

#[test]
fn an_incomplete_inventory_is_never_subtracted() {
    let root = scratch("incomplete");
    file(&root.join("a"));
    let partial = || {
        let mut inventory = Inventory::of(&root);
        inventory.complete = false;
        Some(inventory)
    };
    let tally = Tally::default();
    let before = partial();
    fs::remove_file(root.join("a")).unwrap();
    tally.settle(before, &root);
    assert_eq!(bytes(&tally), 0);
    assert_eq!(
        tally.summary().unwrap(),
        "freed about 0B (some worktree removals could not be measured)"
    );
}

/// With the tree gone nothing can be counted twice, so what the partial
/// inventory did see is credited: not the directory it could not list, nor
/// a file one of whose links it missed.
#[test]
fn a_partial_inventory_of_a_tree_that_is_gone_is_credited_for_what_it_saw() {
    let root = scratch("partial_gone");
    let tree = root.join("tree");
    let seen = file(&tree.join("a"));
    file(&tree.join("half"));
    let closed = tree.join("closed");
    file(&closed.join("b"));
    fs::hard_link(tree.join("half"), closed.join("half")).unwrap();
    let dirs = dir_bytes(&tree) + dir_bytes(&closed);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(&closed).is_ok();
    let tally = Tally::default();
    tally.measure_children();
    let before = tally.inventory(&tree);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    if readable {
        return;
    }
    fs::remove_dir_all(&tree).unwrap();
    tally.settle(before, &tree);
    assert_eq!(bytes(&tally), seen + dirs);
    assert!(tally.counts().unmeasured);
}

#[test]
fn cargos_figure_is_reported_apart_from_brokkrs() {
    let tally = Tally::default();
    tally.cargo_pass(None);
    assert_eq!(
        tally.summary().unwrap(),
        "freed about 0B, Cargo removal size unknown"
    );
    let tally = Tally::default();
    tally.removed(3 << 29);
    assert_eq!(tally.summary().unwrap(), "freed about 1.5G");
    tally.cargo_pass(Some(1 << 20));
    tally.cargo_pass(Some(1 << 20));
    assert_eq!(
        tally.summary().unwrap(),
        "freed about 1.5G, plus 2.0M by Cargo's count"
    );
    tally.cargo_pass(None);
    assert_eq!(
        tally.summary().unwrap(),
        "freed about 1.5G, plus 2.0M by Cargo's count (incomplete)"
    );
}
