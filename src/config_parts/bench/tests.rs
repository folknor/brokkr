#![allow(clippy::unwrap_used, clippy::panic)]
use super::domain::integer_domain;
use super::params::ParamOrigin;
use super::*;
use std::collections::HashMap;
use std::path::Path;

/// A scratch tree for one test, populated with `(relative path, contents)`.
fn tree(test_name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = crate::test_scratch::SCRATCH.dir("config_bench", test_name);
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn benches_of(
    console: &crate::output::ConsoleSession,
    dir: &Path,
) -> Result<BTreeMap<String, Bench>, String> {
    super::super::load(console, dir)
        .map(|(_, cfg, _)| cfg.benches)
        .map_err(|e| e.to_string())
}

/// A one-file project config with `body` after the project line.
fn single(
    console: &crate::output::ConsoleSession,
    test_name: &str,
    body: &str,
) -> Result<BTreeMap<String, Bench>, String> {
    let dir = tree(
        test_name,
        &[("brokkr.toml", &format!("project = \"p\"\n{body}"))],
    );
    benches_of(console, &dir)
}

fn err_of(console: &crate::output::ConsoleSession, test_name: &str, body: &str) -> String {
    match single(console, test_name, body) {
        Ok(_) => panic!("{test_name}: the config should be refused"),
        Err(e) => e,
    }
}

#[test]
fn iteration_defaults_and_invalid_counts() {
    let console = &crate::output::ConsoleSession::new();
    for (value, expected) in [
        ("", 3),
        ("iterations = 1", 1),
        ("iterations = 4294967295", u32::MAX),
    ] {
        let benches = single(
            console,
            &format!("iterations_{expected}"),
            &format!("[bench.c]\nscript = \"x = 1\"\n{value}\n"),
        )
        .unwrap();
        assert_eq!(benches["c"].iterations, expected);
    }
    for (index, value) in ["0", "-1", "4294967296", "1.5", "true", "\"1\""]
        .iter()
        .enumerate()
    {
        let error = err_of(
            console,
            &format!("iterations_bad_{index}"),
            &format!("[bench.c]\nscript = \"x = 1\"\niterations = {value}\n"),
        );
        assert!(error.contains("[bench.c]"), "{error}");
    }
    assert!(
        single(
            console,
            "iterations_not_a_set_setting",
            "[bench_params.s]\niterations = 1\n"
        )
        .is_err()
    );
}

#[test]
fn a_deadline_is_seconds_above_zero() {
    let console = &crate::output::ConsoleSession::new();
    for (index, (value, expected)) in [
        ("", None),
        ("deadline = 2", Some(std::time::Duration::from_secs(2))),
        (
            "deadline = 0.25",
            Some(std::time::Duration::from_millis(250)),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let benches = single(
            console,
            &format!("deadline_{index}"),
            &format!("[bench.c]\nscript = \"x = 1\"\n{value}\n"),
        )
        .unwrap();
        assert_eq!(benches["c"].deadline, expected, "{value}");
    }
    for (index, value) in ["0", "-1", "0.0", "nan", "inf", "\"5\"", "true"]
        .iter()
        .enumerate()
    {
        let error = err_of(
            console,
            &format!("deadline_bad_{index}"),
            &format!("[bench.c]\nscript = \"x = 1\"\ndeadline = {value}\n"),
        );
        assert!(error.contains("[bench.c]: deadline"), "{value}: {error}");
    }
}

#[test]
fn an_inline_script_and_its_build_settings_load() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "inline",
        "[bench.cat]\nscript = \"function bench() end\"\ntarget = \"pbfhogg\"\n\
         profile = \"release\"\nfeatures = [\"zlib-ng\"]\n",
    )
    .unwrap();
    let cat = &benches["cat"];
    assert!(matches!(
        &cat.script,
        BenchScript::Inline { source, declared_in, .. }
            if source == "function bench() end" && declared_in.ends_with("brokkr.toml")
    ));
    assert_eq!(cat.recipe.target.as_deref(), Some("pbfhogg"));
    assert_eq!(cat.recipe.profile, Some(RustProfile::Release));
    assert_eq!(cat.recipe.features, ["zlib-ng"]);
    assert!(cat.before.is_empty());
    assert!(
        cat.recipe.default_features,
        "default features unless the table says otherwise"
    );
}

#[test]
fn audit_names_combined_profiling_entries_in_effective_recipes() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "combined_features",
        r#"[bench.cat]
script = "x = 1"
hotpath_features = ["trace,metrics"]
alloc_features = ["heap"]
[[bench.cat.before]]
commit = "abc"
alloc_features = ["heap,"]
"#,
    )
    .unwrap();
    assert_eq!(benches["cat"].recipe.hotpath_features, ["trace,metrics"]);
    let findings = super::profiling_feature_findings(&benches);
    assert_eq!(findings.len(), 3);
    assert!(findings[0].contains("bench.cat: hotpath_features"));
    assert!(findings[1].contains("before[0]"));
    assert!(findings[2].contains(r#"before[0] ("abc"): alloc_features entry "heap,""#));
}

#[test]
fn hotpath_features_are_the_packages_own_and_apart_from_features() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "hotpath_features",
        "[bench.cat]\nscript = \"x = 1\"\nhotpath_features = [\"hotpath\"]\n",
    )
    .unwrap();
    assert_eq!(benches["cat"].recipe.hotpath_features, ["hotpath"]);
    assert!(
        single(
            console,
            "hotpath_absent",
            "[bench.cat]\nscript = \"x = 1\"\n"
        )
        .unwrap()["cat"]
            .recipe
            .hotpath_features
            .is_empty()
    );
    for (name, list) in [
        ("hotpath_dep", "[\"dep/hotpath\"]"),
        ("hotpath_optional", "[\"dep:hotpath\"]"),
        ("hotpath_blank", "[\" \"]"),
    ] {
        let err = err_of(
            console,
            name,
            &format!("[bench.cat]\nscript = \"x = 1\"\nhotpath_features = {list}\n"),
        );
        assert!(err.contains("own feature names"), "{name}: {err}");
    }
    let err = err_of(
        console,
        "hotpath_both",
        "[bench.cat]\nscript = \"x = 1\"\nfeatures = [\"hotpath\"]\n\
         hotpath_features = [\"hotpath\"]\n",
    );
    assert!(err.contains("both features and hotpath_features"), "{err}");
}

#[test]
fn rustflags_take_literal_tokens_and_scalar_from_splices() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "rustflags",
        "[bench.cat]\nscript = \"x = 1\"\n\
         params.layout = { from = \"data.layouts\" }\n\
         rustflags = [\"--cfg\", \"ab\", { from_param = \"layout\" }]\n",
    )
    .unwrap();
    assert_eq!(
        benches["cat"].rustflags,
        Some(vec![
            FlagPart::Literal("--cfg".into()),
            FlagPart::Literal("ab".into()),
            FlagPart::Splice("layout".into()),
        ])
    );
    let plain = single(console, "no_rustflags", "[bench.cat]\nscript = \"x = 1\"\n").unwrap();
    assert_eq!(plain["cat"].rustflags, None);
    let empty = single(
        console,
        "empty_rustflags",
        "[bench.cat]\nscript = \"x = 1\"\nrustflags = []\n",
    )
    .unwrap();
    assert_eq!(empty["cat"].rustflags, Some(Vec::new()));
    for (name, extra, want) in [
        ("blank", "rustflags = [\"\"]", "is empty"),
        (
            "unknown",
            "rustflags = [{ from_param = \"x\" }]",
            "not a param",
        ),
        (
            "extra_key",
            "rustflags = [{ from_param = \"x\", y = 1 }]",
            "exactly",
        ),
        ("number", "rustflags = [1]", "token string"),
        (
            "free",
            "params.x = { free = true }\nrustflags = [{ from_param = \"x\" }]",
            "scalar `from`",
        ),
        (
            "many",
            "params.x = { from = \"data.l\", many = true }\n\
             rustflags = [{ from_param = \"x\" }]",
            "scalar `from`",
        ),
    ] {
        let err = err_of(
            console,
            name,
            &format!("[bench.cat]\nscript = \"x = 1\"\n{extra}\n"),
        );
        assert!(err.contains(want), "{name}: {err}");
    }
}

#[test]
fn alloc_features_are_held_to_the_same_rules() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "alloc_features",
        "[bench.cat]\nscript = \"x = 1\"\nalloc_features = [\"hotpath-alloc\"]\n",
    )
    .unwrap();
    assert_eq!(benches["cat"].recipe.alloc_features, ["hotpath-alloc"]);
    assert!(benches["cat"].recipe.hotpath_features.is_empty());
    let err = err_of(
        console,
        "alloc_dep",
        "[bench.cat]\nscript = \"x = 1\"\nalloc_features = [\"dep/hotpath-alloc\"]\n",
    );
    assert!(err.contains("alloc_features entry"), "{err}");
    let err = err_of(
        console,
        "alloc_both",
        "[bench.cat]\nscript = \"x = 1\"\nfeatures = [\"a\"]\nalloc_features = [\"a\"]\n",
    );
    assert!(err.contains("both features and alloc_features"), "{err}");
}

#[test]
fn a_before_entry_overrides_the_keys_it_sets_over_the_table() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "before",
        "[bench.cat]\nscript = \"x = 1\"\ntarget = \"harness\"\nprofile = \"release\"\n\
         features = [\"bench-harness\"]\nhotpath_features = [\"hotpath\"]\n\
         [[bench.cat.before]]\ncommit = \"b585548\"\ntarget = \"hotpath\"\nfeatures = []\n",
    )
    .unwrap();
    let cat = &benches["cat"];
    assert_eq!(cat.before.len(), 1);
    let old = &cat.before[0];
    assert_eq!(old.commit, "b585548");
    assert_eq!(old.recipe.target.as_deref(), Some("hotpath"));
    assert!(
        old.recipe.features.is_empty(),
        "features = [] clears the table's"
    );
    assert_eq!(old.recipe.profile, Some(RustProfile::Release));
    assert_eq!(old.recipe.hotpath_features, ["hotpath"]);
    assert!(old.recipe.default_features);
    assert_eq!(cat.recipe.target.as_deref(), Some("harness"));
    for (name, entry, want) in [
        (
            "before_blank",
            "commit = \" \"\ntarget = \"t\"",
            "commit is blank",
        ),
        ("before_nothing", "commit = \"abc\"", "sets none of"),
        (
            "before_unknown",
            "commit = \"abc\"\nrustflags = []",
            "unknown field",
        ),
        (
            "before_blank_target",
            "commit = \"abc\"\ntarget = \"\"",
            "target is blank",
        ),
        (
            "before_overlap",
            "commit = \"abc\"\nhotpath_features = [\"f\"]",
            "both features and hotpath_features",
        ),
    ] {
        let err = err_of(
            console,
            name,
            &format!(
                "[bench.cat]\nscript = \"x = 1\"\nfeatures = [\"f\"]\n\
                 [[bench.cat.before]]\n{entry}\n"
            ),
        );
        assert!(err.contains(want), "{name}: {err}");
    }
    let err = err_of(
        console,
        "before_twice",
        "[bench.cat]\nscript = \"x = 1\"\n[[bench.cat.before]]\ncommit = \"a\"\n\
         target = \"t\"\n[[bench.cat.before]]\ncommit = \"a\"\ntarget = \"u\"\n",
    );
    assert!(err.contains("twice"), "{err}");
}

#[test]
fn the_layer_that_sets_before_replaces_it_whole() {
    let console = &crate::output::ConsoleSession::new();
    let dir = tree(
        "before_layers",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"a.toml\"]\n[[bench.cat.before]]\n\
                 commit = \"new\"\ntarget = \"n\"\n",
            ),
            (
                "a.toml",
                "[bench.cat]\nscript = \"x = 1\"\n[[bench.cat.before]]\ncommit = \"old\"\n\
                 target = \"o\"\n",
            ),
        ],
    );
    let cat = &benches_of(console, &dir).unwrap()["cat"];
    let commits: Vec<&str> = cat.before.iter().map(|b| b.commit.as_str()).collect();
    assert_eq!(commits, ["new"]);
}

#[test]
fn a_script_file_resolves_beside_the_file_that_set_it() {
    let console = &crate::output::ConsoleSession::new();
    let dir = tree(
        "script_file_base",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"benches/benches.toml\"]\n",
            ),
            (
                "benches/benches.toml",
                "[bench.cat]\nscript_file = \"cat.lua\"\n",
            ),
            ("benches/cat.lua", "function bench() end\n"),
        ],
    );
    let benches = benches_of(console, &dir).unwrap();
    let BenchScript::File { path, declared_in } = &benches["cat"].script else {
        panic!("expected a script file");
    };
    let base = std::fs::canonicalize(dir.join("benches")).unwrap();
    assert_eq!(path, &base.join("cat.lua"));
    assert_eq!(declared_in, &base.join("benches.toml"));
}

#[test]
fn a_script_file_through_dot_dot_records_as_the_file_it_names() {
    let console = &crate::output::ConsoleSession::new();
    let dir = tree(
        "script_file_dotdot",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"brokkr.d/benches.toml\"]\n",
            ),
            (
                "brokkr.d/benches.toml",
                "[bench.cat]\nscript_file = \"../benches/./cat.lua\"\n",
            ),
            ("benches/cat.lua", "function bench() end\n"),
        ],
    );
    let benches = benches_of(console, &dir).unwrap();
    let BenchScript::File { path, .. } = &benches["cat"].script else {
        panic!("expected a script file");
    };
    let root = std::fs::canonicalize(&dir).unwrap();
    assert_eq!(path, &root.join("benches/cat.lua"));
}

/// `bench_lib` resolves beside the file that set it, reaches every
/// bench, and is claimed only as a string: a `[bench_lib]` table stays
/// the hostname section it always was.
#[test]
fn bench_lib_resolves_beside_its_file_and_a_table_stays_a_host() {
    let console = &crate::output::ConsoleSession::new();
    let dir = tree(
        "bench_lib_base",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"benches/benches.toml\"]\n",
            ),
            (
                "benches/benches.toml",
                "bench_lib = \"lib\"\n[bench.cat]\nscript = \"function bench() end\"\n\
                 [bench.dog]\nscript = \"function bench() end\"\n",
            ),
        ],
    );
    let benches = benches_of(console, &dir).unwrap();
    let base = std::fs::canonicalize(dir.join("benches")).unwrap();
    for bench in benches.values() {
        assert_eq!(bench.library.as_deref(), Some(base.join("lib").as_path()));
    }
    let host = tree(
        "bench_lib_host",
        &[(
            "brokkr.toml",
            "project = \"p\"\n[bench_lib]\nfeatures = [\"x\"]\n\
             [bench.cat]\nscript = \"function bench() end\"\n",
        )],
    );
    assert_eq!(benches_of(console, &host).unwrap()["cat"].library, None);
    for (name, value, needle) in [
        ("bench_lib_number", "1", "must be a string"),
        ("bench_lib_blank", "\" \"", "blank"),
    ] {
        let bad = tree(
            name,
            &[(
                "brokkr.toml",
                &format!(
                    "project = \"p\"\nbench_lib = {value}\n\
                     [bench.cat]\nscript = \"function bench() end\"\n"
                ),
            )],
        );
        let err = benches_of(console, &bad).unwrap_err();
        assert!(err.contains(needle), "{name}: {err}");
    }
}

#[test]
fn bench_scripts_and_its_exemptions_resolve_beside_their_files() {
    let console = &crate::output::ConsoleSession::new();
    let registry_of = |dir: &Path| {
        super::super::load(console, dir)
            .map(|(_, cfg, _)| cfg.bench_registry)
            .map_err(|e| e.to_string())
    };
    let dir = tree(
        "bench_scripts_base",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"brokkr.d/benches.toml\"]\nbench_lib = \"benches/lib\"\n",
            ),
            (
                "brokkr.d/benches.toml",
                "bench_scripts = \"../benches\"\nbench_scripts_exempt = [\"../benches/scratch\", \"../benches/scratch/..\"]\n",
            ),
            ("benches/scratch/x.lua", ""),
            ("benches/lib/m.lua", ""),
        ],
    );
    let root = std::fs::canonicalize(&dir).unwrap();
    let registry = registry_of(&dir).unwrap().unwrap();
    assert_eq!(registry.dir, root.join("benches"));
    assert_eq!(
        registry.exempt,
        [root.join("benches/scratch"), root.join("benches")],
        "a trailing .. is resolved, so it contains the walk's canonical paths"
    );
    assert_eq!(registry.library, Some(root.join("benches/lib")));
    let host = tree(
        "bench_scripts_host",
        &[(
            "brokkr.toml",
            "project = \"p\"\n[bench_scripts]\nfeatures = [\"x\"]\n",
        )],
    );
    assert_eq!(registry_of(&host).unwrap(), None);
    for (name, body, needle) in [
        (
            "bench_scripts_number",
            "bench_scripts = 1",
            "must be a string",
        ),
        ("bench_scripts_blank", "bench_scripts = \" \"", "blank"),
        (
            "bench_scripts_exempt_alone",
            "bench_scripts_exempt = [\"x\"]",
            "without bench_scripts",
        ),
        (
            "bench_scripts_exempt_shape",
            "bench_scripts = \"b\"\nbench_scripts_exempt = \"x\"",
            "list of strings",
        ),
    ] {
        let bad = tree(
            name,
            &[("brokkr.toml", &format!("project = \"p\"\n{body}\n"))],
        );
        let err = registry_of(&bad).unwrap_err();
        assert!(err.contains(needle), "{name}: {err}");
    }
}

#[test]
fn script_and_script_file_are_one_setting_across_layers() {
    let console = &crate::output::ConsoleSession::new();
    // The including file swaps the included inline script for a file;
    // the included target still applies.
    let dir = tree(
        "script_slot",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"a.toml\"]\n[bench.cat]\nscript_file = \"cat.lua\"\n",
            ),
            (
                "a.toml",
                "[bench.cat]\nscript = \"function bench() end\"\ntarget = \"t\"\n",
            ),
        ],
    );
    let cat = &benches_of(console, &dir).unwrap()["cat"];
    assert!(matches!(cat.script, BenchScript::File { .. }));
    assert_eq!(cat.recipe.target.as_deref(), Some("t"));

    // One file giving both is refused, whatever the layers beneath hold.
    let both = tree(
        "script_slot_both",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"a.toml\"]\n[bench.cat]\nscript = \"x = 1\"\nscript_file = \"cat.lua\"\n",
            ),
            ("a.toml", "[bench.cat]\nscript = \"function bench() end\"\n"),
        ],
    );
    let err = benches_of(console, &both).unwrap_err();
    assert!(err.contains("both script and script_file"), "{err}");
}

#[test]
fn a_bench_needs_exactly_one_nonblank_script_and_known_fields() {
    let console = &crate::output::ConsoleSession::new();
    assert!(err_of(console, "no_script", "[bench.cat]\ntarget = \"t\"\n").contains("needs script"));
    assert!(err_of(console, "blank_script", "[bench.cat]\nscript = \"  \"\n").contains("blank"));
    assert!(
        err_of(
            console,
            "unknown_field",
            "[bench.cat]\nscript = \"x = 1\"\nexpect = 1\n"
        )
        .contains("expect")
    );
    assert!(
        err_of(
            console,
            "blank_target",
            "[bench.cat]\nscript = \"x = 1\"\ntarget = \"\"\n"
        )
        .contains("target")
    );
    assert!(
        err_of(
            console,
            "bad_profile",
            "[bench.cat]\nscript = \"x = 1\"\nprofile = \"debug\"\n"
        )
        .contains("debug")
    );
    assert!(
        err_of(console, "bad_name", "[bench.\"a b\"]\nscript = \"x = 1\"\n").contains("bench name")
    );
    assert!(err_of(console, "not_table", "bench = 1\n").contains("table"));
}

#[test]
fn sets_compose_into_a_bench_and_the_bench_overrides_whole() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "uses",
        "[bench_params.data]\ndataset = { from = \"datasets\", default = \"denmark\" }\n\
         variant = { from = \"datasets.{dataset}.pbf\", help = \"set\" }\n\
         [bench.cat]\nscript = \"x = 1\"\nuses = [\"data\"]\n\
         params.variant = { from = \"datasets.{dataset}.pbf\", default = \"indexed\" }\n\
         params.jobs = { free = true, help = \"threads\" }\n",
    )
    .unwrap();
    let params = &benches["cat"].params;
    assert_eq!(
        params.keys().collect::<Vec<_>>(),
        ["dataset", "jobs", "variant"]
    );
    assert_eq!(params["dataset"].origin, ParamOrigin::Set("data".into()));
    // Replaced whole: the set's help does not survive the bench's own.
    assert_eq!(params["variant"].origin, ParamOrigin::Bench);
    assert_eq!(params["variant"].help, None);
    assert_eq!(params["variant"].default.as_deref(), Some("indexed"));
    let refs: Vec<&str> = params["variant"].from().unwrap().references().collect();
    assert_eq!(refs, ["dataset"]);
}

#[test]
fn uses_must_name_distinct_sets_that_do_not_overlap() {
    let console = &crate::output::ConsoleSession::new();
    let sets = "[bench_params.a]\nx = { free = true }\n[bench_params.b]\nx = { free = true }\n";
    let err = err_of(
        console,
        "uses_unknown",
        &format!("{sets}[bench.c]\nscript = \"x = 1\"\nuses = [\"z\"]\n"),
    );
    assert!(
        err.contains("not a [bench_params] set") && err.contains("a, b"),
        "{err}"
    );
    let err = err_of(
        console,
        "uses_twice",
        &format!("{sets}[bench.c]\nscript = \"x = 1\"\nuses = [\"a\", \"a\"]\n"),
    );
    assert!(err.contains("twice"), "{err}");
    let err = err_of(
        console,
        "uses_overlap",
        &format!("{sets}[bench.c]\nscript = \"x = 1\"\nuses = [\"a\", \"b\"]\n"),
    );
    assert!(err.contains("both used sets"), "{err}");
    // The bench declaring the param itself settles the overlap.
    single(console,
        "uses_overlap_settled",
        &format!(
            "{sets}[bench.c]\nscript = \"x = 1\"\nuses = [\"a\", \"b\"]\nparams.x = {{ free = true }}\n"
        ),
    )
    .unwrap();
    // A set no bench uses is not an error: a shared include may carry
    // sets for several projects.
    single(console, "unused_set", sets).unwrap();
}

#[test]
fn from_references_are_judged_on_the_effective_params() {
    let console = &crate::output::ConsoleSession::new();
    // A set referencing a param it does not declare is fine once the
    // bench supplies it.
    single(
        console,
        "ref_supplied",
        "[bench_params.v]\nvariant = { from = \"datasets.{dataset}.pbf\" }\n\
         [bench.c]\nscript = \"x = 1\"\nuses = [\"v\"]\nparams.dataset = { from = \"datasets\" }\n",
    )
    .unwrap();
    let err = err_of(
        console,
        "ref_unknown",
        "[bench.c]\nscript = \"x = 1\"\nparams.variant = { from = \"datasets.{dataset}.pbf\" }\n",
    );
    assert!(err.contains("not a param of this bench"), "{err}");
    let err = err_of(
        console,
        "ref_cycle",
        "[bench.c]\nscript = \"x = 1\"\nparams.a = { from = \"x.{b}\" }\nparams.b = { from = \"y.{a}\" }\n",
    );
    assert!(
        err.contains("cycle") && err.contains("a -> b -> a"),
        "{err}"
    );
    let err = err_of(
        console,
        "ref_many",
        "[bench.c]\nscript = \"x = 1\"\nparams.osc = { from = \"o\", many = true }\n\
         params.v = { from = \"x.{osc}\" }\n",
    );
    assert!(err.contains("collection"), "{err}");
    let err = err_of(
        console,
        "ref_mixed",
        "[bench.c]\nscript = \"x = 1\"\nparams.v = { from = \"x.a{b}\" }\n",
    );
    assert!(err.contains("whole segment"), "{err}");
    let err = err_of(
        console,
        "ref_empty",
        "[bench.c]\nscript = \"x = 1\"\nparams.v = { from = \"x..y\" }\n",
    );
    assert!(err.contains("empty segment"), "{err}");
}

#[test]
fn param_names_are_flags_and_help_is_brokkrs() {
    let console = &crate::output::ConsoleSession::new();
    let err = err_of(
        console,
        "param_help",
        "[bench.c]\nscript = \"x = 1\"\nparams.help = {}\n",
    );
    assert!(err.contains("reserved"), "{err}");
    let err = err_of(
        console,
        "param_upper",
        "[bench.c]\nscript = \"x = 1\"\nparams.Jobs = {}\n",
    );
    assert!(err.contains("--flag"), "{err}");
    let err = err_of(
        console,
        "param_field",
        "[bench.c]\nscript = \"x = 1\"\nparams.j = { flag = \"x\" }\n",
    );
    assert!(err.contains("flag"), "{err}");
    let err = err_of(
        console,
        "param_required_default",
        "[bench.c]\nscript = \"x = 1\"\nparams.j = { free = true, required = true, default = \"1\" }\n",
    );
    assert!(err.contains("required and default"), "{err}");
    // Judged on the declaration, so in a set no bench uses too.
    let err = err_of(
        console,
        "set_required_default",
        "[bench_params.s]\nj = { free = true, required = true, default = \"1\" }\n",
    );
    assert!(err.contains("required and default"), "{err}");
    let benches = single(
        console,
        "param_required",
        "[bench.c]\nscript = \"x = 1\"\nparams.j = { free = true, required = true }\n\
         params.k = { free = true }\n",
    )
    .unwrap();
    assert!(benches["c"].params["j"].required);
    assert!(!benches["c"].params["k"].required, "absent means optional");
    single(
        console,
        "param_kebab",
        "[bench.c]\nscript = \"x = 1\"\nparams.osc-range = { free = true, many = true }\n",
    )
    .unwrap();
}

/// Every param declares exactly one domain; `choices` lists values the
/// command line can give, and a default is one of them.
#[test]
fn every_param_declares_one_domain() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "domains",
        "[bench.c]\nscript = \"x = 1\"\nparams.cache = { choices = [\"cold\", \"warm\"] }\n\
         params.row = { validated = true }\nparams.label = { free = true }\n\
         params.dataset = { from = \"datasets\" }\n",
    )
    .unwrap();
    let params = &benches["c"].params;
    assert_eq!(
        params["cache"].domain,
        Domain::Choices(vec!["cold".into(), "warm".into()])
    );
    assert_eq!(params["row"].domain, Domain::Validated);
    assert_eq!(params["label"].domain, Domain::Free);
    assert!(params["dataset"].from().is_some());
    for (name, decl, needle) in [
        ("domain_none", "{}", "declares no domain"),
        ("domain_help_only", "{ help = \"h\" }", "declares no domain"),
        (
            "domain_two",
            "{ free = true, choices = [\"a\"] }",
            "choices and free, which exclude each other",
        ),
        (
            "domain_from_choices",
            "{ from = \"datasets\", choices = [\"a\"] }",
            "from and choices",
        ),
        ("choices_empty", "{ choices = [] }", "choices is empty"),
        ("choices_blank", "{ choices = [\" \"] }", "blank value"),
        (
            "choices_twice",
            "{ choices = [\"a\", \"a\"] }",
            "lists \"a\" twice",
        ),
        ("choices_comma", "{ choices = [\"a,b\"] }", "holds a ','"),
        (
            "choices_default",
            "{ choices = [\"a\", \"b\"], default = \"a,c\" }",
            "holds \"c\", which is not among its choices",
        ),
        (
            "choices_default_twice",
            "{ choices = [\"a\"], default = \"a,a\" }",
            "gives \"a\" twice",
        ),
        (
            "choices_unsplit_default",
            "{ choices = [\"a,b\"], split = false, default = \"a\" }",
            "holds \"a\", which is not among its choices",
        ),
        (
            "choices_many_range",
            "{ choices = [\"a..b\"], many = true, default = \"a..b\" }",
            "a collection reads as a range",
        ),
    ] {
        let err = err_of(
            console,
            name,
            &format!("[bench.c]\nscript = \"x = 1\"\nparams.p = {decl}\n"),
        );
        assert!(err.contains(needle), "{name}: {err}");
    }
    // Under `split = false` a choice may hold a `,`.
    let benches = single(
        console,
        "choices_unsplit",
        "[bench.c]\nscript = \"x = 1\"\nparams.p = { choices = [\"a,b\"], split = false, \
         default = \"a,b\" }\n",
    )
    .unwrap();
    assert!(!benches["c"].params["p"].split);
    // `false` is no declaration.
    let err = err_of(
        console,
        "domain_false",
        "[bench.c]\nscript = \"x = 1\"\nparams.p = { free = false }\n",
    );
    assert!(err.contains("declares no domain"), "{err}");
}

#[test]
fn typed_domains_parse_their_bounds_and_judge_their_defaults() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "typed",
        "[bench.c]\nscript = \"x = 1\"\n\
         params.jobs = { integer = \"u32\", min = 1, default = \"1,2,4\" }\n\
         params.seq = { integer = \"u64\" }\n\
         params.scale = { number = true, min = 0, max = 1.5 }\n\
         params.box = { bbox = true, default = \"9.5,54.5,10,55\" }\n",
    )
    .unwrap();
    let params = &benches["c"].params;
    let Domain::Integer(jobs) = &params["jobs"].domain else {
        panic!("{:?}", params["jobs"].domain)
    };
    assert_eq!(
        (jobs.min, jobs.max, jobs.signed),
        (1, i128::from(u32::MAX), false)
    );
    assert!(params["jobs"].split);
    assert!(!params["box"].split, "a bbox takes each occurrence whole");
    let seq = &params["seq"].domain;
    assert!(seq.admit("18446744073709551615").is_ok());
    assert!(
        seq.admit("18446744073709551616")
            .unwrap_err()
            .contains("outside")
    );
    for spelling in ["+1", "01", "-1", " 1", "", "1.0"] {
        assert!(seq.admit(spelling).is_err(), "{spelling:?}");
    }
    let signed = integer_domain("x", "i8", None, None)
        .map(Domain::Integer)
        .unwrap();
    assert!(signed.admit("-128").is_ok());
    assert!(signed.admit("-0").is_err());
    assert!(signed.admit("-129").is_err());
    let scale = &params["scale"].domain;
    assert!(scale.admit("1.5").is_ok());
    assert!(scale.admit("1e0").is_ok());
    for bad in ["1.6", "-0.1", "inf", "NaN", "x"] {
        assert!(scale.admit(bad).is_err(), "{bad:?}");
    }
    let bbox = &params["box"].domain;
    for bad in ["1,2,3", "200,0,201,1", "10,0,9,1", "0,0,nan,1"] {
        assert!(bbox.admit(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn typed_declarations_are_refused_at_load() {
    let console = &crate::output::ConsoleSession::new();
    for (name, decl, needle) in [
        ("int_width", "{ integer = \"u128\" }", "is not a width"),
        (
            "int_min_neg",
            "{ integer = \"u8\", min = -1 }",
            "not an integer within u8",
        ),
        (
            "int_max_wide",
            "{ integer = \"u8\", max = 256 }",
            "not an integer within u8",
        ),
        (
            "int_order",
            "{ integer = \"u8\", min = 5, max = 4 }",
            "above max",
        ),
        (
            "int_float_bound",
            "{ integer = \"u8\", max = 1.5 }",
            "not an integer",
        ),
        (
            "int_default",
            "{ integer = \"u8\", default = \"1,300\" }",
            "holds \"300\"",
        ),
        (
            "int_default_twice",
            "{ integer = \"u8\", default = \"1,1\" }",
            "twice",
        ),
        (
            "num_bound",
            "{ number = true, max = 9007199254740993 }",
            "exactly",
        ),
        (
            "num_order",
            "{ number = true, min = 2, max = 1 }",
            "above max",
        ),
        ("bounds_free", "{ free = true, min = 1 }", "neither"),
        ("bbox_split", "{ bbox = true, split = true }", "never split"),
        (
            "bbox_default",
            "{ bbox = true, default = \"1,2,3\" }",
            "is not a bbox",
        ),
        (
            "typed_two",
            "{ bbox = true, number = true }",
            "exclude each other",
        ),
    ] {
        let err = err_of(
            console,
            name,
            &format!("[bench.c]\nscript = \"x = 1\"\nparams.p = {decl}\n"),
        );
        assert!(err.contains(needle), "{name}: {err}");
    }
}

#[test]
fn annotations_load_and_an_invalid_one_refuses() {
    let console = &crate::output::ConsoleSession::new();
    let benches = single(
        console,
        "annotations",
        "[bench.cat]\nscript = \"x = 1\"\ndescription = \"d\"\nversion = 2\n\
         date = 2026-11-08\nchangelog = [{ note = \"n\" }]\nparams.changelog = { free = true }\n",
    )
    .unwrap();
    let notes = &benches["cat"].annotations;
    assert_eq!(notes.version.value(), Some(&2));
    assert_eq!(notes.changelog.value().map(Vec::len), Some(1));
    assert!(benches["cat"].params.contains_key("changelog"));
    let err = err_of(
        console,
        "annotations_quoted_date",
        "[bench.cat]\nscript = \"x = 1\"\ndate = \"2026-11-08\"\n",
    );
    assert!(
        err.contains("[bench.cat]") && err.contains("local date"),
        "{err}"
    );
}

/// A layer setting a bench's changelog replaces the one beneath whole,
/// empty or not, and is recorded as the value's origin; a `[[check]]`
/// style join is left to every other array of tables.
#[test]
fn a_changelog_is_replaced_whole_across_layers() {
    let console = &crate::output::ConsoleSession::new();
    let log = |body: &str| -> (Vec<String>, Option<PathBuf>) {
        let dir = tree(
            &format!("changelog_layers_{}", body.len()),
            &[
                (
                    "brokkr.toml",
                    &format!("project = \"p\"\ninclude = [\"a.toml\"]\n[bench.cat]\n{body}"),
                ),
                (
                    "a.toml",
                    "include = [\"b.toml\"]\n[bench.cat]\n\
                     changelog = [{ note = \"a2\" }, { note = \"a1\" }]\n",
                ),
                (
                    "b.toml",
                    "[bench.cat]\nscript = \"x = 1\"\nchangelog = [{ note = \"b\" }]\n",
                ),
            ],
        );
        let (_, cfg, _, sources) = super::super::load_with_sources(console, &dir).unwrap();
        let notes: Vec<String> = cfg.benches["cat"]
            .annotations
            .changelog
            .value()
            .map(|l| l.iter().map(|e| e.note.clone()).collect())
            .unwrap_or_default();
        let origin = sources
            .value_origin(&["bench", "cat", "changelog"])
            .map(|o| o.file.to_path_buf());
        (notes, origin)
    };
    let (notes, origin) = log("changelog = [{ note = \"top\" }]\n");
    assert_eq!(notes, ["top"]);
    assert!(origin.unwrap().ends_with("brokkr.toml"));
    let (notes, origin) = log("");
    assert_eq!(notes, ["a2", "a1"]);
    assert!(origin.unwrap().ends_with("a.toml"));
    let (notes, _) = log("changelog = []\n");
    assert!(notes.is_empty());
}

#[test]
fn data_is_an_uninterpreted_table() {
    let console = &crate::output::ConsoleSession::new();
    // Including a `datasets` table holding `sha256`, which in a host
    // section is the retired digest key.
    single(
        console,
        "data_opaque",
        "[data.datasets.x]\nsha256 = \"project data\"\n[data.workloads.w]\nanything = [1, 2]\n",
    )
    .unwrap();
    assert!(err_of(console, "data_scalar", "data = 1\n").contains("data must be a table"));
}

#[test]
fn hosts_named_like_the_bench_sections_use_the_host_namespace() {
    let console = &crate::output::ConsoleSession::new();
    let dir = tree(
        "host_namespace",
        &[(
            "brokkr.toml",
            "project = \"p\"\n[host.data]\nport = 1\n[host.bench]\nport = 2\n",
        )],
    );
    let (_, cfg, _) = super::super::load(console, &dir).unwrap();
    let hosts: HashMap<&str, Option<u16>> = cfg
        .hosts
        .iter()
        .map(|(name, host)| (name.as_str(), host.port))
        .collect();
    assert_eq!(hosts["data"], Some(1));
    assert_eq!(hosts["bench"], Some(2));
    assert!(cfg.benches.is_empty());
}
