//! Run real test harnesses from two copies sharing a store.

use super::{Call, ConsoleSession, DevError, Owner, run};
use std::fs;

#[test]
fn shared_target_runs_each_checkouts_own_tests() -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture("two-copies");
    let mut observed = Vec::new();
    for (order, names) in [["old", "fixed"], ["fixed", "old"]].iter().enumerate() {
        let base = root.join(order.to_string());
        let target = base.join("shared");
        // Both sources predate either build, as with a timestamp-preserving copy.
        for name in names {
            let dir = base.join(name);
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("Cargo.toml"),
                "[workspace]\n[package]\nname='probe'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
            )?;
            fs::write(dir.join("lib.rs"), format!("#[test] fn {name}() {{}}"))?;
        }
        for name in names {
            let dir = base.join(name);
            let reserved = super::cargo_target(&console, &dir, &target)?;
            let args = [
                "test",
                "--lib",
                "--no-run",
                "--target-dir",
                crate::utf8_path::path_str(&target)?,
            ];
            let built = run(
                &console,
                &Call::new(&args, &dir, &[], Owner::entry("probe")),
            )?;
            built.captured.check_success("test build")?;
            let outcome = built.outcome.expect("finished build");
            let [test] = outcome.programs.as_slice() else {
                panic!("{outcome:?}")
            };
            assert_eq!(built.cargo_dir, reserved);
            assert_eq!(super::pins_beside(&test.subject)?, super::pins(&reserved)?);
            let result = crate::output::child::run_captured(
                &console,
                crate::utf8_path::path_str(&test.subject)?,
                &["--list"],
                &dir,
            )?;
            result.check_success("test harness")?;
            let executed = crate::output::child::run_captured(
                &console,
                crate::utf8_path::path_str(&test.subject)?,
                &["--exact", name],
                &dir,
            )?;
            executed.check_success("test harness")?;
            assert!(String::from_utf8_lossy(&executed.stdout).contains("1 passed"));
            observed.push(
                String::from_utf8_lossy(&result.stdout)
                    .lines()
                    .next()
                    .expect("one test")
                    .to_owned(),
            );
        }
    }
    assert_eq!(
        observed,
        ["old: test", "fixed: test", "fixed: test", "old: test"]
    );
    Ok(())
}

#[test]
fn member_build_uses_workspace_target() -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture("member-target");
    let member = root.join("probe");
    fs::create_dir_all(&member)?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['probe']\nresolver='3'\n",
    )?;
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
    )?;
    fs::write(member.join("lib.rs"), "")?;
    fs::write(member.join("brokkr.toml"), "project='probe'\n")?;
    let target = root.join("shared");
    let args = [
        "build",
        "--lib",
        "--target-dir",
        crate::utf8_path::path_str(&target)?,
    ];
    let build = |dir| run(&console, &Call::new(&args, dir, &[], Owner::entry("probe")));
    let first = build(&root)?;
    first.captured.check_success("root build")?;
    let second = build(&member)?;
    second.captured.check_success("member build")?;
    assert_eq!(first.cargo_dir, second.cargo_dir);
    assert!(second.outcome.expect("member build").compiled.is_empty());
    assert_eq!(
        first.cargo_dir,
        super::cargo_target(&console, &member, &target)?
    );
    Ok(())
}

#[test]
fn excluded_path_dependency_alone_can_require_isolation() -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture("excluded-path");
    let target = root.join("shared");
    let mut dirs = Vec::new();
    for name in ["first", "second"] {
        let dir = root.join(name);
        let dep = dir.join("dep");
        fs::create_dir_all(&dep)?;
        fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[workspace]\nexclude=['dep']\n[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n[dependencies]\ndep={{path='dep',optional=true}}\n"
            ),
        )?;
        fs::write(dir.join("lib.rs"), "")?;
        fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname='dep'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(dep.join("lib.rs"), "")?;
        dirs.push(super::cargo_target(&console, &dir, &target)?);
    }
    assert_ne!(dirs[0], dirs[1]);
    Ok(())
}
