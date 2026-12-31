#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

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
    rustc: &'a str,
}

impl Graph<'_> {
    fn plan(&self, target: &Path) -> Plan {
        let units = self
            .units
            .iter()
            .zip(0..)
            .map(|(&(name, deps), index)| unit(target, name, index, deps))
            .collect::<Vec<_>>();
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
        rustc: "rustc 1",
    }
}

fn unit(target: &Path, name: &str, index: u64, deps: &[u64]) -> Unit {
    // `name#2` is another variant of `name`.
    let package = name.split('#').next().unwrap();
    let hash = name.replace('#', "-");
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
        Store::open(&self.target).unwrap()
    }

    fn work(&self, sweep: &str) -> Work {
        Work {
            checkout: self.checkout.clone(),
            sweep: Sweep::Configured(sweep.to_owned()),
            part: None,
            environment: Vec::new(),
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
        let attempt = store.begin(work, &mut request).unwrap();
        let written: Request = brokkr_build_plan::read(&attempt.request()).unwrap();
        assert_eq!(written, request);
        let plan = graph.plan(&request.target_dir);
        brokkr_build_plan::write(&request.plan, &plan).unwrap();
        for unit in &plan.units {
            make(unit, true);
        }
        let outcome = Outcome {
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
            .collect();
        out.sort();
        out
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
    // A new compiler retires what the old one built, selected or not.
    let new = Graph {
        rustc: "rustc 2",
        ..graph(1, &[("one#3", &[])])
    };
    fixture.build_as(&store, &work, part.clone(), &new);
    assert_eq!(fixture.units(), ["one-3"]);
    // And so does a variable the definition depends on.
    let flags = Work {
        environment: vec![("RUSTFLAGS".to_owned(), "-g".to_owned())],
        ..work
    };
    part.select = select(&["two"]);
    fixture.build_as(&store, &flags, part, &graph(1, &[("two#2", &[])]));
    assert_eq!(fixture.units(), ["two-2"]);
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
    fixture.build_as(
        &store,
        &work,
        narrow.clone(),
        &graph(1, &[("one", &[1]), ("low", &[])]),
    );
    narrow.select.clear();
    narrow.targets = tests(Names::Only(vec!["two".to_owned()]));
    fixture.build_as(&store, &work, narrow.clone(), &graph(1, &[("two", &[])]));
    assert_eq!(fixture.units(), ["low", "one", "three", "two"]);

    // They share a root's closure, so `low` goes though two of them had it.
    fixture.build(
        &store,
        "a",
        &graph(3, &[("one", &[]), ("two", &[]), ("three", &[])]),
    );
    assert_eq!(fixture.units(), ["one", "three", "two"]);

    // The choice that asked for `three` no longer finds it, nor `two`, which
    // another choice still has.
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    assert_eq!(fixture.units(), ["one", "two"]);

    // A new compiler retires them all, whatever asked for them.
    let new = Graph {
        rustc: "rustc 2",
        ..graph(1, &[("two#2", &[])])
    };
    fixture.build_as(&store, &work, narrow, &new);
    assert_eq!(fixture.units(), ["two-2"]);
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
fn each_part_of_a_family_has_its_own_definition() {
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
fn an_ad_hoc_build_lives_until_the_next_one_of_its_command() {
    let fixture = Fixture::new("adhoc");
    let work = |command: &str, name: &str| Work {
        sweep: Sweep::AdHoc {
            command: command.to_owned(),
            name: name.to_owned(),
        },
        ..fixture.work("")
    };
    let store = fixture.open();
    fixture.build_as(
        &store,
        &work("check", "x"),
        request(),
        &graph(1, &[("one", &[])]),
    );
    // The same command goes on with another sweep.
    fixture.build_as(
        &store,
        &work("check", "y"),
        request(),
        &graph(1, &[("two", &[])]),
    );
    drop(store);
    let store = fixture.open();
    fixture.build_as(
        &store,
        &work("run", "x"),
        request(),
        &graph(1, &[("three", &[])]),
    );
    assert_eq!(fixture.units(), ["one", "three", "two"]);
    drop(store);
    let store = fixture.open();
    // The config doesn't have ad hoc sweeps, and doesn't end them.
    store
        .reconcile(&fixture.checkout, &Census::default())
        .unwrap();
    fixture.build_as(
        &store,
        &work("check", "x"),
        request(),
        &graph(1, &[("four", &[])]),
    );
    assert_eq!(fixture.units(), ["four", "three"]);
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
    let mut census = Census {
        sweeps: BTreeSet::from(["a".to_owned(), "b".to_owned()]),
        targets: None,
    };
    assert_eq!(store.reconcile(&fixture.checkout, &census).unwrap(), 0);
    census.sweeps.remove("b");
    census.targets = Some(BTreeSet::from([CensusTarget::new(
        "one",
        TargetKind::Lib,
        "one",
    )]));
    fs::remove_dir(&elsewhere.checkout).unwrap();
    assert_eq!(store.reconcile(&fixture.checkout, &census).unwrap(), 3);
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
    let resolving = store.begin(&fixture.work("b"), &mut request()).unwrap();
    assert!(running.release().unwrap().deferred);
    assert_eq!(fixture.units(), ["low", "one"]);
    assert_eq!(resolving.release().unwrap().directories, 1);
    assert_eq!(fixture.units(), ["one"]);
}

#[test]
fn a_killed_build_keeps_what_it_finished() {
    let fixture = Fixture::new("killed");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[1]), ("old", &[])]));
    let mut request = request();
    let attempt = store.begin(&fixture.work("a"), &mut request).unwrap();
    let plan = graph(1, &[("one", &[1]), ("new", &[])]).plan(&store.target());
    brokkr_build_plan::write(&request.plan, &plan).unwrap();
    make(&plan.units[0], false);
    make(&plan.units[1], true);
    // As when the process dies: the lock goes and the records stay.
    drop(attempt);
    drop(store);

    let store = fixture.open();
    assert_eq!(store.collect().unwrap().directories, 1);
    assert_eq!(fixture.units(), ["new", "one"]);
    let left = |unit: &Unit| {
        let mut names = files::directories(&unit.dir).unwrap();
        names.sort();
        names
    };
    assert_eq!(left(&plan.units[0]), ["incremental"]);
    assert_eq!(left(&plan.units[1]), ["fingerprint", "incremental", "out"]);
    assert!(
        files::directories(&store.root().join(ATTEMPTS))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_refused_request_and_a_bare_plan_change_nothing() {
    let fixture = Fixture::new("refused");
    let store = fixture.open();
    fixture.build(&store, "a", &graph(1, &[("one", &[])]));
    let refused = store.begin(&fixture.work("a"), &mut request()).unwrap();
    assert_eq!(refused.release().unwrap(), Collected::default());
    let mut only_plan = request();
    only_plan.action = Action::Plan;
    let attempt = store.begin(&fixture.work("a"), &mut only_plan).unwrap();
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
    for stray in ["debug/build/one/stray", "wasm32/debug/build/two/stray"] {
        fs::create_dir_all(target.join(stray).join("out")).unwrap();
    }
    assert_eq!(store.collect().unwrap().directories, 2);
    assert_eq!(fixture.units(), ["build", "one"]);
    assert!(
        target
            .join("debug/build/build/build/out/libbuild.so")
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
    assert_eq!(dispose(&fixture.target).batches, 0);
    store.collect().unwrap();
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
            .join(name)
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

    // Its incremental state is enough, and `both` is needed by a newer root.
    let first = enforce(&[&store], limit(all - 1), None, false, &no_space).unwrap();
    assert_eq!((first.roots, first.short), (0, 0));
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
    let spared = enforce(&[&store], limit(0), Some(&work), false, &no_space).unwrap();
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
fn discarded_packages_are_built_again() {
    let fixture = Fixture::new("discard");
    let store = fixture.open();
    let built = graph(1, &[("one", &[1]), ("low", &[])]);
    fixture.build(&store, "a", &built);
    let went = store.discard(|id| id.contains("/one#")).unwrap();
    assert_eq!(went.directories, 1);
    assert_eq!(fixture.units(), ["low"]);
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
        Store::open(&fixture.target),
        Err(Error::Refused(_))
    ));
    fs::remove_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&fixture.checkout, &root).unwrap();
    assert!(matches!(
        Store::open(&fixture.target),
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
    drop(store);
    fs::write(&records, vec![b'x'; 8192]).unwrap();
    let store = fixture.open();
    assert_eq!(store.collect().unwrap().directories, 1);
    assert_eq!(fixture.units(), [""; 0]);
}

/// The least the loader's test looks at: a header and one program header.
fn elf(program_header: u8, text: &str) -> Vec<u8> {
    let mut out = vec![0; 64 + 56];
    out[..6].copy_from_slice(b"\x7fELF\x02\x01");
    out[16] = 3;
    out[32] = 64;
    out[54] = 56;
    out[56] = 1;
    out[64] = program_header;
    out.extend(text.as_bytes());
    out
}

#[test]
fn pinned_libraries_survive_a_rewrite_in_place() {
    let dir = SCRATCH.dir("build-store", "pin").canonicalize().unwrap();
    let native = dir.join("target/debug/build/x/1/out");
    fs::create_dir_all(native.join("glibc-hwcaps/v3")).unwrap();
    fs::create_dir_all(native.join("sources")).unwrap();
    fs::write(dir.join("target/CACHEDIR.TAG"), "").unwrap();
    let (library, program) = (elf(1, "first"), elf(3, "program"));
    for (path, bytes) in [
        ("libx.so.1.2", &library),
        ("plugin", &library),
        ("glibc-hwcaps/v3/libx.so.1", &library),
        ("sources/liby.so", &library),
        ("app", &program),
        ("libx.a", &b"!<arch>".to_vec()),
        ("../elsewhere.so", &library),
    ] {
        fs::write(native.join(path), bytes).unwrap();
    }
    for (link, text) in [
        ("libx.so", "libx.so.1"),
        ("libx.so.1", "libx.so.1.2"),
        ("libz.so", "../elsewhere.so"),
        ("broken.so", "nowhere"),
    ] {
        std::os::unix::fs::symlink(text, native.join(link)).unwrap();
    }
    let search = format!("/usr/lib:{}:/opt/lib", native.to_str().unwrap());
    let pins = dir.join("pins");
    let value = pin_libraries(OsStr::new(&search), &pins).unwrap().unwrap();
    let copy = pins.join("1");
    assert_eq!(
        value.to_str().unwrap(),
        format!("/usr/lib:{}:/opt/lib", copy.to_str().unwrap())
    );
    // A build script opens the file it has and writes over it.
    let file = fs::File::options()
        .write(true)
        .open(native.join("libx.so.1.2"))
        .unwrap();
    std::os::unix::fs::FileExt::write_all_at(&file, b"other", 120).unwrap();
    assert_eq!(fs::read(copy.join("libx.so")).unwrap(), library);
    assert_eq!(
        fs::read_link(copy.join("libx.so")).unwrap(),
        Path::new("libx.so.1")
    );
    assert!(
        fs::symlink_metadata(copy.join("libz.so"))
            .unwrap()
            .is_file()
    );
    let mut names: Vec<_> = files::list(&copy)
        .unwrap()
        .iter()
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "glibc-hwcaps",
            "libx.so",
            "libx.so.1",
            "libx.so.1.2",
            "libz.so",
            "plugin"
        ]
    );
    assert_eq!(
        fs::read(copy.join("glibc-hwcaps/v3/libx.so.1")).unwrap(),
        library
    );
    // Nothing of cargo's, nothing to do.
    let none = pin_libraries(OsStr::new("/usr/lib:relative"), &pins).unwrap();
    assert!(none.is_none());
}
