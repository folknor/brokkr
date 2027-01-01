//! Run real test harnesses from two copies sharing a store.

use super::{Call, ConsoleSession, DevError, Owner, run};
use std::fs;

#[test]
fn shared_target_runs_each_checkouts_own_tests() -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture("two-copies");
    let mut observed = Vec::new();
    console.run_msg(&format!(
        "test front end {}",
        crate::output::path(&super::program()?)
    ));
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

#[test]
fn only_the_governed_workspace_gets_a_census() -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture("census");
    let fixture = root.join("fixture");
    let target = root.join("shared");
    let alias = root.join("alias");
    let metadata = |dir: &std::path::Path| {
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\n[package]\nname='p'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(dir.join("lib.rs"), "")?;
        super::metadata::load(&console, dir, super::path_query(), &[], None)
    };
    let other = metadata(&fixture)?;
    let own = metadata(&root)?;
    let config = |text: &str| -> Result<_, DevError> {
        fs::write(root.join("brokkr.toml"), format!("project='probe'\n{text}"))?;
        let detection = super::Detection::load(&console, root.clone(), root.clone())?;
        super::Configuration::new(
            Some(&detection),
            ["RUSTFLAGS", "CARGO_TARGET_DIR"].into_iter(),
        )
    };
    let absent = super::Configuration::new(None, std::iter::empty())?;
    assert!(absent.census(&own).is_none());
    let default = config("")?;
    assert!(default.census(&other).is_none());
    let builds = default.census(&own).expect("governed").builds;
    assert!(builds.iter().any(|b| b.sweep == super::NO_SWEEPS));
    let members = |cfg: &super::Configuration| {
        cfg.census(&own)
            .expect("governed")
            .builds
            .into_iter()
            .filter(|b| b.sweep == crate::check_cmd::MEMBER_BUILDS)
            .count()
    };
    assert_eq!(members(&default), 0);
    assert_eq!(members(&config("[member_check]")?), 1);
    assert_eq!(members(&config("[member_check]\nwhen='off'")?), 0);
    assert_eq!(
        members(&config(
            "[member_check]\nskip=[{package='p', reason='test'}]"
        )?),
        0
    );
    assert_eq!(members(&config("[member_check]\ntargets=['bins']")?), 0);
    assert_eq!(
        default.inherited_override(&Default::default()).as_deref(),
        Some("inherited RUSTFLAGS")
    );
    assert_eq!(
        default.inherited_override(&[("RUSTFLAGS".into(), "-g".into())].into()),
        None
    );

    let open = |path, metadata| {
        super::store(
            &console,
            None,
            path,
            &super::path_packages(metadata),
            metadata,
            None,
        )
    };
    let first = open(&target, &other)?;
    std::os::unix::fs::symlink(&target, &alias)?;
    assert!(std::ptr::eq(first, open(&alias, &own)?));
    Ok(())
}

#[test]
fn inherited_flags_keep_a_full_test_build_warm() -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture("inherited-flags");
    let target = root.join("target");
    fs::create_dir_all(root.join("tests"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\n[package]\nname='probe'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    for name in ["deadline", "harness_version"] {
        fs::write(
            root.join(format!("tests/{name}.rs")),
            "#[test] fn passes() {}",
        )?;
    }
    let cfg = super::Configuration::new(None, ["RUSTDOCFLAGS"].into_iter())?;
    let part =
        |value: &str| cfg.inherited_part(None, &[("RUSTDOCFLAGS".into(), value.into())].into());
    assert_ne!(part("-Dwarnings"), part("-Awarnings"));
    let metadata = super::metadata::load(&console, &root, super::path_query(), &[], None)?;
    let members = super::WorkspaceMembers::of(&metadata);
    let packages = super::path_packages(&metadata);
    for (i, args) in [
        &["test", "--tests"][..],
        &["test", "--test", "deadline"],
        &["test", "--tests"],
    ]
    .into_iter()
    .enumerate()
    {
        let owner = Owner {
            reason: cfg.inherited_override(&Default::default()),
            part: part("-Dwarnings"),
            ..Owner::command("test", "all")
        };
        let call = Call::new(args, &root, &[("RUSTDOCFLAGS", "-Dwarnings")], owner);
        let mut request = super::request::parse(args, &root, &members)?;
        request.use_checksums();
        // Reopen and release each time, as separate invocations would.
        let store = super::Store::open(&target, &root.metadata()?)?;
        let mut attempt = store.begin(&call.owner.work(&root), &packages, &mut request)?;
        let prepared = crate::output::child::prepare_front_end(&console, &call)?;
        crate::output::child::run_front_end(
            &console,
            &super::program()?,
            &attempt.request(),
            &call,
            prepared,
            Some((store.root(), &request.target_dir)),
        )?
        .check_success("test build")?;
        let outcome = attempt.finish()?.outcome.expect("completed");
        assert_eq!(outcome.programs.len(), if i == 1 { 1 } else { 2 });
        if i > 0 {
            assert!(outcome.compiled.is_empty(), "{:?}", outcome.compiled);
        }
        attempt.release()?;
    }
    Ok(())
}

#[test]
fn release_rotation_keeps_widened_roots() -> Result<(), DevError> {
    release_rotation(true)
}

#[test]
fn release_rotation_drops_removed_packages() -> Result<(), DevError> {
    release_rotation(false)
}

fn release_rotation(lto: bool) -> Result<(), DevError> {
    let console = ConsoleSession::new();
    let root = crate::test_scratch::cargo_fixture(if lto { "wide" } else { "ordinary" });
    let target = root.join("target");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers=['a','b']\nresolver='3'\n[profile.release]\nlto={lto}\nopt-level=0\n"
        ),
    )?;
    for name in ["a", "b"] {
        let dir = root.join(name);
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n"
            ),
        )?;
        fs::write(dir.join("lib.rs"), "")?;
    }
    let metadata = super::metadata::load(&console, &root, super::path_query(), &[], None)?;
    let members = super::WorkspaceMembers::of(&metadata);
    let packages = super::path_packages(&metadata);
    let mut extra = None;
    for i in 0..3 {
        let both = !lto && i == 0;
        let group = if both { "'a','b'" } else { "'a'" };
        fs::write(
            root.join("brokkr.toml"),
            format!(
                "project='probe'\n[[check]]\nname='release'\nresolve='workspace'\nprofile='release'\npackages=[{group}]\n[[check]]\nname='dev'\nresolve='workspace'\npackages=['a']\n"
            ),
        )?;
        let detection = super::Detection::load(&console, root.clone(), root.clone())?;
        let cfg = super::Configuration::new(Some(&detection), std::iter::empty())?;
        let census = cfg.census(&metadata).expect("governed");
        let store = super::Store::open(&target, &root.metadata()?)?;
        store.reconcile(&root, &census)?;
        let mut args = vec!["test", "--resolve=workspace", "--tests", "-p", "a"];
        if both {
            args.extend(["-p", "b"]);
        }
        if i != 1 {
            args.push("--release");
        }
        let owner = Owner::entry(if i == 1 { "dev" } else { "release" });
        let mut work = owner.work(&root);
        work.config = census.config;
        let call = Call::new(&args, &root, &[], owner);
        let mut request = super::request::parse(&args, &root, &members)?;
        request.use_checksums();
        let mut attempt = store.begin(&work, &packages, &mut request)?;
        let prepared = crate::output::child::prepare_front_end(&console, &call)?;
        crate::output::child::run_front_end(
            &console,
            &super::program()?,
            &attempt.request(),
            &call,
            prepared,
            Some((store.root(), &request.target_dir)),
        )?
        .check_success("test build")?;
        let finished = attempt.finish()?;
        let plan = finished.plan.expect("plan");
        let outcome = finished.outcome.expect("completed");
        assert_eq!(plan.widened, lto && i != 1);
        if i == 0 {
            extra = Some(
                plan.units
                    .iter()
                    .find(|u| u.package == "b")
                    .expect("b built")
                    .dir
                    .clone(),
            );
        }
        if i == 2 {
            assert!(outcome.compiled.is_empty(), "{:?}", outcome.compiled);
        }
        attempt.release()?;
        store.collect()?;
        if i == 1 && !lto {
            assert!(!extra.as_ref().expect("first build").exists());
        }
    }
    Ok(())
}
