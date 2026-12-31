#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::output::ConsoleSession;

/// A project with `body` after its project line, its bench `b`, its sources
/// and the view on host `box`.
struct Fixture {
    dir: PathBuf,
    bench: Bench,
    sources: ConfigSources,
    view: View,
}

fn fixture(console: &ConsoleSession, test_name: &str, body: &str) -> Fixture {
    let dir = crate::test_scratch::SCRATCH.dir("bench_params", test_name);
    std::fs::write(dir.join("brokkr.toml"), format!("project = \"p\"\n{body}")).unwrap();
    let (_, config, _, sources) = crate::config::load_with_sources(console, &dir).unwrap();
    let view = view::build(sources.composed(), "box", &dir);
    Fixture {
        bench: config.benches["b"].clone(),
        dir,
        sources,
        view,
    }
}

fn tokens(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// The one arm `words` bind to.
fn one(f: &Fixture, words: &[&str]) -> Bound {
    let given = parse(&f.bench, &tokens(words)).unwrap();
    let mut arms = bind(&f.bench, &given, &f.view).unwrap();
    assert_eq!(arms.len(), 1, "{words:?} fans out");
    arms.remove(0)
}

/// Every arm `words` bind to, each as its params' keys.
fn arms(f: &Fixture, words: &[&str]) -> Vec<BTreeMap<String, Vec<String>>> {
    let given = parse(&f.bench, &tokens(words)).unwrap();
    bind(&f.bench, &given, &f.view)
        .unwrap()
        .iter()
        .map(|arm| {
            arm.document()
                .into_iter()
                .map(|(name, p)| (name, p.values.into_iter().map(|v| v.key).collect()))
                .collect()
        })
        .collect()
}

/// Why `words` are refused.
fn refusal(f: &Fixture, words: &[&str]) -> String {
    let given = parse(&f.bench, &tokens(words)).unwrap();
    bind(&f.bench, &given, &f.view).unwrap_err().to_string()
}

const DATASETS: &str = r#"
[bench.b]
script = "function bench() end"
params.dataset = { from = "datasets", default = "denmark" }
params.snapshot = { from = "datasets.{dataset}.snapshot", default = "base" }
params.variant = { from = "datasets.{dataset}.snapshot.{snapshot}.pbf", default = "indexed" }
params.osc = { from = "datasets.{dataset}.osc", many = true }
params.jobs = { free = true, help = "threads" }

[box.datasets.denmark.pbf.indexed]
file = "dk.pbf"
seq = 4704

[box.datasets.denmark.pbf.raw]
file = "dk-raw.pbf"

[box.datasets.denmark.osc.4705]
file = "dk.osc"

[box.datasets.denmark.snapshot.s1.pbf.raw]
file = "s1.pbf"

[box.datasets.sweden.pbf.raw]
file = "se.pbf"
"#;

#[test]
fn tokens_are_name_value_pairs_and_help_only_where_a_name_stands() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "parse", DATASETS);
    let given = parse(&f.bench, &tokens(&["--jobs", "--help", "--variant=raw"])).unwrap();
    assert!(!given.help, "--help taken as --jobs's value is data");
    assert_eq!(given.values["jobs"], ["--help"]);
    assert_eq!(given.values["variant"], ["raw"]);
    assert!(
        parse(&f.bench, &tokens(&["--jobs", "4", "-h"]))
            .unwrap()
            .help
    );

    let err = |words: &[&str]| parse(&f.bench, &tokens(words)).unwrap_err().to_string();
    assert!(
        err(&["--jbos", "4"]).contains("no param --jbos"),
        "{}",
        err(&["--jbos", "4"])
    );
    assert!(err(&["--jobs"]).contains("needs a value"));
    // A blank value is refused when it binds, beside the other refusals.
    let blank = refusal(&f, &["--jobs", " ", "--dataset", "norway"]);
    assert!(
        blank.contains("is blank") && blank.contains("norway"),
        "{blank}"
    );
    let repeated = parse(&f.bench, &tokens(&["--jobs", "1", "--jobs=2,3"])).unwrap();
    assert_eq!(
        repeated.values["jobs"],
        ["1", "2,3"],
        "occurrences in order"
    );
    assert!(err(&["4"]).contains("not a param"));
    assert!(err(&["--"]).contains("not a param"));
}

#[test]
fn a_held_file_must_still_match_its_configured_name_at_digest_time() {
    use std::os::unix::fs::symlink;

    let console = &ConsoleSession::new();
    let _serial = crate::test_scratch::process_global_lock();
    let f = fixture(console, "held_name", DATASETS);
    let mut bound = one(&f, &[]);
    let input = f.dir.join("data/dk.pbf");
    std::fs::create_dir_all(f.dir.join("data")).unwrap();
    std::fs::write(f.dir.join("a"), b"original").unwrap();
    std::fs::write(f.dir.join("b"), b"other").unwrap();
    symlink("../a", &input).unwrap();
    let held = crate::reservations::hold_reads(console, &bound.inputs(), &f.dir).unwrap();
    symlink("../b", f.dir.join("data/new")).unwrap();
    std::fs::rename(f.dir.join("data/new"), &input).unwrap();
    let error = digest_arms(
        console,
        [&mut bound],
        Depth::Every(Some(&held)),
        &f.dir,
        &f.sources,
    )
    .unwrap_err();
    assert!(error.to_string().contains("changed while it was hashed"));
    let state = crate::clean::layout::ProjectState::new(&f.dir);
    assert!(!state.hash_cache_file().exists());
}

#[test]
fn params_bind_in_dependency_order_into_the_document() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "bind", DATASETS);
    let mut bound = one(&f, &["--osc", "4705"]);
    bound.digest(console, &f.dir, &f.sources).unwrap_err();
    std::fs::create_dir_all(f.dir.join("data")).unwrap();
    std::fs::write(f.dir.join("data/dk.pbf"), b"pbf").unwrap();
    std::fs::write(f.dir.join("data/dk.osc"), b"osc").unwrap();
    bound.digest(console, &f.dir, &f.sources).unwrap();
    let doc = bound.document();
    assert_eq!(
        doc.keys().collect::<Vec<_>>(),
        ["dataset", "osc", "snapshot", "variant"],
        "jobs has no value and no default: unbound, absent"
    );
    assert_eq!(doc["dataset"].from.as_deref(), Some("datasets"));
    assert_eq!(doc["dataset"].values[0].key, "denmark");
    assert_eq!(
        doc["dataset"].values[0].digest, None,
        "a container pairs on its key"
    );
    assert_eq!(
        doc["variant"].from.as_deref(),
        Some("datasets.denmark.snapshot.base.pbf")
    );
    let digest = doc["variant"].values[0].digest.clone().unwrap();
    assert_eq!(
        digest,
        crate::preflight::compute_file_digest(&f.dir.join("data/dk.pbf"))
            .unwrap()
            .to_string()
    );
    assert!(doc["osc"].many && doc["osc"].values.len() == 1);
    assert_eq!(
        bound.inputs(),
        [f.dir.join("data/dk.osc"), f.dir.join("data/dk.pbf")]
    );

    let args = bound.args();
    let names: Vec<&str> = args.params.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["dataset", "osc", "snapshot", "variant"]);
    let (_, variant) = &args.params[3];
    let lua::Value::Table(fields) = variant else {
        panic!("{variant:?}")
    };
    let file = fields.iter().find(|(k, _)| k == "file").unwrap();
    assert!(
        matches!(&file.1, lua::Value::Handle(h) if h.index == 1),
        "handles numbered as inputs lists them: {fields:?}"
    );
    let (_, osc) = &args.params[1];
    assert!(matches!(osc, lua::Value::List(items) if items.len() == 1));
    assert_eq!(args.keys[3].1, lua::Value::Text("indexed".into()));
}

#[test]
fn the_dynamic_refusals_name_the_valid_keys() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "refusals", DATASETS);
    let refused = |words: &[&str]| refusal(&f, words);
    // A key this host's view lacks says so, naming the bench, the key and
    // the host.
    let err = refused(&["--variant", "locations"]);
    assert_eq!(
        err,
        "usage: bench b: --variant locations selects \"locations\", but host box has no such key \
         under datasets.denmark.snapshot.base.pbf (keys: indexed, raw)"
    );
    // A default that is not under its table, judged only when used; no
    // advice, since the host's keys are named.
    let err = refused(&["--dataset", "sweden"]);
    assert_eq!(
        err,
        "config: bench b: --variant's default \"indexed\" selects \"indexed\", but host box has \
         no such key under datasets.sweden.snapshot.base.pbf (keys: raw)"
    );
    one(&f, &["--dataset", "sweden", "--variant", "raw"]);
    let err = refused(&["--dataset", "norway"]);
    assert_eq!(
        err,
        "usage: bench b: --dataset norway selects \"norway\", but host box has no such key under \
         datasets (keys: denmark, sweden)"
    );
    // A missing table on the way is the first one missing.
    let err = refused(&["--dataset", "sweden", "--variant", "raw", "--osc", "1"]);
    assert_eq!(
        err,
        "usage: bench b: --osc 1 selects under datasets.sweden.osc, but the config view for host \
         box has no key \"osc\" under datasets.sweden (keys: pbf, snapshot)"
    );
    // A host with no section says so.
    let bare = view::build(f.sources.composed(), "elsewhere", &f.dir);
    let given = parse(&f.bench, &tokens(&[])).unwrap();
    let err = bind(&f.bench, &given, &bare).unwrap_err().to_string();
    assert_eq!(
        err,
        "config: bench b: --dataset's default \"denmark\" selects \"denmark\", but host \
         elsewhere has no such key under datasets (host elsewhere has no section in the config)"
    );
    assert!(
        !err.contains("--variant") && !err.contains("--snapshot"),
        "dependents of a refused parent are not judged: {err}"
    );
    // A plain param's `all` stays the string, and its `..` too.
    let bound = one(&f, &["--jobs", "all"]);
    assert_eq!(bound.document()["jobs"].values[0].key, "all");
    let bound = one(&f, &["--jobs", "1..4"]);
    assert_eq!(bound.document()["jobs"].values[0].key, "1..4");
}

const REQUIRED: &str = r#"
[bench.b]
script = "function bench() end"
params.scale = { from = "data.workloads", default = "bench" }
params.workload = { from = "data.workloads.{scale}", required = true }
params.field = { from = "data.workloads.{scale}.{workload}", default = "nope" }
params.mode = { free = true, required = true }
params.tags = { from = "data.tags", many = true, required = true }

[data.workloads.bench.a]
file = "a.lua"
[data.workloads.bench.b]
file = "b.lua"
[data.workloads.hotpath.a]
file = "ha.lua"
[data.workloads.empty]

[data.tags]
"#;

#[test]
fn a_required_param_absent_is_one_refusal_whatever_its_arms() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "required", REQUIRED);
    let bind_err = |words: &[&str]| {
        let given = parse(&f.bench, &tokens(words)).unwrap();
        bind(&f.bench, &given, &f.view).unwrap_err()
    };

    // Every absent required param named, each once; the dependent `field`,
    // whose default is no key, is not judged under the absent `workload`.
    let DevError::Preflight(lines) = bind_err(&[]) else {
        panic!("several absences are a preflight list");
    };
    // In dependency order: `field` pulls `scale` and `workload` first.
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(
        lines[0],
        "bench b: --workload is required: give it on the command line\n  valid under \
         data.workloads.bench: a, b"
    );
    assert_eq!(
        lines[1], "bench b: --mode is required: give it on the command line",
        "a plain param has no keys to list"
    );
    assert_eq!(
        lines[2],
        "bench b: --tags is required: give it on the command line\n  no keys under data.tags",
        "data is the project's, not the host's"
    );

    // One absence under several paths is still one refusal, a usage error,
    // its paths detail in arm order; an empty one says so.
    let err = bind_err(&[
        "--mode",
        "m",
        "--tags",
        "all",
        "--scale",
        "hotpath,bench,empty",
    ]);
    let DevError::Usage(message) = &err else {
        panic!("one absence is a usage error: {err:?}");
    };
    assert_eq!(
        message,
        "bench b: --workload is required: give it on the command line\n  valid under \
         data.workloads.hotpath: a\n  valid under data.workloads.bench: a, b\n  no keys \
         under data.workloads.empty"
    );

    // A refused parent adds no detail and does not hide the absence.
    let DevError::Preflight(lines) = bind_err(&["--mode", "m", "--tags", "all", "--scale", "x"])
    else {
        panic!("a refused parent and an absence are two refusals");
    };
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("--scale x selects \"x\""), "{lines:?}");
    assert_eq!(
        lines[1],
        "bench b: --workload is required: give it on the command line"
    );

    // Given blank is the blank refusal, not an absence.
    let err = refusal(
        &f,
        &[
            "--mode",
            "m",
            "--tags",
            "all",
            "--workload",
            " ",
            "--field",
            "file",
        ],
    );
    assert!(
        err.contains("is blank") && !err.contains("required"),
        "{err}"
    );

    // Given, it binds; a required collection may bind empty.
    let bound = one(
        &f,
        &[
            "--mode",
            "m",
            "--tags",
            "all",
            "--workload",
            "a",
            "--field",
            "file",
        ],
    );
    let doc = bound.document();
    assert_eq!(doc["workload"].values[0].key, "a");
    assert!(
        doc["tags"].values.is_empty(),
        "an empty collection is given"
    );
}

#[test]
fn help_names_a_required_absence_once() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "required_help", REQUIRED);
    // Help never fails over it: a dependent's keys are unknown, the absence
    // said once.
    let help = parse(&f.bench, &tokens(&["--help"])).unwrap();
    let paths = values_for(&f.bench, &help, &f.view, "field").unwrap();
    let [Err(why)] = paths.as_slice() else {
        panic!("field's keys need --workload");
    };
    assert_eq!(why.matches("--workload is required").count(), 1, "{why}");
    let paths = values_for(&f.bench, &help, &f.view, "workload").unwrap();
    assert_eq!(paths[0].as_ref().unwrap().keys, ["a", "b"]);
    // Said once under several arms too.
    let help = parse(
        &f.bench,
        &tokens(&["--scale", "hotpath,bench,empty", "--help"]),
    )
    .unwrap();
    let paths = values_for(&f.bench, &help, &f.view, "field").unwrap();
    let [Err(why)] = paths.as_slice() else {
        panic!("field's keys need --workload");
    };
    assert_eq!(why.matches("--workload is required").count(), 1, "{why}");
    assert!(
        why.contains("valid under data.workloads.hotpath: a"),
        "{why}"
    );
}

const COLLECTIONS: &str = r#"
[bench.b]
script = "function bench() end"
params.dataset = { from = "datasets", default = "denmark" }
params.osc = { from = "datasets.{dataset}.osc", many = true }
params.words = { free = true, many = true }

[box.datasets.denmark.pbf.raw]
file = "dk.pbf"

[box.datasets.denmark.osc.10]
file = "10.osc"
[box.datasets.denmark.osc.4705]
file = "a.osc"
[box.datasets.denmark.osc.4706]
file = "b.osc"
[box.datasets.denmark.osc.4707]
file = "c.osc"

[box.datasets.sweden.pbf.raw]
file = "se.pbf"
"#;

#[test]
fn a_collection_binds_lists_ranges_repeats_and_all_in_order() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "collections", COLLECTIONS);
    let osc = |words: &[&str]| arms(&f, words).remove(0)["osc"].clone();
    assert_eq!(
        osc(&["--osc", "4707,4705..4706"]),
        ["4707", "4705", "4706"],
        "command-line order, a range ascending in place"
    );
    assert_eq!(osc(&["--osc", "4706", "--osc", "4705"]), ["4706", "4705"]);
    assert_eq!(
        osc(&["--osc", "all"]),
        ["10", "4705", "4706", "4707"],
        "numeric order when every key is a canonical decimal"
    );
    assert_eq!(osc(&["--osc", "4706..4706"]), ["4706"]);
    let bound = one(&f, &["--osc", "4705,4707"]);
    assert_eq!(bound.inputs().len(), 2, "every value is an input");
    let lua::Value::List(entries) = &bound.args().params[1].1 else {
        panic!("a collection is a list")
    };
    assert_eq!(entries.len(), 2);

    let refused = |words: &[&str]| refusal(&f, words);
    let err = refused(&["--osc", "4705,4705..4706"]);
    assert!(err.contains("\"4705\" twice"), "{err}");
    let err = refused(&["--osc", "4705..4710"]);
    assert!(err.contains("lacking 4708, 4709, 4710"), "{err}");
    let err = refused(&["--osc", "0..18446744073709551615"]);
    assert!(err.contains("and 18446744073709551607 more"), "{err}");
    assert!(refused(&["--osc", "04705..4706"]).contains("leading zero"));
    assert!(refused(&["--osc", "+1..2"]).contains("leading zero"));
    assert!(refused(&["--osc", "4706..4705"]).contains("backwards"));
    assert!(refused(&["--osc", "1..18446744073709551616"]).contains("at most"));
    assert!(refused(&["--osc", "all,4705"]).contains("beside"));
    assert!(refused(&["--osc", "all", "--osc", "4705"]).contains("beside"));
    assert!(refused(&["--osc", "4705,"]).contains("blank item"));
    let err = refused(&["--osc", "4705,4799"]);
    assert!(
        err.contains("\"4799\", but host box has no such key under datasets.denmark.osc"),
        "{err}"
    );
    // A plain collection takes lists and repeats; it has no keys, so `all`
    // is a string and a range is refused.
    assert_eq!(
        arms(&f, &["--words", "x,all", "--words", "y"]).remove(0)["words"],
        ["x", "all", "y"]
    );
    assert!(refused(&["--words", "1..3"]).contains("plain collection"));
    assert!(refused(&["--words", "x,x"]).contains("twice"));
}

#[test]
fn fanned_params_make_one_arm_per_value_resolved_per_parent() {
    let console = &ConsoleSession::new();
    let f = fixture(console, "fanout", DATASETS);
    let arms_of = |words: &[&str]| {
        arms(&f, words)
            .into_iter()
            .map(|arm| {
                ["dataset", "variant", "jobs"]
                    .iter()
                    .filter_map(|p| arm.get(*p).map(|keys| keys.join(",")))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        arms_of(&["--dataset", "all", "--variant", "all"]),
        ["denmark indexed", "denmark raw", "sweden raw"],
        "parents outer, each dataset's own variants"
    );
    assert_eq!(
        arms_of(&["--variant", "raw", "--jobs", "4,1", "--jobs", "2"]),
        ["denmark raw 4", "denmark raw 1", "denmark raw 2"],
        "a plain param fans out on commas and repeats"
    );
    let given = parse(
        &f.bench,
        &tokens(&["--dataset", "denmark,sweden", "--variant", "raw"]),
    )
    .unwrap();
    let bound = bind(&f.bench, &given, &f.view).unwrap();
    assert_eq!(
        arm_labels(&bound),
        ["dataset=denmark", "dataset=sweden"],
        "labels name only what varies"
    );
    assert_eq!(arm_labels(&bound[..1]), [""]);

    // A default missing under one parent refuses the whole invocation.
    let err = refusal(&f, &["--dataset", "denmark,sweden"]);
    assert!(
        err.contains("default \"indexed\"") && err.contains("datasets.sweden"),
        "{err}"
    );
    let err = refusal(&f, &["--dataset", "sweden,denmark", "--variant", "indexed"]);
    assert!(err.contains("datasets.sweden"), "{err}");
    assert!(refusal(&f, &["--jobs", "1,1"]).contains("twice"));
    // Independent refusals are all named.
    let err = refusal(&f, &["--dataset", "norway", "--jobs", "1,,2"]);
    assert!(
        err.contains("preflight failed") && err.contains("norway") && err.contains("blank item"),
        "{err}"
    );
}

/// The product passes any memory, so this returns only because binding stops
/// at the limit, and what was refused before it is still named.
#[test]
fn a_fan_out_past_the_arm_limit_is_refused_before_it_is_laid_out() {
    let console = &ConsoleSession::new();
    let names = ["p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let mut body = "[bench.b]\nscript = \"function bench() end\"\n".to_owned();
    for name in names {
        body.push_str(&format!("params.{name} = {{ free = true }}\n"));
    }
    let f = fixture(console, "armlimit", &body);
    let values = (0..100)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let limited = |most: usize, words: &[&str]| {
        let mut given = parse(&f.bench, &tokens(words)).unwrap();
        given.limit_arms(most, "the reason".to_owned());
        bind(&f.bench, &given, &f.view)
    };
    let flags: Vec<String> = names.iter().map(|n| format!("--{n}={values}")).collect();
    let words: Vec<&str> = flags.iter().map(String::as_str).collect();
    let err = limited(1000, &words).unwrap_err().to_string();
    assert!(
        err.contains("more than 1000 arms at --p1: the reason"),
        "{err}"
    );
    let err = limited(3, &["--p0", "1,1", "--p1", "1,2,3,4"])
        .unwrap_err()
        .to_string();
    assert!(err.contains("twice") && err.contains("3 arms"), "{err}");

    let words = ["--p0", "1,2", "--p1", "1,2,3"];
    assert_eq!(limited(6, &words).unwrap().len(), 6);
    assert!(limited(5, &words).is_err());
}

#[test]
fn a_fan_out_over_no_keys_is_refused_and_defaults_may_fan_out() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.group = { from = "data.groups" }
params.item = { from = "data.groups.{group}.items" }
params.n = { free = true, default = "1,2" }
params.coll = { from = "data.groups.{group}.items", many = true }

[data.groups.a.items.x]
v = 1
[data.groups.b.items]
"#;
    let f = fixture(console, "emptyfan", body);
    let err = refusal(&f, &["--group", "all", "--item", "all"]);
    assert!(
        err.contains("selects no key") && err.contains("data.groups.b.items"),
        "{err}"
    );
    assert_eq!(
        arms(&f, &["--group", "a", "--item", "all"]).len(),
        2,
        "n=1,2"
    );
    // A collection over no keys is a value: one empty list per arm.
    let bound = arms(&f, &["--group", "b", "--coll", "all"]);
    assert_eq!(bound.len(), 2);
    assert!(bound[0]["coll"].is_empty());
}

#[test]
fn every_entry_is_judged_against_its_own_pin_and_every_refusal_named() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.w = { from = "data.w" }
params.c = { from = "data.w", many = true }

[data.w.x]
file = "f.bin"
[data.w.y]
file = "f.bin"
xxhash = "00000000000000000000000000000000"
[data.w.z]
file = "missing.bin"
[data.w.q]
file = "gone.bin"
"#;
    let f = fixture(console, "sharedpin", body);
    std::fs::write(f.dir.join("f.bin"), b"f").unwrap();
    let given = parse(&f.bench, &tokens(&["--w", "x,y"])).unwrap();
    let mut bound = bind(&f.bench, &given, &f.view).unwrap();
    assert_eq!(union_inputs(&bound), [f.dir.join("f.bin")]);
    let err = digest_arms(console, &mut bound, Depth::Every(None), &f.dir, &f.sources)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--w y") && err.contains("data.w.y.xxhash") && !err.contains("--w x"),
        "{err}"
    );
    let given = parse(&f.bench, &tokens(&["--w", "x"])).unwrap();
    let mut bound = bind(&f.bench, &given, &f.view).unwrap();
    digest_arms(console, &mut bound, Depth::Every(None), &f.dir, &f.sources).unwrap();
    // Within one arm too, a refused file does not hide the next.
    let given = parse(&f.bench, &tokens(&["--c", "z,q"])).unwrap();
    let mut bound = bind(&f.bench, &given, &f.view).unwrap();
    let err = digest_arms(console, &mut bound, Depth::Every(None), &f.dir, &f.sources)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("missing.bin") && err.contains("gone.bin"),
        "{err}"
    );
}

#[test]
fn a_dotted_key_is_refused_only_where_it_is_substituted() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.group = { free = true }
params.case = { from = "data.{group}" }
params.leaf = { from = "data.cases" }

[data.cases."v1.2"]
count = 10
"#;
    let f = fixture(console, "dotted", body);
    let bound = one(&f, &["--leaf", "v1.2"]);
    assert_eq!(bound.document()["leaf"].values[0].key, "v1.2");
    let given = parse(&f.bench, &tokens(&["--group", "a.b", "--case", "x"])).unwrap();
    let err = bind(&f.bench, &given, &f.view).unwrap_err().to_string();
    assert!(err.contains("holds a '.'"), "{err}");
    // Unused, the dotted value restricts nothing.
    let given = parse(&f.bench, &tokens(&["--group", "a.b"])).unwrap();
    bind(&f.bench, &given, &f.view).unwrap();
    let given = parse(&f.bench, &tokens(&["--case", "x"])).unwrap();
    let err = bind(&f.bench, &given, &f.view).unwrap_err().to_string();
    assert!(err.contains("needs --group"), "{err}");
}

#[test]
fn a_drifted_pin_is_refused_naming_where_it_was_set() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.w = { from = "data.workloads", default = "small" }

[data.workloads.small]
file = "w.lua"
xxhash = "00000000000000000000000000000000"
"#;
    let f = fixture(console, "pin", body);
    std::fs::write(f.dir.join("w.lua"), b"return 1").unwrap();
    let mut bound = one(&f, &[]);
    let err = bound
        .digest(console, &f.dir, &f.sources)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("hash mismatch")
            && err.contains("data.workloads.small.xxhash")
            && err.contains("brokkr.toml"),
        "{err}"
    );
}

#[test]
fn a_directory_can_be_bound_with_both_tree_codecs() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.dataset = { from = "datasets", many = true }

[box.datasets.legacy]
path = "tree"
xxh128 = "a9f65c3ec88ec2ee2a0c0985a9c55fb1"

[box.datasets.v1]
path = "tree"
tree_digest = "v1"
xxh128 = "6a7bfd08ada54d9bfe96cf9b44ce993a"
"#;
    let f = fixture(console, "tree_codecs", body);
    let tree = f.dir.join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("input"), b"contents").unwrap();
    let mut bound = one(&f, &["--dataset", "legacy,v1"]);
    digest_arms(
        console,
        std::slice::from_mut(&mut bound),
        Depth::PinsOnly,
        &f.dir,
        &f.sources,
    )
    .unwrap();
    let values = &bound.document()["dataset"].values;
    assert_eq!(
        values[0].digest.as_deref(),
        Some("a9f65c3ec88ec2ee2a0c0985a9c55fb1")
    );
    assert_eq!(
        values[1].digest.as_deref(),
        Some("6a7bfd08ada54d9bfe96cf9b44ce993a")
    );
    bound.digest(console, &f.dir, &f.sources).unwrap();
}

/// `a` depends on `b`, which depends on `c`: alphabetical binding would
/// meet each before its parent.
#[test]
fn a_reversed_chain_binds_parents_first() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.a = { from = "data.{b}", default = "x" }
params.b = { from = "data.{c}", default = "m" }
params.c = { from = "data", default = "k" }

[data.k.m]
v = 1
[data.m.x]
v = 2
"#;
    let f = fixture(console, "chain2", body);
    let bound = one(&f, &[]);
    let doc = bound.document();
    assert_eq!(doc["c"].from.as_deref(), Some("data"));
    assert_eq!(doc["b"].from.as_deref(), Some("data.k"));
    assert_eq!(doc["a"].from.as_deref(), Some("data.m"));
}

#[test]
fn nested_entries_bad_pins_and_special_files_are_judged() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.inner = { from = "data.inputs.outer", default = "child" }
params.bad = { from = "data.pins", default = "p" }

[data.inputs.outer]
file = "outer.bin"

[data.inputs.outer.child]
file = "child.bin"

[data.pins.p]
file = "p.bin"
xxhash = 123

[data.pins.q]
file = "q.bin"
"#;
    let f = fixture(console, "nested", body);
    let given = parse(&f.bench, &[]).unwrap();
    let err = bind(&f.bench, &given, &f.view).unwrap_err().to_string();
    assert!(
        err.contains("not a digest") && err.contains("data.pins.p.xxhash"),
        "{err}"
    );
    let bound = one(&f, &["--bad", "q"]);
    assert_eq!(
        bound.inputs(),
        [f.dir.join("q.bin"), f.dir.join("child.bin")]
    );

    let body = r#"
[bench.b]
script = "function bench() end"
params.dataset = { from = "datasets", default = "null" }

[box.datasets.null]
path = "/dev/null"
"#;
    let f = fixture(console, "special", body);
    let mut bound = one(&f, &[]);
    let err = bound
        .digest(console, &f.dir, &f.sources)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a regular file or a directory"), "{err}");
}

#[test]
fn help_lists_keys_under_the_parents_given_or_default() {
    let console = &ConsoleSession::new();
    let body = r#"
[bench.b]
script = "function bench() end"
params.parent = { from = "data" }
params.variant = { from = "data.{parent}.variants" }

[data.a.variants]
first = 1
second = 2
[data.b]
"#;
    let mixed = fixture(console, "mixed_help", body);
    for parents in ["a,b", "b,a"] {
        let given = parse(&mixed.bench, &tokens(&["--parent", parents])).unwrap();
        let paths = values_for(&mixed.bench, &given, &mixed.view, "variant").unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().flatten().any(|listing| {
            listing.path == "data.a.variants" && listing.keys == ["first", "second"]
        }));
        assert!(paths.iter().any(|item| {
            item.as_ref()
                .is_err_and(|why| why.contains("data.b.variants"))
        }));
    }
    let f = fixture(console, "help", DATASETS);
    let keys = |words: &[&str], name: &str| {
        let given = parse(&f.bench, &tokens(words)).unwrap();
        values_for(&f.bench, &given, &f.view, name)
    };
    let listed = |words: &[&str], name: &str| {
        keys(words, name)
            .unwrap()
            .into_iter()
            .map(Result::unwrap)
            .map(|l| format!("{}: {}", l.path, l.keys.join(",")))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(&[], "variant"),
        ["datasets.denmark.snapshot.base.pbf: indexed,raw"]
    );
    assert_eq!(
        listed(&["--snapshot", "s1"], "variant"),
        ["datasets.denmark.snapshot.s1.pbf: raw"]
    );
    assert_eq!(
        listed(&[], "snapshot"),
        ["datasets.denmark.snapshot: base,s1"]
    );
    assert!(keys(&[], "jobs").is_none());
    // A fanned parent lists each path it leads to.
    assert_eq!(
        listed(&["--dataset", "all"], "variant"),
        [
            "datasets.denmark.snapshot.base.pbf: indexed,raw",
            "datasets.sweden.snapshot.base.pbf: raw"
        ]
    );
    let err = keys(&["--dataset", "norway"], "variant")
        .unwrap()
        .remove(0)
        .unwrap_err();
    assert!(err.contains("norway"), "{err}");
}

/// An empty table under this host's datasets names the host, and offers no
/// flag to fix what the host's config does not hold (brokkr#162).
#[test]
fn an_empty_host_table_names_the_host() {
    let console = &ConsoleSession::new();
    let f = fixture(
        console,
        "host-empty",
        r#"
[bench.b]
script = "function bench() end"
params.dataset = { from = "datasets", default = "dk" }
params.osc = { from = "datasets.{dataset}.osc", default_only = true }
params.seq = { from = "datasets.{dataset}.osc" }

[box.datasets.dk.pbf.raw]
file = "dk.pbf"
[box.datasets.dk.osc]
"#,
    );
    let err = refusal(&f, &[]);
    assert_eq!(
        err,
        "usage: bench b: --osc defaults to the only key of datasets.dk.osc, which holds 0 (none) \
         on host box"
    );
    let err = refusal(&f, &["--osc", "x", "--seq", "all"]);
    assert!(
        err.contains(
            "bench b: --seq all selects no key: host box has none under datasets.dk.osc, so \
             there is nothing to run"
        ),
        "{err}"
    );
}

/// `default_only` binds the one key its table holds in each arm, recorded
/// as any bound key; a table with none or several is refused naming its
/// keys, and the command line still chooses (brokkr#144).
#[test]
fn default_only_binds_the_sole_key_or_refuses() {
    let console = &ConsoleSession::new();
    let f = fixture(
        console,
        "default-only",
        r#"
[bench.b]
script = "function bench() end"
params.dataset = { from = "data.sets", default = "dk" }
params.osc = { from = "data.sets.{dataset}", default_only = true }

[data.sets.dk.4705]
[data.sets.se.1]
[data.sets.se.2]
[data.sets.no]
"#,
    );
    assert_eq!(arms(&f, &[]).remove(0)["osc"], ["4705"]);
    let err = refusal(&f, &["--dataset", "se"]);
    assert!(
        err.contains("--osc defaults to the only key of data.sets.se, which holds 2 (1, 2)"),
        "{err}"
    );
    let err = refusal(&f, &["--dataset", "no"]);
    assert!(err.contains("which holds 0 (none)"), "{err}");
    assert_eq!(
        arms(&f, &["--dataset", "se", "--osc", "2"]).remove(0)["osc"],
        ["2"]
    );
    // Fanned over parents, each arm is judged on its own.
    let err = refusal(&f, &["--dataset", "dk,se"]);
    assert!(
        err.contains("data.sets.se") && !err.contains("data.sets.dk"),
        "{err}"
    );

    let dir = crate::test_scratch::SCRATCH.dir("bench_params", "default-only-load");
    for (decl, needle) in [
        ("{ free = true, default_only = true }", "has no from"),
        (
            "{ from = \"data.sets\", many = true, default_only = true }",
            "binds a collection",
        ),
        (
            "{ from = \"data.sets\", default = \"dk\", default_only = true }",
            "default_only and default exclude each other",
        ),
        (
            "{ from = \"data.sets\", required = true, default_only = true }",
            "default_only and required exclude each other",
        ),
    ] {
        std::fs::write(
            dir.join("brokkr.toml"),
            format!(
                "project = \"p\"\n[bench.b]\nscript = \"function bench() end\"\nparams.x = {decl}\n"
            ),
        )
        .unwrap();
        let err = crate::config::load_with_sources(console, &dir)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains(needle), "{decl}: {err}");
    }
}

/// `split = false` takes each occurrence, and the default, whole: a value
/// may hold a `,`, repeats still fan out or fill a collection, and `all` and
/// ranges keep their meaning (brokkr#141).
#[test]
fn an_unsplit_param_takes_each_value_whole() {
    let console = &ConsoleSession::new();
    let f = fixture(
        console,
        "unsplit",
        r#"
[bench.b]
script = "function bench() end"
params.expr = { free = true, split = false, default = "w/highway=primary,secondary" }
params.exprs = { free = true, many = true, split = false }
params.mode = { choices = ["a,b", "c"], split = false, default = "a,b" }
params.key = { from = "data.keys", split = false, default = "x,y" }
params.nums = { from = "data.nums", many = true, split = false }
params.sub = { from = "data.keys.{key}", split = false }

[data.nums.1]
[data.nums.2]
[data.nums.4]

[data.keys."x,y"]
v = 1
[data.keys.z]
v = 2
"#,
    );
    let arm = arms(&f, &[]).remove(0);
    assert_eq!(arm["expr"], ["w/highway=primary,secondary"]);
    assert_eq!(arm["mode"], ["a,b"]);
    assert_eq!(arm["key"], ["x,y"], "a key holding a comma is reachable");
    assert_eq!(
        arms(&f, &["--exprs", "n/a=1,2", "--exprs", "w/b"]).remove(0)["exprs"],
        ["n/a=1,2", "w/b"],
        "a collection fills from repeats"
    );
    let fanned: Vec<Vec<String>> = arms(&f, &["--expr", "a,b", "--expr", "c"])
        .into_iter()
        .map(|arm| arm["expr"].clone())
        .collect();
    assert_eq!(fanned, [["a,b"], ["c"]], "repeats fan out, commas kept");
    assert_eq!(arms(&f, &["--key", "all"]).len(), 2, "all still expands");
    assert_eq!(
        arms(&f, &["--nums", "1..2", "--nums", "4"]).remove(0)["nums"],
        ["1", "2", "4"],
        "a range still expands"
    );
    assert!(refusal(&f, &["--nums", "1..2", "--nums", "2"]).contains("twice"));
    assert!(refusal(&f, &["--nums", "1,2"]).contains("not a key"));
    assert_eq!(
        arms(&f, &["--sub", "v"]).remove(0)["sub"],
        ["v"],
        "a comma-bearing parent key resolves a dependent path"
    );
    let err = refusal(&f, &["--mode", "c,a,b"]);
    assert!(err.contains("--mode c,a,b"), "{err}");
    let err = refusal(&f, &["--expr", "x", "--expr", " "]);
    assert!(err.contains("--expr x --expr  "), "{err}");
}

/// A splice is replaced by the array its param selected, an empty one
/// adding nothing; an entry that is not an array of strings is refused
/// naming where it lies.
#[test]
fn rustflags_splice_the_selected_array() {
    let console = &ConsoleSession::new();
    let f = fixture(
        console,
        "rustflags_splice",
        r#"
[data.layouts]
none = []
f6 = ["-Cllvm-args=-align-all-functions=6", "-Cllvm-args=-align-loops=64"]
odd = "not a list"
mixed = ["-Cx", 1]
wide = [9007199254740993]

[bench.b]
script = "x = 1"
params.layout = { from = "data.layouts" }
rustflags = ["--cfg", "ab", { from_param = "layout" }]
"#,
    );
    let parts = f.bench.rustflags.clone();
    let flags = |words: &[&str]| one(&f, words).rustflags(parts.as_deref());
    assert_eq!(
        flags(&["--layout", "f6"]).unwrap().unwrap(),
        [
            "--cfg",
            "ab",
            "-Cllvm-args=-align-all-functions=6",
            "-Cllvm-args=-align-loops=64"
        ]
    );
    assert_eq!(
        flags(&["--layout", "none"]).unwrap().unwrap(),
        ["--cfg", "ab"]
    );
    let odd = flags(&["--layout", "odd"]).unwrap_err();
    assert!(odd.contains("data.layouts.odd is not an array"), "{odd}");
    for layout in ["mixed", "wide"] {
        let err = flags(&["--layout", layout]).unwrap_err();
        assert!(err.contains("not an array of strings"), "{layout}: {err}");
    }
    let unbound = flags(&[]).unwrap_err();
    assert!(unbound.contains("leaves unbound"), "{unbound}");
    assert_eq!(one(&f, &[]).rustflags(None).unwrap(), None);
}

#[test]
fn typed_params_are_judged_at_bind_and_delivered_as_given() {
    let console = &ConsoleSession::new();
    let f = fixture(
        console,
        "typed",
        r#"
[bench.b]
script = "function bench() end"
params.jobs = { integer = "u32", min = 1 }
params.box = { bbox = true }
params.ratio = { number = true, max = 1 }
"#,
    );
    let fanned: Vec<Vec<String>> = arms(&f, &["--jobs", "1,4"])
        .into_iter()
        .map(|arm| arm["jobs"].clone())
        .collect();
    assert_eq!(fanned, [["1"], ["4"]], "an integer list fans out");
    let given = parse(
        &f.bench,
        &tokens(&["--box", "9.5, 54.5,10,55", "--jobs", "4294967295"]),
    )
    .unwrap();
    let bound = bind(&f.bench, &given, &f.view).unwrap().remove(0);
    let args = bound.args();
    for (name, text) in [("box", "9.5, 54.5,10,55"), ("jobs", "4294967295")] {
        let (_, value) = args.params.iter().find(|(n, _)| n == name).unwrap();
        assert_eq!(
            *value,
            lua::Value::Text(text.into()),
            "{name} arrives as given"
        );
    }
    let err = refusal(&f, &["--jobs", "4294967296"]);
    assert!(
        err.contains("--jobs 4294967296 holds \"4294967296\", which is outside 1..4294967295"),
        "{err}"
    );
    assert!(refusal(&f, &["--jobs", "0"]).contains("outside"));
    assert!(refusal(&f, &["--jobs", "+2"]).contains("not a u32 integer"));
    assert!(refusal(&f, &["--box", "0,0,200,1"]).contains("longitude"));
    assert!(refusal(&f, &["--ratio", "1.5"]).contains("outside"));
}
