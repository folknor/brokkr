//! Price an upgrade in compiler calls on the same checkout and store.

use super::{Any, CHECK, Lab, ONE, PLAIN, TEST};
use brokkr_build_store::{Compatibility, SCHEMA_VERSION};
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

/// A stamp can establish a downgrade even within one schema and generation.
/// Missing local history (including a shallow clone) proves nothing.
fn newer_commit(path: &Path) -> bool {
    let Ok(Some(stamp)) = brokkr_build_stamp::file_stamp(path) else {
        return false;
    };
    let mut git = std::process::Command::new("git");
    for key in brokkr_child_env::GIT_REPOSITORY_ENV {
        git.env_remove(key);
    }
    git.env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "rev-list",
            "-1",
            "--ancestry-path",
            &format!("HEAD..{}", stamp.commit()),
        ])
        .output()
        .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
}

fn installed_generation(lab: &Lab, path: &Path, new: u32) -> Result<u32, String> {
    let out = lab
        .command(path)
        .arg("--version")
        .output()
        .map_err(|e| e.to_string())?;
    let version = String::from_utf8_lossy(&out.stdout);
    if !out.status.success()
        || !version
            .lines()
            .any(|line| line.starts_with("front:") && !line.contains("missing, no fallback"))
    {
        return Err(format!("no usable installed front end ({})", out.status));
    }
    // Installations predating these fields can still seed the measurement.
    let field = |prefix| {
        version
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or("0")
    };
    let generation = field("build generation: ")
        .parse::<u32>()
        .unwrap_or_else(|e| panic!("invalid installed build generation: {e}"));
    let schema = field("build schema: ")
        .parse::<i64>()
        .unwrap_or_else(|e| panic!("invalid installed build schema: {e}"));
    if generation > new || schema > SCHEMA_VERSION || newer_commit(path) {
        return Err(format!(
            "installed brokkr is newer than the tree (generation {generation}, schema {schema})"
        ));
    }
    Ok(generation)
}

#[test]
fn build_sequence_upgrade() {
    let build = Compatibility::compiled()
        .expect("valid compatibility.toml")
        .build;
    let (new, reason) = (build.generation, build.reason);
    let Some(path) = installed() else {
        eprintln!("upgrade: skipped, no installed brokkr on PATH");
        return;
    };
    let lab = Lab::new(22);
    lab.config(PLAIN);
    let old = match installed_generation(&lab, &path, new) {
        Ok(old) => old,
        Err(reason) => {
            eprintln!("upgrade: skipped, {path:?}: {reason}");
            return;
        }
    };

    // Independent homes let the four commands run concurrently and keep
    // check from warming the standalone commands' builds.
    let cases: [(Lab, &[&str], &str); 4] = [
        (lab, CHECK, ONE),
        (Lab::new(30), &["clippy", "-p", "app"], ""),
        (Lab::new(31), TEST, "bin-1-false"),
        (Lab::new(32), &["run", "app", "--release"], "bin-1-false"),
    ];
    let results = std::thread::scope(|scope| {
        let path = &path;
        cases
            .map(|(lab, args, expected)| {
                scope.spawn(move || {
                    lab.config(PLAIN);
                    let tree = Path::new(TREE);
                    let calls = |lab: &Lab, binary| lab.observe(binary, args, expected, Any, 0).1;
                    let cold = calls(&lab, path);
                    let first = calls(&lab, tree);
                    let again = calls(&lab, tree);
                    let control = calls(&lab.cold("control"), tree);
                    (args[0], cold, first, again, control)
                })
            })
            .map(|job| {
                job.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
    });

    let mut total = 0;
    let mut repeated = 0;
    for (name, cold, first, again, control) in results {
        assert!(
            cold > 0,
            "upgrade: no compiler calls observed for installed cold {name}"
        );
        assert!(
            control > 0,
            "upgrade: no compiler calls observed for tree cold {name}, cannot trust measurement"
        );
        eprintln!(
            "upgrade: {name} compiler calls: installed {cold}, tree {first}, again {again}, cold control {control}"
        );
        total += first;
        repeated += again;
    }
    let mut report = format!(
        "upgrade: {total} compiler calls after upgrade, {repeated} on repeat, generation {old} to {new}"
    );
    if new > old {
        report.push_str(&format!(
            ", declaration covers all changes since the installed version: {reason}"
        ));
    }
    assert!(
        repeated == 0,
        "{report}, unchanged commands must reuse builds"
    );
    assert!(
        total == 0 || new > old,
        "{report}, undeclared: advance build.generation in compatibility.toml with a reason for an intentional loss"
    );
    eprintln!("{report}");
}
