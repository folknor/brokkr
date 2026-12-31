//! Flag destination, precedence and config argument tests.

#![allow(clippy::unwrap_used)]
use super::*;

use super::super::tests::doc;

#[test]
fn sink_selection_uses_injected_rustflags_presence() {
    let encoded_empty = RustflagsEnv {
        kind: FlagKind::Rustc,
        encoded: Some("".into()),
        plain: Some("-D warnings".into()),
    };
    assert_eq!(env_sink(false, &encoded_empty), Some(Sink::EncodedEnv));

    let plain_empty = RustflagsEnv {
        kind: FlagKind::Rustc,
        encoded: None,
        plain: Some("".into()),
    };
    assert_eq!(env_sink(false, &plain_empty), Some(Sink::Env));
    assert_eq!(env_sink(true, &RustflagsEnv::default()), Some(Sink::Env));
    assert_eq!(env_sink(false, &RustflagsEnv::default()), None);
}

#[test]
fn lint_allows_can_use_the_final_matching_array_key() {
    let triple = "x86_64-unknown-linux-gnu";
    let env = EffectiveEnv::new(&[]);
    let files = [(
        PathBuf::from("c"),
        doc("[target.'cfg(all())']\nrustflags = [\"-Cfirst\"]\n\
         [target.'cfg(not(any()))']\nrustflags = [\"-Dwarnings\"]\n"),
    )];
    let platform = Platform::Unknown(Some(triple));
    let resolved = resolve_target_flags(FlagKind::Rustc, &files, platform, env);
    assert_eq!(resolved.flags, ["-Cfirst", "-Dwarnings"]);
    let decision = decide_config_platforms(FlagKind::Rustc, &files, &[platform], env);
    assert_eq!(decision.sink, Sink::TargetConfig);
    assert_eq!(decision.last_cfg.as_deref(), Some("cfg(not(any()))"));
}

#[test]
fn unknown_cfg_does_not_hide_a_proven_live_layer() {
    let triple = "x86_64-unknown-linux-gnu";
    let env = EffectiveEnv::new(&[]);
    let files = [(
        PathBuf::from("c"),
        doc("[target.'cfg(all())']\nrustflags = [\"-Cfirst\"]\n\
         [target.'cfg(unix)']\nrustflags = [\"-Dwarnings\"]\n"),
    )];
    let platform = Platform::Unknown(Some(triple));
    let decision = decide_config_platforms(FlagKind::Rustc, &files, &[platform], env);
    assert_eq!(decision.sink, Sink::TargetConfig);
    assert!(decision.certain);
    assert_eq!(decision.last_cfg, None);
    assert_eq!(target_table_flags(&files, triple, platform, env), None);
}

/// A string at the key brokkr's `--config` array would merge into is
/// refused when flags would be placed there, and a string/array mix for
/// one rustflags key is undecided.
#[test]
fn a_string_destination_refuses_config_placement() {
    let files = vec![(
        PathBuf::from("/p/.cargo/config.toml"),
        doc("[build]\nrustflags = \"-Dwarnings\"\n"),
    )];
    let found = string_destination(FlagKind::Rustc, Sink::BuildConfig, &files);
    assert_eq!(found, Some(PathBuf::from("/p/.cargo/config.toml")));
    assert_eq!(
        string_destination(FlagKind::Rustc, Sink::TargetConfig, &files),
        None
    );
    let decision = SinkDecision {
        sink: Sink::BuildConfig,
        last_cfg: None,
        certain: true,
        string_destination: found,
    };
    assert!(
        decision
            .refuse_string_destination(FlagKind::Rustc, &[])
            .is_ok()
    );
    assert!(
        decision
            .refuse_string_destination(FlagKind::Rustc, &["-Aunused".into()])
            .is_err()
    );

    let mixed = vec![
        (
            PathBuf::from("/p/a/.cargo/config.toml"),
            doc("[build]\nrustflags = [\"-Dx\"]\n"),
        ),
        (
            PathBuf::from("/p/.cargo/config.toml"),
            doc("[build]\nrustflags = \"-Dy\"\n"),
        ),
    ];
    assert_eq!(
        merged_config_flags(&mixed, |d: &toml::Table| {
            d.get("build")?.as_table()?.get("rustflags").cloned()
        }),
        None
    );
}

#[test]
fn a_host_with_no_triple_never_reads_as_a_certain_target_layer() {
    let files = [(
        PathBuf::from("c"),
        doc("[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Cx\"]\n"),
    )];
    let env = EffectiveEnv::new(&[]);
    // A failed `-vV` and no `build.target`: no triples to judge.
    let observed = crate::target_platform::CompilerHost::default();
    let unasked = || panic!("no host-tuple entry, no lookup");
    let triples = target_triples_for_sink(&unasked, &files, env)
        .unwrap()
        .unwrap();
    assert!(triples.is_empty());
    let decision = decide_config_platforms(FlagKind::Rustc, &files, &[observed.platform()], env);
    assert_eq!(decision.sink, Sink::BuildConfig);
    assert!(!decision.certain);
}

#[test]
fn rustdoc_env_sources_are_appended_to_by_presence() {
    // The placement the rustdoc phase's `--check` used to make on its own:
    // an env source that is set is appended to, empty or not, and the
    // encoded form outranks the plain one across override and process.
    let compose = |pairs: &[(&str, &str)], additions: &[&str]| {
        let additions: Vec<String> = additions.iter().map(|s| (*s).to_owned()).collect();
        RustflagsEnv::for_kind(FlagKind::Rustdoc, EffectiveEnv::new(pairs))
            .compose(&additions)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        compose(
            &[("RUSTDOCFLAGS", "--cfg docsrs")],
            &["-Zunstable-options", "--check"]
        ),
        (
            "RUSTDOCFLAGS".into(),
            "--cfg docsrs -Zunstable-options --check".into()
        )
    );
    assert_eq!(
        compose(&[("RUSTDOCFLAGS", "")], &["--cfg", "hooks"]),
        ("RUSTDOCFLAGS".into(), "--cfg hooks".into())
    );
    assert_eq!(
        compose(
            &[
                ("RUSTDOCFLAGS", "-Dwarnings"),
                ("CARGO_ENCODED_RUSTDOCFLAGS", "--cfg\u{1f}x")
            ],
            &["--check"]
        ),
        (
            "CARGO_ENCODED_RUSTDOCFLAGS".into(),
            "--cfg\u{1f}x\u{1f}--check".into()
        )
    );
    let env = RustflagsEnv::for_kind(
        FlagKind::Rustdoc,
        EffectiveEnv::new(&[("RUSTDOCFLAGS", "x")]),
    );
    assert_eq!(env_sink(false, &env), Some(Sink::Env));
}

#[test]
fn rustdoc_config_args_name_the_rustdoc_key() {
    let flags = vec!["--cfg".to_string(), "x".to_string()];
    assert_eq!(
        config_args_for(FlagKind::Rustdoc, Sink::BuildConfig, &flags),
        ["--config", "build.rustdocflags=[\"--cfg\",\"x\"]"]
    );
    assert_eq!(
        config_args_for(FlagKind::Rustdoc, Sink::TargetConfig, &flags),
        [
            "--config",
            "target.\"cfg(all())\".rustdocflags=[\"--cfg\",\"x\"]"
        ]
    );
}

#[test]
fn config_args_quote_and_join() {
    let flags = vec!["-A".to_string(), "deprecated".to_string()];
    assert_eq!(
        config_args(Sink::TargetConfig, &flags),
        vec![
            "--config".to_string(),
            "target.\"cfg(all())\".rustflags=[\"-A\",\"deprecated\"]".to_string()
        ]
    );
    assert_eq!(
        config_args(Sink::BuildConfig, &flags),
        vec![
            "--config".to_string(),
            "build.rustflags=[\"-A\",\"deprecated\"]".to_string()
        ]
    );
}

#[test]
fn config_args_empty_for_env_sinks_and_empty_flags() {
    let flags = vec!["-A".to_string()];
    assert!(config_args(Sink::Env, &flags).is_empty());
    assert!(config_args(Sink::EncodedEnv, &flags).is_empty());
    assert!(config_args(Sink::TargetConfig, &[]).is_empty());
}

#[test]
fn quoting_escapes_a_string_terminator() {
    // Not a privilege boundary (it is the user's own brokkr.toml), but a
    // lint name with a quote in it must not be able to end the TOML string
    // and have the remainder parsed as config.
    // The quoting style is the writer's choice; what matters is that the
    // expression parses back to exactly the original string.
    for original in ["a\"b", "a\\b"] {
        let expr = format!("v = {}", super::toml_string(original));
        let parsed = expr.parse::<toml::Table>().unwrap();
        assert_eq!(parsed["v"].as_str(), Some(original), "{expr}");
    }
}
