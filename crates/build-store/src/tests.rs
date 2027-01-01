#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use brokkr_build_plan::{
    Action, Compiled, Dep, DepKind, Domain, Members, Messages, Mode, Names, Operation, Outcome,
    Output, Plan, Request, Select, TargetKind, Targets, Unit,
};

use crate::*;

brokkr_test_scratch::declare!(SCRATCH, root = "../..");

/// What the front end would do for a graph given as `(name, deps)`. The first
/// `roots` units are the roots, each a library of a package of its own.
struct Graph<'a> {
    units: &'a [(&'a str, &'a [u64])],
    roots: usize,
    /// What is done with the roots.
    mode: Mode,
    rustc: &'a str,
}

impl Graph<'_> {
    fn plan(&self, target: &Path) -> Plan {
        let mut units = self
            .units
            .iter()
            .zip(0..)
            .map(|(&(name, deps), index)| unit(target, name, index, deps))
            .collect::<Vec<_>>();
        for root in units.iter_mut().take(self.roots) {
            root.mode = self.mode;
        }
        Plan {
            cargo: "cargo".to_owned(),
            rustc: self.rustc.to_owned(),
            domain_roots: self.roots,
            domain_units: units.len(),
            widened: false,
            unmatched: Vec::new(),
            roots: (0..).take(self.roots).collect(),
            units,
        }
    }
}

fn graph<'a>(roots: usize, units: &'a [(&'a str, &'a [u64])]) -> Graph<'a> {
    Graph {
        units,
        roots,
        mode: Mode::Test,
        rustc: "rustc 1",
    }
}

/// A directory name as cargo makes them, that tells which unit it is.
fn hash(name: &str) -> String {
    let hex: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
    assert!(hex.len() <= 16, "{name} is too long");
    format!("{hex:0<16}")
}

fn named(hash: &str) -> String {
    hash.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .take_while(|&byte| byte != 0)
        .map(char::from)
        .collect()
}

fn unit(target: &Path, name: &str, index: u64, deps: &[u64]) -> Unit {
    // `name#2` is another variant of `name`.
    let package = name.split('#').next().unwrap();
    let hash = hash(&name.replace('#', "-"));
    let dir = target.join("debug/build").join(package).join(&hash);
    let file = format!("lib{package}.so");
    Unit {
        index,
        package_id: format!("path+file:///w/{package}#0.1.0"),
        package: package.to_owned(),
        target: package.to_owned(),
        kind: TargetKind::Lib,
        mode: Mode::Build,
        platform: "x86_64-unknown-linux-gnu".to_owned(),
        std: false,
        profile: "dev".to_owned(),
        features: Vec::new(),
        hash,
        shared_dir: false,
        doc_variant: None,
        incremental: Some(dir.join("incremental")),
        outputs: vec![Output {
            path: dir.join("out").join(&file),
            uplifted: Some(target.join("debug").join(&file)),
        }],
        dir,
        deps: deps
            .iter()
            .map(|&unit| Dep {
                unit,
                name: String::new(),
                kinds: vec![DepKind::Normal],
            })
            .collect(),
    }
}

/// Do a unit's work as cargo and rustc would leave it.
fn make(unit: &Unit, finished: bool) {
    for sub in ["out", "fingerprint", "incremental"] {
        fs::create_dir_all(unit.dir.join(sub)).unwrap();
    }
    let output = &unit.outputs[0];
    if !output.path.exists() {
        fs::write(&output.path, vec![1; 40_000]).unwrap();
    }
    fs::write(unit.dir.join("incremental/state"), vec![2; 80_000]).unwrap();
    fs::write(unit.dir.join("fingerprint/lib.json"), "{}").unwrap();
    let hash = if finished { "0123456789abcdef" } else { "" };
    fs::write(unit.dir.join("fingerprint/lib"), hash).unwrap();
    if finished {
        let uplifted = output.uplifted.as_ref().unwrap();
        fs::remove_file(uplifted).ok();
        fs::hard_link(&output.path, uplifted).unwrap();
    }
}

fn request() -> Request {
    Request {
        manifest_path: "/w/Cargo.toml".into(),
        target_dir: PathBuf::new(),
        domain: Domain {
            members: Members::Workspace,
            features: Vec::new(),
            all_features: false,
            no_default_features: false,
            platforms: Vec::new(),
            profile: None,
        },
        operation: Operation::Test,
        targets: Targets::Default,
        select: Vec::new(),
        action: Action::Compile,
        messages: Messages::Human,
        jobs: None,
        keep_going: false,
        locked: false,
        offline: false,
        config: Vec::new(),
        unstable: Vec::new(),
        plan: PathBuf::new(),
        outcome: PathBuf::new(),
    }
}

fn select(names: &[&str]) -> Vec<Select> {
    names
        .iter()
        .map(|&package| Select {
            package: package.to_owned(),
            target: None,
        })
        .collect()
}

struct Fixture {
    checkout: PathBuf,
    target: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let checkout = SCRATCH.dir("build-store", name).canonicalize().unwrap();
        // Braces are a template to cargo's own settings.
        let target = checkout.join("tar{get}");
        Self { checkout, target }
    }

    fn open(&self) -> Store {
        Store::open(&self.target, &self.checkout.metadata().unwrap()).unwrap()
    }

    fn work(&self, sweep: &str) -> Work {
        Work {
            checkout: self.checkout.clone(),
            config: String::new(),
            sweep: Sweep::Configured(sweep.to_owned()),
            part: None,
        }
    }

    /// Begin a build, make everything in its plan, and leave it unfinished.
    fn start<'s>(
        &self,
        store: &'s Store,
        work: &Work,
        mut request: Request,
        graph: &Graph<'_>,
    ) -> Attempt<'s> {
        let attempt = store
            .begin(work, &crate::Members::new(), &mut request)
            .unwrap();
        let written: Request = brokkr_build_plan::read(&attempt.request()).unwrap();
        assert_eq!(written, request);
        let mut plan = graph.plan(&request.target_dir);
        if matches!(request.operation, Operation::Check | Operation::Build) {
            for unit in plan.units.iter_mut().take(graph.roots) {
                unit.mode = if request.operation == Operation::Check {
                    Mode::Check
                } else {
                    Mode::Build
                };
            }
        }
        brokkr_build_plan::write(&request.plan, &plan).unwrap();
        for unit in &plan.units {
            make(unit, true);
        }
        let outcome = Outcome {
            timings: None,
            error: None,
            compiled: plan
                .units
                .iter()
                .map(|unit| Compiled {
                    unit: unit.index,
                    succeeded: true,
                })
                .collect(),
            programs: Vec::new(),
            doctests: Vec::new(),
        };
        brokkr_build_plan::write(&request.outcome, &outcome).unwrap();
        attempt
    }

    fn build(&self, store: &Store, sweep: &str, graph: &Graph<'_>) -> Collected {
        self.build_as(store, &self.work(sweep), request(), graph)
    }

    fn build_as(
        &self,
        store: &Store,
        work: &Work,
        request: Request,
        graph: &Graph<'_>,
    ) -> Collected {
        let mut attempt = self.start(store, work, request, graph);
        attempt.finish().unwrap();
        attempt.release().unwrap()
    }

    /// The unit directories on disk, by name.
    fn units(&self) -> Vec<String> {
        let build = self.target.join(CONTAINER).join("target/debug/build");
        let mut out: Vec<String> = files::directories(&build)
            .unwrap()
            .iter()
            .flat_map(|package| files::directories(&build.join(package)).unwrap())
            .map(|hash| named(&hash))
            .collect();
        out.sort();
        out
    }
}

fn census(builds: &[(&str, Option<&str>, Operation, Option<Targets>)]) -> Census {
    Census {
        config: String::new(),
        builds: builds
            .iter()
            .map(|(sweep, part, operation, targets)| ConfiguredBuild {
                sweep: (*sweep).to_owned(),
                part: part.map(str::to_owned),
                operation: operation.clone(),
                targets: targets.clone(),
                packages: None,
            })
            .collect(),
        targets: None,
    }
}

#[test]
fn a_directory_lives_while_a_root_needs_it() {
    let fixture = Fixture::new("closure");
    let store = fixture.open();
    fixture.build(
        &store,
        "a",
        &graph(
            2,
            &[("one", &[2, 3]), ("two", &[3]), ("low", &[]), ("both", &[])],
        ),
    );
    fixture.build(&store, "b", &graph(1, &[("two", &[1]), ("both", &[])]));
    // `low` left the graph.
    let went = fixture.build(
        &store,
        "a",
        &graph(2, &[("one", &[2]), ("two", &[2]), ("both", &[])]),
    );
    assert_eq!(went.directories, 1);
    assert!(went.bytes > 120_000);
    assert_eq!(fixture.units(), ["both", "one", "two"]);
    // Nothing is replaced by comparing names: sweep `b` has a variant.
    fixture.build(&store, "b", &graph(1, &[("two#2", &[1]), ("both", &[])]));
    assert_eq!(fixture.units(), ["both", "one", "two", "two-2"]);
    fixture.build(&store, "a", &graph(1, &[("one", &[1]), ("both", &[])]));
    assert_eq!(fixture.units(), ["both", "one", "two-2"]);
}

#[test]
fn a_selection_replaces_only_its_own_roots() {
    let fixture = Fixture::new("selection");
    let store = fixture.open();
    let work = fixture.work("a");
    fixture.build(&store, "a", &graph(2, &[("one", &[]), ("two", &[])]));
    let mut part = request();
    part.select = select(&["one"]);
    fixture.build_as(&store, &work, part.clone(), &graph(1, &[("one#2", &[])]));
    assert_eq!(fixture.units(), ["one-2", "two"]);
    // A compiler change still leaves unselected packages alone.
    let new = Graph {
        rustc: "rustc 2",
        ..graph(1, &[("one#3", &[])])
    };
    fixture.build_as(&store, &work, part.clone(), &new);
    assert_eq!(fixture.units(), ["one-3", "two"]);
    part.select = select(&["two"]);
    part.config.push("build.rustflags=['-g']".into());
    fixture.build_as(&store, &work, part, &graph(1, &[("two#2", &[])]));
    assert_eq!(fixture.units(), ["one-3", "two-2"]);
}

fn tests(names: Names) -> Targets {
    Targets::Only {
        lib: false,
        bins: Names::Only(Vec::new()),
        examples: Names::Only(Vec::new()),
        tests: names,
        benches: Names::Only(Vec::new()),
    }
}

#[test]
fn a_narrower_choice_of_targets_leaves_other_roots_alone() {
    let fixture = Fixture::new("targets");
    let store = fixture.open();
    let work = fixture.work("a");
    let asks_for = |targets| {
        let census = census(&[("a", None, Operation::Test, Some(targets))]);
        store.reconcile(&fixture.checkout, &census).unwrap();
    };
    asks_for(Targets::Default);
    let all = [
        ("one", &[3_u64][..]),
        ("two", &[]),
        ("three", &[]),
        ("low", &[]),
    ];
    fixture.build(&store, "a", &graph(3, &all));

    let mut narrow = request();
    narrow.targets = tests(Names::All);
    narrow.select = select(&["one"]);
    let one = [("one", &[1_u64][..]), ("low", &[])];
    fixture.build_as(&store, &work, narrow.clone(), &graph(1, &one));
    narrow.select.clear();
    narrow.targets = Targets::Only {
        lib: true,
        bins: Names::Only(vec![]),
        examples: Names::Only(vec![]),
        tests: Names::Only(vec![]),
        benches: Names::Only(vec![]),
    };
    fixture.build_as(&store, &work, narrow.clone(), &graph(1, &[("two", &[])]));
    assert_eq!(fixture.units(), ["low", "one", "three", "two"]);

    // They share a root's closure, so `low` goes though two of them had it.
    let left = [("one", &[][..]), ("two", &[]), ("three", &[])];
    fixture.build(&store, "a", &graph(3, &left));
    assert_eq!(fixture.units(), ["one", "three", "two"]);

    // The config's own selection no longer finds `two`. That a narrower one
    // once had it doesn't keep it.
    fixture.build(&store, "a", &graph(2, &[("one", &[]), ("three", &[])]));
    assert_eq!(fixture.units(), ["one", "three"]);

    // The config asks for other targets now, and never again for the old ones.
    asks_for(tests(Names::All));
    narrow.targets = tests(Names::All);
    fixture.build_as(&store, &work, narrow.clone(), &graph(1, &[("one", &[])]));
    assert_eq!(fixture.units(), ["one"]);

    // Planning the whole selection still retires missing roots.
    let new = Graph {
        rustc: "rustc 2",
        ..graph(1, &[("two#2", &[])])
    };
    fixture.build_as(&store, &work, narrow, &new);
    assert_eq!(fixture.units(), ["two-2"]);
}

#[test]
fn a_build_the_config_stops_asking_for_is_dropped() {
    let fixture = Fixture::new("dropped");
    let store = fixture.open();
    let alone = |part: &str| Work {
        part: Some(part.to_owned()),
        ..fixture.work("a")
    };
    for part in ["one", "two"] {
        fixture.build_as(&store, &alone(part), request(), &graph(1, &[(part, &[])]));
    }
    let mut check = request();
    check.operation = Operation::Check;
    fixture.build_as(&store, &alone("one"), check, &graph(1, &[("three", &[])]));
    let reconcile = |builds: &[_]| {
        store.reconcile(&fixture.checkout, &census(builds)).unwrap();
        store.collect().unwrap();
        fixture.units()
    };
    let test = |part| ("a", part, Operation::Test, None);
    let kept = [
        test(Some("one")),
        test(Some("two")),
        ("a", Some("one"), Operation::Check, None),
    ];
    assert_eq!(reconcile(&kept), ["one", "three", "two"]);
    // The sweep is still there, without one of its operations or packages.
    assert_eq!(reconcile(&kept[..2]), ["one", "two"]);
    assert_eq!(reconcile(&kept[..1]), ["one"]);
    // And then it resolves its packages together.
    assert_eq!(reconcile(&[test(None)]), [""; 0]);
}

#[test]
fn builds_with_and_without_dev_dependencies_live_side_by_side() {
    let fixture = Fixture::new("dev");
    let store = fixture.open();
    let work = fixture.work("a");
    let mut plain = request();
    plain.operation = Operation::Check;
    let mut with_dev = plain.clone();
    with_dev.targets = Targets::All;
    for _ in 0..2 {
        fixture.build_as(&store, &work, plain.clone(), &graph(1, &[("one", &[])]));
        fixture.build_as(
            &store,
            &work,
            with_dev.clone(),
            &graph(1, &[("one#2", &[])]),
        );
        assert_eq!(fixture.units(), ["one", "one-2"]);
    }
}

#[test]
fn each_part_of_a_family_has_its_own_roots() {
    let fixture = Fixture::new("family");
    let store = fixture.open();
    for package in ["one", "two"] {
        let work = Work {
            part: Some(package.to_owned()),
            ..fixture.work("alone")
        };
        let mut request = request();
        request.domain.members = Members::Only(vec![package.to_owned()]);
        fixture.build_as(&store, &work, request, &graph(1, &[(package, &[])]));
    }
    assert_eq!(fixture.units(), ["one", "two"]);
}

#[test]
fn ad_hoc_replacement_matches_command_sweep_part_and_planned_package() {
    let fixture = Fixture::new("adhoc");
    let work = |command: &str, name: &str, part: &str| Work {
        sweep: Sweep::AdHoc {
            command: command.to_owned(),
            name: name.to_owned(),
        },
        part: Some(part.to_owned()),
        ..fixture.work("")
    };
    let original = work("check", "x", "first");
    let store = fixture.open();
    fixture.build_as(
        &store,
        &original,
        request(),
        &graph(2, &[("a", &[]), ("b", &[])]),
    );
    for (other, variant) in [
        (work("run", "x", "first"), "a#1"),
        (work("check", "y", "first"), "a#2"),
        (work("check", "x", "second"), "a#3"),
    ] {
        fixture.build_as(&store, &other, request(), &graph(1, &[(variant, &[])]));
    }
    drop(store);
    let store = fixture.open();
    store
        .reconcile(&fixture.checkout, &Census::default())
        .unwrap();
    // A whole domain with a new definition still replaces only package a.
    let mut changed = request();
    changed.domain.members = Members::Only(vec!["a".into()]);
    fixture.build_as(&store, &original, changed, &graph(1, &[("a#4", &[])]));
    assert_eq!(fixture.units(), ["a-1", "a-2", "a-3", "a-4", "b"]);

    // Operations have independent target selections.
    let mut other = request();
    other.operation = Operation::Build;
    fixture.build_as(&store, &original, other, &graph(1, &[("a#5", &[])]));
    assert_eq!(fixture.units(), ["a-1", "a-2", "a-3", "a-4", "a-5", "b"]);
    drop(store);
    fixture.build_as(
        &fixture.open(),
        &original,
        request(),
        &graph(1, &[("a", &[])]),
    );
    assert_eq!(fixture.units(), ["a", "a-1", "a-2", "a-3", "a-5", "b"]);
}

#[test]
fn collection_expires_only_idle_ad_hoc_roots_without_a_budget() {
    let fixture = Fixture::new("adhoc-age");
    let store = fixture.open();
    let work = Work {
        sweep: Sweep::AdHoc {
            command: "check".into(),
            name: "probe".into(),
        },
        ..fixture.work("")
    };
    fixture.build(&store, "configured", &graph(1, &[("kept", &[])]));
    fixture.build_as(
        &store,
        &work,
        request(),
        &graph(2, &[("a", &[]), ("b", &[])]),
    );
    used(&store, "configured", 1);
    used(&store, "probe", 1);
    // Refresh just one of the two before collection.
    let mut again = request();
    again.select = select(&["b"]);
    fixture.build_as(&store, &work, again, &graph(1, &[("b", &[])]));
    store.collect().unwrap();
    assert_eq!(fixture.units(), ["b", "kept"]);
}

#[test]
fn what_the_config_no_longer_has_is_dropped() {
    let fixture = Fixture::new("reconcile");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(2, &[("one", &[]), ("two", &[])]));
    fixture.build(&store, "b", &graph(1, &[("three", &[])]));
    let elsewhere = Work {
        checkout: fixture.checkout.join("deleted"),
        ..fixture.work("a")
    };
    fs::create_dir(&elsewhere.checkout).unwrap();
    fixture.build_as(&store, &elsewhere, request(), &graph(1, &[("four", &[])]));
    let mut now = census(&[
        ("a", None, Operation::Test, None),
        ("b", None, Operation::Test, None),
    ]);
    assert_eq!(store.reconcile(&fixture.checkout, &now).unwrap(), 0);
    now.builds.pop();
    now.targets = Some(BTreeSet::from([CensusTarget::new(
        "one",
        TargetKind::Lib,
        "one",
    )]));
    fs::remove_dir(&elsewhere.checkout).unwrap();
    assert_eq!(store.reconcile(&fixture.checkout, &now).unwrap(), 3);
    assert_eq!(store.collect().unwrap().directories, 3);
    assert_eq!(fixture.units(), ["one"]);
}

#[test]
fn a_live_attempt_holds_what_it_planned() {
    let fixture = Fixture::new("live");
    let store = fixture.open();
    let mut running = fixture.start(
        &store,
        &fixture.work("a"),
        request(),
        &graph(1, &[("one", &[1]), ("low", &[])]),
    );
    running.finish().unwrap();
    // Another lane replaces the closure while the program runs.
    let went = fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    assert_eq!(went, Collected::default());
    assert_eq!(fixture.units(), ["low", "one"]);

    // Before there is a plan, anything may be needed.
    let resolving = store
        .begin(&fixture.work("b"), &crate::Members::new(), &mut request())
        .unwrap();
    assert!(running.release().unwrap().deferred);
    assert_eq!(fixture.units(), ["low", "one"]);
    assert_eq!(resolving.release().unwrap().directories, 1);
    assert_eq!(fixture.units(), ["one"]);
}

#[test]
fn a_live_front_end_allows_siblings_and_drains_before_recovery() {
    let fixture = Fixture::new("build_lease");
    let store = fixture.open();
    let running = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut request())
        .unwrap();
    let path = running.request();
    let dir = path.parent().unwrap();
    let lease = File::open(dir).unwrap();
    lease.try_lock_shared().unwrap();
    assert_eq!(orphan_request(dir), None);
    let sibling = fixture.open();
    fixture.build(&sibling, "b", &graph(1, &[("two", &[])]));
    assert!(path.exists());
    drop(running);
    assert_eq!(orphan_request(dir).as_ref(), Some(&path));
    drop(sibling);
    drop(store);
    assert_eq!(
        idle_store(&fixture.target.join(CONTAINER))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    let before_release = path.clone();
    let done = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(before_release.exists());
        drop(lease);
    });
    let _store = fixture.open();
    assert!(!path.exists());
    done.join().unwrap();
}

#[test]
fn collection_withdraws_an_orphaned_request_before_a_late_start() {
    let fixture = Fixture::new("late_front");
    let store = fixture.open();
    let attempt = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut request())
        .unwrap();
    let path = attempt.request();
    store.collect().unwrap();
    assert!(path.exists());
    drop(attempt);
    store.collect().unwrap();
    assert!(!path.exists());
    drop(store);
    let gates = idle_store(&fixture.target.join(CONTAINER))
        .unwrap()
        .unwrap();
    let dir = File::open(path.parent().unwrap()).unwrap();
    assert!(matches!(
        dir.try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(gates);
    dir.try_lock_shared().unwrap();
}

#[test]
fn a_killed_build_keeps_what_it_finished() {
    let fixture = Fixture::new("killed");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[1]), ("old", &[])]));
    let mut request = request();
    let attempt = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut request)
        .unwrap();
    let plan = graph(1, &[("one", &[1]), ("new", &[])]).plan(&store.target());
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    make(&plan.units[0], false);
    make(&plan.units[1], true);
    // As when the process dies: the lock goes and the records stay.
    drop(attempt);
    drop(store);

    drop(fixture.open());
    assert_eq!(fixture.units(), ["new", "one"]);
    let left = |unit: &Unit| {
        let mut names = files::directories(&unit.dir).unwrap();
        names.sort();
        names
    };
    assert_eq!(left(&plan.units[0]), ["incremental"]);
    assert_eq!(left(&plan.units[1]), ["fingerprint", "incremental", "out"]);
    assert!(
        files::directories(&fixture.target.join(CONTAINER).join(ATTEMPTS))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn recovery_that_was_killed_itself_is_repeated() {
    let fixture = Fixture::new("recovery");
    let store = fixture.open();
    let mut request = request();
    let attempt = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut request)
        .unwrap();
    let plan = graph(1, &[("one", &[])]).plan(&store.target());
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    make(&plan.units[0], true);
    let files = attempt.request().parent().unwrap().to_owned();
    drop(attempt);
    store.recover().unwrap();
    assert!(!files.exists());

    // As if that had been killed after it committed, with some files deleted.
    fs::create_dir(&files).unwrap();
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    let token = files.file_name().unwrap().to_str().unwrap();
    store
        .db()
        .execute(
            "INSERT INTO attempts (token, checkout, adhoc, sweep, part, environment, session,
             settled) VALUES (?1, '/w', '', 'other', '', '', '', 1)",
            [token],
        )
        .unwrap();
    drop(store);
    let store = fixture.open();
    assert_eq!(fixture.units(), ["one"]);
    assert_eq!(store.usage().unwrap().roots.len(), 1);
    assert!(!files.exists());
}

#[test]
fn a_running_build_keeps_its_directories_and_names() {
    let fixture = Fixture::new("running");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("two", &[])]));
    let two = store.target().join("debug/libtwo.so");

    // A lane is building another variant of `two`, and has just linked it.
    let mut other = request();
    let lane = store
        .begin(&fixture.work("b"), &crate::Members::new(), &mut other)
        .unwrap();
    let plan = graph(1, &[("two#2", &[1]), ("low", &[])]).plan(&store.target());
    brokkr_build_plan::write(&other.plan, &plan).unwrap();
    make(&plan.units[0], true);
    make(&plan.units[1], false);

    // Meanwhile an attempt that shares `low` with it turns out to be killed.
    let mut killed = request();
    let attempt = store
        .begin(&fixture.work("c"), &crate::Members::new(), &mut killed)
        .unwrap();
    let both = graph(1, &[("one", &[1]), ("low", &[])]).plan(&store.target());
    brokkr_build_plan::write(&killed.plan, &both).unwrap();
    drop(attempt);
    store.recover().unwrap();
    // And what had the name `libtwo.so` before is retired.
    fixture.build(&store, "a", &graph(1, &[("three", &[])]));
    assert!(two.exists());
    let low = &plan.units[1].dir;
    assert!(low.join("out/liblow.so").exists());

    drop(lane);
    store.recover().unwrap();
    store.collect().unwrap();
    assert!(!low.join("out").exists());
    assert!(low.join("incremental").exists());
}

#[test]
fn a_refused_request_and_a_bare_plan_change_nothing() {
    let fixture = Fixture::new("refused");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    let refused = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut request())
        .unwrap();
    assert_eq!(refused.release().unwrap(), Collected::default());
    let mut only_plan = request();
    only_plan.action = Action::Plan;
    let attempt = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut only_plan)
        .unwrap();
    let plan = graph(1, &[("two", &[])]).plan(&store.target());
    brokkr_build_plan::write(&only_plan.plan, &plan).unwrap();
    attempt.release().unwrap();
    store.collect().unwrap();
    assert_eq!(fixture.units(), ["one"]);
}

#[test]
fn a_directory_without_a_record_is_collected() {
    let fixture = Fixture::new("unrecorded");
    let store = fixture.open();
    // A package named `build` doesn't pass for a build directory.
    fixture.build(&store, "a", &graph(1, &[("build", &[1]), ("one", &[])]));
    let target = store.target();
    let stray = hash("stray");
    for dir in ["debug/build/one", "wasm32/debug/build/two"] {
        fs::create_dir_all(target.join(dir).join(&stray)).unwrap();
    }
    // Documentation of a crate named `build` isn't a profile's directory.
    let pages = ["doc/build/module", "wasm32/doc/build/module"].map(|dir| target.join(dir));
    for page in &pages {
        fs::create_dir_all(page.join(&stray)).unwrap();
    }
    assert_eq!(store.collect().unwrap().directories, 2);
    assert!(pages.iter().all(|page| page.join(&stray).exists()));
    assert_eq!(fixture.units(), ["build", "one"]);
    assert!(
        target
            .join("debug/build/build")
            .join(hash("build"))
            .join("out/libbuild.so")
            .exists()
    );
}

#[test]
fn links_outside_the_directory_go_with_their_unit() {
    let fixture = Fixture::new("uplifted");
    let store = fixture.open();
    let debug = store.target().join("debug");
    fixture.build(&store, "a", &graph(1, &[("one", &[1]), ("gone", &[])]));
    // Another variant takes the name `libone.so` over.
    fixture.build(&store, "b", &graph(1, &[("one#2", &[])]));
    fixture.build(&store, "a", &graph(1, &[("two", &[])]));
    assert_eq!(fixture.units(), ["one-2", "two"]);
    assert!(debug.join("libone.so").exists());
    assert!(!debug.join("libgone.so").exists());

    // Now the name is the dead variant's, and would keep its space.
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    fixture.build(&store, "a", &graph(1, &[("two", &[])]));
    assert_eq!(fixture.units(), ["one-2", "two"]);
    assert!(!debug.join("libone.so").exists());
}

#[test]
fn dead_directories_are_deleted_later() {
    let fixture = Fixture::new("trash");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    let went = fixture.build(&store, "a", &graph(1, &[("two", &[])]));
    assert_eq!(trash_bytes(&fixture.target).unwrap(), went.bytes);
    let trash = store.root().join(TRASH);
    let batch = trash.join(&files::directories(&trash).unwrap()[0]);

    // Somebody else is deleting it.
    let other = fs::File::open(&batch).unwrap();
    other.lock().unwrap();
    assert_eq!(dispose(&fixture.target).batches, 0);
    drop(other);
    // A build script may leave a directory that can't be written to.
    let locked = batch.join("locked");
    fs::create_dir_all(locked.join("sub")).unwrap();
    let mut mode = fs::metadata(&locked).unwrap().permissions();
    mode.set_readonly(true);
    fs::set_permissions(&locked, mode).unwrap();
    let done = wait_for_disposal(&fixture.target);
    assert!(done.failures.is_empty(), "{:?}", done.failures);
    assert_eq!((done.batches, done.bytes), (1, went.bytes));

    // A batch that was never closed is finished by the next collection.
    fs::create_dir(trash.join(".new-abc")).unwrap();
    fs::write(trash.join(".new-abc/file"), vec![1; 50_000]).unwrap();
    assert_eq!(dispose(&fixture.target).batches, 0);
    store.collect().unwrap();
    assert!(trash_bytes(&fixture.target).unwrap() >= 50_000);
    assert_eq!(dispose(&fixture.target).batches, 1);
    assert!(files::directories(&trash).unwrap().is_empty());
}

fn no_space(_: &Path) -> std::io::Result<Space> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Stamp every root of `sweep` as last used at `used`.
fn used(store: &Store, sweep: &str, used: i64) {
    store
        .db()
        .execute(
            "UPDATE obligations SET used = ?2 WHERE sweep = ?1",
            rusqlite::params![sweep, used],
        )
        .unwrap();
}

#[test]
fn the_budget_takes_the_longest_unused_roots_first() {
    let fixture = Fixture::new("budget");
    let store = fixture.open();
    fixture.build(&store, "old", &graph(1, &[("one", &[1]), ("both", &[])]));
    fixture.build(&store, "new", &graph(1, &[("two", &[1]), ("both", &[])]));
    used(&store, "old", 1);
    used(&store, "new", 2);
    let state = |name: &str| {
        store
            .target()
            .join("debug/build")
            .join(name)
            .join(hash(name))
            .join("incremental")
            .exists()
    };
    let all = store.usage().unwrap().bytes;
    let limit = |max_bytes| Budget {
        max_bytes: Some(max_bytes),
        min_free_percent: None,
    };
    let within = enforce(&[&store], limit(all), None, false, &no_space).unwrap();
    assert_eq!(within, Evicted::default());

    let active = [fixture.work("old"), fixture.work("new")];
    let protected = enforce(&[&store], limit(0), Some(&active), false, &no_space).unwrap();
    assert_eq!(protected.bytes, 0);
    assert!(protected.short > 0);

    // Its incremental state is enough, and `both` is needed by a newer root.
    let first = enforce(&[&store], limit(all - 1), None, false, &no_space).unwrap();
    assert_eq!((first.roots, first.short), (0, 0));
    assert_eq!(trash_bytes(&fixture.target).unwrap(), first.bytes);
    assert_eq!(fixture.units(), ["both", "one", "two"]);
    assert!(!state("one") && state("both") && state("two"));

    let left = store.usage().unwrap().bytes;
    assert!(left < all);
    let second = enforce(&[&store], limit(left - 1), None, true, &no_space).unwrap();
    assert_eq!((second.roots, second.short), (1, 0));
    assert_eq!(fixture.units(), ["both", "two"]);
    assert!(state("both") && state("two"));
    assert_eq!(trash_bytes(&fixture.target).unwrap(), 0);

    // Neither the work at hand nor a live attempt loses anything.
    let work = fixture.work("new");
    let spared = enforce(
        &[&store],
        limit(0),
        Some(std::slice::from_ref(&work)),
        false,
        &no_space,
    )
    .unwrap();
    assert_eq!(spared.roots, 0);
    assert!(spared.short > 0);
    let mut attempt = fixture.start(
        &store,
        &work,
        request(),
        &graph(1, &[("two", &[1]), ("both", &[])]),
    );
    attempt.finish().unwrap();
    let held = enforce(&[&store], limit(0), None, false, &no_space).unwrap();
    assert_eq!(held.bytes, 0);
    assert_eq!(fixture.units(), ["both", "two"]);
}

#[test]
fn what_is_dead_goes_before_anything_that_lives() {
    let fixture = Fixture::new("dead-first");
    let store = fixture.open();
    fixture.build(&store, "old", &graph(1, &[("one", &[])]));
    fixture.build(&store, "new", &graph(1, &[("two", &[])]));
    used(&store, "old", 1);
    let each = store.usage().unwrap().bytes / 2;
    let kept = census(&[("old", None, Operation::Test, None)]);
    store.reconcile(&fixture.checkout, &kept).unwrap();
    // The records still count `two`, and are over the limit with it.
    let budget = Budget {
        max_bytes: Some(each),
        min_free_percent: None,
    };
    let evicted = enforce(&[&store], budget, None, false, &no_space).unwrap();
    assert_eq!(evicted, Evicted::default());
    assert_eq!(fixture.units(), ["one"]);
    assert_eq!(store.usage().unwrap().bytes, each);
}

#[test]
fn documentation_counts_and_goes_with_its_unit() {
    let fixture = Fixture::new("doc");
    let store = fixture.open();
    let mut request = request();
    request.operation = Operation::Doc {
        diagnostics: true,
        private_items: false,
    };
    let mut attempt = store
        .begin(&fixture.work("a"), &crate::Members::new(), &mut request)
        .unwrap();
    let target = store.target();
    let mut plan = graph(1, &[("one", &[])]).plan(&target);
    let unit = &mut plan.units[0];
    unit.mode = Mode::Doc;
    unit.shared_dir = true;
    let variant = unit.dir.with_file_name("abcd0123456789ab");
    unit.incremental = None;
    unit.outputs = vec![Output {
        path: target.join("doc/one/index.html"),
        uplifted: None,
    }];
    fs::create_dir_all(unit.dir.join("fingerprint")).unwrap();
    for dir in ["doc/one", "doc/src/one", "doc/two"] {
        fs::create_dir_all(target.join(dir)).unwrap();
        fs::write(target.join(dir).join("index.html"), vec![1; 100_000]).unwrap();
    }
    // Sweep a renders the pages. Sweep b checks the same target.
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    attempt.finish().unwrap();
    attempt.release().unwrap();
    let mut attempt = store
        .begin(&fixture.work("b"), &crate::Members::new(), &mut request)
        .unwrap();
    fs::create_dir_all(&variant).unwrap();
    fs::write(variant.join("messages"), vec![1; 200_000]).unwrap();
    plan.units[0].doc_variant = Some(variant.clone());
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    attempt.finish().unwrap();
    attempt.release().unwrap();
    store.collect().unwrap();
    assert!(variant.exists());
    let owners: i64 = store
        .db()
        .query_row(
            "SELECT count(*) FROM outside WHERE source IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owners, 4);
    assert!(store.usage().unwrap().bytes > 400_000);
    let kept = census(&[("a", None, request.operation, None)]);
    store.reconcile(&fixture.checkout, &kept).unwrap();
    store.collect().unwrap();
    assert!(!variant.exists());
    assert!(target.join("doc/one/index.html").exists());
    assert!(target.join("doc/src/one/index.html").exists());
    store.discard(|_| true).unwrap();
    assert!(target.join("doc/two").exists());
    assert!(!target.join("doc/one").exists() && !target.join("doc/src/one").exists());
}

#[test]
fn a_full_filesystem_counts_against_the_stores_on_it() {
    let fixture = Fixture::new("floor");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    let budget = Budget {
        max_bytes: None,
        min_free_percent: Some(10),
    };
    let free = |available| {
        move |_: &Path| {
            Ok(Space {
                available,
                total: NonZeroU64::new(1_000_000).unwrap(),
            })
        }
    };
    let roomy = enforce(&[&store], budget, None, true, &free(100_000)).unwrap();
    assert_eq!(roomy, Evicted::default());
    let full = enforce(&[&store], budget, None, true, &free(0)).unwrap();
    assert!(full.bytes >= 80_000);
    assert_eq!(trash_bytes(&fixture.target).unwrap(), 0);
}

#[test]
fn usage_says_what_each_root_has_to_itself() {
    let fixture = Fixture::new("usage");
    let store = fixture.open();
    fixture.build(
        &store,
        "a",
        &graph(
            2,
            &[("one", &[2, 3]), ("two", &[3]), ("low", &[]), ("both", &[])],
        ),
    );
    let usage = store.usage().unwrap();
    assert_eq!(usage.directories, 4);
    let [one, two] = usage.roots.as_slice() else {
        panic!("{:?}", usage.roots);
    };
    let each = usage.bytes / 4;
    assert_eq!(
        (one.package.as_str(), one.own, one.bytes),
        ("one", each * 2, each * 3)
    );
    assert_eq!(
        (two.package.as_str(), two.own, two.bytes),
        ("two", each, each * 2)
    );
    // Reading takes nothing over, and finds the same.
    let reader = Store::existing(&fixture.target).unwrap().unwrap();
    assert_eq!(reader.usage().unwrap(), usage);
}

#[test]
fn listing_preserves_idle_and_live_records_and_sidecars() {
    let fixture = Fixture::new("listing");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    let expected = store.usage().unwrap();
    let root = store.root().to_owned();
    let files = || {
        [RECORDS, "records.db-wal", "records.db-shm", "owner"].map(|name| {
            let path = root.join(name);
            path.exists().then(|| {
                (
                    path.metadata().unwrap().modified().unwrap(),
                    fs::read(path).unwrap(),
                )
            })
        })
    };
    let check = || {
        let before = files();
        let reader = Store::existing(&fixture.target).unwrap().unwrap();
        assert!(reader.0.db().is_readonly("main").unwrap());
        assert_eq!(reader.usage().unwrap(), expected);
        drop(reader);
        assert!(before == files());
    };
    check();
    drop(store);
    check();
}

#[test]
fn test_executables_are_counted_once_and_for_the_sweep_that_alone_needs_them() {
    let fixture = Fixture::new("spending");
    let store = fixture.open();
    let tests = |roots, units| Graph {
        mode: Mode::Test,
        ..graph(roots, units)
    };
    let all: &[(&str, &[u64])] = &[("one", &[2]), ("two", &[2]), ("both", &[])];
    fixture.build(&store, "a", &tests(2, all));
    fixture.build(&store, "b", &tests(1, &[("one", &[1]), ("both", &[])]));
    let spending = store.test_spending(&fixture.checkout).unwrap();
    let one = TestSpace {
        executables: 1,
        bytes: spending.bytes / 3,
    };
    assert_eq!(
        spending.packages,
        [("one".to_owned(), one), ("two".to_owned(), one)].into()
    );
    assert_eq!(spending.sweeps, [("a".to_owned(), one)].into());
    let elsewhere = store.test_spending(Path::new("/elsewhere")).unwrap();
    assert_eq!(elsewhere, TestSpending::default());
}

#[test]
fn discarded_packages_are_built_again() {
    let fixture = Fixture::new("discard");
    let store = fixture.open();
    let built = graph(1, &[("one", &[1]), ("low", &[])]);
    fixture.build(&store, "a", &built);
    let went = store.discard(|id| id.contains("/one#")).unwrap();
    assert_eq!(went.directories, 1);
    assert_eq!(fixture.units(), ["low"]);
    // The link would have kept the space.
    assert!(!store.target().join("debug/libone.so").exists());
    assert!(store.target().join("debug/liblow.so").exists());
    fixture.build(&store, "a", &built);
    assert_eq!(fixture.units(), ["low", "one"]);
    assert!(store.usage().unwrap().bytes > went.bytes);
}

#[test]
fn a_container_brokkr_did_not_make_is_left_alone() {
    let fixture = Fixture::new("foreign");
    assert!(Store::existing(&fixture.target).unwrap().is_none());
    let root = fixture.target.join(CONTAINER);
    fs::create_dir_all(root.join("debug")).unwrap();
    assert!(matches!(
        Store::open(&fixture.target, &fixture.checkout.metadata().unwrap()),
        Err(Error::Refused(_))
    ));
    fs::remove_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&fixture.checkout, &root).unwrap();
    assert!(matches!(
        Store::open(&fixture.target, &fixture.checkout.metadata().unwrap()),
        Err(Error::Refused(_))
    ));
    fs::remove_file(&root).unwrap();
    // A claim cut short is taken over.
    fs::create_dir(&root).unwrap();
    fs::write(root.join(MARKER), "brok").unwrap();
    drop(fixture.open());
    assert!(root.join("CACHEDIR.TAG").exists());
}

#[test]
fn unreadable_records_are_started_over() {
    let fixture = Fixture::new("corrupt");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    let records = store.root().join(RECORDS);
    let link = store.target().join("debug/libone.so");
    let doc = store.target().join("doc/one/index.html");
    fs::create_dir_all(doc.parent().unwrap()).unwrap();
    fs::write(&doc, "page").unwrap();
    assert!(link.exists());
    drop(store);
    fs::write(&records, vec![b'x'; 8192]).unwrap();
    drop(fixture.open());
    assert!(!link.exists() && !doc.exists());
    assert_eq!(fixture.units(), [""; 0]);
}

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by cargo.\n";

fn cc(args: &[&str]) {
    let done = Command::new("cc").args(args).output().unwrap();
    let error = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "cc {args:?}: {error}");
}

/// Write over what is there, as a build script may: the file stays the same.
fn overwrite(path: &Path, bytes: &[u8]) {
    let mut file = fs::File::options()
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

/// A program that first loads its libraries when told to, after the originals
/// were overwritten and removed.
#[test]
fn a_pinned_library_is_the_one_that_was_built() {
    let dir = SCRATCH.dir("build-store", "load").canonicalize().unwrap();
    let target = dir.join("target");
    let native = target.join("debug/build/x/1/out");
    let profile = target.join("debug");
    let private = native.join("private");
    fs::create_dir_all(&private).unwrap();
    fs::write(target.join("CACHEDIR.TAG"), TAG).unwrap();
    fs::write(profile.join(".cargo-lock"), "").unwrap();
    let text = |path: &Path| path.to_str().unwrap().to_owned();
    let library = |answer: u32| {
        let source = dir.join("low.c");
        let code = format!("int low(void) {{ return {answer}; }}\n");
        fs::write(&source, code).unwrap();
        let out = dir.join(format!("low-{answer}.so"));
        cc(&["-shared", "-fPIC", "-o", &text(&out), &text(&source)]);
        fs::read(out).unwrap()
    };
    let (first, second) = (library(1), library(2));
    // `libtop.so` finds `liblow.so` relative to itself.
    fs::write(private.join("liblow.so"), &first).unwrap();
    let source = dir.join("top.c");
    fs::write(
        &source,
        "int low(void); int top(void) { return 10 + low(); }\n",
    )
    .unwrap();
    cc(&[
        "-shared",
        "-fPIC",
        "-Wl,-rpath,$ORIGIN/private",
        "-o",
        &text(&native.join("libtop.so.1")),
        &text(&source),
        &format!("-L{}", text(&private)),
        "-llow",
    ]);
    std::os::unix::fs::symlink("libtop.so.1", native.join("libtop.so")).unwrap();
    // One that cargo has linked beside the programs.
    fs::write(profile.join("libside.so"), &first).unwrap();

    let source = dir.join("main.c");
    fs::write(
        &source,
        r#"
        #include <dlfcn.h>
        #include <stdio.h>
        int main(void) {
            getchar();
            void *top = dlopen("libtop.so", RTLD_NOW);
            void *side = dlopen("libside.so", RTLD_NOW);
            if (!top || !side) { puts(dlerror()); return 1; }
            int (*a)(void) = (int (*)(void))dlsym(top, "top");
            int (*b)(void) = (int (*)(void))dlsym(side, "low");
            printf("%d %d\n", a(), b());
        }
        "#,
    )
    .unwrap();
    let program = dir.join("program");
    cc(&["-o", &text(&program), &text(&source), "-ldl"]);

    let search = std::env::join_paths([&native, &profile]).unwrap();
    let pins = dir.join("pins");
    let pinned = pin_libraries(&search, &pins).unwrap().unwrap();
    let mut child = Command::new(&program)
        .env("LD_LIBRARY_PATH", pinned)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for path in [private.join("liblow.so"), profile.join("libside.so")] {
        overwrite(&path, &second);
    }
    fs::remove_dir_all(&target).unwrap();
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let output = child.wait_with_output().unwrap();
    // Both libraries define `low`, and the one loaded first would answer for
    // both if the search didn't keep them apart.
    assert_eq!(String::from_utf8_lossy(&output.stdout), "11 1\n");
}

#[test]
fn a_pin_has_the_directories_the_loader_would_search() {
    let dir = SCRATCH.dir("build-store", "pin").canonicalize().unwrap();
    let target = dir.join("target");
    let unit = target.join("debug/build/x/1");
    let native = unit.join("out");
    let cached = dir.join("cached");
    for path in [&native.join("sub"), &cached, &unit.join("beside")] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(target.join("CACHEDIR.TAG"), TAG).unwrap();
    // A cache of somebody else's isn't cargo's.
    fs::write(cached.join("CACHEDIR.TAG"), "Signature: 8a47\n").unwrap();
    fs::write(native.join("sub/data"), "data").unwrap();
    fs::write(unit.join("beside/other"), "other").unwrap();
    for (link, text) in [
        ("inside", "sub/data"),
        ("directory", "sub"),
        ("leaves", "../beside/other"),
        ("far", "../beside"),
        ("back", "../out"),
        ("nowhere", "../missing"),
    ] {
        std::os::unix::fs::symlink(text, native.join(link)).unwrap();
    }
    let missing = target.join("debug/build/y/2/out");
    let system = Path::new("/usr/lib");
    let search = std::env::join_paths([system, &native, &cached, &missing]).unwrap();
    let pins = dir.join("pins");
    let value = pin_libraries(&search, &pins).unwrap().unwrap();
    let copy = pins.join("1");
    let expected = [system.to_owned(), copy.clone(), cached, pins.join("3")];
    assert_eq!(std::env::split_paths(&value).collect::<Vec<_>>(), expected);
    assert_eq!(files::list(&pins.join("3")).unwrap().len(), 0);
    let read = |name: &str| fs::read_to_string(copy.join(name)).unwrap();
    assert_eq!(read("inside"), "data");
    assert_eq!(read("directory/data"), "data");
    assert_eq!(read("leaves"), "other");
    assert_eq!(read("far/other"), "other");
    let is_link = |name: &str| fs::symlink_metadata(copy.join(name)).is_ok_and(|m| m.is_symlink());
    assert!(is_link("inside") && is_link("directory"));
    assert!(!is_link("leaves") && !is_link("far"));
    assert!(!copy.join("back").exists() && !is_link("nowhere"));
    // Nothing of cargo's, nothing to do.
    let none = pin_libraries(OsStr::new("/usr/lib:relative"), &pins).unwrap();
    assert!(none.is_none());
}

#[test]
fn reap_waits_for_the_gate_and_only_trusts_a_live_owner() {
    let fixture = Fixture::new("reap");
    let store = fixture.open();
    let root = store.root().to_owned();
    let lock = fixture.checkout.metadata().unwrap();
    let gate = File::open(&root).unwrap();
    gate.try_lock().unwrap();
    assert!(may_reap(&root, &lock, || false).is_err());
    let mut held = Some(gate);
    assert!(may_reap(&root, &lock, || held.take().is_some()).unwrap());
    assert!(held.is_none());
    fs::remove_file(root.join("owner")).unwrap();
    assert!(may_reap(&root, &lock, || false).is_err());
    drop(store);
    assert!(may_reap(&root, &lock, || false).unwrap());
}

#[test]
fn a_store_admits_one_lock_until_its_last_user_leaves() {
    let fixture = Fixture::new("owners");
    let first = fixture.open();
    let second = fixture.open();
    drop(first);
    let other = fixture.target.metadata().unwrap();
    let target = &fixture.target;
    assert!(
        matches!(Store::open(target, &other), Err(Error::Refused(why)) if why.contains("another brokkr lock"))
    );
    assert!(matches!(
        Store::for_budget(target, &other),
        Err(Error::Refused(_))
    ));
    assert!(Store::existing(target).unwrap().is_some());
    drop(second);
    let budget = Store::for_budget(target, &other).unwrap().unwrap();
    assert!(matches!(
        Store::open(target, &fixture.checkout.metadata().unwrap()),
        Err(Error::Refused(_))
    ));
    drop(budget);
    drop(Store::open(target, &other).unwrap());
}

#[test]
fn identical_closures_own_their_units_together() {
    let fixture = Fixture::new("twins");
    let store = fixture.open();
    let graph = graph(2, &[("one", &[2]), ("two", &[2]), ("both", &[])]);
    for sweep in ["first", "second"] {
        fixture.build(&store, sweep, &graph);
    }
    let usage = store.usage().unwrap();
    assert_eq!(usage.roots.len(), 4);
    let closures: BTreeSet<_> = usage.roots.iter().map(|r| r.closure).collect();
    assert_eq!(closures.len(), 2);
    assert!(usage.bytes > 0);
    for root in usage.roots {
        assert_eq!(root.own, 0);
        assert_eq!(root.group_own, usage.bytes / 3);
        assert_eq!(root.bytes, root.group_own * 2);
    }
}

fn packages(root: &Path, name: &str) -> crate::Members {
    let mut packages = crate::Members::new();
    packages.add(name, "0.1.0", root, true);
    packages
}

fn legacy(store: &Store, version: i64) {
    let db = store.db();
    db.execute_batch(
        "
        ALTER TABLE configured DROP COLUMN packages;
        ALTER TABLE configured DROP COLUMN scope;
        ALTER TABLE selections DROP COLUMN evidence;
        ALTER TABLE configured DROP COLUMN config;
        ALTER TABLE attempts DROP COLUMN config;
        CREATE TABLE saved AS SELECT * FROM selections;
        DROP TABLE selections;
        CREATE TABLE previous AS SELECT id, checkout, adhoc, sweep, part, operation, dev, package,
            kind, target, mode, platform, definition, session, closure, used FROM obligations;
        DROP TABLE obligations;
        ALTER TABLE previous RENAME TO obligations;
        CREATE INDEX obligations_closure ON obligations(closure);
        ALTER TABLE saved RENAME TO selections;
        DROP TABLE shared_members;",
    )
    .unwrap();
    if version == 3 {
        db.execute_batch("DROP TABLE checkouts;").unwrap();
    } else {
        db.execute_batch("ALTER TABLE checkouts DROP COLUMN legacy; CREATE TABLE shared_members(package TEXT, checkout TEXT);")
            .unwrap();
    }
    db.pragma_update(None, "user_version", version).unwrap();
}

#[test]
fn a_copy_cannot_claim_existing_builds_and_leaves_no_target() {
    let fixture = Fixture::new("copies");
    let graph = graph(1, &[("one", &[])]);
    let store = fixture.open();
    fixture.build(&store, "main", &graph);
    let bytes = store.usage().unwrap().bytes;
    // A store with closures and no checkout reservations.
    store
        .db()
        .execute(
            "UPDATE directories SET package_id = ?1",
            [format!(
                "path+file://{}#one@0.1.0",
                fixture.checkout.display()
            )],
        )
        .unwrap();
    legacy(&store, 3);
    drop(store);

    let store = fixture.open();
    let main = fixture.checkout.as_path();
    let copy = main.join("copy");
    fs::create_dir(&copy).unwrap();
    let members = packages(&copy, "one");
    let private = store.cargo_target(&copy, &members).unwrap();
    assert_ne!(private, store.target());
    assert_eq!(
        store.cargo_target(main, &packages(main, "one")).unwrap(),
        store.target()
    );
    assert_eq!(store.usage().unwrap().bytes, bytes);
    let unrelated = packages(&fixture.target, "other");
    assert_eq!(
        store.cargo_target(&fixture.target, &unrelated).unwrap(),
        store.target()
    );

    let work = Work {
        checkout: copy.clone(),
        ..fixture.work("copy")
    };
    let mut live = fixture.start(&store, &work, request(), &graph);
    live.finish().unwrap();
    let program = private.join("debug/libone.so");
    assert!(program.exists());
    assert_eq!(artifact_target(&program), Some(private.as_path()));
    assert_eq!(store.usage().unwrap().bytes, bytes * 2);
    let reopened = fixture.open();
    assert_eq!(reopened.cargo_target(&copy, &members).unwrap(), private);
    let stray = private.join("debug/build/lost/0123456789abcdef");
    fs::create_dir_all(&stray).unwrap();
    reopened.collect().unwrap();
    assert!(!stray.exists());
    fs::remove_dir(&copy).unwrap();
    reopened.collect().unwrap();
    assert!(program.exists());
    live.release().unwrap();
    reopened.collect().unwrap();
    assert!(!private.exists());
    assert!(store.target().join("debug/libone.so").exists());
    assert_eq!(store.usage().unwrap().bytes, bytes);
}

#[test]
fn a_replacement_at_the_same_path_cannot_use_the_previous_copy() {
    let fixture = Fixture::new("replacement");
    let store = fixture.open();

    let copy = fixture.checkout.join("copy");
    fs::create_dir(&copy).unwrap();
    let members = packages(&copy, "one");
    store
        .cargo_target(&fixture.checkout, &packages(&fixture.checkout, "one"))
        .unwrap();
    let private = store.cargo_target(&copy, &members).unwrap();
    fs::rename(&copy, fixture.checkout.join("moved")).unwrap();
    fs::create_dir(&copy).unwrap();
    let reopened = fixture.open();
    assert_ne!(reopened.cargo_target(&copy, &members).unwrap(), private);
    assert!(!private.exists());
}

#[test]
fn configured_roots_belong_to_one_config_in_one_workspace() {
    let fixture = Fixture::new("configs");
    let store = fixture.open();
    let work = |config: &str| Work {
        config: config.to_owned(),
        ..fixture.work("same")
    };
    let mut census = census(&[("same", None, Operation::Build, Some(Targets::Default))]);
    for (config, name) in [("root", "one"), ("member", "one#2")] {
        census.config = config.into();
        store.reconcile(&fixture.checkout, &census).unwrap();
        fixture.build_as(&store, &work(config), request(), &graph(1, &[(name, &[])]));
    }
    assert_eq!(fixture.units(), ["one", "one-2"]);
    let changed = Graph {
        rustc: "rustc 2",
        ..graph(1, &[("one#3", &[])])
    };
    fixture.build_as(&store, &work("member"), request(), &changed);
    assert_eq!(fixture.units(), ["one", "one-3"]);
    census.builds.clear();
    store.reconcile(&fixture.checkout, &census).unwrap();
    store.collect().unwrap();
    assert_eq!(fixture.units(), ["one"]);
}

#[test]
fn only_equal_local_paths_names_and_versions_conflict() {
    let fixture = Fixture::new("package-keys");
    let store = fixture.open();
    for (dir, path, version, shared) in [
        ("a", "lib", "1", true),
        ("b", "nested/lib", "1", true),
        ("c", "lib", "2", true),
        ("d", "lib", "1", false),
    ] {
        let root = fixture.checkout.join(dir);
        fs::create_dir(&root).unwrap();
        let mut local = packages(&root, dir);
        local.add("common", version, &root.join(path), false);
        local.add("outside", "1", &fixture.checkout, false);
        assert_eq!(
            store.cargo_target(&root, &local).unwrap() == store.target(),
            shared
        );
    }
}

#[test]
fn a_member_private_target_goes_away_when_the_workspace_reserves() {
    let fixture = Fixture::new("member-copy");
    let store = fixture.open();
    let root = &fixture.checkout;
    let member = root.join("member");
    fs::create_dir(&member).unwrap();
    let mut members = packages(root, "root");
    members.add("one", "0.1.0", &member, true);
    store.cargo_target(root, &members).unwrap();
    fixture.build(&store, "root", &graph(1, &[("one", &[])]));
    let private = store
        .cargo_target(&member, &packages(&member, "root"))
        .unwrap();
    assert_ne!(private, store.target());
    fixture.build_as(
        &store,
        &Work {
            checkout: member.clone(),
            ..fixture.work("member")
        },
        request(),
        &graph(1, &[("one", &[])]),
    );
    legacy(&store, 4);
    drop(store);
    let store = fixture.open();
    assert_eq!(store.cargo_target(root, &members).unwrap(), store.target());
    store.collect_if_stale().unwrap();
    assert!(!private.exists());
    assert_eq!(fixture.units(), ["one"]);
}

#[test]
fn a_shared_member_build_survives_a_copy_arriving_before_its_workspace() {
    let fixture = Fixture::new("member-first");
    let root = &fixture.checkout;
    let member = root.join("lib");
    let copy = root.join("copy");
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers=['lib']\n").unwrap();
    fs::create_dir(&member).unwrap();
    fs::create_dir(&copy).unwrap();
    fs::write(member.join("brokkr.toml"), "project='member'").unwrap();
    let store = fixture.open();
    let work = Work {
        checkout: member.clone(),
        ..fixture.work("same")
    };
    fixture.build_as(&store, &work, request(), &graph(1, &[("one", &[])]));
    store
        .db()
        .execute(
            "UPDATE directories SET package_id = ?1",
            [format!("path+file://{}#one@0.1.0", member.display())],
        )
        .unwrap();
    store
        .cargo_target(&member, &packages(&member, "one"))
        .unwrap();
    let redundant = store.cargo_target(root, &packages(root, "one")).unwrap();
    assert_ne!(redundant, store.target());
    legacy(&store, 4);
    drop(store);
    let store = fixture.open();
    let local = |dir: &Path| packages(&dir.join("lib"), "one");
    let private = store.cargo_target(&copy, &local(&copy)).unwrap();
    assert_ne!(private, store.target());
    assert_eq!(
        store.cargo_target(root, &local(root)).unwrap(),
        store.target()
    );
    store.reconcile(root, &Census::default()).unwrap();
    store.collect().unwrap();
    assert!(!redundant.exists());
    assert!(private.exists());
    assert_eq!(fixture.units(), ["one"]);
    let census = Census {
        config: member.to_str().unwrap().to_owned(),
        ..Census::default()
    };
    assert_eq!(store.reconcile(root, &census).unwrap(), 1);
}

#[test]
fn migration_reserves_path_dependencies_from_an_interrupted_build() {
    let fixture = Fixture::new("interrupted-copy");
    let store = fixture.open();
    let mut request = request();
    let attempt = store
        .begin(&fixture.work("main"), &crate::Members::new(), &mut request)
        .unwrap();
    let mut plan = graph(1, &[("one", &[1]), ("dep", &[])]).plan(&store.target());
    plan.units[1].package_id = format!(
        "path+file://{}/our%20dep#dep@1.0.0",
        fixture.checkout.display()
    );
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    for unit in &plan.units {
        make(unit, true);
    }
    drop(attempt);
    legacy(&store, 4);
    drop(store);
    let store = fixture.open();
    let copy = fixture.checkout.join("copy");
    fs::create_dir(&copy).unwrap();
    let mut packages = packages(&copy, "other");
    packages.add("dep", "1.0.0", &copy.join("our dep"), false);
    assert_ne!(
        store.cargo_target(&copy, &packages).unwrap(),
        store.target()
    );
    assert_eq!(fixture.units(), ["dep", "one"]);
}

#[test]
fn invalid_answers_leave_the_previous_closure_alone_even_after_recovery() {
    let fixture = Fixture::new("bad-plan");
    let store = fixture.open();
    let work = fixture.work("all");
    fixture.build(&store, "all", &graph(1, &[("one", &[1]), ("good", &[])]));
    for case in 0..15 {
        let mut request = request();
        let mut members = crate::Members::new();
        if case == 14 {
            request.targets = tests(Names::Only(vec!["deadline".into()]));
        }
        if case == 12 {
            members = packages(&fixture.checkout, "different");
        } else {
            request.domain.members = Members::Only(vec!["one".into()]);
        }
        let mut attempt = store.begin(&work, &members, &mut request).unwrap();
        let mut plan = graph(1, &[("one", &[1]), ("other", &[])]).plan(&request.target_dir);
        let mut outcome = Outcome {
            timings: None,
            compiled: Vec::new(),
            programs: Vec::new(),
            doctests: Vec::new(),
            error: None,
        };
        match case {
            0 => plan.units[1].index = 0,
            1 => plan.units[0].deps[0].unit = 9,
            2 => plan.roots[0] = 9,
            3 => plan.units[0].mode = Mode::Doc,
            4 => plan.units[0].package = "wrong".into(),
            5 => plan.units[1].dir = request.target_dir.join("../escape"),
            6 => plan.units[0].outputs[0].path = fixture.checkout.clone(),
            7 => plan.units[0].outputs[0].uplifted = Some(fixture.checkout.clone()),
            8 => plan.units[0].incremental = Some(fixture.checkout.clone()),
            9 => plan.units[0].dir = request.target_dir.join(".checkouts/other/build"),
            10 => plan.roots.clear(),
            12 => {}
            13 => plan.units[0].dir = request.target_dir.join("debug"),
            14 => plan.units[0].kind = TargetKind::Test,
            _ => outcome.programs.push(brokkr_build_plan::Launch {
                unit: 9,
                subject: request.target_dir.join("debug/app"),
                cwd: fixture.checkout.clone(),
                argv: Vec::new(),
                env: Default::default(),
            }),
        }
        brokkr_build_plan::write(&request.plan, &plan).unwrap();
        brokkr_build_plan::write(&request.outcome, &outcome).unwrap();
        assert!(
            matches!(attempt.finish(), Err(Error::Refused(_))),
            "case {case}"
        );
        drop(attempt);
        store.recover().unwrap();
        store.collect().unwrap();
        assert_eq!(fixture.units(), ["good", "one"], "case {case}");
    }
}

#[test]
fn a_new_attempt_stops_pending_eviction() {
    let fixture = Fixture::new("eviction-race");
    let store = fixture.open();
    let graph = graph(1, &[("one", &[])]);
    fixture.build(&store, "all", &graph);
    for planned in [false, true] {
        let mut live = None;
        let applied = crate::budget::apply_after(&store, || {
            let mut request = request();
            live = Some(
                store
                    .begin(&fixture.work("other"), &crate::Members::new(), &mut request)
                    .unwrap(),
            );
            if planned {
                brokkr_build_plan::write(&request.plan, &graph.plan(&store.target())).unwrap();
            }
        })
        .unwrap();
        assert!(!applied);
        assert!(
            graph.plan(&store.target()).units[0]
                .dir
                .join("incremental/state")
                .is_file()
        );
        assert_eq!(store.usage().unwrap().roots.len(), 1);
        drop(live);
        store.recover().unwrap();
    }
}

#[test]
fn lost_records_wait_for_an_unrecorded_owner() {
    let fixture = Fixture::new("reset-live");
    let store = fixture.open();
    let live = store
        .begin(
            &fixture.work("main"),
            &crate::Members::new(),
            &mut request(),
        )
        .unwrap();
    let program = store.target().join("program");
    fs::write(&program, "linked").unwrap();
    store
        .db()
        .execute_batch("CREATE TABLE reset_pending (id INTEGER); DELETE FROM attempts;")
        .unwrap();
    assert!(matches!(store.recover(), Err(Error::Refused(_))));
    assert!(program.exists());
    drop(live);
    store.recover().unwrap();
    assert!(!program.exists());
}

#[test]
fn inherited_flags_keep_unselected_test_executables() {
    let fixture = Fixture::new("inherited");
    let work = Work {
        sweep: Sweep::AdHoc {
            command: "test".into(),
            name: "all".into(),
        },
        ..fixture.work("")
    };
    for narrow in [false, true] {
        let store = fixture.open();
        let mut req = request();
        if narrow {
            req.targets = tests(Names::Only(vec!["deadline".into()]));
        }
        let units = [("a", &[][..]), ("a#2", &[][..])];
        let count = if narrow { 1 } else { 2 };
        let mut attempt = fixture.start(&store, &work, req, &graph(count, &units[..count]));
        let written: Request = brokkr_build_plan::read(&attempt.request()).unwrap();
        let mut plan: Plan = brokkr_build_plan::read(&written.plan).unwrap();
        for (unit, name) in plan.units.iter_mut().zip(["deadline", "harness_version"]) {
            unit.kind = TargetKind::Test;
            unit.target = name.into();
        }
        brokkr_build_plan::write(&written.plan, &plan).unwrap();
        attempt.finish().unwrap();
        attempt.release().unwrap();
        assert_eq!(fixture.units(), ["a", "a-2"]);
    }
}

#[test]
fn census_drops_packages_and_targets_that_still_exist() {
    let fixture = Fixture::new("removed-selection");
    let store = fixture.open();
    fixture.build(&store, "all", &graph(2, &[("a", &[]), ("b", &[])]));
    let mut config = census(&[("all", None, Operation::Test, Some(Targets::Default))]);
    config.builds[0].packages = Some(["a".into()].into());
    assert_eq!(store.reconcile(&fixture.checkout, &config).unwrap(), 1);
    store.collect().unwrap();
    assert_eq!(fixture.units(), ["a"]);
    config.builds[0].targets = Some(tests(Names::Only(vec!["deadline".into()])));
    assert_eq!(store.reconcile(&fixture.checkout, &config).unwrap(), 1);
}

#[test]
fn collection_forgets_only_the_vanished_config_without_a_census() {
    let fixture = Fixture::new("missing-config");
    let store = fixture.open();
    let member = fixture.checkout.join("member");
    fs::create_dir(&member).unwrap();
    for (dir, name) in [(&fixture.checkout, "root"), (&member, "member")] {
        fs::write(dir.join("brokkr.toml"), "project='probe'").unwrap();
        let mut config = census(&[("all", None, Operation::Test, Some(Targets::Default))]);
        config.config = dir.to_str().unwrap().to_owned();
        store.reconcile(&fixture.checkout, &config).unwrap();
        let work = Work {
            config: config.config,
            ..fixture.work("all")
        };
        fixture.build_as(&store, &work, request(), &graph(1, &[(name, &[])]));
    }
    assert_eq!(fixture.units(), ["member", "root"]);
    fs::remove_file(member.join("brokkr.toml")).unwrap();
    drop(store);
    let store = fixture.open();
    store.collect().unwrap();
    assert_eq!(fixture.units(), ["root"]);
    let count: i64 = store
        .db()
        .query_row("SELECT count(*) FROM configured", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn reordered_names_share_one_ad_hoc_selection() {
    let fixture = Fixture::new("order");
    let store = fixture.open();
    let work = Work {
        sweep: Sweep::AdHoc {
            command: "test".into(),
            name: "probe".into(),
        },
        ..fixture.work("")
    };
    for order in [["first", "second"], ["second", "first"]] {
        let mut req = request();
        req.targets = tests(Names::Only(order.map(str::to_owned).into()));
        let Targets::Only { lib, .. } = &mut req.targets else {
            unreachable!()
        };
        *lib = true;
        fixture.build_as(&store, &work, req, &graph(1, &[("lib", &[])]));
    }
    let count: i64 = store
        .db()
        .query_row("SELECT count(*) FROM selections", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn a_complete_support_request_can_stop_widening() {
    let fixture = Fixture::new("support");
    let store = fixture.open();
    let work = fixture.work("all");
    let mut config = census(&[("all", None, Operation::Build, Some(Targets::Default))]);
    config.builds[0].packages = Some(["a".into()].into());
    store.reconcile(&fixture.checkout, &config).unwrap();
    let mut req = request();
    req.operation = Operation::Build;
    req.select = select(&["a"]);
    let mut attempt = fixture.start(
        &store,
        &work,
        req.clone(),
        &graph(2, &[("a", &[]), ("b", &[])]),
    );
    let written: Request = brokkr_build_plan::read(&attempt.request()).unwrap();
    let mut plan: Plan = brokkr_build_plan::read(&written.plan).unwrap();
    plan.widened = true;
    brokkr_build_plan::write(&written.plan, &plan).unwrap();
    attempt.finish().unwrap();
    attempt.release().unwrap();
    assert_eq!(store.reconcile(&fixture.checkout, &config).unwrap(), 0);
    fixture.build_as(&store, &work, req, &graph(1, &[("a", &[])]));
    assert_eq!(fixture.units(), ["a"]);
}

#[test]
fn the_plan_can_cover_more_than_the_census_predicts_without_lto() {
    let fixture = Fixture::new("selection-evidence");
    let store = fixture.open();
    let mut config = census(&[("all", None, Operation::Test, Some(tests(Names::All)))]);
    config.builds[0].packages = Some(["a".into()].into());
    store.reconcile(&fixture.checkout, &config).unwrap();
    // The actual request differs in both packages and target filters.
    fixture.build(&store, "all", &graph(2, &[("a", &[]), ("b", &[])]));
    assert_eq!(store.reconcile(&fixture.checkout, &config).unwrap(), 0);
    config.builds[0].packages = Some(["c".into()].into());
    assert_eq!(store.reconcile(&fixture.checkout, &config).unwrap(), 2);
}
