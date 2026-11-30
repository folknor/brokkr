//! Expand configured run shortcuts into ordinary `run` invocations.

use std::collections::BTreeMap;

use clap::Args as _;

use super::ProgramArgs;
use crate::config::RunShortcut;

pub(crate) fn add_help(
    command: clap::Command,
    shortcuts: &BTreeMap<String, RunShortcut>,
) -> clap::Command {
    let mut help = String::from("Configured run shortcuts:");
    for (name, shortcut) in shortcuts {
        help.push_str(&format!("\n  {name} -> {}", shortcut.bin));
        if let Some(peer) = &shortcut.with {
            help.push_str(&format!(" (--with {peer})"));
        }
    }
    command.mut_subcommand("run", |run| run.after_help(help))
}

pub(crate) fn expand(
    argv: &[String],
    shortcuts: &BTreeMap<String, RunShortcut>,
) -> Option<Vec<String>> {
    let [_, command, args @ ..] = argv else {
        return None;
    };
    if command != "run" || !args.iter().any(|arg| shortcuts.contains_key(arg)) {
        return None;
    }

    // Clap knows which tokens are option values. Treat the first positional
    // as an external subcommand here so its entire suffix stays literal.
    // The real parse below expansion validates the options, including any
    // --with-* option whose required --with comes from the shortcut.
    let probe = ProgramArgs::augment_args(
        clap::Command::new("run")
            .allow_external_subcommands(true)
            .ignore_errors(true),
    );
    let matches = probe.try_get_matches_from(&argv[1..]).ok()?;
    let (name, tail) = matches.subcommand()?;
    let shortcut = shortcuts.get(name)?;
    let tail_len = tail.get_raw("").map_or(0, |args| args.len());
    let (prefix, rest) = argv.split_at(argv.len() - tail_len - 1);
    if prefix[2..].iter().any(|arg| arg == "--") {
        return None;
    }

    let mut expanded = prefix.to_vec();
    if let Some(peer) = &shortcut.with {
        expanded.extend(["--with".into(), peer.clone()]);
    }
    expanded.extend([shortcut.bin.clone(), "--".into()]);
    expanded.extend(shortcut.args.iter().chain(&rest[1..]).cloned());
    Some(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser as _;

    fn shortcuts() -> BTreeMap<String, RunShortcut> {
        BTreeMap::from([(
            "verify".into(),
            RunShortcut {
                bin: "pbfhogg-verify".into(),
                with: Some("pbfhogg".into()),
                args: vec!["--fixed".into(), "two words".into(), String::new()],
            },
        )])
    }

    #[test]
    fn shortcut_uses_regular_run_options_and_forwards_the_literal_tail()
    -> Result<(), Box<dyn std::error::Error>> {
        let argv = [
            "brokkr",
            "run",
            "--with-features",
            "verify",
            "verify",
            "--",
            "--help",
            "--with",
            "--debug",
            "",
            "CHECK",
            "--dataset",
            "NAME",
        ]
        .map(str::to_owned);
        let expanded = expand(&argv, &shortcuts()).ok_or("verify did not expand")?;
        let Command::Run(run) = Cli::try_parse_from(expanded)?.command else {
            return Err("expansion must parse as run".into());
        };
        assert_eq!(run.name.as_deref(), Some("pbfhogg-verify"));
        assert_eq!(run.program.with.as_deref(), Some("pbfhogg"));
        assert_eq!(run.program.with_features, ["verify"]);
        assert!(!run.program.debug);
        assert_eq!(
            run.args,
            [
                "--fixed",
                "two words",
                "",
                "--",
                "--help",
                "--with",
                "--debug",
                "",
                "CHECK",
                "--dataset",
                "NAME"
            ]
        );
        Ok(())
    }

    #[test]
    fn shortcut_tokens_in_option_values_and_program_arguments_stay_literal() {
        let shortcuts = shortcuts();
        for args in [
            &["run", "--features", "verify"][..],
            &["run", "--", "verify"],
            &["run", "pbfhogg-verify", "--", "verify"],
            &["run", "--help", "verify"],
            &["build", "verify"],
        ] {
            let argv: Vec<String> = ["brokkr"]
                .into_iter()
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect();
            assert!(expand(&argv, &shortcuts).is_none(), "{argv:?}");
        }
    }
}
