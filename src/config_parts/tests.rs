//! Whole-config tests: what only the assembled config, composition across
//! layers or the key grammar shows.

#![allow(
    clippy::unwrap_used,
    clippy::unwrap_in_result,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::useless_vec
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use serde::Deserialize;

use super::compose::fixture::{
    USER_CONFIG_KEYS, USER_ONLY_KEYS, compose_layers_with, parse_user_table, read_user_table,
    user_config_path_from_override,
};
use super::hosts::HostSelection;
use super::keys::{SECTIONS, VALUE_KEYS};
use super::script_check::refuse_gate_scripts_without_gate;
use super::*;
use crate::config::test_support::*;
// The fixture form, which composes nothing; the production decoder is
// `super::parse_dev_config`.
use crate::config::test_support::parse_dev_config;

#[test]
fn config_reference_lists_the_parser_section_universe() {
    let docs = include_str!("../../docs/brokkr.toml.md");
    let list = docs
        .split_once("parsed as config sections or consumed by\ncomposition:\n")
        .expect("reserved-section list heading")
        .1
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let documented: Vec<&str> = list.split('`').skip(1).step_by(2).collect();
    let documented_set: std::collections::BTreeSet<_> = documented.iter().copied().collect();
    let parser_set: std::collections::BTreeSet<_> = SECTIONS
        .iter()
        .copied()
        .chain(
            project_config::PROJECT_SECTIONS
                .iter()
                .map(|section| section.key),
        )
        .collect();
    assert_eq!(
        documented.len(),
        documented_set.len(),
        "duplicate documented key"
    );
    assert_eq!(
        documented_set, parser_set,
        "config reference key universe drifted"
    );
}

fn with_scripts(test: Option<&str>) -> DevConfig {
    let mut config = make_config(HashMap::new());
    config.script_checks = script_checks_of(GATE_AND_OFF_SCRIPTS).unwrap();
    config.test = test.map(|t| toml::from_str(t).unwrap());
    config
}

#[test]
fn a_gate_script_without_a_complete_profile_is_refused() {
    let err = refuse_gate_scripts_without_gate(&with_scripts(None), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("\"miri\""), "got: {err}");
    assert!(!err.contains("slow"), "an off entry is not stranded: {err}");
    // A partial profile is not a gate.
    let partial = with_scripts(Some("[profiles.quick]\ncertifies = \"partial\"\n"));
    assert!(refuse_gate_scripts_without_gate(&partial, None).is_err());
    let complete = with_scripts(Some("[profiles.gate]\ncertifies = \"complete\"\n"));
    refuse_gate_scripts_without_gate(&complete, None).unwrap();
}

#[test]
fn a_user_layer_gate_script_is_exempt() {
    // The user-wide file reaches every project and trees with no
    // brokkr.toml; the project cannot edit it, so it cannot be refused.
    let user: BTreeSet<String> = ["miri".to_owned()].into();
    refuse_gate_scripts_without_gate(&with_scripts(None), Some(&user)).unwrap();
    let other: BTreeSet<String> = ["fmt".to_owned()].into();
    assert!(refuse_gate_scripts_without_gate(&with_scripts(None), Some(&other)).is_err());
}

#[test]
fn surviving_user_entries_match_the_composed_array() {
    let user = "[[script_check]]\nname = \"miri\"\nuser = true\n\n\
                [[script_check]]\nname = \"fmt\"\nuser = true\n";
    let check = |name, user, files: &[(&str, &str)], expected: &[&str]| {
        let (merged, sources) = compose_with_user(name, user, files).unwrap();
        let composed_user: Vec<&str> = merged["script_check"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e.get("user").is_some())
            .filter_map(|e| e.get("name").and_then(toml::Value::as_str))
            .collect();
        let user_sources = sources.user_layer().unwrap();
        let source_names: Vec<&str> = user_sources
            .script_check_names
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(source_names, expected);
        assert_eq!(user_sources.script_checks, composed_user.len());
        assert!(composed_user.iter().all(|name| source_names.contains(name)));
    };
    check("user_only", user, &[("brokkr.toml", "")], &["fmt", "miri"]);
    check(
        "shadow_user",
        user,
        &[("brokkr.toml", "[[script_check]]\nname = \"miri\"\n")],
        &["fmt"],
    );
    check(
        "reset_user",
        user,
        &[
            ("base.toml", "script_check = []\n"),
            (
                "brokkr.toml",
                "include = [\"base.toml\"]\n[[script_check]]\nname = \"fmt\"\n",
            ),
        ],
        &[],
    );
    check(
        "replace_mixed_user",
        "script_check = [{ name = \"fmt\", user = true }, 1]\n",
        &[(
            "brokkr.toml",
            "[[script_check]]\nname = \"project-check\"\n",
        )],
        &[],
    );
}

/// The refusal runs on the loaded config, and an include's entry is the
/// project's own: refused without a complete profile, loaded with one.
#[test]
fn loading_refuses_an_included_gate_script_without_a_complete_profile() {
    let console = &crate::output::ConsoleSession::new();
    let dir = crate::test_scratch::SCRATCH.dir("config", "included_gate_script");
    std::fs::write(
        dir.join("shared.toml"),
        "[[script_check]]\nname = \"miri\"\ncommand = \"m\"\nexpect = \"ok\"\nwhen = \"gate\"\n",
    )
    .unwrap();
    let root = "project = \"gatecheck\"\ninclude = [\"shared.toml\"]\n";
    std::fs::write(dir.join("brokkr.toml"), root).unwrap();
    let err = load(console, &dir).unwrap_err().to_string();
    assert!(err.contains("\"miri\""), "got: {err}");
    std::fs::write(
        dir.join("brokkr.toml"),
        format!(
            "{root}\n[[check]]\nname = \"all\"\nresolve = \"workspace\"\n\n\
             [test.profiles.gate]\ncertifies = \"complete\"\nsweeps = [\"all\"]\n"
        ),
    )
    .unwrap();
    let (_, config, _) = load(console, &dir).unwrap();
    assert_eq!(config.script_checks[0].when, Cadence::Gate);
}

#[derive(Deserialize)]
struct HostFixtures<Case> {
    case: Vec<Case>,
}

#[derive(Deserialize)]
struct HostSelectionCase {
    name: String,
    hostname: String,
    config: String,
    expected: ExpectedHostSelection,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "selection", rename_all = "snake_case")]
enum ExpectedHostSelection {
    Matched { section: Vec<String>, data: String },
    NoSections,
    Unmatched { configured: Vec<String> },
    Duplicate,
}

#[test]
fn host_selection_conformance() {
    let fixtures: HostFixtures<HostSelectionCase> =
        toml::from_str(include_str!("../host/fixtures/selection.toml")).unwrap();
    for case in fixtures.case {
        let name = &case.name;
        let hostname = &case.hostname;
        let table = toml::from_str(&case.config).unwrap_or_else(|error| panic!("{name}: {error}"));
        let parsed = parse_dev_config(&table);
        if matches!(&case.expected, ExpectedHostSelection::Duplicate) {
            let Err(DevError::Config(message)) = parsed else {
                panic!("{name}: expected a duplicate host config error");
            };
            assert!(
                message.contains("is configured both as"),
                "{name}: {message}"
            );
            continue;
        }

        let config = parsed.unwrap_or_else(|error| panic!("{name}: {error}"));
        let (raw_section, raw) = raw_host_section(&table, hostname);
        match (case.expected, select_host(&config, hostname)) {
            (ExpectedHostSelection::Matched { section, data }, HostSelection::Matched(host)) => {
                assert_eq!(raw_section, section, "{name}: selected table");
                assert_eq!(
                    host.data.as_deref(),
                    Some(data.as_str()),
                    "{name}: validated data"
                );
                let raw_data = raw
                    .and_then(|h| h.get("data"))
                    .and_then(toml::Value::as_str);
                assert_eq!(raw_data, Some(data.as_str()), "{name}: raw data");
            }
            (ExpectedHostSelection::NoSections, HostSelection::NoSections) => {
                assert!(raw.is_none(), "{name}: unexpected raw host table");
            }
            (ExpectedHostSelection::Unmatched { configured }, HostSelection::Unmatched(hosts)) => {
                let mut names: Vec<_> = hosts.keys().cloned().collect();
                names.sort_unstable();
                assert_eq!(names, configured, "{name}: configured hostnames");
                assert!(raw.is_none(), "{name}: unexpected raw host table");
            }
            (expected, _) => panic!("{name}: expected {expected:?}"),
        }
    }
}

#[derive(Deserialize)]
struct HostDataPathsCase {
    name: String,
    hostname: String,
    config: String,
    paths: BTreeMap<String, String>,
    filesystem: Option<HostFixtureFilesystem>,
}

#[derive(Deserialize)]
struct HostFixtureFilesystem {
    directories: Vec<String>,
    link: String,
    target: String,
    physical: BTreeMap<String, String>,
}

#[test]
fn host_data_paths_conformance() {
    use std::{fs, os::unix::fs::symlink};

    let fixtures: HostFixtures<HostDataPathsCase> =
        toml::from_str(include_str!("../host/fixtures/data-paths.toml")).unwrap();
    for case in fixtures.case {
        let name = &case.name;
        let root = crate::test_scratch::SCRATCH
            .dir("host-data-paths", name)
            .canonicalize()
            .unwrap();
        if let Some(fs) = &case.filesystem {
            for directory in &fs.directories {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            symlink(&fs.target, root.join(&fs.link)).unwrap();
        }

        let table = toml::from_str(&case.config).unwrap_or_else(|error| panic!("{name}: {error}"));
        let config = parse_dev_config(&table).unwrap_or_else(|error| panic!("{name}: {error}"));
        let validated = resolve_paths(&config, &case.hostname, &root);
        let (_, raw_host) = raw_host_section(&table, &case.hostname);
        let raw = HostDataPaths::from_raw(raw_host);
        let data = raw.data_dir(&root);
        let scratch = raw.scratch_dir(&root);
        assert_eq!(
            validated.data_dir.as_os_str(),
            data.as_os_str(),
            "{name}: validated data"
        );
        assert_eq!(
            validated.scratch_dir.as_os_str(),
            scratch.as_os_str(),
            "{name}: validated scratch"
        );

        let actual = [
            ("data", data),
            ("scratch", scratch),
            ("output", raw.output_dir(&root)),
        ];
        for (role, path) in actual {
            let expected = root.join(&case.paths[role]);
            assert_eq!(
                path.as_os_str(),
                expected.as_os_str(),
                "{name}: {role} spelling"
            );
            if let Some(fs) = &case.filesystem {
                let physical = path.canonicalize().unwrap_or_else(|error| {
                    panic!("{name}: resolving {role} at {path:?}: {error}")
                });
                assert_eq!(
                    physical,
                    root.join(&fs.physical[role]),
                    "{name}: {role} directory"
                );
            }
        }
    }
}

#[derive(Deserialize)]
struct TopLevelKeys {
    user_keys: Vec<String>,
    key: Vec<TopLevelKey>,
}

#[derive(Deserialize)]
struct TopLevelKey {
    name: String,
    claim: KeyClaim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KeyClaim {
    Always,
    Value,
    HostShaped,
    UserOnly,
}

/// The fixture lists exactly the keys brokkr claims, so a key added
/// here without the fixture fails, and each claim behaves as named.
#[test]
fn top_level_keys_conformance() {
    let fixture: TopLevelKeys =
        toml::from_str(include_str!("../host/fixtures/top-level-keys.toml")).unwrap();
    let mut expected = BTreeMap::new();
    for key in SECTIONS
        .iter()
        .copied()
        .chain(project_config::PROJECT_SECTIONS.iter().map(|s| s.key))
    {
        assert!(
            expected.insert(key, KeyClaim::Always).is_none(),
            "{key} twice"
        );
    }
    for &key in VALUE_KEYS {
        assert!(
            expected.insert(key, KeyClaim::Value).is_none(),
            "{key} twice"
        );
    }
    assert!(expected.insert("program", KeyClaim::HostShaped).is_none());
    for key in USER_ONLY_KEYS {
        assert!(expected.insert(key, KeyClaim::UserOnly).is_none());
    }
    let mut listed = BTreeMap::new();
    for key in &fixture.key {
        assert!(
            listed.insert(key.name.as_str(), key.claim).is_none(),
            "{} twice",
            key.name
        );
    }
    assert_eq!(
        listed, expected,
        "top-level-keys.toml against brokkr's key sets"
    );
    assert_eq!(fixture.user_keys, USER_CONFIG_KEYS, "user_keys");

    let host_table: toml::Value = toml::from_str::<toml::Table>("data = \"d\"")
        .unwrap()
        .into();
    let other_table: toml::Value = toml::from_str::<toml::Table>("bogus = 1").unwrap().into();
    let scalar = toml::Value::Boolean(true);
    for (name, claim) in listed {
        let host = |value: &toml::Value| is_host_key(name, value);
        let (table, value) = match claim {
            KeyClaim::Always => (false, false),
            KeyClaim::Value | KeyClaim::UserOnly => (true, false),
            KeyClaim::HostShaped => {
                assert!(!host(&other_table), "{name}: a non-host table");
                (true, false)
            }
        };
        assert_eq!(host(&host_table), table, "{name}: as a table");
        if claim != KeyClaim::UserOnly {
            assert_eq!(host(&scalar), value, "{name}: as a value");
        }
    }
}

#[derive(Deserialize)]
struct CompositionCase {
    name: String,
    root: Option<String>,
    user: Option<String>,
    files: BTreeMap<String, String>,
    expected: ExpectedComposition,
}

#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum ExpectedComposition {
    Composed { composed: String },
    Refused { refusal: String },
}

#[test]
fn composition_conformance() {
    let fixtures: HostFixtures<CompositionCase> =
        toml::from_str(include_str!("../host/fixtures/composition.toml")).unwrap();
    for case in fixtures.case {
        let name = &case.name;
        let dir = crate::test_scratch::SCRATCH.dir("config-composition", name);
        for (rel, text) in &case.files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let root = dir.join(case.root.as_deref().unwrap_or("brokkr.toml"));
        let composed = (|| -> Result<ConfigSources, DevError> {
            let user = match &case.user {
                Some(text) => {
                    let path = dir.join("user-layer").join("brokkr.toml");
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, text).unwrap();
                    read_user_table(Some(path), true, |_| {})?
                }
                None => None,
            };
            compose_layers_with(user, Some(&root))
        })();
        match (case.expected, composed) {
            (ExpectedComposition::Composed { composed }, Ok(sources)) => {
                let expected: toml::Table =
                    toml::from_str(&composed).unwrap_or_else(|error| panic!("{name}: {error}"));
                assert_eq!(sources.composed(), &expected, "{name}");
            }
            (ExpectedComposition::Refused { refusal }, Err(DevError::Config(message))) => {
                let needle = match refusal.as_str() {
                    "cycle" => "include cycle",
                    "included_twice" => "included more than once",
                    "project_in_include" => "'project' belongs in the project's own",
                    "missing" => "os error 2",
                    "include_shape" => "'include'",
                    "results_server_in_project" => "belongs to the user, not to a project",
                    "user_key" => "is not allowed in the user-wide config",
                    other => panic!("{name}: unknown refusal {other}"),
                };
                assert!(message.contains(needle), "{name}: {message}");
            }
            (ExpectedComposition::Composed { .. }, Err(error)) => {
                panic!("{name}: expected a composition, got {error}")
            }
            (ExpectedComposition::Refused { refusal }, Ok(_)) => {
                panic!("{name}: expected the {refusal} refusal")
            }
            (_, Err(error)) => panic!("{name}: unexpected error {error}"),
        }
    }
}

// A path selection or an exclusion switches the implied gate to the
// resolved install selection; names alone keep the name-only check.
#[test]
fn install_paths_and_except_imply_the_resolved_selection() {
    for body in [
        "[bin]\ninstall_paths = [\"bins/*\"]\n",
        "[bin]\ninstall = [\"a\", \"b\"]\ninstall_except = [\"a\"]\n",
    ] {
        let body = &format!("{body}install_feature_check = \"always\"\n");
        let cfg = parse_dev_config(&root_table(body))
            .unwrap()
            .member_check
            .unwrap();
        assert!(
            matches!(cfg.only, Some(InstallMembers::Selection(_))),
            "{body}"
        );
    }
    // install_feature_check accepts a path selection as its set.
    assert!(
        parse_dev_config(&root_table(
            "[bin]\ninstall_paths = [\"bins/*\"]\ninstall_feature_check = \"off\"\n"
        ))
        .is_ok()
    );
    for (body, needle) in [
        ("[bin]\ninstall_except = [\"a\"]\n", "no selection"),
        ("[bin]\ninstall_paths = [\" \"]\n", "blank"),
        ("[bin]\ninstall_paths = [\"bins/[\"]\n", "invalid glob"),
        (
            "[bin]\ninstall = [\"a\"]\ninstall_except = [\"\"]\n",
            "blank",
        ),
    ] {
        let error = parse_dev_config(&root_table(body)).unwrap_err().to_string();
        assert!(error.contains(needle), "{body}: {error}");
    }
}

// `[bin] install_feature_check` asks for the install packages alone: their
// bins, at the install profile, at its cadence. Without it, and without a
// `[member_check]` table, a project with sweeps checks every member.
#[test]
fn install_feature_check_narrows_the_member_check_to_the_install_packages() {
    let every = parse_dev_config(&root_table(
        "[bin]\ninstall = [\"cli\"]\n[[check]]\nname = \"a\"\nresolve = \"workspace\"\n",
    ))
    .unwrap()
    .member_check
    .unwrap();
    assert!(every.only.is_none());
    assert_eq!(every.when, Cadence::Always);

    let cfg = parse_dev_config(&root_table(
        "[bin]\ninstall = [\"cli\"]\ninstall_feature_check = \"gate\"\n",
    ))
    .unwrap()
    .member_check
    .unwrap();
    assert!(matches!(&cfg.only, Some(InstallMembers::Names(names)) if names == &["cli"]));
    assert_eq!(cfg.targets, vec![MemberTarget::Bins]);
    assert_eq!(cfg.profile, MemberProfile::Release);
    assert_eq!(cfg.when, Cadence::Gate);

    let cfg = parse_dev_config(&root_table(
        "[bin]\ninstall = [\"cli\"]\ndebug = true\ninstall_feature_check = \"always\"\n",
    ))
    .unwrap()
    .member_check
    .unwrap();
    assert_eq!(
        (cfg.profile, cfg.when),
        (MemberProfile::Dev, Cadence::Always)
    );

    // An explicit table supersedes the install gate, all members.
    let cfg = parse_dev_config(&root_table(
        "[bin]\ninstall = [\"cli\"]\n[member_check]\nwhen = \"off\"\n",
    ))
    .unwrap()
    .member_check
    .unwrap();
    assert_eq!(cfg.when, Cadence::Off);
    assert!(cfg.only.is_none());

    // Two cadences for one phase is a conflict; a knob without its list
    // can never fire.
    assert!(
        parse_dev_config(&root_table(
            "[bin]\ninstall = [\"cli\"]\ninstall_feature_check = \"off\"\n[member_check]\n",
        ))
        .is_err()
    );
    assert!(parse_dev_config(&root_table("[bin]\ninstall_feature_check = \"gate\"\n")).is_err());
}

#[test]
fn strip_rustflags_is_a_top_level_array_and_a_table_stays_a_host() {
    let cfg = parse_dev_config(&root_table(
        "strip_rustflags = [\"-Clink-arg=-fuse-ld=lld\", [\"-C\", \"link-arg=a b\"]]\n",
    ))
    .unwrap();
    assert_eq!(cfg.strip_rustflags.len(), 2);
    assert!(cfg.hosts.is_empty());

    // A host that happens to bear the name keeps loading as one.
    let cfg = parse_dev_config(&root_table("[strip_rustflags]\nport = 3034\n")).unwrap();
    assert!(cfg.strip_rustflags.is_empty());
    assert!(cfg.hosts.contains_key("strip_rustflags"));

    for bad in [
        "strip_rustflags = \"-Cx\"\n",
        "strip_rustflags = [\"\"]\n",
        "strip_rustflags = [\"-Cx\", \"-C x\"]\n",
    ] {
        assert!(parse_dev_config(&root_table(bad)).is_err(), "{bad}");
    }
}

#[test]
fn install_steps_keep_their_order_and_a_table_stays_a_host() {
    let cfg = parse_dev_config(&root_table(
        "[[install]]\nname = \"mod\"\ncopy = { from = \"mod/x\", to = \"~/.claude/skills/x\" }\n\
         [[install]]\nname = \"done\"\n[install.run]\ncommand = \"echo ok\"\n",
    ))
    .unwrap();
    assert_eq!(
        cfg.install_steps,
        vec![
            InstallStep {
                name: "mod".into(),
                action: InstallAction::Copy {
                    from: "mod/x".into(),
                    to: "~/.claude/skills/x".into()
                },
            },
            InstallStep {
                name: "done".into(),
                action: InstallAction::Run {
                    command: "echo ok".into()
                }
            },
        ]
    );

    let cfg = parse_dev_config(&root_table("[install]\nport = 3034\n")).unwrap();
    assert!(cfg.install_steps.is_empty());
    assert!(cfg.hosts.contains_key("install"));
}

#[test]
fn program_entries_preserve_the_legacy_program_host_shape() {
    for host in [
        "[program]\nport = 3034\n",
        "[program.tilegen]\nport = 3034\n",
    ] {
        let cfg = parse_dev_config(&root_table(host)).unwrap();
        assert!(cfg.programs.is_empty());
        assert!(cfg.hosts.contains_key("program"));
    }

    let cfg = parse_dev_config(&root_table(
        r#"
[host.program]
port = 3034

[program.corpus]
bin = "corpus"
args = ["run"]
with = ["harness", "collector"]

[program.corpus.command.run]
profile = "corpus"
with = []

[program.node]
command = ["node", "test.mjs"]
"#,
    ))
    .unwrap();
    assert!(cfg.hosts.contains_key("program"));
    let corpus = &cfg.programs["corpus"];
    let ProgramKind::Cargo {
        bin,
        build,
        commands,
    } = &corpus.kind
    else {
        panic!("expected a Cargo program");
    };
    assert_eq!(bin, "corpus");
    assert_eq!(corpus.args, ["run"]);
    assert_eq!(build.with.as_ref().unwrap(), &["harness", "collector"]);
    assert_eq!(commands["run"].with, Some(Vec::new()));
    assert_eq!(commands["run"].profile.as_ref().unwrap().label(), "corpus");
    assert!(
        matches!(&cfg.programs["node"].kind, ProgramKind::Command(argv) if argv == &["node", "test.mjs"])
    );
}

#[test]
fn program_entries_refuse_invalid_launch_config() {
    for declaration in [
        "command = []",
        "command = ['']",
        "command = ['node']\nfeatures = []",
        "command = ['node']\nrustflags = []",
        "bin = 'app'\nfeatures = [' ']",
        "bin = 'app'\n[program.app.command.go]\nrustflags = ['']",
        "command = ['node']\nprofile = 'dev'",
        "command = ['node']\nbin = 'app'",
        "bin = 'app'\nwith = ['peer', 'peer']",
    ] {
        let toml = format!("[program.app]\n{declaration}\n");
        let error = parse_dev_config(&root_table(&toml))
            .unwrap_err()
            .to_string();
        assert!(error.contains("[program.app]"), "{error}");
    }
}

#[test]
fn install_steps_refuse_ambiguous_actions_and_loose_destinations() {
    let err = |src: &str| parse_dev_config(&root_table(src)).unwrap_err().to_string();
    let step = |body: &str| format!("[[install]]\nname = \"s\"\n{body}\n");
    assert!(err(&step("")).contains("no action"));
    assert!(
        err(&step(
            "copy = { from = \"a\", to = \"/b\" }\nrun = { command = \"c\" }"
        ))
        .contains("both")
    );
    assert!(err(&step("run = { command = \"c\", cwd = \"x\" }")).contains("unknown field"));
    for from in ["/etc", "../elsewhere", ".", "a/./b", "a/"] {
        let msg = err(&step(&format!(
            "copy = {{ from = \"{from}\", to = \"/b\" }}"
        )));
        assert!(msg.contains("inside the project root"), "{from}: {msg}");
    }
    for to in [
        "rel/path", "~", "~user/x", "/a/../b", "/a/./b", "/a//b", "/a/b/", "~/",
    ] {
        let msg = err(&step(&format!("copy = {{ from = \"a\", to = \"{to}\" }}")));
        assert!(msg.contains("copy.to"), "{to}: {msg}");
    }
    let twice = format!(
        "{}{}",
        step("run = { command = \"c\" }"),
        step("run = { command = \"d\" }")
    );
    assert!(err(&twice).contains("duplicate"));
}

#[test]
fn member_check_defaults_to_production_targets_on_every_check() {
    let cfg = parse_dev_config(&root_table("[member_check]\n"))
        .unwrap()
        .member_check
        .unwrap();
    assert_eq!(cfg.when, Cadence::Always);
    assert_eq!(cfg.targets, vec![MemberTarget::Lib, MemberTarget::Bins]);
    assert_eq!(cfg.profile, MemberProfile::Dev);
    // Dev targets are unspellable, and a reasonless skip is refused.
    assert!(parse_dev_config(&root_table("[member_check]\ntargets = [\"tests\"]\n")).is_err());
    assert!(parse_dev_config(&root_table("[member_check]\ntargets = []\n")).is_err());
    assert!(
        parse_dev_config(&root_table(
            "[member_check]\nskip = [{ package = \"x\", reason = \" \" }]\n"
        ))
        .is_err()
    );
}

const FIXTURE: &str = r#"
[[fixture_lint]]
name = "seal"
path = "seal"
manifest = "seal/expect.toml"
lint_args = ["-W", "clippy::disallowed_methods"]
[[fixture_lint.variant]]
name = "walk-up"
unset = ["CLIPPY_CONF_DIR"]
"#;

#[test]
fn fixture_lint_parses_and_refuses_deny_levels_and_bad_variants() {
    let cfg = parse_dev_config(&root_table(FIXTURE)).unwrap();
    assert_eq!(cfg.fixture_lints.len(), 1);
    assert_eq!(
        cfg.fixture_lints[0].variants[0].unset,
        vec!["CLIPPY_CONF_DIR".to_owned()]
    );

    // A deny level stops the compile that proves analysis completed.
    let deny = FIXTURE.replace("\"-W\"", "\"-D\"");
    let err = parse_dev_config(&root_table(&deny))
        .unwrap_err()
        .to_string();
    assert!(err.contains("-W"), "got: {err}");

    // The name is a target-dir component; it may not walk out of it.
    let escaping = FIXTURE.replace("name = \"seal\"", "name = \"x/../../shared\"");
    assert!(parse_dev_config(&root_table(&escaping)).is_err());

    let no_variant = FIXTURE.split("[[fixture_lint.variant]]").next().unwrap();
    assert!(parse_dev_config(&root_table(no_variant)).is_err());

    let both = FIXTURE.replace(
        "unset = [\"CLIPPY_CONF_DIR\"]",
        "unset = [\"CLIPPY_CONF_DIR\"]\nenv = { CLIPPY_CONF_DIR = \"{root}\" }",
    );
    assert!(parse_dev_config(&root_table(&both)).is_err());
}

/// `fail_fast` belongs to the nextest lane: beside any other harness, the
/// default one included, it would read as control it does not have.
#[test]
fn fail_fast_needs_the_nextest_harness() {
    let load = |entry: &str| {
        parse_dev_config(&root_table(&format!(
            "project = \"brokkr\"\n[[check]]\nname = \"x\"\nresolve = \"workspace\"\n{entry}"
        )))
    };
    assert!(load("harness = \"nextest\"\nfail_fast = false").is_ok());
    assert!(load("harness = \"nextest\"\nfail_fast = true").is_ok());
    let err = load("fail_fast = true").unwrap_err().to_string();
    assert!(err.contains("`fail_fast` without"), "{err}");
}

/// `[ratatoskr]` is retired: a ratatoskr project loads without one, and
/// with whatever an older config held there, the legacy sweep field and
/// gate blocks included.
#[test]
fn a_retired_ratatoskr_table_loads_whatever_it_holds_or_is_absent() {
    let console = &crate::output::ConsoleSession::new();
    for raw in [
        "project = \"ratatoskr\"\n",
        "project = \"ratatoskr\"\n[ratatoskr]\n",
        "project = \"ratatoskr\"\n[ratatoskr.harness]\nsweep = \"harness\"\nbogus = 1\n\
         [ratatoskr.gate.x.metrics.elapsed_ms]\nmax_relative = \"nope\"\n",
    ] {
        let root: toml::Value = toml::from_str(raw).unwrap();
        let parsed = project_config::ProjectConfig::parse(
            console,
            &crate::project::Project::Ratatoskr,
            root.as_table().unwrap(),
        );
        assert!(
            matches!(parsed, Ok(project_config::ProjectConfig::Generic)),
            "{raw}"
        );
    }
}

#[test]
fn bin_profile_and_absent_debug_are_distinguishable() {
    let console = &crate::output::ConsoleSession::new();
    let bin = |raw: &str| -> crate::config::BinConfig { toml::from_str(raw).unwrap() };
    assert_eq!(bin("").debug, None);
    assert_eq!(bin("debug = false").debug, Some(false));
    assert_eq!(
        bin("profile = \"corpus\"\ndebug = true").configured_profile(console),
        Some(crate::build::RustProfile::parse("corpus").unwrap())
    );
    assert_eq!(
        bin("debug = true").configured_profile(console),
        Some(crate::build::RustProfile::Dev)
    );
    assert_eq!(bin("").configured_profile(console), None);
}

/// `install_profile` splits install from run: run keeps the shared default,
/// install takes its own, and without it install follows the shared one.
#[test]
fn bin_install_profile_applies_to_install_only() {
    use crate::build::RustProfile;
    let console = &crate::output::ConsoleSession::new();
    let bin = |raw: &str| -> crate::config::BinConfig { toml::from_str(raw).unwrap() };
    let split = bin("debug = true\ninstall_profile = \"release\"");
    assert_eq!(split.configured_profile(console), Some(RustProfile::Dev));
    assert_eq!(
        split.configured_install_profile(console),
        Some(RustProfile::Release)
    );
    assert_eq!(
        bin("debug = true").configured_install_profile(console),
        Some(RustProfile::Dev)
    );
    assert_eq!(bin("").configured_install_profile(console), None);
    let implied = crate::config::MemberCheckConfig::implied_by_install(&split);
    assert_eq!(implied.profile, crate::config::MemberProfile::Release);
}

/// elivagar's tools read `[<host>.tilegen.<name>]`, `output` and the PBF
/// entry's `locations_on_ways` and `force_sorted` from the composed
/// config, so a host declaring them keeps loading. A tilegen block alone
/// is host content, not an empty section.
#[test]
fn elivagar_host_keys_still_load() {
    let body = r#"
project = "elivagar"
[h.tilegen.default]
ocean = ["z0-z7:simplified.shp", "z8-z14:full.shp"]
compression_level = 6
sort_budget = "1G"
[o]
output = "data/tilegen"
[d.datasets.dk.pbf.raw]
file = "dk.pbf"
locations_on_ways = true
force_sorted = true
"#;
    let root: toml::Value = toml::from_str(body).unwrap();
    let hosts = super::hosts::parse(root.as_table().unwrap()).unwrap();
    assert!(hosts["h"].tilegen.contains_key("default"));
    assert_eq!(hosts["o"].output.as_deref(), Some("data/tilegen"));
    let raw = &hosts["d"].datasets["dk"].pbf["raw"];
    assert!(raw.locations_on_ways && raw.force_sorted);
}

/// The retired `[dellingr]` table loads whatever it holds, the old
/// driver's shape and anything else, and a dellingr project loads
/// without it; it is still another project's section elsewhere.
#[test]
fn a_retired_dellingr_table_loads_whatever_it_holds() {
    let console = &crate::output::ConsoleSession::new();
    let project = crate::project::Project::Dellingr;
    for body in [
        "",
        "[dellingr]\nexample = \"hotpath\"\n[dellingr.workloads.w]\nfile = \"/abs.lua\"\n",
        "[dellingr]\nanything = [1, 2]\n",
    ] {
        let table = root_table(&format!("project = \"dellingr\"\n{body}"));
        assert!(
            project_config::ProjectConfig::parse(console, &project, &table).is_ok(),
            "{body}"
        );
    }
    let foreign = root_table("project = \"p\"\n[dellingr]\nx = 1\n");
    let err = project_config::ProjectConfig::parse(
        console,
        &crate::project::Project::Other("p".into()),
        &foreign,
    )
    .unwrap_err();
    assert!(err.to_string().contains("belongs to project"), "{err}");
}

/// The retired `[piners]` table loads whatever it holds, the old corpus
/// paths and harness block, keys the old schema refused, or nothing.
#[test]
fn a_retired_piners_table_loads_whatever_it_holds() {
    let console = &crate::output::ConsoleSession::new();
    let project = crate::project::Project::Piners;
    for body in [
        "",
        "[piners]\ncorpus_root = \"corpus\"\n[piners.harness]\npackage = \"h\"\n",
        "[piners]\nanything = [1, 2]\n",
    ] {
        let table = root_table(&format!("project = \"piners\"\n{body}"));
        assert!(
            project_config::ProjectConfig::parse(console, &project, &table).is_ok(),
            "{body}"
        );
    }
}

fn user_path() -> PathBuf {
    PathBuf::from("/home/u/.config/brokkr/brokkr.toml")
}

/// The user layer's sections parsed from its raw table alone, with errors
/// attributed to the file the way composition reports them.
fn parse_user(
    text: &str,
    path: PathBuf,
) -> Result<(Vec<TextlintRule>, Vec<ScriptCheck>), DevError> {
    let table = parse_user_table(text, &path)?;
    let reword = |e: DevError| match e {
        DevError::Config(msg) => DevError::Config(format!("{}: {msg}", path.display())),
        other => other,
    };
    let textlint = parse_textlint(&table).map_err(reword)?;
    let script_checks = super::script_check::parse(&table).map_err(reword)?;
    Ok((textlint, script_checks))
}

const USER_RULE: &str = "[[textlint]]\n\
     name = \"no-shouting\"\n\
     pattern = \"!!\"\n\
     paths = [\"**/*.md\"]\n\
     message = \"one exclamation mark is enough\"\n";

#[test]
fn user_config_carries_textlint_and_script_check() {
    let cfg = parse_user(
        &format!(
            "{USER_RULE}\n\
             [[script_check]]\n\
             name = \"shellcheck\"\n\
             command = \"true\"\n\
             expect = \"ok\"\n"
        ),
        user_path(),
    )
    .unwrap();
    assert_eq!(cfg.0.len(), 1);
    assert_eq!(cfg.1.len(), 1);
    assert_eq!(cfg.0[0].name, "no-shouting");
}

/// The whole point of the thin schema: a project-shaped key in a machine-wide
/// file is a mistake, not a setting, and saying so beats silently ignoring it.
#[test]
fn user_config_rejects_project_shaped_keys() {
    for body in [
        "project = \"brokkr\"\n",
        "[[check]]\nname = \"x\"\nresolve = \"workspace\"\n",
        // Benches, their param sets and their data are one project's.
        "[bench.cat]\nscript = \"x = 1\"\n",
        "[bench_params.d]\ndataset = {}\n",
        "[data.workloads]\nw = 1\n",
    ] {
        let err = parse_user(body, user_path()).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("not allowed in the user-wide config"), "{msg}");
        assert!(msg.contains("/home/u/.config/brokkr/brokkr.toml"), "{msg}");
    }
}

/// Errors name the file they came from - the user is not in this directory.
#[test]
fn user_config_errors_are_attributed_to_the_file() {
    let err = parse_user("[[textlint]]\nname = \"x\"\n", user_path()).unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("/home/u/.config/brokkr/brokkr.toml: [[textlint]]"),
        "{msg}"
    );
}

/// The user file's own presets resolve from its table alone; composed
/// loading also accepts cross-layer preset references (covered below).
#[test]
fn user_config_resolves_its_own_presets() {
    let cfg = parse_user(
        "[textlint_preset.md]\npaths = [\"**/*.md\"]\n\n\
         [[textlint]]\nname = \"r\"\npattern = \"!!\"\nmessage = \"m\"\n\
         preset = \"md\"\n",
        user_path(),
    )
    .unwrap();
    assert_eq!(cfg.0[0].paths, vec!["**/*.md".to_owned()]);

    let err = parse_user("[textlint_preset.md]\npaths = [\"a\"]\n", user_path()).unwrap_err();
    assert!(format!("{err}").contains("no `[[textlint]]` rule"), "{err}");
}

/// A project tree on disk plus a user layer given to composition the way
/// production reads one, so the user-only key goes through the real path.
fn compose_with_user(
    name: &str,
    user: &str,
    files: &[(&str, &str)],
) -> Result<(toml::Table, ConfigSources), DevError> {
    let dir = crate::test_scratch::SCRATCH.dir("config_results_server", name);
    for (rel, text) in files {
        std::fs::write(dir.join(rel), text).unwrap();
    }
    let user_file = dir.join("user.toml");
    std::fs::write(&user_file, user).unwrap();
    let table = parse_user_table(user, &user_file)?;
    let sources = compose_layers_with(Some((user_file, table)), Some(&dir.join("brokkr.toml")))?;
    Ok((sources.composed().clone(), sources))
}

#[test]
fn the_results_server_is_the_users_and_never_reaches_the_composed_config() {
    let (merged, sources) = compose_with_user(
        "taken",
        &format!("results_server = \"https://bench.example:8443/brokkr/\"\n{USER_RULE}"),
        &[("brokkr.toml", "project = \"p\"\n")],
    )
    .unwrap();
    assert!(merged.get("results_server").is_none(), "{merged:?}");
    let config = super::parse_dev_config(&sources).unwrap();
    let server = config.results_server.unwrap();
    assert_eq!(server.shown, "https://bench.example:8443/brokkr");
    assert_eq!(server.endpoint, "https://bench.example:8443/brokkr/bench");
    // The rest of the layer composes as before.
    assert_eq!(config.textlint.len(), 1);

    let (_, sources) =
        compose_with_user("absent", USER_RULE, &[("brokkr.toml", "project = \"p\"\n")]).unwrap();
    assert!(
        super::parse_dev_config(&sources)
            .unwrap()
            .results_server
            .is_none()
    );
}

#[test]
fn a_project_layer_naming_the_results_server_is_refused_naming_its_file() {
    let server = "results_server = \"https://h\"\n";
    let err = compose_with_user(
        "root",
        "",
        &[("brokkr.toml", &format!("project = \"p\"\n{server}"))],
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("brokkr.toml") && err.contains("belongs to the user"),
        "{err}"
    );

    // In an include, even when a higher layer's table of the same name
    // would replace it in the merge.
    let err = compose_with_user(
        "include",
        "",
        &[
            (
                "brokkr.toml",
                "project = \"p\"\ninclude = [\"a.toml\"]\n[results_server]\nport = 1\n",
            ),
            ("a.toml", server),
        ],
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("a.toml") && err.contains("belongs to the user"),
        "{err}"
    );

    // A table of that name is the hostname section it always was.
    let (_, sources) = compose_with_user(
        "host",
        "",
        &[(
            "brokkr.toml",
            "project = \"p\"\n[results_server]\nport = 1\n",
        )],
    )
    .unwrap();
    let config = super::parse_dev_config(&sources).unwrap();
    assert_eq!(config.hosts["results_server"].port, Some(1));
    assert!(config.results_server.is_none());
}

#[test]
fn build_limits_are_the_machines_and_no_projects() {
    let project = [("brokkr.toml", "project = \"p\"\n")];
    let (merged, sources) = compose_with_user(
        "limits",
        "build_budget = \"300G\"\nbuild_free_percent = 0\nbuild_env = ['RUSTFLAGS']\n",
        &project,
    )
    .unwrap();
    assert!(!merged.contains_key("build_budget"), "{merged:?}");
    assert!(!merged.contains_key("build_env"));
    assert!(
        sources
            .user_layer()
            .unwrap()
            .build_env
            .contains("RUSTFLAGS")
    );
    let limits = sources.user_layer().unwrap().build_limits;
    assert_eq!(limits.max_bytes, Some(300 << 30));
    assert_eq!(limits.free_percent, Some(0));

    for (case, (line, expect)) in [
        ("build_budget = 300", "must be a string"),
        ("build_budget = \"lots\"", "expected bytes"),
        ("build_free_percent = 91", "from 0 to 90"),
        ("build_free_percent = \"5\"", "from 0 to 90"),
    ]
    .into_iter()
    .enumerate()
    {
        let error = compose_with_user(&format!("limits_{case}"), line, &project)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("user.toml") && error.contains(expect),
            "{error}"
        );
    }
    for (name, key) in [
        ("limits_budget", "build_budget = \"1G\""),
        ("limits_percent", "build_free_percent = 5"),
    ] {
        let body = format!("project = \"p\"\n{key}\n");
        let error = compose_with_user(name, "", &[("brokkr.toml", &body)])
            .unwrap_err()
            .to_string();
        assert!(error.contains("belongs to the user"), "{error}");
    }
}

#[test]
fn a_results_server_url_is_validated_once_naming_the_user_file() {
    for (case, (value, expect)) in [
        ("1", "must be a URL string"),
        ("\"ftp://h\"", "http:// or https://"),
        ("\"https://user:pw@h\"", "carries credentials"),
        ("\"https://h/?x=1\"", "no query or fragment"),
        ("\"/relative\"", "http:// or https://"),
        ("\"https://:8443\"", "names no host"),
        ("\"https://h:99999\"", "not a number from 0 to 65535"),
        ("\"https://h:abc\"", "not a number from 0 to 65535"),
        ("\"https://h:\"", "not a number from 0 to 65535"),
    ]
    .into_iter()
    .enumerate()
    {
        let err = compose_with_user(
            &format!("invalid_{case}"),
            &format!("results_server = {value}\n"),
            &[("brokkr.toml", "project = \"p\"\n")],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("user.toml: results_server: ") && err.contains(expect),
            "{value}: {err}"
        );
    }
    for (value, endpoint) in [
        ("https://h", "https://h/bench"),
        ("https://h/", "https://h/bench"),
        ("http://127.0.0.1:8650", "http://127.0.0.1:8650/bench"),
        ("https://h/p//", "https://h/p/bench"),
        ("http://[::1]", "http://[::1]/bench"),
        ("http://[::1]:8650", "http://[::1]:8650/bench"),
    ] {
        assert_eq!(
            ResultsServer::parse(value).unwrap().endpoint,
            endpoint,
            "{value}"
        );
    }
}

/// An explicit empty override is the opt-out, not a path to a file named "".
#[test]
fn empty_env_override_disables_the_layer() {
    let path = user_config_path_from_override(Some(std::ffi::OsString::new()));
    assert!(path.is_none());
}

#[test]
fn a_pbfhogg_table_is_the_hostname_section() {
    let console = &crate::output::ConsoleSession::new();
    let table = root_table("project = \"pbfhogg\"\n[pbfhogg]\ndata = \"d\"\n");
    let cfg = parse_dev_config(&table).unwrap();
    assert_eq!(cfg.hosts["pbfhogg"].data.as_deref(), Some("d"));
    assert!(project_config::ProjectConfig::parse(console, &Project::Pbfhogg, &table).is_ok());
    // Under another project too: a host named pbfhogg is not a section.
    let other = root_table("project = \"elivagar\"\n[pbfhogg]\ndata = \"d\"\n");
    let elivagar = Project::Other("elivagar".into());
    assert!(project_config::ProjectConfig::parse(console, &elivagar, &other).is_ok());
}
