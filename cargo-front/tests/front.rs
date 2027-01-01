//! The front end against small projects, and against the toolchain's own cargo.
//!
//! `cargo_finds_our_work_fresh` and `we_find_cargos_work_fresh` are the tests
//! to run when the pinned cargo or the toolchain moves: a difference between
//! the two cargos is silent, and each rebuilds what the other built.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use brokkr_build_plan::{
    Action, DepKind, Domain, Launch, Members, Messages, Mode, Names, Operation, Outcome, Plan,
    Request, Select, SelectTarget, TargetKind, Targets, Unit,
};

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// Members that disagree about `low`'s features, with a build script, a
/// procedural macro, a program, and a library that is also a `cdylib`.
const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        r#"
        [workspace]
        resolver = "3"
        members = ["low", "mac", "mid", "app", "ffi"]
        [profile.slim]
        inherits = "dev"
        lto = "thin"
        "#,
    ),
    (
        "low/Cargo.toml",
        r#"
        [package]
        name = "low"
        version = "0.1.0"
        edition = "2024"
        [features]
        x = []
        y = []
        testing = []
        "#,
    ),
    // Waits while the file `hold` exists, so a test can kill a running build.
    (
        "low/build.rs",
        r#"
        use std::{env, fs, path::Path, thread, time::Duration};
        fn main() {
            let here = env::var("CARGO_MANIFEST_DIR").unwrap();
            let hold = Path::new(&here).join("hold");
            for _ in 0..6000 {
                if !hold.exists() {
                    break;
                }
                fs::write(Path::new(&here).join("waiting"), "").unwrap();
                thread::sleep(Duration::from_millis(10));
            }
            let out = env::var("OUT_DIR").unwrap();
            fs::write(format!("{out}/made.rs"), "pub const MADE: u32 = 7;").unwrap();
            println!("cargo::rerun-if-changed=build.rs");
        }
        "#,
    ),
    (
        "low/src/lib.rs",
        r#"
        //! Low.
        include!(concat!(env!("OUT_DIR"), "/made.rs"));
        /// The features that are on.
        ///
        /// ```
        /// assert_eq!(low::MADE, 7);
        /// ```
        pub fn on() -> usize {
            usize::from(cfg!(feature = "x")) + usize::from(cfg!(feature = "y"))
        }
        /// Whether cargo compiled this as a package it was asked for.
        pub const PRIMARY: bool = option_env!("CARGO_PRIMARY_PACKAGE").is_some();
        "#,
    ),
    (
        "mac/Cargo.toml",
        r#"
        [package]
        name = "mac"
        version = "0.1.0"
        edition = "2024"
        [lib]
        proc-macro = true
        [dependencies]
        low = { path = "../low" }
        "#,
    ),
    (
        "mac/src/lib.rs",
        r"
        //! Mac.
        extern crate proc_macro;
        /// Seven.
        #[proc_macro]
        pub fn seven(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
            low::MADE.to_string().parse().unwrap()
        }
        ",
    ),
    (
        "mid/Cargo.toml",
        r#"
        [package]
        name = "mid"
        version = "0.1.0"
        edition = "2024"
        [dependencies]
        low = { path = "../low", features = ["x"] }
        mac = { path = "../mac" }
        "#,
    ),
    (
        "mid/src/lib.rs",
        r"
        //! Mid.
        /// Seven.
        pub fn seven() -> u32 {
            mac::seven!()
        }
        ",
    ),
    (
        "mid/tests/it.rs",
        r"
        #[test]
        fn it() {
            assert_eq!(mid::seven(), 7);
        }
        ",
    ),
    (
        "app/Cargo.toml",
        r#"
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"
        [dependencies]
        low = { path = "../low", features = ["y"] }
        mid = { path = "../mid" }
        "#,
    ),
    (
        "app/src/main.rs",
        r#"
        fn main() {
            println!("{} {} {}", low::on(), mid::seven(), low::PRIMARY);
        }
        #[test]
        fn low_is_primary() {
            assert!(low::PRIMARY);
        }
        "#,
    ),
    (
        "ffi/Cargo.toml",
        r#"
        [package]
        name = "ffi"
        version = "0.1.0"
        edition = "2024"
        [lib]
        crate-type = ["cdylib", "rlib"]
        [features]
        extra = ["low/testing"]
        [dependencies]
        low = { path = "../low" }
        "#,
    ),
    (
        "ffi/src/lib.rs",
        r"
        //! Ffi.
        /// Made.
        pub extern fn made() -> u32 {
            low::MADE
        }
        ",
    ),
];

struct Project {
    root: PathBuf,
    target: PathBuf,
}

/// What one run of the front end left.
struct Run {
    output: Output,
    plan: Option<Plan>,
    outcome: Option<Outcome>,
}

impl Project {
    fn new(name: &str) -> Self {
        let root = SCRATCH.dir("front", name);
        for (path, text) in FILES {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let target = root.join("target");
        Self { root, target }
    }

    fn request(&self, operation: Operation) -> Request {
        let mut request = Request {
            manifest_path: self.root.join("Cargo.toml"),
            target_dir: self.target.clone(),
            domain: Domain {
                members: Members::Workspace,
                features: Vec::new(),
                all_features: false,
                no_default_features: false,
                platforms: Vec::new(),
                profile: None,
            },
            operation,
            targets: Targets::Default,
            select: Vec::new(),
            action: Action::Compile,
            messages: Messages::Human,
            jobs: None,
            keep_going: false,
            locked: false,
            offline: true,
            config: Vec::new(),
            unstable: Vec::new(),
            plan: self.root.join("plan.json"),
            outcome: self.root.join("outcome.json"),
        };
        request.use_checksums();
        request
    }

    /// A child without what the outer `cargo test` put in our environment.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.current_dir(&self.root).stdin(Stdio::null());
        for name in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_INCREMENTAL",
            "MAKEFLAGS",
            "MFLAGS",
            "CARGO_MAKEFLAGS",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn front(&self, request: &Request) -> Command {
        let path = self.root.join("request.json");
        brokkr_build_plan::write(&path, request).unwrap();
        let mut command = self.command(env!("CARGO_BIN_EXE_brokkr-cargo"));
        command.arg(path);
        command
    }

    fn run(&self, request: &Request) -> Run {
        self.finish(request, self.front(request).output().unwrap())
    }

    fn finish(&self, request: &Request, output: Output) -> Run {
        let plan = request.plan.exists();
        let outcome = request.outcome.exists();
        Run {
            output,
            plan: plan.then(|| brokkr_build_plan::read(&request.plan).unwrap()),
            outcome: outcome.then(|| brokkr_build_plan::read(&request.outcome).unwrap()),
        }
    }

    /// The toolchain's own cargo, on the same target directory.
    fn cargo(&self, args: &[&str]) -> Output {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = self
            .command(cargo)
            .env("CARGO_BUILD_BUILD_DIR", "target")
            .args(args)
            .args([
                "-Zchecksum-freshness",
                "--config",
                r#"build.fingerprint="content""#,
            ])
            .args(["--workspace", "--offline", "--message-format=json"])
            .arg("--target-dir")
            .arg(&self.target)
            .output()
            .unwrap();
        assert!(
            !self.root.join("canary").exists(),
            "Cargo used inherited build-dir"
        );
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        output
    }

    /// Every unit directory on disk.
    fn unit_dirs(&self) -> BTreeSet<PathBuf> {
        let children = |dir: &Path| -> Vec<PathBuf> {
            fs::read_dir(dir).map_or_else(
                |_| Vec::new(),
                |entries| entries.map(|entry| entry.unwrap().path()).collect(),
            )
        };
        children(&self.target)
            .iter()
            .flat_map(|profile| children(&profile.join("build")))
            .flat_map(|package| children(&package))
            .collect()
    }

    fn only_planned(&self, plan: &Plan) {
        let planned = plan.directories();
        for dir in self.unit_dirs() {
            assert!(planned.contains(dir.as_path()), "{dir:?} was not planned");
        }
    }
}

impl Run {
    #[track_caller]
    fn passed(self) -> (Plan, Outcome) {
        assert!(self.output.status.success(), "{}", stderr(&self.output));
        let outcome = self.outcome.unwrap();
        assert_eq!(outcome.error, None);
        (self.plan.unwrap(), outcome)
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn package(name: &str) -> Vec<Select> {
    vec![Select {
        package: name.to_owned(),
        target: None,
    }]
}

fn only(names: &[&str]) -> Members {
    Members::Only(names.iter().map(|&name| name.to_owned()).collect())
}

fn clippy() -> Operation {
    Operation::Clippy { args: Vec::new() }
}

/// `low` as the members use it. The variant the procedural macro links has
/// features of its own, since it runs on the host.
fn low(plan: &Plan) -> &Unit {
    let macros: BTreeSet<u64> = plan
        .units
        .iter()
        .filter(|unit| unit.package == "mac")
        .flat_map(|unit| unit.deps.iter().map(|dep| dep.unit))
        .collect();
    let mut found = plan
        .units
        .iter()
        .filter(|unit| unit.package == "low" && unit.kind == TargetKind::Lib)
        .filter(|unit| !macros.contains(&unit.index))
        .filter(|unit| matches!(unit.mode, Mode::Build | Mode::Check));
    let unit = found.next().unwrap();
    assert!(
        found.next().is_none(),
        "the plan has several variants of low"
    );
    unit
}

fn start(launch: &Launch) -> Output {
    let mut command = Command::new(&launch.argv[0]);
    command.args(&launch.argv[1..]).current_dir(&launch.cwd);
    for (name, value) in &launch.env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command.output().unwrap()
}

#[test]
fn inspection_leaves_missing_and_stale_lockfiles_alone() -> std::io::Result<()> {
    let project = Project::new("inspect");
    let mut request = project.request(Operation::Build);
    request.action = Action::Plan;
    request.locked = true;
    let lock = project.root.join("Cargo.lock");
    assert!(!project.run(&request).output.status.success());
    assert!(!lock.exists());
    let custom = project.root.join("elsewhere/Cargo.lock");
    fs::create_dir(custom.parent().expect("lock directory"))?;
    fs::write(&custom, "version = 4\n")?;
    request
        .config
        .push("resolver.lockfile-path='elsewhere/Cargo.lock'".into());
    assert!(!project.run(&request).output.status.success());
    assert_eq!(fs::read_to_string(&custom)?, "version = 4\n");
    assert!(!lock.exists());
    Ok(())
}

#[test]
fn a_selection_builds_a_part_of_the_same_graph() {
    let whole = Project::new("whole");
    let (_, all) = whole.run(&whole.request(Operation::Test)).passed();

    let parts = Project::new("parts");
    let mut request = parts.request(Operation::Test);
    request.select = package("mid");
    let (first, compiled) = parts.run(&request).passed();
    parts.only_planned(&first);
    assert!(first.units.len() < first.domain_units);
    // `app` asks for `y`, and is in the domain though it wasn't selected.
    assert_eq!(low(&first).features, ["x", "y"]);

    request.select.clear();
    let (rest, more) = parts.run(&request).passed();
    parts.only_planned(&rest);
    assert!(rest.directories().is_superset(&first.directories()));
    assert_eq!(
        compiled.compiled.len() + more.compiled.len(),
        all.compiled.len()
    );

    request.select = package("mid");
    let (again, nothing) = parts.run(&request).passed();
    assert_eq!(again, first);
    assert_eq!(nothing.compiled, []);
}

#[test]
fn members_decide_the_features() {
    let project = Project::new("members");
    // Neither of these may bring the rest of the workspace into a group.
    fs::create_dir(project.root.join(".cargo")).unwrap();
    fs::write(
        project.root.join(".cargo/config.toml"),
        "[unstable]\nfeature-unification = true\n\
         [resolver]\nfeature-unification = \"workspace\"\n",
    )
    .unwrap();
    let mut request = project.request(Operation::Check);
    request.action = Action::Plan;
    let mut features = |members: Members| {
        request.domain.members = members;
        let (plan, _) = project.run(&request).passed();
        low(&plan).features.clone()
    };
    assert_eq!(features(Members::Workspace), ["x", "y"]);
    assert_eq!(features(only(&["low", "mid"])), ["x"]);
    assert_eq!(features(only(&["low"])), [""; 0]);
    assert!(project.unit_dirs().is_empty(), "a plan built something");
}

#[test]
fn a_feature_of_an_unselected_package_is_accepted() {
    let project = Project::new("foreign_feature");
    let mut request = project.request(Operation::Check);
    request.action = Action::Plan;
    request.domain.features = vec!["ffi/extra".to_owned()];
    // `mid` doesn't depend on `ffi`, so `cargo check -p mid` refuses this
    // feature, also when it resolves the whole workspace.
    request.select = package("mid");
    let (plan, _) = project.run(&request).passed();
    assert_eq!(low(&plan).features, ["testing", "x", "y"]);
}

#[test]
fn one_target_can_be_selected() {
    let project = Project::new("one_target");
    let mut request = project.request(Operation::Test);
    request.action = Action::Plan;
    request.select = package("mid");
    request.select[0].target = Some(SelectTarget {
        kind: TargetKind::Test,
        name: Some("it".to_owned()),
    });
    let (plan, _) = project.run(&request).passed();
    let [root] = plan.roots.as_slice() else {
        panic!("{:?}", plan.roots);
    };
    let unit = plan.units.iter().find(|unit| unit.index == *root).unwrap();
    assert_eq!((unit.target.as_str(), unit.mode), ("it", Mode::Test));
    assert_eq!(plan.closure(*root).unwrap(), plan.directories());
}

#[test]
fn a_selection_that_matches_nothing_is_reported() {
    let project = Project::new("unmatched");
    // A program has no doctests.
    let mut request = project.request(Operation::Doctest);
    request.select = package("app");
    let (plan, outcome) = project.run(&request).passed();
    assert_eq!(plan.unmatched, request.select);
    assert_eq!(plan.units, []);
    assert_eq!(outcome.compiled, []);

    request.select = package("lwo");
    let run = project.run(&request);
    assert_eq!(run.output.status.code(), Some(101));
    let error = run.outcome.unwrap().error.unwrap();
    assert!(error.contains("`lwo` is not in the domain"), "{error}");
}

#[test]
fn a_failed_build_leaves_only_what_was_planned() {
    let project = Project::new("failed");
    fs::write(project.root.join("mid/src/lib.rs"), "pub fn seven() { 7 }").unwrap();
    let request = project.request(Operation::Test);
    let run = project.run(&request);
    assert_eq!(run.output.status.code(), Some(101));
    assert!(stderr(&run.output).contains("mismatched types"));
    let plan = run.plan.unwrap();
    project.only_planned(&plan);
    let outcome = run.outcome.unwrap();
    assert!(outcome.error.is_some());
    let ended = |package: &str| -> Vec<bool> {
        let of = |index| plan.units.iter().find(|unit| unit.index == index).unwrap();
        outcome
            .compiled
            .iter()
            .filter(|compiled| of(compiled.unit).package == package)
            .map(|compiled| compiled.succeeded)
            .collect()
    };
    assert!(ended("low").contains(&true));
    assert!(ended("mid").contains(&false));
}

#[test]
fn a_killed_build_leaves_only_what_was_planned() {
    let project = Project::new("killed");
    let hold = project.root.join("low/hold");
    fs::write(&hold, "").unwrap();
    let request = project.request(Operation::Doc {
        diagnostics: true,
        private_items: false,
    });
    let child = project
        .front(&request)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(50);
    while !project.root.join("low/waiting").exists() {
        assert!(Instant::now() < deadline, "the build script never ran");
        std::thread::sleep(Duration::from_millis(10));
    }
    let target = fs::File::open(&project.target).unwrap();
    assert!(matches!(
        target.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let group = i32::try_from(child.id()).unwrap();
    // SAFETY: the unreaped child leads the group named after its PID.
    assert_eq!(unsafe { libc::kill(-group, libc::SIGKILL) }, 0);
    let run = project.finish(&request, child.wait_with_output().unwrap());
    assert!(run.outcome.is_none());
    let plan = run.plan.unwrap();
    assert!(!project.unit_dirs().is_empty());
    project.only_planned(&plan);

    target.try_lock().unwrap();
    drop(target);
    fs::remove_file(hold).unwrap();
    let (again, _) = project.run(&request).passed();
    assert_eq!(again, plan);
    project.only_planned(&again);
}

#[test]
fn a_request_cargo_refuses_has_no_plan() {
    let project = Project::new("refused");
    let mut request = project.request(Operation::Check);
    project.run(&request).passed();
    request.domain.features = vec!["low/absent".to_owned()];
    let run = project.run(&request);
    assert_eq!(run.output.status.code(), Some(101));
    // The files of the build before it are gone.
    assert!(run.plan.is_none());
    let error = run.outcome.unwrap().error.unwrap();
    assert!(error.contains("absent"), "{error}");
}

#[test]
fn recovery_excludes_a_late_front_end_before_it_reads_the_request() {
    let project = Project::new("recovering");
    let directory = fs::File::open(&project.root).unwrap();
    directory.try_lock().unwrap();
    let output = project
        .command(env!("CARGO_BIN_EXE_brokkr-cargo"))
        .arg("request.json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("cannot lock request directory"));
}

#[test]
fn an_unreadable_request_is_a_usage_error() {
    let project = Project::new("usage");
    let path = project.root.join("request.json");
    fs::write(&path, r#"{"format":0}"#).unwrap();
    let front = env!("CARGO_BIN_EXE_brokkr-cargo");
    let output = project.command(front).arg(path).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("it has format 0"));
}

#[test]
fn everything_stays_in_the_target_directory() {
    let mut project = Project::new("braces");
    project.target = project.root.join("tar{get}");
    fs::create_dir(project.root.join(".cargo")).unwrap();
    fs::write(
        project.root.join(".cargo/config.toml"),
        "[build]\nbuild-dir = \"elsewhere\"\n",
    )
    .unwrap();
    let request = project.request(Operation::Build);
    let output = project
        .front(&request)
        .env("CARGO_BUILD_BUILD_DIR", "elsewhere")
        .output()
        .unwrap();
    let (plan, _) = project.finish(&request, output).passed();
    assert!(!project.root.join("elsewhere").exists());
    assert!(!project.root.join("target").exists());
    assert_eq!(project.unit_dirs().len(), plan.directories().len());
    project.only_planned(&plan);
}

#[test]
fn incremental_state_lives_with_its_unit() {
    let project = Project::new("incremental");
    let request = project.request(Operation::Test);
    let (plan, _) = project.run(&request).passed();
    incremental_as_planned(&project, &plan);
}

#[track_caller]
fn incremental_as_planned(project: &Project, plan: &Plan) {
    let planned: BTreeSet<PathBuf> = plan
        .units
        .iter()
        .filter_map(|unit| unit.incremental.clone())
        .collect();
    assert!(!planned.is_empty());
    for dir in project.unit_dirs() {
        let own = dir.join("incremental");
        assert_eq!(own.exists(), planned.contains(&own), "{own:?}");
        assert!(!dir.join("artifact/incremental").exists(), "{dir:?}");
    }
    let shared = project.target.join("debug/incremental");
    assert_eq!(fs::read_dir(shared).unwrap().count(), 0);
}

/// Rustc writes an artifact dependency elsewhere in its unit's directory.
#[test]
fn an_artifact_dependency_is_accounted_for() {
    let project = Project::new("artifact");
    let root = fs::read_to_string(project.root.join("Cargo.toml")).unwrap();
    let root = root.replace("\"ffi\"]", "\"ffi\", \"art\"]");
    fs::write(project.root.join("Cargo.toml"), root).unwrap();
    fs::create_dir_all(project.root.join("art/src")).unwrap();
    fs::write(
        project.root.join("art/Cargo.toml"),
        "[package]\nname = \"art\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [dependencies]\napp = { path = \"../app\", artifact = \"bin\" }\n",
    )
    .unwrap();
    fs::write(
        project.root.join("art/src/lib.rs"),
        "pub const APP: &str = env!(\"CARGO_BIN_FILE_APP\");",
    )
    .unwrap();
    let mut request = project.request(Operation::Build);
    request.unstable = vec!["bindeps".to_owned()];
    request.select = package("art");
    let (plan, outcome) = project.run(&request).passed();
    project.only_planned(&plan);
    incremental_as_planned(&project, &plan);
    let calls = plan.units.iter().filter(|unit| unit.mode == Mode::Build);
    assert_eq!(outcome.compiled.len(), calls.count());
}

/// Cargo's records of what each unit was built against, followed from every
/// root, must lead to the directories the plan gives that root.
#[test]
fn cargos_own_records_agree_with_the_plan() {
    for (name, operation, targets) in [
        ("records_test", Operation::Test, Targets::Default),
        ("records_clippy", clippy(), Targets::All),
    ] {
        let project = Project::new(name);
        let mut request = project.request(operation);
        request.targets = targets;
        let (plan, _) = project.run(&request).passed();
        let mut by_print = BTreeMap::new();
        for dir in project.unit_dirs() {
            let Ok(records) = fs::read_dir(dir.join("fingerprint")) else {
                // Cargo compiles no doctest, and so records none.
                let unit = plan.units.iter().find(|unit| unit.dir == dir).unwrap();
                assert_eq!(unit.mode, Mode::Doctest, "{unit:?}");
                continue;
            };
            for entry in records {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|end| end == "json") {
                    let record: serde_json::Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    let print = fs::read_to_string(path.with_extension("")).unwrap();
                    // Hexadecimal here, lowest byte first, and a number in the
                    // record of a dependent.
                    let print = u64::from_str_radix(print.trim(), 16).unwrap().swap_bytes();
                    let deps: Vec<u64> = record["deps"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|dep| dep[3].as_u64().unwrap())
                        .collect();
                    by_print.insert(print, (dir.clone(), deps));
                }
            }
        }
        for root in &plan.roots {
            let unit = plan.units.iter().find(|unit| unit.index == *root).unwrap();
            if unit.mode == Mode::Doctest {
                continue;
            }
            let mut todo: Vec<u64> = by_print
                .iter()
                .filter(|(_, (dir, _))| *dir == unit.dir)
                .map(|(print, _)| *print)
                .collect();
            assert_eq!(todo.len(), 1, "{unit:?}");
            let mut found = BTreeSet::new();
            while let Some(print) = todo.pop() {
                let (dir, deps) = &by_print[&print];
                if found.insert(dir.as_path()) {
                    todo.extend(deps);
                }
            }
            assert_eq!(found, plan.closure(*root).unwrap(), "{unit:?}");
        }
    }
}

/// `low` isn't selected, but the whole domain would compile it as a package
/// that was asked for, and it can tell.
#[test]
fn a_dependency_is_compiled_as_the_domain_would() {
    let mut project = Project::new("primary");
    for operation in [Operation::Test, Operation::Build] {
        let mut request = project.request(operation);
        project.target = project.root.join(format!("{:?}", request.operation));
        request.target_dir.clone_from(&project.target);
        request.select = package("app");
        let (plan, outcome) = project.run(&request).passed();
        let [app] = outcome.programs.as_slice() else {
            panic!("{:?}", outcome.programs);
        };
        let output = start(app);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("2 7 true") || stdout.contains("1 passed"));
        for root in &plan.roots {
            let unit = plan.units.iter().find(|unit| unit.index == *root).unwrap();
            assert_eq!(unit.package, "app");
        }
    }
}

#[test]
fn an_edge_says_which_tables_declare_it() {
    let project = Project::new("kinds");
    let manifest = project.root.join("mid/Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("[dev-dependencies]\nlow = { path = \"../low\" }\nffi = { path = \"../ffi\" }\n");
    fs::write(manifest, text).unwrap();
    let mut request = project.request(Operation::Test);
    request.action = Action::Plan;
    request.select = package("mid");
    let (plan, _) = project.run(&request).passed();
    let kinds = |mode: Mode, name: &str| {
        plan.units
            .iter()
            .find(|unit| unit.package == "mid" && unit.kind == TargetKind::Lib && unit.mode == mode)
            .and_then(|unit| unit.deps.iter().find(|dep| dep.name == name))
            .map(|dep| dep.kinds.clone())
    };
    assert_eq!(
        kinds(Mode::Test, "low"),
        Some(vec![DepKind::Normal, DepKind::Dev])
    );
    assert_eq!(kinds(Mode::Test, "ffi"), Some(vec![DepKind::Dev]));
    assert_eq!(kinds(Mode::Build, "low"), Some(vec![DepKind::Normal]));
    assert_eq!(kinds(Mode::Build, "ffi"), None);
}

#[test]
fn only_programs_are_offered_to_start() {
    let project = Project::new("not_programs");
    for operation in [
        Operation::Check,
        clippy(),
        Operation::Doc {
            diagnostics: false,
            private_items: false,
        },
    ] {
        let (_, outcome) = project.run(&project.request(operation)).passed();
        assert_eq!(outcome.programs, []);
    }
}

#[test]
fn storage_outside_the_target_is_refused() {
    let project = Project::new("shared_storage");
    let mut request = project.request(Operation::Build);
    request.unstable = vec!["shared-object-storage".to_owned()];
    let run = project.run(&request);
    assert_eq!(run.output.status.code(), Some(101));
    let error = run.outcome.unwrap().error.unwrap();
    assert!(error.contains("shared-object-storage"), "{error}");
    assert!(project.unit_dirs().is_empty());
}

#[test]
fn link_time_optimization_builds_the_whole_domain() {
    let project = Project::new("lto");
    let mut request = project.request(Operation::Build);
    request.domain.profile = Some("slim".to_owned());
    request.select = package("app");
    let (plan, first) = project.run(&request).passed();
    assert!(plan.widened);
    assert_eq!(plan.units.len(), plan.domain_units);
    assert!(!first.compiled.is_empty());
    request.select.clear();
    let (_, second) = project.run(&request).passed();
    assert_eq!(second.compiled, []);
}

#[test]
fn programs_and_doctests_start_as_cargo_would_start_them() {
    let project = Project::new("launch");
    let mut request = project.request(Operation::Test);
    let (plan, outcome) = project.run(&request).passed();
    let tests = plan
        .units
        .iter()
        .filter(|unit| plan.roots.contains(&unit.index) && unit.mode == Mode::Test);
    assert!(outcome.programs.len() >= tests.count());
    for launch in &outcome.programs {
        let output = start(launch);
        assert!(output.status.success(), "{launch:?}: {}", stderr(&output));
        assert_eq!(
            launch.env["CARGO_MANIFEST_DIR"].as_deref(),
            launch.cwd.to_str()
        );
    }

    request.operation = Operation::Doctest;
    request.select = package("low");
    let (_, outcome) = project.run(&request).passed();
    let [doctest] = outcome.doctests.as_slice() else {
        panic!("{:?}", outcome.doctests);
    };
    let output = start(doctest);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}{}", stderr(&output));
    assert!(stdout.contains("1 passed"), "{stdout}");

    request.operation = Operation::Build;
    request.select = package("app");
    let (_, outcome) = project.run(&request).passed();
    let [app] = outcome.programs.as_slice() else {
        panic!("{:?}", outcome.programs);
    };
    assert_eq!(app.subject, project.target.join("debug/app"));
    assert_eq!(start(app).stdout, b"2 7 true\n");
}

/// Each operation with the cargo command it stands for.
fn operations() -> Vec<(&'static str, Operation, Targets, Vec<&'static str>)> {
    let doc = Operation::Doc {
        diagnostics: false,
        private_items: true,
    };
    let tests = Targets::Only {
        lib: false,
        bins: Names::Only(Vec::new()),
        examples: Names::Only(Vec::new()),
        tests: Names::All,
        benches: Names::Only(Vec::new()),
    };
    vec![
        ("build", Operation::Build, Targets::Default, vec!["build"]),
        (
            "test",
            Operation::Test,
            Targets::Default,
            vec!["test", "--no-run"],
        ),
        (
            "tests",
            Operation::Test,
            tests,
            vec!["test", "--no-run", "--tests"],
        ),
        ("check", Operation::Check, Targets::Default, vec!["check"]),
        (
            "clippy",
            clippy(),
            Targets::All,
            vec!["clippy", "--all-targets"],
        ),
        (
            "doc",
            doc,
            Targets::Default,
            vec!["doc", "--no-deps", "--document-private-items"],
        ),
    ]
}

/// Cargo's own word on whether it built anything.
#[track_caller]
fn all_fresh(name: &str, output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stale: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains(r#""fresh":false"#))
        .collect();
    assert!(stale.is_empty(), "{name} rebuilt {stale:#?}");
    assert!(stdout.contains(r#""fresh":true"#), "{name}: {stdout}");
}

#[test]
fn cargo_finds_our_work_fresh() {
    for (name, operation, targets, args) in operations() {
        let project = Project::new(&format!("ours_{name}"));
        let mut request = project.request(operation);
        request.targets = targets;
        // Started without rustup's proxy, as brokkr starts it.
        let output = project
            .front(&request)
            .env_remove("CARGO")
            .env_remove("RUSTUP_TOOLCHAIN")
            .output()
            .unwrap();
        project.finish(&request, output).passed();
        let ours = project.unit_dirs();
        all_fresh(name, &project.cargo(&args));
        assert_eq!(project.unit_dirs(), ours, "{name}");
    }
}

#[test]
fn we_find_cargos_work_fresh() {
    for (name, operation, targets, args) in operations() {
        let project = Project::new(&format!("cargos_{name}"));
        project.cargo(&args);
        let cargos = project.unit_dirs();
        let mut request = project.request(operation);
        request.targets = targets;
        request.messages = Messages::Json;
        let run = project.run(&request);
        all_fresh(name, &run.output);
        let (_, outcome) = run.passed();
        assert_eq!(outcome.compiled, [], "{name}");
        assert_eq!(project.unit_dirs(), cargos, "{name}");
    }
}

/// Link-time optimization is where the front end has a copy of cargo's code.
#[test]
fn both_cargos_agree_about_link_time_optimization() {
    let project = Project::new("cargos_lto");
    fs::create_dir(project.root.join(".cargo")).unwrap();
    fs::write(
        project.root.join(".cargo/config.toml"),
        "[build]\nbuild-dir = 'canary'\n",
    )
    .unwrap();
    project.cargo(&["build", "--profile", "slim"]);
    let cargos = project.unit_dirs();
    let mut request = project.request(Operation::Build);
    request.domain.profile = Some("slim".to_owned());
    request.messages = Messages::Json;
    let run = project.run(&request);
    all_fresh("lto", &run.output);
    let (plan, _) = run.passed();
    let planned: BTreeSet<PathBuf> = plan.units.into_iter().map(|unit| unit.dir).collect();
    assert_eq!(planned, cargos);
}

#[test]
fn a_test_edit_with_the_original_time_runs_the_new_body() {
    let project = Project::new("old_time");
    let mut request = project.request(Operation::Test);
    request.select = package("mid");
    let run = || {
        let (plan, outcome) = project.run(&request).passed();
        let it = plan.units.iter().find(|u| u.target == "it").unwrap();
        start(
            outcome
                .programs
                .iter()
                .find(|p| p.unit == it.index)
                .unwrap(),
        )
    };
    assert!(run().status.success());
    let path = project.root.join("mid/tests/it.rs");
    let old = fs::metadata(&path).unwrap().modified().unwrap();
    let body = fs::read_to_string(&path).unwrap();
    fs::write(&path, body.replace(", 7", ", 8")).unwrap();
    fs::File::open(path).unwrap().set_modified(old).unwrap();
    let result = run();
    assert!(!result.status.success(), "the old test still passed");
    assert!(String::from_utf8_lossy(&result.stdout).contains("right: 8"));
    assert!(project.run(&request).passed().1.compiled.is_empty());
}

fn backdated(path: &Path, body: &str) {
    let old = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, body).unwrap();
    fs::File::open(path).unwrap().set_modified(old).unwrap();
}

#[test]
fn backdated_script_inputs_rebuild_the_program() {
    let project = Project::new("script_inputs");
    let input = project.root.join("low/data/value");
    fs::create_dir_all(input.parent().unwrap()).unwrap();
    fs::write(&input, "7").unwrap();
    fs::write(project.root.join("low/build.rs"), r#"
        fn main() {
            println!("cargo::rerun-if-changed=data");
            let n = std::fs::read_to_string("data/value").unwrap();
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(format!("{out}/made.rs"), format!("pub const MADE: u32 = {n};")).unwrap();
        }
    "#).unwrap();
    let request = project.request(Operation::Build);
    let run = || {
        let (_, outcome) = project.run(&request).passed();
        start(&outcome.programs[0]).stdout
    };
    assert_eq!(run(), b"2 7 true\n");
    backdated(&input, "8");
    assert_eq!(run(), b"2 8 true\n");
    let app = project.root.join("app/src/main.rs");
    let original = fs::read_to_string(&app).unwrap();
    backdated(&input, "9");
    backdated(&app, "compile_error!(\"stop after the script\");");
    assert!(!project.run(&request).output.status.success());
    backdated(&app, &original);
    backdated(&input, "8");
    assert_eq!(run(), b"2 8 true\n");
    assert!(project.run(&request).passed().1.compiled.is_empty());
}

#[test]
fn backdated_doc_changes_regenerate_the_page() {
    let project = Project::new("doc_inputs");
    let request = project.request(Operation::Doc {
        diagnostics: false,
        private_items: false,
    });
    let source = project.root.join("mid/src/lib.rs");
    let page = project.target.join("doc/mid/index.html");
    project.run(&request).passed();
    let body = fs::read_to_string(&source)
        .unwrap()
        .replace("Mid.", "Revised.");
    backdated(&source, &body);
    project.run(&request).passed();
    assert!(fs::read_to_string(&page).unwrap().contains("Revised."));
    let time = fs::metadata(&page).unwrap().modified().unwrap();
    project.run(&request).passed();
    assert_eq!(fs::metadata(page).unwrap().modified().unwrap(), time);
}

#[test]
fn lint_variants_and_rendered_docs_keep_their_own_records() {
    let project = Project::new("doc_variants");
    let mut lint = project.request(Operation::Doc {
        diagnostics: true,
        private_items: false,
    });
    lint.messages = Messages::Json;
    lint.config
        .push(r#"build.rustdocflags=["-Zunstable-options","--check"]"#.into());
    let page = project.target.join("doc/mid/index.html");
    let check = |request: &Request| {
        let run = project.run(request);
        all_fresh("documentation", &run.output);
        run.passed();
    };
    let (plan, _) = project.run(&lint).passed();
    project.only_planned(&plan);
    check(&lint);
    assert!(fs::read_to_string(&page).unwrap().contains("brokkr"));
    let args = ["doc", "--no-deps"];
    project.cargo(&args);
    let html = fs::read_to_string(&page).unwrap();
    assert!(html.contains("Mid."), "{html}");
    let time = fs::metadata(&page).unwrap().modified().unwrap();
    check(&lint);
    assert_eq!(fs::metadata(&page).unwrap().modified().unwrap(), time);
    assert_eq!(fs::read_to_string(&page).unwrap(), html);
    all_fresh("render after lint", &project.cargo(&args));

    // A stale lint removes the page and must leave no render hash behind.
    let mid = plan
        .units
        .iter()
        .find(|u| u.package == "mid" && u.mode == Mode::Doc)
        .unwrap();
    let hash = mid.dir.join("fingerprint/doc-lib-mid");
    assert!(hash.exists());
    fs::remove_file(
        mid.doc_variant
            .as_ref()
            .unwrap()
            .join("fingerprint/doc-lib-mid"),
    )
    .unwrap();
    project.run(&lint).passed();
    assert!(!page.exists());
    assert!(!hash.exists());

    // Even an unchanged package must run again without rustdoc dep-info.
    lint.unstable.clear();
    lint.config.remove(0);
    project.run(&lint).passed();
    let run = project.run(&lint);
    assert!(String::from_utf8_lossy(&run.output.stdout).contains(r#""fresh":false"#));
    run.passed();
}

#[test]
fn lint_needs_the_crate_root_and_default_rustdoc() {
    let project = Project::new("lint_root");
    let mut lint = project.request(Operation::Doc {
        diagnostics: true,
        private_items: false,
    });
    lint.domain.members = only(&["mid"]);
    lint.messages = Messages::Json;
    lint.config
        .push(r#"build.rustdocflags=["-Zunstable-options","--check"]"#.into());
    let (plan, _) = project.run(&lint).passed();
    let dir = plan
        .units
        .iter()
        .find_map(|u| u.doc_variant.as_ref())
        .unwrap();
    let dep = dir.join("fingerprint/dep-doc-lib-mid");
    let rerun = |request: &Request| {
        let run = project.run(request);
        assert!(String::from_utf8_lossy(&run.output.stdout).contains(r#""fresh":false"#));
        run.passed();
    };
    // Preserve Cargo's header and invocation time, with zero files and env vars.
    let time = dep.metadata().unwrap().modified().unwrap();
    let mut empty = fs::read(&dep).unwrap();
    empty.truncate(6);
    empty.extend([0; 8]);
    fs::write(&dep, empty).unwrap();
    fs::File::open(&dep).unwrap().set_modified(time).unwrap();
    rerun(&lint);

    lint.config.push(r#"build.rustdoc="rustdoc""#.into());
    rerun(&lint);
    rerun(&lint);
}

#[test]
fn lint_variants_track_rustdoc_inputs() {
    let project = Project::new("lint_inputs");
    let guide = project.root.join("guide.md");
    fs::write(
        project.root.join("mid/src/lib.rs"),
        r#"
        #![doc = include_str!("../../guide.md")]
        #![doc = env!("GUIDE_NOTE")]
        #![doc = include_str!("link.md")]
    "#,
    )
    .unwrap();
    let variants = ["first", "second"].map(|flag| {
        let mut request = project.request(Operation::Doc {
            diagnostics: true,
            private_items: false,
        });
        request.domain.members = only(&["mid"]);
        request.messages = Messages::Json;
        request.config.push(format!(
            r#"build.rustdocflags=["-Zunstable-options","--check","--cfg","{flag}"]"#
        ));
        request
    });
    let check = |note: &str, expected: &str, warm: bool| {
        for request in &variants {
            let output = project
                .front(request)
                .env("GUIDE_NOTE", note)
                .output()
                .unwrap();
            let messages = String::from_utf8_lossy(&output.stdout);
            assert_eq!(
                output.status.success(),
                guide.exists(),
                "{messages} {}",
                stderr(&output)
            );
            if warm {
                all_fresh("lint inputs", &output);
            }
            if expected.is_empty() {
                assert!(!messages.contains("unresolved link"), "{messages}");
            } else {
                assert!(messages.contains(expected), "{messages}");
            }
        }
    };
    let link = project.root.join("mid/src/link.md");
    fs::write(project.root.join("first.md"), "First.").unwrap();
    fs::write(project.root.join("second.md"), "See [retargeted].").unwrap();
    std::os::unix::fs::symlink("../../first.md", &link).unwrap();
    fs::write(&guide, "See the guide.").unwrap();
    check("Note.", "", false);
    check("Note.", "", true);
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../../second.md", &link).unwrap();
    check("Note.", "unresolved link to `retargeted`", false);
    check("Note.", "unresolved link to `retargeted`", true);
    fs::write(&guide, "See [outside_a].").unwrap();
    check("Note.", "unresolved link to `outside_a`", false);
    backdated(&guide, "See [outside_b].");
    check("Note.", "unresolved link to `outside_b`", false);
    check("See [variable].", "unresolved link to `variable`", false);
    fs::remove_file(&guide).unwrap();
    check("See [variable].", "guide.md", false);
}

#[test]
fn rendered_checks_share_cargos_records_with_a_path_remap() {
    let project = Project::new("doc_render_variants");
    let variant = |flag: &str| {
        let mut request = project.request(Operation::Doc {
            diagnostics: true,
            private_items: false,
        });
        request.domain.members = only(&["mid"]);
        request.messages = Messages::Json;
        request.config.push(format!(
            r#"build.rustdocflags=["--remap-path-prefix=unused=other","--cfg","{flag}"]"#
        ));
        request
    };
    let a = variant("first");
    let b = variant("second");
    let page = project.target.join("doc/mid/index.html");
    fs::write(
        project.root.join("mid/src/lib.rs"),
        r#"
        #[cfg(first)] pub struct First;
        #[cfg(second)] pub struct Second;
    "#,
    )
    .unwrap();
    for (request, item) in [(&a, "First"), (&b, "Second"), (&a, "First")] {
        let (plan, _) = project.run(request).passed();
        assert!(plan.units.iter().all(|unit| unit.doc_variant.is_none()));
        assert!(fs::read_to_string(&page).unwrap().contains(item));
    }
}
