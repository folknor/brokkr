//! Price an upgrade in compiler calls on the same checkout and store.

use super::{CHECK, Lab, ONE, PLAIN};
use brokkr_build_store::{BUILD_GENERATION, CONTAINER};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

const TREE: &str = env!("CARGO_BIN_EXE_brokkr");

fn installed() -> Option<PathBuf> {
    let tree = fs::metadata(TREE).unwrap();
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("brokkr"))
        .find(|path| {
            path.metadata().is_ok_and(|file| {
                file.is_file()
                    && file.mode() & 0o111 != 0
                    && (file.dev(), file.ino()) != (tree.dev(), tree.ino())
            })
        })
}

fn generation(version: &str) -> Result<u32, String> {
    // The first participants have a front end but no declaration.
    if !version
        .lines()
        .any(|line| line.starts_with("front:") && !line.contains("missing, no fallback"))
    {
        return Err(format!("no usable installed front end: {version}"));
    }
    version
        .lines()
        .find_map(|line| line.strip_prefix("build generation: "))
        .map_or(Ok(0), |n| {
            n.parse()
                .map_err(|_| format!("unknown build generation {n}"))
        })
}

fn measure(lab: &Lab, binary: &Path) -> Result<Vec<String>, String> {
    let output = lab
        .command(binary)
        .args(CHECK)
        .output()
        .map_err(|e| e.to_string())?;
    let ran = fs::read_to_string(lab.home.join("ran")).map_err(|e| e.to_string())?;
    let mut records: Vec<_> = ran.lines().collect();
    records.sort_unstable();
    if !output.status.success() || records != ONE.split_whitespace().collect::<Vec<_>>() {
        return Err(format!(
            "{} ran {records:?}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let work = fs::read_to_string(lab.home.join("work")).map_err(|e| e.to_string())?;
    Ok(work
        .lines()
        .filter(|line| line.starts_with("cc "))
        .map(str::to_owned)
        .collect())
}

fn baseline(lab: &Lab, path: &Path) -> Result<(u32, Vec<String>), String> {
    let version = lab
        .command(path)
        .arg("--version")
        .output()
        .map_err(|e| e.to_string())?;
    if !version.status.success() {
        return Err(format!(
            "--version failed ({}): {}",
            version.status,
            String::from_utf8_lossy(&version.stderr)
        ));
    }
    let old = generation(&String::from_utf8_lossy(&version.stdout))?;
    let calls = measure(lab, path)?;
    if !lab.target.join(CONTAINER).join("target").is_dir() {
        return Err("installed check left no build store".into());
    }
    if calls.len() != 14 {
        return Err(format!(
            "incompatible cold check ({} compiler calls, expected 14)",
            calls.len()
        ));
    }
    Ok((old, calls))
}

// Match the same target and mode. Comparing a partial rebuild with the
// whole cold run would report flags from every still-fresh unit as lost.
fn target(call: &str) -> (&str, bool, bool, Option<&str>) {
    let name = call
        .split_once(" --crate-name ")
        .unwrap()
        .1
        .split_ascii_whitespace()
        .next()
        .unwrap();
    (
        name,
        call.contains("/clippy-driver "),
        call.contains(" --test "),
        call.split_ascii_whitespace()
            .find(|arg| arg.starts_with("--emit=")),
    )
}

fn flags(call: &str) -> BTreeSet<&str> {
    call.split_ascii_whitespace()
        .filter(|arg| {
            !arg.contains('/')
                && !arg.starts_with("metadata=")
                && !arg.starts_with("extra-filename=")
        })
        .collect()
}

fn evidence(cold: &[String], warm: &[String]) -> String {
    let clippy = warm.iter().filter(|call| target(call).1).count();
    let same = warm.iter().filter(|call| cold.contains(call)).count();
    let mut text = format!(
        "{clippy} Clippy, {} rustc, {same} identical compiler commands",
        warm.len() - clippy
    );
    let mut added = BTreeSet::new();
    let mut removed = BTreeSet::new();
    for call in warm.iter().filter(|call| !cold.contains(call)) {
        if let Some(previous) = cold.iter().find(|c| target(c) == target(call)) {
            let before = flags(previous);
            let after = flags(call);
            added.extend(&after - &before);
            removed.extend(&before - &after);
        }
    }
    for (label, changes) in [("added", added), ("removed", removed)] {
        if !changes.is_empty() {
            text.push_str(&format!(", {label} {changes:?}"));
        }
    }
    text
}

#[test]
fn build_sequence_upgrade() {
    let Some(path) = installed() else {
        eprintln!("upgrade: skipped, no installed brokkr on PATH");
        return;
    };
    let lab = Lab::new(22);
    lab.config(PLAIN);
    let (old, cold) = match baseline(&lab, &path) {
        Ok(pair) => pair,
        Err(reason) => {
            eprintln!("upgrade: skipped, {path:?} could not seed the store: {reason}");
            return;
        }
    };
    // Keep the directory open so a reset can't reuse its inode.
    let target = lab.target.join(CONTAINER).join("target");
    let original = fs::File::open(&target).unwrap();
    let warm = measure(&lab, Path::new(TREE))
        .unwrap_or_else(|error| panic!("upgrade: tree check failed: {error}"));
    let (new, reason) = BUILD_GENERATION;
    let cost = format!(
        "upgrade: {} builds repeated after {} cold builds",
        warm.len(),
        cold.len()
    );
    if warm.is_empty() {
        eprintln!("{cost}");
        return;
    }
    let mut detail = evidence(&cold, &warm);
    if original.metadata().unwrap().ino() != target.metadata().unwrap().ino() {
        detail.push_str(", store replaced its target directory");
    }
    let report = format!("{cost} ({detail}), generation {old} to {new}");
    assert!(
        declared(old, BUILD_GENERATION),
        "{report}, undeclared: advance BUILD_GENERATION with a reason for an intentional loss"
    );
    eprintln!("{report}, declared: {reason}");
}

fn declared(old: u32, (new, reason): (u32, &str)) -> bool {
    new > old && !reason.trim().is_empty()
}

#[test]
fn only_a_new_declaration_covers_an_upgrade() {
    assert_eq!(generation("front:   brokkr-cargo").unwrap(), 0);
    assert!(generation("front:   missing, no fallback").is_err());
    let old = generation("build generation: 3\nfront:   brokkr-cargo").unwrap();
    assert!(!declared(old, (3, "previous reset")));
    assert!(!declared(old, (2, "downgrade")));
    assert!(!declared(old, (4, " ")));
    assert!(declared(old, (5, "new fingerprint method")));
}

#[test]
fn a_partial_rebuild_compares_only_matching_outputs() {
    let cold = [
        "cc rustc --crate-name app --test --emit=dep-info,metadata".to_owned(),
        "cc rustc --crate-name app --test --emit=dep-info,metadata,link -Z old".to_owned(),
    ];
    let warm = [cold[1].replace("-Z old", "-Z new")];
    let detail = evidence(&cold, &warm);
    assert!(detail.contains("old") && detail.contains("new"), "{detail}");
    assert!(!detail.contains("--emit"), "{detail}");
    assert!(!evidence(&cold, &cold).contains("added"));
}
