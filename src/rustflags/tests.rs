//! Flag composition, target resolution and effective rustflags tests.

#![allow(clippy::unwrap_used)]
use super::*;

#[test]
fn encoded_rustflags_wins_by_presence_and_keeps_an_empty_value() {
    let overrides = [
        ("CARGO_ENCODED_RUSTFLAGS", ""),
        ("RUSTFLAGS", "-D warnings"),
    ];
    let env = RustflagsEnv::from(EffectiveEnv::new(&overrides));
    assert_eq!(
        env.compose(&["-A unused".into()]).unwrap(),
        Some(("CARGO_ENCODED_RUSTFLAGS".into(), "-A unused".into()))
    );
    assert!(
        env.invocation_notes()
            .iter()
            .any(|line| line.contains("CARGO_ENCODED_RUSTFLAGS set but empty"))
    );
}

#[test]
fn the_target_source_is_decided_on_merged_flags() {
    let doc = |text: &str| (PathBuf::from("c"), text.parse::<toml::Table>().unwrap());
    let facts = linux_host();
    let host = Platform::Target(&facts);
    let none: [(&str, &str); 0] = [];
    let live = |files: &[(PathBuf, toml::Table)]| {
        resolve_target_flags(FlagKind::Rustc, files, host, EffectiveEnv::new(&none)).live()
            == Some(true)
    };

    // A string value counts, not only a non-empty array.
    assert!(live(&[doc(
        "[target.'cfg(all())']\nrustflags = \"-Dwarnings\"\n"
    )]));
    // A string and array conflict gives no proof the target source is live.
    assert!(!live(&[
        doc("[target.'cfg(all())']\nrustflags = \"\"\n"),
        doc("[target.'cfg(all())']\nrustflags = [\"-Dwarnings\"]\n"),
    ]));
    // A table brokkr cannot evaluate does not cancel one it can prove.
    assert!(live(&[doc(
        "[target.'cfg(all())']\nrustflags = [\"-Dwarnings\"]\n\
             [target.'cfg(target_has_atomic = \"128\")']\nrustflags = [\"-Cx\"]\n"
    )]));
    assert!(!live(&[doc("[build]\nrustflags = [\"-Cx\"]\n")]));
    // A merge conflict and an undecided table prove no live contribution.
    assert!(!live(&[
        doc("[build]\nrustflags = [\"-Ctarget-cpu=native\"]\n\
                 [target.'cfg(all())']\nrustflags = \"\"\n\
                 [target.'cfg(all(windows, target_has_atomic = \"128\"))']\nrustflags = [\"-Cx\"]\n"),
        doc("[target.'cfg(all())']\nrustflags = [\"-Dwarnings\"]\n"),
    ]));
    // The triple key counts like a matching cfg.
    assert!(live(&[doc(
        "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Cx\"]\n"
    )]));
}

/// `build.target` merges across the chain; a string/array mix is
/// unmodelled rather than the host.
#[test]
fn build_target_merges_across_the_chain() {
    let root: &dyn Fn() -> Result<String, crate::error::DevError> =
        &|| Ok("x86_64-unknown-linux-gnu".to_owned());
    let none = EffectiveEnv::new(&[]);
    let arrays = vec![
        (
            PathBuf::from("/a"),
            doc("[build]\ntarget = [\"x86_64-unknown-none\"]\n"),
        ),
        (
            PathBuf::from("/b"),
            doc("[build]\ntarget = [\"wasm32-unknown-unknown\"]\n"),
        ),
    ];
    assert_eq!(
        target_triples_for_sink(root, &arrays, none).unwrap(),
        Some(vec![
            "wasm32-unknown-unknown".into(),
            "x86_64-unknown-none".into()
        ])
    );
    let mixed = vec![
        (
            PathBuf::from("/a"),
            doc("[build]\ntarget = \"x86_64-unknown-none\"\n"),
        ),
        (
            PathBuf::from("/b"),
            doc("[build]\ntarget = [\"wasm32-unknown-unknown\"]\n"),
        ),
    ];
    assert_eq!(target_triples_for_sink(root, &mixed, none).unwrap(), None);
}

/// `host-tuple` is Cargo's own host, asked only when an entry names it;
/// a failed lookup fails the whole list with its own error.
#[test]
fn host_tuple_takes_cargos_host_or_reports_why_it_cannot() {
    let none = EffectiveEnv::new(&[]);
    let files = vec![(
        PathBuf::from("/a"),
        doc("[build]\ntarget = [\"host-tuple\", \"wasm32-unknown-unknown\"]\n"),
    )];
    let asked = std::cell::Cell::new(0);
    let cargo = || {
        asked.set(asked.get() + 1);
        Ok("aarch64-unknown-linux-musl".to_owned())
    };
    assert_eq!(
        target_triples_for_sink(&cargo, &files, none).unwrap(),
        Some(vec![
            "aarch64-unknown-linux-musl".into(),
            "wasm32-unknown-unknown".into()
        ])
    );
    assert_eq!(asked.get(), 1);
    let failed = || Err(crate::error::DevError::Build("probe failed".into()));
    let error = target_triples_for_sink(&failed, &files, none).unwrap_err();
    assert!(error.to_string().contains("probe failed"), "{error}");
    let plain = vec![(
        PathBuf::from("/a"),
        doc("[build]\ntarget = \"wasm32-unknown-unknown\"\n"),
    )];
    let never =
        || -> Result<String, crate::error::DevError> { panic!("no host-tuple entry, no lookup") };
    assert_eq!(
        target_triples_for_sink(&never, &plain, none).unwrap(),
        Some(vec!["wasm32-unknown-unknown".into()])
    );
    // No target configured is the implicit host build.
    assert_eq!(
        target_triples_for_sink(&never, &[], none).unwrap(),
        Some(vec![])
    );
}

#[cfg(unix)]
#[test]
fn non_unicode_encoded_rustflags_refuses_instead_of_falling_through() {
    use std::os::unix::ffi::OsStringExt;

    let env = RustflagsEnv {
        kind: FlagKind::Rustc,
        encoded: Some(std::ffi::OsString::from_vec(vec![0xff])),
        plain: Some("-D warnings".into()),
    };
    assert!(matches!(
        env.compose(&["-A unused".into()]),
        Err(crate::error::DevError::Config(message))
            if message.contains("CARGO_ENCODED_RUSTFLAGS")
    ));
}

#[test]
fn program_rustflags_follow_every_matching_target_key() {
    let config = r#"
[build]
rustflags = ["-Cignored"]
[target.x86_64-unknown-linux-gnu]
rustflags = ["-Ctarget-cpu=native"]
[target.'cfg(unix)']
rustflags = ["-Clink-arg=a b", "-Ctarget-cpu=x86-64"]
"#;
    let files = [(PathBuf::from("config.toml"), config.parse().unwrap())];
    let env = crate::process::spawn::FullEnv::new();
    let env = EffectiveEnv::full(&env);
    let additions = ["-Ctarget-cpu=x86-64-v3".into(), "-Clink-arg=c d".into()];
    let host = linux_host();
    let (key, value) =
        encode_program_flags(&files, Platform::Target(&host), env, &additions).unwrap();
    assert_eq!(key, "CARGO_ENCODED_RUSTFLAGS");
    assert_eq!(
        decode_encoded_flags(&value),
        [
            "-Ctarget-cpu=native",
            "-Clink-arg=a b",
            "-Ctarget-cpu=x86-64",
            "-Ctarget-cpu=x86-64-v3",
            "-Clink-arg=c d"
        ]
    );
    let unknown = Platform::Unknown(Some(host.triple()));
    assert!(encode_program_flags(&files, unknown, env, &additions).is_err());
}

#[test]
fn effective_rustflags_follow_cargos_precedence() {
    // The environment wins outright, whatever the config says.
    let files = vec![(
        PathBuf::from("/c/.cargo/config.toml"),
        toml::from_str("[build]\nrustflags = [\"-Cbuild\"]\n").unwrap(),
    )];
    let env = [("RUSTFLAGS", "-Cfrom-env  -Cmore")];
    let got = effective_host_rustflags(&files, "x86_64-unknown-linux-gnu", EffectiveEnv::new(&env));
    assert_eq!(got.source, "env:RUSTFLAGS");
    assert_eq!(got.flags.unwrap(), ["-Cfrom-env", "-Cmore"]);
}

/// The config sources over an explicit chain (highest precedence first),
/// independent of whatever the host's own config files hold.
#[test]
fn config_rustflags_sources_join_and_demote() {
    let chain = |docs: &[&str]| -> Vec<(PathBuf, toml::Table)> {
        docs.iter()
            .enumerate()
            .map(|(i, d)| (PathBuf::from(format!("/c{i}")), d.parse().unwrap()))
            .collect()
    };
    let none: [(&str, &str); 0] = [];
    let env = EffectiveEnv::new(&none);
    let facts = linux_host();
    let host = Platform::Target(&facts);
    let triple = "x86_64-unknown-linux-gnu";
    // Arrays from two files join, lowest precedence first...
    let files = chain(&[
        "[build]\nrustflags = [\"-Chigh\"]\n",
        "[build]\nrustflags = [\"-Clow\"]\n",
    ]);
    assert_eq!(
        build_table_flags(&files, env),
        Some(Some(vec!["-Clow".into(), "-Chigh".into()]))
    );
    assert_eq!(target_table_flags(&files, triple, host, env), Some(None));
    // ...while a string replaces a string below it...
    let files = chain(&[
        "[build]\nrustflags = \"-Ctarget-cpu=x86-64\"\n",
        "[build]\nrustflags = \"-Ctarget-cpu=native\"\n",
    ]);
    assert_eq!(
        build_table_flags(&files, env),
        Some(Some(vec!["-Ctarget-cpu=x86-64".into()]))
    );
    // ...and a string over an array is a merge cargo refuses: undecided.
    let files = chain(&[
        "[build]\nrustflags = \"-Ctarget-cpu=x86-64\"\n",
        "[build]\nrustflags = [\"-Ctarget-cpu=native\"]\n",
    ]);
    assert_eq!(build_table_flags(&files, env), None);
    // The triple key comes first, merged across files, then the matching
    // cfg keys; a bare triple must equal the platform's.
    let files = chain(&[
        "[target.'cfg(all())']\nrustflags = [\"-Ccfg\"]\n\
             [target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctriple-high\"]\n",
        "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctriple-low\"]\n\
             [target.aarch64-unknown-linux-gnu]\nrustflags = [\"-Cother\"]\n",
    ]);
    assert_eq!(
        target_table_flags(&files, triple, host, env),
        Some(Some(vec![
            "-Ctriple-low".into(),
            "-Ctriple-high".into(),
            "-Ccfg".into()
        ]))
    );
    // An empty target result falls through to `build.rustflags`.
    let files = chain(&[
        "[target.x86_64-unknown-linux-gnu]\nrustflags = []\n[build]\nrustflags = [\"-Cbuild\"]\n",
    ]);
    assert_eq!(target_table_flags(&files, triple, host, env), Some(None));
    assert_eq!(
        build_table_flags(&files, env),
        Some(Some(vec!["-Cbuild".into()]))
    );
    // A flagged table this evaluator cannot judge is an admission, not a guess.
    let files = chain(&["[target.'cfg(target_has_atomic = \"128\")']\nrustflags = [\"-Cx\"]\n"]);
    assert_eq!(
        target_table_flags(&files, "x86_64-unknown-linux-gnu", host, env),
        None
    );
}

#[test]
fn cfg_all_of_nothing_is_true() {
    // `cfg(all())` is the idiomatic every-target selector; it must resolve
    // confidently, since it is also the key brokkr injects into.
    assert_eq!(eval_cfg("all()"), Some(true));
}

#[test]
fn cfg_any_of_nothing_is_false() {
    assert_eq!(eval_cfg("any()"), Some(false));
}

/// The baseline facts an x86_64 Linux compiler host reports.
fn linux_host() -> crate::target_platform::TargetFacts {
    crate::target_platform::TargetFacts::baseline(
        "x86_64-unknown-linux-gnu",
        "debug_assertions\npanic=\"unwind\"\ntarget_abi=\"\"\ntarget_arch=\"x86_64\"\n\
             target_endian=\"little\"\ntarget_env=\"gnu\"\ntarget_family=\"unix\"\n\
             target_feature=\"sse2\"\ntarget_os=\"linux\"\ntarget_pointer_width=\"64\"\n\
             target_vendor=\"unknown\"\nunix\n",
    )
}

/// Evaluate a selector against [`linux_host`].
fn eval_cfg(expr: &str) -> Option<bool> {
    eval_cfg_on(expr, Platform::Target(&linux_host()))
}

#[test]
fn cfg_matches_host_os() {
    assert_eq!(eval_cfg("target_os = \"linux\""), Some(true));
    assert_eq!(
        eval_cfg("target_os = \"definitely-not-an-os\""),
        Some(false)
    );
}

#[test]
fn the_host_answers_what_its_compiler_reports() {
    // Keys brokkr's own build facts never answered are the compiler's.
    assert_eq!(eval_cfg("target_abi = \"\""), Some(true));
    assert_eq!(eval_cfg("target_env = \"gnu\""), Some(true));
    assert_eq!(eval_cfg("unix"), Some(true));
    assert_eq!(eval_cfg("windows"), Some(false));
    // Rustflags can move a feature, so the flagless baseline leaves it.
    assert_eq!(eval_cfg("target_feature = \"sse2\""), None);
    // A host whose `-vV` failed decides nothing and names no table.
    let unknown = Platform::Unknown(None);
    assert_eq!(eval_cfg_on("unix", unknown), None);
    assert_eq!(eval_cfg_on("all()", unknown), Some(true));
    assert_eq!(unknown.triple(), None);
}

#[test]
fn cfg_nested_combinators() {
    assert_eq!(
        eval_cfg("all(not(target_os = \"nope\"), any(target_os = \"linux\"))"),
        Some(true)
    );
}

#[test]
fn unmodelled_cfg_is_unknown_not_false() {
    // The distinction matters: "unknown" must reach the caller so it can
    // pick the inert sink. Collapsing it to `false` would be indistinguishable
    // from a confident no-match.
    assert_eq!(eval_cfg("target_has_atomic = \"128\""), None);
    assert_eq!(eval_cfg("all(unix, target_has_atomic = \"128\")"), None);
}

#[test]
fn malformed_cfg_is_unknown() {
    assert_eq!(eval_cfg("all(unix"), None);
    assert_eq!(eval_cfg("unix)"), None);
    assert_eq!(eval_cfg(""), None);
}

pub(super) fn doc(text: &str) -> toml::Table {
    text.parse().unwrap()
}

/// Whether this one document makes source 3 provably live for a host
/// whose triple is `triple` (`None`: the host triple could not be read).
fn has_matching_target_rustflags(doc: &toml::Table, triple: Option<&str>) -> bool {
    let none: [(&str, &str); 0] = [];
    resolve_target_flags(
        FlagKind::Rustc,
        &[(PathBuf::from("c"), doc.clone())],
        Platform::Unknown(triple),
        EffectiveEnv::new(&none),
    )
    .live()
        == Some(true)
}

#[test]
fn a_triple_with_no_facts_judges_only_platform_free_selectors() {
    // An ambient cross `build.target`: the host's values must not decide a
    // cfg table for it, but `cfg(all())` holds on every platform.
    let none: [(&str, &str); 0] = [];
    let env = EffectiveEnv::new(&none);
    let live = |text: &str| {
        resolve_target_flags(
            FlagKind::Rustdoc,
            &[(PathBuf::from("c"), doc(text))],
            Platform::Unknown(Some("aarch64-pc-windows-msvc")),
            env,
        )
        .live()
    };
    assert_eq!(
        live("[target.'cfg(unix)']\nrustdocflags = [\"-x\"]\n"),
        None
    );
    assert_eq!(
        live("[target.'cfg(all())']\nrustdocflags = [\"-x\"]\n"),
        Some(true)
    );
    assert_eq!(
        live("[target.aarch64-pc-windows-msvc]\nrustdocflags = [\"-x\"]\n"),
        Some(true)
    );
    // The rustc key is not the rustdoc one.
    assert_eq!(
        live("[target.'cfg(all())']\nrustflags = [\"-x\"]\n"),
        Some(false)
    );
}

#[test]
fn an_empty_target_env_variable_proves_nothing() {
    // Cargo falls through to `build.<key>` when the joined target source is
    // empty, so injecting at the target layer would demote build flags.
    let triple = "x86_64-unknown-linux-gnu";
    let var = FlagKind::Rustdoc.target_env_var(triple);
    assert_eq!(var, "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTDOCFLAGS");
    let live = |value: &str| {
        let pairs = [(var.as_str(), value)];
        resolve_target_flags(
            FlagKind::Rustdoc,
            &[],
            Platform::Unknown(Some(triple)),
            EffectiveEnv::new(&pairs),
        )
        .live()
    };
    assert_eq!(live("  "), Some(false));
    assert_eq!(live("--cfg x"), Some(true));
}

#[test]
fn encoded_flags_keep_empty_fields_when_the_value_is_nonempty() {
    let pairs = [("CARGO_ENCODED_RUSTFLAGS", "-Dwarnings\u{1f}\u{1f}-Aval")];
    let effective = effective_env_rustflags(EffectiveEnv::new(&pairs)).unwrap();
    assert_eq!(effective.source, "env:CARGO_ENCODED_RUSTFLAGS");
    assert_eq!(effective.flags.unwrap(), ["-Dwarnings", "", "-Aval"]);
}

#[test]
fn an_argument_the_plain_split_would_break_moves_to_the_encoded_form() {
    let pairs = [("RUSTDOCFLAGS", " --cfg  docsrs ")];
    let got = RustflagsEnv::for_kind(FlagKind::Rustdoc, EffectiveEnv::new(&pairs))
        .compose(&["--check-cfg=cfg(mode, values(\"a\"))".into()])
        .unwrap();
    assert_eq!(
        got,
        Some((
            "CARGO_ENCODED_RUSTDOCFLAGS".into(),
            "--cfg\u{1f}docsrs\u{1f}--check-cfg=cfg(mode, values(\"a\"))".into()
        ))
    );
    assert!(survives_plain_split("--cfg=x"));
    assert!(!survives_plain_split(""));
    assert!(!survives_plain_split("a b"));
    assert!(!survives_plain_split("\tx"));
}

#[test]
fn cfg_args_take_cfg_options_and_nothing_else() {
    let flags: Vec<String> = [
        "--cfg",
        "pbfhogg_test_hooks",
        "-C",
        "--cfg",
        "--check-cfg=cfg(x)",
        "-Dwarnings",
        "--cfg=madsim",
        "--check-cfg",
        "cfg(y)",
        "--cfg",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    // `-C --cfg` is `-C`'s operand, not a cfg; the trailing bare `--cfg`
    // is carried for rustdoc to reject, not dropped.
    let read = cfg_args(&[], &flags);
    assert_eq!(
        read.args,
        [
            "--cfg",
            "pbfhogg_test_hooks",
            "--check-cfg=cfg(x)",
            "--cfg=madsim",
            "--check-cfg",
            "cfg(y)",
            "--cfg",
        ]
    );
    assert!(!read.exact, "a trailing bare --cfg takes whatever follows");
    let sweep = |args: &[&str]| cfg_args(&[], &owned(args));
    assert!(sweep(&["-Ctarget-cpu=native"]).args.is_empty());
    // rustc reads `--cfg=phantom` as `-L`'s path after a `-g` cluster, and
    // reads `--` as `-L`'s path, so the cfg after it is still an option.
    assert!(sweep(&["-gL", "--cfg=phantom"]).args.is_empty());
    let visible = sweep(&["-L", "--", "--cfg=visible"]);
    assert_eq!(visible.args, ["--cfg=visible"]);
    assert!(visible.exact);
    assert!(sweep(&["--", "--cfg=after_end"]).args.is_empty());
    assert!(
        sweep(&["--remap-path-scope", "--cfg=operand"])
            .args
            .is_empty()
    );
    assert!(!sweep(&["--check-cfg"]).exact);
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn cfg_args_walk_the_inherited_flags_ahead_of_the_sweep() {
    // An inherited value option takes the sweep's first token.
    let read = cfg_args(&owned(&["-L"]), &owned(&["--cfg=swallowed", "--cfg=kept"]));
    assert_eq!(read.args, ["--cfg=kept"]);
    assert!(read.exact);
    // An inherited cfg the sweep completes is not the sweep's to forward,
    // and inherited cfgs never cross.
    let read = cfg_args(
        &owned(&["--cfg=theirs", "--cfg"]),
        &owned(&["mode", "--cfg=kept"]),
    );
    assert_eq!(read.args, ["--cfg=kept"]);
}

#[test]
fn response_files_and_split_tokens_make_the_reading_inexact() {
    // rustc expands `@args` first; a `-L` ending it would take the cfg.
    let read = cfg_args(&[], &owned(&["@args", "--cfg=phantom"]));
    assert_eq!(read.args, ["--cfg=phantom"]);
    assert!(!read.exact);
    // A response file may hold the only cfg: inexact with nothing selected.
    let read = cfg_args(&[], &owned(&["@/dev/null"]));
    assert!(read.args.is_empty() && !read.exact);
    assert!(!cfg_args(&owned(&["@inherited"]), &owned(&["--cfg=x"])).exact);
    assert!(!cfg_args(&[], &owned(&["-Lsomewhere\u{1f}-L", "--cfg=x"])).exact);
}

#[test]
fn inherited_flags_decode_the_source_compose_appends_to() {
    let encoded = [
        ("CARGO_ENCODED_RUSTFLAGS", "-L\u{1f}a b"),
        ("RUSTFLAGS", "-x"),
    ];
    let env = RustflagsEnv::from(EffectiveEnv::new(&encoded));
    assert_eq!(env.inherited_flags().unwrap(), ["-L", "a b"]);
    let plain = [("RUSTFLAGS", " -L  a ")];
    let env = RustflagsEnv::from(EffectiveEnv::unsetting(
        &plain,
        &["CARGO_ENCODED_RUSTFLAGS"],
    ));
    assert_eq!(env.inherited_flags().unwrap(), ["-L", "a"]);
}

#[test]
fn bare_triple_matches_only_the_host() {
    let d = doc("[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctarget-cpu=native\"]\n");
    assert!(has_matching_target_rustflags(
        &d,
        Some("x86_64-unknown-linux-gnu")
    ));
    assert!(!has_matching_target_rustflags(
        &d,
        Some("aarch64-apple-darwin")
    ));
}

#[test]
fn unknown_host_triple_does_not_match_a_bare_triple() {
    // Safe direction: without a host triple we cannot confirm the match, so
    // we must not claim the target layer wins.
    let d = doc("[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-x\"]\n");
    assert!(!has_matching_target_rustflags(&d, None));
}

#[test]
fn target_table_without_rustflags_does_not_count() {
    // A `linker`-only table contributes no flags, so it does not make
    // source 3 win; `build.rustflags` still applies.
    let d = doc("[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n");
    assert!(!has_matching_target_rustflags(
        &d,
        Some("x86_64-unknown-linux-gnu")
    ));
}

#[test]
fn empty_rustflags_array_does_not_count() {
    let d = doc("[target.\"cfg(all())\"]\nrustflags = []\n");
    assert!(!has_matching_target_rustflags(&d, Some("x")));
}

#[test]
fn cfg_selector_is_evaluated() {
    let d = doc("[target.\"cfg(all())\"]\nrustflags = [\"-Dwarnings\"]\n");
    assert!(has_matching_target_rustflags(&d, Some("x")));

    let d = doc("[target.\"cfg(target_os = \\\"plan9\\\")\"]\nrustflags = [\"-x\"]\n");
    assert!(!has_matching_target_rustflags(&d, Some("x")));
}

#[test]
fn no_target_section_at_all() {
    let d = doc("[build]\nrustflags = [\"-Dwarnings\"]\n");
    assert!(!has_matching_target_rustflags(&d, Some("x")));
}

#[test]
fn scheduling_and_empty_allows_check_the_guard_without_querying_rustc() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    let root = crate::test_scratch::SCRATCH.dir("rustflags", "guard_only");
    let guard = root.join("brokkr-rustc-guard");
    fs::write(&guard, "#!/bin/sh\necho \"$*\" >> calls\n").unwrap();
    fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
    let pairs = [
        ("RUSTC_WRAPPER", guard.to_str().unwrap()),
        ("CARGO_HOME", root.to_str().unwrap()),
    ];
    let env = EffectiveEnv::unsetting(
        &pairs,
        &[
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_BUILD_DIR",
        ],
    );
    let console = &ConsoleSession::new();
    fs::write(root.join("config.toml"), "include = ['dirs.toml']").unwrap();
    fs::write(root.join("dirs.toml"), "build.build-dir = 'shared'").unwrap();
    assert!(has_build_dir(console, &root, env).unwrap());

    let chain = ConfigChain::read(&root, env);
    let placement =
        lint_allow_plumbing(console, &root, false, None, env, &[], Some(&chain)).unwrap();
    assert!(placement.env_flags.is_empty());
    assert!(placement.config_args.is_empty());
    assert_eq!(placement.config_key, None);
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        format!("{}\n", brokkr_lock::protocol::GUARD_INFO_ARG).repeat(2)
    );
}
