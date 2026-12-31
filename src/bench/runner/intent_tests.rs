//! Runner intent, scratch placement and script file tests.

use super::preparation::read_script_file;
use super::*;

use crate::cli::{Cli, Command, CommandId, LockPolicy};
use clap::Parser as _;

#[test]
#[allow(clippy::too_many_lines)] // One table of CLI inputs, outcomes and side effects.
fn bench_intent_controls_the_lock_and_log() -> Result<(), Box<dyn std::error::Error>> {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::test_scratch::SCRATCH.dir("bench_intent", "cli");
    std::fs::write(
        root.join("brokkr.toml"),
        r#"project = "p"
[bench.cat]
script = "function bench() end"
hotpath_features = ["hotpath"]
params.tool = { free = true }
params.items = { free = true, many = true }
[bench.dog]
script = "function bench() end"
"#,
    )?;
    let (_, config, _, _) = crate::config::load_with_sources(console, &root)?;
    let spec = CommandId::Bench.spec();
    let cases: &[(&[&str], &str, bool)] = &[
        (&[], "list", false),
        (&["--test"], "test", false),
        (
            &["--replay", "0123456789abcdef0123456789abcdef"],
            "replay",
            true,
        ),
        (
            &["--replay", "abc"],
            "requires a full lowercase run UUID",
            false,
        ),
        (&["cat", "--help"], "describe", false),
        (&["--commit", "ref", "cat", "-h"], "describe", false),
        (&["cat", "--tool", "--help"], "arms", true),
        (&["--hotpath", "cat"], "arms", true),
        (&["--commit", "ref", "cat"], "arms", true),
        (&["--dry-run", "cat"], "arms", false),
        (&["--rounds", "2", "cat,dog"], "rounds", true),
        (&["--dry-run", "--rounds", "2", "cat,dog"], "rounds", false),
        (
            &["--rounds", "2", "--commit", "a", "--commit", "b", "cat"],
            "rounds",
            true,
        ),
        (
            &[
                "--rounds",
                "2",
                "--commit",
                "a",
                "--versus",
                "tool",
                "cat",
                "--tool=a,b",
            ],
            "rounds",
            true,
        ),
        (&["--test", "--iterations", "2"], "takes no bench", false),
        (&["--test", "cat"], "takes no bench", false),
        (&["--iterations", "2"], "require a bench NAME", false),
        (&["--commit", "ref"], "require a bench NAME", false),
        (&["--hotpath"], "require a bench NAME", false),
        (&["--alloc"], "require a bench NAME", false),
        (&["--dry-run"], "require a bench NAME", false),
        (&["fox"], "no bench named fox", false),
        (&["cat", "--tool"], "needs a value", false),
        (&["--alloc", "cat"], "sets no alloc_features", false),
        (&["cat,dog"], "which was not given", false),
        (&["--rounds", "2", "cat"], "needs competitors", false),
        (&["--rounds", "2", "cat,cat"], "listed twice", false),
        (&["--rounds", "2", "cat,"], "empty name", false),
        (&["--rounds", "10001", "cat,dog"], "takes at most", false),
        (
            &["--rounds", "2", "--versus", "tool", "cat,dog"],
            "one axis only",
            false,
        ),
        (
            &["--rounds", "2", "cat,dog", "--help"],
            "without --rounds",
            false,
        ),
        (
            &["--rounds", "2", "cat,dog", "--tool=a,b"],
            "bound by every bench",
            false,
        ),
        (
            &["--rounds", "2", "--versus", "tool", "cat"],
            "give the competing values",
            false,
        ),
        (
            &["--rounds", "2", "--versus", "fox", "cat"],
            "declares no param",
            false,
        ),
        (
            &["--rounds", "2", "--versus", "items", "cat", "--items=a,b"],
            "is a collection",
            false,
        ),
    ];
    for &(words, expected, runs) in cases {
        let command =
            Cli::try_parse_from(["brokkr", "bench"].into_iter().chain(words.iter().copied()))?
                .command;
        let Command::Bench(bench) = &command else {
            return Err(DevError::Internal("expected bench command".into()).into());
        };
        let args = BenchArgs::from(bench);
        let request = args.request(&config.benches);
        let reads_only = request.as_ref().map_or(true, Request::reads_only);
        let intent = match request.map(|request| request.intent) {
            Ok(Intent::List) => "list".to_owned(),
            Ok(Intent::Test) => "test".to_owned(),
            Ok(Intent::Replay(_)) => "replay".to_owned(),
            Ok(Intent::Describe(_)) => "describe".to_owned(),
            Ok(Intent::Arms(..)) => "arms".to_owned(),
            Ok(Intent::Rounds(_)) => "rounds".to_owned(),
            Err(error) => {
                assert!(error.to_string().contains(expected), "{words:?}: {error}");
                expected.to_owned()
            }
        };
        assert_eq!(intent, expected, "{words:?}");
        assert_eq!(reads_only, !runs, "{words:?}");
        assert_eq!(
            matches!(spec.lock_for(reads_only), LockPolicy::Blocking(_)),
            runs,
            "{words:?}"
        );
        assert_eq!(spec.run_log_for(reads_only).is_some(), runs, "{words:?}");
    }
    Ok(())
}

#[test]
fn scratch_placement_refuses_a_state_subdirectory_without_creating_it() -> Result<(), DevError> {
    let console = &crate::output::ConsoleSession::new();
    let root = crate::test_scratch::SCRATCH.dir("bench_intent", "placement");
    let state = crate::clean::layout::PROJECT_STATE_DIR;
    std::fs::write(
        root.join("brokkr.toml"),
        format!(
            "project = \"p\"\n[host.allowed]\nscratch = \"{state}\"\n[host.blocked]\nscratch = \"{state}/cache\"\n[host.alias]\nscratch = \"alias\"\n"
        ),
    )?;
    let detection = Detection::load(console, root.clone(), root.clone())?;
    let allowed = iteration_container(console, &detection, "allowed")?;
    assert_eq!(allowed, root.join(state).join("bench-iterations"));
    assert!(matches!(
        iteration_container(console, &detection, "blocked"),
        Err(error) if error.to_string().contains("inside brokkr's state root")
    ));
    assert!(!root.join(state).exists());
    std::fs::create_dir_all(root.join(state).join("cache"))?;
    std::os::unix::fs::symlink(root.join(state).join("cache"), root.join("alias"))?;
    assert!(matches!(
        iteration_container(console, &detection, "alias"),
        Err(error) if error.to_string().contains("inside brokkr's state root")
    ));
    Ok(())
}

#[test]
fn script_file_accepts_a_link_to_lua_and_refuses_a_directory() -> Result<(), DevError> {
    let root = crate::test_scratch::SCRATCH.dir("bench_intent", "script_file");
    let declared_in = root.join("brokkr.toml");
    let lua = b"function bench() end\n";
    std::fs::write(root.join("source.lua"), lua)?;
    let link = root.join("linked.lua");
    std::os::unix::fs::symlink("source.lua", &link)?;
    assert_eq!(read_script_file("cat", &link, &declared_in)?, lua);
    assert!(matches!(
        read_script_file("cat", &root, &declared_in),
        Err(error) if error.to_string().contains("it names a directory")
            && error.to_string().contains("brokkr.toml")
    ));
    Ok(())
}
