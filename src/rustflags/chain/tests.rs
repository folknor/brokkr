//! Cargo config selection, includes and environment merging tests.

#![allow(clippy::unwrap_used)]
use super::*;

use crate::rustflags::merged_config_env;

#[test]
fn config_snapshot_includes_cargo_documents_in_precedence_order() {
    let root = crate::test_scratch::SCRATCH
        .dir("rustflags", "cargo_config_includes")
        .canonicalize()
        .unwrap();
    let cargo_dir = root.join(".cargo");
    std::fs::create_dir_all(&cargo_dir).unwrap();
    std::fs::write(
        cargo_dir.join("config.toml"),
        "include = [\"first.toml\", \"second.toml\"]\n",
    )
    .unwrap();
    std::fs::write(cargo_dir.join("first.toml"), "[build]\nrustflags = []\n").unwrap();
    std::fs::write(cargo_dir.join("second.toml"), "[build]\nrustflags = []\n").unwrap();

    let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
    let files = read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).unwrap();
    let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    assert_eq!(paths.first(), Some(&cargo_dir.join("config.toml")));
    assert_eq!(paths.get(1), Some(&cargo_dir.join("second.toml")));
    assert_eq!(paths.get(2), Some(&cargo_dir.join("first.toml")));
}

/// Cargo's probe: the legacy file when it opens, else `config.toml` when
/// it exists, a directory at either spelling included.
#[test]
fn config_selection_follows_cargos_probe() {
    let both = crate::test_scratch::SCRATCH.dir("rustflags", "select_both");
    std::fs::write(both.join("config"), "").unwrap();
    std::fs::write(both.join("config.toml"), "").unwrap();
    assert_eq!(selected_config_file(&both), Some(both.join("config")));

    let modern = crate::test_scratch::SCRATCH.dir("rustflags", "select_modern");
    std::fs::write(modern.join("config.toml"), "").unwrap();
    assert_eq!(
        selected_config_file(&modern),
        Some(modern.join("config.toml"))
    );

    let neither = crate::test_scratch::SCRATCH.dir("rustflags", "select_neither");
    assert_eq!(selected_config_file(&neither), None);

    // A directory is selected and then fails to read, as cargo fails.
    let root = crate::test_scratch::SCRATCH.dir("rustflags", "select_directory");
    std::fs::create_dir_all(root.join(".cargo/config.toml")).unwrap();
    assert_eq!(
        selected_config_file(&root.join(".cargo")),
        Some(root.join(".cargo/config.toml"))
    );
    let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
    assert!(read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).is_err());
}

/// `[env]` merges per key across the chain: a higher table that only
/// sets `force` keeps the lower `value`, which anchors `relative` at the
/// file that supplied it; a string meeting a table refuses.
#[test]
fn config_env_merges_per_key_as_cargo_merges() {
    let root = crate::test_scratch::SCRATCH.dir("rustflags", "env_merge");
    let inner = root.join("inner");
    std::fs::create_dir_all(inner.join(".cargo")).unwrap();
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "[env]\nFOO = { value = \"data\", relative = true }\nBAR = \"low\"\n",
    )
    .unwrap();
    std::fs::write(
        inner.join(".cargo/config.toml"),
        "[env]\nFOO = { force = true }\nBAR = \"high\"\n",
    )
    .unwrap();
    let files = read_config_files_under(&inner, EffectiveEnv::new(&[("CARGO_HOME", "h")])).unwrap();
    let env = merged_config_env(&files).unwrap();
    let foo = env.iter().find(|e| e.key == "FOO").unwrap();
    assert!(foo.force);
    let physical = root.canonicalize().unwrap();
    assert_eq!(foo.value, physical.join("data").into_os_string());
    let bar = env.iter().find(|e| e.key == "BAR").unwrap();
    assert_eq!(bar.value, std::ffi::OsStr::new("high"));
    // Ancestor configs can contribute unrelated keys.
    assert_eq!(
        env.iter()
            .filter(|e| matches!(e.key.as_str(), "FOO" | "BAR"))
            .count(),
        2
    );

    std::fs::write(inner.join(".cargo/config.toml"), "[env]\nFOO = \"plain\"\n").unwrap();
    let files = read_config_files_under(&inner, EffectiveEnv::new(&[("CARGO_HOME", "h")])).unwrap();
    assert!(merged_config_env(&files).is_err());
}

/// Two symlinked spellings of one file are two documents, each resolving
/// its relative include against the directory it was reached through.
#[cfg(unix)]
#[test]
fn symlinked_includes_resolve_children_against_the_reached_path() {
    let root = crate::test_scratch::SCRATCH
        .dir("rustflags", "symlinked_includes")
        .canonicalize()
        .unwrap();
    let cargo_dir = root.join(".cargo");
    let shared = root.join("shared");
    for dir in [
        &cargo_dir,
        &cargo_dir.join("a"),
        &cargo_dir.join("b"),
        &shared,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(
        cargo_dir.join("config.toml"),
        "include = [\"a/common.toml\", \"b/common.toml\"]\n",
    )
    .unwrap();
    std::fs::write(
        shared.join("common.toml"),
        "include = [{ path = \"child.toml\", optional = true }]\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(shared.join("common.toml"), cargo_dir.join("a/common.toml"))
        .unwrap();
    std::os::unix::fs::symlink(shared.join("common.toml"), cargo_dir.join("b/common.toml"))
        .unwrap();
    std::fs::write(cargo_dir.join("b/child.toml"), "[build]\ntarget = \"x\"\n").unwrap();

    let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
    let files = read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).unwrap();
    // Ancestors above the scratch root may hold real configs; only the
    // scratch root's own chain is under test.
    let paths: Vec<PathBuf> = files
        .iter()
        .map(|(path, _)| path.clone())
        .filter(|path| path.starts_with(&root))
        .collect();
    assert_eq!(
        paths,
        vec![
            cargo_dir.join("config.toml"),
            cargo_dir.join("b/common.toml"),
            cargo_dir.join("b/child.toml"),
            cargo_dir.join("a/common.toml"),
        ]
    );
}

/// Cargo's include set is per root and never cleared: one file included
/// twice under a root refuses, while a file reached from two roots is
/// read once per root.
#[test]
fn include_repeats_refuse_within_a_root_and_repeat_across_roots() {
    let root = crate::test_scratch::SCRATCH
        .dir("rustflags", "include_repeats")
        .canonicalize()
        .unwrap();
    let inner = root.join("inner");
    std::fs::create_dir_all(inner.join(".cargo")).unwrap();
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(root.join(".cargo/shared.toml"), "[build]\nrustflags = []\n").unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "include = [\"shared.toml\"]\n",
    )
    .unwrap();
    std::fs::write(
        inner.join(".cargo/config.toml"),
        "include = [\"../../.cargo/shared.toml\"]\n",
    )
    .unwrap();
    let cargo_home = [("CARGO_HOME", "empty-cargo-home")];
    let files = read_config_files_under(&inner, EffectiveEnv::new(&cargo_home)).unwrap();
    let shared = files
        .iter()
        .filter(|(path, _)| *path == root.join(".cargo/shared.toml"))
        .count();
    assert_eq!(shared, 2, "{files:?}");

    std::fs::write(
        root.join(".cargo/config.toml"),
        "include = [\"shared.toml\", \"./shared.toml\"]\n",
    )
    .unwrap();
    assert!(read_config_files_under(&root, EffectiveEnv::new(&cargo_home)).is_err());
}
